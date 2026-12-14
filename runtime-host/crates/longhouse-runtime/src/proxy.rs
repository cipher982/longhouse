//! Transparent HTTP/SSE + WebSocket reverse proxy for unmigrated routes in strangler mode.
//!
//! Preserves:
//! - Streaming request bodies (no 16 MiB cap on storage-v2 envelopes or media uploads)
//! - Streaming response bodies (SSE `/api/agents/sessions/stream`, `/workspace/stream`)
//! - Original `Host` and `X-Forwarded-*` headers (for OAuth/SSO callbacks and secure cookies)
//! - Redirect responses (`301`/`302`/`307`/`308` returned to client, never followed internally)
//! - Full bidirectional WebSocket proxying (`/api/agents/control/ws`, `/api/ws`, etc.)
//!   including upstream HTTP rejection status propagation (`401`/`403`/`404`) and subprotocol negotiation.

use axum::body::Body;
use axum::extract::ws::{CloseFrame as AxumCloseFrame, Message as AxumMsg, Utf8Bytes, WebSocket};
use axum::extract::{FromRequestParts, Request, State, WebSocketUpgrade};
use axum::http::header::{HeaderName, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::{SinkExt, StreamExt, TryStreamExt};
use serde_json::json;
use std::sync::atomic::Ordering;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::{
    frame::coding::CloseCode, CloseFrame as TungCloseFrame,
};
use tokio_tungstenite::tungstenite::{Error as TungError, Message as TungMsg};

use crate::AppState;

pub static RUNTIME_HEADER_NAME: HeaderName = HeaderName::from_static("x-longhouse-runtime");
pub static RUNTIME_HEADER_RUST: HeaderValue = HeaderValue::from_static("rust");
pub static RUNTIME_HEADER_PROXY: HeaderValue = HeaderValue::from_static("proxy");

pub fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
    )
}

pub fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    let upgrade_ws = headers
        .get(axum::http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if !upgrade_ws {
        return false;
    }
    headers
        .get_all(axum::http::header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
}

fn upstream_ws_url(upstream: &str, path_and_query: &str) -> Result<String, String> {
    let trimmed = upstream.trim_end_matches('/');
    let base = if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        trimmed.to_string()
    } else {
        return Err(format!("unsupported upstream scheme: {upstream}"));
    };
    Ok(format!("{base}{path_and_query}"))
}

