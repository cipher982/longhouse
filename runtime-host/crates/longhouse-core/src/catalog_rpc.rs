//! Strict `LHR2` Unix-domain-socket RPC client speaking `catalogd` / `searchd` v2 framing.
//!
//! Wire format (`server/zerg/catalogd/protocol.py`):
//!   `b"LHR2"` (4 bytes) + payload length `u32` big-endian (4 bytes) + UTF-8 JSON object.
//! Max payload size: 8 MiB.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::Mutex;
use uuid::Uuid;

pub const MAGIC: &[u8; 4] = b"LHR2";
pub const PROTOCOL_VERSION: u32 = 2;
pub const MAX_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
pub const HEADER_BYTES: usize = 8;

/// Background/read-only methods routed to `reader.sock` when configured
/// (mirrors `server/zerg/catalogd/routing.py::READER_METHODS`).
pub const READER_METHODS: &[&str] = &[
    "auth.device.list.v2",
    "auth.owner.get.v2",
    "auth.user.get_cp.v2",
    "deployment.read_consistency.v2",
    "machine.enrollment.list.v2",
    "machine.presence.policy.v2",
    "machine.sleeps.read.v2",
    "projector.coverage.read.v2",
    "projector.state.list_lag.v2",
    "render.shadow.candidates.v2",
    "render.shadow.summary.v2",
    "session.active.list.v2",
    "session.alias.resolve.v2",
    "session.input.queued.list.v2",
    "session.prefix.resolve.v2",
    "session.provider_facts.list.v2",
    "session.provider_recency.list.v2",
    "session.provider_versions.summary.v2",
    "storage.churn.health.v2",
    "storage.media.exists.batch.v2",
    "storage.media.read.v2",
    "storage.raw_object.exists.batch.v2",
    "storage.render.objects.known.batch.v2",
    "storage.render.unserved.health.v2",
    "storage.session.canary.lookup.v2",
    "storage.session.owned.list.v2",
    "storage.session.projector.raw_manifest.v2",
    "storage.session.projector.read.v2",
    "storage.session.purge_manifest.v2",
    "storage.session.raw_manifest.v2",
    "storage.session.raw_neighborhood.v2",
    "storage.session.rebuild_inputs.page.v2",
    "storage.session.rebuild_inputs.v2",
    "storage.session.render_manifest.v2",
    "storage.session.render_objects.ids.v2",
    "storage.session.render_objects.list.v2",
    "storage.session.render_objects.read.v2",
    "storage.session.title.candidates.v2",
    "storage.session.turn_index.v2",
    "storage.source_epoch.manifest.v2",
    "storage.source_epoch.precheck.v2",
    "storage.source_resume.read.v2",
    "storage.telemetry.summary.v2",
];

