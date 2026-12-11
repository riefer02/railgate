use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{FromRequest, FromRequestParts, Path, Query, Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};

use super::{
    Actor, AdminError, AdminScope, AdminService, Page, PageRequest, RouteSpec, health::SystemHealth,
};
use crate::auth::AccountStatus;
use crate::config::AdminToken;
use crate::error::AppError;
use crate::limits::{Decision, RateLimiter};
use crate::net::TrustedProxies;

#[derive(Clone)]
struct AdminState {
    service: Arc<AdminService>,
    system: Arc<SystemHealth>,
    accounts: Arc<Vec<AdminToken>>,
    timeout: std::time::Duration,
    trusted_proxies: Arc<TrustedProxies>,
    rate_limit: Option<Arc<RateLimiter>>,
    attribution_window_days: u32,
}

/// HTTP adapter over [`AdminService`]. Separate listener, bearer token, and
/// its own bind address; never mounted on the data plane.
pub(crate) fn router(
    service: Arc<AdminService>,
    system: Arc<SystemHealth>,
    accounts: Arc<Vec<AdminToken>>,
    timeout: std::time::Duration,
    trusted_proxies: Arc<TrustedProxies>,
    rate_limit_per_minute: u32,
    attribution_window_days: u32,
) -> Router {
    let state = AdminState {
        service,
        system,
        accounts,
        timeout,
        trusted_proxies,
        rate_limit: (rate_limit_per_minute > 0)
            .then(|| Arc::new(RateLimiter::new(rate_limit_per_minute))),
        attribution_window_days,
    };

    let protected = Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/system/health", get(system_health))
        .route("/v1/tenants", post(create_tenant).get(list_tenants))
        .route(
            "/v1/tenants/{id}",
            get(get_tenant)
                .patch(patch_tenant)
                .delete(delete_tenant),
        )
        .route("/v1/clients", post(create_client).get(list_clients))
        .route(
            "/v1/clients/{id}",
            get(get_client)
                .patch(patch_client)
                .delete(delete_client),
        )
        .route("/v1/keys", post(create_key).get(list_keys))
        .route("/v1/keys/{key_id}", delete(revoke_key))
        .route("/v1/keys/{key_id}/rotate", post(rotate_key))
        .route("/v1/upstreams", get(list_upstreams))
        .route(
            "/v1/upstreams/{id}",
            put(put_upstream).delete(delete_upstream),
        )
        .route("/v1/routes", get(list_routes))
        .route("/v1/routes/{id}", put(put_route).delete(delete_route))
        .route("/v1/audit", get(list_audit))
        .route("/v1/data-audit", get(list_data_audit))
        .route("/v1/runs/{run_id}/ledger", get(list_run_ledger))
        .route("/v1/ledger/outcomes", get(ledger_outcomes))
        .route("/v1/ledger/corrections", post(correct_ledger))
        .route("/v1/ledger/corrections/{id}", get(ledger_correction))
        .route("/v1/accounting/attribution", get(attribution))
        .route("/v1/quality/queue", get(quality_queue))
        .route("/v1/quality/review", post(quality_review))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            enforce_admin_deadline,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_admin,
        ));

    // The review shell is a static asset pair. It is its own router so that
    // "unauthenticated" is a named decision, not a consequence of where a
    // `.route(...)` line sits relative to `route_layer`.
    let public = Router::new()
        .route("/dashboard", get(dashboard_page))
        .route("/dashboard.js", get(dashboard_script))
        .route("/quality/review", get(quality_review_page))
        .route("/quality/review.js", get(quality_review_script));

    protected
        .merge(public)
        .layer(
            tower::ServiceBuilder::new()
                .layer(tower_http::request_id::SetRequestIdLayer::x_request_id(
                    tower_http::request_id::MakeRequestUuid,
                ))
                .layer(axum::middleware::from_fn(
                    crate::request_context::scope_request_id,
                ))
                .layer(tower_http::request_id::PropagateRequestIdLayer::x_request_id())
                .layer(
                    tower_http::trace::TraceLayer::new_for_http().make_span_with(
                        |request: &axum::http::Request<_>| {
                            // Query strings carry tenant and principal
                            // identifiers; the span records the path only,
                            // matching the data plane.
                            tracing::info_span!(
                                "admin_request",
                                method = %request.method(),
                                path = %request.uri().path(),
                            )
                        },
                    ),
                )
                // Control-plane payloads are tiny; this keeps a mistaken or
                // compromised operator from turning a JSON body into memory.
                .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024)),
        )
        .with_state(state)
}

async fn quality_review_page() -> impl IntoResponse {
    (
        [
            (
                "content-security-policy",
                "default-src 'none'; script-src 'self'; connect-src 'self'; style-src 'unsafe-inline'; frame-ancestors 'none'; form-action 'none'; base-uri 'none'",
            ),
            ("cache-control", "no-store"),
            ("x-content-type-options", "nosniff"),
        ],
        axum::response::Html(include_str!("http/review.html")),
    )
}

async fn quality_review_script() -> impl IntoResponse {
    (
        [
            ("content-type", "text/javascript; charset=utf-8"),
            ("x-content-type-options", "nosniff"),
        ],
        include_str!("http/review.js"),
    )
}

async fn dashboard_page() -> impl IntoResponse {
    (
        [
            (
                "content-security-policy",
                "default-src 'none'; script-src 'self'; connect-src 'self'; style-src 'unsafe-inline'; img-src data:; frame-ancestors 'none'; form-action 'none'; base-uri 'none'",
            ),
            ("cache-control", "no-store"),
            ("x-content-type-options", "nosniff"),
        ],
        axum::response::Html(include_str!("http/dashboard.html")),
    )
}

async fn dashboard_script() -> impl IntoResponse {
    (
        [
            ("content-type", "text/javascript; charset=utf-8"),
            ("cache-control", "no-store"),
            ("x-content-type-options", "nosniff"),
        ],
        include_str!("http/dashboard.js"),
    )
}

