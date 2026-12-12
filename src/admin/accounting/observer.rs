use std::time::Duration;

use serde_json::json;
use sqlx::{PgPool, Postgres, Transaction};
use time::OffsetDateTime;

use crate::{
    admin::{Actor, AdminError, AdminService, audit, quality::output::OutputAdapter},
    config::SecretString,
};

const PAGE_SIZE: i64 = 200;

impl AdminService {
    pub(super) async fn start_artifact_registration(
        &self,
        actor: &Actor,
    ) -> Result<serde_json::Value, AdminError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(AdminError::Store)?;
        let inserted: Option<String> = sqlx::query_scalar(
            "INSERT INTO artifact_registration_cutover DEFAULT VALUES
             ON CONFLICT DO NOTHING RETURNING started_at::text",
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(AdminError::Store)?;
        let started_at = if let Some(started_at) = inserted {
            audit::insert(
                &mut tx,
                actor,
                "artifact.start_registration",
                "runtime",
                &json!({
                    "started_at": started_at,
                }),
            )
            .await
            .map_err(AdminError::Store)?;
            started_at
        } else {
            sqlx::query_scalar("SELECT started_at::text FROM artifact_registration_cutover")
                .fetch_one(&mut *tx)
                .await
                .map_err(AdminError::Store)?
        };
        tx.commit()
            .await
            .map_err(AdminError::Store)?;
        Ok(json!({"started_at": started_at}))
    }
}

#[derive(Clone, sqlx::FromRow)]
struct Completion {
    id: String,
    tenant_id: String,
    subject: Option<String>,
    is_extraction: bool,
    /// `xid8` as text: the feed is ordered by commit order, not wall clock.
    writer_xid: String,
}

#[derive(sqlx::FromRow)]
pub(super) struct RegisteredArtifact {
    id: String,
    status: String,
    principal: String,
    batch_id: String,
}

pub(super) async fn lock_runtime_artifact(
    tx: &mut Transaction<'_, Postgres>,
    tenant: &str,
    job: &str,
) -> Result<Option<RegisteredArtifact>, AdminError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array($1::text, $2::text::uuid)::text, 83102))")
        .bind(tenant)
        .bind(job)
        .execute(&mut **tx)
        .await
        .map_err(AdminError::Store)?;
    let mut existing = sqlx::query_as(
        "SELECT id::text, status, principal, batch_id FROM artifacts
         WHERE tenant_id = $1 AND runtime_job_id = $2::text::uuid
           AND status IN ('produced', 'refused', 'escalated')
         LIMIT 2",
    )
    .bind(tenant)
    .bind(job)
    .fetch_all(&mut **tx)
    .await
    .map_err(AdminError::Store)?;
    if existing.len() > 1 {
        return Err(AdminError::Conflict {
            message: "multiple outcomes reference the same runtime job".to_owned(),
        });
    }
    Ok(existing.pop())
}

/// Completions registered per transaction. Small enough that a slow job does
/// not hold locks for a 200-row page, large enough to amortise the commit.
const REGISTER_BATCH: usize = 20;

/// Failed registrations are retried from memory next poll. Bounded so a
/// permanently broken row cannot grow the task without limit.
const MAX_REGISTRATION_RETRIES: usize = 1_000;

async fn register(pool: &PgPool, job: &Completion) -> Result<(), AdminError> {
    let mut tx = pool
        .begin()
        .await
        .map_err(AdminError::Store)?;
    register_in(&mut tx, job).await?;
    tx.commit()
        .await
        .map_err(AdminError::Store)
}

async fn register_batch(pool: &PgPool, jobs: &[Completion]) -> Result<(), AdminError> {
    let mut tx = pool
        .begin()
        .await
        .map_err(AdminError::Store)?;
    for job in jobs {
        register_in(&mut tx, job).await?;
    }
    tx.commit()
        .await
        .map_err(AdminError::Store)
}

