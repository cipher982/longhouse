//! Tenant auth configuration and the read-only rule for monitoring credentials.
//! Credential resolution lives in `routes_auth::authenticate_user`.

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::http_util::peer_from_extensions;
use crate::routes_auth::{presented_credential, reject_cross_origin, PROBE_TOKEN_PREFIX};
use crate::AppState;

#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub auth_disabled: bool,
    /// Signs managed-session hook and coordination tokens (not browser sessions).
    pub jwt_secret: Option<String>,
    pub default_owner_id: i64,
    /// True on hosted tenants (`CONTROL_PLANE_URL` configured): sign-in goes through
    /// the control plane's code exchange.
    pub control_plane_auth: bool,
}

/// A page on another site must not change anything here with this browser's cookie, or, on a
/// server with sign-in off, with nothing at all. The cookie is SameSite=Lax, which does not
/// cover a sibling `*.longhouse.ai` workspace. Clients that are not browsers send neither
/// `Origin` nor `Sec-Fetch-Site` and pass.
pub async fn same_origin_writes(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        let peer = peer_from_extensions(req.extensions());
        if let Err(refused) =
            reject_cross_origin(req.headers(), peer, &state.auth, &state.auth_runtime.config)
        {
            return refused;
        }
    }
    next.run(req).await
}

/// A `probe` session may read but never change anything. The `lhp_` prefix carries the kind, so
/// this check needs no catalog lookup on every request.
pub async fn probe_read_only(req: Request, next: Next) -> Response {
    // The transcript read names the rows its caller holds, which takes a body.
    let mutating = !matches!(*req.method(), Method::GET | Method::HEAD)
        && !(req.uri().path().starts_with("/api/") && req.uri().path().ends_with("/transcript"));
    if mutating
        && presented_credential(req.headers()).is_some_and(|t| t.starts_with(PROBE_TOKEN_PREFIX))
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"detail": {"code": "read_only_credential"}})),
        )
            .into_response();
    }
    next.run(req).await
}
