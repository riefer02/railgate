//! Read-only completeness of the ledger-to-audit join.
//!
//! Admission is durable; the outcome row is best-effort (ADR 0021). This report
//! compares the two instead of guessing: every admitted request either has a
//! matching data-audit row, is still inside the settle window, or is counted as
//! an unknown outcome. It writes nothing and is not used on the request path.

use super::{AdminError, AdminService};
use sqlx::Row as _;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

/// The longest report window. A wider window turns a read-only report into a
/// full-table scan.
const MAX_WINDOW: Duration = Duration::hours(24 * 30);

/// The longest settle window. A response still in flight is pending, not
/// unknown; this bounds how long an operator can postpone that judgement.
const MAX_SETTLE: Duration = Duration::hours(24);

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct OutcomeCompleteness {
    /// First instant included in the report.
    pub(crate) since: String,
    /// Instant the report was taken.
    pub(crate) until: String,
    pub(crate) window_seconds: i64,
    pub(crate) settle_seconds: i64,
    /// Admitted requests old enough to judge. This is the denominator.
    pub(crate) settled_requests: i64,
    /// Admitted requests younger than the settle window; they may still be in
    /// flight and are deliberately excluded from the ratio.
    pub(crate) pending_requests: i64,
    pub(crate) known_outcomes: i64,
    pub(crate) unknown_outcomes: i64,
    /// Ledger calls that cannot be joined because the request id is absent.
    /// A non-zero count is an evidence gap in its own right.
    pub(crate) unjoinable_calls: i64,
}

impl OutcomeCompleteness {
    pub(crate) fn unknown_ratio(&self) -> f64 {
        if self.settled_requests == 0 {
            return 0.0;
        }

        self.unknown_outcomes as f64 / self.settled_requests as f64
    }

    /// A complete report has no unknown outcomes and no calls that cannot be
    /// joined to a request.
    pub(crate) fn is_complete(&self) -> bool {
        self.unknown_outcomes == 0 && self.unjoinable_calls == 0
    }
}

impl AdminService {
    /// Counts admitted requests with and without a matching audit row.
    ///
    /// The ledger is the denominator because it is durable and fail-closed.
    /// The audit row is the numerator because it carries the outcome. A
    /// request that is still inside the settle window is reported as pending
    /// rather than unknown.
    pub(crate) async fn outcome_completeness(
        &self,
        tenant: Option<&str>,
        window: Duration,
        settle: Duration,
    ) -> Result<OutcomeCompleteness, AdminError> {
        if window <= Duration::ZERO || window > MAX_WINDOW {
            return Err(AdminError::Invalid(
                "outcome window must be between 1 second and 30 days".to_owned(),
            ));
        }
        if settle < Duration::ZERO || settle > MAX_SETTLE || settle >= window {
            return Err(AdminError::Invalid(
                "outcome settle window must be non-negative, at most 24 hours, and shorter than \
                 the report window"
                    .to_owned(),
            ));
        }
        if tenant.is_some_and(|tenant| tenant.trim().is_empty() || tenant.len() > 128) {
            return Err(AdminError::Invalid(
                "tenant must be 1-128 bytes when provided".to_owned(),
            ));
        }

        let until = OffsetDateTime::now_utc();
        let since = until - window;
        let settled_before = until - settle;

        // Record failures too: a report that fails slowly is a dashboard
        // problem whether or not it returns rows.
        let started = std::time::Instant::now();
        let row = sqlx::query(
            "WITH admitted AS (
                 SELECT tenant_id, request_id, min(occurred_at) AS first_seen
                 FROM call_ledger
                 WHERE occurred_at >= $1
                   AND occurred_at < $2
                   AND request_id IS NOT NULL
                   AND ($3::text IS NULL OR tenant_id = $3)
                 GROUP BY tenant_id, request_id
             ),
             settled AS (
                 SELECT tenant_id, request_id
                 FROM admitted
                 WHERE first_seen < $4
             ),
             matched AS (
                 SELECT s.tenant_id, s.request_id
                 FROM settled s
                 WHERE EXISTS (
                     SELECT 1
                     FROM data_audit_events e
                     WHERE e.tenant_id = s.tenant_id
                       AND e.request_id = s.request_id
                       AND e.occurred_at >= $1
                 )
             )
             SELECT
                 (SELECT count(*) FROM settled) AS settled_requests,
                 (SELECT count(*) FROM admitted) - (SELECT count(*) FROM settled)
                     AS pending_requests,
                 (SELECT count(*) FROM matched) AS known_outcomes,
                 (SELECT count(*) FROM call_ledger
                  WHERE occurred_at >= $1
                    AND occurred_at < $4
                    AND request_id IS NULL
                    AND ($3::text IS NULL OR tenant_id = $3)) AS unjoinable_calls",
        )
        .bind(since)
        .bind(until)
        .bind(tenant)
        .bind(settled_before)
        .fetch_one(&self.pool)
        .await;

        metrics::histogram!(
            crate::metric_names::ADMIN_QUERY_DURATION_SECONDS,
            "query" => "outcome_completeness"
        )
        .record(started.elapsed().as_secs_f64());

        let row = row.map_err(AdminError::Store)?;

        let settled_requests: i64 = row
            .try_get("settled_requests")
            .map_err(AdminError::Store)?;
        let pending_requests: i64 = row
            .try_get("pending_requests")
            .map_err(AdminError::Store)?;
        let known_outcomes: i64 = row
            .try_get("known_outcomes")
            .map_err(AdminError::Store)?;
        let unjoinable_calls: i64 = row
            .try_get("unjoinable_calls")
            .map_err(AdminError::Store)?;

