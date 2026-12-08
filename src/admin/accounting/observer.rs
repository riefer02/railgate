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

#[derive(sqlx::FromRow)]
struct Completion {
    id: String,
    tenant_id: String,
    subject: Option<String>,
    completed_at: OffsetDateTime,
    is_extraction: bool,
}

#[derive(sqlx::FromRow)]
pub(super) struct RegisteredArtifact {
    id: String,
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
        "SELECT id::text, principal, batch_id FROM artifacts
         WHERE tenant_id = $1 AND runtime_job_id = $2::text::uuid AND status = 'produced'
         LIMIT 2",
    )
    .bind(tenant)
    .bind(job)
    .fetch_all(&mut **tx)
    .await
    .map_err(AdminError::Store)?;
    if existing.len() > 1 {
        return Err(AdminError::Conflict {
            message: "multiple produced artifacts reference the same runtime job".to_owned(),
        });
    }
    Ok(existing.pop())
}

/// Completions registered per transaction. Small enough that a slow job does
/// not hold locks for a 200-row page, large enough to amortise the commit.
const REGISTER_BATCH: usize = 20;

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
             RETURNING id::text, principal, batch_id",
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
    after: Option<(OffsetDateTime, String)>,
) -> Result<Vec<Completion>, sqlx::Error> {
    let (at, id) = after.unzip();
    sqlx::query_as(
        "SELECT j.id::text, j.tenant_id, j.subject, j.completed_at, j.is_extraction
         FROM output_completion_feed j
         WHERE j.completed_at >= $1 AND
               ($2::timestamptz IS NULL OR (j.completed_at, j.id) > ($2, $3::text::uuid))
         ORDER BY j.completed_at, j.id LIMIT $4",
    )
    .bind(started_at)
    .bind(at)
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
        loop {
            match completion_page(&runtime, started_at, cursor.clone()).await {
                Ok(jobs) => {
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
                                }
                            }
                        }
                    }
                    cursor = jobs
                        .last()
                        .map(|job| (job.completed_at, job.id.clone()));
                    if jobs.len() == PAGE_SIZE as usize {
                        tokio::task::yield_now().await;
                        continue;
                    }
                    // Rescan from the beginning. A transaction that commits
                    // late can have a timestamp behind the previous cursor.
                    cursor = None;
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