#[derive(Debug, Error)]
pub enum CatalogRpcClientError {
    #[error("catalog RPC unavailable: {0}")]
    Unavailable(String),
    #[error("catalog RPC protocol error ({code}): {message}")]
    Protocol { code: String, message: String },
    #[error("catalog RPC remote error ({code}): {message}")]
    Remote {
        code: String,
        message: String,
        retryable: bool,
        retry_after_ms: Option<u64>,
        details: Value,
    },
    #[error("catalog RPC frame exceeds 8 MiB limit")]
    FrameTooLarge,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogRpcRequest {
    pub v: u32,
    pub id: String,
    pub method: String,
    pub deadline_mono_ns: String,
    pub params: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogRpcErrorBody {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    pub details: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogRpcResponse {
    pub v: u32,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<CatalogRpcErrorBody>,
}

/// Encode one `CatalogRpcRequest` as `LHR2 + u32be length + compact UTF-8 JSON`.
pub fn encode_request_frame(request: &CatalogRpcRequest) -> Result<Vec<u8>, CatalogRpcClientError> {
    let payload = serde_json::to_vec(request).map_err(|err| CatalogRpcClientError::Protocol {
        code: "invalid_request".to_string(),
        message: err.to_string(),
    })?;
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err(CatalogRpcClientError::FrameTooLarge);
    }
    let mut frame = Vec::with_capacity(HEADER_BYTES + payload.len());
    frame.extend_from_slice(MAGIC);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Decode one complete `CatalogRpcResponse` frame from bytes.
pub fn decode_response_frame(frame: &[u8]) -> Result<CatalogRpcResponse, CatalogRpcClientError> {
    if frame.len() < HEADER_BYTES {
        return Err(CatalogRpcClientError::Protocol {
            code: "invalid_request".to_string(),
            message: "truncated frame header".to_string(),
        });
    }
    if &frame[..4] != MAGIC {
        return Err(CatalogRpcClientError::Protocol {
            code: "invalid_request".to_string(),
            message: "invalid frame magic".to_string(),
        });
    }
    let len = u32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]]) as usize;
    if len > MAX_PAYLOAD_BYTES {
        return Err(CatalogRpcClientError::FrameTooLarge);
    }
    if frame.len() != HEADER_BYTES + len {
        return Err(CatalogRpcClientError::Protocol {
            code: "invalid_request".to_string(),
            message: "frame length mismatch".to_string(),
        });
    }
    serde_json::from_slice::<CatalogRpcResponse>(&frame[HEADER_BYTES..]).map_err(|err| {
        CatalogRpcClientError::Protocol {
            code: "invalid_request".to_string(),
            message: format!("invalid response JSON: {err}"),
        }
    })
}

async fn read_response_frame(
    stream: &mut UnixStream,
) -> Result<CatalogRpcResponse, CatalogRpcClientError> {
    let mut header = [0u8; HEADER_BYTES];
    stream
        .read_exact(&mut header)
        .await
        .map_err(|err| CatalogRpcClientError::Unavailable(format!("read header: {err}")))?;
    if &header[..4] != MAGIC {
        return Err(CatalogRpcClientError::Protocol {
            code: "invalid_request".to_string(),
            message: "invalid frame magic".to_string(),
        });
    }
    let len = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if len > MAX_PAYLOAD_BYTES {
        return Err(CatalogRpcClientError::FrameTooLarge);
    }
    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .await
        .map_err(|err| CatalogRpcClientError::Unavailable(format!("read payload: {err}")))?;
    serde_json::from_slice::<CatalogRpcResponse>(&payload).map_err(|err| {
        CatalogRpcClientError::Protocol {
            code: "invalid_request".to_string(),
            message: format!("invalid response JSON: {err}"),
        }
    })
}

/// Encode one `CatalogRpcResponse` as `LHR2 + u32be length + compact UTF-8 JSON`.
pub fn encode_response_frame(
    response: &CatalogRpcResponse,
) -> Result<Vec<u8>, CatalogRpcClientError> {
    let payload = serde_json::to_vec(response).map_err(|err| CatalogRpcClientError::Protocol {
        code: "internal".to_string(),
        message: err.to_string(),
    })?;
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err(CatalogRpcClientError::FrameTooLarge);
    }
    let mut frame = Vec::with_capacity(HEADER_BYTES + payload.len());
    frame.extend_from_slice(MAGIC);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Read one `CatalogRpcRequest` frame from a connected Unix stream.