        Ok(OutcomeCompleteness {
            since: since
                .format(&Rfc3339)
                .unwrap_or_default(),
            until: until
                .format(&Rfc3339)
                .unwrap_or_default(),
            window_seconds: window.whole_seconds(),
            settle_seconds: settle.whole_seconds(),
            settled_requests,
            pending_requests,
            known_outcomes,
            unknown_outcomes: settled_requests.saturating_sub(known_outcomes),
            unjoinable_calls,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{self, LedgerCall, LedgerContext, RunKey};
    use crate::mcp::SequencePolicy;

    async fn audit_row(pool: &sqlx::PgPool, tenant: &str, request_id: &str) {
        sqlx::query(
            "INSERT INTO data_audit_events (tenant_id, auth_method, decision, request_id)
             VALUES ($1, 'oauth', 'allow', $2)",
        )
        .bind(tenant)
        .bind(request_id)
        .execute(pool)
        .await
        .expect("audit row");
    }

    async fn ledger_run(
        service: &AdminService,
        tenant: &str,
        run_id: &str,
        request_id: Option<&str>,
        age: Duration,
    ) {
        let run = RunKey::new(tenant, "user-1", run_id);
        let context = LedgerContext {
            run: run.clone(),
            subject: Some("user-1".to_owned()),
            assistant: None,
            auth_method: "oauth".to_owned(),
            route_id: "mcp".to_owned(),
            request_id: request_id.map(str::to_owned),
            token_id: None,
            detail: serde_json::json!({}),
            request_bytes: None,
        };
        ledger::record_calls(
            &service.pool,
            &SequencePolicy::default(),
            &context,
            &[LedgerCall {
                tool_name: "search".to_owned(),
                cost_micros: 0,
            }],
        )
        .await
        .expect("ledger row");

        if !age.is_zero() {
            let occurred_at = OffsetDateTime::now_utc() - age;
            ledger::edit_fixture_rows(&service.pool, &run, |row| row.occurred_at = occurred_at)
                .await;
        }
    }

    async fn cleanup(pool: &sqlx::PgPool, tenant: &str) {
        sqlx::query("DELETE FROM data_audit_events WHERE tenant_id = $1")
            .bind(tenant)
            .execute(pool)
            .await
            .ok();
        sqlx::query("DELETE FROM call_ledger WHERE tenant_id = $1")
            .bind(tenant)
            .execute(pool)
            .await
            .ok();
        sqlx::query("DELETE FROM run_state WHERE tenant_id = $1")
            .bind(tenant)
            .execute(pool)
            .await
            .ok();
    }

    fn service(pool: sqlx::PgPool) -> AdminService {
        AdminService::new(
            pool,
            std::sync::Arc::new(crate::auth::KeyVerifier::new(
                crate::config::SecretString::new("pepper"),
            )),
            crate::routing::test_routing(),
            std::sync::Arc::new(crate::auth::store::InMemoryApiKeyStore::default()),
            std::time::Duration::from_secs(300),
            false,
        )
    }

    #[tokio::test]
    async fn completeness_separates_known_unknown_pending_and_unjoinable() {
        let Some(pool) = crate::testing::pg_pool().await else {
            eprintln!("skipping: DATABASE_URL is not set");
            return;
        };
        let tenant = crate::testing::unique("outcome-report");
        let service = service(pool.clone());
        let ten_minutes = Duration::minutes(10);

        ledger_run(&service, &tenant, "known", Some("req-known"), ten_minutes).await;
        audit_row(&pool, &tenant, "req-known").await;
        ledger_run(
            &service,
            &tenant,
            "unknown",
            Some("req-unknown"),
            ten_minutes,
        )
        .await;
        ledger_run(
            &service,
            &tenant,
            "pending",
            Some("req-pending"),
            Duration::ZERO,
        )
        .await;
        ledger_run(&service, &tenant, "unjoinable", None, ten_minutes).await;

        let report = service
            .outcome_completeness(Some(&tenant), Duration::hours(1), Duration::minutes(5))
            .await
            .expect("report");

        assert_eq!(report.settled_requests, 2);
        assert_eq!(report.pending_requests, 1);
        assert_eq!(report.known_outcomes, 1);
        assert_eq!(report.unknown_outcomes, 1);
        assert_eq!(report.unjoinable_calls, 1);
        assert!((report.unknown_ratio() - 0.5).abs() < f64::EPSILON);
        assert!(!report.is_complete());

        cleanup(&pool, &tenant).await;
    }

    #[tokio::test]
    async fn a_complete_window_reports_no_gap() {
        let Some(pool) = crate::testing::pg_pool().await else {
            eprintln!("skipping: DATABASE_URL is not set");
            return;
        };
        let tenant = crate::testing::unique("outcome-complete");
        let service = service(pool.clone());

        ledger_run(
            &service,
            &tenant,
            "known",
            Some("req-known"),
            Duration::minutes(10),
        )
        .await;
        audit_row(&pool, &tenant, "req-known").await;

        let report = service
            .outcome_completeness(Some(&tenant), Duration::hours(1), Duration::minutes(5))
            .await
            .expect("report");

        assert_eq!(report.settled_requests, 1);
        assert_eq!(report.pending_requests, 0);
        assert_eq!(report.known_outcomes, 1);
        assert_eq!(report.unknown_outcomes, 0);
        assert_eq!(report.unjoinable_calls, 0);
        assert!(report.is_complete());

        cleanup(&pool, &tenant).await;
    }
}
