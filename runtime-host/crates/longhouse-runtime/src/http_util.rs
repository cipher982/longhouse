//! Shared HTTP response errors, JSON field extractors, and connection metadata helpers
//! for `longhouse-runtime`.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{ConnectInfo, Request};
use axum::http::header::{HeaderValue, CONNECTION};
use axum::http::{Extensions, StatusCode, Version};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use http_body::{Frame, SizeHint};
use serde_json::{json, Value};


/// Build a JSON error response with shape `{"detail": ...}`.
pub fn json_err(status: StatusCode, detail: impl Into<Value>) -> Response {
    (status, Json(json!({ "detail": detail.into() }))).into_response()
}

/// Extract a trimmed, non-empty string field from a JSON object.
pub fn str_field<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// The provider's own id for a session, from the catalog's stored facts. Helm sessions
/// bind it as a thread alias, which the facts carry under `resume`; the catalog row's
/// column is empty for them.
pub fn provider_session_id(facts: &Value) -> Option<&str> {
    ["catalog", "primary_thread", "resume"]
        .into_iter()
        .find_map(|part| str_field(facts.get(part)?, "provider_session_id"))
}

/// Extract an `i64` field from a JSON object (tolerating numeric or decimal string values).
pub fn i64_field(obj: &Value, key: &str) -> Option<i64> {
    obj.get(key).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    })
}

/// Extract a boolean field from a JSON object (accepting JSON bool or nonzero integer).
pub fn bool_field(obj: &Value, key: &str) -> bool {
    obj.get(key)
        .and_then(|v| v.as_bool().or_else(|| v.as_i64().map(|n| n != 0)))
        .unwrap_or(false)
}

/// Extract the TCP peer `SocketAddr` inserted by Axum's `ConnectInfo` layer.
pub fn peer_from_extensions(ext: &Extensions) -> Option<SocketAddr> {
    ext.get::<ConnectInfo<SocketAddr>>().map(|ci| ci.0)
}

/// A request body that records whether it was read to its end.
struct TrackedBody {
    inner: Body,
    drained: Arc<AtomicBool>,
}

impl HttpBody for TrackedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let frame = Pin::new(&mut self.inner).poll_frame(cx);
        if matches!(frame, Poll::Ready(None)) || self.inner.is_end_stream() {
            self.drained.store(true, Ordering::Release);
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// An HTTP/1 error sent with the request body unread says `Connection: close`.
/// Auth, admission and size limits reject from the headers alone, and hyper then
/// closes the socket if the body has not arrived. Unannounced, the client pools
/// that socket and its next request dies with no response. HTTP/2 has no such
/// header and resets only the one stream.
pub async fn close_when_body_unread(req: Request, next: Next) -> Response {
    if req.version() > Version::HTTP_11 || req.body().is_end_stream() {
        return next.run(req).await;
    }
    let drained = Arc::new(AtomicBool::new(false));
    let flag = drained.clone();
    let req = req.map(|inner| {
        Body::new(TrackedBody {
            inner,
            drained: flag,
        })
    });
    let mut resp = next.run(req).await;
    let failed = resp.status().is_client_error() || resp.status().is_server_error();
    if failed && !drained.load(Ordering::Acquire) {
        resp.headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("close"));
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_error_sent_with_the_request_body_unread_announces_the_close() {
        use axum::routing::post;
        use tower::ServiceExt;

        let router = axum::Router::new()
            .route("/reject", post(|| async { StatusCode::UNAUTHORIZED }))
            .route(
                "/read-then-reject",
                post(|_body: Bytes| async { StatusCode::UNAUTHORIZED }),
            )
            .route("/ignore", post(|| async { StatusCode::OK }))
            .layer(axum::middleware::from_fn(close_when_body_unread));
        for (path, body, version, closes) in [
            ("/reject", "{}", Version::HTTP_11, true),
            ("/reject", "", Version::HTTP_11, false),
            ("/reject", "{}", Version::HTTP_2, false),
            ("/read-then-reject", "{}", Version::HTTP_11, false),
            ("/ignore", "{}", Version::HTTP_11, false),
        ] {
            let request = Request::post(path)
                .version(version)
                .body(Body::from(body))
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(
                response.headers().contains_key(CONNECTION),
                closes,
                "{path} body={body:?} {version:?}"
            );
        }
    }

    #[test]
    fn a_session_bound_by_alias_still_has_its_provider_id() {
        let helm = json!({
            "catalog": {"provider_session_id": null},
            "primary_thread": {"id": "t"},
            "resume": {"provider_session_id": "native-1"},
        });
        assert_eq!(provider_session_id(&helm), Some("native-1"));
        let console = json!({"catalog": {"provider_session_id": "native-2"}, "resume": null});
        assert_eq!(provider_session_id(&console), Some("native-2"));
        assert_eq!(provider_session_id(&json!({"catalog": {}})), None);
    }

    /// The server never answers 502 or 504. Cloudflare replaces an origin 502 or 504 with
    /// its own HTML page, so a typed JSON body sent with either never reaches the browser,
    /// the CLI or the phone. A definite failure answers 424 and an unknown outcome or an
    /// unavailable upstream answers 503; both pass the edge with their body intact.
    #[test]
    fn the_server_never_answers_a_status_the_edge_replaces() {
        // Split so this file does not match itself.
        let banned = [
            concat!("BAD_", "GATEWAY"),
            concat!("GATEWAY_", "TIMEOUT"),
            concat!("from_u16(", "502)"),
            concat!("from_u16(", "504)"),
        ];
        let mut dirs = vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
        let mut read = 0;
        let mut found = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    read += 1;
                    for (index, line) in std::fs::read_to_string(&path).unwrap().lines().enumerate()
                    {
                        if banned.iter().any(|name| line.contains(name)) {
                            found.push(format!(
                                "{}:{}: {}",
                                path.display(),
                                index + 1,
                                line.trim()
                            ));
                        }
                    }
                }
            }
        }
        assert!(
            read > 20,
            "only {read} source files were read, so this proved nothing"
        );
        assert!(
            found.is_empty(),
            "answer 424 or 503 instead:\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn json_field_extractors_handle_edge_cases() {
        let obj = json!({
            "name": "  alice  ",
            "blank": "   ",
            "i_num": -7,
            "i_str": " 42 ",
            "u_num": 99,
            "u_str": "123",
            "b_true": true,
            "b_int": 1,
            "b_zero": 0,
        });
        assert_eq!(str_field(&obj, "name"), Some("alice"));
        assert_eq!(str_field(&obj, "blank"), None);
        assert_eq!(i64_field(&obj, "i_num"), Some(-7));
        assert_eq!(i64_field(&obj, "i_str"), Some(42));
        assert!(bool_field(&obj, "b_true"));
        assert!(bool_field(&obj, "b_int"));
        assert!(!bool_field(&obj, "b_zero"));
        assert!(!bool_field(&obj, "missing"));
    }
}
