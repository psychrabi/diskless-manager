use axum::{
    extract::{connect_info::ConnectInfo, State},
    http::{header, Method, Request, StatusCode},
    middleware::Next,
    response::Response,
};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use std::{net::IpAddr, net::SocketAddr, sync::Arc};
use tokio::sync::RwLock;
use tower_http::cors::CorsLayer;

use crate::audit_logger::{AuditLogger, NewAuditEvent};
use crate::state::AppState;
use crate::types::Claims;

/// Simple in-memory auth attempt limiter (10 attempts per 60 seconds per IP).
#[derive(Clone, Default)]
pub struct AuthRateLimiter {
    attempts: Arc<RwLock<HashMap<String, Vec<Instant>>>>,
}

impl AuthRateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns true if the request is allowed, false if rate-limited.
    pub(crate) async fn check(&self, ip: &str) -> bool {
        let now = Instant::now();
        let window = Duration::from_secs(60);
        let max_attempts = 10;

        let mut map = self.attempts.write().await;
        let entries = map.entry(ip.to_string()).or_default();

        // Drop failed attempts older than the window.
        entries.retain(|t| now.duration_since(*t) < window);

        if entries.len() >= max_attempts {
            return false;
        }
        entries.push(now);
        true
    }

    /// Purge stale entries to avoid unbounded growth.
    pub async fn cleanup(&self) {
        let now = Instant::now();
        let window = Duration::from_secs(60);
        let mut map = self.attempts.write().await;
        map.retain(|_, v| {
            v.retain(|t| now.duration_since(*t) < window);
            !v.is_empty()
        });
    }
}

/// Use the transport peer address. Forwarded headers are intentionally
/// ignored because Diskless Manager does not configure a trusted proxy.
fn client_ip(request: &Request<axum::body::Body>) -> Option<IpAddr> {
    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connect_info| connect_info.0.ip())
}

/// Group an API route under the first path segment after `/api`.
fn audit_module(path: &str) -> String {
    path.trim_start_matches('/')
        .split('/')
        .nth(1)
        .filter(|segment| !segment.is_empty())
        .unwrap_or("system")
        .to_string()
}

/// Human-readable operation name for an audited mutation.
///
/// The route path is stored separately, so this only needs to distinguish
/// familiar operations from generic CRUD verbs.
fn audit_action(method: &Method, path: &str) -> String {
    const NAMED_ACTIONS: &[&str] = &[
        "acknowledge",
        "activate",
        "apply",
        "cancel",
        "clone",
        "complete",
        "default",
        "discard",
        "enter",
        "install",
        "message",
        "password",
        "reboot",
        "restart",
        "retry",
        "rollback",
        "rotate",
        "save",
        "shutdown",
        "upload",
        "verify",
    ];
    // Hyphenated endpoint names are actions, not resource ids. Resource ids
    // may also contain hyphens, so never infer "action" from punctuation.
    const HYPHEN_ACTIONS: &[&str] = &[
        "close-recovery",
        "execute-command",
        "import-scan",
        "inventory-boot",
        "network-diagnostics-boot",
        "prepare-assignment",
        "prepare-image",
        "restart-manager",
        "set-default",
        "system-info",
        "test-connection",
    ];

    let terminal = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();

    if let Some(action) = NAMED_ACTIONS.iter().find(|action| **action == terminal) {
        return match *action {
            "password" => "change-password".to_string(),
            "default" => "set-default".to_string(),
            _ => action.to_string(),
        };
    }
    if HYPHEN_ACTIONS.contains(&terminal) {
        return terminal.to_string();
    }

    match *method {
        Method::POST => "create",
        Method::PUT | Method::PATCH => "update",
        Method::DELETE => "delete",
        _ => "read",
    }
    .to_string()
}

