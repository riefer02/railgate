//! The Postgres job store. One owner for the `jobs` table; no other module
//! queries it.

use std::time::Duration;

use async_trait::async_trait;
use sqlx::{
    Executor as _, PgPool, Postgres, Row,
    migrate::{Migrate as _, MigrateError, Migrator},
    types::Json,
};
use uuid::Uuid;

use super::{
    COLUMNS, Cancellation, Claim, JobCreation, JobOpsSummary, JobStore, QueueAges, StoreError,
    row_to_job,
};
use crate::domain::{Job, JobState, NewJob, Progress, Transition};

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

fn count(row: &sqlx::postgres::PgRow, name: &str) -> Result<u64, StoreError> {
    let value: i64 = row.try_get(name)?;
    Ok(u64::try_from(value).unwrap_or(0))
}

#[derive(Clone)]
pub struct PgJobStore {
    pool: PgPool,
    tenant_job_limit: u32,
    tenant_running_limit: u32,
}

impl PgJobStore {
    pub fn new(pool: PgPool) -> Self {
        Self::with_tenant_job_limit(pool, crate::config::DEFAULT_TENANT_JOB_LIMIT)
    }

    pub fn with_tenant_job_limit(pool: PgPool, tenant_job_limit: u32) -> Self {
        Self {
            pool,
            tenant_job_limit,
            tenant_running_limit: crate::config::DEFAULT_TENANT_RUNNING_LIMIT.min(tenant_job_limit),
        }
    }

    pub fn with_tenant_running_limit(mut self, limit: u32) -> Self {
        self.tenant_running_limit = limit;
        self
    }

    /// Embeds `runtime/migrations` at build time and applies what is pending.
    pub async fn migrate(pool: &PgPool) -> Result<(), MigrateError> {
        // Backfills have a larger statement budget than API requests. Closing
        // this session keeps the migration settings out of the serving pool.
        let mut connection = pool.acquire().await?.detach();
        sqlx::raw_sql("SET statement_timeout = '5min'; SET lock_timeout = '5s'")
            .execute(&mut connection)
            .await?;
        MIGRATOR.run(&mut connection).await
    }

    pub async fn verify_schema(pool: &PgPool) -> Result<(), MigrateError> {
        let mut transaction = pool.begin().await?;
        transaction
            .execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await?;
        let connection = &mut *transaction;
        if let Some(dirty) = connection
            .dirty_version("_sqlx_migrations")
            .await?
        {
            return Err(MigrateError::Dirty(dirty));
        }
        let applied = connection
            .list_applied_migrations("_sqlx_migrations")
            .await?;
        let mut expected = MIGRATOR
            .iter()
            .filter(|entry| entry.migration_type.is_up_migration());
        for actual in applied {
            let entry = expected
                .next()
                .filter(|entry| entry.version == actual.version)
                .ok_or(MigrateError::VersionMissing(actual.version))?;
            if entry.checksum != actual.checksum {
                return Err(MigrateError::VersionMismatch(actual.version));
            }
        }
        if let Some(entry) = expected.next() {
            return Err(MigrateError::VersionNotPresent(entry.version));
        }
        transaction.commit().await?;
        Ok(())
    }
}

impl PgJobStore {
    /// The one insert path for a job. Runs inside the caller's transaction so
    /// admission can add the action and approval rows atomically. `created` is
    /// false when idempotency matched an existing job; the caller must not
    /// create a second approval.
    pub(crate) async fn create_in(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        new: &NewJob,
        state: JobState,
        tenant_job_limit: u32,
    ) -> Result<JobCreation, StoreError> {
        let id = Uuid::new_v4();
        let actor = new
            .actor
            .as_ref()
            .map(serde_json::to_value)
            .transpose()?
            .map(Json);

        let idempotency_key = new
            .idempotency
            .as_ref()
            .map(|idempotency| idempotency.key.as_str());
        let request_hash = new
            .idempotency
            .as_ref()
            .map(|idempotency| idempotency.request_hash.to_vec());

        // The cap includes running, delayed, and awaiting-approval jobs. All
        // other transitions can only preserve or lower this count. Admission
        // serializes per tenant across replicas, including the approval path.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 270391842))")
            .bind(&new.tenant_id)
            .execute(&mut **transaction)
            .await?;
        // The claim selects tenants from this table. Admission is the one place
        // a tenant first has queued work, so it is the one place a row must
        // appear before a worker can see it. Idempotent and index-only.
        sqlx::query(
            "INSERT INTO tenant_running (tenant_id) VALUES ($1)
             ON CONFLICT (tenant_id) DO NOTHING",
        )
        .bind(&new.tenant_id)
        .execute(&mut **transaction)
        .await?;
        let at_capacity: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM jobs
                WHERE tenant_id = $1 AND state IN ('queued', 'running', 'awaiting_approval')
                OFFSET $2 LIMIT 1
             ) AND NOT EXISTS (
                SELECT 1 FROM jobs
                WHERE tenant_id = $1 AND subject = $3 AND idempotency_key = $4
             )",
        )
        .bind(&new.tenant_id)
        .bind(i64::from(tenant_job_limit.saturating_sub(1)))
        .bind(&new.subject)
        .bind(idempotency_key)
        .fetch_one(&mut **transaction)
        .await?;
        if at_capacity {
            return Err(StoreError::TenantJobLimit);
        }

        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO jobs
             (id, tenant_id, job_type, state, customer_id, subject, actor,
              parent_request_id, parent_trace_id, parent_span_id, parent_trace_flags,
              input, idempotency_key, request_hash, admitted_scopes, provenance,
              gateway_request_id)
             VALUES ($1, $2, $3, $14, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $15, $16, $17)
             ON CONFLICT (tenant_id, subject, idempotency_key)
                 WHERE idempotency_key IS NOT NULL
                 DO NOTHING
             RETURNING {COLUMNS}"
        )))
        .bind(id)
        .bind(&new.tenant_id)
        .bind(&new.job_type)
        .bind(&new.customer_id)
        .bind(&new.subject)
        .bind(actor)
        .bind(&new.parent_request_id)
        .bind(&new.parent_trace_id)
        .bind(&new.parent_span_id)
        .bind(new.parent_trace_flags.map(i16::from))
        .bind(Json(&new.input))
        .bind(idempotency_key)
        .bind(request_hash.clone())
        .bind(state.as_str())
        .bind(&new.admitted_scopes)
        .bind(new.provenance.as_ref().map(Json))
        .bind(&new.gateway_request_id)
        .fetch_optional(&mut **transaction)
        .await?;

        if let Some(row) = row {
            return Ok(JobCreation {
                job: row_to_job(&row)?,
                created: true,
            });
        }

        let Some(idempotency_key) = idempotency_key else {
            return Err(StoreError::Store(sqlx::Error::Protocol(
                "insert returned no row without an idempotency key".to_owned(),
            )));
        };

        let existing = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS}, request_hash FROM jobs
             WHERE tenant_id = $1 AND subject = $2 AND idempotency_key = $3"
        )))
        .bind(&new.tenant_id)
        .bind(&new.subject)
        .bind(idempotency_key)
        .fetch_optional(&mut **transaction)
        .await?
        .ok_or_else(|| {
            StoreError::Store(sqlx::Error::Protocol(
                "idempotent insert conflicted but no row was found".to_owned(),
            ))
        })?;

        let stored_hash: Option<Vec<u8>> = existing.try_get("request_hash")?;
        let job = row_to_job(&existing)?;
        if stored_hash.as_deref() == request_hash.as_deref() && job.customer_id == new.customer_id {
            Ok(JobCreation {
                job,
                created: false,
            })
        } else {
            Err(StoreError::IdempotencyConflict)
        }
    }
}

#[async_trait]
impl JobStore for PgJobStore {
    async fn create_with_status(&self, new: NewJob) -> Result<JobCreation, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let outcome = Self::create_in(
            &mut transaction,
            &new,
            JobState::Queued,
            self.tenant_job_limit,
        )
        .await?;
        transaction.commit().await?;

