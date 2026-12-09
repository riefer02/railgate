//! In-memory approval store for tests and local runs.

use super::*;

#[derive(Clone, Default)]
pub struct InMemoryApprovalStore {
    approvals: Arc<Mutex<HashMap<Uuid, ApprovalRecord>>>,
}

impl InMemoryApprovalStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ApprovalStore for InMemoryApprovalStore {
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
        let mut approvals = self.approvals.lock().await;

        if new.actions.len() == 1
            && let Some(existing) = approvals.values().find(|record| {
                record
                    .items
                    .iter()
                    .any(|item| item.action.id == new.actions[0].id)
                    && record.request.expires_at > request.created_at
                    && record
                        .decision
                        .as_ref()
                        .is_none_or(|decision| decision.decision == Decision::Allow)
                    && !record.events.iter().any(|event| {
                        matches!(
                            event.kind,
                            ApprovalEventKind::Expired | ApprovalEventKind::Revoked
                        )
                    })
            })
        {
            return Ok(existing.clone());
        }

        let items = new
            .actions
            .into_iter()
            .enumerate()
            .map(|(index, action)| ApprovalItem {
                action,
                item_index: index as u32,
            })
            .collect::<Vec<_>>();
        let record =
            ApprovalRecord::from_parts(request, items, None, Vec::new(), Vec::new(), Vec::new())?;
        approvals.insert(record.request.id, record.clone());

