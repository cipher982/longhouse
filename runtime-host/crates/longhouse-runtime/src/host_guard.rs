//! Refuse requests addressed to a foreign host name while auth is disabled.
//!
//! Mirrors `server/zerg/middleware/host_guard.py`. With auth disabled the
//! loopback bind is the only boundary, and a browser page that re-points its
//! own DNS name at 127.0.0.1 crosses it while its Host header still carries
//! that name. `localhost` and IP literals are the only names a local caller
//! uses; nobody else can serve a page from them.

use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use std::net::IpAddr;

/// True for `localhost` or an IP literal (any port); false for any other name
/// or a malformed value.
pub fn is_rebinding_safe_host(host: &str) -> bool {
    let host = host.trim();
    let name = if let Some(rest) = host.strip_prefix('[') {
        let Some((name, after)) = rest.split_once(']') else {
            return false;
        };
        if !after.is_empty() && !is_port_suffix(after) {
            return false;
        }
        name
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) => {
                if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                    return false;
                }
                name
            }
            None => host,
        }
    };
    if name.is_empty() {
        return false;
    }
    name.eq_ignore_ascii_case("localhost") || name.parse::<IpAddr>().is_ok()
}

fn is_port_suffix(value: &str) -> bool {
    value
        .strip_prefix(':')
        .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
}

/// Host the client addressed: the Host header (HTTP/1.1) or the URI authority
/// (HTTP/2 `:authority`). `None` when neither is present.
fn request_host(req: &Request) -> Option<String> {
    if let Some(value) = req.headers().get(header::HOST) {
        return Some(value.to_str().unwrap_or("").to_string());
    }
    req.uri().authority().map(|authority| authority.to_string())
}

/// Axum middleware. `enforce` is true when auth is disabled and the operator
/// has not opted into public no-auth serving. Fail-closed when Host is absent.
pub async fn host_guard(State(enforce): State<bool>, req: Request, next: Next) -> Response {
    if enforce {
        let valid = request_host(&req).is_some_and(|host| is_rebinding_safe_host(&host));
        if !valid {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": "Invalid host header"})),
            )
                .into_response();
        }
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::get;
    use axum::Router;
    use tower::ServiceExt;

    #[test]
    fn accepts_localhost_and_ip_literals_with_or_without_port() {
        for host in [
            "localhost",
            "LOCALHOST:8080",
            "127.0.0.1",
            "127.0.0.1:8088",
            "192.168.1.20:8080",
            "[::1]",
            "[::1]:8088",
        ] {
            assert!(is_rebinding_safe_host(host), "{host} should be accepted");
        }
    }

    #[test]
    fn rejects_dns_names_and_malformed_values() {
        for host in [
            "evil.example",
            "evil.example:8088",
            "localhost.evil.example",
            "127.0.0.1.nip.io",
            "testserver",
            "",
            ":8088",
            "localhost:",
            "localhost:80a",
            "[::1",
            "[::1]x",
            "::1",
        ] {
            assert!(!is_rebinding_safe_host(host), "{host} should be rejected");
        }
    }

    fn app(enforce: bool) -> Router {
        Router::new()
            .route("/api/timeline/sessions", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(enforce, host_guard))
    }

    async fn status_for(enforce: bool, host: &str) -> StatusCode {
        let req = Request::builder()
            .uri("/api/timeline/sessions")
            .header(header::HOST, host)
            .body(Body::empty())
            .unwrap();
        app(enforce).oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn middleware_rejects_rebound_host_only_when_enforcing() {
        assert_eq!(
            status_for(true, "evil.example:8088").await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(status_for(true, "127.0.0.1:8088").await, StatusCode::OK);
        assert_eq!(status_for(true, "localhost:8088").await, StatusCode::OK);
        assert_eq!(status_for(false, "evil.example:8088").await, StatusCode::OK);

        // Missing Host header fails closed when enforcing.
        let no_host = Request::builder()
            .uri("/api/timeline/sessions")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app(true).oneshot(no_host).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }
}
