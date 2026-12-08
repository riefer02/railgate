//! Signed checkpoints and whole-run retention, outside the request path.

mod manifest;
mod retention;
#[cfg(test)]
mod tests;

use std::{collections::BTreeSet, path::PathBuf};

use serde::Serialize;
use sqlx::{PgPool, Postgres, Transaction};
use time::{
    Date, OffsetDateTime,
    format_description::well_known::{Iso8601, Rfc3339},
};

use crate::{
    config::{LedgerManifestConfig, SecretString},
    ledger::{self, LedgerError, RunKey},
};

use super::{Actor, AdminService, audit};
use manifest::{Anchor, History, Manifest, Record, RetentionPolicy};

pub(crate) use retention::run_retention;
#[cfg(test)]
pub(crate) use tests::TestManifest;

type LedgerTransaction<'a> = Transaction<'a, Postgres>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum AnchorError {
    #[error("manifest_broken at line {line:?}: {reason}")]
    Broken {
        line: Option<usize>,
        reason: &'static str,
    },
    #[error("ledger manifest I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("ledger manifest lock timed out")]
    ManifestBusy,
    #[error("ledger manifest worker: {0}")]
    Worker(#[from] tokio::task::JoinError),
    #[error("ledger manifest serialization failed")]
    Serialization(#[from] serde_json::Error),
    #[error("LEDGER_MANIFEST_KEY must be 64 hexadecimal characters")]
    InvalidKey,
    #[error("anchor day must be a closed UTC date in YYYY-MM-DD format")]
    InvalidDay,
    #[error("ledger timestamp cannot be represented in the manifest")]
    InvalidTimestamp,
    #[error("database anchor has no matching signed record for {0:?} on {1}")]
    RegistryMismatch(RunKey, Date),
    #[error("verified run head is absent while anchoring")]
    IncompleteAnchor,
    #[error("prune did not delete the ledger and state rows it checked")]
    IncompletePrune,
    #[error(transparent)]
    Store(#[from] sqlx::Error),
    #[error(transparent)]
    Ledger(#[from] LedgerError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Ok,
    AnchorMissing,
    RunMissing,
    Pruned,
    Rewritten,
    Truncated,
    ManifestBroken,
    ChainBroken,
    RunReappeared,
}

#[derive(Debug, Serialize)]
struct RunReport {
    #[serde(flatten)]
    run: RunKey,
    outcome: Outcome,
    anchor: Option<Anchor>,
    observed_rows: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    seq: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retention_policy: Option<RetentionPolicy>,
}

impl RunReport {
    fn alarm(&self) -> bool {
        !matches!(self.outcome, Outcome::Ok | Outcome::Pruned)
    }
}

#[derive(Debug, Serialize)]
pub(super) struct Verification {
    manifest_tip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<Outcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    manifest_error: Option<String>,
    runs: Vec<RunReport>,
}

impl Verification {
    pub fn alarm(&self) -> bool {
        self.outcome.is_some() || self.runs.iter().any(RunReport::alarm)
    }
}

#[derive(Debug, Serialize)]
pub(super) struct AnchorDayReport {
    day: String,
    appended: usize,
    indexed: u64,
    manifest_tip: String,
    refused: Vec<RunReport>,
}

impl AnchorDayReport {
    pub fn alarm(&self) -> bool {
        !self.refused.is_empty()
    }
}

#[derive(Default)]
pub(super) struct VerifyScope {
    pub tenant: Option<String>,
    pub principal: Option<String>,
    pub run_id: Option<String>,
}

impl VerifyScope {
    fn contains(&self, key: &RunKey) -> bool {
        matches_filter(&self.tenant, &key.tenant_id)
            && matches_filter(&self.principal, &key.principal)
            && matches_filter(&self.run_id, &key.run_id)
    }
}

fn matches_filter(filter: &Option<String>, value: &str) -> bool {
    filter
        .as_deref()
        .is_none_or(|filter| filter == value)
}

impl AdminService {
    pub(super) async fn anchor_ledger_day(
        &self,
        actor: &Actor,
        config: &LedgerManifestConfig,
        day: Date,
        tenant: Option<&str>,
    ) -> Result<AnchorDayReport, AnchorError> {
        anchor_day(&self.pool, actor, config, day, tenant).await
    }

    pub(super) async fn verify_ledger_anchors(
        &self,
        path: PathBuf,
        key: SecretString,
        required_tip: Option<String>,
        scope: VerifyScope,
    ) -> Result<Verification, AnchorError> {
        verify(&self.pool, path, key, required_tip, scope).await
    }
}

pub(super) fn parse_day(value: &str) -> Result<Date, AnchorError> {
    Date::parse(value, &Iso8601::DATE)
        .ok()
        .filter(|day| value.len() == 10 && day.to_string() == value && day.year() >= 1)
        .ok_or(AnchorError::InvalidDay)
}

async fn snapshot(pool: &PgPool, read_only: bool) -> Result<LedgerTransaction<'_>, sqlx::Error> {
    let mut transaction = pool.begin().await?;
    let statement = if read_only {
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY"
    } else {
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ"
    };
    sqlx::query(statement)
        .execute(&mut *transaction)
        .await?;
    Ok(transaction)
}

fn timestamp(value: OffsetDateTime) -> Result<String, AnchorError> {
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&Rfc3339)
        .map_err(|_| AnchorError::InvalidTimestamp)
}

async fn anchor_day(
    pool: &PgPool,
    actor: &Actor,
    config: &LedgerManifestConfig,
    day: Date,
    tenant: Option<&str>,
) -> Result<AnchorDayReport, AnchorError> {
    let now = OffsetDateTime::now_utc();
    let tomorrow = day
        .next_day()
        .filter(|_| day < now.date())
        .ok_or(AnchorError::InvalidDay)?;
    let created_at = timestamp(
        OffsetDateTime::from_unix_timestamp_nanos(now.unix_timestamp_nanos() / 1_000 * 1_000)
            .map_err(|_| AnchorError::InvalidTimestamp)?,
    )?;
    let mut manifest = Manifest::open(config.path.clone(), config.key.clone(), true, None).await?;
    let mut transaction = snapshot(pool, true).await?;
    check_registry(&mut transaction, &manifest, tenant).await?;
    let runs: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT DISTINCT tenant_id, principal, run_id FROM call_ledger
         WHERE occurred_at >= $1 AND occurred_at < $2 AND ($3::text IS NULL OR tenant_id = $3)
         ORDER BY tenant_id, principal, run_id",
    )
    .bind(day.midnight().assume_utc())
    .bind(tomorrow.midnight().assume_utc())
    .bind(tenant)
    .fetch_all(&mut *transaction)
    .await?;

    let day_label = day.to_string();
    let mut records = Vec::new();
    let mut refused = Vec::new();
    for (tenant, principal, run_id) in runs {
        let run = RunKey::new(tenant, principal, run_id);
        let history = manifest.runs.get(&run);
        if history.is_some_and(|history| {
            history.anchors.contains_key(&day_label) && history.pruned.is_none()
        }) {
            continue;
        }
        let (report, row_hashes) = inspect_run(&mut transaction, &run, history, true).await?;
        if !matches!(report.outcome, Outcome::Ok | Outcome::AnchorMissing)
            || report.observed_rows == 0
        {
            refused.push(report);
            continue;
        }
        let head_hash = row_hashes
            .last()
            .or_else(|| history.and_then(|history| history.row_hashes.last()))
            .ok_or(AnchorError::IncompleteAnchor)?;
        records.push(Record::Anchor {
            anchor: Anchor {
                run,
                day: day_label.clone(),
                head_seq: report.observed_rows,
                head_hash: head_hash.clone(),
                row_count: report.observed_rows,
                created_at: created_at.clone(),
            },
            row_hashes,
        });
    }
    transaction.rollback().await?;

    let appended = records.len();
    manifest.append(records).await?;

    // The durable file is authoritative. A retry can index any signed lines
    // from this day which survived a database rollback or restore.
    let mut transaction = pool.begin().await?;
    let mut indexed = 0;
    for (run, history) in &manifest.runs {
        if tenant.is_some_and(|tenant| tenant != run.tenant_id) {
            continue;
        }
        if let Some(anchor) = history.anchors.get(&day_label) {
            indexed += index_anchor(&mut transaction, anchor, day).await?;
        }
    }
    if indexed > 0 {
        audit::insert(
            &mut transaction,
            actor,
            "ledger.anchor_day",
            &day_label,
            &serde_json::json!({"tenant_id": tenant}),
        )
        .await?;
    }
    transaction.commit().await?;
    Ok(AnchorDayReport {
        day: day_label,
        appended,
        indexed,
        manifest_tip: manifest.tip,
        refused,
    })
}

async fn index_anchor(
    transaction: &mut LedgerTransaction<'_>,
    anchor: &Anchor,
    day: Date,
) -> Result<u64, AnchorError> {
    let created_at = OffsetDateTime::parse(&anchor.created_at, &Rfc3339)
        .map_err(|_| AnchorError::InvalidTimestamp)?;
    let result = sqlx::query(
        "INSERT INTO ledger_anchors (tenant_id, principal, run_id, day, head_seq, head_hash, row_count, created_at)
         VALUES ($1, $2, $3, $4, $5, decode($6, 'hex'), $7, $8)
         ON CONFLICT DO NOTHING",
    ).bind(&anchor.run.tenant_id).bind(&anchor.run.principal).bind(&anchor.run.run_id)
        .bind(day).bind(anchor.head_seq).bind(&anchor.head_hash).bind(anchor.row_count).bind(created_at)
        .execute(&mut **transaction).await?;
    Ok(result.rows_affected())
}

async fn check_registry(
    transaction: &mut LedgerTransaction<'_>,
    manifest: &Manifest,
    tenant: Option<&str>,
) -> Result<(), AnchorError> {
    type AnchorRow = (
        String,
        String,
        String,
        Date,
        i64,
        String,
        i64,
        OffsetDateTime,
    );
    let rows: Vec<AnchorRow> = sqlx::query_as(
        "SELECT tenant_id, principal, run_id, day, head_seq, encode(head_hash, 'hex'), row_count, created_at
         FROM ledger_anchors WHERE ($1::text IS NULL OR tenant_id = $1)",
    ).bind(tenant).fetch_all(&mut **transaction).await?;
    for (tenant, principal, run_id, day, seq, hash, count, at) in rows {
        let run = RunKey::new(tenant, principal, run_id);
        let signed = manifest
            .runs
            .get(&run)
            .and_then(|history| history.anchors.get(&day.to_string()));
        let created_at = timestamp(at)?;
        if !signed.is_some_and(|anchor| {
            anchor.head_seq == seq
                && anchor.head_hash == hash
                && anchor.row_count == count
                && anchor.created_at == created_at
        }) {
            return Err(AnchorError::RegistryMismatch(run, day));
        }
    }
    Ok(())
}

async fn verify(
    pool: &PgPool,
    path: PathBuf,
    key: SecretString,
    required_tip: Option<String>,
    scope: VerifyScope,
) -> Result<Verification, AnchorError> {
    let manifest = match Manifest::open(path, key, false, required_tip).await {
        Ok(manifest) => manifest,
        Err(AnchorError::ManifestBusy) => return Err(AnchorError::ManifestBusy),
        Err(error) => {
            return Ok(Verification {
                manifest_tip: None,
                outcome: Some(Outcome::ManifestBroken),
                manifest_error: Some(error.to_string()),
                runs: Vec::new(),
            });
        }
    };
    let mut transaction = snapshot(pool, true).await?;
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT DISTINCT tenant_id, principal, run_id FROM call_ledger
         WHERE ($1::text IS NULL OR tenant_id = $1) AND ($2::text IS NULL OR principal = $2)
           AND ($3::text IS NULL OR run_id = $3)",
    )
    .bind(&scope.tenant)
    .bind(&scope.principal)
    .bind(&scope.run_id)
    .fetch_all(&mut *transaction)
    .await?;
    let mut runs: BTreeSet<_> = rows
        .into_iter()
        .map(|(tenant, principal, run_id)| RunKey::new(tenant, principal, run_id))
        .collect();
    runs.extend(
        manifest
            .runs
            .keys()
            .filter(|run| scope.contains(run))
            .cloned(),
    );
    let mut reports = Vec::with_capacity(runs.len());
    for run in runs {
        let (report, _) =
            inspect_run(&mut transaction, &run, manifest.runs.get(&run), false).await?;
        reports.push(report);
    }
    transaction.rollback().await?;
    Ok(Verification {
        manifest_tip: Some(manifest.tip),
        outcome: None,
        manifest_error: None,
        runs: reports,
    })
}

