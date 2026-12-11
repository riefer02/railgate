//! The read model behind the admin dashboard.
//!
//! One page answers "is this deployment healthy right now?" by combining the
//! checks `/ready` already enforces with the current breaker state, the audit
//! and ledger gauges, and the metrics this process renders. It is a read model:
//! every value comes from an existing owner, and none of this is used on the
//! request path.
//!
//! The dashboard is per replica. A fleet-wide view belongs in Prometheus,
//! which already scrapes every replica; this page exists so an operator can
//! diagnose one without opening a query console.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::Serialize;
use sqlx::Row as _;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::{AdminError, AdminService, outcomes::OutcomeCompleteness};
use crate::{
    config::AppEnvironment,
    metric_names,
    state::{AppState, DatabaseStatus, ReadinessStatus},
};

mod metrics;
mod runtime;

use metrics::{MetricsSnapshot, quantile_from_buckets};
use runtime::{RuntimeHealth, RuntimeProbe};

/// Ordered from least to most severe so the overall answer is a `max` over the
/// checks. `Disabled` is deliberately below `Ok`: a subsystem that is not
/// configured must not turn the page green by itself, and must not make it red.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub(crate) enum Status {
    Disabled,
    Ok,
    Degraded,
    Critical,
}

/// The page-level verdict. `Disabled` is not a possible answer, so the wire
/// type is narrower than a single subsystem's status.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) enum OverallStatus {
    Ok,
    Degraded,
    Critical,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct Check {
    pub(crate) id: &'static str,
    pub(crate) title: &'static str,
    pub(crate) status: Status,
    pub(crate) summary: String,
    pub(crate) note: Option<String>,
    pub(crate) facts: Vec<Fact>,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct Fact {
    pub(crate) label: &'static str,
    pub(crate) value: String,
    pub(crate) tone: Option<Status>,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct Replica {
    pub(crate) service: &'static str,
    pub(crate) version: &'static str,
    pub(crate) environment: &'static str,
    pub(crate) started_at: String,
    pub(crate) uptime_seconds: u64,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct Summary {
    pub(crate) healthy: usize,
    pub(crate) degraded: usize,
    pub(crate) critical: usize,
    pub(crate) not_configured: usize,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct TrafficPoint {
    pub(crate) seconds_ago: u64,
    pub(crate) seconds: u64,
    pub(crate) requests: f64,
    pub(crate) server_errors: f64,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct TrafficWindow {
    pub(crate) seconds: u64,
    pub(crate) requests: f64,
    pub(crate) server_errors: f64,
    pub(crate) p99_ms: Option<f64>,
    pub(crate) series: Vec<TrafficPoint>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct Traffic {
    pub(crate) requests_total: f64,
    pub(crate) server_errors_total: f64,
    pub(crate) client_errors_total: f64,
    pub(crate) rate_limited_total: f64,
    pub(crate) auth_failures_total: f64,
    pub(crate) retries_total: f64,
    pub(crate) upstream_failures_total: f64,
    pub(crate) latency_ms: Latency,
    pub(crate) window: Option<TrafficWindow>,
}

/// The four numbers the overview shows before any detail is opened. They are
/// deliberately few: the page should answer "is it healthy?" without asking an
/// operator to read a metric dump.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct Vitals {
    pub(crate) requests: f64,
    pub(crate) server_errors: f64,
    pub(crate) p99_ms: Option<f64>,
    pub(crate) open_circuits: usize,
    pub(crate) window_seconds: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct Latency {
    pub(crate) p50: Option<f64>,
    pub(crate) p95: Option<f64>,
    pub(crate) p99: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct Inventory {
    pub(crate) tenants: i64,
    pub(crate) clients: i64,
    pub(crate) active_keys: i64,
    pub(crate) enabled_routes: i64,
    pub(crate) upstreams: i64,
}

/// Operator links that leave this page. The gateway never fetches them: the
/// runtime console is the private ops listener, and the fleet dashboard is
/// Grafana or Prometheus per ADR 0018.
#[derive(Clone, Debug, Default, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct Links {
    pub(crate) runtime: Option<String>,
    pub(crate) fleet: Option<String>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct Snapshot {
    pub(crate) generated_at: String,
    pub(crate) source: &'static str,
    pub(crate) status: OverallStatus,
    pub(crate) replica: Replica,
    pub(crate) summary: Summary,
    pub(crate) checks: Vec<Check>,
    pub(crate) vitals: Vitals,
    pub(crate) traffic: Traffic,
    pub(crate) inventory: Option<Inventory>,
    pub(crate) links: Links,
}

pub(crate) struct SystemHealth {
    state: AppState,
    service: Arc<AdminService>,
    started_at: OffsetDateTime,
    environment: AppEnvironment,
    runtime: Option<RuntimeProbe>,
    runtime_url: Option<String>,
    fleet_url: Option<String>,
    traffic: Mutex<TrafficTracker>,
    inventory: Mutex<Option<(Instant, Inventory)>>,
    audit_enabled: bool,
    /// Cached because the dashboard polls every few seconds and this report
    /// scans a time window; one query per minute is enough for a health card.
    outcomes: Mutex<Option<(Instant, OutcomeCompleteness)>>,
}

const TRAFFIC_WINDOW: Duration = Duration::from_secs(300);
const TRAFFIC_MAX_SAMPLES: usize = 32;
const OUTCOME_TTL: Duration = Duration::from_secs(60);
const OUTCOME_WINDOW: time::Duration = time::Duration::seconds(3_600);
const OUTCOME_SETTLE: time::Duration = time::Duration::seconds(300);

/// One completeness sample, published as gauges for the fleet.
///
/// This is separate from the dashboard's cached card on purpose: the series
/// must exist even when the admin listener is disabled or nobody opens the
/// page, because the alert is the fleet signal. A failed query leaves the last
/// published value in place and logs; it never publishes zero, which would read
/// as perfect.
pub(crate) async fn sample_outcome_metrics(service: &AdminService, audit_enabled: bool) {
    if !audit_enabled {
        publish_outcome_metrics(false, None);
        return;
    }

    match service
        .outcome_completeness(None, OUTCOME_WINDOW, OUTCOME_SETTLE)
        .await
    {
        Ok(report) => publish_outcome_metrics(true, Some(&report)),
        Err(error) => tracing::warn!(%error, "outcome completeness sampler failed"),
    }
}

/// Split from the query so the exported series can be asserted without a
/// database.
fn publish_outcome_metrics(enabled: bool, report: Option<&OutcomeCompleteness>) {
    ::metrics::gauge!(metric_names::DATA_AUDIT_ENABLED).set(f64::from(u8::from(enabled)));

    // With audit disabled the completeness series must not exist: an alert
    // cannot tell "opted out" from "every outcome is lost".
    let Some(report) = report.filter(|_| enabled) else {
        return;
    };

    ::metrics::gauge!(metric_names::LEDGER_OUTCOME_SETTLED).set(report.settled_requests as f64);
    ::metrics::gauge!(metric_names::LEDGER_OUTCOME_UNKNOWN).set(report.unknown_outcomes as f64);
    ::metrics::gauge!(metric_names::LEDGER_OUTCOME_UNKNOWN_RATIO).set(report.unknown_ratio());
    // Not part of the ratio: a call without a request id is unjoinable no
    // matter how many settled requests exist. The CLI fails on it too.
    ::metrics::gauge!(metric_names::LEDGER_OUTCOME_UNJOINABLE).set(report.unjoinable_calls as f64);
}

/// A small, process-local sample of the cumulative request and histogram
/// counters. It exists so the dashboard can answer "what happened in the last
/// five minutes?" without pretending a process-lifetime counter is current.
/// It is not a metrics store and is never consulted on the request path.
#[derive(Default)]
struct TrafficTracker {
    samples: VecDeque<TrafficSample>,
}

struct TrafficSample {
    at: Instant,
    requests: f64,
    server_errors: f64,
    buckets: Vec<(f64, f64)>,
}

impl TrafficTracker {
    fn observe(
        &mut self,
        now: Instant,
        traffic: &Traffic,
        buckets: Vec<(f64, f64)>,
    ) -> Option<TrafficWindow> {
        self.samples.push_back(TrafficSample {
            at: now,
            requests: traffic.requests_total,
            server_errors: traffic.server_errors_total,
            buckets,
        });

        while self
            .samples
            .front()
            .is_some_and(|sample| now.saturating_duration_since(sample.at) > TRAFFIC_WINDOW)
        {
            self.samples.pop_front();
        }

        while self.samples.len() > TRAFFIC_MAX_SAMPLES {
            self.samples.pop_front();
        }

        self.window(now)
    }

    fn window(&self, now: Instant) -> Option<TrafficWindow> {
        let front = self.samples.front()?;
        let back = self.samples.back()?;

        if self.samples.len() < 2 || back.at <= front.at {
            return None;
        }

        if now.saturating_duration_since(front.at) > TRAFFIC_WINDOW {
            return None;
        }

        let seconds = back
            .at
            .duration_since(front.at)
            .as_secs()
            .max(1);
        let requests = (back.requests - front.requests).max(0.0);
        let server_errors = (back.server_errors - front.server_errors).max(0.0);
        let p99_ms = quantile_from_buckets(&delta_buckets(&front.buckets, &back.buckets), 0.99)
            .map(|seconds| seconds * 1000.0);

        let samples: Vec<&TrafficSample> = self.samples.iter().collect();
        let series = samples
            .windows(2)
            .map(|pair| {
                let earlier = pair[0];
                let later = pair[1];
                TrafficPoint {
                    seconds_ago: now
                        .saturating_duration_since(later.at)
                        .as_secs(),
                    seconds: later
                        .at
                        .duration_since(earlier.at)
                        .as_secs()
                        .max(1),
                    requests: (later.requests - earlier.requests).max(0.0),
                    server_errors: (later.server_errors - earlier.server_errors).max(0.0),
                }
            })
            .collect();

        Some(TrafficWindow {
            seconds,
            requests,
            server_errors,
            p99_ms,
            series,
        })
    }
}

fn delta_buckets(front: &[(f64, f64)], back: &[(f64, f64)]) -> Vec<(f64, f64)> {
    back.iter()
        .map(|(bound, count)| {
            let previous = front
                .iter()
                .find(|(previous_bound, _)| previous_bound == bound)
                .map_or(0.0, |(_, previous)| *previous);
            (*bound, (count - previous).max(0.0))
        })
        .collect()
}

impl SystemHealth {
    pub(crate) fn new(
        state: AppState,
        service: Arc<AdminService>,
        started_at: OffsetDateTime,
        environment: AppEnvironment,
        runtime_ops_url: Option<String>,
        fleet_url: Option<String>,
        audit_enabled: bool,
    ) -> Result<Self, String> {
        let runtime = runtime_ops_url
            .clone()
            .map(RuntimeProbe::new)
            .transpose()?;

        Ok(Self {
            state,
            service,
            started_at,
            environment,
            runtime,
            runtime_url: runtime_ops_url,
            fleet_url,
            traffic: Mutex::new(TrafficTracker::default()),
            inventory: Mutex::new(None),
            audit_enabled,
            outcomes: Mutex::new(None),
        })
    }

    pub(crate) async fn collect(&self) -> Snapshot {
        let now = OffsetDateTime::now_utc();
        let readiness = self.state.readiness_status().await;
        let metrics = MetricsSnapshot::parse(&self.state.metrics.render());
        let unhealthy_upstreams = self
            .state
            .breakers
            .unhealthy_upstreams();
        let inventory = self.inventory(&readiness).await;
        let outcomes = self.outcome_completeness().await;
        let admission_gaps = self
            .state
            .routes
            .snapshot()
            .admission_gaps()
            .len();
        let runtime = match &self.runtime {
            Some(probe) => Some(probe.probe().await),
            None => None,
        };

        let mut traffic = traffic_view(&metrics);
        traffic.window = self
            .traffic
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .window(Instant::now());

        let (requests, server_errors, p99_ms, window_seconds) = match traffic.window.as_ref() {
            Some(window) => (
                window.requests,
                window.server_errors,
                window.p99_ms,
                Some(window.seconds),
            ),
            None => (
                traffic.requests_total,
                traffic.server_errors_total,
                traffic.latency_ms.p99,
                None,
            ),
        };
        let vitals = Vitals {
            requests,
            server_errors,
            p99_ms,
            open_circuits: unhealthy_upstreams.len(),
            window_seconds,
        };
        let checks = vec![
            self.readiness_check(&readiness),
            self.database_check(&readiness),
            self.routes_check(),
            self.authentication_check(&metrics),
            self.upstreams_check(&metrics, &unhealthy_upstreams, inventory.as_ref()),
            Self::governance_check(
                &metrics,
                outcomes.as_ref(),
                self.audit_enabled,
                admission_gaps,
            ),
            traffic_check(&traffic),
            self.runtime_check(runtime.as_ref()),
        ];

        Snapshot {
            generated_at: now.format(&Rfc3339).unwrap_or_default(),
            source: "local",
            status: summary_status(&checks),
            replica: Replica {
                service: "railgate-gateway",
                version: env!("CARGO_PKG_VERSION"),
                environment: self.environment.as_str(),
                started_at: self
                    .started_at
                    .format(&Rfc3339)
                    .unwrap_or_default(),
                uptime_seconds: (now - self.started_at)
                    .whole_seconds()
                    .max(0) as u64,
            },
            summary: summarize(&checks),
            checks,
            vitals,
            traffic,
            inventory,
            links: Links {
                runtime: self
                    .runtime_url
                    .as_deref()
                    .map(|base| format!("{}/dashboard", base.trim_end_matches('/'))),
                fleet: self.fleet_url.clone(),
            },
        }
    }

    /// Whether this replica writes per-call data-audit rows. The HTTP report
    /// states it so a caller does not read "every request is unknown" as data
    /// loss when audit was deliberately switched off.
    pub(crate) fn audit_enabled(&self) -> bool {
        self.audit_enabled
    }

    /// One sampler tick. The background task owns the cadence; admin requests
    /// only read the resulting window, so polling the page does not change the
    /// measurement interval.
    pub(crate) fn sample_traffic(&self) {
        let metrics = MetricsSnapshot::parse(&self.state.metrics.render());
        let traffic = traffic_view(&metrics);
        let bucket = format!("{}_bucket", metric_names::REQUEST_DURATION_SECONDS);

        self.traffic
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .observe(Instant::now(), &traffic, metrics.buckets(&bucket));
    }

    async fn inventory(&self, readiness: &ReadinessStatus) -> Option<Inventory> {
        const INVENTORY_TTL: Duration = Duration::from_secs(30);

        {
            let cache = self
                .inventory
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((at, inventory)) = cache.as_ref()
                && at.elapsed() < INVENTORY_TTL
            {
                return Some(inventory.clone());
            }
        }

        if !readiness.database.is_ready() {
            // The counts are context, not a health signal. A previously read
            // snapshot is better than making the strip disappear during a blip.
            return self
                .inventory
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref()
                .map(|(_, inventory)| inventory.clone());
        }

        // The readiness probe is allowed a full second; this inventory read is
        // only cosmetic and must not hold the dashboard behind a busy pool.
        let inventory = tokio::time::timeout(Duration::from_secs(1), self.service.inventory())
            .await
            .ok()
            .and_then(Result::ok)?;

        *self
            .inventory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some((Instant::now(), inventory.clone()));

        Some(inventory)
    }

    fn readiness_check(&self, readiness: &ReadinessStatus) -> Check {
        let (status, summary) = if readiness.ready {
            (Status::Ok, "Serving traffic".to_owned())
        } else {
            (
                Status::Critical,
                readiness
                    .reason
                    .clone()
                    .unwrap_or_else(|| "Not ready".to_owned()),
            )
        };

        Check {
            id: "readiness",
            title: "Readiness",
            status,
            summary,
            note: (!readiness.ready).then(|| {
                "This replica answers /ready with 503 and should be removed from rotation"
                    .to_owned()
            }),
            facts: vec![
                fact("Database", readiness.database.label().to_owned()),
                fact("Route refresh", format_age(self.state.routes.refresh_age())),
                fact(
                    "OAuth keys",
                    if self.state.oauth.is_some() {
                        "configured".to_owned()
                    } else {
                        "not configured".to_owned()
                    },
                ),
            ],
        }
    }

    fn database_check(&self, readiness: &ReadinessStatus) -> Check {
        let pool = &self.state.db;
        let max = pool.options().get_max_connections();
        let acquire_ms = pool
            .options()
            .get_acquire_timeout()
            .as_millis();

        let status = match readiness.database {
            DatabaseStatus::Ready => Status::Ok,
            DatabaseStatus::ProbeInFlight => Status::Degraded,
            DatabaseStatus::Timeout | DatabaseStatus::Unavailable => Status::Critical,
        };

        Check {
            id: "database",
            title: "Database",
            status,
            summary: readiness.database.label().to_owned(),
            note: (!readiness.database.is_ready()).then(|| {
                "A short blip is tolerated while credentials are cached; a sustained failure is not"
                    .to_owned()
            }),
            facts: vec![
                fact("Connections", format!("{} / {max}", pool.size())),
                fact("Idle", format!("{}", pool.num_idle())),
                fact("Acquire timeout", format!("{acquire_ms} ms")),
            ],
        }
    }

    fn routes_check(&self) -> Check {
        let table = self.state.routes.snapshot();
        let invalid = self.state.routes.is_config_invalid();
        let stale = self.state.routes.is_stale();

        let (status, summary) = if invalid {
            (Status::Critical, "Rejected by the compiler".to_owned())
        } else if stale {
            (Status::Critical, "Stale".to_owned())
        } else if table.is_empty() {
            (Status::Degraded, "No routes configured".to_owned())
        } else {
            (Status::Ok, format!("v{} loaded", table.version()))
        };

        Check {
            id: "routes",
            title: "Route table",
            status,
            summary,
            note: (invalid || stale).then(|| {
                "The last good snapshot is still serving; fix the rows and let the next refresh land"
                    .to_owned()
            }),
            facts: vec![
                fact("Compiled routes", format!("{}", table.len())),
                fact("Last refresh", format_age(self.state.routes.refresh_age())),
                fact("Version", format!("{}", table.version())),
            ],
        }
    }

    fn authentication_check(&self, metrics: &MetricsSnapshot) -> Check {
        let auth_failures = metrics.total(metric_names::AUTH_FAILURES_TOTAL);
        let admin_auth_failures = metrics.total(metric_names::ADMIN_AUTH_FAILURES_TOTAL);
        let admin_throttled = metrics.total(metric_names::ADMIN_RATE_LIMITED_TOTAL);

        let Some(oauth) = self.state.oauth.as_ref() else {
            return Check {
                id: "authentication",
                title: "Authentication",
                status: Status::Ok,
                summary: "API keys only".to_owned(),
                note: Some("OAuth is not configured on this replica.".to_owned()),
                facts: vec![
                    fact_count("Auth failures", auth_failures),
                    fact_count("Admin auth failures", admin_auth_failures),
                    fact_count("Admin throttled", admin_throttled),
                ],
            };
        };

        let ready = oauth.jwks_ready();
        let required = oauth.requires_jwks_for_readiness();
        let (status, summary) = if !ready && required {
            (Status::Critical, "No usable JWKS".to_owned())
        } else if !ready {
            (Status::Degraded, "JWKS not loaded".to_owned())
        } else {
            (Status::Ok, "JWKS ready".to_owned())
        };

        Check {
            id: "authentication",
            title: "Authentication",
            status,
            summary,
            note: (!ready).then(|| {
                "OAuth tokens fail closed until a key set is fetched; API-key traffic is unaffected"
                    .to_owned()
            }),
            facts: vec![
                fact(
                    "JWKS",
                    if ready {
                        "loaded".to_owned()
                    } else {
                        "missing".to_owned()
                    },
                ),
                fact(
                    "Key age",
                    metric_age(metrics.value(metric_names::OAUTH_JWKS_AGE_SECONDS)),
                ),
                fact(
                    "Required for readiness",
                    if required {
                        "yes".to_owned()
                    } else {
                        "no".to_owned()
                    },
                ),
                fact_flag(
                    "Refresh failures",
                    metrics.total(metric_names::OAUTH_JWKS_REFRESH_FAILURES_TOTAL),
                    Status::Degraded,
                ),
                fact_count("Auth failures", auth_failures),
                fact_count("Admin auth failures", admin_auth_failures),
                fact_count("Admin throttled", admin_throttled),
            ],
        }
    }

    fn upstreams_check(
        &self,
        metrics: &MetricsSnapshot,
        unhealthy: &[String],
        inventory: Option<&Inventory>,
    ) -> Check {
        let configured = inventory.map(|inventory| inventory.upstreams);
        let open = unhealthy.len() as i64;

        let (status, summary) = if open == 0 {
            (
                Status::Ok,
                configured.map_or_else(
                    || "No circuits open".to_owned(),
                    |count| format!("{count} configured"),
                ),
            )
        } else if configured.is_some_and(|count| open >= count) {
            (Status::Critical, format!("All {open} circuits open"))
        } else if let Some(configured) = configured {
            (
                Status::Degraded,
                format!("{open} of {configured} circuits open"),
            )
        } else {
            (Status::Degraded, format!("{open} circuit(s) open"))
        };

        Check {
            id: "upstreams",
            title: "Upstreams",
            status,
            summary,
            note: (open > 0).then(|| {
                "Open circuits answer 503 with Retry-After until a half-open probe succeeds"
                    .to_owned()
            }),
            facts: vec![
                fact(
                    "Open circuits",
                    if unhealthy.is_empty() {
                        "none".to_owned()
                    } else {
                        unhealthy.join(", ")
                    },
                ),
                fact_count(
                    "Upstream 5xx",
                    metrics.total_matching(
                        metric_names::UPSTREAM_REQUESTS_TOTAL,
                        "status",
                        |status| status.starts_with('5'),
                    ),
                ),
                fact_count(
                    "Retries",
                    metrics.total(metric_names::UPSTREAM_RETRIES_TOTAL),
                ),
                fact_count(
                    "Saturated",
                    metrics.total(metric_names::UPSTREAM_SATURATED_TOTAL),
                ),
                fact_flag(
                    "Token exchange failures",
                    metrics.total(metric_names::UPSTREAM_AUTH_FAILURES_TOTAL),
                    Status::Degraded,
                ),
            ],
        }
    }

    /// Admission is durable; the outcome row is best-effort. Compare the two
    /// over a short window and cache it so the five-second dashboard poll does
    /// not become a five-second database query.
    async fn outcome_completeness(&self) -> Option<OutcomeCompleteness> {
        if !self.audit_enabled {
            return None;
        }

        {
            let cache = self
                .outcomes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((at, report)) = cache.as_ref()
                && at.elapsed() < OUTCOME_TTL
            {
                return Some(report.clone());
            }
        }

        match self
            .service
            .outcome_completeness(None, OUTCOME_WINDOW, OUTCOME_SETTLE)
            .await
        {
            Ok(report) => {
                let mut cache = self
                    .outcomes
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *cache = Some((Instant::now(), report.clone()));
                Some(report)
            }
            Err(error) => {
                tracing::warn!(%error, "outcome completeness query failed");
                None
            }
        }
    }

    fn governance_check(
        metrics: &MetricsSnapshot,
        outcomes: Option<&OutcomeCompleteness>,
        audit_enabled: bool,
        admission_gaps: usize,
    ) -> Check {
        let chain_breaks = metrics.total(metric_names::LEDGER_CHAIN_BREAKS_TOTAL);
        let ledger_write_failures = metrics.total(metric_names::LEDGER_WRITE_FAILURES_TOTAL);
        // Backpressure is a loss-budget event, not a stopped writer. The two
        // reasons have different alerts (ADR 0021), so the dashboard must not
        // collapse them into one verdict.
        let audit_dropped_full =
            metrics.total_matching(metric_names::DATA_AUDIT_DROPPED_TOTAL, "reason", |reason| {
                reason == "full"
            });
        let audit_dropped_closed =
            metrics.total_matching(metric_names::DATA_AUDIT_DROPPED_TOTAL, "reason", |reason| {
                reason == "closed"
            });
        let audit_write_failures = metrics.total(metric_names::DATA_AUDIT_WRITE_FAILURES_TOTAL);
        let admin_audit_write_failures =
            metrics.total(metric_names::ADMIN_AUDIT_WRITE_FAILURES_TOTAL);
        let outbox_pending = metrics
            .value(metric_names::AUDIT_OUTBOX_PENDING)
            .unwrap_or(0.0);
        let outbox_dead_lettered = metrics
            .value(metric_names::AUDIT_OUTBOX_DEAD_LETTERED)
            .unwrap_or(0.0);

        let critical = chain_breaks > 0.0
            || ledger_write_failures > 0.0
            || audit_dropped_closed > 0.0
            || outbox_dead_lettered > 0.0;
        let mut degraded = outbox_pending > 100.0
            || admin_audit_write_failures > 0.0
            || audit_write_failures > 0.0
            || audit_dropped_full > 0.0;

        let mut outcome_facts = Vec::new();
        if audit_enabled {
            match outcomes {
                Some(report) => {
                    degraded |= !report.is_complete();
                    outcome_facts.push(fact(
                        "Settled requests",
                        report.settled_requests.to_string(),
                    ));
                    outcome_facts.push(fact("Known outcomes", report.known_outcomes.to_string()));
                    outcome_facts.push(Fact {
                        label: "Unknown outcomes",
                        value: report.unknown_outcomes.to_string(),
                        tone: (report.unknown_outcomes > 0).then_some(Status::Degraded),
                    });
                    outcome_facts.push(fact(
                        "Pending outcomes",
                        report.pending_requests.to_string(),
                    ));
                    outcome_facts.push(Fact {
                        label: "Unjoinable calls",
                        value: report.unjoinable_calls.to_string(),
                        tone: (report.unjoinable_calls > 0).then_some(Status::Degraded),
                    });
                }
                None => {
                    degraded = true;
                    outcome_facts.push(fact("Outcome completeness", "unavailable".to_owned()));
                }
            }
        } else {
            outcome_facts.push(fact("Outcome completeness", "audit disabled".to_owned()));
        }

        let (status, summary) = if critical {
            (
                Status::Critical,
                "Audit or ledger integrity failure".to_owned(),
            )
        } else if degraded {
            (Status::Degraded, "Audit is behind".to_owned())
        } else {
            (Status::Ok, "Audit and ledger intact".to_owned())
        };

        let mut facts = vec![
            fact_flag("Ledger chain breaks", chain_breaks, Status::Critical),
            fact_flag(
                "Ledger write failures",
                ledger_write_failures,
                Status::Critical,
            ),
            fact_flag("Audit queue drops", audit_dropped_full, Status::Degraded),
            fact_flag(
                "Audit writer stopped",
                audit_dropped_closed,
                Status::Critical,
            ),
            fact_flag(
                "Audit write failures",
                audit_write_failures,
                Status::Degraded,
            ),
            fact_flag(
                "Admin audit write failures",
                admin_audit_write_failures,
                Status::Degraded,
            ),
            Fact {
                label: "Outbox pending",
                value: format!("{outbox_pending:.0}"),
                tone: (outbox_pending > 100.0).then_some(Status::Degraded),
            },
            fact_flag(
                "Outbox dead-lettered",
                outbox_dead_lettered,
                Status::Critical,
            ),
        ];
        facts.extend(outcome_facts);
        facts.push(Fact {
            label: "Admission optional routes",
            value: admission_gaps.to_string(),
            tone: (admission_gaps > 0).then_some(Status::Degraded),
        });

        Check {
            id: "governance",
            title: "Audit and ledger",
            status,
            summary,
            note: Some(
                "Counters marked \"since start\" reset when this replica restarts. Outcome \
                 completeness uses the last hour and excludes requests younger than the settle \
                 window."
                    .to_owned(),
            ),
            facts,
        }
    }

    fn runtime_check(&self, health: Option<&RuntimeHealth>) -> Check {
        let Some(probe) = self.runtime.as_ref() else {
            return Check {
                id: "runtime",
                title: "Runtime",
                status: Status::Disabled,
                summary: "Not configured".to_owned(),
                note: Some(
                    "Set RUNTIME_OPS_URL to include the runtime's operations listener in this view"
                        .to_owned(),
                ),
                facts: vec![fact("Endpoint", "unset".to_owned())],
            };
        };

        let Some(health) = health else {
            return Check {
                id: "runtime",
                title: "Runtime",
                status: Status::Critical,
                summary: "No health result".to_owned(),
                note: None,
                facts: vec![fact("Endpoint", probe.endpoint().to_owned())],
            };
        };

        let (status, summary) = runtime_status(health);
        let mut facts = vec![
            fact("Endpoint", probe.endpoint().to_owned()),
            fact(
                "Ready probe",
                match health.ready {
                    Some(true) => "ready".to_owned(),
                    Some(false) => health
                        .ready_failure
                        .clone()
                        .unwrap_or_else(|| "not ready".to_owned()),
                    None => "no response".to_owned(),
                },
            ),
        ];

        if health.metrics_available {
            facts.push(fact(
                "Queue",
                format!(
                    "{:.0} queued · {:.0} running · {:.0} awaiting",
                    health.queued_jobs, health.running_jobs, health.awaiting_approval_jobs
                ),
            ));
            facts.push(fact(
                "Approvals",
                format!(
                    "{:.0} pending · {:.0} expiring <1h",
                    health.pending_approvals.unwrap_or(0.0),
                    health.expiring_approvals.unwrap_or(0.0)
                ),
            ));
            facts.push(fact_age("Worker heartbeat", health.heartbeat_age_seconds));
            facts.push(fact_flag(
                "Saturated tenants",
                health.saturated_tenants.unwrap_or(0.0),
                Status::Degraded,
            ));
            facts.push(fact_flag(
                "Retrying jobs",
                health.retryable_jobs.unwrap_or(0.0),
                Status::Degraded,
            ));
            facts.push(fact_age("Oldest queued", health.oldest_queued_seconds));
            facts.push(fact_age("Oldest runnable", health.oldest_runnable_seconds));
            facts.push(fact_count(
                "Failed jobs (since start)",
                health.jobs_failed_total.unwrap_or(0.0),
            ));
            facts.push(fact_flag(
                "Store errors (since start)",
                health.store_errors_total.unwrap_or(0.0),
                Status::Degraded,
            ));
            facts.push(fact_flag(
                "Leases lost (since start)",
                health.leases_lost_total.unwrap_or(0.0),
                Status::Degraded,
            ));
            facts.push(fact_age("JWKS age", health.jwks_age_seconds));
        } else {
            facts.push(fact("Metrics", "unavailable".to_owned()));
        }

        Check {
            id: "runtime",
            title: "Runtime",
            status,
            summary,
            note: (status != Status::Ok).then(|| {
                "The runtime keeps its own dashboard; this card only reports whether it can work"
                    .to_owned()
            }),
            facts,
        }
    }
}

impl AdminService {
    /// One round trip for the dashboard's inventory strip. The counts are
    /// global, unlike the per-replica readiness and traffic figures.
    pub(crate) async fn inventory(&self) -> Result<Inventory, AdminError> {
        let row = sqlx::query(
            r#"
            SELECT
                (SELECT count(*) FROM tenants) AS tenants,
                (SELECT count(*) FROM clients) AS clients,
                (SELECT count(*) FROM routes WHERE enabled) AS enabled_routes,
                (SELECT count(*) FROM upstreams) AS upstreams
            "#,
        )
        .fetch_one(&self.pool)
        .await
        .map_err(AdminError::Store)?;

        // The credential table has one owner (ADR 0006); the count comes from
        // the store, not from a second SQL statement in the control plane.
        let active_keys = self
            .store
            .count_active()
            .await
            .map_err(|_| AdminError::Unavailable)?;

        Ok(Inventory {
            tenants: row
                .try_get("tenants")
                .map_err(AdminError::Store)?,
            clients: row
                .try_get("clients")
                .map_err(AdminError::Store)?,
            active_keys,
            enabled_routes: row
                .try_get("enabled_routes")
                .map_err(AdminError::Store)?,
            upstreams: row
                .try_get("upstreams")
                .map_err(AdminError::Store)?,
        })
    }
}

fn traffic_view(metrics: &MetricsSnapshot) -> Traffic {
    let bucket = format!("{}_bucket", metric_names::REQUEST_DURATION_SECONDS);

    Traffic {
        requests_total: metrics.total(metric_names::REQUESTS_TOTAL),
        server_errors_total: metrics.total_matching(
            metric_names::REQUESTS_TOTAL,
            "status",
            |status| status.starts_with('5'),
        ),
        client_errors_total: metrics.total_matching(
            metric_names::REQUESTS_TOTAL,
            "status",
            |status| status.starts_with('4'),
        ),
        rate_limited_total: metrics.total_matching(
            metric_names::REQUESTS_TOTAL,
            "status",
            |status| status == "429",
        ),
        auth_failures_total: metrics.total(metric_names::AUTH_FAILURES_TOTAL),
        retries_total: metrics.total(metric_names::UPSTREAM_RETRIES_TOTAL),
        upstream_failures_total: metrics.total_matching(
            metric_names::UPSTREAM_REQUESTS_TOTAL,
            "status",
            |status| status.starts_with('5'),
        ),
        latency_ms: Latency {
            p50: quantile_ms(metrics, &bucket, 0.50),
            p95: quantile_ms(metrics, &bucket, 0.95),
            p99: quantile_ms(metrics, &bucket, 0.99),
        },
        window: None,
    }
}

fn quantile_ms(metrics: &MetricsSnapshot, bucket: &str, quantile: f64) -> Option<f64> {
    metrics
        .quantile(bucket, quantile)
        .map(|(seconds, _count)| seconds * 1_000.0)
}

fn traffic_check(traffic: &Traffic) -> Check {
    let (requests, server_errors, scope) = match traffic.window.as_ref() {
        Some(window) => (
            window.requests,
            window.server_errors,
            format!("last {}", format_window(window.seconds)),
        ),
        None => (
            traffic.requests_total,
            traffic.server_errors_total,
            "since start".to_owned(),
        ),
    };

    let ratio = if requests > 0.0 {
        server_errors / requests
    } else {
        0.0
    };

    let describe = |ratio: f64| match traffic.window.as_ref() {
        Some(window) => format!(
            "{:.2}% 5xx over the last {} ({:.0} requests)",
            ratio * 100.0,
            format_window(window.seconds),
            requests
        ),
        None => format!(
            "{:.2}% 5xx across {:.0} requests since start",
            ratio * 100.0,
            requests
        ),
    };

    let (status, summary) = if requests == 0.0 {
        (
            Status::Ok,
            match traffic.window.as_ref() {
                Some(window) => {
                    format!("No requests in the last {}", format_window(window.seconds))
                }
                None => "No requests yet".to_owned(),
            },
        )
    } else if ratio > 0.05 && requests >= 100.0 {
        (Status::Critical, describe(ratio))
    } else if ratio > 0.01 && requests >= 100.0 {
        (Status::Degraded, describe(ratio))
    } else {
        (Status::Ok, describe(ratio))
    };

    let mut facts = vec![
        fact_count("Requests", requests),
        fact("Scope", scope),
        fact(
            "Client errors",
            format!("{:.0}", traffic.client_errors_total),
        ),
        fact("Rate limited", format!("{:.0}", traffic.rate_limited_total)),
        fact_count("Auth failures", traffic.auth_failures_total),
    ];

    if traffic.requests_total > 0.0 {
        facts.push(fact("Latency p50", metric_ms(traffic.latency_ms.p50)));
        facts.push(fact("Latency p95", metric_ms(traffic.latency_ms.p95)));
        facts.push(fact("Latency p99", metric_ms(traffic.latency_ms.p99)));
    } else {
        // Three "unknown" rows are noise when the histogram has no samples.
        facts.push(fact("Latency", "no samples yet".to_owned()));
    }

    facts.push(fact_count("Upstream retries", traffic.retries_total));

    Check {
        id: "traffic",
        title: "Traffic",
        status,
        summary,
        note: Some(
            "The summary is a five-minute rolling window sampled every 15 seconds; detail counters are since start. Alerts use Prometheus rollups."
                .to_owned(),
        ),
        facts,
    }
}

fn format_window(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds / 60)
    } else {
        format!("{}h", seconds / 3_600)
    }
}

fn runtime_status(health: &RuntimeHealth) -> (Status, String) {
    if !health.reachable {
        return (Status::Critical, "Unreachable".to_owned());
    }

    if health.ready == Some(false) {
        return (
            Status::Critical,
            health
                .ready_failure
                .clone()
                .unwrap_or_else(|| "Not ready".to_owned()),
        );
    }

    if health.ready.is_none() {
        return (Status::Degraded, "Ready probe failed".to_owned());
    }

    if !health.metrics_available {
        return (Status::Degraded, "Ready, metrics unavailable".to_owned());
    }

    if health.reported_ready == Some(false) {
        return (
            Status::Degraded,
            "Ready probe and metric disagree".to_owned(),
        );
    }

    if health
        .oldest_queued_seconds
        .is_some_and(|seconds| seconds > 300.0)
    {
        return (Status::Degraded, "Queue is ageing".to_owned());
    }

    if health.saturated_tenants.unwrap_or(0.0) > 0.0 {
        return (
            Status::Degraded,
            "Tenants are at their active-job limit".to_owned(),
        );
    }

    if health.expiring_approvals.unwrap_or(0.0) > 0.0 {
        return (Status::Degraded, "Approvals are expiring".to_owned());
    }

    if health.store_errors_total.unwrap_or(0.0) > 0.0
        || health.leases_lost_total.unwrap_or(0.0) > 0.0
    {
        return (Status::Degraded, "Ready, with recorded failures".to_owned());
    }

    (Status::Ok, "Ready".to_owned())
}

fn summary_status(checks: &[Check]) -> OverallStatus {
    match checks
        .iter()
        .filter(|check| check.status != Status::Disabled)
        .map(|check| check.status)
        .max()
        .unwrap_or(Status::Ok)
    {
        Status::Critical => OverallStatus::Critical,
        Status::Degraded => OverallStatus::Degraded,
        Status::Ok | Status::Disabled => OverallStatus::Ok,
    }
}

fn summarize(checks: &[Check]) -> Summary {
    Summary {
        healthy: checks
            .iter()
            .filter(|check| check.status == Status::Ok)
            .count(),
        degraded: checks
            .iter()
            .filter(|check| check.status == Status::Degraded)
            .count(),
        critical: checks
            .iter()
            .filter(|check| check.status == Status::Critical)
            .count(),
        not_configured: checks
            .iter()
            .filter(|check| check.status == Status::Disabled)
            .count(),
    }
}

fn fact(label: &'static str, value: String) -> Fact {
    Fact {
        label,
        value,
        tone: None,
    }
}

fn fact_count(label: &'static str, value: f64) -> Fact {
    fact(label, format!("{value:.0}"))
}

/// A count that is only worth a colour when it is non-zero. Normal traffic
/// produces auth failures and retries; those are shown plainly, while an
/// integrity failure earns the warning.
fn fact_flag(label: &'static str, value: f64, tone: Status) -> Fact {
    Fact {
        label,
        value: format!("{value:.0}"),
        tone: (value > 0.0).then_some(tone),
    }
}

fn fact_age(label: &'static str, seconds: Option<f64>) -> Fact {
    fact(label, metric_age(seconds))
}

fn metric_age(seconds: Option<f64>) -> String {
    match seconds {
        Some(seconds) if seconds.is_finite() => {
            // Metrics are untrusted input. Clamp before `from_secs_f64`, which
            // panics on a value large enough to overflow `Duration`.
            let seconds = seconds.clamp(0.0, 315_360_000.0);
            format_age(Duration::from_secs_f64(seconds))
        }
        _ => "unknown".to_owned(),
    }
}

fn metric_ms(millis: Option<f64>) -> String {
    match millis {
        Some(millis) if millis.is_finite() => format!("{millis:.1} ms"),
        _ => "unknown".to_owned(),
    }
}

fn format_age(age: Duration) -> String {
    let seconds = age.as_secs();

    if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3_600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3_600)
    } else {
        format!("{}d ago", seconds / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dashboard's wire types are generated from these Rust definitions.
    /// The normal test path compares a temporary export with the checked-in
    /// tree; `just js-types` runs the ignored writer.
    #[test]
    fn exported_typescript_bindings_are_current() {
        let directory =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web/src/generated/health");

        crate::admin::ts_bindings::assert_current(&directory, |config| {
            crate::admin::ts_bindings::export_all::<Snapshot>(config)
        });
    }

    #[test]
    fn audit_backpressure_degrades_but_a_stopped_writer_is_critical() {
        let full = MetricsSnapshot::parse(
            "gateway_data_audit_dropped_total{reason=\"full\"} 4\n\
             gateway_data_audit_events_total 996\n",
        );
        let check = SystemHealth::governance_check(&full, None, false, 0);
        assert_eq!(check.status, Status::Degraded, "{}", check.summary);

        let write_failures = MetricsSnapshot::parse(
            "gateway_data_audit_write_failures_total 2\n\
             gateway_data_audit_events_total 998\n",
        );
        let check = SystemHealth::governance_check(&write_failures, None, false, 0);
        assert_eq!(check.status, Status::Degraded, "{}", check.summary);

        let closed = MetricsSnapshot::parse(
            "gateway_data_audit_dropped_total{reason=\"closed\"} 1\n\
             gateway_data_audit_events_total 999\n",
        );
        let check = SystemHealth::governance_check(&closed, None, false, 0);
        assert_eq!(check.status, Status::Critical, "{}", check.summary);
    }

    #[test]
    fn unknown_outcomes_degrade_the_governance_card() {
        let report = OutcomeCompleteness {
            since: String::new(),
            until: String::new(),
            window_seconds: 3_600,
            settle_seconds: 300,
            settled_requests: 100,
            pending_requests: 2,
            known_outcomes: 99,
            unknown_outcomes: 1,
            unjoinable_calls: 0,
        };

        let check =
            SystemHealth::governance_check(&MetricsSnapshot::parse(""), Some(&report), true, 0);
        assert_eq!(check.status, Status::Degraded, "{}", check.summary);
        assert!(check.facts.iter().any(|fact| {
            fact.label == "Unknown outcomes"
                && fact.value == "1"
                && fact.tone == Some(Status::Degraded)
        }));

        let complete = OutcomeCompleteness {
            settled_requests: 100,
            pending_requests: 0,
            known_outcomes: 100,
            unknown_outcomes: 0,
            ..report
        };
        let check =
            SystemHealth::governance_check(&MetricsSnapshot::parse(""), Some(&complete), true, 2);
        assert_eq!(check.status, Status::Ok, "{}", check.summary);
        assert!(check.facts.iter().any(|fact| {
            fact.label == "Admission optional routes"
                && fact.value == "2"
                && fact.tone == Some(Status::Degraded)
        }));
    }

    #[test]
    #[ignore = "regenerates the checked-in TypeScript bindings"]
    fn write_typescript_bindings() {
        let directory =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web/src/generated/health");

        crate::admin::ts_bindings::write(&directory, |config| {
            crate::admin::ts_bindings::export_all::<Snapshot>(config)
        });
    }

    fn check(id: &'static str, status: Status) -> Check {
        Check {
            id,
            title: id,
            status,
            summary: String::new(),
            note: None,
            facts: Vec::new(),
        }
    }

    #[test]
    fn overall_status_is_the_worst_enabled_check() {
        assert_eq!(
            summary_status(&[check("a", Status::Ok), check("b", Status::Degraded)]),
            OverallStatus::Degraded
        );
        assert_eq!(
            summary_status(&[check("a", Status::Degraded), check("b", Status::Critical)]),
            OverallStatus::Critical
        );
        assert_eq!(
            summary_status(&[check("a", Status::Disabled), check("b", Status::Ok)]),
            OverallStatus::Ok
        );
        assert_eq!(summary_status(&[]), OverallStatus::Ok);
    }

    #[test]
    fn disabled_checks_are_counted_separately() {
        let summary = summarize(&[
            check("a", Status::Ok),
            check("b", Status::Degraded),
            check("c", Status::Disabled),
        ]);

        assert_eq!(summary.healthy, 1);
        assert_eq!(summary.degraded, 1);
        assert_eq!(summary.critical, 0);
        assert_eq!(summary.not_configured, 1);
    }

    fn traffic(requests: f64, errors: f64) -> Traffic {
        Traffic {
            requests_total: requests,
            server_errors_total: errors,
            ..Traffic::default()
        }
    }

    fn buckets(p99: f64) -> Vec<(f64, f64)> {
        vec![(p99 / 2.0, 50.0), (p99, 90.0), (f64::INFINITY, 100.0)]
    }

    fn doubled_buckets(p99: f64) -> Vec<(f64, f64)> {
        vec![(p99 / 2.0, 100.0), (p99, 190.0), (f64::INFINITY, 200.0)]
    }

    #[test]
    fn the_traffic_window_uses_counter_and_histogram_deltas() {
        let base = Instant::now();
        let mut tracker = TrafficTracker::default();

        assert!(
            tracker
                .observe(base, &traffic(100.0, 1.0), buckets(0.01))
                .is_none(),
            "one sample cannot describe a window"
        );

        let window = tracker
            .observe(
                base + Duration::from_secs(60),
                &traffic(200.0, 11.0),
                doubled_buckets(0.05),
            )
            .expect("window");

        assert_eq!(window.seconds, 60);
        assert_eq!(window.requests, 100.0);
        assert_eq!(window.server_errors, 10.0);
        assert!(
            window
                .p99_ms
                .is_some_and(|p99| p99 > 0.0)
        );
    }

    #[test]
    fn the_traffic_window_drops_samples_older_than_five_minutes() {
        let base = Instant::now();
        let mut tracker = TrafficTracker::default();

        tracker.observe(base, &traffic(100.0, 0.0), buckets(0.01));
        tracker.observe(
            base + Duration::from_secs(60),
            &traffic(200.0, 0.0),
            buckets(0.01),
        );

        assert!(
            tracker
                .observe(
                    base + Duration::from_secs(400),
                    &traffic(300.0, 0.0),
                    buckets(0.01),
                )
                .is_none(),
            "the old samples are outside the window"
        );
    }

    #[test]
    fn the_window_drives_the_traffic_verdict_not_the_lifetime_counter() {
        let lifetime_healthy = Traffic {
            requests_total: 1_000.0,
            server_errors_total: 5.0,
            window: Some(TrafficWindow {
                seconds: 300,
                requests: 100.0,
                server_errors: 3.0,
                p99_ms: Some(1.0),
                series: Vec::new(),
            }),
            ..Traffic::default()
        };

        let check = traffic_check(&lifetime_healthy);
        assert_eq!(check.status, Status::Degraded);
        assert!(check.summary.contains("last 5m"), "{}", check.summary);
    }

    #[test]
    fn traffic_is_healthy_until_the_error_ratio_is_meaningful() {
        let mut traffic = Traffic {
            requests_total: 1_000.0,
            server_errors_total: 5.0,
            ..Traffic::default()
        };

        assert_eq!(traffic_check(&traffic).status, Status::Ok);

        traffic.server_errors_total = 20.0;
        assert_eq!(traffic_check(&traffic).status, Status::Degraded);

        traffic.server_errors_total = 60.0;
        assert_eq!(traffic_check(&traffic).status, Status::Critical);

        let quiet = Traffic::default();
        assert_eq!(traffic_check(&quiet).status, Status::Ok);
    }

    #[test]
    fn runtime_failures_are_visible_in_the_card() {
        let healthy = RuntimeHealth {
            reachable: true,
            ready: Some(true),
            ready_failure: None,
            metrics_available: true,
            reported_ready: Some(true),
            oldest_queued_seconds: Some(1.0),
            oldest_runnable_seconds: Some(1.0),
            jobs_failed_total: Some(3.0),
            store_errors_total: Some(0.0),
            leases_lost_total: Some(0.0),
            jwks_age_seconds: Some(10.0),
            queued_jobs: 0.0,
            running_jobs: 0.0,
            awaiting_approval_jobs: 0.0,
            retryable_jobs: Some(0.0),
            saturated_tenants: Some(0.0),
            pending_approvals: Some(0.0),
            expiring_approvals: Some(0.0),
            heartbeat_age_seconds: Some(1.0),
        };
        assert_eq!(runtime_status(&healthy).0, Status::Ok);

        let unreachable = RuntimeHealth {
            reachable: false,
            ready: None,
            ready_failure: None,
            metrics_available: false,
            reported_ready: None,
            oldest_queued_seconds: None,
            oldest_runnable_seconds: None,
            jobs_failed_total: None,
            store_errors_total: None,
            leases_lost_total: None,
            jwks_age_seconds: None,
            queued_jobs: 0.0,
            running_jobs: 0.0,
            awaiting_approval_jobs: 0.0,
            retryable_jobs: None,
            saturated_tenants: None,
            pending_approvals: None,
            expiring_approvals: None,
            heartbeat_age_seconds: None,
        };
        assert_eq!(runtime_status(&unreachable).0, Status::Critical);

        let saturated = RuntimeHealth {
            saturated_tenants: Some(2.0),
            ..healthy.clone()
        };
        assert_eq!(runtime_status(&saturated).0, Status::Degraded);
        assert!(
            runtime_status(&saturated)
                .1
                .contains("active-job limit")
        );

        let expiring = RuntimeHealth {
            expiring_approvals: Some(1.0),
            ..healthy.clone()
        };
        assert_eq!(runtime_status(&expiring).0, Status::Degraded);
        assert!(
            runtime_status(&expiring)
                .1
                .contains("expiring")
        );

        let ageing = RuntimeHealth {
            oldest_queued_seconds: Some(600.0),
            ..healthy
        };
        assert_eq!(runtime_status(&ageing).0, Status::Degraded);
    }

    #[test]
    fn ages_are_human_readable() {
        assert_eq!(format_age(Duration::from_secs(3)), "3s ago");
        assert_eq!(format_age(Duration::from_secs(90)), "1m ago");
        assert_eq!(format_age(Duration::from_secs(7_200)), "2h ago");
    }

    #[test]
    fn the_completeness_gauges_publish_the_ratio() {
        let report = OutcomeCompleteness {
            since: "2026-01-01T00:00:00Z".to_owned(),
            until: "2026-01-01T01:00:00Z".to_owned(),
            window_seconds: 3_600,
            settle_seconds: 300,
            settled_requests: 100,
            pending_requests: 5,
            known_outcomes: 98,
            unknown_outcomes: 2,
            unjoinable_calls: 3,
        };

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        ::metrics::with_local_recorder(&recorder, || {
            publish_outcome_metrics(true, Some(&report));
        });
        let rendered = handle.render();

        assert!(rendered.contains(&format!(
            "{} {:.2}",
            metric_names::LEDGER_OUTCOME_UNKNOWN_RATIO,
            report.unknown_ratio()
        )));
        assert!(rendered.contains(&format!("{} 100", metric_names::LEDGER_OUTCOME_SETTLED)));
        assert!(rendered.contains(&format!("{} 2", metric_names::LEDGER_OUTCOME_UNKNOWN)));
        assert!(rendered.contains(&format!("{} 3", metric_names::LEDGER_OUTCOME_UNJOINABLE)));
        assert!(rendered.contains(&format!("{} 1", metric_names::DATA_AUDIT_ENABLED)));
    }

    #[test]
    fn disabling_audit_removes_the_completeness_series() {
        let report = OutcomeCompleteness {
            since: "2026-01-01T00:00:00Z".to_owned(),
            until: "2026-01-01T01:00:00Z".to_owned(),
            window_seconds: 3_600,
            settle_seconds: 300,
            settled_requests: 100,
            pending_requests: 0,
            known_outcomes: 0,
            unknown_outcomes: 100,
            unjoinable_calls: 0,
        };

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        ::metrics::with_local_recorder(&recorder, || {
            publish_outcome_metrics(false, Some(&report));
        });
        let rendered = handle.render();

        assert!(
            !rendered.contains(metric_names::LEDGER_OUTCOME_UNKNOWN_RATIO),
            "an opted-out deployment must not page on a report it does not take"
        );
        assert!(rendered.contains(&format!("{} 0", metric_names::DATA_AUDIT_ENABLED)));
    }
}