/// Record an authenticated mutation after the handler runs.
///
/// Only method/path/status metadata is stored; request bodies may contain
/// passwords or CHAP material and are never read.
async fn record_audit_event(
    state: &AppState,
    method: &Method,
    path: &str,
    ip: Option<String>,
    claims: &Claims,
    status: StatusCode,
) {
    if !matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        return;
    }

    let event = NewAuditEvent {
        actor: claims.username.clone(),
        actor_role: Some(claims.role.clone()),
        ip,
        module: audit_module(path),
        action: audit_action(method, path),
        method: method.to_string(),
        path: path.to_string(),
        status: if status.is_success() {
            "success".to_string()
        } else {
            "failed".to_string()
        },
        status_code: i64::from(status.as_u16()),
        details: (!status.is_success())
            .then(|| status.canonical_reason().unwrap_or("failed").to_string()),
    };

    let logger = AuditLogger::new(Arc::new(state.db_pool.clone()));
    if let Err(error) = logger.log_event(&event).await {
        tracing::error!(%error, "failed to record administrative audit event");
    }
}

/// Rate-limit login endpoints by IP.
pub async fn rate_limit_auth(
    State(limiter): State<AuthRateLimiter>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let path = request.uri().path();
    if path == "/api/auth/login" || path == "/api/auth/bootstrap" {
        let ip = client_ip(&request).ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
        if !limiter.check(&ip.to_string()).await {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
    }

    Ok(next.run(request).await)
}

fn cors_origins(include_development_origins: bool) -> Vec<axum::http::HeaderValue> {
    // Production is same-origin (axum serves the UI), so no extra origins.
    // Development serves the UI from Vite.
    let mut origins = Vec::new();
    if include_development_origins {
        origins.extend(["http://localhost:5173", "http://127.0.0.1:5173"]);
    }

    origins
        .into_iter()
        .filter_map(|origin| origin.parse().ok())
        .collect()
}

pub fn cors_layer() -> CorsLayer {
    use std::time::Duration;
    use tower_http::cors::AllowOrigin;

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(cors_origins(cfg!(debug_assertions))))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE, header::ACCEPT])
        .allow_credentials(true)
        .max_age(Duration::from_secs(86400)) // Cache preflight requests for 24 hours
}

fn websocket_token(headers: &axum::http::HeaderMap) -> Option<&str> {
    let protocols = headers.get(header::SEC_WEBSOCKET_PROTOCOL)?.to_str().ok()?;
    let mut protocols = protocols.split(',').map(str::trim);
    match (protocols.next(), protocols.next()) {
        (Some("diskless-auth"), Some(token)) if !token.is_empty() => Some(token),
        _ => None,
    }
}

fn is_public_endpoint(method: &Method, path: &str) -> bool {
    matches!(
        (method, path),
        (&Method::GET, "/health")
            | (&Method::POST, "/api/auth/login")
            | (&Method::POST, "/api/auth/validate")
            | (&Method::GET, "/api/auth/admin/exists")
            | (&Method::POST, "/api/auth/bootstrap")
    )
}

/// How long a request body may stay silent. Unfinished uploads hold a
/// concurrency slot, so without a limit a few of them block the listener.
pub(crate) const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

fn user_request_is_allowed(method: &Method, path: &str) -> bool {
    if path.starts_with("/ws/winpe-console/")
        || path.starts_with("/ws/client-console/")
        || (path.starts_with("/api/clients/") && path.ends_with("/console"))
        || (path.starts_with("/api/installer-media/") && method != Method::GET)
        || (path.starts_with("/api/clients/")
            && (path.contains("/super/enter")
                || path.contains("/super/save")
                || path.contains("/super/discard")
                || path.ends_with("/legacy-super/exit")))
    {
        return false;
    }
    if matches!(method, &Method::GET | &Method::OPTIONS) {
        return true;
    }

    // Users run the day-to-day system. Everything else that changes state is
    // for administrators, so a new route stays closed until it is listed here.
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    matches!(
        (method.as_str(), segments.as_slice()),
        ("POST", ["api", "clients" | "groups"])
            | ("PUT", ["api", "clients" | "groups", _])
            | ("PUT", ["api", "clients", _, "group"])
            | (
                "POST",
                [
                    "api",
                    "clients",
                    _,
                    "shutdown" | "reboot" | "inventory-boot"
                ],
            )
            | ("POST", ["api", "clients", _, "nvmeof", "prepare"])
            | ("POST", ["api", "operations", _, "cancel"])
            | ("POST", ["api", "alarms", _, "acknowledge"])
            | ("POST", ["api", "images"])
            | ("PUT", ["api", "images", _])
            | (
                "POST",
                [
                    "api",
                    "images",
                    _,
                    "clone" | "snapshots" | "verify" | "set-default"
                ]
            )
            | ("POST", ["api", "services", _, "start" | "restart"])
            | ("POST", ["api", "system", "network", "detect"])
            | ("POST", ["api", "system", "reconciliation", ..])
    )
}