/// Returns `Ok(None)` on clean EOF at frame boundary.
pub async fn read_request_frame(
    stream: &mut UnixStream,
) -> Result<Option<CatalogRpcRequest>, CatalogRpcClientError> {
    let mut header = [0u8; HEADER_BYTES];
    let mut read = 0usize;
    while read < HEADER_BYTES {
        let n = stream.read(&mut header[read..]).await.map_err(|err| {
            CatalogRpcClientError::Unavailable(format!("read request header: {err}"))
        })?;
        if n == 0 {
            if read == 0 {
                return Ok(None);
            }
            return Err(CatalogRpcClientError::Unavailable(
                "truncated request header".to_string(),
            ));
        }
        read += n;
    }
    if &header[..4] != MAGIC {
        return Err(CatalogRpcClientError::Protocol {
            code: "invalid_request".to_string(),
            message: "invalid frame magic".to_string(),
        });
    }
    let len = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if len > MAX_PAYLOAD_BYTES {
        return Err(CatalogRpcClientError::FrameTooLarge);
    }
    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .await
        .map_err(|err| CatalogRpcClientError::Unavailable(format!("read request body: {err}")))?;
    let req: CatalogRpcRequest =
        serde_json::from_slice(&payload).map_err(|err| CatalogRpcClientError::Protocol {
            code: "invalid_request".to_string(),
            message: format!("invalid request JSON: {err}"),
        })?;
    if req.v != PROTOCOL_VERSION {
        return Err(CatalogRpcClientError::Protocol {
            code: "unsupported_version".to_string(),
            message: format!("unsupported protocol version {}", req.v),
        });
    }
    Ok(Some(req))
}

/// Write one `CatalogRpcResponse` frame to a connected Unix stream.
pub async fn write_response_frame(
    stream: &mut UnixStream,
    response: &CatalogRpcResponse,
) -> Result<(), CatalogRpcClientError> {
    let frame = encode_response_frame(response)?;
    stream
        .write_all(&frame)
        .await
        .map_err(|err| CatalogRpcClientError::Unavailable(format!("write response: {err}")))
}

/// Read Linux/Unix `CLOCK_MONOTONIC` in nanoseconds (matches Python `time.monotonic_ns()`).
pub fn monotonic_ns_now() -> u64 {
    #[cfg(unix)]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
            return (ts.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(ts.tv_nsec as u64);
        }
    }
    0
}

fn new_request_id() -> String {
    Uuid::new_v4().simple().to_string()
}

struct PooledSocket {
    path: PathBuf,
    idle: Mutex<Vec<UnixStream>>,
    max_idle: usize,
}

impl PooledSocket {
    fn new(path: PathBuf, max_idle: usize) -> Self {
        Self {
            path,
            idle: Mutex::new(Vec::with_capacity(max_idle)),
            max_idle,
        }
    }

    async fn checkout(&self) -> Result<(UnixStream, bool), CatalogRpcClientError> {
        {
            let mut guard = self.idle.lock().await;
            if let Some(stream) = guard.pop() {
                return Ok((stream, true));
            }
        }
        let stream = UnixStream::connect(&self.path).await.map_err(|err| {
            CatalogRpcClientError::Unavailable(format!("connect {}: {err}", self.path.display()))
        })?;
        Ok((stream, false))
    }

    async fn checkin(&self, stream: UnixStream) {
        let mut guard = self.idle.lock().await;
        if guard.len() < self.max_idle {
            guard.push(stream);
        }
    }
}

/// Async pooled Unix-socket client for `catalogd` (with optional `reader.sock`).
#[derive(Clone)]
pub struct CatalogClient {
    primary: Arc<PooledSocket>,
    reader: Option<Arc<PooledSocket>>,
    default_timeout: Duration,
}

impl CatalogClient {
    pub fn new(
        socket_path: impl AsRef<Path>,
        reader_socket_path: Option<&Path>,
        default_timeout: Duration,
    ) -> Self {
        Self {
            primary: Arc::new(PooledSocket::new(socket_path.as_ref().to_path_buf(), 16)),
            reader: reader_socket_path.map(|p| Arc::new(PooledSocket::new(p.to_path_buf(), 8))),
            default_timeout,
        }
    }

