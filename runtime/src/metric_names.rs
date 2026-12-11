//! Every runtime metric name, in one place.
//!
//! The names are a contract with dashboards and alerts. Nothing here wraps the
//! `metrics` macros: the constants keep the macro's label checking, and a
//! rename becomes one edit instead of a grep.

pub const JOBS_ACCEPTED_TOTAL: &str = "runtime_jobs_accepted_total";
pub const JOBS_CLAIMED_TOTAL: &str = "runtime_jobs_claimed_total";
/// How long one claim attempt took, claimed or empty. This is the signal that
/// moves before the queue does: a saturated backlog turns every empty attempt
/// into a scan, and the histogram shows it while throughput still looks fine.
pub const CLAIM_SECONDS: &str = "runtime_claim_seconds";
pub const CLAIM_ATTEMPTS_TOTAL: &str = "runtime_claim_attempts_total";
/// A dense pod runs many slots on a small pool (ADR 0020); these gauges make
/// the ratio observable instead of inferring it from latency.
pub const DB_POOL_SIZE: &str = "runtime_db_pool_size";
pub const DB_POOL_IN_USE: &str = "runtime_db_pool_in_use";
/// Claims sit at milliseconds until they do not. The bucket boundary at 50 ms
/// is the operator's prompt: above it, idle workers are doing queue work.
pub const CLAIM_DURATION_BUCKETS: &[f64] = &[
    0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
];
pub const JOBS_SUCCEEDED_TOTAL: &str = "runtime_jobs_succeeded_total";
pub const JOBS_FAILED_TOTAL: &str = "runtime_jobs_failed_total";
pub const JOBS_RETRIED_TOTAL: &str = "runtime_jobs_retried_total";
pub const JOBS_CANCELLED_TOTAL: &str = "runtime_jobs_cancelled_total";
pub const JOB_DURATION_SECONDS: &str = "runtime_job_duration_seconds";

/// Job durations span seconds to minutes, unlike request latency. Exporting
/// buckets keeps `histogram_quantile` usable when the job-latency panel lands.
pub const JOB_DURATION_BUCKETS: &[f64] = &[
    0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0, 3600.0,
];
pub const OLDEST_QUEUED_SECONDS: &str = "runtime_oldest_queued_seconds";
pub const OLDEST_RUNNABLE_SECONDS: &str = "runtime_oldest_runnable_seconds";
pub const LEASES_REQUEUED_TOTAL: &str = "runtime_leases_requeued_total";
pub const JOBS_PRUNED_TOTAL: &str = "runtime_jobs_pruned_total";
pub const APPROVALS_REQUESTED_TOTAL: &str = "runtime_approvals_requested_total";
pub const APPROVALS_GRANTED_TOTAL: &str = "runtime_approvals_granted_total";
pub const APPROVALS_DENIED_TOTAL: &str = "runtime_approvals_denied_total";
pub const APPROVALS_CONSUMED_TOTAL: &str = "runtime_approvals_consumed_total";
pub const APPROVALS_REVOKED_TOTAL: &str = "runtime_approvals_revoked_total";
pub const APPROVALS_EXPIRED_TOTAL: &str = "runtime_approvals_expired_total";
pub const APPROVALS_OUTCOME_TOTAL: &str = "runtime_approval_outcomes_total";
pub const APPROVAL_OUTCOME_FAILURES_TOTAL: &str = "runtime_approval_outcome_failures_total";
pub const APPROVALS_ITEM_DECISIONS_TOTAL: &str = "runtime_approval_item_decisions_total";
pub const EVIDENCE_EMITTED_TOTAL: &str = "runtime_evidence_emitted_total";
pub const EVIDENCE_EMIT_FAILURES_TOTAL: &str = "runtime_evidence_emit_failures_total";
pub const LEASES_LOST_TOTAL: &str = "runtime_leases_lost_total";
pub const API_REQUESTS_TOTAL: &str = "runtime_api_requests_total";
pub const STORE_ERRORS_TOTAL: &str = "runtime_store_errors_total";
pub const JWKS_AGE_SECONDS: &str = "runtime_jwks_age_seconds";
pub const READY: &str = "runtime_ready";
pub const JOBS: &str = "runtime_jobs";
pub const WORKER_HEARTBEAT_AGE_SECONDS: &str = "runtime_worker_heartbeat_age_seconds";
pub const APPROVALS_PENDING: &str = "runtime_approvals_pending";
pub const APPROVALS_EXPIRING_WITHIN_HOUR: &str = "runtime_approvals_expiring_within_hour";
pub const TENANTS_SATURATED: &str = "runtime_tenants_saturated";
pub const ACTIVE_TENANTS: &str = "runtime_active_tenants";
pub const RETRYABLE_JOBS: &str = "runtime_retryable_jobs";