        Ok(record)
    }

    async fn get(&self, tenant_id: &str, id: Uuid) -> Result<ApprovalRecord, ApprovalStoreError> {
        self.approvals
            .lock()
            .await
            .get(&id)
            .filter(|record| record.request.tenant_id == tenant_id)
            .cloned()
            .ok_or_else(|| ApprovalError::NotFound.into())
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
        let mut approvals = self.approvals.lock().await;
        let record = approvals
            .get_mut(&id)
            .filter(|record| record.request.tenant_id == tenant_id)
            .ok_or(ApprovalError::NotFound)?;

        if now >= record.request.expires_at {
            if !record
                .events
                .iter()
                .any(|event| event.kind == ApprovalEventKind::Expired)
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
                record.events.push(event);
            }
            return Err(ApprovalError::Expired.into());
        }
        if record
            .events
            .iter()
            .any(|event| event.kind == ApprovalEventKind::Revoked)
        {
            return Err(ApprovalError::Revoked.into());
        }
        if record
            .events
            .iter()
            .any(|event| event.kind == ApprovalEventKind::Expired)
        {
            return Err(ApprovalError::Expired.into());
        }
        if approver.sub == record.request.requested_by.sub {
            return Err(ApprovalStoreError::SelfApproval);
        }
        if record.decision.is_some() {
            return Err(ApprovalError::AlreadyDecided.into());
        }

        record.decision = Some(ApprovalDecision::new(id, approver, decision, reason, now)?);
        Ok(record.clone())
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
        let mut approvals = self.approvals.lock().await;
        let record = approvals
            .get_mut(&id)
            .filter(|record| record.request.tenant_id == tenant_id)
            .ok_or(ApprovalError::NotFound)?;
        if now >= record.request.expires_at {
            return Err(ApprovalError::Expired.into());
        }
        if record
            .events
            .iter()
            .any(|event| event.kind == ApprovalEventKind::Revoked)
        {
            return Err(ApprovalError::Revoked.into());
        }
        if record
            .events
            .iter()
            .any(|event| event.kind == ApprovalEventKind::Expired)
        {
            return Err(ApprovalError::Expired.into());
        }
        if approver.sub == record.request.requested_by.sub {
            return Err(ApprovalStoreError::SelfApproval);
        }
        if !record
            .items
            .iter()
            .any(|item| &item.action.id == action_id)
        {
            return Err(ApprovalError::NotFound.into());
        }
        if record
            .item_decisions
            .iter()
            .any(|decision| &decision.action_id == action_id)
        {
            return Err(ApprovalError::AlreadyDecided.into());
        }
        record
            .item_decisions
            .push(ApprovalItemDecision::new(
                id,
                action_id.clone(),
                approver,
                decision,
                reason,
                now,
            )?);

        Ok(record.clone())
    }

    async fn consume(
        &self,
        tenant_id: &str,
        id: Uuid,
        now: OffsetDateTime,
        action: &ActionIntent,
        attempt: u32,
        _claim: &Claim,
    ) -> Result<ApprovalConsumption, ApprovalStoreError> {
        if attempt > i32::MAX as u32 {
            return Err(ApprovalError::Invalid("attempt is too large").into());
        }
        let mut approvals = self.approvals.lock().await;
        let record = approvals
            .get_mut(&id)
            .filter(|record| record.request.tenant_id == tenant_id)
            .ok_or(ApprovalError::NotFound)?;

        if now >= record.request.expires_at {
            return Err(ApprovalError::Expired.into());
        }
        if record
            .events
            .iter()
            .any(|event| event.kind == ApprovalEventKind::Revoked)
        {
            return Err(ApprovalError::Revoked.into());
        }
        if record
            .events
            .iter()
            .any(|event| event.kind == ApprovalEventKind::Expired)
        {
            return Err(ApprovalError::Expired.into());
        }
        if record
            .decision
            .as_ref()
            .map(|decision| decision.decision)
            != Some(Decision::Allow)
        {
            return Err(ApprovalError::NotApproved.into());
        }
        if record
            .item_decisions
            .iter()
            .any(|decision| decision.action_id == action.id && decision.decision == Decision::Deny)
        {
            return Err(ApprovalError::NotApproved.into());
        }
        let approved = record
            .items
            .iter()
            .find(|item| item.action.id == action.id)
            .map(|item| &item.action)
            .ok_or(ApprovalError::NotApproved)?;
        if approved.payload_hash != action.payload_hash || !action.verify_hash() {
            return Err(ApprovalError::NotApproved.into());
        }
        if record
            .consumptions
            .iter()
            .any(|consumption| consumption.action_id == action.id && consumption.attempt == attempt)
        {
            return Err(ApprovalError::AlreadyConsumed.into());
        }

        let consumption = ApprovalConsumption {
            approval_id: id,
            action_id: action.id.clone(),
            attempt,
            consumed_at: now,
        };
        record
            .consumptions
            .push(consumption.clone());

        Ok(consumption)
    }

    async fn export(
        &self,
        tenant_id: &str,
        after: Option<OffsetDateTime>,
        after_id: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<ApprovalRecord>, ApprovalStoreError> {
        let mut records: Vec<ApprovalRecord> = self
            .approvals
            .lock()
            .await
            .values()
            .filter(|record| {
                record.request.tenant_id == tenant_id
                    && after.is_none_or(|after| {
                        record.request.created_at > after
                            || (record.request.created_at == after
                                && after_id.is_some_and(|after_id| record.request.id > after_id))
                    })
            })
            .cloned()
            .collect();
        records.sort_by_key(|record| (record.request.created_at, record.request.id));
        records.truncate(limit.clamp(1, 500) as usize);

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
        let mut approvals = self.approvals.lock().await;
        let record = approvals
            .get_mut(&id)
            .filter(|record| record.request.tenant_id == tenant_id)
            .ok_or(ApprovalError::NotFound)?;

        if now >= record.request.expires_at {
            return Err(ApprovalError::Expired.into());
        }
        if record
            .events
            .iter()
            .any(|event| event.kind == ApprovalEventKind::Revoked)
        {
            return Err(ApprovalError::AlreadyRevoked.into());
        }
        if record
            .events
            .iter()
            .any(|event| event.kind == ApprovalEventKind::Expired)
        {
            return Err(ApprovalError::Expired.into());
        }
        record.events.push(ApprovalEvent::new(
            id,
            None,
            ApprovalEventKind::Revoked,
            Some(actor),
            reason,
            None,
            None,
            now,
        )?);

        Ok(record.clone())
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
        _receipt: Option<&NoteReceipt>,
        now: OffsetDateTime,
    ) -> Result<ApprovalEvent, ApprovalStoreError> {
        if !kind.is_outcome() {
            return Err(ApprovalError::Invalid("action result is not an outcome").into());
        }
        let mut approvals = self.approvals.lock().await;
        let record = approvals
            .get_mut(&id)
            .filter(|record| record.request.tenant_id == tenant_id)
            .ok_or(ApprovalError::NotFound)?;
        if action.job_id != record.request.job_id
            || !record
                .items
                .iter()
                .any(|item| item.action.id == action.id)
        {
            return Err(ApprovalError::Invalid("outcome action job").into());
        }
        if let Some(existing) = record.events.iter().find(|event| {
            event.kind.is_outcome()
                && event.action_id.as_ref() == Some(&action.id)
                && event.attempt == Some(attempt)
        }) {
            return Ok(existing.clone());
        }
        if !record
            .consumptions
            .iter()
            .any(|consumption| consumption.action_id == action.id && consumption.attempt == attempt)
        {
            return Err(ApprovalError::Invalid("outcome without consumption").into());
        }

        let event = ApprovalEvent::new(
            id,
            Some(action.id.clone()),
            kind,
            None,
            None,
            error_code,
            Some(attempt),
            now,
        )?;
        record.events.push(event.clone());

        Ok(event)
    }

    async fn pending_page(
        &self,
        tenant_id: &str,
        now: OffsetDateTime,
        after: Option<(OffsetDateTime, Uuid)>,
        limit: u32,
    ) -> Result<Vec<ApprovalSummary>, ApprovalStoreError> {
        let mut pending: Vec<ApprovalSummary> = self
            .approvals
            .lock()
            .await
            .values()
            .filter(|record| {
                record.request.tenant_id == tenant_id
                    && record.decision.is_none()
                    && record.request.expires_at > now
                    && after.is_none_or(|(at, id)| {
                        (record.request.created_at, record.request.id) > (at, id)
                    })
                    && !record.events.iter().any(|event| {
                        matches!(
                            event.kind,
                            ApprovalEventKind::Revoked | ApprovalEventKind::Expired
                        )
                    })
            })
            .map(ApprovalRecord::summary)
            .collect();
        pending.sort_by_key(|summary| (summary.created_at, summary.id));
        pending.truncate(limit.clamp(1, 100) as usize);

        Ok(pending)
    }

    async fn pending_count(
        &self,
        now: OffsetDateTime,
    ) -> Result<ApprovalOpsSummary, ApprovalStoreError> {
        let soon = now + time::Duration::hours(1);
        let approvals = self.approvals.lock().await;
        let mut summary = ApprovalOpsSummary::default();

        for record in approvals.values() {
            if record.decision.is_some()
                || record.request.expires_at <= now
                || record.events.iter().any(|event| {
                    matches!(
                        event.kind,
                        ApprovalEventKind::Revoked | ApprovalEventKind::Expired
                    )
                })
            {
                continue;
            }

            summary.pending += 1;
            if record.request.expires_at <= soon {
                summary.expiring_within_hour += 1;
            }
        }

        Ok(summary)
    }

    async fn for_job_page(
        &self,
        tenant_id: &str,
        job_id: Uuid,
        after: Option<(OffsetDateTime, Uuid)>,
        limit: u32,
    ) -> Result<Vec<ApprovalRecord>, ApprovalStoreError> {
        let mut records: Vec<ApprovalRecord> = self
            .approvals
            .lock()
            .await
            .values()
            .filter(|record| {
                record.request.tenant_id == tenant_id
                    && record.request.job_id == job_id
                    && after.is_none_or(|(at, id)| {
                        (record.request.created_at, record.request.id) > (at, id)
                    })
            })
            .cloned()
            .collect();
        records.sort_by_key(|record| (record.request.created_at, record.request.id));
        records.truncate(limit.min(10_000) as usize);

        Ok(records)
    }
}
