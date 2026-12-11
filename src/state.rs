use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use metrics_exporter_prometheus::PrometheusHandle;
use sqlx::PgPool;

use crate::auth::{KeyVerifier, store::ApiKeyStore};
use crate::limits::{BreakerRegistry, RateLimits};
use crate::net::TrustedProxies;
use crate::retry::RetryPolicy;
use crate::routing::RouteTableHandle;

/// Readiness as "can this process still serve?", not "are its dependencies
/// happy?". Caches the ping so an unauthenticated probe cannot become a
/// database amplifier, and tolerates a failed ping while credentials are still
/// servable from cache: pulling every replica out of rotation the instant
/// Postgres blips turns a dependency hiccup into an outage.
/// Upper bound on one readiness ping. Below the usual probe timeout, so a
/// hung connection is a failed probe rather than a hung probe.
const PING_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) struct Readiness {
    state: tokio::sync::Mutex<ReadyState>,
    /// One probe at a time. A second `/ready` returns the last known value
    /// immediately instead of queueing behind a hung database ping.
    probing: tokio::sync::Mutex<()>,
    ttl: Duration,
    /// How long a failed ping is tolerated, normally the credential cache TTL.
    grace: Duration,
}

struct ReadyState {
    checked: Option<(Instant, bool)>,
    last_ok: Option<Instant>,
}

impl Readiness {
    pub(crate) fn new(ttl: Duration, grace: Duration) -> Self {
        Self {
            state: tokio::sync::Mutex::new(ReadyState {
                checked: None,
                last_ok: None,
            }),
            probing: tokio::sync::Mutex::new(()),
            ttl,
            grace,
        }
    }

    pub(crate) async fn check(&self, pool: &sqlx::PgPool) -> Result<(), ReadinessFailure> {
        let cached = {
            let state = self.state.lock().await;
            state.checked
        };

        if let Some((at, ready)) = cached
            && at.elapsed() < self.ttl
        {
            return readiness(ready);
        }

        // A probe is already in flight. Answer from the last known value rather
        // than piling every concurrent health check onto the same mutex.
        let Ok(_probe) = self.probing.try_lock() else {
            return cached
                .map(|(_, ready)| readiness(ready))
                .unwrap_or(Err(ReadinessFailure::Cached));
        };

        // Another probe may have completed between the check and the lock.
        let cached = {
            let state = self.state.lock().await;
            state.checked
        };

        if let Some((at, ready)) = cached
            && at.elapsed() < self.ttl
        {
            return readiness(ready);
        }

        let now = Instant::now();

        // Bounded: a blackholed database must not hold the probe open. The
        // readiness cache would otherwise turn one hung connection into a
        // failed liveness check.
        let probe = tokio::time::timeout(PING_TIMEOUT, crate::db::ping(pool)).await;
        let healthy = probe
            .as_ref()
            .is_ok_and(|result| result.is_ok());

        let mut state = self.state.lock().await;

        if healthy {
            state.last_ok = Some(now);
        }

        let ready = decide(healthy, state.last_ok, now, self.grace);
        state.checked = Some((now, ready));

        if ready {
            Ok(())
        } else {
            Err(match probe {
                Err(_) => ReadinessFailure::Timeout,
                // `decide` returns true for a healthy probe, so this arm is
                // only reachable if that invariant changes.
                Ok(_) => ReadinessFailure::Unavailable,
            })
        }
    }
}

fn readiness(ready: bool) -> Result<(), ReadinessFailure> {
    if ready {
        Ok(())
    } else {
        Err(ReadinessFailure::Cached)
    }
}

/// Why `/ready` answers 503. The caller logs it so a pool exhaustion, a TLS
/// refusal and a hung connection are distinguishable.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ReadinessFailure {
    Timeout,
    Unavailable,
    /// The answer came from the short-lived probe cache; the original cause is
    /// no longer known.
    Cached,
}

/// The database probe on its own, separated from the route-table and JWKS
/// conditions that also make a replica unready. The admin dashboard shows this
/// independently so "Postgres is down" is distinguishable from "the route
/// table has not reloaded".
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DatabaseStatus {
    Ready,
    Timeout,
    Unavailable,
    /// A probe was already in flight and no cached answer existed.
    ProbeInFlight,
}

impl DatabaseStatus {
    pub(crate) fn is_ready(self) -> bool {
        matches!(self, Self::Ready)
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Timeout => "probe timed out",
            Self::Unavailable => "unreachable",
            Self::ProbeInFlight => "probe in flight",
        }
    }

    fn failure_reason(self) -> Option<&'static str> {
        match self {
            Self::Ready => None,
            Self::Timeout => Some("the database probe timed out"),
            Self::Unavailable => Some("the database probe did not succeed"),
            Self::ProbeInFlight => {
                Some("a database probe is in flight and no cached answer is available")
            }
        }
    }
}

