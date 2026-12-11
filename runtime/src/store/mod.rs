//! Job and approval persistence.
//!
//! The `JobStore` trait is the seam between the API/worker and Postgres. The
//! API tests use the in-memory implementation; production uses Postgres. Both
//! enforce the same transition table from `job.rs`.

pub mod approval;
pub mod approval_feed;
pub mod memory;
pub mod postgres;

pub use approval::{
    AdmissionError, AdmissionStore, ApprovalSpec, ApprovalStore, ApprovalStoreError,
    InMemoryApprovalStore, NewApproval, ParkSpec, PgApprovalStore,
};

use std::time::Duration;

use async_trait::async_trait;
use sqlx::{Row as _, postgres::PgRow, types::Json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{Actor, Job, JobError, JobState, Progress, Transition};

pub(crate) const RETENTION_BATCH: u64 = 100;

#[derive(sqlx::FromRow)]
pub struct QueueAges {
    pub queued_seconds: f64,
    pub runnable_seconds: f64,
}

/// Current-state job counts for the operations read model. Terminal counts are
/// retained rows, not a time window; the uptime note belongs in the UI.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct JobOpsSummary {
    pub queued: u64,
    pub running: u64,
    pub awaiting_approval: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub expired: u64,
    pub retrying: u64,
    pub active_tenants: u64,
    pub saturated_tenants: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("job not found")]
    NotFound,
    #[error("illegal transition from {from:?} to {to:?}")]
    Conflict { from: JobState, to: JobState },
    #[error("idempotency key was reused with a different request")]
    IdempotencyConflict,
    #[error("tenant job limit reached")]
    TenantJobLimit,
    #[error("the job is owned by another worker")]
    LeaseLost,
    #[error("job store unavailable")]
    Store(#[from] sqlx::Error),
    #[error("stored job is not valid JSON")]
    Json(#[from] serde_json::Error),
}

/// The result of a cancellation request. `transitioned` is true only when this
/// call moved a live job, so a replay cannot emit a second cancellation event.
pub struct Cancellation {
    pub job: Job,
    pub transitioned: bool,
}

/// Admission distinguishes the first committed job from an idempotent replay.
pub struct JobCreation {
    pub job: Job,
    pub created: bool,
}

/// Proof that a worker still owns the claim it is writing for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    pub worker_id: String,
    pub lease_id: i64,
}

#[async_trait]
pub trait JobStore: Send + Sync {
    async fn create_with_status(
        &self,
        new: crate::domain::NewJob,
    ) -> Result<JobCreation, StoreError>;
    async fn create(&self, new: crate::domain::NewJob) -> Result<Job, StoreError> {
        Ok(self.create_with_status(new).await?.job)
    }
    async fn get(&self, tenant_id: &str, id: Uuid) -> Result<Job, StoreError>;
    async fn cancel(&self, tenant_id: &str, id: Uuid) -> Result<Cancellation, StoreError>;
    /// The oldest queued job, moved to `running` under a lease. At most one
    /// caller wins. The store computes the deadline from its own clock, so the
    /// claim and the sweep cannot disagree because of replica skew.
    async fn claim_next(&self, worker_id: &str, lease: Duration)
    -> Result<Option<Job>, StoreError>;

    /// Returns running jobs whose lease expired to the queue. A crashed worker
    /// must not strand a job in `running`.
    async fn requeue_expired(&self) -> Result<u64, StoreError>;

    /// Current queue counts and tenant saturation for the runtime operations
    /// view. This is a read model; it never changes job state.
    async fn ops_summary(&self) -> Result<JobOpsSummary, StoreError>;

    async fn transition(
        &self,
        tenant_id: &str,
        id: Uuid,
        next: Transition,
    ) -> Result<Job, StoreError>;

    /// Extend the current claim's lease while the worker is still alive.
    /// Fails with `LeaseLost` if another worker owns the job.
    async fn renew_claimed(
        &self,
        tenant_id: &str,
        id: Uuid,
        lease: Duration,
        claim: &Claim,
    ) -> Result<(), StoreError>;

    /// Return a claimed job to the queue with a durable backoff after a
    /// transient connector failure. Fails with `LeaseLost` if the claim moved.
    async fn retry_claimed(
        &self,
        tenant_id: &str,
        id: Uuid,
        delay: Duration,
        error: crate::domain::JobError,
        claim: &Claim,
    ) -> Result<Job, StoreError>;

