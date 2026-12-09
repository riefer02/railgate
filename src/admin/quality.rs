use std::io::Read as _;

use serde_json::{Value, json};

use super::{Actor, AdminError, AdminService, audit};

pub(super) mod output;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub(crate) enum Verdict {
    Pass,
    Fail,
    Corrected,
}

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Corrected => "corrected",
        }
    }
}

#[derive(Debug)]
pub(crate) enum QualityRequest {
    /// Score yesterday or a specified closed day. Read transient observations from stdin.
    Score { tenant: String, day: Option<String> },
    /// List outstanding assignments for one day.
    Queue { tenant: String, day: String },
    /// Record a verdict on an assigned artifact.
    Review {
        tenant: String,
        day: String,
        artifact: uuid::Uuid,
        verdict: Verdict,
        reason: String,
        reviewer: String,
    },
    /// Read the previous ninety closed UTC days.
    Trend { tenant: String },
}

impl AdminService {
    pub(crate) async fn run_quality(
        &self,
        actor: &Actor,
        command: QualityRequest,
    ) -> Result<Value, AdminError> {
        let output: Value =
            match command {
                QualityRequest::Score { tenant, day } => {
                    const MAX_BYTES: u64 = 8 * 1024 * 1024;
                    let mut input = Vec::new();
                    std::io::stdin()
                        .lock()
                        .take(MAX_BYTES + 1)
                        .read_to_end(&mut input)
                        .map_err(|_| {
                            AdminError::Invalid("could not read observations".to_owned())
                        })?;
                    if input.len() as u64 > MAX_BYTES {
                        return Err(AdminError::Invalid(
                            "observation batch exceeds 8 MiB".to_owned(),
                        ));
                    }
                    let mut observations: Vec<Value> =
                        serde_json::from_slice(&input).map_err(|_| {
                            AdminError::Invalid("expected a JSON array of observations".to_owned())
                        })?;
                    for item in &mut observations {
                        if let Some(outcome) = item
                            .get("runtime_outcome")
                            .and_then(Value::as_str)
                        {
                            *item = output::OutputAdapter::for_outcome(outcome)
                                .observation(outcome, item);
                        }
                    }
                    let mut transaction = self
                        .pool
                        .begin()
                        .await
                        .map_err(AdminError::Store)?;
                    let day: String = sqlx::query_scalar(
                    "SELECT coalesce($1::text::date, (now() AT TIME ZONE 'UTC')::date - 1)::text",
                ).bind(day).fetch_one(&mut *transaction).await.map_err(AdminError::Store)?;
                    sqlx::query("SELECT score_quality_day($1, $2::text::date, $3)")
                        .bind(&tenant)
                        .bind(&day)
                        .bind(sqlx::types::Json(observations))
                        .execute(&mut *transaction)
                        .await
                        .map_err(AdminError::Store)?;
                    audit::insert(
                        &mut transaction,
                        actor,
                        "quality.score",
                        &tenant,
                        &json!({"day": day}),
                    )
                    .await
                    .map_err(AdminError::Store)?;
                    transaction
                        .commit()
                        .await
                        .map_err(AdminError::Store)?;
                    json!({"scored_day": day})
                }
                QualityRequest::Queue { tenant, day } => {
                    // The CLI prints one window; the HTTP API accepts
                    // `limit`/`offset` for the rest.
                    serde_json::to_value(
                        self.quality_queue(&tenant, &day, 1_000, 0)
                            .await?,
                    )
                    .map_err(|_| AdminError::Unavailable)?
                }
                QualityRequest::Review {
                    tenant,
                    day,
                    artifact,
                    verdict,
                    reason,
                    reviewer,
                } => {
                    self.quality_review(
                        actor,
                        ReviewDecision {
                            tenant,
                            day,
                            artifact: artifact.to_string(),
                            verdict,
                            reason,
                        },
                        &reviewer,
                    )
                    .await?
                }
                QualityRequest::Trend { tenant } => sqlx::query_scalar(
                    "SELECT coalesce(jsonb_agg(to_jsonb(d) ORDER BY day), '[]'::jsonb)
                 FROM quality_daily_trend d
                 WHERE tenant_id = $1 AND day >= (now() AT TIME ZONE 'UTC')::date - 90",
                )
                .bind(tenant)
                .fetch_one(&self.pool)
                .await
                .map_err(AdminError::Store)?,
            };
        Ok(output)
    }
}

/// One row of the review queue. The SQL projection is deserialized into this
/// type so the browser contract can be generated from Rust instead of being
/// repeated by hand in TypeScript.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct QualityAssignment {
    pub(crate) artifact_id: String,
    pub(crate) external_ref: Option<String>,
    pub(crate) kind: String,
    pub(crate) priority_slice: bool,
    pub(crate) random_slice: bool,
    pub(crate) rules_verdict: String,
    pub(crate) rules_reason: String,
    pub(crate) evidence_refs: Vec<String>,
}