pub async fn require_auth(
    State(state): State<AppState>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    // ✅ Always allow OPTIONS (CORS preflight)
    if request.method() == axum::http::Method::OPTIONS {
        return Ok(next.run(request).await);
    }

    let path = request.uri().path();

    // Skip auth for public endpoints
    if is_public_endpoint(request.method(), path) {
        return Ok(next.run(request).await);
    }

    // Browsers cannot attach an Authorization header to WebSocket handshakes.
    // Carry the token in the subprotocol header so it is not exposed in URLs,
    // browser history, proxy logs, or request logging.
    let token = if path == "/ws/metrics"
        || path.starts_with("/ws/winpe-console/")
        || path.starts_with("/ws/client-console/")
    {
        websocket_token(request.headers())
    } else {
        request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
    }
    .ok_or(StatusCode::UNAUTHORIZED)?;
    let claims = crate::auth::validate_token(&state.db_pool, token)
        .await
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    if !claims.is_admin() && !user_request_is_allowed(request.method(), path) {
        return Err(StatusCode::FORBIDDEN);
    }

    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let ip = client_ip(&request).map(|ip| ip.to_string());

    let mut request = request;
    request.extensions_mut().insert(claims.clone());

    let response = next.run(request).await;
    record_audit_event(&state, &method, &path, ip, &claims, response.status()).await;

    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::{
        audit_action, audit_module, client_ip, cors_origins, is_public_endpoint,
        user_request_is_allowed, websocket_token,
    };
    use axum::{
        body::Body,
        extract::connect_info::ConnectInfo,
        http::{header, HeaderMap, HeaderValue, Method, Request},
    };
    use std::net::SocketAddr;

    #[test]
    fn only_bootstrap_and_session_endpoints_are_public() {
        assert!(is_public_endpoint(&Method::GET, "/health"));
        assert!(is_public_endpoint(&Method::POST, "/api/auth/login"));
        assert!(is_public_endpoint(&Method::POST, "/api/auth/bootstrap"));

        assert!(!is_public_endpoint(&Method::GET, "/api/config"));
        assert!(!is_public_endpoint(
            &Method::GET,
            "/api/system/dependencies"
        ));
        assert!(!is_public_endpoint(
            &Method::PUT,
            "/api/auth/admin/password"
        ));
    }

    #[test]
    fn users_can_manage_non_destructive_operations() {
        assert!(user_request_is_allowed(&Method::GET, "/api/clients"));
        assert!(user_request_is_allowed(&Method::OPTIONS, "/api/clients"));
        assert!(user_request_is_allowed(&Method::POST, "/api/clients"));
        assert!(user_request_is_allowed(&Method::PUT, "/api/clients/id"));
        assert!(user_request_is_allowed(
            &Method::POST,
            "/api/services/http/start"
        ));
        assert!(!user_request_is_allowed(&Method::DELETE, "/api/clients/id"));
        assert!(!user_request_is_allowed(&Method::POST, "/api/disks/pool"));
        assert!(!user_request_is_allowed(
            &Method::PUT,
            "/api/disks/tank/rename"
        ));
        assert!(!user_request_is_allowed(&Method::POST, "/api/zfs/datasets"));
        assert!(!user_request_is_allowed(
            &Method::PUT,
            "/api/system/settings"
        ));
        assert!(!user_request_is_allowed(
            &Method::PATCH,
            "/api/system/settings"
        ));
    }

    #[test]
    fn unlisted_changes_are_admin_only() {
        for path in [
            "/api/images/import",
            "/api/images/import-scan",
            "/api/images/master/resize",
            "/api/services/iscsi/stop",
            "/api/services/all/stop",
            "/api/system/enrollment/open",
            "/api/system/privileged-access",
            "/api/license/activate",
            "/api/ssh/test-connection",
            "/api/some/future/route",
        ] {
            assert!(!user_request_is_allowed(&Method::POST, path), "{path}");
        }
        assert!(!user_request_is_allowed(
            &Method::PUT,
            "/api/images/master/rename"
        ));
        for path in [
            "/api/groups",
            "/api/clients/pc/reboot",
            "/api/images/master/snapshots",
            "/api/services/all/restart",
            "/api/alarms/one/acknowledge",
        ] {
            assert!(user_request_is_allowed(&Method::POST, path), "{path}");
        }
        assert!(user_request_is_allowed(
            &Method::PUT,
            "/api/clients/pc/group"
        ));
    }

    #[test]
    fn manager_restart_is_admin_only() {
        let path = "/api/system/restart-manager";
        assert!(!is_public_endpoint(&Method::POST, path));
        assert!(!user_request_is_allowed(&Method::POST, path));
    }

    #[test]
    fn operator_cannot_apply_host_network_or_maintenance_changes() {
        for path in [
            "/api/system/initialize",
            "/api/system/cache/clear",
            "/api/system/network/apply",
        ] {
            assert!(!user_request_is_allowed(&Method::POST, path));
        }
    }

    #[test]
    fn legacy_super_exit_is_admin_only() {
        assert!(!user_request_is_allowed(
            &Method::POST,
            "/api/clients/client-1/legacy-super/exit"
        ));
    }

    #[test]
    fn audit_events_use_stable_modules_and_operation_names() {
        assert_eq!(audit_module("/api/clients/client-1/super/enter"), "clients");
        assert_eq!(audit_module("/api/images/pool/image"), "images");
        assert_eq!(audit_module("/health"), "system");

        assert_eq!(
            audit_action(
                &Method::POST,
                "/api/images/pool/image/snapshots/s1/rollback"
            ),
            "rollback"
        );
        assert_eq!(
            audit_action(&Method::POST, "/api/images/pool/image/snapshots/s1/apply"),
            "apply"
        );
        assert_eq!(
            audit_action(&Method::PUT, "/api/auth/admin/password"),
            "change-password"
        );
        assert_eq!(
            audit_action(&Method::POST, "/api/clients/client-1/inventory-boot"),
            "inventory-boot"
        );
        assert_eq!(
            audit_action(&Method::POST, "/api/images/pool/image/snapshots/default"),
            "set-default"
        );
        assert_eq!(
            audit_action(&Method::DELETE, "/api/clients/client-1"),
            "delete"
        );
        assert_eq!(audit_action(&Method::POST, "/api/clients"), "create");
        assert_eq!(
            audit_action(
                &Method::POST,
                "/api/clients/client-1/diskless-client/message"
            ),
            "message"
        );
    }

    #[test]
    fn rate_limit_identity_uses_peer_address_not_forwarded_header() {
        let mut request = Request::builder()
            .header("x-forwarded-for", "203.0.113.99")
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:43120".parse::<SocketAddr>().unwrap(),
        ));

        assert_eq!(client_ip(&request).unwrap().to_string(), "127.0.0.1");
    }

    #[test]
    fn rate_limit_identity_requires_peer_address() {
        let request = Request::new(Body::empty());
        assert!(client_ip(&request).is_none());
    }

    #[test]
    fn production_cors_origins_exclude_development_servers() {
        assert!(cors_origins(false).is_empty());
        let origins: Vec<_> = cors_origins(true)
            .into_iter()
            .map(|origin| origin.to_str().unwrap().to_string())
            .collect();
        assert_eq!(origins, ["http://localhost:5173", "http://127.0.0.1:5173"]);
    }

    #[test]
    fn websocket_token_comes_from_subprotocol_not_query_string() {
        let mut headers = HeaderMap::new();
        assert!(websocket_token(&headers).is_none());

        headers.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("diskless-auth, header.payload.signature"),
        );
        assert_eq!(websocket_token(&headers), Some("header.payload.signature"));
    }
}