    /// Persist connector progress and an opaque checkpoint under the current
    /// claim. The job stays `running`; the connector is called again.
    async fn checkpoint_claimed(
        &self,
        tenant_id: &str,
        id: Uuid,
        progress: crate::domain::Progress,
        checkpoint: serde_json::Value,
        claim: &Claim,
    ) -> Result<Job, StoreError>;

    /// The worker's transition. Fails with `LeaseLost` if another worker has
    /// claimed the job since this one did.
    async fn transition_claimed(
        &self,
        tenant_id: &str,
        id: Uuid,
        next: Transition,
        claim: &Claim,
    ) -> Result<Job, StoreError>;

    /// Deletes one batch of terminal jobs older than `retention` and returns how many rows
    /// were removed. A job with an approval is kept until its approval is older
    /// than `approval_retention`; `None` keeps such jobs forever. Non-terminal
    /// jobs are never deleted. The Postgres store compares against the database
    /// clock, matching `updated_at`.
    async fn prune_terminal(
        &self,
        retention: Duration,
        approval_retention: Option<Duration>,
    ) -> Result<u64, StoreError>;

    /// Queue age for all jobs and for jobs ready to claim with tenant capacity.
    async fn queue_ages(&self) -> Result<QueueAges, StoreError>;

    /// Rebuild derived claim state from the jobs table and return how many
    /// tenant rows were repaired. Postgres keeps a per-tenant running counter
    /// so a claim does not count rows; a restore or a manual write can leave it
    /// stale, so startup and the lease sweep call this. Adapters with no derived
    /// state keep the default and report zero.
    async fn reconcile_slots(&self) -> Result<u64, StoreError> {
        Ok(0)
    }

    /// A cheap liveness check for `/ready`.
    async fn ping(&self) -> Result<(), StoreError>;
}
pub(crate) const COLUMNS: &str = "id, tenant_id, job_type, state, customer_id, subject, actor, \
     parent_request_id, gateway_request_id, parent_trace_id, parent_span_id, \
     parent_trace_flags, input, \
     outcome, error_code, error_message, progress, created_at, updated_at, attempts, \
     lease_id, checkpoint, admitted_scopes, provenance";

pub(crate) fn row_to_job(row: &PgRow) -> Result<Job, sqlx::Error> {
    let state: String = row.try_get("state")?;
    let state = JobState::parse(&state)
        .ok_or_else(|| sqlx::Error::Protocol(format!("unknown job state `{state}`")))?;

    let actor = row
        .try_get::<Option<Json<serde_json::Value>>, _>("actor")?
        .map(|Json(value)| serde_json::from_value::<Actor>(value))
        .transpose()
        .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;

    let input = row
        .try_get::<Json<serde_json::Value>, _>("input")?
        .0;
    let progress = row
        .try_get::<Json<serde_json::Value>, _>("progress")?
        .0;
    let progress = serde_json::from_value::<Progress>(progress)
        .map_err(|error| sqlx::Error::Protocol(format!("invalid job progress: {error}")))?;

    let error_code: Option<String> = row.try_get("error_code")?;
    let error_message: Option<String> = row.try_get("error_message")?;

    Ok(Job {
        id: row.try_get("id")?,
        job_type: row.try_get("job_type")?,
        state,
        tenant_id: row.try_get("tenant_id")?,
        customer_id: row.try_get("customer_id")?,
        subject: row.try_get("subject")?,
        admitted_scopes: row.try_get("admitted_scopes")?,
        provenance: row
            .try_get::<Option<Json<_>>, _>("provenance")?
            .map(|Json(value)| value),
        actor,
        parent_request_id: row.try_get("parent_request_id")?,
        gateway_request_id: row.try_get("gateway_request_id")?,
        parent_trace_id: row.try_get("parent_trace_id")?,
        parent_span_id: row.try_get("parent_span_id")?,
        parent_trace_flags: row
            .try_get::<Option<i16>, _>("parent_trace_flags")?
            .and_then(|flags| u8::try_from(flags).ok()),
        created_at: row.try_get::<OffsetDateTime, _>("created_at")?,
        updated_at: row.try_get::<OffsetDateTime, _>("updated_at")?,
        progress,
        outcome: row.try_get("outcome")?,
        error: match (error_code, error_message) {
            (Some(code), Some(message)) => Some(JobError { code, message }),
            _ => None,
        },
        input,
        attempts: u32::try_from(row.try_get::<i32, _>("attempts")?).unwrap_or(0),
        lease_id: row.try_get::<i64, _>("lease_id")?,
        checkpoint: row
            .try_get::<Option<Json<serde_json::Value>>, _>("checkpoint")?
            .map(|Json(value)| value),
    })
}
