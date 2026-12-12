//! Control-plane accounting. Gateway admission keeps writing its original ledger facts.

use serde_json::{Value, json};

use super::{
    Actor, AdminError, AdminService, CursorKind, Page, PageRequest, audit, decode_cursor,
    encode_cursor, finish_page, invalid_cursor,
};
use crate::audit::is_provenance_id;

pub(crate) mod observer;
mod retention;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug)]
pub(crate) struct BatchKey {
    pub(crate) tenant: String,
    pub(crate) principal: String,
    pub(crate) batch: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ArtifactStatus {
    Produced,
    Failed,
    /// A deliberate refusal: the documents do not support an answer. Not a
    /// failure, and not billable by default.
    Refused,
    /// Handed to a human because the agent could not decide within policy.
    Escalated,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum UnitKind {
    Call,
    Artifact,
}

#[derive(Clone, Debug)]
pub(crate) struct InvoicePeriod {
    pub(crate) tenant: String,
    pub(crate) unit: UnitKind,
    pub(crate) from: String,
    pub(crate) through: String,
    pub(crate) invoice_day: String,
}

#[derive(serde::Serialize, sqlx::FromRow)]
pub(super) struct AttributionGroup {
    model_id: Option<String>,
    prompt_revision: Option<String>,
    attempts: i64,
    artifacts: i64,
    cost_micros: String,
}

impl UnitKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Artifact => "artifact",
        }
    }
}

impl ArtifactStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Produced => "produced",
            Self::Failed => "failed",
            Self::Refused => "refused",
            Self::Escalated => "escalated",
        }
    }
}

/// A billing unit is a caller-chosen label, not a price. Keep it to a small,
/// lowercase vocabulary so a typo cannot become a new metric series or a new
/// invoice line. `None` means the outcome is not billable.
fn is_billing_unit(value: &str) -> bool {
    let mut chars = value.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_lowercase())
        && chars.all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | ':' | '-')
        })
        && value.len() <= 64
}

/// A refusal reason or handoff is human-readable, but bounded and printable.
/// It is an identifier of *why*, not a payload.
fn is_outcome_text(value: &str) -> bool {
    !value.trim().is_empty() && value.chars().count() <= 512 && !value.chars().any(char::is_control)
}