    fn pool_for(&self, method: &str) -> &Arc<PooledSocket> {
        if let Some(reader) = &self.reader {
            if READER_METHODS.contains(&method) {
                return reader;
            }
        }
        &self.primary
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, CatalogRpcClientError> {
        self.call_with_timeout(method, params, self.default_timeout)
            .await
    }

    pub async fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CatalogRpcClientError> {
        let pool = self.pool_for(method);
        let id = new_request_id();
        let deadline_ns = monotonic_ns_now().saturating_add(timeout.as_nanos() as u64);
        let request = CatalogRpcRequest {
            v: PROTOCOL_VERSION,
            id: id.clone(),
            method: method.to_string(),
            deadline_mono_ns: deadline_ns.to_string(),
            params,
            request_id: None,
        };
        let frame = encode_request_frame(&request)?;

        // Try pooled socket first; if a reused idle socket closed on the server
        // side, reconnect once cleanly on a fresh socket.
        let mut attempts = 0;
        loop {
            attempts += 1;
            let (mut stream, was_reused) = tokio::time::timeout(timeout, pool.checkout())
                .await
                .map_err(|_| {
                CatalogRpcClientError::Unavailable("connect timeout".to_string())
            })??;

            let exchange = tokio::time::timeout(timeout, async {
                stream
                    .write_all(&frame)
                    .await
                    .map_err(|err| CatalogRpcClientError::Unavailable(format!("write: {err}")))?;
                read_response_frame(&mut stream).await
            })
            .await;

            match exchange {
                Ok(Ok(response)) => {
                    if response.id != id {
                        return Err(CatalogRpcClientError::Protocol {
                            code: "invalid_request".to_string(),
                            message: format!(
                                "response id mismatch: expected {id}, got {}",
                                response.id
                            ),
                        });
                    }
                    pool.checkin(stream).await;
                    if let Some(err) = response.error {
                        return Err(CatalogRpcClientError::Remote {
                            code: err.code,
                            message: err.message,
                            retryable: err.retryable,
                            retry_after_ms: err.retry_after_ms,
                            details: err.details,
                        });
                    }
                    return Ok(response.result.unwrap_or(Value::Null));
                }
                Ok(Err(CatalogRpcClientError::Unavailable(_))) if was_reused && attempts < 2 => {
                    continue;
                }
                Ok(Err(err)) => return Err(err),
                Err(_) => {
                    return Err(CatalogRpcClientError::Unavailable(format!(
                        "RPC {method} timed out after {}ms",
                        timeout.as_millis()
                    )));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::net::UnixListener;

    #[test]
    fn encodes_lhr2_frame_with_big_endian_length() {
        let req = CatalogRpcRequest {
            v: PROTOCOL_VERSION,
            id: "0123456789abcdef0123456789abcdef".to_string(),
            method: "ping.v2".to_string(),
            deadline_mono_ns: "12345".to_string(),
            params: json!({}),
            request_id: None,
        };
        let frame = encode_request_frame(&req).unwrap();
        assert_eq!(&frame[..4], b"LHR2");
        let len = u32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]]) as usize;
        assert_eq!(frame.len(), HEADER_BYTES + len);
        let parsed: Value = serde_json::from_slice(&frame[HEADER_BYTES..]).unwrap();
        assert_eq!(parsed["method"], "ping.v2");
    }

    #[tokio::test]
    async fn roundtrips_over_unix_socket_with_connection_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("catalogd.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            for _ in 0..2 {
                let mut hdr = [0u8; HEADER_BYTES];
                conn.read_exact(&mut hdr).await.unwrap();
                assert_eq!(&hdr[..4], b"LHR2");
                let len = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
                let mut body = vec![0u8; len];
                conn.read_exact(&mut body).await.unwrap();
                let req: CatalogRpcRequest = serde_json::from_slice(&body).unwrap();
                let resp = json!({
                    "v": 2,
                    "id": req.id,
                    "result": {"ready": true, "echo": req.method}
                });
                let payload = serde_json::to_vec(&resp).unwrap();
                let mut out = Vec::with_capacity(HEADER_BYTES + payload.len());
                out.extend_from_slice(MAGIC);
                out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                out.extend_from_slice(&payload);
                conn.write_all(&out).await.unwrap();
            }
        });

        let client = CatalogClient::new(&sock, None, Duration::from_secs(2));
        let first = client.call("ping.v2", json!({})).await.unwrap();
        let second = client.call("ping.v2", json!({})).await.unwrap();
        assert_eq!(first["ready"], true);
        assert_eq!(second["echo"], "ping.v2");
        server.await.unwrap();
    }
}