/// Every name above. Dashboards and alert rules walk this list.
pub const ALL: &[&str] = &[
    JOBS_ACCEPTED_TOTAL,
    JOBS_CLAIMED_TOTAL,
    CLAIM_SECONDS,
    CLAIM_ATTEMPTS_TOTAL,
    DB_POOL_SIZE,
    DB_POOL_IN_USE,
    JOBS_SUCCEEDED_TOTAL,
    JOBS_FAILED_TOTAL,
    JOBS_RETRIED_TOTAL,
    JOBS_CANCELLED_TOTAL,
    JOB_DURATION_SECONDS,
    OLDEST_QUEUED_SECONDS,
    OLDEST_RUNNABLE_SECONDS,
    LEASES_REQUEUED_TOTAL,
    JOBS_PRUNED_TOTAL,
    APPROVALS_REQUESTED_TOTAL,
    APPROVALS_GRANTED_TOTAL,
    APPROVALS_DENIED_TOTAL,
    APPROVALS_CONSUMED_TOTAL,
    APPROVALS_REVOKED_TOTAL,
    APPROVALS_EXPIRED_TOTAL,
    APPROVALS_OUTCOME_TOTAL,
    APPROVAL_OUTCOME_FAILURES_TOTAL,
    APPROVALS_ITEM_DECISIONS_TOTAL,
    EVIDENCE_EMITTED_TOTAL,
    EVIDENCE_EMIT_FAILURES_TOTAL,
    LEASES_LOST_TOTAL,
    API_REQUESTS_TOTAL,
    STORE_ERRORS_TOTAL,
    JWKS_AGE_SECONDS,
    READY,
    JOBS,
    WORKER_HEARTBEAT_AGE_SECONDS,
    APPROVALS_PENDING,
    APPROVALS_EXPIRING_WITHIN_HOUR,
    TENANTS_SATURATED,
    ACTIVE_TENANTS,
    RETRYABLE_JOBS,
];

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::ALL;

    #[test]
    fn every_name_is_prefixed_and_unique() {
        let mut seen = HashSet::new();

        for name in ALL {
            assert!(name.starts_with("runtime_"), "`{name}` is not namespaced");
            assert!(seen.insert(*name), "`{name}` is listed twice");
        }
    }
    #[test]
    fn job_duration_is_exported_as_a_histogram() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new()
            .set_buckets(super::JOB_DURATION_BUCKETS)
            .expect("job duration buckets")
            .build_recorder();
        let handle = recorder.handle();

        metrics::with_local_recorder(&recorder, || {
            metrics::histogram!(super::JOB_DURATION_SECONDS).record(12.5);
        });

        let rendered = handle.render();
        let bucket = format!("{}_bucket", super::JOB_DURATION_SECONDS);
        assert!(
            rendered.contains(&bucket),
            "job latency needs histogram buckets, not a summary"
        );
        assert!(rendered.contains("le=\"30\""));
    }

    #[test]
    fn claim_latency_uses_its_own_millisecond_buckets() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new()
            .set_buckets(super::JOB_DURATION_BUCKETS)
            .expect("job duration buckets")
            .set_buckets_for_metric(
                metrics_exporter_prometheus::Matcher::Full(super::CLAIM_SECONDS.to_owned()),
                super::CLAIM_DURATION_BUCKETS,
            )
            .expect("claim buckets")
            .build_recorder();
        let handle = recorder.handle();

        metrics::with_local_recorder(&recorder, || {
            metrics::histogram!(super::CLAIM_SECONDS).record(0.002);
        });

        let rendered = handle.render();
        assert!(
            rendered.contains("runtime_claim_seconds_bucket{le=\"0.0025\"}"),
            "a 2 ms claim must land in the claim buckets, not the job-duration ones: {rendered}"
        );
        assert!(
            !rendered.contains("runtime_claim_seconds_bucket{le=\"30\"}"),
            "claim latency must not inherit second-scale job buckets"
        );
    }
}