        Ok(outcome)
    }

    async fn get(&self, tenant_id: &str, id: Uuid) -> Result<Job, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM jobs WHERE tenant_id = $1 AND id = $2"
        )))
        .bind(tenant_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        row.as_ref()
            .map(row_to_job)
            .transpose()?
            .ok_or(StoreError::NotFound)
    }

    async fn cancel(&self, tenant_id: &str, id: Uuid) -> Result<Cancellation, StoreError> {
        // One statement: a claim that races with the cancel either wins the
        // state transition or is cancelled, never a spurious 409.
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs
             SET state = 'cancelled', claimed_by = NULL, lease_expires_at = NULL,
                 updated_at = now()
             WHERE tenant_id = $1 AND id = $2 AND state IN ('queued', 'running', 'awaiting_approval')
             RETURNING {COLUMNS}"
        )))
        .bind(tenant_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = row {
            return Ok(Cancellation {
                job: row_to_job(&row)?,
                transitioned: true,
            });
        }

        let job = self.get(tenant_id, id).await?;
        if job.state.is_terminal() {
            Ok(Cancellation {
                job,
                transitioned: false,
            })
        } else {
            Err(StoreError::Conflict {
                from: job.state,
                to: JobState::Cancelled,
            })
        }
    }

    async fn claim_next(
        &self,
        worker_id: &str,
        lease: Duration,
    ) -> Result<Option<Job>, StoreError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;

        // Candidates come from the counter, never from the queue: each tenant
        // with capacity contributes at most its oldest runnable job. A
        // saturated tenant is skipped by the join, so a full fleet does not
        // walk the backlog (ADR 0019). The per-tenant probe is one index scan.
        //
        // The window is what makes a fleet busy. With a single candidate every
        // idle worker races for the same tenant and all but one lose the lock,
        // so a deployment with eight free slots still claims one job per wake.
        // A worker takes the oldest job among the tenants it can lock, which
        // keeps per-tenant FIFO and bounded cross-tenant reordering.
        const CANDIDATE_WINDOW: i64 = 8;
        let candidates: Vec<(String, Uuid)> = sqlx::query_as(
            "SELECT q.tenant_id, q.id
             FROM tenant_running t
             JOIN LATERAL (
                 SELECT j.id, j.tenant_id, j.created_at
                 FROM jobs j
                 WHERE j.tenant_id = t.tenant_id
                   AND j.state = 'queued'
                   AND (j.retry_at IS NULL OR j.retry_at <= now())
                 ORDER BY j.created_at, j.id
                 LIMIT 1
             ) q ON true
             WHERE t.running < $1
             ORDER BY q.created_at, q.id
             LIMIT $2",
        )
        .bind(i64::from(self.tenant_running_limit))
        .bind(CANDIDATE_WINDOW)
        .fetch_all(&mut *transaction)
        .await?;

        for (tenant, id) in candidates {
            // The counter is a candidate filter, not the authority. Capacity
            // can move between the join and the claim, and a restored counter
            // can be stale, so the last slot is still decided by the exact
            // count below. The lock is `try_`: a worker that loses the race
            // moves on instead of queueing behind another worker's commit.
            // Blocking here serialises every claim for a tenant across its
            // commit, which measured 8x worse on a single tenant (ADR 0019).
            let acquired: bool = sqlx::query_scalar(
                "SELECT pg_try_advisory_xact_lock(hashtextextended($1, 371846980))",
            )
            .bind(&tenant)
            .fetch_one(&mut *transaction)
            .await?;
            if !acquired {
                continue;
            }

            // This update is what makes the job `running`; the trigger
            // increments the counter in the same transaction. The `NOT EXISTS`
            // count is the authoritative cap: one index scan bounded by the
            // tenant's running limit, so it cannot drift with the derived
            // table. A job that left the queue since the candidate read simply
            // writes nothing.
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE jobs
                 SET state = 'running', claimed_by = $1,
                     attempts = attempts + 1,
                     lease_id = lease_id + 1,
                     lease_expires_at = now() + ($2::bigint * interval '1 millisecond'),
                     retry_at = NULL,
                     updated_at = now()
                 WHERE tenant_id = $3 AND id = $4 AND state = 'queued'
                   AND NOT EXISTS (
                       SELECT 1 FROM jobs
                       WHERE tenant_id = $3 AND state = 'running'
                       OFFSET $5 LIMIT 1
                   )
                 RETURNING {COLUMNS}"
            )))
            .bind(worker_id)
            .bind(i64::try_from(lease.as_millis()).unwrap_or(i64::MAX))
            .bind(&tenant)
            .bind(id)
            .bind(i64::from(
                self.tenant_running_limit
                    .saturating_sub(1),
            ))
            .fetch_optional(&mut *transaction)
            .await?;
            if let Some(row) = row {
                let job = row_to_job(&row).map_err(StoreError::from)?;
                transaction.commit().await?;
                return Ok(Some(job));
            }
        }

        transaction.commit().await?;
        Ok(None)
    }

    async fn requeue_expired(&self) -> Result<u64, StoreError> {
        let result = sqlx::query(
            "UPDATE jobs
             SET state = 'queued', claimed_by = NULL, lease_expires_at = NULL,
                 updated_at = now()
             WHERE state = 'running'
               AND lease_expires_at IS NOT NULL
               AND lease_expires_at < now()",
        )
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected())
    }

    async fn transition(
        &self,
        tenant_id: &str,
        id: Uuid,
        next: Transition,
    ) -> Result<Job, StoreError> {
        self.transition_inner(tenant_id, id, next, None)
            .await
    }

    async fn renew_claimed(
        &self,
        tenant_id: &str,
        id: Uuid,
        lease: Duration,
        claim: &Claim,
    ) -> Result<(), StoreError> {
        let result = sqlx::query(
            "UPDATE jobs
             SET lease_expires_at = now() + ($3::bigint * interval '1 millisecond'),
                 updated_at = now()
             WHERE tenant_id = $1 AND id = $2 AND state = 'running'
               AND claimed_by = $4 AND lease_id = $5",
        )
        .bind(tenant_id)
        .bind(id)
        .bind(i64::try_from(lease.as_millis()).unwrap_or(i64::MAX))
        .bind(&claim.worker_id)
        .bind(claim.lease_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(StoreError::LeaseLost);
        }

        Ok(())
    }

    async fn retry_claimed(
        &self,
        tenant_id: &str,
        id: Uuid,
        delay: Duration,
        error: crate::domain::JobError,
        claim: &Claim,
    ) -> Result<Job, StoreError> {
        let seconds = i64::try_from(delay.as_secs().min(3600)).unwrap_or(3600);
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs
             SET state = 'queued', claimed_by = NULL, lease_expires_at = NULL,
                 error_code = $3, error_message = $4,
                 retry_at = now() + ($5::bigint * interval '1 second'),
                 updated_at = now()
             WHERE tenant_id = $1 AND id = $2 AND state = 'running'
               AND claimed_by = $6 AND lease_id = $7
             RETURNING {COLUMNS}"
        )))
        .bind(tenant_id)
        .bind(id)
        .bind(&error.code)
        .bind(&error.message)
        .bind(seconds)
        .bind(&claim.worker_id)
        .bind(claim.lease_id)
        .fetch_optional(&self.pool)
        .await?;

        row.as_ref()
            .map(row_to_job)
            .transpose()?
            .ok_or(StoreError::LeaseLost)
    }

    async fn checkpoint_claimed(
        &self,
        tenant_id: &str,
        id: Uuid,
        progress: Progress,
        checkpoint: serde_json::Value,
        claim: &Claim,
    ) -> Result<Job, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs
             SET progress = $3, checkpoint = $4, updated_at = now()
             WHERE tenant_id = $1 AND id = $2 AND state = 'running'
               AND claimed_by = $5 AND lease_id = $6
             RETURNING {COLUMNS}"
        )))
        .bind(tenant_id)
        .bind(id)
        .bind(Json(progress))
        .bind(Json(checkpoint))
        .bind(&claim.worker_id)
        .bind(claim.lease_id)
        .fetch_optional(&self.pool)
        .await?;

        row.as_ref()
            .map(row_to_job)
            .transpose()?
            .ok_or(StoreError::LeaseLost)
    }

    async fn transition_claimed(
        &self,
        tenant_id: &str,
        id: Uuid,
        next: Transition,
        claim: &Claim,
    ) -> Result<Job, StoreError> {
        self.transition_inner(tenant_id, id, next, Some(claim))
            .await
    }

    async fn prune_terminal(
        &self,
        retention: Duration,
        approval_retention: Option<Duration>,
    ) -> Result<u64, StoreError> {
        // `updated_at` is written by the database; compare it to the database
        // clock so replica skew cannot prune early.
        let seconds = retention
            .as_secs()
            .min(100 * 365 * 86_400);
        let approval_seconds = approval_retention
            .map(|retention| {
                retention
                    .as_secs()
                    .min(100 * 365 * 86_400)
            })
            .map(|seconds| i64::try_from(seconds).unwrap_or(i64::MAX));
        let mut transaction = self.pool.begin().await?;
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(43521986311500)")
            .fetch_one(&mut *transaction)
            .await?;
        if !acquired {
            transaction.commit().await?;
            return Ok(0);
        }
        let result = sqlx::query(
            "WITH expired AS (
              SELECT id FROM jobs
              WHERE state IN ('succeeded', 'failed', 'cancelled', 'expired')
               AND updated_at < now() - ($1::bigint * interval '1 second')
               AND NOT EXISTS (
                   SELECT 1 FROM unresolved_approval_consumptions u WHERE u.job_id = jobs.id
               )
               AND NOT EXISTS (
                   SELECT 1 FROM approval_requests r
                   WHERE r.job_id = jobs.id
                     AND ($2::bigint IS NULL
                          OR GREATEST(
                              r.created_at,
                              COALESCE((SELECT max(decided_at) FROM approval_decisions
                                        WHERE approval_id = r.id), r.created_at),
                              COALESCE((SELECT max(decided_at) FROM approval_item_decisions
                                        WHERE approval_id = r.id), r.created_at),
                              COALESCE((SELECT max(happened_at) FROM approval_events
                                        WHERE approval_id = r.id), r.created_at),
                              COALESCE((SELECT max(consumed_at) FROM approval_consumptions
                                        WHERE approval_id = r.id), r.created_at)
                          ) > now() - ($2::bigint * interval '1 second'))
               )
              ORDER BY updated_at, id LIMIT $3 FOR UPDATE SKIP LOCKED
             )
             DELETE FROM jobs USING expired WHERE jobs.id = expired.id",
        )
        .bind(i64::try_from(seconds).unwrap_or(i64::MAX))
        .bind(approval_seconds)
        .bind(super::RETENTION_BATCH as i64)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(result.rows_affected())
    }

    async fn reconcile_slots(&self) -> Result<u64, StoreError> {
        // One statement, so the scan and the write cannot interleave with a
        // half-applied count. A claim that commits mid-statement can leave the
        // stored value one low or high until the next pass; the counter is a
        // fairness cap, not a safety boundary, and the next sweep converges.
        let result = sqlx::query(
            "WITH actual AS (
                 SELECT tenant_id,
                        count(*) FILTER (WHERE state = 'running')::int AS running
                 FROM jobs
                 WHERE state IN ('queued', 'running')
                 GROUP BY tenant_id
             )
             INSERT INTO tenant_running (tenant_id, running)
             SELECT tenant_id, running FROM actual
             ON CONFLICT (tenant_id) DO UPDATE
                 SET running = EXCLUDED.running, updated_at = now()
                 WHERE tenant_running.running IS DISTINCT FROM EXCLUDED.running",
        )
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    async fn queue_ages(&self) -> Result<QueueAges, StoreError> {
        let ages = sqlx::query_as(
            "WITH saturated AS (
                SELECT tenant_id FROM jobs WHERE state = 'running'
                GROUP BY tenant_id HAVING count(*) >= $1
             )
             SELECT COALESCE(EXTRACT(EPOCH FROM now() - min(q.created_at)), 0)::float8 AS queued_seconds,
                    COALESCE(EXTRACT(EPOCH FROM now() - min(greatest(q.created_at, q.retry_at))
                        FILTER (WHERE s.tenant_id IS NULL AND (q.retry_at IS NULL OR q.retry_at <= now()))), 0)::float8 AS runnable_seconds
             FROM jobs q LEFT JOIN saturated s USING (tenant_id) WHERE q.state = 'queued'",
        )
        .bind(i64::from(self.tenant_running_limit))
        .fetch_one(&self.pool)
        .await?;
        Ok(ages)
    }

    async fn ops_summary(&self) -> Result<JobOpsSummary, StoreError> {
        let row = sqlx::query(
            "WITH state_counts AS (
                SELECT state, count(*) AS n FROM jobs GROUP BY state
             ),
             active AS (
                SELECT count(DISTINCT tenant_id) AS n FROM jobs
                WHERE state IN ('queued', 'running', 'awaiting_approval')
             ),
             saturated AS (
                SELECT count(*) AS n FROM (
                    SELECT tenant_id FROM jobs WHERE state = 'running'
                    GROUP BY tenant_id HAVING count(*) >= $1
                ) s
             ),
             retrying AS (
                SELECT count(*) AS n FROM jobs
                WHERE state = 'queued' AND retry_at IS NOT NULL AND retry_at > now()
             )
             SELECT
                COALESCE((SELECT n FROM state_counts WHERE state = 'queued'), 0) AS queued,
                COALESCE((SELECT n FROM state_counts WHERE state = 'running'), 0) AS running,
                COALESCE((SELECT n FROM state_counts WHERE state = 'awaiting_approval'), 0) AS awaiting_approval,
                COALESCE((SELECT n FROM state_counts WHERE state = 'succeeded'), 0) AS succeeded,
                COALESCE((SELECT n FROM state_counts WHERE state = 'failed'), 0) AS failed,
                COALESCE((SELECT n FROM state_counts WHERE state = 'cancelled'), 0) AS cancelled,
                COALESCE((SELECT n FROM state_counts WHERE state = 'expired'), 0) AS expired,
                (SELECT n FROM active) AS active_tenants,
                (SELECT n FROM saturated) AS saturated_tenants,
                (SELECT n FROM retrying) AS retrying",
        )
        .bind(i64::from(self.tenant_running_limit))
        .fetch_one(&self.pool)
        .await?;

        Ok(JobOpsSummary {
            queued: count(&row, "queued")?,
            running: count(&row, "running")?,
            awaiting_approval: count(&row, "awaiting_approval")?,
            succeeded: count(&row, "succeeded")?,
            failed: count(&row, "failed")?,
            cancelled: count(&row, "cancelled")?,
            expired: count(&row, "expired")?,
            retrying: count(&row, "retrying")?,
            active_tenants: count(&row, "active_tenants")?,
            saturated_tenants: count(&row, "saturated_tenants")?,
        })
    }

    async fn ping(&self) -> Result<(), StoreError> {
        sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(&self.pool)
            .await?;

        Ok(())
    }
}

