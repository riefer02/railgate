//! Optional health probe for the runtime's operations listener.
//!
//! The gateway and runtime share no database or process (ADR 0008). The
//! dashboard therefore reads the runtime the same way Prometheus does: its
//! `/ready` status and the selected metrics on `/metrics`. Response bodies are
//! never logged or returned; only the values below reach the browser.

use std::time::Duration;

use super::metrics::MetricsSnapshot;

// These names belong to the runtime's `metric_names` module. The gateway does
// not link that crate, so the handful the dashboard reads are repeated here and
// covered by the runtime compatibility test.
const READY: &str = "runtime_ready";
const OLDEST_QUEUED_SECONDS: &str = "runtime_oldest_queued_seconds";
const OLDEST_RUNNABLE_SECONDS: &str = "runtime_oldest_runnable_seconds";
const JOBS_FAILED_TOTAL: &str = "runtime_jobs_failed_total";
const STORE_ERRORS_TOTAL: &str = "runtime_store_errors_total";
const LEASES_LOST_TOTAL: &str = "runtime_leases_lost_total";
const JWKS_AGE_SECONDS: &str = "runtime_jwks_age_seconds";
const JOBS: &str = "runtime_jobs";
const WORKER_HEARTBEAT_AGE_SECONDS: &str = "runtime_worker_heartbeat_age_seconds";
const APPROVALS_PENDING: &str = "runtime_approvals_pending";
const APPROVALS_EXPIRING_WITHIN_HOUR: &str = "runtime_approvals_expiring_within_hour";
const TENANTS_SATURATED: &str = "runtime_tenants_saturated";
const RETRYABLE_JOBS: &str = "runtime_retryable_jobs";

/// The runtime metrics document is a small text body. This is a hard ceiling so
/// a misbehaving or compromised ops listener cannot turn one admin poll into an
/// unbounded allocation.
const MAX_METRICS_BYTES: usize = 512 * 1024;

pub(crate) struct RuntimeProbe {
    base: String,
    client: reqwest::Client,
}

#[derive(Clone, Debug)]
pub(crate) struct RuntimeHealth {
    pub(crate) reachable: bool,
    pub(crate) ready: Option<bool>,
    pub(crate) ready_failure: Option<String>,
    pub(crate) metrics_available: bool,
    pub(crate) reported_ready: Option<bool>,
    pub(crate) oldest_queued_seconds: Option<f64>,
    pub(crate) oldest_runnable_seconds: Option<f64>,
    pub(crate) jobs_failed_total: Option<f64>,
    pub(crate) store_errors_total: Option<f64>,
    pub(crate) leases_lost_total: Option<f64>,
    pub(crate) jwks_age_seconds: Option<f64>,
    pub(crate) queued_jobs: f64,
    pub(crate) running_jobs: f64,
    pub(crate) awaiting_approval_jobs: f64,
    pub(crate) retryable_jobs: Option<f64>,
    pub(crate) saturated_tenants: Option<f64>,
    pub(crate) pending_approvals: Option<f64>,
    pub(crate) expiring_approvals: Option<f64>,
    pub(crate) heartbeat_age_seconds: Option<f64>,
}

impl RuntimeProbe {
    pub(crate) fn new(base: String) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(500))
            .timeout(Duration::from_secs(2))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "could not build the runtime health client".to_owned())?;

        Ok(Self { base, client })
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.base
    }

    pub(crate) async fn probe(&self) -> RuntimeHealth {
        let ready_request = self
            .client
            .get(format!("{}/ready", self.base))
            .send();
        let metrics_request = self
            .client
            .get(format!("{}/metrics", self.base))
            .send();
        let (ready_response, metrics_response) = tokio::join!(ready_request, metrics_request);

        let ready_status = ready_response
            .as_ref()
            .map(|response| response.status())
            .ok();
        let metrics_status = metrics_response
            .as_ref()
            .map(|response| response.status())
            .ok();

        let metrics_text = match metrics_response {
            Ok(response) if response.status().is_success() => read_capped(response).await,
            _ => None,
        };
        let snapshot = metrics_text
            .as_deref()
            .map(MetricsSnapshot::parse);

        RuntimeHealth {
            reachable: ready_status.is_some() || metrics_status.is_some(),
            ready: ready_status.map(|status| status.is_success()),
            ready_failure: ready_status
                .filter(|status| !status.is_success())
                .map(|status| format!("HTTP {}", status.as_u16()))
                .or_else(|| {
                    ready_status
                        .is_none()
                        .then(|| "no response".to_owned())
                }),
            metrics_available: metrics_text.is_some(),
            reported_ready: metric(snapshot.as_ref(), READY).map(|value| value > 0.0),
            oldest_queued_seconds: metric(snapshot.as_ref(), OLDEST_QUEUED_SECONDS),
            oldest_runnable_seconds: metric(snapshot.as_ref(), OLDEST_RUNNABLE_SECONDS),
            jobs_failed_total: metric(snapshot.as_ref(), JOBS_FAILED_TOTAL),
            store_errors_total: metric(snapshot.as_ref(), STORE_ERRORS_TOTAL),
            leases_lost_total: metric(snapshot.as_ref(), LEASES_LOST_TOTAL),
            jwks_age_seconds: metric(snapshot.as_ref(), JWKS_AGE_SECONDS),
            queued_jobs: job_gauge(snapshot.as_ref(), "queued"),
            running_jobs: job_gauge(snapshot.as_ref(), "running"),
            awaiting_approval_jobs: job_gauge(snapshot.as_ref(), "awaiting_approval"),
            retryable_jobs: metric(snapshot.as_ref(), RETRYABLE_JOBS),
            saturated_tenants: metric(snapshot.as_ref(), TENANTS_SATURATED),
            pending_approvals: metric(snapshot.as_ref(), APPROVALS_PENDING),
            expiring_approvals: metric(snapshot.as_ref(), APPROVALS_EXPIRING_WITHIN_HOUR),
            heartbeat_age_seconds: metric(snapshot.as_ref(), WORKER_HEARTBEAT_AGE_SECONDS),
        }
    }
}

fn metric(snapshot: Option<&MetricsSnapshot>, name: &str) -> Option<f64> {
    snapshot.and_then(|snapshot| snapshot.value(name))
}

fn job_gauge(snapshot: Option<&MetricsSnapshot>, state: &str) -> f64 {
    snapshot.map_or(0.0, |snapshot| {
        snapshot.total_matching(JOBS, "state", |value| value == state)
    })
}

async fn read_capped(mut response: reqwest::Response) -> Option<String> {
    let mut body = Vec::new();

    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > MAX_METRICS_BYTES {
                    return None;
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => return None,
        }
    }

    String::from_utf8(body).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn a_metrics_body_over_the_cap_is_not_buffered() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/ready"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/metrics"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string("x".repeat(MAX_METRICS_BYTES + 1)),
            )
            .mount(&server)
            .await;

        let probe = RuntimeProbe::new(server.uri()).expect("probe");
        let health = probe.probe().await;

        assert!(health.reachable);
        assert_eq!(health.ready, Some(true));
        assert!(!health.metrics_available);
    }
}
