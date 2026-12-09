//! Approval persistence.
//!
//! `ApprovalStore` is the seam between the approval API and the database. The
//! in-memory adapter exists for tests; Postgres is the production store. Both
//! enforce the same immutable-record and consumption rules.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::{PgPool, Postgres, QueryBuilder, Row as _, Transaction, types::Json};
use time::OffsetDateTime;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::domain::note::NoteReceipt;
use crate::domain::{
    ActionId, ActionIntent, Actor, ApprovalConsumption, ApprovalDecision, ApprovalError,
    ApprovalEvent, ApprovalEventKind, ApprovalItem, ApprovalItemDecision, ApprovalMode,
    ApprovalRecord, ApprovalRequest, ApprovalSummary, Decision, Job, JobState, NewJob, RiskClass,
};
use crate::store::postgres::PgJobStore;
use crate::store::{COLUMNS, Claim, StoreError, row_to_job};

#[derive(Debug, thiserror::Error)]
pub enum ApprovalStoreError {
    #[error(transparent)]
    Approval(#[from] ApprovalError),
    #[error("approval store unavailable")]
    Store(#[from] sqlx::Error),
    #[error("stored approval is inconsistent: {0}")]
    Corrupt(&'static str),
    #[error("the worker no longer owns the job")]
    LeaseLost,
    #[error("the requester cannot approve their own action")]
    SelfApproval,
}

fn count(row: &sqlx::postgres::PgRow, name: &str) -> Result<u64, ApprovalStoreError> {
    let value: i64 = row.try_get(name)?;
    Ok(u64::try_from(value).unwrap_or(0))
}

/// A request plus the exact actions it covers. The store mints the request id
/// and manifest hash; `created_at` is explicit so tests can construct an
/// already-expired request without sleeping.
#[derive(Clone)]
pub struct NewApproval {
    pub job_id: Uuid,
    pub tenant_id: String,
    pub customer_id: Option<String>,
    pub mode: ApprovalMode,
    pub actions: Vec<ActionIntent>,
    pub requested_by: Actor,
    pub created_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
}

/// The admission-side action built from a job's type and input. The store mints
/// the job id first, inside one transaction, then builds the action and request.
#[derive(Clone, Debug)]
pub struct ApprovalSpec {
    pub mode: ApprovalMode,
    pub risk_classes: Vec<RiskClass>,
    pub scopes: Vec<String>,
    pub requested_by: Actor,
    pub policy_version: String,
    pub step_id: String,
    pub target: Option<String>,
    pub expires_at: OffsetDateTime,
}

#[derive(Clone)]
pub struct ParkSpec {
    pub requested_by: Actor,
    pub expires_at: OffsetDateTime,
}

#[derive(Debug, thiserror::Error)]
pub enum AdmissionError {
    #[error(transparent)]
    Approval(#[from] ApprovalStoreError),
    #[error(transparent)]
    Domain(#[from] ApprovalError),
    #[error("job store: {0}")]
    Job(StoreError),
    #[error("job is not awaiting approval")]
    NotAwaiting,
    #[error("job is not running")]
    NotRunning,
    #[error("requester does not own the job")]
    Requester,
    #[error("the requester cannot approve their own action")]
    SelfApproval,
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
}

impl From<StoreError> for AdmissionError {
    fn from(error: StoreError) -> Self {
        Self::Job(error)
    }
}

/// Current approval queue for the operations read model.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ApprovalOpsSummary {
    pub pending: u64,
    pub expiring_within_hour: u64,
}

#[async_trait]
pub trait ApprovalStore: Send + Sync {
    async fn create(&self, new: NewApproval) -> Result<ApprovalRecord, ApprovalStoreError>;
    async fn get(&self, tenant_id: &str, id: Uuid) -> Result<ApprovalRecord, ApprovalStoreError>;
    async fn decide(
        &self,
        tenant_id: &str,
        id: Uuid,
        now: OffsetDateTime,
        approver: Actor,
        decision: Decision,
        reason: Option<String>,
    ) -> Result<ApprovalRecord, ApprovalStoreError>;
    /// Append a per-item decision for a manifest. It does not move the job;
    /// the request decision remains the release gate.
    #[allow(
        clippy::too_many_arguments,
        reason = "the parameters are distinct values with no natural grouping"
    )]
    async fn decide_item(
        &self,
        tenant_id: &str,
        id: Uuid,
        action_id: &ActionId,
        now: OffsetDateTime,
        approver: Actor,
        decision: Decision,
        reason: Option<String>,
    ) -> Result<ApprovalRecord, ApprovalStoreError>;
    async fn consume(
        &self,
        tenant_id: &str,
        id: Uuid,
        now: OffsetDateTime,
        action: &ActionIntent,
        attempt: u32,
        claim: &Claim,
    ) -> Result<ApprovalConsumption, ApprovalStoreError>;
    /// Append a revocation event. The caller owns the job transition; the
    /// store refuses a second revocation.
    async fn revoke(
        &self,
        tenant_id: &str,
        id: Uuid,
        now: OffsetDateTime,
        actor: Actor,
        reason: Option<String>,
    ) -> Result<ApprovalRecord, ApprovalStoreError>;
    /// Append the connector outcome for a consumed attempt. One outcome per
    /// `(action_id, attempt)`; a duplicate returns the first row.
    #[allow(
        clippy::too_many_arguments,
        reason = "the parameters are distinct values with no natural grouping"
    )]
    async fn record_outcome(
        &self,
        tenant_id: &str,
        id: Uuid,
        action: &ActionIntent,
        attempt: u32,
        kind: ApprovalEventKind,
        error_code: Option<String>,
        receipt: Option<&NoteReceipt>,
        now: OffsetDateTime,
    ) -> Result<ApprovalEvent, ApprovalStoreError>;
    async fn pending(
        &self,
        tenant_id: &str,
        now: OffsetDateTime,
        limit: u32,
    ) -> Result<Vec<ApprovalSummary>, ApprovalStoreError> {
        self.pending_page(tenant_id, now, None, limit)
            .await
    }
    /// Pending approvals after `(created_at, id)`, oldest first. `None` starts
    /// at the beginning. The pair is the cursor; callers page with the last
    /// item they received.
    async fn pending_page(
        &self,
        tenant_id: &str,
        now: OffsetDateTime,
        after: Option<(OffsetDateTime, Uuid)>,
        limit: u32,
    ) -> Result<Vec<ApprovalSummary>, ApprovalStoreError>;
    /// Pending count across tenants, plus those expiring within an hour.
    /// Postgres also requires the job to still be `awaiting_approval`; the
    /// in-memory adapter cannot see jobs and trusts the approval records.
    async fn pending_count(
        &self,
        now: OffsetDateTime,
    ) -> Result<ApprovalOpsSummary, ApprovalStoreError>;
    async fn for_job(
        &self,
        tenant_id: &str,
        job_id: Uuid,
    ) -> Result<Vec<ApprovalRecord>, ApprovalStoreError> {
        self.for_job_page(tenant_id, job_id, None, u32::MAX)
            .await
    }
    /// One job's approvals after `(created_at, id)`, oldest first. A job can
    /// be parked more than once, so the list is not schema-bounded.
    async fn for_job_page(
        &self,
        tenant_id: &str,
        job_id: Uuid,
        after: Option<(OffsetDateTime, Uuid)>,
        limit: u32,
    ) -> Result<Vec<ApprovalRecord>, ApprovalStoreError>;
    /// Oldest-first audit export with an `after` cursor. Pair `after` with
    /// `after_id` to page rows that share a timestamp; export is a read model,
    /// not a retention substitute.
    async fn export(
        &self,
        tenant_id: &str,
        after: Option<OffsetDateTime>,
        after_id: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<ApprovalRecord>, ApprovalStoreError>;
}

#[async_trait]
pub trait AdmissionStore: Send + Sync {
    async fn create_with_approval_status(
        &self,
        new: NewJob,
        spec: ApprovalSpec,
    ) -> Result<(super::JobCreation, Option<ApprovalRecord>), AdmissionError>;

    #[cfg(test)]
    async fn create_with_approval(
        &self,
        new: NewJob,
        spec: ApprovalSpec,
    ) -> Result<(Job, ApprovalRecord), AdmissionError> {
        let (creation, record) = self
            .create_with_approval_status(new, spec)
            .await?;
        Ok((creation.job, record.expect("new gated job has an approval")))
    }

