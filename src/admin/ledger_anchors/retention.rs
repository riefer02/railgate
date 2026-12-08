use std::time::Duration;

use serde::Serialize;
use sqlx::{PgPool, types::Json};
use time::OffsetDateTime;

use crate::{
    config::LedgerManifestConfig,
    ledger::{self, RunKey},
};

use super::manifest::{History, PruneReason};
use super::{
    Actor, AdminService, AnchorError, Manifest, Outcome, Record, RetentionPolicy, check_registry,
    inspect_run, snapshot, timestamp,
};

const PRUNE_BATCH: i64 = 100;
const PRUNE_LOCK: i64 = 0x6c65_6467_6572_7072; // "ledgerpr"

#[derive(Debug, Default, Serialize)]
pub(in crate::admin) struct PruneReport {
    pub(super) removed: u64,
    refused_invoice: u64,
    refused_anchor: u64,
    manifest_tip: String,
}

impl PruneReport {
    pub fn refused(&self) -> u64 {
        self.refused_invoice + self.refused_anchor
    }
}

#[derive(sqlx::FromRow)]
struct Candidate {
    tenant_id: String,
    principal: String,
    run_id: String,
    updated_at: OffsetDateTime,
    evaluated_at: OffsetDateTime,
    retention_seconds: i64,
    tenant_override: bool,
    exported: bool,
}

impl AdminService {
    pub(in crate::admin) async fn prune_ledger(
        &self,
        actor: &Actor,
        config: &LedgerManifestConfig,
        retention: Duration,
        tenant: Option<&str>,
    ) -> Result<PruneReport, AnchorError> {
        prune_runs(&self.pool, actor, config, retention, tenant).await
    }
}

pub(super) async fn prune_runs(
    pool: &PgPool,
    actor: &Actor,
    config: &LedgerManifestConfig,
    retention: Duration,
    tenant: Option<&str>,
) -> Result<PruneReport, AnchorError> {
    let seconds = ledger::retention_seconds(retention);
    let mut manifest = Manifest::open(config.path.clone(), config.key.clone(), true, None).await?;
    let mut report = PruneReport::default();
    let mut cursor: Option<(OffsetDateTime, RunKey)> = None;

    loop {
        let mut transaction = snapshot(pool, false).await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(PRUNE_LOCK)
            .execute(&mut *transaction)
            .await?;
        if cursor.is_none() {
            check_registry(&mut transaction, &manifest, tenant).await?;
        }
        let last = cursor.as_ref();
        let page =
            sqlx::query_as::<_, Candidate>(include_str!("../../ledger-prune-candidates.sql"))
                .bind(seconds)
                .bind(PRUNE_BATCH)
                .bind(last.map(|key| key.0))
                .bind(last.map(|key| key.1.tenant_id.as_str()))
                .bind(last.map(|key| key.1.principal.as_str()))
                .bind(last.map(|key| key.1.run_id.as_str()))
                .bind(tenant)
                .fetch_all(&mut *transaction)
                .await?;
        let scanned = page.len();
        let mut keys = Vec::new();
        let mut intents = Vec::new();
        let mut expected_rows = 0;
        for candidate in page {
            let run = RunKey::new(candidate.tenant_id, candidate.principal, candidate.run_id);
            cursor = Some((candidate.updated_at, run.clone()));
            if !candidate.exported {
                report.refused_invoice += 1;
                continue;
            }
            let history = manifest.runs.get(&run);
            let Some(anchor) = history.and_then(History::latest) else {
                report.refused_anchor += 1;
                continue;
            };
            let (checked, _) = inspect_run(&mut transaction, &run, history, false).await?;
            if checked.outcome != Outcome::Ok || checked.observed_rows != anchor.row_count {
                report.refused_anchor += 1;
                continue;
            }
            let last_call_at: OffsetDateTime = sqlx::query_scalar(
                "SELECT max(occurred_at) FROM call_ledger WHERE (tenant_id, principal, run_id) = ($1, $2, $3)",
            ).bind(&run.tenant_id).bind(&run.principal).bind(&run.run_id)
                .fetch_one(&mut *transaction).await?;
            let policy = RetentionPolicy {
                seconds: candidate.retention_seconds,
                tenant_override: candidate.tenant_override,
                updated_at: timestamp(candidate.updated_at)?,
                last_call_at: timestamp(last_call_at)?,
                evaluated_at: timestamp(candidate.evaluated_at)?,
            };
            if !policy.permits_prune() {
                report.refused_anchor += 1;
                continue;
            }
            expected_rows += anchor.row_count;
            keys.push(run);
            intents.push(Record::Pruned {
                anchor: anchor.clone(),
                reason: PruneReason::RetentionExpired,
                policy,
            });
        }
        if keys.is_empty() {
            transaction.commit().await?;
        } else {
            let intent_hashes = manifest.append(intents).await?;
            let (rows, runs): (i64, i64) = sqlx::query_as(include_str!("../../ledger-prune.sql"))
                .bind(Json(&keys))
                .bind(&actor.name)
                .bind(&actor.source_ip)
                .bind(crate::request_context::current())
                .fetch_one(&mut *transaction)
                .await?;
            if rows != expected_rows || runs != keys.len() as i64 {
                return Err(AnchorError::IncompletePrune);
            }
            transaction.commit().await?;

            // Only an acknowledged database commit can finalize an intent. A
            // crash or uncertain commit leaves an alarm for a missing run.
            let completions = keys
                .into_iter()
                .zip(intent_hashes)
                .map(|(run, intent_hash)| Record::PruneCommitted { run, intent_hash })
                .collect();
            manifest.append(completions).await?;
            report.removed += runs as u64;
        }
        if scanned < PRUNE_BATCH as usize {
            break;
        }
    }
    report.manifest_tip = manifest.tip;
    Ok(report)
}

pub(crate) async fn run_retention(
    pool: PgPool,
    config: LedgerManifestConfig,
    retention: Duration,
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
) {
    let mut ticker = tokio::time::interval(Duration::from_secs(6 * 60 * 60));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let actor = Actor::local("ledger-retention");
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            _ = ticker.tick() => {}
        }
        match prune_runs(&pool, &actor, &config, retention, None).await {
            Ok(report) => {
                if report.removed > 0 {
                    tracing::info!(runs = report.removed, "pruned expired call-ledger runs");
                }
                if report.refused_invoice > 0 {
                    tracing::warn!(
                        runs = report.refused_invoice,
                        "expired call-ledger runs lack current invoice input exports"
                    );
                }
                if report.refused_anchor > 0 {
                    tracing::warn!(
                        runs = report.refused_anchor,
                        "expired call-ledger runs lack matching signed checkpoints for their current heads"
                    );
                }
            }
            Err(error) => tracing::warn!(%error, "call-ledger pruning failed"),
        }
    }
}