impl PgJobStore {
    async fn transition_inner(
        &self,
        tenant_id: &str,
        id: Uuid,
        next: Transition,
        claim: Option<&Claim>,
    ) -> Result<Job, StoreError> {
        let current = self.get(tenant_id, id).await?;
        let Transition {
            state,
            outcome,
            error,
            progress,
        } = next;

        if !current.state.can_transition(state) {
            return Err(StoreError::Conflict {
                from: current.state,
                to: state,
            });
        }

        let error_code = error
            .as_ref()
            .map(|error| error.code.as_str());
        let error_message = error
            .as_ref()
            .map(|error| error.message.as_str());
        let progress = progress.map(Json);
        let worker_id = claim.map(|claim| claim.worker_id.as_str());
        let lease_id = claim
            .map(|claim| claim.lease_id)
            .unwrap_or(0);

        // `state = $8` is the transition CAS; `$9`/`$10` fence the writer to
        // the claim it still owns. A stale worker gets `LeaseLost`, not a
        // conflict it might retry.
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs
             SET state = $3,
                 outcome = COALESCE($4, outcome),
                 error_code = $5,
                 error_message = $6,
                 progress = COALESCE($7, progress),
                 claimed_by = CASE
                     WHEN $3 IN ('succeeded', 'failed', 'cancelled', 'expired',
                                 'queued', 'awaiting_approval')
                     THEN NULL ELSE claimed_by
                 END,
                 lease_expires_at = CASE
                     WHEN $3 IN ('succeeded', 'failed', 'cancelled', 'expired',
                                 'queued', 'awaiting_approval')
                     THEN NULL ELSE lease_expires_at
                 END,
                 updated_at = now()
             WHERE tenant_id = $1 AND id = $2 AND state = $8
               AND ($9::text IS NULL OR (claimed_by = $9 AND lease_id = $10))
             RETURNING {COLUMNS}"
        )))
        .bind(tenant_id)
        .bind(id)
        .bind(state.as_str())
        .bind(outcome.as_deref())
        .bind(error_code)
        .bind(error_message)
        .bind(progress)
        .bind(current.state.as_str())
        .bind(worker_id)
        .bind(lease_id)
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(row) => Ok(row_to_job(&row)?),
            None if claim.is_some() => Err(StoreError::LeaseLost),
            None => {
                // Distinguish a lost race from a vanished job. Re-reading is
                // cheaper than guessing, and the caller sees a conflict.
                let latest = self.get(tenant_id, id).await?;
                Err(StoreError::Conflict {
                    from: latest.state,
                    to: state,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;
    use sqlx::{
        Connection as _,
        postgres::{PgConnectOptions, PgConnection, PgPoolOptions},
    };
    use tokio::sync::Mutex;

    use super::*;
    use time::OffsetDateTime;

    use crate::domain::{
        ActionIntent, Actor, ApprovalError, ApprovalMode, Decision, Idempotency, RiskClass,
    };
    use crate::store::approval::{
        AdmissionStore, ApprovalSpec, ApprovalStore, ApprovalStoreError, NewApproval,
        PgApprovalStore,
    };

    async fn with_test_pool(test: impl AsyncFnOnce(PgPool)) {
        let Ok(url) = std::env::var("RUNTIME_DATABASE_URL") else {
            eprintln!("skipping: RUNTIME_DATABASE_URL is not set");
            return;
        };

        // Advisory locks are shared across schemas in one database.
        static DATABASE_TEST_LOCK: Mutex<()> = Mutex::const_new(());
        let _guard = DATABASE_TEST_LOCK.lock().await;

        let options = url
            .parse::<PgConnectOptions>()
            .expect("runtime database URL");
        let mut setup = PgConnection::connect_with(&options)
            .await
            .expect("connect RUNTIME_DATABASE_URL");
        let schema = format!("runtime_test_{}", Uuid::new_v4().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&mut setup)
            .await
            .expect("create test schema");

        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_lazy_with(options.options([("search_path", schema.as_str())]));
        let outcome = std::panic::AssertUnwindSafe(async {
            let search_path: Vec<String> =
                sqlx::query_scalar("SELECT current_schemas(false)::text[]")
                    .fetch_one(&pool)
                    .await
                    .expect("read test pool search path");
            assert_eq!(
                search_path,
                [schema.as_str()],
                "test pool must stay in its schema"
            );
            PgJobStore::migrate(&pool)
                .await
                .expect("runtime migrations");
            test(pool.clone()).await;
        })
        .catch_unwind()
        .await;

        pool.close().await;
        let cleanup = sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&mut setup)
            .await;
        if let Err(panic) = outcome {
            if let Err(error) = cleanup {
                eprintln!("could not remove runtime test schema {schema}: {error}");
            }
            std::panic::resume_unwind(panic);
        }
        cleanup.expect("drop runtime test schema");
    }

    macro_rules! postgres_tests {
        ($($name:ident),+ $(,)?) => {
            mod database {
                $(
                    #[tokio::test]
                    async fn $name() {
                        super::with_test_pool(super::$name).await;
                    }
                )+
            }
        };
    }

    postgres_tests!(
        provenance_queries_read_the_admitted_revision_from_postgres,
        a_busy_tenant_cannot_claim_every_worker,
        retention_releases_the_lock_between_bounded_batches,
        tenant_capacity_is_shared_by_concurrent_admission_paths,
        approval_feed_resumes_after_the_request_and_waits_for_older_transactions,
        an_approval_round_trips_and_is_consumed_once_per_attempt,
        admission_and_approval_are_one_transaction,
        revocation_and_expiry_fail_the_job_atomically,
        a_lease_renewal_is_fenced_to_the_current_claim,
        a_checkpoint_is_fenced_to_the_current_claim,
        parking_a_running_job_creates_an_approval_and_releases_the_claim,
        cancellation_wins_the_job_state_but_revocation_is_still_recorded,
        a_manifest_item_denial_is_stored_and_blocks_consumption,
        a_job_round_trips_and_transitions,
        a_gateway_request_id_round_trips,
        an_idempotency_key_returns_the_original_job_or_conflicts,
        retention_removes_old_terminal_jobs,
        output_completions_survive_job_retention,
        approval_retention_keeps_the_job_past_job_retention,
        a_cancelled_consumption_is_retained_until_reconciled,
        an_expired_lease_returns_the_job_to_the_queue,
        a_stale_lease_cannot_write_the_terminal_state,
        the_tenant_counter_follows_running_transitions,
        reconcile_slots_repairs_a_stale_counter,
        a_restored_job_without_a_counter_row_is_repaired,
        a_claim_walks_past_a_contended_tenant,
        ops_summary_counts_current_state_and_saturation,
    );

    fn new_job(tenant: &str) -> NewJob {
        NewJob {
            job_type: "report.generate".to_owned(),
            input: serde_json::json!({"period": "2026-Q4"}),
            tenant_id: tenant.to_owned(),
            customer_id: Some("customer-1".to_owned()),
            subject: Some("user-1".to_owned()),
            actor: Some(Actor {
                sub: "runtime".to_owned(),
                iss: None,
            }),
            parent_request_id: Some("req-1".to_owned()),
            gateway_request_id: None,
            parent_trace_id: None,
            parent_span_id: None,
            parent_trace_flags: None,
            admitted_scopes: Vec::new(),
            provenance: None,
            idempotency: None,
        }
    }

    fn approval_spec() -> ApprovalSpec {
        ApprovalSpec {
            mode: ApprovalMode::Single,
            risk_classes: vec![RiskClass::ArtifactWrite],
            scopes: Vec::new(),
            requested_by: Actor {
                sub: "user-1".to_owned(),
                iss: None,
            },
            policy_version: "test".to_owned(),
            step_id: "job".to_owned(),
            target: None,
            expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
        }
    }

    async fn a_gateway_request_id_round_trips(pool: PgPool) {
        let store = PgJobStore::new(pool);
        let mut new = new_job("gateway-request");
        new.gateway_request_id = Some("gw-request-1".to_owned());

        let created = store.create(new).await.expect("create");
        let job = store
            .get(&created.tenant_id, created.id)
            .await
            .expect("get");

        assert_eq!(job.gateway_request_id.as_deref(), Some("gw-request-1"));
    }

    async fn provenance_queries_read_the_admitted_revision_from_postgres(pool: PgPool) {
        let store = PgJobStore::new(pool.clone());
        for revision in ["revision-1", "revision-2"] {
            let mut new = new_job("provenance");
            new.provenance = Some(crate::domain::job::Provenance {
                model_id: "executor".to_owned(),
                prompt_revision: revision.to_owned(),
                policy_version: "policy-1".to_owned(),
            });
            store.create(new).await.unwrap();
        }
        let revisions: Vec<String> = sqlx::query_scalar(
            "SELECT provenance->>'prompt_revision' FROM jobs
             WHERE tenant_id = 'provenance' ORDER BY provenance->>'prompt_revision'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(revisions, ["revision-1", "revision-2"]);
    }

    async fn a_busy_tenant_cannot_claim_every_worker(pool: PgPool) {
        let store = PgJobStore::new(pool.clone());
        for _ in 0..12 {
            store
                .create(new_job("busy"))
                .await
                .unwrap();
        }
        let quiet = store
            .create(new_job("quiet"))
            .await
            .unwrap();
        let workers = (0..12).map(|i| {
            let replica = PgJobStore::new(pool.clone());
            tokio::spawn(async move {
                replica
                    .claim_next(&format!("worker-{i}"), Duration::from_secs(60))
                    .await
                    .unwrap()
            })
        });
        for worker in workers.collect::<Vec<_>>() {
            worker.await.unwrap();
        }
        // A claim that races the final busy slot can retry on the next poll.
        for _ in 0..5 {
            store
                .claim_next("poll", Duration::from_secs(60))
                .await
                .unwrap();
        }
        let busy: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM jobs WHERE tenant_id = 'busy' AND state = 'running'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(busy, 4);
        assert_eq!(
            store
                .get("quiet", quiet.id)
                .await
                .unwrap()
                .state,
            JobState::Running
        );
        let ages = store.queue_ages().await.unwrap();
        assert!(ages.queued_seconds > 0.0);
        assert_eq!(
            ages.runnable_seconds, 0.0,
            "the only backlog belongs to a saturated tenant"
        );
    }

    async fn tenant_running_count(pool: &PgPool, tenant: &str) -> i32 {
        sqlx::query_scalar("SELECT running FROM tenant_running WHERE tenant_id = $1")
            .bind(tenant)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn the_tenant_counter_follows_running_transitions(pool: PgPool) {
        let store = PgJobStore::new(pool.clone());
        store
            .create(new_job("counted"))
            .await
            .unwrap();
        store
            .create(new_job("counted"))
            .await
            .unwrap();
        assert_eq!(tenant_running_count(&pool, "counted").await, 0);

        let first = store
            .claim_next("worker", Duration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tenant_running_count(&pool, "counted").await, 1);

        store
            .transition("counted", first.id, Transition::succeeded("ok"))
            .await
            .unwrap();
        assert_eq!(tenant_running_count(&pool, "counted").await, 0);

        let second = store
            .claim_next("worker", Duration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tenant_running_count(&pool, "counted").await, 1);

        store
            .cancel("counted", second.id)
            .await
            .unwrap();
        assert_eq!(
            tenant_running_count(&pool, "counted").await,
            0,
            "cancelling a running job must release its slot"
        );
    }

    async fn reconcile_slots_repairs_a_stale_counter(pool: PgPool) {
        let store = PgJobStore::new(pool.clone());
        store
            .create(new_job("drifted"))
            .await
            .unwrap();
        store
            .claim_next("worker", Duration::from_secs(60))
            .await
            .unwrap()
            .unwrap();

        // A restore or a manual write can leave the derived table behind.
        sqlx::query("UPDATE tenant_running SET running = 0 WHERE tenant_id = 'drifted'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(store.reconcile_slots().await.unwrap(), 1);
        assert_eq!(tenant_running_count(&pool, "drifted").await, 1);

        assert_eq!(
            store.reconcile_slots().await.unwrap(),
            0,
            "a consistent table is not rewritten"
        );
    }

    async fn a_restored_job_without_a_counter_row_is_repaired(pool: PgPool) {
        // A restore copies `jobs`; the derived table is a migration concern.
        // Until it is rebuilt the tenant is invisible to the claim, which is
        // exactly why startup and the sweep reconcile before workers rely on it.
        sqlx::query(
            "INSERT INTO jobs (id, tenant_id, job_type, state, input)
             VALUES (gen_random_uuid(), 'restored', 'report.generate', 'queued', '{}')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let store = PgJobStore::new(pool.clone());
        assert!(
            store
                .claim_next("worker", Duration::from_secs(60))
                .await
                .unwrap()
                .is_none(),
            "a tenant with no counter row is not a candidate"
        );

        assert_eq!(store.reconcile_slots().await.unwrap(), 1);
        assert!(
            store
                .claim_next("worker", Duration::from_secs(60))
                .await
                .unwrap()
                .is_some(),
            "the reconcile makes the restored tenant claimable"
        );
    }

    async fn a_claim_walks_past_a_contended_tenant(pool: PgPool) {
        // Eight tenants with work and as many concurrent claims. Each claim
        // should find a tenant it can lock; with a single candidate they would
        // all race for the same tenant and seven would come back empty.
        let store = PgJobStore::new(pool.clone());
        for tenant in 0..8 {
            for _ in 0..5 {
                store
                    .create(new_job(&format!("spread-{tenant}")))
                    .await
                    .unwrap();
            }
        }

        let claims = (0..8).map(|index| {
            let replica = PgJobStore::new(pool.clone());
            async move {
                replica
                    .claim_next(&format!("spread-worker-{index}"), Duration::from_secs(60))
                    .await
                    .unwrap()
            }
        });
        let claimed = futures_util::future::join_all(claims)
            .await
            .into_iter()
            .filter(Option::is_some)
            .count();
        assert_eq!(
            claimed, 8,
            "the candidate window must spread eight claims across eight tenants"
        );
    }

    async fn retention_releases_the_lock_between_bounded_batches(pool: PgPool) {
        PgJobStore::verify_schema(&pool)
            .await
            .unwrap();
        let store = PgJobStore::new(pool.clone());
        sqlx::query(
            "INSERT INTO jobs (id, tenant_id, job_type, state, input, updated_at)
             SELECT gen_random_uuid(), 'prune', 'read', 'cancelled', '{}'::jsonb, now() - interval '2 days'
             FROM generate_series(1, $1)",
        )
        .bind((super::super::RETENTION_BATCH + 1) as i32)
        .execute(&pool).await.unwrap();
        let mut lock = pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(43521986311500)")
            .execute(&mut *lock)
            .await
            .unwrap();
        let day = Duration::from_secs(86_400);
        assert_eq!(
            store
                .prune_terminal(day, None)
                .await
                .unwrap(),
            0
        );
        lock.commit().await.unwrap();
        assert_eq!(
            store
                .prune_terminal(day, None)
                .await
                .unwrap(),
            super::super::RETENTION_BATCH
        );
        assert_eq!(
            store
                .prune_terminal(day, None)
                .await
                .unwrap(),
            1
        );
    }

    async fn tenant_capacity_is_shared_by_concurrent_admission_paths(pool: PgPool) {
        let jobs = PgJobStore::with_tenant_job_limit(pool.clone(), 1);
        let approvals = PgApprovalStore::with_tenant_job_limit(pool, 1);
        let mut first = new_job("capacity");
        first.idempotency = Some(Idempotency {
            key: "first".to_owned(),
            request_hash: [1; 32],
        });
        let (ordinary, gated) = tokio::join!(
            jobs.create(first.clone()),
            approvals.create_with_approval(new_job("capacity"), approval_spec()),
        );
        let admitted = match (ordinary, gated) {
            (Ok(job), Err(crate::store::AdmissionError::Job(StoreError::TenantJobLimit))) => {
                assert_eq!(
                    jobs.create(first.clone())
                        .await
                        .expect("replay at capacity")
                        .id,
                    job.id
                );
                job
            }
            (Err(StoreError::TenantJobLimit), Ok((job, _))) => job,
            _ => panic!("exactly one admission must win"),
        };
        assert!(matches!(
            jobs.create(new_job("capacity")).await,
            Err(StoreError::TenantJobLimit)
        ));
        jobs.create(new_job("independent"))
            .await
            .expect("independent tenant");
        jobs.cancel("capacity", admitted.id)
            .await
            .expect("release capacity");
        jobs.create(new_job("capacity"))
            .await
            .expect("released slot");
    }

    async fn approval_feed_resumes_after_the_request_and_waits_for_older_transactions(
        pool: PgPool,
    ) {
        use crate::store::approval_feed::{ApprovalFeed, PgApprovalFeed};

        let approvals = PgApprovalStore::new(pool.clone());
        let feed = PgApprovalFeed::new(pool.clone());
        let (job, approval) = approvals
            .create_with_approval(new_job("feed"), approval_spec())
            .await
            .expect("admit");
        let page = feed
            .after("feed", (0, 0), 1)
            .await
            .expect("request page");
        let requested = &page[0];
        assert_eq!(requested.kind, "requested");
        assert_eq!(requested.job_id, job.id);
        assert!(
            requested
                .detail
                .get("arguments")
                .is_none()
        );
        let (xid, id) = requested
            .cursor
            .split_once(':')
            .expect("cursor");
        let cursor = (xid.parse().expect("xid"), id.parse().expect("id"));

        let mut slow = pool
            .begin()
            .await
            .expect("older transaction");
        sqlx::query("SELECT pg_current_xact_id()")
            .execute(&mut *slow)
            .await
            .expect("reserve xid");
        approvals
            .decide_and_resume(
                "feed",
                approval.request.id,
                OffsetDateTime::now_utc(),
                Actor {
                    sub: "approver".to_owned(),
                    iss: None,
                },
                Decision::Allow,
                None,
            )
            .await
            .expect("later decision");
        assert!(
            feed.after("feed", cursor, 1)
                .await
                .expect("safe page")
                .is_empty()
        );
        slow.commit()
            .await
            .expect("release watermark");
        let page = feed
            .after("feed", cursor, 1)
            .await
            .expect("decision page");
        assert_eq!(page[0].kind, "decided");
        assert_eq!(page[0].detail["decision"], "allow");
        assert!(
            feed.after("other", (0, 0), 1)
                .await
                .expect("isolated page")
                .is_empty()
        );
    }

    async fn an_approval_round_trips_and_is_consumed_once_per_attempt(pool: PgPool) {
        let jobs = PgJobStore::new(pool.clone());
        let approvals = PgApprovalStore::new(pool.clone());
        let tenant = format!("runtime-approval-{}", Uuid::new_v4());
        let job = jobs
            .create(new_job(&tenant))
            .await
            .expect("create job");
        let now = OffsetDateTime::now_utc();
        let action = ActionIntent::new(
            job.id,
            "reconcile",
            0,
            "invoice.update",
            serde_json::json!({"invoice": 1}),
            Some("invoice:1".to_owned()),
            vec![RiskClass::ArtifactWrite],
            "policy-1",
            now,
        )
        .expect("action");

        let created = approvals
            .create(NewApproval {
                job_id: job.id,
                tenant_id: tenant.clone(),
                customer_id: None,
                mode: ApprovalMode::Single,
                actions: vec![action.clone()],
                requested_by: Actor {
                    sub: "user-1".to_owned(),
                    iss: None,
                },
                created_at: now,
                expires_at: now + time::Duration::hours(1),
            })
            .await
            .expect("create approval");

        assert_eq!(created.items.len(), 1);
        assert!(
            created.request.verify_manifest(
                &created
                    .items
                    .iter()
                    .map(|item| item.action.clone())
                    .collect::<Vec<_>>()
            )
        );
        let update = sqlx::query("UPDATE approval_requests SET tenant_id = 'other' WHERE id = $1")
            .bind(created.request.id)
            .execute(&pool)
            .await;
        assert!(update.is_err(), "approval rows are append-only");

        let pending = approvals
            .pending(&tenant, OffsetDateTime::now_utc(), 10)
            .await
            .expect("pending");
        assert_eq!(pending.len(), 0, "a queued job is not awaiting approval");
        assert_eq!(
            approvals
                .for_job(&tenant, job.id)
                .await
                .expect("for job")
                .len(),
            1
        );

        let retry = approvals
            .create(NewApproval {
                job_id: job.id,
                tenant_id: tenant.clone(),
                customer_id: None,
                mode: ApprovalMode::Single,
                actions: vec![action.clone()],
                requested_by: Actor {
                    sub: "user-1".to_owned(),
                    iss: None,
                },
                created_at: now,
                expires_at: now + time::Duration::hours(1),
            })
            .await
            .expect("identical retry");
        assert_eq!(retry.request.id, created.request.id);

        let changed = ActionIntent::new(
            job.id,
            "reconcile",
            0,
            "invoice.update",
            serde_json::json!({"invoice": 1, "amount": 99}),
            Some("invoice:1".to_owned()),
            vec![RiskClass::ArtifactWrite],
            "policy-1",
            now,
        )
        .expect("changed action");
        let changed_request = approvals
            .create(NewApproval {
                job_id: job.id,
                tenant_id: tenant.clone(),
                customer_id: None,
                mode: ApprovalMode::Single,
                actions: vec![changed.clone()],
                requested_by: Actor {
                    sub: "user-1".to_owned(),
                    iss: None,
                },
                created_at: now,
                expires_at: now + time::Duration::hours(1),
            })
            .await
            .expect("changed payload");
        assert_ne!(changed_request.request.id, created.request.id);
        assert_ne!(changed_request.items[0].action.id, action.id);

        assert!(matches!(
            approvals
                .create(NewApproval {
                    job_id: job.id,
                    tenant_id: "another-tenant".to_owned(),
                    customer_id: None,
                    mode: ApprovalMode::Single,
                    actions: vec![
                        ActionIntent::new(
                            job.id,
                            "reconcile",
                            1,
                            "invoice.update",
                            serde_json::json!({"invoice": 2}),
                            None,
                            vec![RiskClass::ArtifactWrite],
                            "policy-1",
                            now,
                        )
                        .expect("action")
                    ],
                    requested_by: Actor {
                        sub: "user-1".to_owned(),
                        iss: None,
                    },
                    created_at: now,
                    expires_at: now + time::Duration::hours(1),
                })
                .await,
            Err(ApprovalStoreError::Approval(
                crate::domain::ApprovalError::NotFound
            ))
        ));

        let decided = approvals
            .decide(
                &tenant,
                created.request.id,
                OffsetDateTime::now_utc(),
                Actor {
                    sub: "approver-1".to_owned(),
                    iss: None,
                },
                Decision::Allow,
                Some("ok".to_owned()),
            )
            .await
            .expect("decide");
        assert_eq!(
            decided
                .decision
                .as_ref()
                .map(|decision| decision.decision),
            Some(Decision::Allow)
        );

        let claimed = jobs
            .claim_next("test-worker", std::time::Duration::from_secs(30))
            .await
            .expect("claim")
            .expect("approved job");
        let claim = Claim {
            worker_id: "test-worker".to_owned(),
            lease_id: claimed.lease_id,
        };

        assert!(matches!(
            approvals
                .decide(
                    &tenant,
                    created.request.id,
                    OffsetDateTime::now_utc(),
                    Actor {
                        sub: "approver-1".to_owned(),
                        iss: None,
                    },
                    Decision::Deny,
                    None,
                )
                .await,
            Err(ApprovalStoreError::Approval(
                crate::domain::ApprovalError::AlreadyDecided
            ))
        ));
        assert!(matches!(
            approvals
                .consume(
                    &tenant,
                    created.request.id,
                    OffsetDateTime::now_utc(),
                    &changed,
                    1,
                    &claim,
                )
                .await,
            Err(ApprovalStoreError::Approval(
                crate::domain::ApprovalError::NotApproved
            ))
        ));

        let action = created.items[0].action.clone();
        approvals
            .consume(
                &tenant,
                created.request.id,
                OffsetDateTime::now_utc(),
                &action,
                1,
                &claim,
            )
            .await
            .expect("consume attempt 1");
        assert!(matches!(
            approvals
                .consume(
                    &tenant,
                    created.request.id,
                    OffsetDateTime::now_utc(),
                    &action,
                    1,
                    &claim
                )
                .await,
            Err(ApprovalStoreError::Approval(
                crate::domain::ApprovalError::AlreadyConsumed
            ))
        ));
        approvals
            .consume(
                &tenant,
                created.request.id,
                OffsetDateTime::now_utc(),
                &action,
                2,
                &claim,
            )
            .await
            .expect("consume attempt 2");
    }

    async fn admission_and_approval_are_one_transaction(pool: PgPool) {
        let jobs = PgJobStore::new(pool.clone());
        let approvals = PgApprovalStore::new(pool.clone());
        let tenant = format!("runtime-admission-{}", Uuid::new_v4());
        let now = OffsetDateTime::now_utc();
        let spec = ApprovalSpec {
            mode: ApprovalMode::Single,
            risk_classes: vec![RiskClass::ArtifactWrite],
            scopes: Vec::new(),
            requested_by: Actor {
                sub: "user-1".to_owned(),
                iss: None,
            },
            policy_version: "test".to_owned(),
            step_id: "job".to_owned(),
            target: None,
            expires_at: now + time::Duration::hours(1),
        };

        let (job, _) = approvals
            .create_with_approval(new_job(&tenant), spec.clone())
            .await
            .expect("create with approval");
        assert_eq!(job.state, JobState::AwaitingApproval);
        assert_eq!(
            approvals
                .pending(&tenant, OffsetDateTime::now_utc(), 10)
                .await
                .expect("pending")
                .len(),
            1
        );
        assert!(
            jobs.claim_next("worker", std::time::Duration::from_secs(30))
                .await
                .expect("claim")
                .is_none(),
            "an awaiting job must not be claimable"
        );
        let records = approvals
            .for_job(&tenant, job.id)
            .await
            .expect("records");
        assert_eq!(records.len(), 1);
        let approval_id = records[0].request.id;

        assert!(matches!(
            approvals
                .decide_and_resume(
                    &tenant,
                    approval_id,
                    OffsetDateTime::now_utc(),
                    Actor {
                        sub: "user-1".to_owned(),
                        iss: None,
                    },
                    Decision::Allow,
                    None,
                )
                .await,
            Err(crate::store::AdmissionError::SelfApproval)
        ));

        let (decided, resumed) = approvals
            .decide_and_resume(
                &tenant,
                approval_id,
                OffsetDateTime::now_utc(),
                Actor {
                    sub: "approver-1".to_owned(),
                    iss: Some("https://issuer.test".to_owned()),
                },
                Decision::Allow,
                Some("ok".to_owned()),
            )
            .await
            .expect("allow");
        assert_eq!(
            decided
                .decision
                .as_ref()
                .map(|decision| decision.decision),
            Some(Decision::Allow)
        );
        assert_eq!(resumed.state, JobState::Queued);
        assert!(
            jobs.claim_next("worker", std::time::Duration::from_secs(30))
                .await
                .expect("claim")
                .is_some(),
            "an approved job is claimable"
        );

        let (denied_job, _) = approvals
            .create_with_approval(new_job(&tenant), spec)
            .await
            .expect("second job");
        let denied_approval = approvals
            .for_job(&tenant, denied_job.id)
            .await
            .expect("records")[0]
            .request
            .id;
        let (_, denied) = approvals
            .decide_and_resume(
                &tenant,
                denied_approval,
                OffsetDateTime::now_utc(),
                Actor {
                    sub: "approver-1".to_owned(),
                    iss: None,
                },
                Decision::Deny,
                None,
            )
            .await
            .expect("deny");
        assert_eq!(denied.state, JobState::Failed);
        assert_eq!(
            denied
                .error
                .as_ref()
                .map(|error| error.code.as_str()),
            Some("approval_denied")
        );
    }

    /// The runtime owns a separate database. This test skips unless
    /// `RUNTIME_DATABASE_URL` is set, so `just check` never touches the
    /// gateway's database with runtime migrations.
    async fn revocation_and_expiry_fail_the_job_atomically(pool: PgPool) {
        let approvals = PgApprovalStore::new(pool.clone());
        let tenant = format!("runtime-lifecycle-{}", Uuid::new_v4());
        let now = OffsetDateTime::now_utc();
        let spec = |expires_at| ApprovalSpec {
            mode: ApprovalMode::Single,
            risk_classes: vec![RiskClass::ArtifactWrite],
            scopes: Vec::new(),
            requested_by: Actor {
                sub: "user-1".to_owned(),
                iss: None,
            },
            policy_version: "test".to_owned(),
            step_id: "job".to_owned(),
            target: None,
            expires_at,
        };

        let (revoked_job, revoked_record) = approvals
            .create_with_approval(new_job(&tenant), spec(now + time::Duration::hours(1)))
            .await
            .expect("create");
        let (record, job) = approvals
            .revoke_and_fail(
                &tenant,
                revoked_record.request.id,
                now,
                Actor {
                    sub: "approver-1".to_owned(),
                    iss: None,
                },
                Some("changed plan".to_owned()),
            )
            .await
            .expect("revoke");
        assert_eq!(job.id, revoked_job.id);
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(
            job.error
                .as_ref()
                .map(|error| error.code.as_str()),
            Some("approval_revoked")
        );
        assert_eq!(record.events.len(), 1);
        assert_eq!(
            record.events[0].kind,
            crate::domain::ApprovalEventKind::Revoked
        );

        let (expired_job, _) = approvals
            .create_with_approval(new_job(&tenant), spec(now + time::Duration::seconds(1)))
            .await
            .expect("create expiring");
        let expired = approvals
            .expire_overdue(now + time::Duration::seconds(2), 10)
            .await
            .expect("expire");
        let (expired_record, expired_job) = expired
            .into_iter()
            .find(|(record, _)| record.request.job_id == expired_job.id)
            .expect("expired job");
        assert_eq!(expired_job.state, JobState::Failed);
        assert_eq!(
            expired_job
                .error
                .as_ref()
                .map(|error| error.code.as_str()),
            Some("approval_expired")
        );
        assert_eq!(
            expired_record.events[0].kind,
            crate::domain::ApprovalEventKind::Expired
        );
        assert!(matches!(
            approvals
                .for_job(&tenant, expired_job.id)
                .await
                .expect("records")[0]
                .events[0]
                .kind,
            crate::domain::ApprovalEventKind::Expired
        ));
    }

    async fn a_lease_renewal_is_fenced_to_the_current_claim(pool: PgPool) {
        let store = PgJobStore::new(pool.clone());
        let tenant = format!("runtime-renew-{}", Uuid::new_v4());
        let job = store
            .create(new_job(&tenant))
            .await
            .expect("create");
        let claimed = store
            .claim_next("worker", std::time::Duration::from_secs(30))
            .await
            .expect("claim")
            .expect("job");
        let claim = Claim {
            worker_id: "worker".to_owned(),
            lease_id: claimed.lease_id,
        };
        let before = OffsetDateTime::now_utc();
        store
            .renew_claimed(&tenant, job.id, std::time::Duration::from_secs(120), &claim)
            .await
            .expect("renew");
        let lease: OffsetDateTime =
            sqlx::query_scalar("SELECT lease_expires_at FROM jobs WHERE id = $1")
                .bind(job.id)
                .fetch_one(&pool)
                .await
                .expect("lease");
        assert!(
            lease >= before + time::Duration::seconds(119)
                && lease <= before + time::Duration::seconds(121)
        );

        let stale = Claim {
            worker_id: "worker".to_owned(),
            lease_id: claim.lease_id - 1,
        };
        assert!(matches!(
            store
                .renew_claimed(&tenant, job.id, std::time::Duration::from_secs(120), &stale)
                .await,
            Err(StoreError::LeaseLost)
        ));
    }

    async fn a_checkpoint_is_fenced_to_the_current_claim(pool: PgPool) {
        let store = PgJobStore::new(pool.clone());
        let tenant = format!("runtime-checkpoint-{}", Uuid::new_v4());
        let job = store
            .create(new_job(&tenant))
            .await
            .expect("create");
        let claimed = store
            .claim_next("worker", std::time::Duration::from_secs(30))
            .await
            .expect("claim")
            .expect("job");
        let claim = Claim {
            worker_id: "worker".to_owned(),
            lease_id: claimed.lease_id,
        };
        let updated = store
            .checkpoint_claimed(
                &tenant,
                job.id,
                Progress {
                    steps_completed: 1,
                    steps_total: Some(2),
                    current_step: Some("fetch".to_owned()),
                },
                serde_json::json!({"page": 2}),
                &claim,
            )
            .await
            .expect("checkpoint");
        assert_eq!(updated.progress.steps_completed, 1);
        assert_eq!(updated.checkpoint, Some(serde_json::json!({"page": 2})));

        let stale = Claim {
            worker_id: "worker".to_owned(),
            lease_id: claim.lease_id - 1,
        };
        assert!(matches!(
            store
                .checkpoint_claimed(
                    &tenant,
                    job.id,
                    Progress::default(),
                    serde_json::json!({"stale": true}),
                    &stale,
                )
                .await,
            Err(StoreError::LeaseLost)
        ));
    }

    async fn parking_a_running_job_creates_an_approval_and_releases_the_claim(pool: PgPool) {
        let jobs = PgJobStore::new(pool.clone());
        let approvals = PgApprovalStore::new(pool.clone());
        let tenant = format!("runtime-park-{}", Uuid::new_v4());
        let job = jobs
            .create(new_job(&tenant))
            .await
            .expect("create");
        let claimed = jobs
            .claim_next("worker", std::time::Duration::from_secs(30))
            .await
            .expect("claim")
            .expect("job");
        let claim = Claim {
            worker_id: "worker".to_owned(),
            lease_id: claimed.lease_id,
        };
        let now = OffsetDateTime::now_utc();
        let action = ActionIntent::new(
            job.id,
            "reconcile",
            0,
            "invoice.update",
            serde_json::json!({"invoice": 1}),
            None,
            vec![RiskClass::ArtifactWrite],
            "policy-1",
            now,
        )
        .expect("action");
        let (parked, record) = approvals
            .park_for_approval(
                &claimed,
                &claim,
                vec![action.clone()],
                crate::store::ParkSpec {
                    requested_by: Actor {
                        sub: "user-1".to_owned(),
                        iss: None,
                    },
                    expires_at: now + time::Duration::hours(1),
                },
            )
            .await
            .expect("park");
        assert_eq!(parked.state, JobState::AwaitingApproval);
        assert_eq!(record.items.len(), 1);
        assert_eq!(record.items[0].action.id, action.id);
        assert!(
            jobs.claim_next("worker-2", std::time::Duration::from_secs(30))
                .await
                .expect("claim")
                .is_none(),
            "a parked job must not be claimable"
        );

        let pins = approvals
            .pending_count(now)
            .await
            .expect("pending count");
        assert_eq!(pins.pending, 1, "the parked approval is pending");
        assert_eq!(
            pins.expiring_within_hour, 1,
            "an approval due in exactly an hour is already expiring"
        );

        let (_, resumed) = approvals
            .decide_and_resume(
                &tenant,
                record.request.id,
                now,
                Actor {
                    sub: "approver-1".to_owned(),
                    iss: None,
                },
                Decision::Allow,
                None,
            )
            .await
            .expect("resume");
        assert_eq!(resumed.state, JobState::Queued);
        assert_eq!(
            approvals
                .pending_count(now)
                .await
                .expect("pending count")
                .pending,
            0,
            "a decision leaves the pending queue"
        );
    }

    async fn ops_summary_counts_current_state_and_saturation(pool: PgPool) {
        let store = PgJobStore::new(pool.clone());
        for _ in 0..4 {
            store
                .create(new_job("busy"))
                .await
                .expect("busy job");
        }
        store
            .create(new_job("idle"))
            .await
            .expect("idle job");
        let cancelled = store
            .create(new_job("other"))
            .await
            .expect("cancelled job");

        for _ in 0..4 {
            store
                .claim_next("worker", std::time::Duration::from_secs(30))
                .await
                .expect("claim")
                .expect("runnable job");
        }
        store
            .cancel("other", cancelled.id)
            .await
            .expect("cancel");

        let summary = store
            .ops_summary()
            .await
            .expect("ops summary");
        assert_eq!(summary.running, 4);
        assert_eq!(summary.queued, 1, "only the idle tenant has work left");
        assert_eq!(summary.cancelled, 1);
        assert_eq!(summary.active_tenants, 2, "busy and idle are active");
        assert_eq!(summary.saturated_tenants, 1, "busy tenant is at its limit");
        assert_eq!(summary.retrying, 0);
        assert_eq!(summary.awaiting_approval, 0);
    }

    async fn cancellation_wins_the_job_state_but_revocation_is_still_recorded(pool: PgPool) {
        let jobs = PgJobStore::new(pool.clone());
        let approvals = PgApprovalStore::new(pool.clone());
        let tenant = format!("runtime-cancel-revoke-{}", Uuid::new_v4());
        let now = OffsetDateTime::now_utc();
        let (job, record) = approvals
            .create_with_approval(
                new_job(&tenant),
                ApprovalSpec {
                    mode: ApprovalMode::Single,
                    risk_classes: vec![RiskClass::ArtifactWrite],
                    scopes: Vec::new(),
                    requested_by: Actor {
                        sub: "user-1".to_owned(),
                        iss: None,
                    },
                    policy_version: "test".to_owned(),
                    step_id: "job".to_owned(),
                    target: None,
                    expires_at: now + time::Duration::hours(1),
                },
            )
            .await
            .expect("create");
        jobs.cancel(&tenant, job.id)
            .await
            .expect("cancel");
        let (record, after) = approvals
            .revoke_and_fail(
                &tenant,
                record.request.id,
                now,
                Actor {
                    sub: "approver-1".to_owned(),
                    iss: None,
                },
                Some("operator cancelled".to_owned()),
            )
            .await
            .expect("revoke");
        assert_eq!(after.state, JobState::Cancelled);
        assert_eq!(
            record.events[0].kind,
            crate::domain::ApprovalEventKind::Revoked
        );
    }

    async fn a_manifest_item_denial_is_stored_and_blocks_consumption(pool: PgPool) {
        let jobs = PgJobStore::new(pool.clone());
        let approvals = PgApprovalStore::new(pool.clone());
        let tenant = format!("runtime-items-{}", Uuid::new_v4());
        let job = jobs
            .create(new_job(&tenant))
            .await
            .expect("create");
        let now = OffsetDateTime::now_utc();
        let actions = vec![
            ActionIntent::new(
                job.id,
                "reconcile",
                0,
                "invoice.update",
                serde_json::json!({"invoice": 1}),
                None,
                vec![RiskClass::ArtifactWrite],
                "policy-1",
                now,
            )
            .expect("first"),
            ActionIntent::new(
                job.id,
                "reconcile",
                1,
                "invoice.update",
                serde_json::json!({"invoice": 2}),
                None,
                vec![RiskClass::ArtifactWrite],
                "policy-1",
                now,
            )
            .expect("second"),
        ];
        approvals
            .create(NewApproval {
                job_id: job.id,
                tenant_id: tenant.clone(),
                customer_id: None,
                mode: ApprovalMode::Manifest,
                actions: actions.clone(),
                requested_by: Actor {
                    sub: "user-1".to_owned(),
                    iss: None,
                },
                created_at: now,
                expires_at: now + time::Duration::hours(1),
            })
            .await
            .expect("approval");
        let id = approvals
            .for_job(&tenant, job.id)
            .await
            .expect("records")[0]
            .request
            .id;
        approvals
            .decide(
                &tenant,
                id,
                now,
                Actor {
                    sub: "approver-1".to_owned(),
                    iss: None,
                },
                Decision::Allow,
                None,
            )
            .await
            .expect("request decision");
        approvals
            .decide_item(
                &tenant,
                id,
                &actions[1].id,
                now,
                Actor {
                    sub: "approver-1".to_owned(),
                    iss: None,
                },
                Decision::Deny,
                Some("too risky".to_owned()),
            )
            .await
            .expect("item decision");

        let claimed = jobs
            .claim_next("worker", std::time::Duration::from_secs(30))
            .await
            .expect("claim")
            .expect("job");
        let claim = Claim {
            worker_id: "worker".to_owned(),
            lease_id: claimed.lease_id,
        };
        assert!(matches!(
            approvals
                .consume(&tenant, id, now, &actions[1], 1, &claim)
                .await,
            Err(ApprovalStoreError::Approval(ApprovalError::NotApproved))
        ));
        approvals
            .consume(&tenant, id, now, &actions[0], 1, &claim)
            .await
            .expect("first item");
    }

    /// The runtime owns a separate database. This test skips unless
    /// `RUNTIME_DATABASE_URL` is set, so `just check` never touches the
    /// gateway's database with runtime migrations.
    async fn a_job_round_trips_and_transitions(pool: PgPool) {
        let store = PgJobStore::new(pool.clone());
        let tenant = format!("runtime-test-{}", Uuid::new_v4());
        let job = store
            .create(new_job(&tenant))
            .await
            .expect("create");

        assert_eq!(job.state, JobState::Queued);
        assert_eq!(job.actor.expect("actor").sub, "runtime");

        let fetched = store
            .get(&tenant, job.id)
            .await
            .expect("get");
        assert_eq!(fetched.job_type, "report.generate");
        assert!(matches!(
            store
                .get("another-tenant", job.id)
                .await,
            Err(StoreError::NotFound)
        ));

        // The state machine only allows `running -> succeeded`. A test that
        // skipped the claim hid an illegal transition until the DB path ran.
        let claimed = store
            .claim_next("test-worker", std::time::Duration::from_secs(30))
            .await
            .expect("claim")
            .expect("queued job");
        assert_eq!(claimed.id, job.id);
        assert_eq!(claimed.state, JobState::Running);
        assert_eq!(claimed.attempts, 1);

        let done = store
            .transition(
                &tenant,
                job.id,
                Transition {
                    state: JobState::Succeeded,
                    outcome: Some("ok".to_owned()),
                    error: None,
                    progress: Some(Progress {
                        steps_completed: 1,
                        steps_total: Some(1),
                        current_step: None,
                    }),
                },
            )
            .await
            .expect("transition");

        assert_eq!(done.state, JobState::Succeeded);
        assert_eq!(done.outcome.as_deref(), Some("ok"));
        assert_eq!(done.progress.steps_completed, 1);
    }

    async fn an_idempotency_key_returns_the_original_job_or_conflicts(pool: PgPool) {
        let store = PgJobStore::new(pool.clone());
        let tenant = format!("runtime-idem-{}", Uuid::new_v4());
        let mut new = new_job(&tenant);
        new.idempotency = Some(Idempotency {
            key: "k1".to_owned(),
            request_hash: [1; 32],
        });

        let first = store
            .create(new.clone())
            .await
            .expect("first");
        let replayed = store.create(new).await.expect("replay");
        assert_eq!(first.id, replayed.id);

        let mut different = new_job(&tenant);
        different.idempotency = Some(Idempotency {
            key: "k1".to_owned(),
            request_hash: [2; 32],
        });
        assert!(matches!(
            store.create(different).await,
            Err(StoreError::IdempotencyConflict)
        ));

        let mut other = new_job(&tenant);
        other.subject = Some("user-2".to_owned());
        other.idempotency = Some(Idempotency {
            key: "k1".to_owned(),
            request_hash: [1; 32],
        });
        let other_job = store
            .create(other)
            .await
            .expect("different principal");
        assert_ne!(
            first.id, other_job.id,
            "two principals must not share an idempotency key"
        );
    }

    async fn output_completions_survive_job_retention(pool: PgPool) {
        let store = PgJobStore::new(pool.clone());
        let job = store
            .create(new_job("fixture"))
            .await
            .unwrap();
        store
            .claim_next("worker", Duration::from_secs(30))
            .await
            .unwrap()
            .unwrap();
        store
            .transition(
                "fixture",
                job.id,
                Transition::succeeded("output".to_owned()),
            )
            .await
            .unwrap();
        sqlx::query("UPDATE jobs SET updated_at = now() - interval '60 days' WHERE id = $1")
            .bind(job.id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            store
                .prune_terminal(Duration::from_secs(30 * 86_400), None)
                .await
                .unwrap(),
            1
        );
        assert!(matches!(
            store.get("fixture", job.id).await,
            Err(StoreError::NotFound)
        ));
        let retained: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM output_completion_feed WHERE id = $1)",
        )
        .bind(job.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            retained,
            "the completion is still visible to reconciliation"
        );
    }

    async fn retention_removes_old_terminal_jobs(pool: PgPool) {
        let store = PgJobStore::new(pool.clone());
        let tenant = format!("runtime-retention-{}", Uuid::new_v4());
        let job = store
            .create(new_job(&tenant))
            .await
            .expect("create");
        store
            .cancel(&tenant, job.id)
            .await
            .expect("cancel");

        sqlx::query("UPDATE jobs SET updated_at = now() - interval '60 days' WHERE id = $1")
            .bind(job.id)
            .execute(&pool)
            .await
            .expect("age the job");

        let removed = store
            .prune_terminal(Duration::from_secs(30 * 86_400), None)
            .await
            .expect("prune");
        assert_eq!(removed, 1);
        assert!(matches!(
            store.get(&tenant, job.id).await,
            Err(StoreError::NotFound)
        ));
    }

    async fn approval_retention_keeps_the_job_past_job_retention(pool: PgPool) {
        let jobs = PgJobStore::new(pool.clone());
        let approvals = PgApprovalStore::new(pool.clone());
        let tenant = format!("runtime-approval-retention-{}", Uuid::new_v4());
        let job = jobs
            .create(new_job(&tenant))
            .await
            .expect("create");
        jobs.cancel(&tenant, job.id)
            .await
            .expect("cancel");
        let now = OffsetDateTime::now_utc();
        let action = ActionIntent::new(
            job.id,
            "job",
            0,
            "invoice.update",
            serde_json::json!({"invoice": 1}),
            None,
            vec![RiskClass::ArtifactWrite],
            "policy-1",
            now,
        )
        .expect("action");
        approvals
            .create(NewApproval {
                job_id: job.id,
                tenant_id: tenant.clone(),
                customer_id: None,
                mode: ApprovalMode::Single,
                actions: vec![action],
                requested_by: Actor {
                    sub: "user-1".to_owned(),
                    iss: None,
                },
                created_at: now,
                expires_at: now + time::Duration::hours(1),
            })
            .await
            .expect("approval");

        sqlx::query("UPDATE jobs SET updated_at = now() - interval '60 days' WHERE id = $1")
            .bind(job.id)
            .execute(&pool)
            .await
            .expect("age the job");

        assert_eq!(
            jobs.prune_terminal(
                Duration::from_secs(30 * 86_400),
                Some(Duration::from_secs(90 * 86_400))
            )
            .await
            .expect("prune"),
            0
        );
        assert!(jobs.get(&tenant, job.id).await.is_ok());

        let old_job = jobs
            .create(new_job(&tenant))
            .await
            .expect("create old");
        jobs.cancel(&tenant, old_job.id)
            .await
            .expect("cancel old");
        let old_action = ActionIntent::new(
            old_job.id,
            "job",
            0,
            "invoice.update",
            serde_json::json!({"invoice": 2}),
            None,
            vec![RiskClass::ArtifactWrite],
            "policy-1",
            now - time::Duration::days(120),
        )
        .expect("old action");
        approvals
            .create(NewApproval {
                job_id: old_job.id,
                tenant_id: tenant.clone(),
                customer_id: None,
                mode: ApprovalMode::Single,
                actions: vec![old_action],
                requested_by: Actor {
                    sub: "user-1".to_owned(),
                    iss: None,
                },
                created_at: now - time::Duration::days(120),
                expires_at: now - time::Duration::days(100),
            })
            .await
            .expect("old approval");
        sqlx::query("UPDATE jobs SET updated_at = now() - interval '60 days'")
            .execute(&pool)
            .await
            .expect("age the jobs");
        jobs.prune_terminal(
            Duration::from_secs(30 * 86_400),
            Some(Duration::from_secs(90 * 86_400)),
        )
        .await
        .expect("prune after approval retention");
        assert!(matches!(
            jobs.get(&tenant, old_job.id).await,
            Err(StoreError::NotFound)
        ));
        assert!(jobs.get(&tenant, job.id).await.is_ok());

        // A late decision is recent activity; the request's age alone must not
        // prune the job and its decision.
        let late_job = jobs
            .create(new_job(&tenant))
            .await
            .expect("create late");
        jobs.cancel(&tenant, late_job.id)
            .await
            .expect("cancel late");
        let late_action = ActionIntent::new(
            late_job.id,
            "job",
            0,
            "invoice.update",
            serde_json::json!({"invoice": 3}),
            None,
            vec![RiskClass::ArtifactWrite],
            "policy-1",
            now - time::Duration::days(100),
        )
        .expect("late action");
        let late = approvals
            .create(NewApproval {
                job_id: late_job.id,
                tenant_id: tenant.clone(),
                customer_id: None,
                mode: ApprovalMode::Single,
                actions: vec![late_action],
                requested_by: Actor {
                    sub: "user-1".to_owned(),
                    iss: None,
                },
                created_at: now - time::Duration::days(100),
                expires_at: now + time::Duration::hours(1),
            })
            .await
            .expect("late approval");
        approvals
            .decide(
                &tenant,
                late.request.id,
                OffsetDateTime::now_utc(),
                Actor {
                    sub: "approver-1".to_owned(),
                    iss: None,
                },
                Decision::Allow,
                None,
            )
            .await
            .expect("late decision");
        sqlx::query("UPDATE jobs SET updated_at = now() - interval '60 days' WHERE id = $1")
            .bind(late_job.id)
            .execute(&pool)
            .await
            .expect("age the late job");
        jobs.prune_terminal(
            Duration::from_secs(30 * 86_400),
            Some(Duration::from_secs(90 * 86_400)),
        )
        .await
        .expect("prune with a recent decision");
        assert!(
            jobs.get(&tenant, late_job.id)
                .await
                .is_ok()
        );
    }

    async fn a_cancelled_consumption_is_retained_until_reconciled(pool: PgPool) {
        use crate::domain::ApprovalEventKind;
        use crate::store::approval::reconciliation::{
            Reconciliation, ReconciliationStore, VerifiedOutcome,
        };
        use crate::store::approval_feed::{ApprovalFeed, PgApprovalFeed};

        let jobs = PgJobStore::new(pool.clone());
        let approvals = PgApprovalStore::new(pool.clone());
        let feed = PgApprovalFeed::new(pool);
        let tenant = "reconciliation";
        let mut new = new_job(tenant);
        new.admitted_scopes = vec!["records:write".to_owned()];
        new.idempotency = Some(Idempotency {
            key: "stable-key".to_owned(),
            request_hash: [3; 32],
        });
        let (creation, approval) = approvals
            .create_with_approval_status(new.clone(), approval_spec())
            .await
            .expect("admit");
        assert!(creation.created);
        let job = creation.job;
        assert_eq!(
            job.admitted_scopes.as_deref(),
            Some(new.admitted_scopes.as_slice())
        );
        let approval = approval.expect("new approval");
        let approval_id = approval.request.id;
        let action = &approval.items[0].action;
        new.admitted_scopes
            .push("new:scope".to_owned());
        let (replay, receipt) = approvals
            .create_with_approval_status(new, approval_spec())
            .await
            .expect("replay");
        assert!(!replay.created && receipt.is_none());
        assert_eq!(replay.job.id, job.id);
        assert_eq!(replay.job.admitted_scopes, job.admitted_scopes);
        let events = feed
            .after(tenant, (0, 0), 20)
            .await
            .expect("feed");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "requested");

        let now = OffsetDateTime::now_utc();
        let actor = Actor {
            sub: "approver".to_owned(),
            iss: None,
        };
        approvals
            .decide_and_resume(
                tenant,
                approval_id,
                now,
                actor.clone(),
                Decision::Allow,
                None,
            )
            .await
            .expect("allow");
        let claimed = jobs
            .claim_next("worker", Duration::from_secs(30))
            .await
            .expect("claim")
            .expect("job");
        approvals
            .consume(
                tenant,
                approval_id,
                now,
                action,
                claimed.attempts,
                &Claim {
                    worker_id: "worker".to_owned(),
                    lease_id: claimed.lease_id,
                },
            )
            .await
            .expect("consume");
        assert!(
            approvals
                .unresolved(tenant, None, 5)
                .await
                .expect("active queue")
                .is_empty()
        );
        jobs.cancel(tenant, job.id)
            .await
            .expect("cancel");
        let unresolved = approvals
            .unresolved(tenant, Some(job.id), 5)
            .await
            .expect("queue");
        assert_eq!(unresolved.len(), 1);
        assert_eq!(unresolved[0].action_id, action.id.as_str());
        assert_eq!(unresolved[0].job_state, JobState::Cancelled);
        assert!(
            approvals
                .unresolved("other", None, 5)
                .await
                .expect("tenant isolation")
                .is_empty()
        );
        assert_eq!(
            jobs.prune_terminal(Duration::ZERO, Some(Duration::ZERO))
                .await
                .expect("retain"),
            0
        );

        let resolve = || Reconciliation {
            action_id: action.id.clone(),
            attempt: claimed.attempts,
            outcome: VerifiedOutcome::Executed,
            actor: actor.clone(),
            reason: "Verified receipt in the target".to_owned(),
            target_receipt: None,
            now: OffsetDateTime::now_utc(),
        };
        let event = approvals
            .reconcile(tenant, approval_id, resolve())
            .await
            .expect("reconcile");
        assert_eq!(event.kind, ApprovalEventKind::ReconciledExecuted);
        assert!(matches!(
            approvals
                .reconcile(tenant, approval_id, resolve())
                .await,
            Err(ApprovalStoreError::Approval(
                ApprovalError::OutcomeAlreadyRecorded
            ))
        ));
        assert!(
            approvals
                .unresolved(tenant, None, 5)
                .await
                .expect("resolved queue")
                .is_empty()
        );
        assert!(
            feed.after(tenant, (0, 0), 20)
                .await
                .expect("feed")
                .iter()
                .any(|e| e.kind == "reconciled_executed")
        );
        assert_eq!(
            jobs.get(tenant, job.id)
                .await
                .expect("job")
                .state,
            JobState::Cancelled
        );
        // Postgres and the test process can have slightly different clocks.
        // The zero-day fixture becomes eligible once the DB clock passes the receipt.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let pruned = jobs
                    .prune_terminal(Duration::ZERO, Some(Duration::ZERO))
                    .await
                    .expect("prune");
                if pruned != 0 {
                    assert_eq!(pruned, 1);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("resolved job becomes eligible for retention");
    }

    async fn an_expired_lease_returns_the_job_to_the_queue(pool: PgPool) {
        let store = PgJobStore::new(pool.clone());
        let tenant = format!("runtime-lease-{}", Uuid::new_v4());
        let job = store
            .create(new_job(&tenant))
            .await
            .expect("create");

        let claimed = store
            .claim_next("worker-1", std::time::Duration::ZERO)
            .await
            .expect("claim")
            .expect("queued job");
        assert_eq!(claimed.id, job.id);
        assert_eq!(
            tenant_running_count(&pool, &tenant).await,
            1,
            "a claim occupies one slot"
        );

        let requeued = store
            .requeue_expired()
            .await
            .expect("requeue");
        assert_eq!(requeued, 1);
        assert_eq!(
            tenant_running_count(&pool, &tenant).await,
            0,
            "a bulk lease requeue must release the slot"
        );

        let reclaimed = store
            .claim_next("worker-2", std::time::Duration::from_secs(30))
            .await
            .expect("claim")
            .expect("queued job");
        assert_eq!(reclaimed.id, job.id);
        assert_eq!(reclaimed.attempts, 2);
    }

    async fn a_stale_lease_cannot_write_the_terminal_state(pool: PgPool) {
        let store = PgJobStore::new(pool.clone());
        let tenant = format!("runtime-fence-{}", Uuid::new_v4());
        let job = store
            .create(new_job(&tenant))
            .await
            .expect("create");

        let stale = store
            .claim_next("worker-a", std::time::Duration::ZERO)
            .await
            .expect("claim")
            .expect("queued job");
        assert_eq!(
            store
                .requeue_expired()
                .await
                .expect("requeue"),
            1
        );

        let live = store
            .claim_next("worker-b", std::time::Duration::from_secs(30))
            .await
            .expect("claim")
            .expect("queued job");
        assert_eq!(live.lease_id, stale.lease_id + 1);

        let rejected = store
            .transition_claimed(
                &tenant,
                job.id,
                Transition {
                    state: JobState::Succeeded,
                    outcome: Some("stale".to_owned()),
                    error: None,
                    progress: None,
                },
                &Claim {
                    worker_id: "worker-a".to_owned(),
                    lease_id: stale.lease_id,
                },
            )
            .await;
        assert!(matches!(rejected, Err(StoreError::LeaseLost)));

        let finished = store
            .transition_claimed(
                &tenant,
                job.id,
                Transition {
                    state: JobState::Succeeded,
                    outcome: Some("live".to_owned()),
                    error: None,
                    progress: None,
                },
                &Claim {
                    worker_id: "worker-b".to_owned(),
                    lease_id: live.lease_id,
                },
            )
            .await
            .expect("live transition");
        assert_eq!(finished.state, JobState::Succeeded);
        assert_eq!(finished.outcome.as_deref(), Some("live"));
    }
}
