//! Runtime operations read model.
//!
//! This is the "how are the workers doing?" view: current queue depth, tenant
//! saturation, worker heartbeat, and approval backlog. It is a read model only;
//! it never mutates a job or an approval. The same snapshot feeds the ops
//! dashboard, `/ops/summary`, and the current-state Prometheus gauges.

use std::time::Duration;

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse as _, Response},
};
use serde::Serialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::watch;

use crate::api::AppState;
use crate::metric_names;
use crate::store::approval::ApprovalOpsSummary;
use crate::store::{JobOpsSummary, QueueAges};

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct WorkerOps {
    pub heartbeat_age_seconds: f64,
    pub stale_after_seconds: u64,
    pub ready: bool,
}

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct JobOps {
    pub counts: JobOpsSummary,
    pub oldest_queued_seconds: f64,
    pub oldest_runnable_seconds: f64,
}

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct OpsSnapshot {
    pub generated_at: String,
    pub environment: String,
    pub worker: WorkerOps,
    pub jobs: JobOps,
    pub approvals: ApprovalOpsSummary,
}

pub(crate) async fn collect(state: &AppState) -> Result<OpsSnapshot, &'static str> {
    let now = OffsetDateTime::now_utc();
    let ages: QueueAges = state
        .store
        .queue_ages()
        .await
        .map_err(|_| "job store unavailable")?;
    let counts = state
        .store
        .ops_summary()
        .await
        .map_err(|_| "job store unavailable")?;
    let approvals = state
        .approvals
        .pending_count(now)
        .await
        .map_err(|_| "approval store unavailable")?;
    let heartbeat_age = state.heartbeat.age();

    Ok(OpsSnapshot {
        generated_at: now.format(&Rfc3339).unwrap_or_default(),
        environment: state.environment.clone(),
        worker: WorkerOps {
            heartbeat_age_seconds: heartbeat_age.as_secs_f64(),
            stale_after_seconds: state.worker_stale.as_secs(),
            ready: heartbeat_age <= state.worker_stale,
        },
        jobs: JobOps {
            counts,
            oldest_queued_seconds: ages.queued_seconds,
            oldest_runnable_seconds: ages.runnable_seconds,
        },
        approvals,
    })
}