/// The dashboard data is a read model assembled from the same state `/ready`
/// and `/metrics` use. It is protected by `config:read`: it reveals topology
/// and traffic counters, but no credential or request content.
async fn system_health(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
) -> Result<impl IntoResponse, AppError> {
    actor.require(AdminScope::ConfigRead)?;

    Ok((
        [("cache-control", "no-store")],
        Json(state.system.collect().await),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QualityQueueQuery {
    tenant: String,
    day: String,
    limit: Option<u32>,
    offset: Option<u32>,
}

async fn quality_queue(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiQuery(query): ApiQuery<QualityQueueQuery>,
) -> Result<impl IntoResponse, AppError> {
    actor.require(AdminScope::QualityReview)?;

    if query.tenant.trim().is_empty() {
        return Err(AppError::bad_request("tenant must not be blank"));
    }

    if query.tenant.len() > 128 {
        return Err(AppError::bad_request("tenant must be at most 128 bytes"));
    }

    let limit = query.limit.unwrap_or(100);
    if !(1..=1_000).contains(&limit) {
        return Err(AppError::bad_request("limit must be between 1 and 1000"));
    }

    let offset = query.offset.unwrap_or(0);
    if offset > 100_000 {
        return Err(AppError::bad_request("offset must be at most 100000"));
    }

    let queue = state
        .service
        .quality_queue(&query.tenant, &query.day, limit, offset)
        .await?;
    Ok(([("cache-control", "no-store")], Json(queue)))
}

async fn quality_review(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiJson(decision): ApiJson<super::quality::ReviewDecision>,
) -> Result<Json<serde_json::Value>, AppError> {
    actor.require(AdminScope::QualityReview)?;
    Ok(Json(
        state
            .service
            .quality_review(&actor, decision, &actor.name)
            .await?,
    ))
}

async fn require_admin(
    State(state): State<AdminState>,
    mut request: Request,
    next: Next,
) -> Response {
    let source_ip = state
        .trusted_proxies
        .client_ip_of(&request)
        .map(|ip| ip.to_string());

    // A control-plane credential is long-lived; throttle the listener before
    // comparing tokens so a brute-force attempt is both slow and visible.
    if let Some(limiter) = &state.rate_limit
        && let Decision::Denied { retry_after } = limiter.check(
            source_ip
                .as_deref()
                .unwrap_or("unknown"),
        )
    {
        metrics::counter!(crate::metric_names::ADMIN_RATE_LIMITED_TOTAL).increment(1);
        return AppError::RateLimited {
            retry_after_secs: retry_after.as_secs().max(1),
            limit: limiter.limit(),
            reset_after_secs: retry_after.as_secs().max(1),
        }
        .into_response();
    }

    // Compare against every account so the number of configured tokens is not
    // observable through response timing.
    let mut matched: Option<&AdminToken> = None;

    for account in state.accounts.iter() {
        if crate::auth::bearer_matches(request.headers(), &account.token) {
            matched = Some(account);
        }
    }

    let Some(account) = matched else {
        metrics::counter!(crate::metric_names::ADMIN_AUTH_FAILURES_TOTAL).increment(1);
        tracing::warn!(
            source_ip = source_ip
                .as_deref()
                .unwrap_or("unknown"),
            "admin authentication failed"
        );

        return AppError::Unauthorized.into_response();
    };

    request
        .extensions_mut()
        .insert(Actor::new(account.name.clone(), account.scopes.clone()).with_source_ip(source_ip));

    next.run(request).await
}

/// JSON body extraction that fails with the gateway's envelope instead of
/// axum's plain-text rejection.
struct ApiJson<T>(T);

impl<T, S> FromRequest<S> for ApiJson<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(request, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(AppError::bad_request(format!(
                "invalid request body: {}",
                rejection.body_text()
            ))),
        }
    }
}

/// Query extraction with the same envelope contract.
struct ApiQuery<T>(T);

impl<T, S> FromRequestParts<S> for ApiQuery<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(value)) => Ok(Self(value)),
            Err(rejection) => Err(AppError::bad_request(format!(
                "invalid query string: {}",
                rejection.body_text()
            ))),
        }
    }
}

/// One control-plane request may not outlive `ADMIN_TIMEOUT_SECS`.
async fn enforce_admin_deadline(
    State(state): State<AdminState>,
    request: Request,
    next: Next,
) -> Response {
    match tokio::time::timeout(state.timeout, next.run(request)).await {
        Ok(response) => response,
        Err(_) => AppError::RequestTimeout.into_response(),
    }
}