async fn proxy_websocket(state: AppState, req: Request) -> Response {
    let Some(upstream) = state.upstream.as_deref() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "route not implemented and no upstream configured"})),
        )
            .into_response();
    };
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/")
        .to_string();
    let ws_url = match upstream_ws_url(upstream, &path_and_query) {
        Ok(u) => u,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": format!("upstream ws url error: {err}")})),
            )
                .into_response();
        }
    };

    let (mut parts, _body) = req.into_parts();
    let ws_upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(up) => up,
        Err(rejection) => return rejection.into_response(),
    };

    let mut ws_req = match ws_url.into_client_request() {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": format!("upstream ws request error: {err}")})),
            )
                .into_response();
        }
    };

    // Forward client headers that upstream auth, origin, and host logic depend on.
    const FORWARD_WS_HEADERS: &[&str] = &[
        "host",
        "origin",
        "cookie",
        "authorization",
        "x-agents-token",
        "x-longhouse-machine-id",
        "x-forwarded-for",
        "x-forwarded-proto",
        "x-forwarded-host",
        "user-agent",
        "sec-websocket-protocol",
    ];
    for name in FORWARD_WS_HEADERS {
        let mut vals = parts.headers.get_all(*name).iter().peekable();
        if vals.peek().is_none() {
            continue;
        }
        if let Ok(hdr_name) = HeaderName::from_bytes(name.as_bytes()) {
            ws_req.headers_mut().remove(&hdr_name);
            for v in vals {
                if let Ok(hv) = HeaderValue::from_bytes(v.as_bytes()) {
                    ws_req.headers_mut().append(&hdr_name, hv);
                }
            }
        }
    }

    let (upstream_ws, upstream_resp) = match tokio_tungstenite::connect_async(ws_req).await {
        Ok(pair) => pair,
        Err(TungError::Http(resp)) => {
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let mut out = Response::builder().status(status);
            for (k, v) in resp.headers().iter() {
                if !is_hop_by_hop(k.as_str()) && !k.as_str().eq_ignore_ascii_case("content-length")
                {
                    if let (Ok(hn), Ok(hv)) = (
                        HeaderName::from_bytes(k.as_str().as_bytes()),
                        HeaderValue::from_bytes(v.as_bytes()),
                    ) {
                        out = out.header(hn, hv);
                    }
                }
            }
            out = out.header(RUNTIME_HEADER_NAME.clone(), RUNTIME_HEADER_PROXY.clone());
            let body = resp.into_body().unwrap_or_default();
            return out
                .body(Body::from(body))
                .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response());
        }
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": format!("upstream websocket error: {err}")})),
            )
                .into_response();
        }
    };

    state
        .metrics
        .proxied_ws_total
        .fetch_add(1, Ordering::Relaxed);

    let ws_upgrade = if let Some(proto) = upstream_resp
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
    {
        ws_upgrade.protocols([proto.to_string()])
    } else {
        ws_upgrade
    };

    let mut resp =
        ws_upgrade.on_upgrade(move |client_ws| bridge_websockets(client_ws, upstream_ws));
    resp.headers_mut()
        .insert(RUNTIME_HEADER_NAME.clone(), RUNTIME_HEADER_PROXY.clone());
    resp
}

async fn bridge_websockets(
    client_ws: WebSocket,
    upstream_ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    let (mut client_tx, mut client_rx) = client_ws.split();
    let (mut up_tx, mut up_rx) = upstream_ws.split();

    let c2u = async {
        while let Some(Ok(msg)) = client_rx.next().await {
            let tung_msg = match msg {
                AxumMsg::Text(t) => TungMsg::Text(t.as_str().into()),
                AxumMsg::Binary(b) => TungMsg::Binary(b),
                AxumMsg::Ping(p) => TungMsg::Ping(p),
                AxumMsg::Pong(p) => TungMsg::Pong(p),
                AxumMsg::Close(cf) => {
                    let tcf = cf.map(|f| TungCloseFrame {
                        code: CloseCode::from(f.code),
                        reason: f.reason.as_str().into(),
                    });
                    let _ = up_tx.send(TungMsg::Close(tcf)).await;
                    break;
                }
            };
            if up_tx.send(tung_msg).await.is_err() {
                break;
            }
        }
        let _ = up_tx.close().await;
    };

    let u2c = async {
        while let Some(Ok(msg)) = up_rx.next().await {
            let axum_msg = match msg {
                TungMsg::Text(t) => AxumMsg::Text(Utf8Bytes::from(t.as_str())),
                TungMsg::Binary(b) => AxumMsg::Binary(b),
                TungMsg::Ping(p) => AxumMsg::Ping(p),
                TungMsg::Pong(p) => AxumMsg::Pong(p),
                TungMsg::Close(cf) => {
                    let acf = cf.map(|f| AxumCloseFrame {
                        code: u16::from(f.code),
                        reason: Utf8Bytes::from(f.reason.as_str()),
                    });
                    let _ = client_tx.send(AxumMsg::Close(acf)).await;
                    break;
                }
                TungMsg::Frame(_) => continue,
            };
            if client_tx.send(axum_msg).await.is_err() {
                break;
            }
        }
        let _ = client_tx.close().await;
    };

    tokio::select! {
        _ = c2u => {}
        _ = u2c => {}
    }
}

fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.trim_start()
                .to_ascii_lowercase()
                .starts_with("text/event-stream")
        })
}