pub(crate) async fn summary(State(state): State<AppState>) -> Response {
    if let Some(snapshot) = state.ops.get() {
        return Json(snapshot).into_response();
    }

    match collect(&state).await {
        Ok(snapshot) => {
            state.ops.set(&snapshot);
            Json(snapshot).into_response()
        }
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

fn set_gauge(name: &'static str, value: f64) {
    metrics::gauge!(name).set(value);
}

pub(crate) fn set_gauges(snapshot: &OpsSnapshot) {
    let counts = &snapshot.jobs.counts;
    metrics::gauge!(metric_names::JOBS, "state" => "queued").set(counts.queued as f64);
    metrics::gauge!(metric_names::JOBS, "state" => "running").set(counts.running as f64);
    metrics::gauge!(metric_names::JOBS, "state" => "awaiting_approval")
        .set(counts.awaiting_approval as f64);
    metrics::gauge!(metric_names::JOBS, "state" => "succeeded").set(counts.succeeded as f64);
    metrics::gauge!(metric_names::JOBS, "state" => "failed").set(counts.failed as f64);
    metrics::gauge!(metric_names::JOBS, "state" => "cancelled").set(counts.cancelled as f64);
    metrics::gauge!(metric_names::JOBS, "state" => "expired").set(counts.expired as f64);

    set_gauge(
        metric_names::WORKER_HEARTBEAT_AGE_SECONDS,
        snapshot.worker.heartbeat_age_seconds,
    );
    set_gauge(
        metric_names::APPROVALS_PENDING,
        snapshot.approvals.pending as f64,
    );
    set_gauge(
        metric_names::APPROVALS_EXPIRING_WITHIN_HOUR,
        snapshot.approvals.expiring_within_hour as f64,
    );
    set_gauge(
        metric_names::TENANTS_SATURATED,
        counts.saturated_tenants as f64,
    );
    set_gauge(metric_names::ACTIVE_TENANTS, counts.active_tenants as f64);
    set_gauge(metric_names::RETRYABLE_JOBS, counts.retrying as f64);
}

/// The latest sampled snapshot. `/ops/summary` is unauthenticated and can be
/// scraped by anything on the operations network; serving the sampler's value
/// keeps a scrape from running the cross-table aggregates again.
#[derive(Default)]
pub struct SnapshotCache {
    latest: std::sync::RwLock<Option<OpsSnapshot>>,
}

impl SnapshotCache {
    pub(crate) fn get(&self) -> Option<OpsSnapshot> {
        self.latest
            .read()
            .ok()
            .and_then(|snapshot| snapshot.clone())
    }

    fn set(&self, snapshot: &OpsSnapshot) {
        if let Ok(mut latest) = self.latest.write() {
            *latest = Some(snapshot.clone());
        }
    }
}

pub async fn run_sampler(state: AppState, mut shutdown: watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(Duration::from_secs(10));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = interval.tick() => {
                if let Ok(snapshot) = collect(&state).await {
                    set_gauges(&snapshot);
                    state.ops.set(&snapshot);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use ts_rs::{Config, ExportError, TS};

    #[test]
    fn exported_typescript_bindings_are_current() {
        let directory =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../web/src/generated/runtime");

        assert_current(&directory, OpsSnapshot::export_all);
    }

    #[test]
    #[ignore = "regenerates the checked-in TypeScript bindings"]
    fn write_typescript_bindings() {
        let directory =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../web/src/generated/runtime");

        write(&directory, OpsSnapshot::export_all);
    }

    fn assert_current(expected: &Path, export: impl FnOnce(&Config) -> Result<(), ExportError>) {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let config = Config::default()
            .with_out_dir(temporary.path())
            .with_large_int("number");

        export(&config).expect("export bindings");

        let expected_files = files(expected);
        let actual_files = files(temporary.path());
        assert_eq!(
            expected_files, actual_files,
            "generated file set differs; run `just js-types`"
        );

        for relative in expected_files {
            let expected =
                std::fs::read(expected.join(&relative)).expect("read checked-in binding");
            let actual =
                std::fs::read(temporary.path().join(&relative)).expect("read temporary binding");

            assert_eq!(
                String::from_utf8_lossy(&expected),
                String::from_utf8_lossy(&actual),
                "{} is stale; run `just js-types`",
                relative.display()
            );
        }
    }

    fn write(directory: &Path, export: impl FnOnce(&Config) -> Result<(), ExportError>) {
        let _ = std::fs::remove_dir_all(directory);
        std::fs::create_dir_all(directory).expect("create binding directory");

        export(
            &Config::default()
                .with_out_dir(directory)
                .with_large_int("number"),
        )
        .expect("export bindings");
    }

    fn files(root: &Path) -> Vec<PathBuf> {
        fn walk(base: &Path, directory: &Path, files: &mut Vec<PathBuf>) {
            let Ok(entries) = std::fs::read_dir(directory) else {
                return;
            };

            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(base, &path, files);
                } else if path
                    .extension()
                    .is_some_and(|extension| extension == "ts")
                    && let Ok(relative) = path.strip_prefix(base)
                {
                    files.push(relative.to_path_buf());
                }
            }
        }

        let mut files = Vec::new();
        walk(root, root, &mut files);
        files.sort();
        files
    }

    use std::sync::Arc;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use metrics_exporter_prometheus::PrometheusBuilder;
    use tower::ServiceExt as _;

    use crate::api::{AppState, ApprovalPolicy};
    use crate::auth::StaticValidator;
    use crate::domain::NewJob;
    use crate::store::{InMemoryApprovalStore, memory::InMemoryJobStore};
    use crate::worker::Heartbeat;

    fn new_job(tenant: &str) -> NewJob {
        NewJob {
            job_type: "report.generate".to_owned(),
            input: serde_json::json!({}),
            tenant_id: tenant.to_owned(),
            customer_id: None,
            subject: Some("user-1".to_owned()),
            actor: None,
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

    fn state() -> AppState {
        let recorder = PrometheusBuilder::new().build_recorder();
        let metrics = recorder.handle();

        AppState {
            store: Arc::new(InMemoryJobStore::new()),
            approvals: Arc::new(InMemoryApprovalStore::new()),
            approval_feed: None,
            reconciliation: None,
            admission: None,
            policy: ApprovalPolicy::default(),
            tokens: Arc::new(StaticValidator::new([])),
            evidence: Arc::new(crate::evidence::RecordingSink::new()),
            environment: "test".to_owned(),
            provenance: None,
            max_body_bytes: 1_048_576,
            metrics,
            heartbeat: Heartbeat::new(),
            worker_stale: Duration::from_secs(60),
            ops: std::sync::Arc::new(SnapshotCache::default()),
        }
    }

    #[tokio::test]
    async fn the_snapshot_counts_current_job_state() {
        let state = state();
        let first = state
            .store
            .create(new_job("acme"))
            .await
            .expect("queued job");
        state
            .store
            .create(new_job("acme"))
            .await
            .expect("second queued job");
        state
            .store
            .claim_next("worker-a", Duration::from_secs(30))
            .await
            .expect("claim")
            .expect("a runnable job");
        let cancelled = state
            .store
            .create(new_job("other"))
            .await
            .expect("third job");
        state
            .store
            .cancel("other", cancelled.id)
            .await
            .expect("cancel");

        let snapshot = collect(&state)
            .await
            .expect("ops snapshot");

        assert_eq!(snapshot.jobs.counts.queued, 1, "second job is still queued");
        assert_eq!(snapshot.jobs.counts.running, 1);
        assert_eq!(snapshot.jobs.counts.cancelled, 1);
        assert_eq!(snapshot.jobs.counts.active_tenants, 1);
        assert_eq!(snapshot.jobs.counts.saturated_tenants, 0);
        assert_eq!(snapshot.environment, "test");
        assert!(snapshot.worker.ready);
        assert_eq!(
            snapshot.jobs.counts.queued + snapshot.jobs.counts.running,
            2
        );
        assert_eq!(first.tenant_id, "acme");
    }

    #[tokio::test]
    async fn saturation_uses_the_running_limit_not_the_queued_limit() {
        let state = state();
        let limit = crate::config::DEFAULT_TENANT_RUNNING_LIMIT;

        for _ in 0..limit {
            state
                .store
                .create(new_job("busy"))
                .await
                .expect("job");
        }
        for _ in 0..limit {
            assert!(
                state
                    .store
                    .claim_next("worker", Duration::from_secs(10))
                    .await
                    .expect("claim")
                    .is_some(),
                "the running limit still leaves the queued jobs claimable"
            );
        }

        let snapshot = collect(&state)
            .await
            .expect("ops snapshot");
        assert_eq!(snapshot.jobs.counts.running, u64::from(limit));
        assert_eq!(snapshot.jobs.counts.saturated_tenants, 1);
    }

    #[tokio::test]
    async fn the_summary_endpoint_serves_the_read_model() {
        let app = crate::api::ops_router(state());

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/ops/summary")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), 1_048_576)
            .await
            .expect("body");
        let snapshot: OpsSnapshot = serde_json::from_slice(&body).expect("typed summary");

        assert_eq!(snapshot.jobs.counts.queued, 0);
        assert_eq!(snapshot.approvals.pending, 0);
        assert!(!snapshot.generated_at.is_empty());
    }

    #[tokio::test]
    async fn gauges_report_every_current_state_series() {
        let state = state();
        state
            .store
            .create(new_job("acme"))
            .await
            .expect("job");
        let snapshot = collect(&state)
            .await
            .expect("ops snapshot");

        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || set_gauges(&snapshot));

        let rendered = handle.render();
        assert!(rendered.contains("runtime_jobs{state=\"queued\"} 1"));
        assert!(rendered.contains("runtime_worker_heartbeat_age_seconds"));
        assert!(rendered.contains("runtime_approvals_pending 0"));
        assert!(rendered.contains("runtime_tenants_saturated 0"));
    }
}
