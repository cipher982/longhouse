//! Tenant auth configuration and the read-only rule for monitoring credentials.
//! Credential resolution lives in `routes_auth::authenticate_user`.

use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::routes_auth::{presented_credential, PROBE_TOKEN_PREFIX};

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

/// A `probe` session may read but never change anything. The `lhp_` prefix carries the kind, so
/// this check needs no catalog lookup on every request.
pub async fn probe_read_only(req: Request, next: Next) -> Response {
    let mutating = !matches!(*req.method(), Method::GET | Method::HEAD);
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
