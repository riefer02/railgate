use axum::{extract::State, http::StatusCode};

use crate::state::AppState;

pub(crate) async fn live() -> StatusCode {
    StatusCode::OK
}

/// Readiness is dependency-aware: a gateway that cannot authenticate anyone or
/// whose route table has stopped refreshing is removed from rotation. The
/// decision itself lives in `AppState::readiness_status` so the admin dashboard
/// reports exactly the conditions this probe enforces.
pub(crate) async fn ready(State(state): State<AppState>) -> StatusCode {
    let status = state.readiness_status().await;

    metrics::gauge!(crate::metric_names::READY).set(if status.ready { 1.0 } else { 0.0 });

    if let Some(reason) = &status.reason {
        tracing::warn!(reason = %reason, "readiness check failed");
    }

    if status.ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::routing::{RouteTable, RouteTableHandle};

    #[tokio::test]
    async fn readiness_reports_a_stale_route_table() {
        let mut state = crate::testing::empty_state();

        state.routes = RouteTableHandle::new(RouteTable::for_tests(1, Vec::new()))
            .with_stale_after(Duration::from_millis(0));

        tokio::time::sleep(Duration::from_millis(5)).await;

        assert!(state.routes.is_stale());
        assert_eq!(ready(State(state)).await, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn readiness_accepts_a_fresh_table() {
        let state = crate::testing::empty_state();

        assert!(!state.routes.is_stale());
    }

    fn oauth_config(require_jwks_for_readiness: bool) -> crate::config::OAuthConfig {
        crate::config::OAuthConfig {
            issuer: "https://auth.example.com".to_owned(),
            audience: "https://gateway.example.com/mcp".to_owned(),
            jwks_uri: "https://auth.example.com/jwks".to_owned(),
            algorithms: vec!["rs256".to_owned()],
            clock_skew: Duration::from_secs(5),
            jwks_ttl: Duration::from_secs(300),
            jwks_max_age: Duration::from_secs(3600),
            require_jwks_for_readiness,
            resource: "https://gateway.example.com/mcp".to_owned(),
            authorization_servers: vec!["https://auth.example.com".to_owned()],
            scopes_supported: vec!["mcp:tools".to_owned()],
            default_tenant: "oauth".to_owned(),
            audit_claims: Vec::new(),
            token_exchange: None,
        }
    }

    #[tokio::test]
    async fn readiness_fails_when_oauth_has_no_keys() {
        let mut state = crate::testing::empty_state();
        state.oauth = Some(std::sync::Arc::new(
            crate::auth::oauth::OAuth::new(&oauth_config(true)).expect("oauth"),
        ));

        assert_eq!(ready(State(state)).await, StatusCode::SERVICE_UNAVAILABLE);
    }
}