/// Resolves once the runtime starts draining; never if the admission is dropped.
async fn drain_started(mut drain: tokio::sync::watch::Receiver<bool>) {
    loop {
        if *drain.borrow_and_update() {
            return;
        }
        if drain.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn send_upstream_http(state: &AppState, req: Request) -> Result<reqwest::Response, String> {
    let upstream = state
        .upstream
        .as_deref()
        .ok_or_else(|| "no upstream configured".to_string())?;
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let url = format!("{}{}", upstream.trim_end_matches('/'), path_and_query);
    let method = req.method().clone();
    let headers = req.headers().clone();

    let has_body_header = headers.contains_key(axum::http::header::CONTENT_LENGTH)
        || headers.contains_key(axum::http::header::TRANSFER_ENCODING);
    let content_length_zero = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        == Some("0");

    let mut builder = state.http.request(method.clone(), url);
    if !content_length_zero
        && (has_body_header
            || !matches!(
                method,
                axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
            ))
    {
        // Stream request body directly without a 16 MiB buffer cap so large
        // storage-v2 envelopes and media uploads pass through at wire speed.
        let body_stream = req
            .into_body()
            .into_data_stream()
            .map_err(std::io::Error::other);
        builder = builder.body(reqwest::Body::wrap_stream(body_stream));
    }

    for (name, value) in headers.iter() {
        // Preserve `Host` (and `X-Forwarded-*`) so upstream sees the public hostname.
        if !is_hop_by_hop(name.as_str()) {
            builder = builder.header(name, value);
        }
    }
    builder.send().await.map_err(|err| err.to_string())
}

pub async fn proxy_fallback(State(state): State<AppState>, req: Request) -> Response {
    if state.upstream.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "route not implemented and no upstream configured"})),
        )
            .into_response();
    }
    if is_websocket_upgrade(req.headers()) {
        return proxy_websocket(state, req).await;
    }
    state
        .metrics
        .proxied_requests_total
        .fetch_add(1, Ordering::Relaxed);
    match send_upstream_http(&state, req).await {
        Ok(resp) => {
            let status = resp.status();
            let headers = resp.headers().clone();
            let stream = resp.bytes_stream().map_err(std::io::Error::other);
            // An event stream never ends on its own, and axum's graceful
            // shutdown waits for every open response: one browser's SSE held
            // the draining runtime until serve killed it 5 s later, on every
            // deploy. A drain ends proxied event streams; the client
            // reconnects to the next process like after any drop.
            let body = if is_event_stream(&headers) {
                Body::from_stream(
                    stream.take_until(drain_started(state.admission.subscribe_drain())),
                )
            } else {
                Body::from_stream(stream)
            };
            let mut out = Response::builder().status(status);
            for (k, v) in headers.iter() {
                if !is_hop_by_hop(k.as_str()) && !k.as_str().eq_ignore_ascii_case("content-length")
                {
                    out = out.header(k, v);
                }
            }
            out = out.header(RUNTIME_HEADER_NAME.clone(), RUNTIME_HEADER_PROXY.clone());
            out.body(body)
                .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"detail": format!("upstream error: {err}")})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthConfig;
    use crate::build_router;
    use axum::extract::ws::WebSocketUpgrade;
    use axum::routing::{get, options, post};
    use axum::Router;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    async fn spawn_router(router: Router) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        });
        addr
    }

    fn test_strangler_tenant(upstream_url: String) -> crate::context::TenantContext {
        let host = Arc::new(
            crate::context::HostContext::new(crate::context::HostContextConfig {
                build_info: crate::routes_health::load_build_info().clone(),
                frontend_dist_dir: None,
                static_dir: None,
                normalizer: crate::normalizer_pool::NormalizerPoolConfig::default(),
                embedder: crate::embedder::EmbedderConfig::default(),
            })
            .unwrap(),
        );
        crate::context::TenantContext::open(
            host,
            crate::context::TenantConfig {
                tenant_id: "proxy-test".to_string(),
                catalog: crate::context::CatalogConfig::Uds {
                    catalog_socket: Path::new("/tmp/nonexistent-lh-test.sock").to_path_buf(),
                    reader_socket: None,
                },
                search: crate::context::SearchConfig::Disabled,
                objects_root: Path::new("/tmp/nonexistent-lh-objects").to_path_buf(),
                data_dir: Path::new("/tmp/nonexistent-lh-data").to_path_buf(),
                upstream: Some(upstream_url),
                auth: AuthConfig {
                    auth_disabled: true,
                    jwt_secret: Some("test-secret-0123456789".to_string()),
                    default_owner_id: 1,
                    control_plane_auth: false,
                },
                agents_rate_limit_max_requests: 600,
                default_list_days_back: 14,
                internal_api_secret: None,
                public_origin_configured: false,
                projectors: crate::projectors::ProjectorsConfig::default(),
                utility: crate::routes_utility::UtilityConfig::default(),
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_drain_ends_proxied_event_streams_so_graceful_shutdown_finishes() {
        // An upstream SSE that never ends, like /api/timeline/machines/stream.
        let upstream = Router::new().route(
            "/api/timeline/machines/stream",
            get(|| async {
                let ticks = futures_util::stream::unfold(0u64, |n| async move {
                    if n > 0 {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    Some((
                        Ok::<_, std::io::Error>(axum::body::Bytes::from(": ping\n\n")),
                        n + 1,
                    ))
                });
                (
                    [("content-type", "text/event-stream")],
                    Body::from_stream(ticks),
                )
            }),
        );
        let up_addr = spawn_router(upstream).await;
        let _tenant = test_strangler_tenant(format!("http://{up_addr}"));
        let front_state = _tenant.app_state();
        let admission = front_state.admission.clone();
        let router = build_router(front_state, false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let front_addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let served = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.await;
                    admission.begin_drain();
                })
                .await
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .get(format!("http://{front_addr}/api/timeline/machines/stream"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut body = resp.bytes_stream();
        assert!(body.next().await.unwrap().is_ok());

        stop_tx.send(()).unwrap();
        let finished = tokio::time::timeout(Duration::from_secs(2), served).await;
        assert!(
            finished.is_ok(),
            "graceful shutdown waited on the open event stream"
        );
        let rest = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(chunk) = body.next().await {
                if chunk.is_err() {
                    break;
                }
            }
        })
        .await;
        assert!(
            rest.is_ok(),
            "the client's event stream did not end at the drain"
        );
    }

    #[tokio::test]
    async fn proxy_preserves_host_redirects_large_streaming_body_and_options() {
        let upstream = Router::new()
            .route(
                "/echo-host",
                get(|headers: HeaderMap| async move {
                    let h = headers
                        .get("host")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    (StatusCode::OK, h)
                }),
            )
            .route(
                "/redirect-me",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [("location", "https://control.example/login")],
                    )
                }),
            )
            .route(
                "/upload",
                post(|body: axum::body::Bytes| async move { Json(json!({"bytes": body.len()})) }),
            )
            .route(
                "/api/timeline/filters",
                options(|| async {
                    (
                        StatusCode::NO_CONTENT,
                        [("access-control-allow-methods", "GET, OPTIONS")],
                    )
                }),
            )
            .layer(axum::extract::DefaultBodyLimit::disable());
        let up_addr = spawn_router(upstream).await;
        let _tenant = test_strangler_tenant(format!("http://{up_addr}"));
        let front_state = _tenant.app_state();
        let front_addr = spawn_router(build_router(front_state, false)).await;

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap();

        // 1. Host header preserved + X-Longhouse-Runtime: proxy
        let host_resp = client
            .get(format!("http://{front_addr}/echo-host"))
            .header("host", "david010.longhouse.ai")
            .send()
            .await
            .unwrap();
        assert_eq!(host_resp.status(), StatusCode::OK);
        assert_eq!(
            host_resp
                .headers()
                .get("x-longhouse-runtime")
                .and_then(|v| v.to_str().ok()),
            Some("proxy")
        );
        assert_eq!(host_resp.text().await.unwrap(), "david010.longhouse.ai");

        // 2. 302 redirect is returned directly, NOT followed by the proxy
        let redir = client
            .get(format!("http://{front_addr}/redirect-me"))
            .send()
            .await
            .unwrap();
        assert_eq!(redir.status(), StatusCode::FOUND);
        assert_eq!(
            redir
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok()),
            Some("https://control.example/login")
        );

        // 3. >16 MiB body streams through without hitting the old 16 MiB buffer cap
        let big_payload = vec![b'x'; 18 * 1024 * 1024];
        let up_res = client
            .post(format!("http://{front_addr}/upload"))
            .body(big_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(up_res.status(), StatusCode::OK);
        let up_json: serde_json::Value = up_res.json().await.unwrap();
        assert_eq!(up_json["bytes"], 18 * 1024 * 1024);

        // 4. OPTIONS on a Rust-owned GET route falls through to upstream via method_not_allowed_fallback
        let opt = client
            .request(
                reqwest::Method::OPTIONS,
                format!("http://{front_addr}/api/timeline/filters"),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(opt.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            opt.headers()
                .get("x-longhouse-runtime")
                .and_then(|v| v.to_str().ok()),
            Some("proxy")
        );

        // 5. Native Rust route stamps X-Longhouse-Runtime: rust
        let metrics = client
            .get(format!("http://{front_addr}/_rust/metrics"))
            .send()
            .await
            .unwrap();
        assert_eq!(metrics.status(), StatusCode::OK);
        assert_eq!(
            metrics
                .headers()
                .get("x-longhouse-runtime")
                .and_then(|v| v.to_str().ok()),
            Some("rust")
        );
        let m_json: serde_json::Value = metrics.json().await.unwrap();
        assert_eq!(m_json["strangler_mode"], true);
        assert!(m_json["proxied_requests_total"].as_u64().unwrap() >= 4);
    }

    #[tokio::test]
    async fn proxy_bridges_websockets_and_propagates_auth_rejection() {
        let upstream = Router::new().route(
            "/api/agents/control/ws",
            get(|headers: HeaderMap, ws: WebSocketUpgrade| async move {
                let tok = headers
                    .get("x-agents-token")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if tok != "zdt_good" {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"detail": "bad ws token"})),
                    )
                        .into_response();
                }
                let seen_host = headers
                    .get("host")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                ws.on_upgrade(move |mut socket| async move {
                    let _ = socket
                        .send(AxumMsg::Text(Utf8Bytes::from(format!("host:{seen_host}"))))
                        .await;
                    while let Some(Ok(msg)) = socket.next().await {
                        match msg {
                            AxumMsg::Text(t) => {
                                let _ = socket
                                    .send(AxumMsg::Text(Utf8Bytes::from(format!("echo:{t}"))))
                                    .await;
                            }
                            AxumMsg::Binary(b) => {
                                let _ = socket.send(AxumMsg::Binary(b)).await;
                            }
                            AxumMsg::Close(_) => break,
                            _ => {}
                        }
                    }
                })
            }),
        );
        let up_addr = spawn_router(upstream).await;
        let _tenant = test_strangler_tenant(format!("http://{up_addr}"));
        let front_state = _tenant.app_state();
        let front_addr = spawn_router(build_router(front_state, false)).await;

        // 1. Rejected WS upgrade returns exact 401 from upstream
        let bad_req = format!("ws://{front_addr}/api/agents/control/ws")
            .into_client_request()
            .unwrap();
        match tokio_tungstenite::connect_async(bad_req).await {
            Err(TungError::Http(resp)) => assert_eq!(resp.status().as_u16(), 401),
            other => panic!("expected 401 HTTP rejection, got {other:?}"),
        }

        // 2. Valid WS upgrade forwards X-Agents-Token + Host and bridges Text + Binary frames
        let mut good_req = format!("ws://{front_addr}/api/agents/control/ws")
            .into_client_request()
            .unwrap();
        good_req
            .headers_mut()
            .insert("x-agents-token", HeaderValue::from_static("zdt_good"));
        good_req
            .headers_mut()
            .insert("host", HeaderValue::from_static("david010.longhouse.ai"));

        let (mut ws, _resp) = tokio_tungstenite::connect_async(good_req).await.unwrap();
        let greeting = ws.next().await.unwrap().unwrap();
        assert_eq!(greeting, TungMsg::Text("host:david010.longhouse.ai".into()));

        ws.send(TungMsg::Text("hello-rust".into())).await.unwrap();
        let echoed = ws.next().await.unwrap().unwrap();
        assert_eq!(echoed, TungMsg::Text("echo:hello-rust".into()));

        ws.send(TungMsg::Binary(vec![1, 2, 3, 4].into()))
            .await
            .unwrap();
        let bin = ws.next().await.unwrap().unwrap();
        assert_eq!(bin, TungMsg::Binary(vec![1, 2, 3, 4].into()));

        let _ = ws.close(None).await;
    }

    #[tokio::test]
    async fn hosted_rs256_browser_cookie_delegates_all_intercepted_browser_routes_to_upstream() {
        let echo_cookie = |route: &'static str| {
            move |headers: HeaderMap| async move {
                let cookie = headers
                    .get("cookie")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                Json(json!({
                    "route": route,
                    "saw_cookie": cookie.contains("__Host-lh_session="),
                }))
            }
        };
        let upstream = Router::new()
            .route(
                "/api/timeline/machines/{device_id}/workspaces",
                get(echo_cookie("workspaces")),
            )
            .route("/api/timeline/filters", get(echo_cookie("filters")))
            .route(
                "/api/timeline/sessions/summary",
                get(echo_cookie("summary")),
            )
            .route(
                "/api/timeline/sessions/{session_id}/turn-index",
                get(echo_cookie("turn-index")),
            );
        let up_addr = spawn_router(upstream).await;
        let _tenant = test_strangler_tenant(format!("http://{up_addr}"));
        let mut front_state = _tenant.app_state();
        front_state.auth.auth_disabled = false;
        front_state.auth.control_plane_auth = true;
        let front_addr = spawn_router(build_router(front_state, false)).await;

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let rs256_tok =
            "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJjcC0xIiwiZXhwIjo5OTk5OTk5OTk5fQ.sig";

        let routes = [
            (
                "/api/timeline/machines/cube-ws/workspaces?limit=12",
                "workspaces",
            ),
            ("/api/timeline/filters", "filters"),
            ("/api/timeline/sessions/summary", "summary"),
            ("/api/timeline/sessions/sess-1/turn-index", "turn-index"),
        ];

        for (path, expected_route) in routes {
            // Hosted RS256 browser cookie must proxy to upstream (never 401 unsupported_alg).
            let resp = client
                .get(format!("http://{front_addr}{path}"))
                .header("cookie", format!("__Host-lh_session={rs256_tok}"))
                .send()
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "RS256 cookie failed on {path}"
            );
            assert_eq!(
                resp.headers()
                    .get("x-longhouse-runtime")
                    .and_then(|v| v.to_str().ok()),
                Some("proxy"),
                "expected upstream proxy header on {path}"
            );
            let body: serde_json::Value = resp.json().await.unwrap();
            assert_eq!(body["route"], expected_route, "wrong route on {path}");
            assert_eq!(body["saw_cookie"], true, "cookie not forwarded on {path}");

            // Missing cookie must still fail closed with 401 without calling upstream.
            let unauth = client
                .get(format!("http://{front_addr}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(
                unauth.status(),
                StatusCode::UNAUTHORIZED,
                "unauthenticated request did not 401 on {path}"
            );
        }
    }
}