async fn register_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job: &Completion,
) -> Result<(), AdminError> {
    let existing = lock_runtime_artifact(tx, &job.tenant_id, &job.id).await?;
    if let Some(existing) = &existing
        && existing.status != "produced"
    {
        return Err(AdminError::Conflict {
            message: "the runtime job already has a non-produced outcome".to_owned(),
        });
    }
    super::lock_artifact_period(tx, &job.tenant_id, false).await?;
    let created = existing.is_none();
    let run = &job.id;
    let artifact = if let Some(existing) = existing {
        existing
    } else {
        let principal = job.subject.as_ref().map_or_else(
            || "runtime:unknown".to_owned(),
            |subject| format!("oauth:{subject}"),
        );
        sqlx::query_as(
            "INSERT INTO artifacts (tenant_id, principal, batch_id, kind, status,
                produced_at, external_ref, runtime_job_id)
             VALUES ($1, $2, $3, $4, 'produced', clock_timestamp(), $3, $5::text::uuid)
             RETURNING id::text, status, principal, batch_id",
        )
        .bind(&job.tenant_id)
        .bind(principal)
        .bind(run)
        .bind(OutputAdapter::for_extraction(job.is_extraction).kind())
        .bind(run)
        .fetch_one(&mut **tx)
        .await
        .map_err(AdminError::Store)?
    };
    // Serialize with whole-run pruning. A copied attempt and its artifact
    // become visible together, including when another observer is retrying.
    sqlx::query(
        "SELECT 1 FROM run_state
         WHERE tenant_id = $1 AND principal = $2 AND run_id = $3 FOR SHARE",
    )
    .bind(&job.tenant_id)
    .bind(&artifact.principal)
    .bind(run)
    .execute(&mut **tx)
    .await
    .map_err(AdminError::Store)?;
    let copied = sqlx::query(
        "INSERT INTO artifact_attempts
            (ledger_id, tenant_id, principal, run_id, seq, batch_id, artifact_id,
             occurred_at, decision, cost_micros, model_id, prompt_revision, policy_version)
         SELECT DISTINCT ON (ledger_id) ledger_id, tenant_id, principal, run_id, seq, $4, $5::text::uuid, occurred_at,
                decision, cost_micros, model_id, prompt_revision, policy_version
         FROM artifact_attempt_sources WHERE tenant_id = $1 AND principal = $2 AND run_id = $3
         ORDER BY ledger_id, preference
         ON CONFLICT (ledger_id) DO UPDATE SET artifact_id = EXCLUDED.artifact_id
         WHERE artifact_attempts.artifact_id IS NULL AND
               (artifact_attempts.tenant_id, artifact_attempts.principal,
                artifact_attempts.run_id, artifact_attempts.batch_id) =
               (EXCLUDED.tenant_id, EXCLUDED.principal, EXCLUDED.run_id, EXCLUDED.batch_id)",
    )
    .bind(&job.tenant_id)
    .bind(&artifact.principal)
    .bind(run)
    .bind(&artifact.batch_id)
    .bind(&artifact.id)
    .execute(&mut **tx)
    .await
    .map_err(AdminError::Store)?
    .rows_affected();
    if created || copied > 0 {
        audit::insert(
            tx,
            &Actor::local("runtime-artifact-observer"),
            if created {
                "artifact.register"
            } else {
                "artifact.sync_attempts"
            },
            &artifact.id,
            &json!({"tenant_id": job.tenant_id, "runtime_job_id": job.id}),
        )
        .await
        .map_err(AdminError::Store)?;
    }

    Ok(())
}

async fn completion_page(
    runtime: &PgPool,
    started_at: OffsetDateTime,
    after: Option<(String, String)>,
) -> Result<Vec<Completion>, sqlx::Error> {
    let (xid, id) = after.unzip();
    sqlx::query_as(
        "SELECT j.id::text, j.tenant_id, j.subject, j.is_extraction,
                j.writer_xid::text AS writer_xid
         FROM output_completion_feed j
         WHERE j.completed_at >= $1
           AND ($2::text IS NULL
                OR (j.writer_xid, j.id) > ($2::text::xid8, $3::text::uuid))
           -- Only commit-ordered rows: every transaction with a lower id has
           -- finished, so a slow writer cannot commit behind the cursor.
           AND j.writer_xid < pg_snapshot_xmin(pg_current_snapshot())
         ORDER BY j.writer_xid, j.id LIMIT $4",
    )
    .bind(started_at)
    .bind(xid)
    .bind(id)
    .bind(PAGE_SIZE)
    .fetch_all(runtime)
    .await
}

pub(crate) fn spawn(
    gateway: PgPool,
    url: &SecretString,
) -> Result<tokio::task::JoinHandle<()>, sqlx::Error> {
    let runtime = crate::db::runtime_read_pool(url)?;
    Ok(tokio::spawn(async move {
        let started_at = loop {
            match sqlx::query_scalar("SELECT started_at FROM artifact_registration_cutover")
                .fetch_optional(&gateway)
                .await
            {
                Ok(Some(started_at)) => break started_at,
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "could not read the artifact registration cutover")
                }
            }
            tokio::time::sleep(Duration::from_secs(15)).await;
        };
        let mut cursor = None;
        // A completion whose registration failed. Retried from memory each
        // poll; the cursor still advances so one bad row cannot block billing
        // for every later completion.
        let mut retry: Vec<Completion> = Vec::new();

        loop {
            if !retry.is_empty() {
                let mut still = Vec::with_capacity(retry.len());

                for job in retry.drain(..) {
                    if let Err(error) = register(&gateway, &job).await {
                        tracing::warn!(
                            %error,
                            job_id = %job.id,
                            "runtime artifact registration still failing"
                        );
                        if still.len() < MAX_REGISTRATION_RETRIES {
                            still.push(job);
                        } else {
                            tracing::error!(
                                job_id = %job.id,
                                "dropping a completion after repeated registration failures"
                            );
                        }
                    }
                }

                retry = still;
            }

            match completion_page(&runtime, started_at, cursor.clone()).await {
                Ok(jobs) => {
                    cursor = jobs
                        .last()
                        .map(|job| (job.writer_xid.clone(), job.id.clone()));

                    for chunk in jobs.chunks(REGISTER_BATCH) {
                        if let Err(error) = register_batch(&gateway, chunk).await {
                            // One bad completion must not discard the rest of
                            // the chunk; replay each job in its own
                            // transaction, which is the old behaviour.
                            tracing::warn!(
                                %error,
                                rows = chunk.len(),
                                "artifact registration batch failed; retrying individually"
                            );
                            for job in chunk {
                                if let Err(error) = register(&gateway, job).await {
                                    tracing::warn!(
                                        %error,
                                        job_id = %job.id,
                                        "runtime artifact registration failed"
                                    );
                                    if retry.len() < MAX_REGISTRATION_RETRIES {
                                        retry.push(job.clone());
                                    }
                                }
                            }
                        }
                    }

                    if jobs.len() == PAGE_SIZE as usize {
                        tokio::task::yield_now().await;
                        continue;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "could not read the runtime completion feed")
                }
            }
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
    }))
}

#[cfg(test)]
mod tests;