async fn healthz() -> StatusCode {
    StatusCode::OK
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateTenant {
    id: String,
}

async fn create_tenant(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiJson(body): ApiJson<CreateTenant>,
) -> Result<StatusCode, AppError> {
    actor.require(AdminScope::TenantsWrite)?;

    state
        .service
        .create_tenant(&actor, &body.id)
        .await?;

    Ok(StatusCode::CREATED)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateClient {
    id: String,
    tenant_id: String,
}

async fn create_client(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiJson(body): ApiJson<CreateClient>,
) -> Result<StatusCode, AppError> {
    actor.require(AdminScope::TenantsWrite)?;

    state
        .service
        .create_client(&actor, &body.id, &body.tenant_id)
        .await?;

    Ok(StatusCode::CREATED)
}

#[derive(Serialize)]
struct TenantView {
    id: String,
    status: String,
}

#[derive(Serialize)]
struct ClientView {
    id: String,
    tenant_id: String,
    status: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListClientsQuery {
    tenant_id: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchStatus {
    status: String,
}

fn parse_status(raw: &str) -> Result<AccountStatus, AppError> {
    AccountStatus::parse(&raw.trim().to_ascii_lowercase())
        .ok_or_else(|| AppError::bad_request("status must be `active` or `suspended`"))
}

async fn list_tenants(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiQuery(query): ApiQuery<PageQuery>,
) -> Result<Json<ListResponse<TenantView>>, AppError> {
    actor.require(AdminScope::AccountsRead)?;

    let page = PageRequest::new(query.limit, query.cursor)?;
    let tenants = state.service.list_tenants(page).await?;

    Ok(Json(ListResponse::from_page(tenants, |tenant| {
        TenantView {
            id: tenant.id,
            status: tenant.status,
        }
    })))
}

async fn get_tenant(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Result<Json<TenantView>, AppError> {
    actor.require(AdminScope::AccountsRead)?;

    let tenant = state.service.get_tenant(&id).await?;

    Ok(Json(TenantView {
        id: tenant.id,
        status: tenant.status,
    }))
}

async fn patch_tenant(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<PatchStatus>,
) -> Result<Json<TenantView>, AppError> {
    actor.require(AdminScope::TenantsWrite)?;

    let status = parse_status(&body.status)?;
    let tenant = state
        .service
        .set_tenant_status(&actor, &id, status)
        .await?;

    Ok(Json(TenantView {
        id: tenant.id,
        status: tenant.status,
    }))
}

async fn list_clients(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiQuery(query): ApiQuery<ListClientsQuery>,
) -> Result<Json<ListResponse<ClientView>>, AppError> {
    actor.require(AdminScope::AccountsRead)?;

    let page = PageRequest::new(query.limit, query.cursor)?;
    let clients = state
        .service
        .list_clients(query.tenant_id.as_deref(), page)
        .await?;

    Ok(Json(ListResponse::from_page(clients, |client| {
        ClientView {
            id: client.id,
            tenant_id: client.tenant_id,
            status: client.status,
        }
    })))
}

async fn get_client(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Result<Json<ClientView>, AppError> {
    actor.require(AdminScope::AccountsRead)?;

    let client = state.service.get_client(&id).await?;

    Ok(Json(ClientView {
        id: client.id,
        tenant_id: client.tenant_id,
        status: client.status,
    }))
}

async fn patch_client(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<PatchStatus>,
) -> Result<Json<ClientView>, AppError> {
    actor.require(AdminScope::TenantsWrite)?;

    let status = parse_status(&body.status)?;
    let client = state
        .service
        .set_client_status(&actor, &id, status)
        .await?;

    Ok(Json(ClientView {
        id: client.id,
        tenant_id: client.tenant_id,
        status: client.status,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateKey {
    client_id: String,
    #[serde(default)]
    scopes: Vec<String>,
    expires_in_days: Option<i64>,
}

#[derive(Serialize)]
struct KeyView {
    key_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    scopes: Vec<String>,
    expires_at: Option<String>,
}

#[derive(Serialize)]
struct KeySummaryView {
    key_id: String,
    client_id: String,
    scopes: Vec<String>,
    created_at: String,
    expires_at: Option<String>,
    revoked_at: Option<String>,
}

async fn create_key(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiJson(body): ApiJson<CreateKey>,
) -> Result<(StatusCode, Json<KeyView>), AppError> {
    actor.require(AdminScope::KeysWrite)?;

    if body
        .expires_in_days
        .is_some_and(|days| !(1..=crate::admin::MAX_KEY_EXPIRY_DAYS).contains(&days))
    {
        return Err(AppError::bad_request(format!(
            "expires_in_days must be between 1 and {}",
            crate::admin::MAX_KEY_EXPIRY_DAYS
        )));
    }

    let expires_at = match body.expires_in_days {
        Some(days) => Some(
            OffsetDateTime::now_utc()
                .checked_add(Duration::days(days))
                .ok_or_else(|| AppError::bad_request("expiry is too far in the future"))?,
        ),
        None => None,
    };

    let issued = state
        .service
        .issue_key(&actor, &body.client_id, &body.scopes, expires_at)
        .await?;

    Ok((
        StatusCode::CREATED,
        Json(KeyView {
            key_id: issued.key_id,
            token: Some(issued.token),
            scopes: issued.scopes,
            expires_at: issued
                .expires_at
                .map(|value| value.to_string()),
        }),
    ))
}

async fn rotate_key(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    Path(key_id): Path<String>,
) -> Result<Json<KeyView>, AppError> {
    actor.require(AdminScope::KeysWrite)?;

    let issued = state
        .service
        .rotate_key(&actor, &key_id)
        .await?;

    Ok(Json(KeyView {
        key_id: issued.key_id,
        token: Some(issued.token),
        scopes: issued.scopes,
        expires_at: issued
            .expires_at
            .map(|value| value.to_string()),
    }))
}

async fn revoke_key(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    Path(key_id): Path<String>,
) -> Result<StatusCode, AppError> {
    actor.require(AdminScope::KeysWrite)?;

    state
        .service
        .revoke_key(&actor, &key_id)
        .await?;

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListKeysQuery {
    client_id: String,
    limit: Option<u32>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PageQuery {
    limit: Option<u32>,
    cursor: Option<String>,
}

/// Every listing is a page: the cursor for the next one rides in the body, so
/// a client cannot mistake a truncated list for a complete one.
#[derive(Serialize)]
struct ListResponse<T> {
    items: Vec<T>,
    next_cursor: Option<String>,
}

impl<T> ListResponse<T> {
    fn from_page<U>(page: Page<U>, view: impl FnMut(U) -> T) -> Self {
        Self {
            items: page
                .items
                .into_iter()
                .map(view)
                .collect(),
            next_cursor: page.next_cursor,
        }
    }
}

async fn list_keys(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiQuery(query): ApiQuery<ListKeysQuery>,
) -> Result<Json<ListResponse<KeySummaryView>>, AppError> {
    actor.require(AdminScope::KeysRead)?;

    let page = PageRequest::new(query.limit, query.cursor)?;
    let keys = state
        .service
        .list_keys(&query.client_id, page)
        .await?;

    Ok(Json(ListResponse::from_page(keys, |key| KeySummaryView {
        key_id: key.key_id,
        client_id: key.client_id,
        scopes: key.scopes,
        created_at: key.created_at.to_string(),
        expires_at: key
            .expires_at
            .map(|value| value.to_string()),
        revoked_at: key
            .revoked_at
            .map(|value| value.to_string()),
    })))
}

#[derive(Serialize)]
struct UpstreamView {
    id: String,
    base_url: String,
    timeout_ms: u32,
    audience: Option<String>,
    exchange_scope: Option<String>,
}

async fn list_upstreams(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiQuery(query): ApiQuery<PageQuery>,
) -> Result<Json<ListResponse<UpstreamView>>, AppError> {
    actor.require(AdminScope::ConfigRead)?;

    let page = PageRequest::new(query.limit, query.cursor)?;
    let upstreams = state
        .service
        .list_upstreams(page)
        .await?;

    Ok(Json(ListResponse::from_page(upstreams, |upstream| {
        UpstreamView {
            id: upstream.id,
            base_url: upstream.base_url,
            timeout_ms: upstream.timeout_ms,
            audience: upstream.audience,
            exchange_scope: upstream.exchange_scope,
        }
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutUpstream {
    base_url: String,
    /// Omitted keeps the stored value; 10000 when creating.
    timeout_ms: Option<u32>,
    /// Omitted keeps the stored value; `null` clears it. Clearing this stops
    /// the gateway from exchanging a token, so omit it when editing other
    /// fields rather than sending a partial object without it.
    #[serde(default, deserialize_with = "double_option")]
    audience: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    exchange_scope: Option<Option<String>>,
}

/// `Option<Option<T>>` alone cannot tell an absent field from `null`: serde
/// maps both to `None`. The wrapper makes "absent" `None` (preserve) and
/// "present, null" `Some(None)` (clear).
fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

async fn put_upstream(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<PutUpstream>,
) -> Result<StatusCode, AppError> {
    actor.require(AdminScope::ConfigWrite)?;

    state
        .service
        .update_upstream(
            &actor,
            &id,
            &body.base_url,
            body.timeout_ms,
            body.audience,
            body.exchange_scope,
        )
        .await?;

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
struct RouteView {
    id: String,
    path_prefix: String,
    methods: Vec<String>,
    upstream_id: String,
    rewrite_prefix: Option<String>,
    tenant_id: Option<String>,
    scopes: Vec<String>,
    tool_policy: crate::mcp::ToolPolicy,
    request_timeout_ms: Option<u32>,
    max_response_bytes: Option<u64>,
    enabled: bool,
    priority: i32,
}

async fn list_routes(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiQuery(query): ApiQuery<PageQuery>,
) -> Result<Json<ListResponse<RouteView>>, AppError> {
    actor.require(AdminScope::ConfigRead)?;

    let page = PageRequest::new(query.limit, query.cursor)?;
    let routes = state.service.list_routes(page).await?;

    Ok(Json(ListResponse::from_page(routes, |route| RouteView {
        id: route.id,
        path_prefix: route.path_prefix,
        methods: route.methods,
        upstream_id: route.upstream_id,
        rewrite_prefix: route.rewrite_prefix,
        tenant_id: route.tenant_id,
        scopes: route.scopes,
        tool_policy: route.tool_policy,
        request_timeout_ms: route.request_timeout_ms,
        max_response_bytes: route.max_response_bytes,
        enabled: route.enabled,
        priority: route.priority,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutRoute {
    path_prefix: String,
    #[serde(default)]
    methods: Vec<String>,
    upstream_id: String,
    rewrite_prefix: Option<String>,
    tenant_id: Option<String>,
    scopes: Option<Vec<String>>,
    tool_policy: Option<crate::mcp::ToolPolicy>,
    request_timeout_ms: Option<u32>,
    max_response_bytes: Option<u64>,
    enabled: Option<bool>,
    priority: Option<i32>,
}

async fn put_route(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<PutRoute>,
) -> Result<StatusCode, AppError> {
    actor.require(AdminScope::ConfigWrite)?;

    state
        .service
        .put_route(
            &actor,
            RouteSpec {
                id,
                path_prefix: body.path_prefix,
                methods: body.methods,
                upstream_id: body.upstream_id,
                rewrite_prefix: body.rewrite_prefix,
                tenant_id: body.tenant_id,
                scopes: body.scopes,
                tool_policy: body.tool_policy,
                request_timeout_ms: body.request_timeout_ms,
                max_response_bytes: body.max_response_bytes,
                enabled: body.enabled,
                priority: body.priority,
            },
        )
        .await?;

    Ok(StatusCode::NO_CONTENT)
}

async fn delete_tenant(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    actor.require(AdminScope::TenantsWrite)?;
    state
        .service
        .delete_tenant(&actor, &id)
        .await?;

    Ok(StatusCode::NO_CONTENT)
}

async fn delete_client(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    actor.require(AdminScope::TenantsWrite)?;
    state
        .service
        .delete_client(&actor, &id)
        .await?;

    Ok(StatusCode::NO_CONTENT)
}

async fn delete_upstream(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    actor.require(AdminScope::ConfigWrite)?;
    state
        .service
        .delete_upstream(&actor, &id)
        .await?;

    Ok(StatusCode::NO_CONTENT)
}

async fn delete_route(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    actor.require(AdminScope::ConfigWrite)?;
    state
        .service
        .delete_route(&actor, &id)
        .await?;

    Ok(StatusCode::NO_CONTENT)
}

impl From<AdminError> for AppError {
    fn from(error: AdminError) -> Self {
        match error {
            AdminError::Conflict { message } => AppError::conflict(message),
            AdminError::NotFound { entity, id } => AppError::NotFound {
                message: format!("{entity} `{id}` not found").into(),
            },
            AdminError::Invalid(message) => AppError::bad_request(message),
            AdminError::Unavailable => AppError::ServiceUnavailable,
            AdminError::Store(source) => AppError::internal(source),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    use crate::config::SecretString;

    #[test]
    fn an_upstream_body_distinguishes_omitted_from_null() {
        let omitted: PutUpstream =
            serde_json::from_value(serde_json::json!({"base_url": "https://mcp.internal"}))
                .expect("omitted optionals");
        assert!(omitted.audience.is_none(), "absent means preserve");
        assert!(omitted.exchange_scope.is_none());

        let cleared: PutUpstream = serde_json::from_value(serde_json::json!({
            "base_url": "https://mcp.internal",
            "audience": null,
            "exchange_scope": null,
        }))
        .expect("explicit null");
        assert_eq!(cleared.audience, Some(None), "null means clear");
        assert_eq!(cleared.exchange_scope, Some(None));

        let set: PutUpstream = serde_json::from_value(serde_json::json!({
            "base_url": "https://mcp.internal",
            "audience": "https://mcp.internal",
        }))
        .expect("explicit value");
        assert_eq!(set.audience, Some(Some("https://mcp.internal".to_owned())));
    }

    fn router_with_accounts(accounts: Vec<AdminToken>) -> Router {
        router_with_rate_limit(accounts, 0)
    }

    fn router_with_rate_limit(accounts: Vec<AdminToken>, rate_limit: u32) -> Router {
        let service = Arc::new(AdminService::new(
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgres://test:test@127.0.0.1:5432/test")
                .expect("lazy pool"),
            Arc::new(crate::auth::KeyVerifier::new(SecretString::new("pepper"))),
            crate::routing::test_routing(),
            Arc::new(crate::auth::store::InMemoryApiKeyStore::default()),
            std::time::Duration::from_secs(300),
            false,
        ));
        let system = Arc::new(
            SystemHealth::new(
                crate::testing::empty_state(),
                Arc::clone(&service),
                time::OffsetDateTime::now_utc(),
                crate::config::AppEnvironment::Development,
                None,
                None,
                false,
            )
            .expect("system health"),
        );

        router(
            service,
            system,
            Arc::new(accounts),
            std::time::Duration::from_secs(5),
            Arc::new(TrustedProxies::default()),
            rate_limit,
            90,
        )
    }

    fn account(name: &str, token: &str) -> AdminToken {
        AdminToken {
            name: name.to_owned(),
            token: SecretString::new(token),
            scopes: ["*".to_owned()].into_iter().collect(),
        }
    }

    fn router_with_token(token: &str) -> Router {
        router_with_accounts(vec![account("tester", token)])
    }

    #[tokio::test]
    async fn rejects_requests_without_the_admin_token() {
        let response = router_with_token("secret")
            .oneshot(
                Request::builder()
                    .uri("/v1/routes")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn dashboard_shell_is_public_and_health_is_not() {
        let app = router_with_token("secret");

        let page = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/dashboard")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(page.status(), StatusCode::OK);
        assert!(
            page.headers()
                .contains_key("content-security-policy")
        );

        let script = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/dashboard.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(script.status(), StatusCode::OK);

        let health = app
            .oneshot(
                Request::builder()
                    .uri("/v1/system/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(health.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn system_health_requires_config_read() {
        let app = router_with_accounts(vec![AdminToken {
            name: "auditor".to_owned(),
            token: SecretString::new("auditor-token-0123"),
            scopes: ["audit:read".to_owned()].into(),
        }]);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/system/health")
                    .header("authorization", "Bearer auditor-token-0123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn throttles_repeated_admin_requests_from_one_source() {
        let app = router_with_rate_limit(vec![account("tester", "secret")], 1);

        let first = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/routes")
                    .header("authorization", "Bearer wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::UNAUTHORIZED);

        let second = app
            .oneshot(
                Request::builder()
                    .uri("/v1/routes")
                    .header("authorization", "Bearer wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            second
                .headers()
                .get("retry-after")
                .is_some()
        );
    }

    #[tokio::test]
    async fn rejects_a_wrong_admin_token() {
        let response = router_with_token("secret")
            .oneshot(
                Request::builder()
                    .uri("/v1/routes")
                    .header("authorization", "Bearer wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn health_requires_the_token() {
        let response = router_with_token("secret")
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_malformed_cursor_is_a_bad_request() {
        // Rejected while decoding, before any database work: the lazy pool in
        // this fixture proves it. A blank cursor is malformed too: silently
        // treating it as "first page" is the loop this test exists to prevent.
        for uri in ["/v1/routes?cursor=zz", "/v1/routes?cursor="] {
            let response = router_with_token("secret")
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    #[tokio::test]
    async fn a_page_size_outside_the_bound_is_a_bad_request() {
        for uri in ["/v1/routes?limit=0", "/v1/upstreams?limit=1001"] {
            let response = router_with_token("secret")
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    #[tokio::test]
    async fn audit_endpoints_share_the_page_contract() {
        for uri in [
            "/v1/audit?cursor=zz",
            "/v1/data-audit?cursor=zz",
            "/v1/data-audit?limit=0",
        ] {
            let response = router_with_token("secret")
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    #[tokio::test]
    async fn unknown_query_parameters_are_rejected() {
        // A stale or mistyped parameter must not silently return the default
        // first page: `before_id` no longer exists, and `limt` is a typo.
        for uri in [
            "/v1/routes?limt=5",
            "/v1/data-audit?before_id=1",
            "/v1/audit?tenant=acme",
            "/v1/quality/queue?tenant=acme&day=2026-12-08&limt=5",
        ] {
            let response = router_with_token("secret")
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    #[tokio::test]
    async fn quality_queue_rejects_a_blank_or_oversized_tenant() {
        let oversized = format!(
            "/v1/quality/queue?tenant={}&day=2026-12-08",
            "a".repeat(129)
        );

        for uri in [
            "/v1/quality/queue?tenant=&day=2026-12-08".to_owned(),
            oversized,
            "/v1/quality/queue?tenant=acme&day=2026-12-08&limit=0".to_owned(),
            "/v1/quality/queue?tenant=acme&day=2026-12-08&limit=1001".to_owned(),
            "/v1/quality/queue?tenant=acme&day=2026-12-08&offset=100001".to_owned(),
        ] {
            let response = router_with_token("secret")
                .oneshot(
                    Request::builder()
                        .uri(&uri)
                        .header("authorization", "Bearer secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    #[tokio::test]
    async fn authenticated_requests_reach_the_service() {
        // No database: the handler surfaces a 5xx, which proves the token
        // check passed and the request reached the service.
        let response = router_with_token("secret")
            .oneshot(
                Request::builder()
                    .uri("/v1/routes")
                    .header("authorization", "Bearer secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditQuery {
    limit: Option<u32>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DataAuditQuery {
    limit: Option<u32>,
    cursor: Option<String>,
    since: Option<String>,
    tenant: Option<String>,
}

#[derive(Serialize)]
struct AuditView {
    occurred_at: String,
    actor: String,
    action: String,
    subject: String,
    source_ip: Option<String>,
    request_id: Option<String>,
}

async fn list_audit(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiQuery(query): ApiQuery<AuditQuery>,
) -> Result<Json<ListResponse<AuditView>>, AppError> {
    actor.require(AdminScope::AuditRead)?;

    let page = PageRequest::new(query.limit, query.cursor)?;
    let entries = state.service.list_audit(page).await?;

    Ok(Json(ListResponse::from_page(entries, |entry| AuditView {
        occurred_at: entry.occurred_at.to_string(),
        actor: entry.actor,
        action: entry.action,
        subject: entry.subject,
        source_ip: entry.source_ip,
        request_id: entry.request_id,
    })))
}

#[derive(Serialize)]
struct DataAuditView {
    /// Durable evidence identity; the same value the CLI exports.
    event_id: String,
    occurred_at: String,
    tenant_id: String,
    subject: Option<String>,
    assistant: Option<String>,
    auth_method: String,
    mcp_method: Option<String>,
    route_id: Option<String>,
    tool_name: Option<String>,
    decision: String,
    status: Option<u16>,
    latency_ms: Option<u32>,
    request_id: Option<String>,
    token_id: Option<String>,
    run_id: Option<String>,
    sequence_rule: Option<String>,
    trace_id: Option<String>,
    span_id: Option<String>,
    /// Configured claims and producer metadata. Promoted fields are columns.
    /// Identifiers only.
    detail: serde_json::Value,
}

async fn list_data_audit(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiQuery(query): ApiQuery<DataAuditQuery>,
) -> Result<Json<ListResponse<DataAuditView>>, AppError> {
    actor.require(AdminScope::AuditRead)?;

    let since = query
        .since
        .as_deref()
        .map(|value| {
            time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
                .map_err(|_| AppError::bad_request("`since` must be an RFC 3339 timestamp"))
        })
        .transpose()?;

    let page = PageRequest::new(query.limit, query.cursor)?;
    let entries = state
        .service
        .list_data_audit(page, since, query.tenant.as_deref())
        .await?;

    Ok(Json(ListResponse::from_page(entries, |entry| {
        let event_id = entry.event_id();
        let event = entry.event;

        DataAuditView {
            event_id,
            occurred_at: event.occurred_at.to_string(),
            tenant_id: event.tenant_id,
            subject: event.subject,
            assistant: event.assistant,
            auth_method: event.auth_method,
            mcp_method: event.mcp_method,
            route_id: event.route_id,
            tool_name: event.tool_name,
            decision: event.decision,
            status: event.status,
            latency_ms: event.latency_ms,
            request_id: event.request_id,
            token_id: event.token_id,
            run_id: event.run_id,
            sequence_rule: event.sequence_rule,
            trace_id: event.trace_id,
            span_id: event.span_id,
            detail: event.detail,
        }
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunLedgerQuery {
    /// Required: a run id is only unique inside a tenant.
    tenant: String,
    /// Required: a run id is unique only inside `(tenant, principal)`.
    principal: String,
    limit: Option<u32>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
struct OutcomeQuery {
    /// Omit for every tenant.
    tenant: Option<String>,
    /// Report window in hours (1-720, default 24).
    hours: Option<u32>,
    /// Age after which a request is judged (default 300).
    settle_seconds: Option<u32>,
}

/// The report plus the one fact the database cannot answer: whether this
/// deployment writes outcome rows at all.
#[derive(Serialize)]
struct OutcomeReport {
    #[serde(flatten)]
    report: super::outcomes::OutcomeCompleteness,
    /// When false, every settled request reports as unknown because no audit
    /// row is written. That is a configuration, not a measured loss.
    audit_enabled: bool,
}

async fn ledger_outcomes(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiQuery(query): ApiQuery<OutcomeQuery>,
) -> Result<Json<OutcomeReport>, AppError> {
    actor.require(AdminScope::AuditRead)?;

    if let Some(tenant) = &query.tenant {
        if tenant.trim().is_empty() {
            return Err(AppError::bad_request("tenant must not be blank"));
        }
        if tenant.len() > 128 {
            return Err(AppError::bad_request("tenant must be at most 128 bytes"));
        }
    }
    let hours = query.hours.unwrap_or(24);
    if !(1..=720).contains(&hours) {
        return Err(AppError::bad_request("hours must be between 1 and 720"));
    }
    let settle = query.settle_seconds.unwrap_or(300);
    if settle > 86_400 {
        return Err(AppError::bad_request(
            "settle_seconds must be at most 86400",
        ));
    }

    let report = state
        .service
        .outcome_completeness(
            query.tenant.as_deref(),
            Duration::hours(i64::from(hours)),
            Duration::seconds(i64::from(settle)),
        )
        .await?;

    Ok(Json(OutcomeReport {
        report,
        audit_enabled: state.system.audit_enabled(),
    }))
}

#[derive(Serialize)]
struct LedgerView {
    occurred_at: String,
    tenant_id: String,
    principal: String,
    run_id: String,
    seq: i64,
    prev_hash: String,
    chain_hash: String,
    subject: Option<String>,
    assistant: Option<String>,
    auth_method: String,
    mcp_method: String,
    route_id: String,
    tool_name: String,
    decision: String,
    rule: Option<String>,
    units: i64,
    unit_kind: String,
    cumulative_units: i64,
    cost_micros: i64,
    cumulative_cost_micros: i64,
    request_bytes: Option<i64>,
    response_bytes: Option<i64>,
    request_id: Option<String>,
    token_id: Option<String>,
    detail: serde_json::Value,
}

impl From<crate::ledger::LedgerEntry> for LedgerView {
    fn from(entry: crate::ledger::LedgerEntry) -> Self {
        Self {
            occurred_at: entry.occurred_at.to_string(),
            tenant_id: entry.run.tenant_id,
            principal: entry.run.principal,
            run_id: entry.run.run_id,
            seq: entry.seq,
            prev_hash: hex::encode(entry.prev_hash),
            chain_hash: hex::encode(entry.chain_hash),
            subject: entry.subject,
            assistant: entry.assistant,
            auth_method: entry.auth_method,
            mcp_method: entry.mcp_method,
            route_id: entry.route_id,
            tool_name: entry.tool_name,
            decision: entry.decision,
            rule: entry.rule,
            units: entry.units,
            unit_kind: entry.unit_kind,
            cumulative_units: entry.cumulative_units,
            cost_micros: entry.cost_micros,
            cumulative_cost_micros: entry.cumulative_cost_micros,
            request_bytes: entry.request_bytes,
            response_bytes: entry.response_bytes,
            request_id: entry.request_id,
            token_id: entry.token_id,
            detail: entry.detail,
        }
    }
}

async fn list_run_ledger(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    Path(run_id): Path<String>,
    ApiQuery(query): ApiQuery<RunLedgerQuery>,
) -> Result<Json<ListResponse<LedgerView>>, AppError> {
    actor.require(AdminScope::AuditRead)?;

    if run_id.trim().is_empty() {
        return Err(AppError::bad_request("run id must not be blank"));
    }

    if query.tenant.trim().is_empty() {
        return Err(AppError::bad_request("tenant must not be blank"));
    }

    if query.principal.trim().is_empty() {
        return Err(AppError::bad_request("principal must not be blank"));
    }

    if query.principal.len() > 512 {
        return Err(AppError::bad_request("principal must be at most 512 bytes"));
    }

    let page = PageRequest::new(query.limit, query.cursor)?;
    let run = crate::ledger::RunKey::new(&query.tenant, &query.principal, &run_id);
    let entries = state
        .service
        .list_run_ledger(page, &run)
        .await?;

    Ok(Json(ListResponse::from_page(entries, LedgerView::from)))
}

async fn correct_ledger(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiJson(body): ApiJson<super::ledger::Correction>,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    actor.require(AdminScope::LedgerCorrect)?;
    Ok((
        StatusCode::CREATED,
        Json(
            state
                .service
                .correct_ledger(&actor, body)
                .await?,
        ),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttributionQuery {
    tenant: String,
    artifact: Option<String>,
    from: Option<String>,
    to: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}

async fn attribution(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    ApiQuery(query): ApiQuery<AttributionQuery>,
) -> Result<Json<ListResponse<super::accounting::AttributionGroup>>, AppError> {
    actor.require(AdminScope::AuditRead)?;
    let artifact = query
        .artifact
        .as_deref()
        .map(uuid::Uuid::parse_str)
        .transpose()
        .map_err(|_| AppError::bad_request("invalid artifact ID"))?;
    let page = PageRequest::new(query.limit, query.cursor)?;
    let (from, to) = super::accounting::attribution_bounds(
        query.from.as_deref(),
        query.to.as_deref(),
        state.attribution_window_days,
    )?;
    let groups = state
        .service
        .attribution(&query.tenant, artifact, from, to, page)
        .await?;
    Ok(Json(ListResponse::from_page(
        groups,
        std::convert::identity,
    )))
}

async fn ledger_correction(
    State(state): State<AdminState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    actor.require(AdminScope::AuditRead)?;
    let id =
        uuid::Uuid::parse_str(&id).map_err(|_| AppError::bad_request("invalid correction ID"))?;
    Ok(Json(
        state
            .service
            .ledger_correction(id)
            .await?,
    ))
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    use crate::config::{AdminToken, SecretString};
    use axum::body::Body;
    use tower::ServiceExt;

    fn scoped_router(accounts: &[(&str, &str, &[&str])]) -> Router {
        router_with_pool(
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgres://test:test@127.0.0.1:5432/test")
                .expect("lazy pool"),
            accounts,
        )
    }

    fn router_with_pool(pool: sqlx::PgPool, accounts: &[(&str, &str, &[&str])]) -> Router {
        let accounts: Arc<Vec<AdminToken>> = Arc::new(
            accounts
                .iter()
                .map(|(name, token, scopes)| AdminToken {
                    name: (*name).to_owned(),
                    token: SecretString::new(*token),
                    scopes: scopes
                        .iter()
                        .map(|scope| (*scope).to_owned())
                        .collect(),
                })
                .collect(),
        );
        let service = Arc::new(AdminService::new(
            pool,
            Arc::new(crate::auth::KeyVerifier::new(SecretString::new("pepper"))),
            crate::routing::test_routing(),
            Arc::new(crate::auth::store::InMemoryApiKeyStore::default()),
            std::time::Duration::from_secs(300),
            false,
        ));
        let system = Arc::new(
            SystemHealth::new(
                crate::testing::empty_state(),
                Arc::clone(&service),
                time::OffsetDateTime::now_utc(),
                crate::config::AppEnvironment::Development,
                None,
                None,
                false,
            )
            .expect("system health"),
        );

        router(
            service,
            system,
            accounts,
            std::time::Duration::from_secs(5),
            Arc::new(TrustedProxies::default()),
            0,
            90,
        )
    }

    #[tokio::test]
    async fn quality_screen_shell_carries_no_data_and_queue_requires_review_scope() {
        let app = scoped_router(&[("auditor", "auditor-token-0123", &["audit:read"])]);
        for (path, token, expected) in [
            ("/quality/review", "", StatusCode::OK),
            ("/quality/review.js", "", StatusCode::OK),
            (
                "/v1/quality/queue?tenant=t&day=2026-01-01",
                "",
                StatusCode::UNAUTHORIZED,
            ),
            (
                "/v1/quality/queue?tenant=t&day=2026-01-01",
                "auditor-token-0123",
                StatusCode::FORBIDDEN,
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
    }

    #[tokio::test]
    async fn quality_screen_clears_twenty_assignments_through_the_cli_verdict_path() {
        use crate::admin::quality::{QualityRequest, Verdict};
        use axum::body::to_bytes;

        let Some(pool) = crate::testing::pg_pool().await else {
            return;
        };
        let tenant = crate::testing::unique("review-screen");
        let (day,): (String,) =
            sqlx::query_as("SELECT ((now() AT TIME ZONE 'UTC')::date - 1)::text")
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::query("INSERT INTO tenants (id, status) VALUES ($1, 'active')")
            .bind(&tenant)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO quality_days (tenant_id, day, outputs) VALUES ($1, $2::text::date, 21)",
        )
        .bind(&tenant)
        .bind(&day)
        .execute(&pool)
        .await
        .unwrap();
        let mut assignments: Vec<String> = sqlx::query_scalar(
            "WITH produced AS (
               INSERT INTO artifacts (tenant_id, principal, batch_id, kind, status, produced_at)
               SELECT $1, 'fixture', 'batch', 'extraction', 'produced', $2::text::date::timestamp AT TIME ZONE 'UTC'
               FROM generate_series(1,21) RETURNING id
             ), numbered AS (
               SELECT id, row_number() OVER (ORDER BY id) AS position FROM produced
             ), rules AS (
               INSERT INTO quality_verdicts (tenant_id, day, artifact_id, stage, verdict, reason, reviewer)
               SELECT $1, $2::text::date, id, 'rules', 'pass', 'well_formed', 'rules-v1' FROM produced
             )
             INSERT INTO quality_human_sample (tenant_id, day, artifact_id, priority_slice, random_slice)
             SELECT $1, $2::text::date, id, position <= 15, position > 6 FROM numbered
             RETURNING artifact_id::text",
        ).bind(&tenant).bind(&day).fetch_all(&pool).await.unwrap();
        let app = router_with_pool(
            pool.clone(),
            &[("reviewer", "reviewer-token-0123", &["quality:review"])],
        );
        let queue = format!("/v1/quality/queue?tenant={tenant}&day={day}");
        let request = |path: &str| {
            Request::builder()
                .uri(path)
                .header("authorization", "Bearer reviewer-token-0123")
        };
        let response = app
            .clone()
            .oneshot(
                request(&queue)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let items: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(items.len(), 21);
        assert!(
            items
                .iter()
                .any(|item| item["priority_slice"] == true && item["random_slice"] == true)
        );
        assert!(
            items
                .iter()
                .all(|item| item["rules_verdict"] == "pass" && item["evidence_refs"].is_array())
        );
        assert!(
            items
                .iter()
                .all(|item| item.get("output").is_none() && item.get("outcome").is_none())
        );

        for (index, artifact) in assignments.iter().take(20).enumerate() {
            let (verdict, reason) = if index == 0 {
                ("corrected", "wrong_value")
            } else {
                ("pass", "accepted")
            };
            let body = serde_json::json!({"tenant": tenant, "day": day, "artifact": artifact, "verdict": verdict, "reason": reason});
            let response = app
                .clone()
                .oneshot(
                    request("/v1/quality/review")
                        .method("POST")
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }

        let service = AdminService::new(
            pool.clone(),
            Arc::new(crate::auth::KeyVerifier::new(SecretString::new("pepper"))),
            crate::routing::test_routing(),
            Arc::new(crate::auth::store::InMemoryApiKeyStore::default()),
            std::time::Duration::from_secs(30),
            false,
        );
        let cli = assignments
            .pop()
            .unwrap()
            .parse()
            .unwrap();
        service
            .run_quality(
                &Actor::local("reviewer"),
                QualityRequest::Review {
                    tenant: tenant.clone(),
                    day: day.clone(),
                    artifact: cli,
                    verdict: Verdict::Pass,
                    reason: "accepted".to_owned(),
                    reviewer: "reviewer".to_owned(),
                },
            )
            .await
            .unwrap();
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM quality_verdicts v JOIN audit_events e ON e.subject = v.artifact_id::text
             WHERE v.tenant_id = $1 AND v.stage = 'human' AND e.action = 'quality.review' AND e.actor = v.reviewer
             AND e.detail = jsonb_build_object('tenant_id', v.tenant_id, 'day', v.day,
                'reviewer', v.reviewer, 'reason', v.reason, 'verdict', v.verdict)",
        ).bind(&tenant).fetch_one(&pool).await.unwrap();
        assert_eq!(count, 21);
        let response = app
            .oneshot(
                request(&queue)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            to_bytes(response.into_body(), 1024)
                .await
                .unwrap(),
            "[]"
        );
    }

    #[tokio::test]
    async fn a_scoped_token_cannot_issue_keys() {
        let app = scoped_router(&[("auditor", "auditor-token-0123", &["config:read"])]);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/keys")
                    .header("authorization", "Bearer auditor-token-0123")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"client_id":"acme"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_scoped_token_cannot_read_audit() {
        let app = scoped_router(&[("operator", "operator-token-0123", &["keys:write"])]);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/audit")
                    .header("authorization", "Bearer operator-token-0123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_scoped_token_reaches_an_allowed_route() {
        // Allowed by scope, then fails on the missing database: a 5xx proves
        // the scope check passed.
        let app = scoped_router(&[("auditor", "auditor-token-0123", &["config:read"])]);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/routes")
                    .header("authorization", "Bearer auditor-token-0123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn the_ledger_requires_a_tenant_and_the_audit_scope() {
        let auditor = scoped_router(&[("auditor", "auditor-token-0123", &["audit:read"])]);

        let missing_tenant = auditor
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/runs/run-1/ledger")
                    .header("authorization", "Bearer auditor-token-0123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_tenant.status(), StatusCode::BAD_REQUEST);

        let blank_tenant = auditor
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/runs/run-1/ledger?tenant=")
                    .header("authorization", "Bearer auditor-token-0123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(blank_tenant.status(), StatusCode::BAD_REQUEST);

        let blank_principal = auditor
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/runs/run-1/ledger?tenant=acme&principal=")
                    .header("authorization", "Bearer auditor-token-0123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(blank_principal.status(), StatusCode::BAD_REQUEST);

        let forbidden = scoped_router(&[("operator", "operator-token-0123", &["keys:write"])])
            .oneshot(
                Request::builder()
                    .uri("/v1/runs/run-1/ledger?tenant=acme&principal=user-1")
                    .header("authorization", "Bearer operator-token-0123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

        let reaches_service = auditor
            .oneshot(
                Request::builder()
                    .uri("/v1/runs/run-1/ledger?tenant=acme&principal=user-1")
                    .header("authorization", "Bearer auditor-token-0123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            reaches_service.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "the scope check passed; the lazy test pool is the only failure"
        );
    }

    #[test]
    fn the_outcome_report_carries_the_audit_switch() {
        let report = super::OutcomeReport {
            report: super::super::outcomes::OutcomeCompleteness {
                since: "2026-01-01T00:00:00Z".to_owned(),
                until: "2026-01-01T01:00:00Z".to_owned(),
                window_seconds: 3_600,
                settle_seconds: 300,
                settled_requests: 2,
                pending_requests: 1,
                known_outcomes: 1,
                unknown_outcomes: 1,
                unjoinable_calls: 0,
            },
            audit_enabled: false,
        };

        let json = serde_json::to_value(&report).expect("serialize");

        assert_eq!(json["audit_enabled"], false);
        assert_eq!(
            json["settled_requests"], 2,
            "the flattened report keeps its own fields"
        );
    }

    #[tokio::test]
    async fn the_outcome_report_validates_the_window_and_scope() {
        let auditor = scoped_router(&[("auditor", "auditor-token-0123", &["audit:read"])]);

        for uri in [
            "/v1/ledger/outcomes?tenant=",
            "/v1/ledger/outcomes?hours=0",
            "/v1/ledger/outcomes?hours=721",
            "/v1/ledger/outcomes?settle_seconds=86401",
        ] {
            let response = auditor
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer auditor-token-0123")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        }

        let forbidden = scoped_router(&[("operator", "operator-token-0123", &["keys:write"])])
            .oneshot(
                Request::builder()
                    .uri("/v1/ledger/outcomes")
                    .header("authorization", "Bearer operator-token-0123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_ledger_correction_endpoint_appends_attributed_evidence_without_editing_the_run() {
        let Some(pool) = crate::testing::pg_pool().await else {
            return;
        };
        use crate::ledger::{LedgerCall, LedgerContext, RunKey, record_calls};
        let tenant = crate::testing::unique("correction");
        let context = LedgerContext {
            run: RunKey::new(&tenant, "oauth:author", "fixture"),
            subject: None,
            assistant: None,
            auth_method: "oauth".to_owned(),
            route_id: "fixture".to_owned(),
            request_id: Some("request-1".to_owned()),
            token_id: None,
            detail: serde_json::json!({}),
            request_bytes: None,
        };
        record_calls(
            &pool,
            &crate::mcp::SequencePolicy::default(),
            &context,
            &[LedgerCall {
                tool_name: "lookup".to_owned(),
                cost_micros: 17,
            }],
        )
        .await
        .unwrap();
        let before = crate::ledger::list_run(&pool, &context.run, None, 1)
            .await
            .unwrap();
        let id = uuid::Uuid::new_v4();
        let observe = serde_json::json!({
            "correction_id": id.to_string(), "tenant": tenant, "principal": "oauth:author",
            "run_id": "fixture", "seq": 1, "target_hash": hex::encode(&before[0].chain_hash),
            "reason": "duplicate-charge", "disposition": "refunded",
        })
        .to_string();
        let app = router_with_pool(
            pool.clone(),
            &[
                ("auditor", "auditor-token-0123", &["audit:read"]),
                ("operator", "operator-token-0123", &["ledger:correct"]),
            ],
        );
        let submit = |bearer: &str| {
            Request::builder()
                .method("POST")
                .uri("/v1/ledger/corrections")
                .header("authorization", format!("Bearer {bearer}"))
                .header("content-type", "application/json")
                .body(Body::from(observe.clone()))
                .unwrap()
        };
        assert_eq!(
            app.clone()
                .oneshot(submit("auditor-token-0123"))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(submit("operator-token-0123"))
                .await
                .unwrap()
                .status(),
            StatusCode::CREATED
        );
        assert_eq!(
            app.clone()
                .oneshot(submit("operator-token-0123"))
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        let result = app
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/ledger/corrections/{id}"))
                    .header("authorization", "Bearer auditor-token-0123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(result.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(result.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["actor"], "operator");
        assert_eq!(body["detail"]["reason"], "duplicate-charge");
        let after = crate::ledger::list_run(&pool, &context.run, None, 1)
            .await
            .unwrap();
        assert_eq!(after[0].chain_hash, before[0].chain_hash);
        assert_eq!(after[0].cost_micros, 17);
        assert!(
            crate::ledger::verify_run(&pool, &context.run)
                .await
                .unwrap()
                .broken
                .is_none()
        );
        assert!(
            crate::admin::audit::verify(&pool)
                .await
                .unwrap()
                .broken
                .is_none()
        );
    }

    #[tokio::test]
    async fn the_ledger_endpoint_returns_rows_and_a_seq_cursor() {
        let Some(pool) = crate::testing::pg_pool().await else {
            eprintln!("skipping: DATABASE_URL is not set");
            return;
        };

        let tenant = crate::testing::unique("ledger-http");
        let run_id = crate::testing::unique("run");
        let context = crate::ledger::LedgerContext {
            run: crate::ledger::RunKey::new(tenant.clone(), "user-1", run_id.clone()),
            subject: Some("user-1".to_owned()),
            assistant: Some("client-1".to_owned()),
            auth_method: "oauth".to_owned(),
            route_id: "mcp".to_owned(),
            request_id: Some("req-1".to_owned()),
            token_id: None,
            detail: serde_json::json!({}),
            request_bytes: Some(12),
        };
        let calls: Vec<crate::ledger::LedgerCall> = ["a", "b"]
            .iter()
            .map(|tool| crate::ledger::LedgerCall {
                tool_name: (*tool).to_owned(),
                cost_micros: 0,
            })
            .collect();

        crate::ledger::record_calls(
            &pool,
            &crate::mcp::SequencePolicy::default(),
            &context,
            &calls,
        )
        .await
        .expect("ledger rows");

        let app = router_with_pool(
            pool.clone(),
            &[("auditor", "auditor-token-0123", &["audit:read"])],
        );

        let uri = format!("/v1/runs/{run_id}/ledger?tenant={tenant}&principal=user-1&limit=1");
        let first = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&uri)
                    .header("authorization", "Bearer auditor-token-0123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);

        let first_body = axum::body::to_bytes(first.into_body(), 16_384)
            .await
            .unwrap();
        let first_body: serde_json::Value = serde_json::from_slice(&first_body).unwrap();
        assert_eq!(
            first_body["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(first_body["items"][0]["seq"], 1);
        assert_eq!(first_body["items"][0]["principal"], "user-1");
        assert_eq!(
            first_body["items"][0]["prev_hash"]
                .as_str()
                .unwrap()
                .len(),
            64
        );
        let cursor = first_body["next_cursor"]
            .as_str()
            .expect("next cursor");

        let second = app
            .oneshot(
                Request::builder()
                    .uri(format!("{uri}&cursor={cursor}"))
                    .header("authorization", "Bearer auditor-token-0123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::OK);

        let second_body = axum::body::to_bytes(second.into_body(), 16_384)
            .await
            .unwrap();
        let second_body: serde_json::Value = serde_json::from_slice(&second_body).unwrap();
        assert_eq!(
            second_body["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(second_body["items"][0]["seq"], 2);
        assert!(second_body["next_cursor"].is_null());

        crate::ledger::delete_run_for_test(&pool, &tenant, &run_id).await;
    }

    #[tokio::test]
    async fn accounts_read_reaches_the_account_listing() {
        let app = scoped_router(&[("auditor", "auditor-token-0123", &["accounts:read"])]);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/tenants")
                    .header("authorization", "Bearer auditor-token-0123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // The scope check passed; the lazy test pool is the only failure.
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