#[derive(serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewDecision {
    pub(super) tenant: String,
    pub(super) day: String,
    pub(super) artifact: String,
    pub(super) verdict: Verdict,
    pub(super) reason: String,
}

fn review_day(day: &str) -> Result<time::Date, AdminError> {
    time::Date::parse(day, &time::format_description::well_known::Iso8601::DATE)
        .map_err(|_| AdminError::Invalid("use a review date in YYYY-MM-DD format".to_owned()))
}

impl AdminService {
    pub(super) async fn quality_queue(
        &self,
        tenant: &str,
        day: &str,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<QualityAssignment>, AdminError> {
        let value: Value = sqlx::query_scalar(
            "SELECT coalesce(jsonb_agg(q.item ORDER BY q.priority_slice DESC, q.artifact_id), '[]'::jsonb)
             FROM (
                 SELECT jsonb_build_object('artifact_id', s.artifact_id,
                     'external_ref', a.external_ref, 'kind', a.kind, 'priority_slice', s.priority_slice,
                     'random_slice', s.random_slice, 'rules_verdict', r.verdict, 'rules_reason', r.reason,
                     'evidence_refs', coalesce((
                         SELECT jsonb_agg(t.ledger_id::text ORDER BY t.ledger_id)
                         FROM artifact_attempts t WHERE t.artifact_id = s.artifact_id AND t.decision = 'allow'
                     ), '[]'::jsonb)) AS item,
                     s.priority_slice, s.artifact_id
                 FROM quality_human_sample s JOIN artifacts a ON a.id = s.artifact_id
                 JOIN quality_verdicts r ON (r.tenant_id, r.day, r.artifact_id) = (s.tenant_id, s.day, s.artifact_id)
                 WHERE s.tenant_id = $1 AND s.day = $2 AND r.stage = 'rules' AND NOT EXISTS (
                    SELECT 1 FROM quality_verdicts v WHERE v.tenant_id = s.tenant_id AND v.day = s.day
                      AND v.artifact_id = s.artifact_id AND v.stage = 'human'
                 )
                 ORDER BY s.priority_slice DESC, s.artifact_id
                 LIMIT $3 OFFSET $4
             ) q",
        )
        .bind(tenant)
        .bind(review_day(day)?)
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_one(&self.pool)
        .await
        .map_err(AdminError::Store)?;

        serde_json::from_value(value).map_err(|_| AdminError::Unavailable)
    }

    pub(super) async fn quality_review(
        &self,
        actor: &Actor,
        decision: ReviewDecision,
        reviewer: &str,
    ) -> Result<Value, AdminError> {
        let ReviewDecision {
            tenant,
            day,
            artifact,
            verdict,
            reason,
        } = decision;
        let id = uuid::Uuid::parse_str(&artifact)
            .map_err(|_| AdminError::Invalid("invalid artifact ID".to_owned()))?
            .to_string();
        let date = review_day(&day)?;
        if reason.is_empty()
            || reason.len() > 128
            || !reason
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte))
        {
            return Err(AdminError::Invalid(
                "enter a 1–128 character reason code".to_owned(),
            ));
        }
        if reviewer.is_empty()
            || reviewer.len() > 128
            || !reviewer
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.:@-".contains(&byte))
        {
            return Err(AdminError::Invalid(
                "use a reviewer identifier with 1–128 letters, digits or characters from _.:@-"
                    .to_owned(),
            ));
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(AdminError::Store)?;
        let inserted = sqlx::query_scalar::<_, String>(
            "INSERT INTO quality_verdicts (tenant_id, day, artifact_id, stage, verdict, reason, reviewer)
             SELECT tenant_id, day, artifact_id, 'human', $4, $5, $6 FROM quality_human_sample
             WHERE tenant_id = $1 AND day = $2 AND artifact_id = $3::text::uuid
             ON CONFLICT DO NOTHING RETURNING artifact_id::text",
        ).bind(&tenant).bind(date).bind(&id).bind(verdict.as_str()).bind(&reason).bind(reviewer)
         .fetch_optional(&mut *tx).await.map_err(AdminError::Store)?;
        if inserted.is_none() {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM quality_human_sample WHERE tenant_id = $1
                 AND day = $2 AND artifact_id = $3::text::uuid)",
            )
            .bind(&tenant)
            .bind(date)
            .bind(&id)
            .fetch_one(&mut *tx)
            .await
            .map_err(AdminError::Store)?;
            return Err(if exists {
                AdminError::Conflict {
                    message: "the assignment already has a verdict".to_owned(),
                }
            } else {
                AdminError::NotFound {
                    entity: "review assignment",
                    id,
                }
            });
        }
        audit::insert(
            &mut tx,
            actor,
            "quality.review",
            &id,
            &json!({
                "tenant_id": tenant, "day": day, "reviewer": reviewer, "reason": reason,
                "verdict": verdict.as_str(),
            }),
        )
        .await
        .map_err(AdminError::Store)?;
        tx.commit()
            .await
            .map_err(AdminError::Store)?;
        Ok(json!({"reviewed": id}))
    }
}