    async fn decide_and_resume(
        &self,
        tenant_id: &str,
        approval_id: Uuid,
        now: OffsetDateTime,
        approver: Actor,
        decision: Decision,
        reason: Option<String>,
    ) -> Result<(ApprovalRecord, Job), AdmissionError>;

    /// Atomically create an approval request and move a claimed running job to
    /// `awaiting_approval`, releasing the lease. A stale claim is rejected.
    async fn park_for_approval(
        &self,
        job: &Job,
        claim: &Claim,
        actions: Vec<ActionIntent>,
        spec: ParkSpec,
    ) -> Result<(Job, ApprovalRecord), AdmissionError>;

    /// Append a revocation and fail a waiting/queued job in one transaction.
    /// A running or terminal job is returned unchanged after the event.
    async fn revoke_and_fail(
        &self,
        tenant_id: &str,
        approval_id: Uuid,
        now: OffsetDateTime,
        actor: Actor,
        reason: Option<String>,
    ) -> Result<(ApprovalRecord, Job), AdmissionError>;

    /// Fail jobs whose undecided approval has expired. Returns the updated
    /// records so the caller can emit evidence and metrics.
    async fn expire_overdue(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> Result<Vec<(ApprovalRecord, Job)>, AdmissionError>;
}

impl ApprovalRecord {
    fn from_parts(
        request: ApprovalRequest,
        items: Vec<ApprovalItem>,
        decision: Option<ApprovalDecision>,
        item_decisions: Vec<ApprovalItemDecision>,
        consumptions: Vec<ApprovalConsumption>,
        events: Vec<ApprovalEvent>,
    ) -> Result<Self, ApprovalStoreError> {
        if items.is_empty() {
            return Err(ApprovalStoreError::Corrupt("empty approval"));
        }
        if !matches!(
            (request.mode, items.len()),
            (ApprovalMode::Single, 1) | (ApprovalMode::Manifest, 1..=256)
        ) {
            return Err(ApprovalStoreError::Corrupt("approval mode and item count"));
        }
        if items
            .iter()
            .enumerate()
            .any(|(index, item)| item.item_index as usize != index)
        {
            return Err(ApprovalStoreError::Corrupt("approval item order"));
        }
        let actions: Vec<ActionIntent> = items
            .iter()
            .map(|item| item.action.clone())
            .collect();
        if actions
            .iter()
            .any(|action| action.job_id != request.job_id)
        {
            return Err(ApprovalStoreError::Corrupt("approval action job"));
        }
        if !request.verify_manifest(&actions) {
            return Err(ApprovalStoreError::Corrupt("manifest hash"));
        }
        if events.iter().any(|event| {
            event.approval_id != request.id
                || !event.verify_hash()
                || event
                    .action_id
                    .as_ref()
                    .is_some_and(|id| {
                        !actions
                            .iter()
                            .any(|action| &action.id == id)
                    })
        }) {
            return Err(ApprovalStoreError::Corrupt("approval event"));
        }
        if item_decisions.iter().any(|decision| {
            decision.approval_id != request.id
                || !decision.verify_hash()
                || !actions
                    .iter()
                    .any(|action| action.id == decision.action_id)
        }) {
            return Err(ApprovalStoreError::Corrupt("approval item decision"));
        }

        Ok(Self {
            request,
            items,
            decision,
            item_decisions,
            consumptions,
            events,
        })
    }
}

fn hash_bytes(value: Vec<u8>) -> Result<[u8; 32], ApprovalStoreError> {
    value
        .try_into()
        .map_err(|_| ApprovalStoreError::Corrupt("hash length"))
}

fn unique_violation(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|database| database.code())
        .is_some_and(|code| code == "23505")
}

fn request_from_row(row: &sqlx::postgres::PgRow) -> Result<ApprovalRequest, ApprovalStoreError> {
    let mode: String = row.try_get("mode")?;
    let mode = ApprovalMode::parse(&mode).ok_or(ApprovalStoreError::Corrupt("approval mode"))?;

    let request = ApprovalRequest {
        id: row.try_get("id")?,
        job_id: row.try_get("job_id")?,
        tenant_id: row.try_get("tenant_id")?,
        customer_id: row.try_get("customer_id")?,
        mode,
        manifest_hash: hash_bytes(row.try_get("manifest_hash")?)?,
        request_hash: hash_bytes(row.try_get("request_hash")?)?,
        requested_by: Actor {
            sub: row.try_get("requested_by_sub")?,
            iss: row.try_get("requested_by_iss")?,
        },
        created_at: row.try_get("created_at")?,
        expires_at: row.try_get("expires_at")?,
    };

    if !request.verify_request_hash() {
        return Err(ApprovalStoreError::Corrupt("request hash"));
    }

    Ok(request)
}

async fn request_by_id(
    transaction: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    id: Uuid,
    lock: bool,
) -> Result<ApprovalRequest, ApprovalStoreError> {
    let query = if lock {
        "SELECT id, job_id, tenant_id, customer_id, mode, manifest_hash,
                request_hash, requested_by_sub, requested_by_iss,
                created_at, expires_at
         FROM approval_requests
         WHERE tenant_id = $1 AND id = $2
         FOR UPDATE"
    } else {
        "SELECT id, job_id, tenant_id, customer_id, mode, manifest_hash,
                request_hash, requested_by_sub, requested_by_iss,
                created_at, expires_at
         FROM approval_requests
         WHERE tenant_id = $1 AND id = $2"
    };

    let row = sqlx::query(query)
        .bind(tenant_id)
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await?
        .ok_or(ApprovalError::NotFound)?;

    request_from_row(&row)
}

async fn requests_by_ids(
    transaction: &mut Transaction<'_, Postgres>,
    ids: &[Uuid],
) -> Result<Vec<ApprovalRequest>, ApprovalStoreError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let rows = sqlx::query(
        "SELECT id, job_id, tenant_id, customer_id, mode, manifest_hash,
                request_hash, requested_by_sub, requested_by_iss,
                created_at, expires_at
         FROM approval_requests
         WHERE id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(&mut **transaction)
    .await?;

    rows.iter()
        .map(request_from_row)
        .collect()
}

fn action_from_row(row: &sqlx::postgres::PgRow) -> Result<ActionIntent, ApprovalStoreError> {
    let risks: Vec<String> = row.try_get("risk_classes")?;
    let risks = risks
        .iter()
        .map(|risk| RiskClass::parse(risk))
        .collect::<Option<Vec<_>>>()
        .ok_or(ApprovalStoreError::Corrupt("risk class"))?;
    let arguments: Json<Value> = row.try_get("arguments")?;
    let scopes: Vec<String> = row.try_get("scopes")?;
    let action = ActionIntent::new(
        row.try_get("job_id")?,
        row.try_get::<String, _>("step_id")?,
        row.try_get::<i32, _>("action_index")? as u32,
        row.try_get::<String, _>("tool_name")?,
        arguments.0,
        row.try_get("target")?,
        risks,
        row.try_get::<String, _>("policy_version")?,
        row.try_get("created_at")?,
    )
    .and_then(|action| action.with_scopes(scopes))
    .map_err(|_| ApprovalStoreError::Corrupt("action intent"))?;

    if row.try_get::<String, _>("id")? != action.id.as_str()
        || hash_bytes(row.try_get("payload_hash")?)? != action.payload_hash
        || !action.verify_hash()
    {
        return Err(ApprovalStoreError::Corrupt("action hash"));
    }

    Ok(action)
}

fn decision_from_row(row: &sqlx::postgres::PgRow) -> Result<ApprovalDecision, ApprovalStoreError> {
    let decision: String = row.try_get("decision")?;
    let decision =
        Decision::parse(&decision).ok_or(ApprovalStoreError::Corrupt("approval decision"))?;
    let approval = ApprovalDecision {
        id: row.try_get("id")?,
        approval_id: row.try_get("approval_id")?,
        approver: Actor {
            sub: row.try_get("approver_sub")?,
            iss: row.try_get("approver_iss")?,
        },
        decision,
        reason: row.try_get("reason")?,
        decided_at: row.try_get("decided_at")?,
        decision_hash: hash_bytes(row.try_get("decision_hash")?)?,
    };

    if !approval.verify_hash() {
        return Err(ApprovalStoreError::Corrupt("decision hash"));
    }

    Ok(approval)
}

fn item_decision_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<ApprovalItemDecision, ApprovalStoreError> {
    let decision: String = row.try_get("decision")?;
    let decision =
        Decision::parse(&decision).ok_or(ApprovalStoreError::Corrupt("item decision"))?;
    let record = ApprovalItemDecision {
        id: row.try_get("id")?,
        approval_id: row.try_get("approval_id")?,
        action_id: ActionId::try_from(row.try_get::<String, _>("action_id")?)
            .map_err(|_| ApprovalStoreError::Corrupt("item decision action"))?,
        approver: Actor {
            sub: row.try_get("approver_sub")?,
            iss: row.try_get("approver_iss")?,
        },
        decision,
        reason: row.try_get("reason")?,
        decided_at: row.try_get("decided_at")?,
        decision_hash: hash_bytes(row.try_get("decision_hash")?)?,
    };
    if !record.verify_hash() {
        return Err(ApprovalStoreError::Corrupt("item decision hash"));
    }

    Ok(record)
}

fn event_from_row(row: &sqlx::postgres::PgRow) -> Result<ApprovalEvent, ApprovalStoreError> {
    let kind: String = row.try_get("kind")?;
    let kind = ApprovalEventKind::parse(&kind)
        .ok_or(ApprovalStoreError::Corrupt("approval event kind"))?;
    let action_id: Option<String> = row.try_get("action_id")?;
    let action_id = action_id
        .map(ActionId::try_from)
        .transpose()
        .map_err(|_| ApprovalStoreError::Corrupt("approval event action"))?;
    let event = ApprovalEvent {
        id: row.try_get("id")?,
        approval_id: row.try_get("approval_id")?,
        action_id,
        kind,
        actor: row
            .try_get::<Option<String>, _>("actor_sub")?
            .map(|sub| -> Result<Actor, ApprovalStoreError> {
                Ok(Actor {
                    sub,
                    iss: row.try_get("actor_iss")?,
                })
            })
            .transpose()?,
        reason: row.try_get("reason")?,
        error_code: row.try_get("error_code")?,
        attempt: row
            .try_get::<Option<i32>, _>("attempt")?
            .map(|attempt| attempt as u32),
        happened_at: row.try_get("happened_at")?,
        event_hash: hash_bytes(row.try_get("event_hash")?)?,
    };

    if !event.verify_hash() {
        return Err(ApprovalStoreError::Corrupt("approval event hash"));
    }

    Ok(event)
}

async fn blocking_event(
    transaction: &mut Transaction<'_, Postgres>,
    approval_id: Uuid,
) -> Result<Option<ApprovalEventKind>, ApprovalStoreError> {
    let kind: Option<String> = sqlx::query_scalar(
        "SELECT kind FROM approval_events
         WHERE approval_id = $1 AND kind IN ('expired', 'revoked')
         LIMIT 1",
    )
    .bind(approval_id)
    .fetch_optional(&mut **transaction)
    .await?;

    kind.map(|kind| {
        ApprovalEventKind::parse(&kind).ok_or(ApprovalStoreError::Corrupt("approval event kind"))
    })
    .transpose()
}

async fn outcome_event(
    transaction: &mut Transaction<'_, Postgres>,
    approval_id: Uuid,
    action_id: &ActionId,
    attempt: i32,
) -> Result<Option<ApprovalEvent>, ApprovalStoreError> {
    let row = sqlx::query(
        "SELECT id, approval_id, action_id, kind, actor_sub, actor_iss, reason,
                error_code, attempt, happened_at, event_hash
         FROM approval_events
         WHERE approval_id = $1 AND action_id = $2 AND attempt = $3
           AND kind IN ('outcome_succeeded', 'outcome_failed', 'outcome_unknown')
         LIMIT 1",
    )
    .bind(approval_id)
    .bind(action_id.as_str())
    .bind(attempt)
    .fetch_optional(&mut **transaction)
    .await?;

    row.as_ref()
        .map(event_from_row)
        .transpose()
}

fn consumption_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<ApprovalConsumption, ApprovalStoreError> {
    let payload_hash = hash_bytes(row.try_get("payload_hash")?)?;
    let computed = ActionId::new(
        row.try_get("job_id")?,
        &row.try_get::<String, _>("step_id")?,
        row.try_get::<i32, _>("action_index")? as u32,
        &payload_hash,
    )
    .map_err(|_| ApprovalStoreError::Corrupt("action id"))?;
    if row.try_get::<String, _>("action_id")? != computed.as_str() {
        return Err(ApprovalStoreError::Corrupt("consumption action id"));
    }

    Ok(ApprovalConsumption {
        approval_id: row.try_get("approval_id")?,
        action_id: computed,
        attempt: row.try_get::<i32, _>("attempt")? as u32,
        consumed_at: row.try_get("consumed_at")?,
    })
}

async fn record_for(
    transaction: &mut Transaction<'_, Postgres>,
    request: ApprovalRequest,
) -> Result<ApprovalRecord, ApprovalStoreError> {
    records_for(transaction, vec![request])
        .await?
        .pop()
        .ok_or(ApprovalStoreError::Corrupt("missing approval record"))
}

async fn records_for(
    transaction: &mut Transaction<'_, Postgres>,
    requests: Vec<ApprovalRequest>,
) -> Result<Vec<ApprovalRecord>, ApprovalStoreError> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }

    let ids: Vec<Uuid> = requests
        .iter()
        .map(|request| request.id)
        .collect();

    let item_rows = sqlx::query(
        "SELECT i.approval_id, i.item_index, a.id, a.job_id, a.step_id,
                a.action_index, a.tool_name, a.arguments, a.target,
                a.risk_classes, a.scopes, a.payload_hash, a.policy_version,
                a.created_at
         FROM approval_request_items i
         JOIN action_intents a ON a.id = i.action_id
         WHERE i.approval_id = ANY($1)
         ORDER BY i.approval_id, i.item_index",
    )
    .bind(&ids)
    .fetch_all(&mut **transaction)
    .await?;
    let mut items: HashMap<Uuid, Vec<ApprovalItem>> = HashMap::new();
    for row in item_rows {
        items
            .entry(row.try_get("approval_id")?)
            .or_default()
            .push(ApprovalItem {
                action: action_from_row(&row)?,
                item_index: row.try_get::<i32, _>("item_index")? as u32,
            });
    }

    let decision_rows = sqlx::query(
        "SELECT id, approval_id, approver_sub, approver_iss, decision, reason,
                decided_at, decision_hash
         FROM approval_decisions
         WHERE approval_id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut **transaction)
    .await?;
    let mut decisions = HashMap::new();
    for row in decision_rows {
        let decision = decision_from_row(&row)?;
        decisions.insert(decision.approval_id, decision);
    }

    let consumption_rows = sqlx::query(
        "SELECT c.approval_id, c.action_id, c.attempt, c.consumed_at,
                a.job_id, a.step_id, a.action_index, a.payload_hash
         FROM approval_consumptions c
         JOIN action_intents a ON a.id = c.action_id
         WHERE c.approval_id = ANY($1)
         ORDER BY c.approval_id, c.consumed_at, c.attempt",
    )
    .bind(&ids)
    .fetch_all(&mut **transaction)
    .await?;
    let mut consumptions: HashMap<Uuid, Vec<ApprovalConsumption>> = HashMap::new();
    for row in consumption_rows {
        let consumption = consumption_from_row(&row)?;
        consumptions
            .entry(consumption.approval_id)
            .or_default()
            .push(consumption);
    }

    let item_decision_rows = sqlx::query(
        "SELECT id, approval_id, action_id, approver_sub, approver_iss, decision,
                reason, decided_at, decision_hash
         FROM approval_item_decisions
         WHERE approval_id = ANY($1)
         ORDER BY approval_id, decided_at, id",
    )
    .bind(&ids)
    .fetch_all(&mut **transaction)
    .await?;
    let mut item_decisions: HashMap<Uuid, Vec<ApprovalItemDecision>> = HashMap::new();
    for row in item_decision_rows {
        let decision = item_decision_from_row(&row)?;
        item_decisions
            .entry(decision.approval_id)
            .or_default()
            .push(decision);
    }

    let event_rows = sqlx::query(
        "SELECT id, approval_id, action_id, kind, actor_sub, actor_iss, reason,
                error_code, attempt, happened_at, event_hash
         FROM approval_events
         WHERE approval_id = ANY($1)
         ORDER BY approval_id, happened_at, id",
    )
    .bind(&ids)
    .fetch_all(&mut **transaction)
    .await?;
    let mut events: HashMap<Uuid, Vec<ApprovalEvent>> = HashMap::new();
    for row in event_rows {
        let event = event_from_row(&row)?;
        events
            .entry(event.approval_id)
            .or_default()
            .push(event);
    }

    requests
        .into_iter()
        .map(|request| {
            let id = request.id;
            ApprovalRecord::from_parts(
                request,
                items.remove(&id).unwrap_or_default(),
                decisions.remove(&id),
                item_decisions
                    .remove(&id)
                    .unwrap_or_default(),
                consumptions
                    .remove(&id)
                    .unwrap_or_default(),
                events.remove(&id).unwrap_or_default(),
            )
        })
        .collect()
}