async fn inspect_run(
    transaction: &mut LedgerTransaction<'_>,
    run: &RunKey,
    history: Option<&History>,
    collect_suffix: bool,
) -> Result<(RunReport, Vec<String>), AnchorError> {
    let row_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM call_ledger WHERE tenant_id = $1 AND principal = $2 AND run_id = $3",
    )
    .bind(&run.tenant_id)
    .bind(&run.principal)
    .bind(&run.run_id)
    .fetch_one(&mut **transaction)
    .await?;
    let anchor = history.and_then(History::latest);
    let mut report = RunReport {
        run: run.clone(),
        outcome: Outcome::Ok,
        anchor: anchor.cloned(),
        observed_rows: row_count,
        seq: None,
        reason: None,
        retention_policy: history.and_then(|history| history.pruned.clone()),
    };
    if row_count == 0 {
        report.outcome = if report.retention_policy.is_some() {
            Outcome::Pruned
        } else {
            Outcome::RunMissing
        };
        return Ok((report, Vec::new()));
    }
    if report.retention_policy.is_some() {
        report.outcome = Outcome::RunReappeared;
        return Ok((report, Vec::new()));
    }
    if let Some(anchor) = anchor.filter(|anchor| row_count < anchor.row_count) {
        report.outcome = Outcome::Truncated;
        // For a pure tail removal this is the first absent sequence. A hole
        // in the middle is located by the regular chain walk instead.
        let contiguous: i64 = sqlx::query_scalar(
            "SELECT coalesce(min(position) FILTER (WHERE seq <> position), $4 + 1) FROM (
                SELECT seq, row_number() OVER (ORDER BY seq) AS position FROM call_ledger
                WHERE tenant_id = $1 AND principal = $2 AND run_id = $3
             ) rows",
        )
        .bind(&run.tenant_id)
        .bind(&run.principal)
        .bind(&run.run_id)
        .bind(row_count)
        .fetch_one(&mut **transaction)
        .await?;
        report.seq = Some(contiguous.min(anchor.head_seq));
        return Ok((report, Vec::new()));
    }
    if anchor.is_none() && !collect_suffix {
        report.outcome = Outcome::AnchorMissing;
        return Ok((report, Vec::new()));
    }

    let mut difference = None;
    let trusted = history.map_or(&[][..], |history| history.row_hashes.as_slice());
    let mut suffix = Vec::new();
    let walk = ledger::verify_run_rows(transaction, run, |row| {
        let index = usize::try_from(row.seq - 1).ok();
        if let Some(original) = index.and_then(|index| trusted.get(index)) {
            let mut expected = [0; 32];
            if hex::decode_to_slice(original, &mut expected).is_ok()
                && row.chain_hash.as_slice() != expected
            {
                difference.get_or_insert(row.seq);
            }
        } else if collect_suffix {
            suffix.push(hex::encode(&row.chain_hash));
        }
    })
    .await;
    match walk {
        Ok(ref walk) if let Some(ref breakage) = walk.broken => {
            report.outcome = Outcome::ChainBroken;
            report.seq = Some(difference.map_or(breakage.seq, |seq| seq.min(breakage.seq)));
            report.reason = Some(breakage.reason.clone());
        }
        Err(LedgerError::NotFound(_)) => {
            report.outcome = Outcome::ChainBroken;
            report.reason = Some("ledger rows have no run_state".to_owned());
        }
        Err(error) => return Err(error.into()),
        Ok(_) if let Some(seq) = difference => {
            report.outcome = Outcome::Rewritten;
            report.seq = Some(seq);
        }
        Ok(_) if anchor.is_none() => report.outcome = Outcome::AnchorMissing,
        Ok(_) => {}
    }
    Ok((report, suffix))
}