/// The same decision `/ready` makes, with the evidence the admin dashboard
/// needs to explain it. Kept in one place so a new readiness condition cannot
/// be added to the probe and missed by the operator view.
#[derive(Clone, Debug)]
pub(crate) struct ReadinessStatus {
    pub(crate) ready: bool,
    pub(crate) reason: Option<String>,
    pub(crate) database: DatabaseStatus,
}

impl AppState {
    pub(crate) async fn readiness_status(&self) -> ReadinessStatus {
        let database = match self.readiness.check(&self.db).await {
            Ok(()) => DatabaseStatus::Ready,
            Err(ReadinessFailure::Timeout) => DatabaseStatus::Timeout,
            Err(ReadinessFailure::Unavailable) => DatabaseStatus::Unavailable,
            Err(ReadinessFailure::Cached) => DatabaseStatus::ProbeInFlight,
        };

        let reason = if self.routes.is_config_invalid() {
            Some("the route table was rejected by the compiler".to_owned())
        } else if self.routes.is_stale() {
            Some("the route table has not refreshed within its staleness window".to_owned())
        } else if let Some(oauth) = self.oauth.as_ref()
            && oauth.requires_jwks_for_readiness()
            && !oauth.jwks_ready()
        {
            Some("no OAuth signing keys are cached".to_owned())
        } else {
            database
                .failure_reason()
                .map(str::to_owned)
        };

        ReadinessStatus {
            ready: reason.is_none(),
            reason,
            database,
        }
    }
}

/// A failed check is tolerated while the last success is within the grace
/// window. A success is always ready; a failure with no recorded success is
/// not.
fn decide(healthy: bool, last_ok: Option<Instant>, now: Instant, grace: Duration) -> bool {
    if healthy {
        return true;
    }

    last_ok.is_some_and(|at| now.saturating_duration_since(at) < grace)
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) db: PgPool,
    /// Bound on the ledger's wait for a pooled connection. See ADR 0007.
    pub(crate) ledger_acquire_timeout: Duration,
    pub(crate) api_key_store: Arc<dyn ApiKeyStore>,
    pub(crate) verifier: Arc<KeyVerifier>,
    pub(crate) oauth: Option<Arc<crate::auth::oauth::OAuth>>,
    pub(crate) exchange: Option<Arc<crate::auth::exchange::TokenExchange>>,
    pub(crate) routes: RouteTableHandle,
    pub(crate) limits: Arc<RateLimits>,
    pub(crate) breakers: Arc<BreakerRegistry>,
    /// `None` disables the per-upstream concurrency bulkhead.
    pub(crate) bulkheads: Option<Arc<crate::limits::BulkheadRegistry>>,
    pub(crate) retry: Arc<RetryPolicy>,
    pub(crate) audit: Arc<dyn crate::audit::AuditSink>,
    /// Tool schemas learned from `tools/list`. `None` disables input
    /// validation, either because it is configured off or no TTL was set.
    pub(crate) mcp_schemas: Option<Arc<crate::mcp::schema::SchemaCache>>,
    /// Bound on a buffered `tools/list` body. See `McpConfig::filter_max_bytes`.
    pub(crate) mcp_filter_max_bytes: u64,
    pub(crate) default_request_timeout: Duration,
    pub(crate) max_request_timeout: Duration,
    pub(crate) max_response_bytes: u64,
    pub(crate) stream_idle_timeout: Duration,
    pub(crate) body_limit: usize,
    pub(crate) metrics_token: Option<crate::config::SecretString>,
    pub(crate) metrics: PrometheusHandle,
    pub(crate) readiness: Arc<Readiness>,
    pub(crate) trusted_proxies: Arc<TrustedProxies>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_tolerates_a_blip_within_the_cache_window() {
        let now = Instant::now();
        let grace = Duration::from_secs(30);

        assert!(decide(true, None, now, grace), "a healthy ping is ready");

        assert!(
            !decide(false, None, now, grace),
            "a failure with no recorded success is not ready"
        );

        assert!(
            decide(false, Some(now), now, grace),
            "a blip inside the grace window stays in rotation"
        );

        assert!(
            !decide(false, Some(now - Duration::from_secs(31)), now, grace),
            "past the grace window the cache is cold and the process cannot serve"
        );

        assert!(
            !decide(false, Some(now), now, Duration::ZERO),
            "zero grace means a failed ping is immediately not ready"
        );
    }
}