async fn insert_decision(
    transaction: &mut Transaction<'_, Postgres>,
    request: &ApprovalRequest,
    now: OffsetDateTime,
    approver: Actor,
    decision: Decision,
    reason: Option<String>,
) -> Result<(), ApprovalStoreError> {
    if approver.sub == request.requested_by.sub {
        return Err(ApprovalStoreError::SelfApproval);
    }
    let already: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM approval_decisions WHERE approval_id = $1")
            .bind(request.id)
            .fetch_optional(&mut **transaction)
            .await?;
    if already.is_some() {
        return Err(ApprovalError::AlreadyDecided.into());
    }

    let decision = ApprovalDecision::new(request.id, approver, decision, reason, now)?;
    sqlx::query(
        "INSERT INTO approval_decisions
         (id, approval_id, approver_sub, approver_iss, decision, reason,
          decided_at, decision_hash)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(decision.id)
    .bind(decision.approval_id)
    .bind(&decision.approver.sub)
    .bind(&decision.approver.iss)
    .bind(decision.decision.as_str())
    .bind(&decision.reason)
    .bind(decision.decided_at)
    .bind(decision.decision_hash.to_vec())
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

async fn insert_approval_records(
    transaction: &mut Transaction<'_, Postgres>,
    request: &ApprovalRequest,
    actions: &[ActionIntent],
) -> Result<(), ApprovalStoreError> {
    // One statement per table, not one per item: a manifest may carry 256
    // actions, and a round trip each made creation a 512-statement
    // transaction.
    let indices: Vec<i32> = actions
        .iter()
        .map(|action| {
            i32::try_from(action.action_index)
                .map_err(|_| ApprovalError::Invalid("action_index is too large"))
        })
        .collect::<Result<_, _>>()?;

    if !actions.is_empty() {
        let mut intents = QueryBuilder::new(
            "INSERT INTO action_intents
             (id, job_id, step_id, action_index, tool_name, arguments, target,
              risk_classes, scopes, payload_hash, policy_version, created_at) ",
        );
        intents.push_values(actions.iter().zip(&indices), |mut row, (action, index)| {
            let risks: Vec<String> = action
                .risk_classes
                .iter()
                .map(|risk| risk.as_str().to_owned())
                .collect();
            row.push_bind(action.id.as_str())
                .push_bind(action.job_id)
                .push_bind(&action.step_id)
                .push_bind(*index)
                .push_bind(&action.tool_name)
                .push_bind(Json(&action.arguments))
                .push_bind(&action.target)
                .push_bind(risks)
                .push_bind(&action.scopes)
                .push_bind(action.payload_hash.to_vec())
                .push_bind(&action.policy_version)
                .push_bind(action.created_at);
        });
        intents.push(" ON CONFLICT (id) DO NOTHING");
        intents
            .build()
            .execute(&mut **transaction)
            .await?;
    }

    sqlx::query(
        "INSERT INTO approval_requests
         (id, job_id, tenant_id, customer_id, mode, manifest_hash, request_hash,
          requested_by_sub, requested_by_iss, created_at, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(request.id)
    .bind(request.job_id)
    .bind(&request.tenant_id)
    .bind(&request.customer_id)
    .bind(request.mode.as_str())
    .bind(request.manifest_hash.to_vec())
    .bind(request.request_hash.to_vec())
    .bind(&request.requested_by.sub)
    .bind(&request.requested_by.iss)
    .bind(request.created_at)
    .bind(request.expires_at)
    .execute(&mut **transaction)
    .await?;

    if !actions.is_empty() {
        let mut items = QueryBuilder::new(
            "INSERT INTO approval_request_items (approval_id, action_id, item_index) ",
        );
        items.push_values(actions.iter().enumerate(), |mut row, (index, action)| {
            // `actions.len()` fits in i32 because `indices` converted every
            // action_index above; the item index is bounded by the same length.
            row.push_bind(request.id)
                .push_bind(action.id.as_str())
                .push_bind(index as i32);
        });
        items
            .build()
            .execute(&mut **transaction)
            .await?;
    }

    Ok(())
}

async fn insert_event(
    transaction: &mut Transaction<'_, Postgres>,
    event: &ApprovalEvent,
) -> Result<(), ApprovalStoreError> {
    sqlx::query(
        "INSERT INTO approval_events
         (id, approval_id, action_id, kind, actor_sub, actor_iss, reason,
          error_code, attempt, happened_at, event_hash)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(event.id)
    .bind(event.approval_id)
    .bind(
        event
            .action_id
            .as_ref()
            .map(ActionId::as_str),
    )
    .bind(event.kind.as_str())
    .bind(
        event
            .actor
            .as_ref()
            .map(|actor| actor.sub.as_str()),
    )
    .bind(
        event
            .actor
            .as_ref()
            .and_then(|actor| actor.iss.as_deref()),
    )
    .bind(&event.reason)
    .bind(&event.error_code)
    .bind(
        event
            .attempt
            .map(i32::try_from)
            .transpose()
            .map_err(|_| ApprovalError::Invalid("event attempt is too large"))?,
    )
    .bind(event.happened_at)
    .bind(event.event_hash.to_vec())
    .execute(&mut **transaction)
    .await?;

    Ok(())
}

async fn insert_note_receipt(
    transaction: &mut Transaction<'_, Postgres>,
    request: &ApprovalRequest,
    event: &ApprovalEvent,
    action: &ActionIntent,
    receipt: &NoteReceipt,
) -> Result<(), ApprovalStoreError> {
    let matches = request
        .customer_id
        .as_deref()
        .is_some_and(|customer| {
            receipt.matches(
                action,
                &request.tenant_id,
                customer,
                &request.requested_by.sub,
            )
        });
    if !matches
        || !matches!(
            event.kind,
            ApprovalEventKind::OutcomeSucceeded | ApprovalEventKind::ReconciledExecuted
        )
    {
        return Err(ApprovalError::Invalid("receipt does not match the approved action").into());
    }
    sqlx::query(
        "INSERT INTO runtime_evidence (event_id, tenant_id, approval_id, job_id, kind, occurred_at, detail)
         VALUES ($1, $2, $3, $4, 'target_receipt', $5,
                 jsonb_build_object('event_id', $6::uuid, 'attempt', $7::bigint, 'target', $8::text, 'receipt', $9::jsonb))",
    ).bind(format!("target_receipt:{}", event.id)).bind(&request.tenant_id).bind(request.id)
        .bind(request.job_id).bind(event.happened_at).bind(event.id).bind(event.attempt.map(i64::from))
        .bind(&action.target).bind(Json(receipt)).execute(&mut **transaction).await?;
    Ok(())
}

async fn insert_events(
    transaction: &mut Transaction<'_, Postgres>,
    events: &[ApprovalEvent],
) -> Result<(), ApprovalStoreError> {
    if events.is_empty() {
        return Ok(());
    }

    // One statement for the whole expiry selection, not one per row.
    let attempts: Vec<Option<i32>> = events
        .iter()
        .map(|event| {
            event
                .attempt
                .map(i32::try_from)
                .transpose()
                .map_err(|_| ApprovalError::Invalid("event attempt is too large"))
        })
        .collect::<Result<_, _>>()?;

    let mut query = QueryBuilder::new(
        "INSERT INTO approval_events
         (id, approval_id, action_id, kind, actor_sub, actor_iss, reason,
          error_code, attempt, happened_at, event_hash) ",
    );
    query.push_values(events.iter().zip(&attempts), |mut row, (event, attempt)| {
        row.push_bind(event.id)
            .push_bind(event.approval_id)
            .push_bind(
                event
                    .action_id
                    .as_ref()
                    .map(ActionId::as_str),
            )
            .push_bind(event.kind.as_str())
            .push_bind(
                event
                    .actor
                    .as_ref()
                    .map(|actor| actor.sub.as_str()),
            )
            .push_bind(
                event
                    .actor
                    .as_ref()
                    .and_then(|actor| actor.iss.as_deref()),
            )
            .push_bind(&event.reason)
            .push_bind(&event.error_code)
            .push_bind(*attempt)
            .push_bind(event.happened_at)
            .push_bind(event.event_hash.to_vec());
    });
    query
        .build()
        .execute(&mut **transaction)
        .await?;

    Ok(())
}

#[derive(Clone)]
pub struct PgApprovalStore {
    pool: PgPool,
    tenant_job_limit: u32,
}

impl PgApprovalStore {
    pub fn new(pool: PgPool) -> Self {
        Self::with_tenant_job_limit(pool, crate::config::DEFAULT_TENANT_JOB_LIMIT)
    }

    pub fn with_tenant_job_limit(pool: PgPool, tenant_job_limit: u32) -> Self {
        Self {
            pool,
            tenant_job_limit,
        }
    }
}

#[async_trait]
impl ApprovalStore for PgApprovalStore {
    async fn create(&self, new: NewApproval) -> Result<ApprovalRecord, ApprovalStoreError> {
        let request = ApprovalRequest::new(
            new.job_id,
            new.tenant_id,
            new.customer_id,
            new.mode,
            &new.actions,
            new.requested_by,
            new.created_at,
            new.expires_at,
        )?;
        let mut transaction = self.pool.begin().await?;

        // The tenant must own the job. A missing job and another tenant's job
        // are the same answer.
        let job = sqlx::query("SELECT tenant_id, subject FROM jobs WHERE id = $1")
            .bind(new.job_id)
            .fetch_optional(&mut *transaction)
            .await?;
        let Some(job) = job else {
            return Err(ApprovalError::NotFound.into());
        };
        let job_tenant: String = job.try_get("tenant_id")?;
        let job_subject: Option<String> = job.try_get("subject")?;
        if job_tenant != request.tenant_id
            || job_subject.as_deref() != Some(request.requested_by.sub.as_str())
        {
            return Err(ApprovalError::NotFound.into());
        }

        // An identical single-action retry returns the request that already
        // covers this exact action. A denied or expired request is not reused;
        // a new request may reference the same immutable action intent.
        if new.actions.len() == 1 {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1)::bigint)")
                .bind(new.actions[0].id.as_str())
                .execute(&mut *transaction)
                .await?;

            let existing = sqlx::query(
                "SELECT r.id, r.expires_at, d.decision
                 FROM approval_request_items i
                 JOIN approval_requests r ON r.id = i.approval_id
                 LEFT JOIN approval_decisions d ON d.approval_id = r.id
                 WHERE i.action_id = $1 AND r.tenant_id = $2
                   AND NOT EXISTS (
                       SELECT 1 FROM approval_events e
                       WHERE e.approval_id = r.id
                         AND e.kind IN ('expired', 'revoked')
                   )
                 ORDER BY r.created_at DESC, r.id
                 LIMIT 1",
            )
            .bind(new.actions[0].id.as_str())
            .bind(&request.tenant_id)
            .fetch_optional(&mut *transaction)
            .await?;

            if let Some(row) = existing {
                let expires_at: OffsetDateTime = row.try_get("expires_at")?;
                let decision: Option<String> = row.try_get("decision")?;
                let reusable = expires_at > request.created_at
                    && matches!(decision.as_deref(), None | Some("allow"));
                if reusable {
                    let id: Uuid = row.try_get("id")?;
                    transaction.rollback().await?;
                    return self.get(&request.tenant_id, id).await;
                }
            }
        }

        insert_approval_records(&mut transaction, &request, &new.actions).await?;
        let record = record_for(&mut transaction, request).await?;
        transaction.commit().await?;
        Ok(record)
    }

    async fn get(&self, tenant_id: &str, id: Uuid) -> Result<ApprovalRecord, ApprovalStoreError> {
        let mut transaction = self.pool.begin().await?;
        let request = request_by_id(&mut transaction, tenant_id, id, false).await?;
        let record = record_for(&mut transaction, request).await?;
        transaction.commit().await?;

        Ok(record)
    }

    async fn decide(
        &self,
        tenant_id: &str,
        id: Uuid,
        now: OffsetDateTime,
        approver: Actor,
        decision: Decision,
        reason: Option<String>,
    ) -> Result<ApprovalRecord, ApprovalStoreError> {
        let mut transaction = self.pool.begin().await?;
        let request = request_by_id(&mut transaction, tenant_id, id, true).await?;

        if now >= request.expires_at {
            if blocking_event(&mut transaction, id)
                .await?
                .is_none()
            {
                let event = ApprovalEvent::new(
                    id,
                    None,
                    ApprovalEventKind::Expired,
                    None,
                    None,
                    None,
                    None,
                    now,
                )?;
                insert_event(&mut transaction, &event).await?;
            }
            transaction.commit().await?;
            return Err(ApprovalError::Expired.into());
        }
        if let Some(kind) = blocking_event(&mut transaction, id).await? {
            return Err(match kind {
                ApprovalEventKind::Revoked => ApprovalError::Revoked.into(),
                ApprovalEventKind::Expired => ApprovalError::Expired.into(),
                _ => ApprovalStoreError::Corrupt("blocking event kind"),
            });
        }
        insert_decision(&mut transaction, &request, now, approver, decision, reason).await?;

        let record = record_for(&mut transaction, request).await?;
        transaction.commit().await?;
        Ok(record)
    }

    async fn decide_item(
        &self,
        tenant_id: &str,
        id: Uuid,
        action_id: &ActionId,
        now: OffsetDateTime,
        approver: Actor,
        decision: Decision,
        reason: Option<String>,
    ) -> Result<ApprovalRecord, ApprovalStoreError> {
        let mut transaction = self.pool.begin().await?;
        let request = request_by_id(&mut transaction, tenant_id, id, true).await?;
        if now >= request.expires_at {
            return Err(ApprovalError::Expired.into());
        }
        if let Some(kind) = blocking_event(&mut transaction, id).await? {
            return Err(match kind {
                ApprovalEventKind::Revoked => ApprovalError::Revoked.into(),
                ApprovalEventKind::Expired => ApprovalError::Expired.into(),
                _ => ApprovalStoreError::Corrupt("blocking event kind"),
            });
        }
        if approver.sub == request.requested_by.sub {
            return Err(ApprovalStoreError::SelfApproval);
        }
        let belongs: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM approval_request_items
             WHERE approval_id = $1 AND action_id = $2",
        )
        .bind(id)
        .bind(action_id.as_str())
        .fetch_optional(&mut *transaction)
        .await?;
        if belongs.is_none() {
            return Err(ApprovalError::NotFound.into());
        }
        let already: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM approval_item_decisions
             WHERE approval_id = $1 AND action_id = $2",
        )
        .bind(id)
        .bind(action_id.as_str())
        .fetch_optional(&mut *transaction)
        .await?;
        if already.is_some() {
            return Err(ApprovalError::AlreadyDecided.into());
        }

        let decision =
            ApprovalItemDecision::new(id, action_id.clone(), approver, decision, reason, now)?;
        sqlx::query(
            "INSERT INTO approval_item_decisions
             (id, approval_id, action_id, approver_sub, approver_iss, decision, reason,
              decided_at, decision_hash)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(decision.id)
        .bind(decision.approval_id)
        .bind(decision.action_id.as_str())
        .bind(&decision.approver.sub)
        .bind(&decision.approver.iss)
        .bind(decision.decision.as_str())
        .bind(&decision.reason)
        .bind(decision.decided_at)
        .bind(decision.decision_hash.to_vec())
        .execute(&mut *transaction)
        .await?;

        let record = record_for(&mut transaction, request).await?;
        transaction.commit().await?;
        Ok(record)
    }

    async fn consume(
        &self,
        tenant_id: &str,
        id: Uuid,
        now: OffsetDateTime,
        action: &ActionIntent,
        attempt: u32,
        claim: &Claim,
    ) -> Result<ApprovalConsumption, ApprovalStoreError> {
        let attempt =
            i32::try_from(attempt).map_err(|_| ApprovalError::Invalid("attempt is too large"))?;
        let mut transaction = self.pool.begin().await?;
        let request = request_by_id(&mut transaction, tenant_id, id, true).await?;

        if now >= request.expires_at {
            return Err(ApprovalError::Expired.into());
        }
        if let Some(kind) = blocking_event(&mut transaction, id).await? {
            return Err(match kind {
                ApprovalEventKind::Revoked => ApprovalError::Revoked.into(),
                ApprovalEventKind::Expired => ApprovalError::Expired.into(),
                _ => ApprovalStoreError::Corrupt("blocking event kind"),
            });
        }
        let decision: Option<String> =
            sqlx::query_scalar("SELECT decision FROM approval_decisions WHERE approval_id = $1")
                .bind(id)
                .fetch_optional(&mut *transaction)
                .await?;
        if decision.as_deref() != Some("allow") {
            return Err(ApprovalError::NotApproved.into());
        }
        let item_decision: Option<String> = sqlx::query_scalar(
            "SELECT decision FROM approval_item_decisions
             WHERE approval_id = $1 AND action_id = $2",
        )
        .bind(id)
        .bind(action.id.as_str())
        .fetch_optional(&mut *transaction)
        .await?;
        if item_decision.as_deref() == Some("deny") {
            return Err(ApprovalError::NotApproved.into());
        }
        let item = sqlx::query(
            "SELECT a.id, a.job_id, a.step_id, a.action_index, a.tool_name,
                    a.arguments, a.target, a.risk_classes, a.scopes, a.payload_hash,
                    a.policy_version, a.created_at
             FROM approval_request_items i
             JOIN action_intents a ON a.id = i.action_id
             WHERE i.approval_id = $1 AND i.action_id = $2",
        )
        .bind(id)
        .bind(action.id.as_str())
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(ApprovalError::NotApproved)?;
        let approved = action_from_row(&item)?;
        if approved.payload_hash != action.payload_hash || !action.verify_hash() {
            return Err(ApprovalError::NotApproved.into());
        }
        let claimed: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM jobs
             WHERE tenant_id = $1 AND id = $2 AND state = 'running'
               AND claimed_by = $3 AND lease_id = $4
             FOR SHARE",
        )
        .bind(tenant_id)
        .bind(request.job_id)
        .bind(&claim.worker_id)
        .bind(claim.lease_id)
        .fetch_optional(&mut *transaction)
        .await?;
        if claimed.is_none() {
            return Err(ApprovalStoreError::LeaseLost);
        }
        let consumed: Option<i32> = sqlx::query_scalar(
            "SELECT attempt FROM approval_consumptions
             WHERE action_id = $1 AND attempt = $2",
        )
        .bind(action.id.as_str())
        .bind(attempt)
        .fetch_optional(&mut *transaction)
        .await?;
        if consumed.is_some() {
            return Err(ApprovalError::AlreadyConsumed.into());
        }

        sqlx::query(
            "INSERT INTO approval_consumptions (approval_id, action_id, attempt, consumed_at)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(action.id.as_str())
        .bind(attempt)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(|error| {
            if unique_violation(&error) {
                ApprovalStoreError::Approval(ApprovalError::AlreadyConsumed)
            } else {
                ApprovalStoreError::Store(error)
            }
        })?;

        transaction.commit().await?;

        Ok(ApprovalConsumption {
            approval_id: id,
            action_id: action.id.clone(),
            attempt: attempt as u32,
            consumed_at: now,
        })
    }

    async fn pending_page(
        &self,
        tenant_id: &str,
        now: OffsetDateTime,
        after: Option<(OffsetDateTime, Uuid)>,
        limit: u32,
    ) -> Result<Vec<ApprovalSummary>, ApprovalStoreError> {
        let limit = i64::from(limit.clamp(1, 100));
        let (after_at, after_id) = after.unzip();
        let rows = sqlx::query(
            "SELECT r.id, r.job_id, r.tenant_id, r.customer_id, r.mode,
                    r.requested_by_sub, r.requested_by_iss,
                    r.created_at, r.expires_at,
                    (SELECT count(*) FROM approval_request_items i
                     WHERE i.approval_id = r.id) AS item_count
             FROM approval_requests r
             LEFT JOIN approval_decisions d ON d.approval_id = r.id
             WHERE r.tenant_id = $1 AND d.id IS NULL AND r.expires_at > $2
               AND NOT EXISTS (
                   SELECT 1 FROM approval_events e
                   WHERE e.approval_id = r.id AND e.kind = 'revoked'
               )
               AND EXISTS (
                   SELECT 1 FROM jobs j
                   WHERE j.id = r.job_id AND j.state = 'awaiting_approval'
               )
               AND ($4::timestamptz IS NULL OR (r.created_at, r.id) > ($4, $5))
             ORDER BY r.created_at, r.id
             LIMIT $3",
        )
        .bind(tenant_id)
        .bind(now)
        .bind(limit)
        .bind(after_at)
        .bind(after_id)
        .fetch_all(&self.pool)
        .await?;

        rows.iter()
            .map(|row| {
                let mode: String = row.try_get("mode")?;
                Ok(ApprovalSummary {
                    id: row.try_get("id")?,
                    job_id: row.try_get("job_id")?,
                    tenant_id: row.try_get("tenant_id")?,
                    customer_id: row.try_get("customer_id")?,
                    mode: ApprovalMode::parse(&mode)
                        .ok_or(ApprovalStoreError::Corrupt("approval mode"))?,
                    requested_by: Actor {
                        sub: row.try_get("requested_by_sub")?,
                        iss: row.try_get("requested_by_iss")?,
                    },
                    item_count: row.try_get::<i64, _>("item_count")? as usize,
                    created_at: row.try_get("created_at")?,
                    expires_at: row.try_get("expires_at")?,
                })
            })
            .collect()
    }

    async fn pending_count(
        &self,
        now: OffsetDateTime,
    ) -> Result<ApprovalOpsSummary, ApprovalStoreError> {
        let soon = now + time::Duration::hours(1);
        let row = sqlx::query(
            "SELECT
                (SELECT count(*) FROM approval_requests r
                 LEFT JOIN approval_decisions d ON d.approval_id = r.id
                 WHERE d.id IS NULL AND r.expires_at > $1
                   AND NOT EXISTS (
                       SELECT 1 FROM approval_events e
                       WHERE e.approval_id = r.id AND e.kind = 'revoked'
                   )
                   AND EXISTS (
                       SELECT 1 FROM jobs j
                       WHERE j.id = r.job_id AND j.state = 'awaiting_approval'
                   )) AS pending,
                (SELECT count(*) FROM approval_requests r
                 LEFT JOIN approval_decisions d ON d.approval_id = r.id
                 WHERE d.id IS NULL AND r.expires_at > $1 AND r.expires_at <= $2
                   AND NOT EXISTS (
                       SELECT 1 FROM approval_events e
                       WHERE e.approval_id = r.id AND e.kind = 'revoked'
                   )
                   AND EXISTS (
                       SELECT 1 FROM jobs j
                       WHERE j.id = r.job_id AND j.state = 'awaiting_approval'
                   )) AS expiring",
        )
        .bind(now)
        .bind(soon)
        .fetch_one(&self.pool)
        .await?;

        Ok(ApprovalOpsSummary {
            pending: count(&row, "pending")?,
            expiring_within_hour: count(&row, "expiring")?,
        })
    }

    async fn for_job_page(
        &self,
        tenant_id: &str,
        job_id: Uuid,
        after: Option<(OffsetDateTime, Uuid)>,
        limit: u32,
    ) -> Result<Vec<ApprovalRecord>, ApprovalStoreError> {
        let (after_at, after_id) = after.unzip();
        let mut transaction = self.pool.begin().await?;
        let request_rows = sqlx::query(
            "SELECT id, job_id, tenant_id, customer_id, mode, manifest_hash,
                    request_hash, requested_by_sub, requested_by_iss,
                    created_at, expires_at
             FROM approval_requests
             WHERE tenant_id = $1 AND job_id = $2
               AND ($3::timestamptz IS NULL OR (created_at, id) > ($3, $4))
             ORDER BY created_at, id
             LIMIT $5",
        )
        .bind(tenant_id)
        .bind(job_id)
        .bind(after_at)
        .bind(after_id)
        .bind(i64::from(limit))
        .fetch_all(&mut *transaction)
        .await?;
        let requests = request_rows
            .iter()
            .map(request_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        let records = records_for(&mut transaction, requests).await?;
        transaction.commit().await?;

        Ok(records)
    }

    async fn export(
        &self,
        tenant_id: &str,
        after: Option<OffsetDateTime>,
        after_id: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<ApprovalRecord>, ApprovalStoreError> {
        let limit = i64::from(limit.clamp(1, 500));
        let mut transaction = self.pool.begin().await?;
        let rows = sqlx::query(
            "SELECT id, job_id, tenant_id, customer_id, mode, manifest_hash,
                    request_hash, requested_by_sub, requested_by_iss,
                    created_at, expires_at
             FROM approval_requests
             WHERE tenant_id = $1
               AND ($2::timestamptz IS NULL
                    OR created_at > $2
                    OR (created_at = $2 AND $3::uuid IS NOT NULL AND id > $3))
             ORDER BY created_at, id
             LIMIT $4",
        )
        .bind(tenant_id)
        .bind(after)
        .bind(after_id)
        .bind(limit)
        .fetch_all(&mut *transaction)
        .await?;
        let requests = rows
            .iter()
            .map(request_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        let records = records_for(&mut transaction, requests).await?;
        transaction.commit().await?;

        Ok(records)
    }

    async fn revoke(
        &self,
        tenant_id: &str,
        id: Uuid,
        now: OffsetDateTime,
        actor: Actor,
        reason: Option<String>,
    ) -> Result<ApprovalRecord, ApprovalStoreError> {
        let mut transaction = self.pool.begin().await?;
        let request = request_by_id(&mut transaction, tenant_id, id, true).await?;
        if now >= request.expires_at {
            return Err(ApprovalError::Expired.into());
        }
        if let Some(kind) = blocking_event(&mut transaction, id).await? {
            return Err(match kind {
                ApprovalEventKind::Revoked => ApprovalError::AlreadyRevoked.into(),
                ApprovalEventKind::Expired => ApprovalError::Expired.into(),
                _ => ApprovalStoreError::Corrupt("blocking event kind"),
            });
        }

        let event = ApprovalEvent::new(
            id,
            None,
            ApprovalEventKind::Revoked,
            Some(actor),
            reason,
            None,
            None,
            now,
        )?;
        insert_event(&mut transaction, &event).await?;
        let record = record_for(&mut transaction, request).await?;
        transaction.commit().await?;

        Ok(record)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the parameters are distinct values with no natural grouping"
    )]
    async fn record_outcome(
        &self,
        tenant_id: &str,
        id: Uuid,
        action: &ActionIntent,
        attempt: u32,
        kind: ApprovalEventKind,
        error_code: Option<String>,
        receipt: Option<&NoteReceipt>,
        now: OffsetDateTime,
    ) -> Result<ApprovalEvent, ApprovalStoreError> {
        if !kind.is_outcome() {
            return Err(ApprovalError::Invalid("action result is not an outcome").into());
        }
        let attempt =
            i32::try_from(attempt).map_err(|_| ApprovalError::Invalid("attempt is too large"))?;
        let mut transaction = self.pool.begin().await?;
        let request = request_by_id(&mut transaction, tenant_id, id, true).await?;
        if action.job_id != request.job_id {
            return Err(ApprovalError::Invalid("outcome action job").into());
        }
        if let Some(existing) = outcome_event(&mut transaction, id, &action.id, attempt).await? {
            transaction.commit().await?;
            return Ok(existing);
        }

        let consumed: Option<i32> = sqlx::query_scalar(
            "SELECT attempt FROM approval_consumptions
             WHERE approval_id = $1 AND action_id = $2 AND attempt = $3",
        )
        .bind(id)
        .bind(action.id.as_str())
        .bind(attempt)
        .fetch_optional(&mut *transaction)
        .await?;
        if consumed.is_none() {
            return Err(ApprovalError::Invalid("outcome without consumption").into());
        }

        let event = ApprovalEvent::new(
            id,
            Some(action.id.clone()),
            kind,
            None,
            None,
            error_code,
            Some(attempt as u32),
            now,
        )?;
        insert_event(&mut transaction, &event).await?;
        if let Some(receipt) = receipt {
            insert_note_receipt(&mut transaction, &request, &event, action, receipt).await?;
        } else if action.tool_name == crate::domain::note::JOB_TYPE
            && kind == ApprovalEventKind::OutcomeSucceeded
        {
            return Err(
                ApprovalError::Invalid("record note success requires a target receipt").into(),
            );
        }
        transaction.commit().await?;

        Ok(event)
    }
}

/// Test/local adapter. It trusts the caller for the job/tenant relationship;
/// the Postgres adapter verifies it against `jobs` in the same transaction.
#[async_trait]
impl AdmissionStore for PgApprovalStore {
    async fn create_with_approval_status(
        &self,
        new: NewJob,
        spec: ApprovalSpec,
    ) -> Result<(super::JobCreation, Option<ApprovalRecord>), AdmissionError> {
        let now = OffsetDateTime::now_utc();
        if spec.expires_at <= now {
            return Err(ApprovalError::Invalid("expires_at must be in the future").into());
        }

        let mut transaction = self.pool.begin().await?;
        let outcome = PgJobStore::create_in(
            &mut transaction,
            &new,
            JobState::AwaitingApproval,
            self.tenant_job_limit,
        )
        .await?;
        let job = &outcome.job;

        // A replay keeps the original admission, including when the current
        // policy would gate a previously ungated job.
        if !outcome.created {
            transaction.commit().await?;
            return Ok((outcome, None));
        }
        if job.subject.as_deref() != Some(spec.requested_by.sub.as_str()) {
            return Err(AdmissionError::Requester);
        }

        let action = ActionIntent::new(
            job.id,
            spec.step_id,
            0,
            job.job_type.clone(),
            job.input.clone(),
            spec.target
                .or_else(|| job.customer_id.clone()),
            spec.risk_classes,
            spec.policy_version,
            now,
        )?
        .with_scopes(spec.scopes)?;
        let request = ApprovalRequest::new(
            job.id,
            job.tenant_id.clone(),
            job.customer_id.clone(),
            spec.mode,
            std::slice::from_ref(&action),
            spec.requested_by,
            now,
            spec.expires_at,
        )?;

        insert_approval_records(&mut transaction, &request, std::slice::from_ref(&action)).await?;
        let record = record_for(&mut transaction, request).await?;
        transaction.commit().await?;
        Ok((outcome, Some(record)))
    }

    async fn decide_and_resume(
        &self,
        tenant_id: &str,
        approval_id: Uuid,
        now: OffsetDateTime,
        approver: Actor,
        decision: Decision,
        reason: Option<String>,
    ) -> Result<(ApprovalRecord, Job), AdmissionError> {
        let mut transaction = self.pool.begin().await?;
        let request = request_by_id(&mut transaction, tenant_id, approval_id, true).await?;

        if now >= request.expires_at {
            return Err(ApprovalError::Expired.into());
        }
        if let Some(kind) = blocking_event(&mut transaction, approval_id).await? {
            return Err(match kind {
                ApprovalEventKind::Revoked => ApprovalError::Revoked.into(),
                ApprovalEventKind::Expired => ApprovalError::Expired.into(),
                _ => AdmissionError::Approval(ApprovalStoreError::Corrupt("blocking event kind")),
            });
        }
        insert_decision(&mut transaction, &request, now, approver, decision, reason)
            .await
            .map_err(|error| match error {
                ApprovalStoreError::SelfApproval => AdmissionError::SelfApproval,
                ApprovalStoreError::Approval(error) => AdmissionError::Domain(error),
                ApprovalStoreError::Store(error) => AdmissionError::Database(error),
                error => AdmissionError::Approval(error),
            })?;

        let row = match decision {
            Decision::Allow => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE jobs
                 SET state = 'queued', updated_at = now()
                 WHERE tenant_id = $1 AND id = $2 AND state = 'awaiting_approval'
                 RETURNING {COLUMNS}"
                )))
                .bind(tenant_id)
                .bind(request.job_id)
                .fetch_optional(&mut *transaction)
                .await?
            }
            Decision::Deny => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE jobs
                 SET state = 'failed', error_code = 'approval_denied',
                     error_message = 'approval was denied', updated_at = now()
                 WHERE tenant_id = $1 AND id = $2 AND state = 'awaiting_approval'
                 RETURNING {COLUMNS}"
                )))
                .bind(tenant_id)
                .bind(request.job_id)
                .fetch_optional(&mut *transaction)
                .await?
            }
        };
        let Some(row) = row else {
            return Err(AdmissionError::NotAwaiting);
        };
        let job = row_to_job(&row)?;

        let record = record_for(&mut transaction, request).await?;
        transaction.commit().await?;

        Ok((record, job))
    }

    async fn park_for_approval(
        &self,
        job: &Job,
        claim: &Claim,
        actions: Vec<ActionIntent>,
        spec: ParkSpec,
    ) -> Result<(Job, ApprovalRecord), AdmissionError> {
        if actions.is_empty() {
            return Err(ApprovalError::Invalid("approval needs an action").into());
        }
        if actions
            .iter()
            .any(|action| action.job_id != job.id || !action.verify_hash())
        {
            return Err(ApprovalError::Invalid("park action").into());
        }
        let now = OffsetDateTime::now_utc();
        if spec.expires_at <= now {
            return Err(ApprovalError::Invalid("expires_at must be in the future").into());
        }
        let mut transaction = self.pool.begin().await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM jobs
             WHERE tenant_id = $1 AND id = $2
               AND state = 'running' AND claimed_by = $3 AND lease_id = $4
             FOR UPDATE"
        )))
        .bind(&job.tenant_id)
        .bind(job.id)
        .bind(&claim.worker_id)
        .bind(claim.lease_id)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(row) = row else {
            return Err(StoreError::LeaseLost.into());
        };
        let stored = row_to_job(&row)?;

        let mode = if actions.len() == 1 {
            ApprovalMode::Single
        } else {
            ApprovalMode::Manifest
        };
        let request = ApprovalRequest::new(
            stored.id,
            stored.tenant_id.clone(),
            stored.customer_id.clone(),
            mode,
            &actions,
            spec.requested_by,
            now,
            spec.expires_at,
        )?;
        insert_approval_records(&mut transaction, &request, &actions).await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs
             SET state = 'awaiting_approval', claimed_by = NULL,
                 lease_expires_at = NULL, error_code = NULL, error_message = NULL,
                 updated_at = now()
             WHERE tenant_id = $1 AND id = $2 AND state = 'running'
               AND claimed_by = $3 AND lease_id = $4
             RETURNING {COLUMNS}"
        )))
        .bind(&stored.tenant_id)
        .bind(stored.id)
        .bind(&claim.worker_id)
        .bind(claim.lease_id)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(StoreError::LeaseLost)?;
        let job = row_to_job(&row)?;
        let record = record_for(&mut transaction, request).await?;
        transaction.commit().await?;

        Ok((job, record))
    }

    async fn revoke_and_fail(
        &self,
        tenant_id: &str,
        approval_id: Uuid,
        now: OffsetDateTime,
        actor: Actor,
        reason: Option<String>,
    ) -> Result<(ApprovalRecord, Job), AdmissionError> {
        let mut transaction = self.pool.begin().await?;
        let request = request_by_id(&mut transaction, tenant_id, approval_id, true).await?;
        if now >= request.expires_at {
            return Err(ApprovalError::Expired.into());
        }
        if let Some(kind) = blocking_event(&mut transaction, approval_id).await? {
            return Err(match kind {
                ApprovalEventKind::Revoked => ApprovalError::AlreadyRevoked.into(),
                ApprovalEventKind::Expired => ApprovalError::Expired.into(),
                _ => AdmissionError::Approval(ApprovalStoreError::Corrupt("blocking event kind")),
            });
        }

        let event = ApprovalEvent::new(
            approval_id,
            None,
            ApprovalEventKind::Revoked,
            Some(actor),
            reason,
            None,
            None,
            now,
        )?;
        insert_event(&mut transaction, &event).await?;

        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs
             SET state = 'failed', error_code = 'approval_revoked',
                 error_message = 'approval was revoked', updated_at = now()
             WHERE tenant_id = $1 AND id = $2 AND state IN ('awaiting_approval', 'queued')
             RETURNING {COLUMNS}"
        )))
        .bind(tenant_id)
        .bind(request.job_id)
        .fetch_optional(&mut *transaction)
        .await?;
        let job = match row {
            Some(row) => row_to_job(&row)?,
            None => {
                let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "SELECT {COLUMNS} FROM jobs WHERE tenant_id = $1 AND id = $2"
                )))
                .bind(tenant_id)
                .bind(request.job_id)
                .fetch_optional(&mut *transaction)
                .await?
                .ok_or(StoreError::NotFound)?;
                row_to_job(&row)?
            }
        };

        let record = record_for(&mut transaction, request).await?;
        transaction.commit().await?;

        Ok((record, job))
    }

    async fn expire_overdue(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> Result<Vec<(ApprovalRecord, Job)>, AdmissionError> {
        let limit = i64::from(limit.clamp(1, 100));
        let mut transaction = self.pool.begin().await?;
        let rows = sqlx::query(
            "SELECT r.id, r.job_id, r.tenant_id
             FROM approval_requests r
             JOIN jobs j ON j.id = r.job_id
             WHERE j.state = 'awaiting_approval'
               AND r.expires_at <= $1
               AND NOT EXISTS (
                   SELECT 1 FROM approval_events e
                   WHERE e.approval_id = r.id
                     AND e.kind IN ('expired', 'revoked')
               )
             ORDER BY r.expires_at, r.id
             LIMIT $2
             FOR UPDATE OF r SKIP LOCKED",
        )
        .bind(now)
        .bind(limit)
        .fetch_all(&mut *transaction)
        .await?;

        let mut updated = Vec::with_capacity(rows.len());
        let mut selected: Vec<(Uuid, Uuid, String)> = Vec::with_capacity(rows.len());
        let mut events = Vec::with_capacity(rows.len());

        for row in rows {
            let approval_id: Uuid = row.try_get("id")?;
            let job_id: Uuid = row.try_get("job_id")?;
            let tenant_id: String = row.try_get("tenant_id")?;
            events.push(ApprovalEvent::new(
                approval_id,
                None,
                ApprovalEventKind::Expired,
                None,
                None,
                None,
                None,
                now,
            )?);
            selected.push((approval_id, job_id, tenant_id));
        }

        // Events for every selected request, then one update for every job.
        insert_events(&mut transaction, &events).await?;

        if !selected.is_empty() {
            let job_ids: Vec<Uuid> = selected
                .iter()
                .map(|(_, job_id, _)| *job_id)
                .collect();
            let job_rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE jobs
                 SET state = 'failed', error_code = 'approval_expired',
                     error_message = 'approval expired', updated_at = now()
                 WHERE id = ANY($1) AND state = 'awaiting_approval'
                 RETURNING {COLUMNS}"
            )))
            .bind(&job_ids)
            .fetch_all(&mut *transaction)
            .await?;

            // Load the affected requests and their full records in two
            // batched reads instead of a per-row walk.
            let updated_ids: std::collections::HashSet<Uuid> = job_rows
                .iter()
                .map(|row| row.try_get::<Uuid, _>("id"))
                .collect::<Result<_, _>>()?;
            let request_ids: Vec<Uuid> = selected
                .iter()
                .filter(|(_, job_id, _)| updated_ids.contains(job_id))
                .map(|(approval_id, _, _)| *approval_id)
                .collect();

            let requests = requests_by_ids(&mut transaction, &request_ids).await?;
            let mut records: HashMap<Uuid, ApprovalRecord> =
                records_for(&mut transaction, requests)
                    .await?
                    .into_iter()
                    .map(|record| (record.request.id, record))
                    .collect();

            let mut jobs: HashMap<Uuid, Job> = HashMap::with_capacity(job_rows.len());
            for row in &job_rows {
                jobs.insert(row.try_get("id")?, row_to_job(row)?);
            }

            // Selection order is the expiry order; preserve it.
            for (approval_id, job_id, _) in &selected {
                if let Some(job) = jobs.remove(job_id)
                    && let Some(record) = records.remove(approval_id)
                {
                    updated.push((record, job));
                }
            }
        }
        transaction.commit().await?;

        Ok(updated)
    }
}

pub mod reconciliation;

#[cfg(test)]
mod tests;

mod memory;
pub use memory::InMemoryApprovalStore;