/// Resolve an attribution window. No bounds means "the configured lookback
/// ending now"; explicit bounds must be a pair and must move forward. `0`
/// lookback with no bounds keeps the historical unbounded scan.
pub(super) fn attribution_bounds(
    from: Option<&str>,
    to: Option<&str>,
    window_days: u32,
) -> Result<(Option<time::OffsetDateTime>, Option<time::OffsetDateTime>), AdminError> {
    let parse = |value: &str, name: &str| {
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
            .map_err(|_| AdminError::Invalid(format!("`{name}` must be RFC 3339")))
    };

    match (from, to) {
        (None, None) => {
            let to = time::OffsetDateTime::now_utc();
            let from = (window_days > 0).then(|| to - time::Duration::days(i64::from(window_days)));
            Ok((from, Some(to)))
        }
        (Some(from), Some(to)) => {
            let from = parse(from, "from")?;
            let to = parse(to, "to")?;
            if from >= to {
                return Err(AdminError::Invalid(
                    "`from` must be earlier than `to`".to_owned(),
                ));
            }
            Ok((Some(from), Some(to)))
        }
        _ => Err(AdminError::Invalid(
            "`from` and `to` must be provided together".to_owned(),
        )),
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct NewArtifact<'a> {
    pub(crate) kind: &'a str,
    pub(crate) status: ArtifactStatus,
    pub(crate) billing_unit: Option<&'a str>,
    pub(crate) reason: Option<&'a str>,
    pub(crate) handoff: Option<&'a str>,
    pub(crate) external_ref: Option<&'a str>,
    pub(crate) job_id: Option<uuid::Uuid>,
}

#[derive(Debug)]
pub(crate) enum AccountingRequest {
    /// Register an observed artifact outcome and print its ID.
    Artifact {
        key: BatchKey,
        kind: String,
        status: ArtifactStatus,
        /// The unit this outcome is billable in. `None` is not billable.
        billing_unit: Option<String>,
        /// Why a refusal or escalation happened. Identifiers only.
        reason: Option<String>,
        /// Who or what the case was handed to.
        handoff: Option<String>,
        external_ref: Option<String>,
        job_id: Option<uuid::Uuid>,
    },
    /// Copy a ledger attempt into a batch, optionally linking it to an artifact.
    Attempt {
        key: BatchKey,
        run: String,
        seq: i64,
        artifact: Option<uuid::Uuid>,
    },
    /// Print the batch totals and each registered artifact's exact cost.
    Report { key: BatchKey },
    /// Print recorded attempts and cost grouped by model and prompt revision.
    Attribution {
        tenant: String,
        /// Limit the report to attempts linked to this artifact.
        artifact: Option<uuid::Uuid>,
        /// RFC 3339 lower bound; requires `--to`.
        from: Option<String>,
        /// RFC 3339 upper bound (exclusive); requires `--from`.
        to: Option<String>,
        limit: Option<u32>,
        cursor: Option<String>,
    },
    /// Set a principal's daily spend ceiling starting tomorrow UTC.
    SpendLimit {
        tenant: String,
        principal: String,
        cap_micros: i64,
    },
    /// Add a dated price agreement. Existing agreements remain intact.
    Price {
        tenant: String,
        unit: UnitKind,
        effective_day: String,
        currency: String,
        price_micros: i64,
    },
    /// Set the tenant's whole-run ledger retention policy.
    Retention { tenant: String, days: i32 },
    /// Record the first complete UTC day after verifying historical invoice inputs.
    RecordInvoiceCoverage {
        tenant: String,
        from: String,
        evidence_ref: String,
    },
    /// Start automatic registration at the current time after handing off manual registration.
    StartRegistration,
    /// Save the invoice inputs and manifest for the current head of one run.
    ExportInputs {
        tenant: String,
        principal: String,
        run: String,
    },
    /// Read the exact exported inputs and their digest, including after pruning.
    ReadExport { manifest: uuid::Uuid },
    /// Read a closed invoice or preview a period whose facts are still retained.
    Invoice {
        period: InvoicePeriod,
        /// Save the result and record an audit event. A repeated close returns the original.
        close: bool,
    },
}

impl AdminService {
    pub(crate) async fn run_accounting(
        &self,
        actor: &Actor,
        command: AccountingRequest,
        ledger_retention: std::time::Duration,
        attribution_window_days: u32,
    ) -> Result<Value, AdminError> {
        let output = match command {
            AccountingRequest::Artifact {
                key,
                kind,
                status,
                billing_unit,
                reason,
                handoff,
                external_ref,
                job_id,
            } => {
                json!({"artifact_id": self.register_artifact(actor, &key, NewArtifact {
                    kind: &kind,
                    status,
                    billing_unit: billing_unit.as_deref(),
                    reason: reason.as_deref(),
                    handoff: handoff.as_deref(),
                    external_ref: external_ref.as_deref(),
                    job_id,
                }).await?})
            }
            AccountingRequest::Attempt {
                key,
                run,
                seq,
                artifact,
            } => {
                let ledger_id = self
                    .record_artifact_attempt(actor, &key, &run, seq, artifact)
                    .await?;
                json!({"ledger_id": ledger_id})
            }
            AccountingRequest::Report { key } => self.artifact_report(&key).await?,
            AccountingRequest::Attribution {
                tenant,
                artifact,
                from,
                to,
                limit,
                cursor,
            } => {
                let (from, to) =
                    attribution_bounds(from.as_deref(), to.as_deref(), attribution_window_days)?;
                let page = self
                    .attribution(
                        &tenant,
                        artifact,
                        from,
                        to,
                        PageRequest::new(limit, cursor)?,
                    )
                    .await?;
                json!({"items": page.items, "next_cursor": page.next_cursor})
            }
            AccountingRequest::SpendLimit {
                tenant,
                principal,
                cap_micros,
            } => {
                let mut transaction = self
                    .pool
                    .begin()
                    .await
                    .map_err(AdminError::Store)?;
                let day: String = sqlx::query_scalar(
                    "INSERT INTO principal_spend_limits (tenant_id, principal, effective_day, cap_micros)
                     VALUES ($1, $2, (now() AT TIME ZONE 'UTC')::date + 1, $3)
                     RETURNING effective_day::text",
                ).bind(&tenant).bind(&principal).bind(cap_micros)
                 .fetch_one(&mut *transaction).await.map_err(AdminError::Store)?;
                audit::insert(&mut transaction, actor, "principal.set_spend_limit", &tenant,
                    &json!({"principal": principal, "effective_day": day, "cap_micros": cap_micros}))
                    .await.map_err(AdminError::Store)?;
                transaction
                    .commit()
                    .await
                    .map_err(AdminError::Store)?;
                json!({"effective_day": day})
            }
            AccountingRequest::Price {
                tenant,
                unit,
                effective_day,
                currency,
                price_micros,
            } => {
                let mut transaction = self
                    .pool
                    .begin()
                    .await
                    .map_err(AdminError::Store)?;
                sqlx::query(
                    "INSERT INTO unit_prices (tenant_id, unit_kind, effective_day, currency, price_micros)
                     VALUES ($1, $2, $3::text::date, $4, $5)",
                ).bind(&tenant).bind(unit.as_str()).bind(&effective_day).bind(&currency).bind(price_micros)
                 .execute(&mut *transaction).await.map_err(AdminError::Store)?;
                audit::insert(
                    &mut transaction,
                    actor,
                    "pricing.add",
                    &tenant,
                    &json!({
                        "unit_kind": unit.as_str(), "effective_day": effective_day,
                        "currency": currency, "price_micros": price_micros,
                    }),
                )
                .await
                .map_err(AdminError::Store)?;
                transaction
                    .commit()
                    .await
                    .map_err(AdminError::Store)?;
                json!({"recorded": true})
            }
            AccountingRequest::Retention { tenant, days } => {
                self.set_ledger_retention(actor, &tenant, days)
                    .await?
            }
            AccountingRequest::RecordInvoiceCoverage {
                tenant,
                from,
                evidence_ref,
            } => {
                self.record_invoice_coverage(actor, &tenant, &from, &evidence_ref)
                    .await?
            }
            AccountingRequest::StartRegistration => {
                self.start_artifact_registration(actor)
                    .await?
            }
            AccountingRequest::ExportInputs {
                tenant,
                principal,
                run,
            } => {
                self.export_invoice_inputs(actor, &tenant, &principal, &run)
                    .await?
            }
            AccountingRequest::ReadExport { manifest } => {
                self.invoice_input_export(manifest)
                    .await?
            }
            AccountingRequest::Invoice { period, close } => {
                self.invoice(&period, close.then_some(actor), ledger_retention)
                    .await?
            }
        };
        Ok(output)
    }

    async fn register_artifact(
        &self,
        actor: &Actor,
        key: &BatchKey,
        new: NewArtifact<'_>,
    ) -> Result<String, AdminError> {
        if let Some(unit) = new.billing_unit
            && !is_billing_unit(unit)
        {
            return Err(AdminError::Invalid(
                "billing_unit must be 1-64 lowercase ASCII characters from a-z, 0-9, _ . : -"
                    .to_owned(),
            ));
        }
        for (name, value) in [("reason", new.reason), ("handoff", new.handoff)] {
            if let Some(value) = value
                && !is_outcome_text(value)
            {
                return Err(AdminError::Invalid(format!(
                    "{name} must be 1-512 printable characters"
                )));
            }
        }
        if matches!(new.status, ArtifactStatus::Failed) && new.billing_unit.is_some() {
            return Err(AdminError::Invalid(
                "a failed outcome cannot carry a billing unit".to_owned(),
            ));
        }
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(AdminError::Store)?;
        if let Some(job) = new.job_id
            && !matches!(new.status, ArtifactStatus::Failed)
            && observer::lock_runtime_artifact(&mut transaction, &key.tenant, &job.to_string())
                .await?
                .is_some()
        {
            return Err(AdminError::Conflict {
                message: "the runtime job already has an outcome".to_owned(),
            });
        }
        if matches!(new.status, ArtifactStatus::Produced) {
            lock_artifact_period(&mut transaction, &key.tenant, false).await?;
        }
        let id: String = sqlx::query_scalar(
            "INSERT INTO artifacts (tenant_id, principal, batch_id, kind, status, billing_unit, reason, handoff, produced_at, external_ref, runtime_job_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, CASE WHEN $5 = 'produced' THEN clock_timestamp() END, $9, $10::text::uuid)
             RETURNING id::text",
        )
        .bind(&key.tenant).bind(&key.principal).bind(&key.batch).bind(new.kind)
        .bind(new.status.as_str()).bind(new.billing_unit).bind(new.reason).bind(new.handoff)
        .bind(new.external_ref).bind(new.job_id.map(|id| id.to_string()))
        .fetch_one(&mut *transaction).await.map_err(AdminError::Store)?;
        audit::insert(
            &mut transaction,
            actor,
            "artifact.register",
            &id,
            &json!({"tenant_id": key.tenant}),
        )
        .await
        .map_err(AdminError::Store)?;
        transaction
            .commit()
            .await
            .map_err(AdminError::Store)?;
        Ok(id)
    }

    async fn record_artifact_attempt(
        &self,
        actor: &Actor,
        key: &BatchKey,
        run: &str,
        seq: i64,
        artifact: Option<uuid::Uuid>,
    ) -> Result<String, AdminError> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(AdminError::Store)?;
        let result: Option<(String, bool)> = sqlx::query_as(
            "INSERT INTO artifact_attempts
             (ledger_id, tenant_id, principal, run_id, seq, batch_id, artifact_id, occurred_at, decision, cost_micros,
              model_id, prompt_revision, policy_version)
             SELECT id, tenant_id, principal, run_id, seq, $5, $6::text::uuid, occurred_at, decision, cost_micros,
                    model_id, prompt_revision, policy_version
             FROM call_ledger WHERE tenant_id = $1 AND principal = $2 AND run_id = $3 AND seq = $4
             RETURNING ledger_id::text, coalesce(model_id, prompt_revision, policy_version) IS NOT NULL",
        )
        .bind(&key.tenant).bind(&key.principal).bind(run).bind(seq).bind(&key.batch)
        .bind(artifact.map(|id| id.to_string())).fetch_optional(&mut *transaction).await.map_err(AdminError::Store)?;
        let Some((ledger_id, asserted)) = result else {
            return Err(AdminError::NotFound {
                entity: "ledger attempt",
                id: format!("{run}:{seq}"),
            });
        };
        audit::insert(
            &mut transaction,
            actor,
            "artifact.record_attempt",
            &key.batch,
            &json!({
                "tenant_id": key.tenant, "principal": key.principal, "run_id": run,
                "seq": seq, "artifact_id": artifact.map(|id| id.to_string()),
                "provenance_source": if asserted { "asserted" } else { "unknown" },
            }),
        )
        .await
        .map_err(AdminError::Store)?;
        transaction
            .commit()
            .await
            .map_err(AdminError::Store)?;
        Ok(ledger_id)
    }

    pub(super) async fn attribution(
        &self,
        tenant: &str,
        artifact: Option<uuid::Uuid>,
        from: Option<time::OffsetDateTime>,
        to: Option<time::OffsetDateTime>,
        page: PageRequest,
    ) -> Result<Page<AttributionGroup>, AdminError> {
        super::validate_id("tenant", tenant)?;
        // Empty strings sort unknown labels first and are reserved for that
        // use because the write path rejects empty identifiers.
        let (after_model, after_prompt) = match page.cursor() {
            Some(cursor) => {
                let [model, prompt]: [String; 2] =
                    decode_cursor(CursorKind::Attribution, cursor, 2)?
                        .try_into()
                        .map_err(|_| invalid_cursor())?;
                if [&model, &prompt]
                    .into_iter()
                    .any(|part| !part.is_empty() && !is_provenance_id(part))
                {
                    return Err(invalid_cursor());
                }
                (Some(model), Some(prompt))
            }
            None => (None, None),
        };
        let groups = sqlx::query_as(
            r#"WITH attempts AS (
                SELECT model_id, prompt_revision, cost_micros, artifact_id
                FROM artifact_attempts
                WHERE tenant_id = $1 AND ($2::text IS NULL OR artifact_id = $2::text::uuid)
                  AND ($3::timestamptz IS NULL OR occurred_at >= $3)
                  AND ($4::timestamptz IS NULL OR occurred_at < $4)
                UNION ALL
                SELECT model_id, prompt_revision, cost_micros, NULL::uuid
                FROM call_ledger l
                WHERE tenant_id = $1 AND $2::text IS NULL AND NOT EXISTS (
                    SELECT 1 FROM artifact_attempts t WHERE t.ledger_id = l.id
                )
                  AND ($3::timestamptz IS NULL OR l.occurred_at >= $3)
                  AND ($4::timestamptz IS NULL OR l.occurred_at < $4)
            )
            SELECT model_id, prompt_revision, count(*) AS attempts,
                   count(DISTINCT artifact_id) AS artifacts, sum(cost_micros)::text AS cost_micros
            FROM attempts
            WHERE $5::text IS NULL OR
                (coalesce(model_id, '') COLLATE "C", coalesce(prompt_revision, '') COLLATE "C") > ($5, $6)
            GROUP BY model_id, prompt_revision
            ORDER BY coalesce(model_id, '') COLLATE "C", coalesce(prompt_revision, '') COLLATE "C"
            LIMIT $7"#,
        )
        .bind(tenant)
        .bind(artifact.map(|id| id.to_string()))
        .bind(from)
        .bind(to)
        .bind(after_model)
        .bind(after_prompt)
        .bind(i64::from(page.limit) + 1)
        .fetch_all(&self.pool)
        .await
        .map_err(AdminError::Store)?;
        Ok(finish_page(
            groups,
            page.limit,
            |group: &AttributionGroup| {
                encode_cursor(
                    CursorKind::Attribution,
                    &[
                        group.model_id.as_deref().unwrap_or(""),
                        group
                            .prompt_revision
                            .as_deref()
                            .unwrap_or(""),
                    ],
                )
            },
        ))
    }

    async fn artifact_report(&self, key: &BatchKey) -> Result<Value, AdminError> {
        sqlx::query_scalar(
            "SELECT jsonb_build_object(
                'totals', (SELECT jsonb_build_object('attempts', attempts, 'artifacts', artifacts,
                    'attempt_gap', attempt_gap, 'cost_micros', cost_micros::text,
                    'cost_per_artifact_micros', cost_per_artifact_micros::text)
                  FROM artifact_batch_totals WHERE tenant_id = $1 AND principal = $2 AND batch_id = $3),
                'artifacts', COALESCE((SELECT jsonb_agg(jsonb_build_object('id', id, 'kind', kind,
                    'status', status, 'billing_unit', billing_unit,
                    'reason', reason, 'handoff', handoff,
                    'attempts', attempts, 'cost_micros', cost_micros::text,
                    'runtime_job_id', runtime_job_id) ORDER BY id)
                  FROM artifact_costs WHERE tenant_id = $1 AND principal = $2 AND batch_id = $3), '[]'::jsonb),
                'units', COALESCE((SELECT jsonb_agg(jsonb_build_object(
                    'billing_unit', billing_unit, 'produced', produced, 'refused', refused,
                    'escalated', escalated, 'failed', failed, 'cost_micros', cost_micros::text)
                    ORDER BY billing_unit NULLS LAST)
                  FROM artifact_unit_totals WHERE tenant_id = $1 AND principal = $2 AND batch_id = $3), '[]'::jsonb)
            )",
        ).bind(&key.tenant).bind(&key.principal).bind(&key.batch).fetch_one(&self.pool).await.map_err(AdminError::Store)
    }

    async fn invoice(
        &self,
        period: &InvoicePeriod,
        close: Option<&Actor>,
        retention: std::time::Duration,
    ) -> Result<Value, AdminError> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(AdminError::Store)?;
        let stored = sqlx::query_scalar::<_, Value>(LOOKUP_INVOICE)
            .bind(&period.tenant)
            .bind(period.unit.as_str())
            .bind(&period.from)
            .bind(&period.through)
            .bind(&period.invoice_day)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(AdminError::Store)?;
        if let Some(stored) = stored {
            return Ok(stored);
        }
        if matches!(period.unit, UnitKind::Artifact) || close.is_some() {
            lock_artifact_period(&mut transaction, &period.tenant, true).await?;
        }
        let retention_secs = crate::ledger::retention_seconds(retention);
        let invoice: Value = sqlx::query_scalar(include_str!("accounting/invoice.sql"))
            .bind(&period.tenant)
            .bind(period.unit.as_str())
            .bind(&period.from)
            .bind(&period.through)
            .bind(&period.invoice_day)
            .bind(retention_secs)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(AdminError::Store)?
            .ok_or_else(|| {
                AdminError::Invalid(
                    "no effective price, invalid invoice window, or invoice inputs outside verified coverage or retention"
                        .to_owned(),
                )
            })?;
        let Some(actor) = close else {
            return Ok(invoice);
        };
        let inserted = sqlx::query_scalar::<_, Value>(
            "INSERT INTO closed_invoices (tenant_id, unit_kind, first_day, last_day, invoice_day, invoice)
             VALUES ($1, $2, $3::text::date, $4::text::date, $5::text::date, $6)
             ON CONFLICT DO NOTHING RETURNING invoice",
        ).bind(&period.tenant).bind(period.unit.as_str()).bind(&period.from)
         .bind(&period.through).bind(&period.invoice_day).bind(&invoice)
         .fetch_optional(&mut *transaction).await.map_err(AdminError::Store)?;
        let snapshot = if let Some(inserted) = inserted {
            audit::insert(
                &mut transaction,
                actor,
                "invoice.close",
                &period.tenant,
                &json!({
                    "unit_kind": period.unit.as_str(), "from": period.from,
                    "through": period.through, "invoice_day": period.invoice_day,
                }),
            )
            .await
            .map_err(AdminError::Store)?;
            inserted
        } else {
            sqlx::query_scalar(LOOKUP_INVOICE)
                .bind(&period.tenant)
                .bind(period.unit.as_str())
                .bind(&period.from)
                .bind(&period.through)
                .bind(&period.invoice_day)
                .fetch_one(&mut *transaction)
                .await
                .map_err(AdminError::Store)?
        };
        transaction
            .commit()
            .await
            .map_err(AdminError::Store)?;
        Ok(snapshot)
    }
}

async fn lock_artifact_period(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant: &str,
    closing: bool,
) -> Result<(), AdminError> {
    sqlx::query("SELECT lock_artifact_period($1, $2)")
        .bind(tenant)
        .bind(closing)
        .execute(&mut **tx)
        .await
        .map_err(AdminError::Store)?;
    Ok(())
}

const LOOKUP_INVOICE: &str = "SELECT invoice FROM closed_invoices
    WHERE tenant_id = $1 AND unit_kind = $2 AND first_day = $3::text::date
      AND last_day = $4::text::date AND invoice_day = $5::text::date";
