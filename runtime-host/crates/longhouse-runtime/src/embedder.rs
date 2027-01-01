//! Host-wide embedding infrastructure for `longhouse-runtime` and standalone `embedd`.
//!
//! Architectural invariants:
//! - **Host-wide, zero tenant state:** [`HostEmbedder`] lives inside `HostContext` and is
//!   shared safely across every tenant in one process.
//! - **Lazy initialization:** [`HostEmbedder::new`] performs zero blocking I/O, loads no ONNX
//!   weights, and spawns no inference threads. Backends connect or load on first use (or
//!   explicit [`HostEmbedder::warm`]).
//! - **Typed startup config:** environment variables are read ONCE in
//!   [`EmbedderConfig::from_env`], never inside request handlers or inference hot paths.
//! - **Bounded concurrency & queues:** query, document, and truncation lanes have explicit
//!   semaphore limits and admission caps matching `server/zerg/embedd/server.py`.
//! - **Safety & vector contract:** symlinks on `model_fp16.onnx` and `tokenizer.json` are
//!   refused; Matryoshka prefix truncation (`..dims`) is followed by L2 renormalization;
//!   NaN, Inf, and near-zero norms (`<= 1e-6`) are rejected loudly.


use std::collections::VecDeque;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::header::{HeaderName, HeaderValue, CONTENT_LENGTH, RETRY_AFTER};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Semaphore;

pub const DEFAULT_EMBEDDING_MODEL: &str = "google/embeddinggemma-300m";
pub const DEFAULT_EMBEDDING_DIMS: usize = 256;
pub const DEFAULT_EMBEDDING_OUTPUT_NAME: &str = "sentence_embedding";
pub const DEFAULT_QUERY_PREFIX: &str = "task: search result | query: ";
pub const DEFAULT_DOCUMENT_PREFIX: &str = "title: none | text: ";
pub const DEFAULT_ARTIFACT_REVISION: &str = "5090578d9565bb06545b4552f76e6bc2c93e4a66";
pub const DEFAULT_EMBEDDING_PROJECTOR_ID: &str = "embeddings-5090578d9565-256d-p3";

pub const DEFAULT_EMBED_THREADS: usize = 4;
/// Query embeddings get their own ONNX session and daemon slots. Sharing one
/// session with three concurrent document streams put query embedding at p50
/// 3,975 ms / p95 4,221 ms; on its own session it is 110 ms / 299 ms. A document
/// read timeout must not mark the embedder not ready (it once failed every
/// later query with "not initialized"), and the embedder connects at startup so
/// the first dense query after a restart does not fail.
pub const DEFAULT_EMBED_QUERY_THREADS: usize = 2;
pub const DEFAULT_EMBED_MAX_TOKENS: usize = 2048;
pub const DEFAULT_EMBED_DOCUMENT_MICROBATCH: usize = 1;
pub const DEFAULT_EMBEDD_MAX_CONCURRENCY: usize = 2;
pub const DEFAULT_EMBEDD_MAX_QUEUE: usize = 16;

pub const MAX_BATCH_TEXTS: usize = 512;
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024; // 8 MiB
pub const MAX_TEXT_CHARS: usize = 256 * 1024; // 256 KiB chars per text
pub const MAX_BATCH_CHARS: usize = 2 * 1024 * 1024; // 2 MiB chars per batch

const REMOTE_TRUNCATE_MAX_CHARS: usize = 240 * 1024;
const REMOTE_TRUNCATE_BATCH_SIZE: usize = 32;
const REMOTE_TRUNCATE_BATCH_CHARS: usize = 512 * 1024;
const MIN_VECTOR_NORM: f64 = 1e-6;

// ---------------------------------------------------------------------------
// Configuration (resolved once at startup)
// ---------------------------------------------------------------------------

#[cfg_attr(not(feature = "local-embedder"), allow(dead_code))]
#[derive(Debug, Clone)]
pub struct EmbedderConfig {
    pub remote_url: Option<String>,
    pub model_dir: Option<PathBuf>,
    pub model: String,
    pub dims: usize,
    pub output_name: String,
    pub query_prefix: String,
    pub document_prefix: String,
    pub artifact_revision: String,
    pub projector_id: String,
    pub intra_op_threads: usize,
    pub query_threads: usize,
    pub max_tokens: usize,
    pub document_microbatch: usize,
    pub max_concurrency: usize,
    pub max_queue: usize,
    pub projector_disabled: bool,
    pub query_timeout: Duration,
    pub document_timeout: Duration,
}

impl Default for EmbedderConfig {
    fn default() -> Self {
        Self {
            remote_url: None,
            model_dir: None,
            model: DEFAULT_EMBEDDING_MODEL.to_string(),
            dims: DEFAULT_EMBEDDING_DIMS,
            output_name: DEFAULT_EMBEDDING_OUTPUT_NAME.to_string(),
            query_prefix: DEFAULT_QUERY_PREFIX.to_string(),
            document_prefix: DEFAULT_DOCUMENT_PREFIX.to_string(),
            artifact_revision: DEFAULT_ARTIFACT_REVISION.to_string(),
            projector_id: DEFAULT_EMBEDDING_PROJECTOR_ID.to_string(),
            intra_op_threads: DEFAULT_EMBED_THREADS,
            query_threads: DEFAULT_EMBED_QUERY_THREADS,
            max_tokens: DEFAULT_EMBED_MAX_TOKENS,
            document_microbatch: DEFAULT_EMBED_DOCUMENT_MICROBATCH,
            max_concurrency: DEFAULT_EMBEDD_MAX_CONCURRENCY,
            max_queue: DEFAULT_EMBEDD_MAX_QUEUE,
            projector_disabled: false,
            query_timeout: Duration::from_secs(10),
            document_timeout: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Clone)]
struct ModelsEmbeddingContract {
    model: String,
    dims: usize,
    output_name: String,
    query_prefix: String,
    document_prefix: String,
    artifact_revision: String,
    projector_id: String,
}

impl Default for ModelsEmbeddingContract {
    fn default() -> Self {
        Self {
            model: DEFAULT_EMBEDDING_MODEL.to_string(),
            dims: DEFAULT_EMBEDDING_DIMS,
            output_name: DEFAULT_EMBEDDING_OUTPUT_NAME.to_string(),
            query_prefix: DEFAULT_QUERY_PREFIX.to_string(),
            document_prefix: DEFAULT_DOCUMENT_PREFIX.to_string(),
            artifact_revision: DEFAULT_ARTIFACT_REVISION.to_string(),
            projector_id: DEFAULT_EMBEDDING_PROJECTOR_ID.to_string(),
        }
    }
}

fn parse_models_embedding_contract(raw: &str) -> Option<ModelsEmbeddingContract> {
    let root: Value = serde_json::from_str(raw).ok()?;
    let default = root.get("embedding")?.get("default")?;
    let model = default
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let dims = default
        .get("dims")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)? as usize;
    let output_name = default
        .get("outputName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let query_prefix = default
        .get("queryPrefix")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let document_prefix = default
        .get("documentPrefix")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let artifact_revision = default
        .get("artifact")
        .and_then(|a| a.get("revision"))
        .and_then(Value::as_str)
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))?
        .to_string();
    let projector_id = format!("embeddings-{}-{}d-p3", &artifact_revision[..12], dims);
    Some(ModelsEmbeddingContract {
        model,
        dims,
        output_name,
        query_prefix,
        document_prefix,
        artifact_revision,
        projector_id,
    })
}

use crate::env_config::{env_is_truthy, env_nonempty, env_parse_or};

fn load_contract_from_path(path: &Path) -> Option<ModelsEmbeddingContract> {
    let raw = std::fs::read_to_string(path).ok()?;
    parse_models_embedding_contract(&raw)
}

fn env_usize(name: &str, default: usize) -> usize {
    env_parse_or(name, default)
}

impl EmbedderConfig {
    /// Resolve all embedder configuration from process environment and `config/models.json`
    /// ONCE at process startup. Never call this inside request handlers.
    pub fn from_env() -> Self {
        let mut contract = ModelsEmbeddingContract::default();
        if let Some(explicit_path) = env_nonempty("MODELS_CONFIG_PATH") {
            if let Some(parsed) = load_contract_from_path(Path::new(&explicit_path)) {
                contract = parsed;
            }
        } else {
            let candidates = [
                PathBuf::from("config/models.json"),
                PathBuf::from("../config/models.json"),
                PathBuf::from("../../config/models.json"),
                PathBuf::from("/app/config/models.json"),
            ];
            for candidate in &candidates {
                if let Some(parsed) = load_contract_from_path(candidate) {
                    contract = parsed;
                    break;
                }
            }
        }

        let remote_url = env_nonempty("LONGHOUSE_EMBEDDER_URL");
        let model_dir = env_nonempty("LONGHOUSE_EMBED_MODEL_DIR").map(PathBuf::from);
        let intra_op_threads = env_usize("LONGHOUSE_EMBED_THREADS", DEFAULT_EMBED_THREADS).max(1);
        // 0 is valid and disables the dedicated query session in favor of shared priority scheduling.
        let query_threads = env_usize("LONGHOUSE_EMBED_QUERY_THREADS", DEFAULT_EMBED_QUERY_THREADS);
        let max_tokens = env_usize("LONGHOUSE_EMBED_MAX_TOKENS", DEFAULT_EMBED_MAX_TOKENS).max(1);
        let document_microbatch = env_usize(
            "LONGHOUSE_EMBED_DOCUMENT_MICROBATCH",
            DEFAULT_EMBED_DOCUMENT_MICROBATCH,
        )
        .max(1);
        let max_concurrency = env_usize(
            "LONGHOUSE_EMBEDD_MAX_CONCURRENCY",
            DEFAULT_EMBEDD_MAX_CONCURRENCY,
        )
        .max(1);
        let max_queue = env_usize("LONGHOUSE_EMBEDD_MAX_QUEUE", DEFAULT_EMBEDD_MAX_QUEUE).max(1);
        let projector_disabled = env_is_truthy("LONGHOUSE_EMBEDDING_PROJECTOR_DISABLED");

        Self {
            remote_url,
            model_dir,
            model: contract.model,
            dims: contract.dims,
            output_name: contract.output_name,
            query_prefix: contract.query_prefix,
            document_prefix: contract.document_prefix,
            artifact_revision: contract.artifact_revision,
            projector_id: contract.projector_id,
            intra_op_threads,
            query_threads,
            max_tokens,
            document_microbatch,
            max_concurrency,
            max_queue,
            projector_disabled,
            query_timeout: Duration::from_secs(10),
            document_timeout: Duration::from_secs(60),
        }
    }
}

// ---------------------------------------------------------------------------
// Error & Status types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbedderError {
    Unavailable { retryable: bool, message: String },
    InvalidInput(String),
    Overloaded,
    Cancelled,
    Transport(String),
}

impl EmbedderError {
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Unavailable { retryable, .. } => *retryable,
            Self::Overloaded | Self::Transport(_) => true,
            Self::InvalidInput(_) | Self::Cancelled => false,
        }
    }
}

impl fmt::Display for EmbedderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable { message, .. } => write!(f, "embedder unavailable: {message}"),
            Self::InvalidInput(msg) => write!(f, "invalid embedder input: {msg}"),
            Self::Overloaded => write!(f, "embedder overloaded"),
            Self::Cancelled => write!(f, "embedder operation cancelled"),
            Self::Transport(msg) => write!(f, "embedder transport error: {msg}"),
        }
    }
}

impl std::error::Error for EmbedderError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbedderStatus {
    pub mode: &'static str,
    pub configured: bool,
    pub ready: bool,
    pub model: String,
    pub dims: usize,
    pub max_tokens: usize,
    pub projector_id: String,
}

// ---------------------------------------------------------------------------
// Vector math & file safety primitives
// ---------------------------------------------------------------------------

/// Slice Matryoshka prefix `..dims`, verify all elements are finite and norm > `1e-6`,
/// and L2-renormalize to unit length.
pub fn truncate_and_l2_normalize(raw: &[f32], dims: usize) -> Result<Vec<f32>, EmbedderError> {
    if dims == 0 {
        return Err(EmbedderError::InvalidInput(
            "target embedding dims must be positive".to_string(),
        ));
    }
    if raw.len() < dims {
        return Err(EmbedderError::Unavailable {
            retryable: false,
            message: format!("model returned {} dims, need at least {dims}", raw.len()),
        });
    }
    let prefix = &raw[..dims];
    let mut sum_sq: f64 = 0.0;
    for &x in prefix {
        if !x.is_finite() {
            return Err(EmbedderError::Unavailable {
                retryable: false,
                message: "model produced a zero or non-finite embedding".to_string(),
            });
        }
        let d = f64::from(x);
        sum_sq += d * d;
    }
    let norm = sum_sq.sqrt();
    if !norm.is_finite() || norm <= MIN_VECTOR_NORM {
        return Err(EmbedderError::Unavailable {
            retryable: false,
            message: "model produced a zero or non-finite embedding".to_string(),
        });
    }
    let mut out = Vec::with_capacity(dims);
    for &x in prefix {
        let normalized = (f64::from(x) / norm) as f32;
        if !normalized.is_finite() {
            return Err(EmbedderError::Unavailable {
                retryable: false,
                message: "model produced a zero or non-finite embedding".to_string(),
            });
        }
        out.push(normalized);
    }
    Ok(out)
}

/// Encode little-endian f32 vectors as standard base64 matching `embedd/server.py`.
pub fn encode_vectors_f32_le_b64(
    vectors: &[Vec<f32>],
    dims: usize,
) -> Result<String, EmbedderError> {
    if vectors.is_empty() {
        return Ok(String::new());
    }
    let total_bytes = vectors
        .len()
        .checked_mul(dims)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| EmbedderError::InvalidInput("vector buffer size overflow".to_string()))?;
    let mut bytes = Vec::with_capacity(total_bytes);
    for vec in vectors {
        if vec.len() != dims {
            return Err(EmbedderError::Unavailable {
                retryable: false,
                message: format!("vector dims {} != expected {dims}", vec.len()),
            });
        }
        for &v in vec {
            if !v.is_finite() {
                return Err(EmbedderError::Unavailable {
                    retryable: false,
                    message: "cannot encode non-finite embedding vector".to_string(),
                });
            }
            bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    Ok(B64.encode(bytes))
}

/// Decode base64 little-endian f32 vectors with strict shape, finiteness, Matryoshka prefix,
/// and L2-normalization enforcement.
pub fn decode_vectors_f32_le_b64(
    encoded: &str,
    expected_count: usize,
    raw_dims: usize,
    target_dims: usize,
) -> Result<Vec<Vec<f32>>, EmbedderError> {
    if expected_count == 0 {
        return Ok(Vec::new());
    }
    if target_dims == 0 || raw_dims < target_dims {
        return Err(EmbedderError::Unavailable {
            retryable: false,
            message: format!(
                "remote embedder returned dims {raw_dims}, expected >={target_dims}"
            ),
        });
    }
    let raw = B64.decode(encoded).map_err(|err| EmbedderError::Unavailable {
        retryable: false,
        message: format!("remote embedder returned invalid base64 vectors: {err}"),
    })?;
    let expected_bytes = expected_count
        .checked_mul(raw_dims)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| EmbedderError::Unavailable {
            retryable: false,
            message: "remote embedder vector buffer size overflow".to_string(),
        })?;
    if raw.len() != expected_bytes {
        return Err(EmbedderError::Unavailable {
            retryable: false,
            message: format!(
                "remote embedder vector buffer size {} != {}",
                raw.len(),
                expected_bytes
            ),
        });
    }
    let row_bytes = raw_dims * 4;
    let mut result = Vec::with_capacity(expected_count);
    let mut row_buf = vec![0.0f32; raw_dims];
    for row_idx in 0..expected_count {
        let start = row_idx * row_bytes;
        let row_slice = &raw[start..start + row_bytes];
        for (col_idx, chunk) in row_slice.chunks_exact(4).enumerate() {
            row_buf[col_idx] = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        result.push(truncate_and_l2_normalize(&row_buf, target_dims)?);
    }
    Ok(result)
}

/// Refuse missing files, directories, and symlinks on model/tokenizer artifacts.
#[cfg_attr(not(feature = "local-embedder"), allow(dead_code))]
pub fn verify_regular_non_symlink(path: &Path, label: &str) -> Result<(), EmbedderError> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| EmbedderError::Unavailable {
        retryable: false,
        message: format!("{label} missing at {}", path.display()),
    })?;
    if meta.file_type().is_symlink() {
        return Err(EmbedderError::Unavailable {
            retryable: false,
            message: format!("refusing symlink for {label} at {}", path.display()),
        });
    }
    if !meta.file_type().is_file() {
        return Err(EmbedderError::Unavailable {
            retryable: false,
            message: format!("{label} is not a regular file at {}", path.display()),
        });
    }
    Ok(())
}

/// Clip a text to `max_chars` Unicode scalar values using a 67/33 head/tail sandwich.
fn clip_chars_sandwich(text: &str, max_chars: usize) -> (String, bool) {
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return (text.to_string(), false);
    }
    let inner = max_chars.saturating_sub(5);
    let head_chars = ((inner as f64) * 0.67) as usize;
    let tail_chars = inner.saturating_sub(head_chars);
    let head: String = text.chars().take(head_chars).collect();
    let tail: String = text
        .chars()
        .skip(char_count.saturating_sub(tail_chars))
        .collect();
    (format!("{head}\n...\n{tail}"), true)
}

// ---------------------------------------------------------------------------
// Backend trait
// ---------------------------------------------------------------------------

pub trait EmbedderBackend: Send + Sync {
    fn mode(&self) -> &'static str;
    fn is_ready(&self) -> bool;

    fn embed_queries<'a>(
        &'a self,
        texts: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedderError>>;

    fn embed_documents<'a>(
        &'a self,
        texts: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedderError>>;

    fn truncate_document<'a>(
        &'a self,
        text: &'a str,
    ) -> BoxFuture<'a, Result<(String, bool), EmbedderError>>;

    fn truncate_documents<'a>(
        &'a self,
        texts: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<(String, bool)>, EmbedderError>> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(texts.len());
            for text in texts {
                out.push(self.truncate_document(text).await?);
            }
            Ok(out)
        })
    }

    fn warm<'a>(&'a self) -> BoxFuture<'a, Result<(), EmbedderError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) {}
}

// ---------------------------------------------------------------------------
// Disabled backend (when neither remote URL nor local model dir is configured)
// ---------------------------------------------------------------------------

struct DisabledBackend {
    reason: String,
    mode: &'static str,
}

impl DisabledBackend {
    fn unconfigured() -> Self {
        Self {
            reason: "embedding backend is not configured".to_string(),
            mode: "disabled",
        }
    }

    #[cfg(not(feature = "local-embedder"))]
    fn unsupported_local_feature() -> Self {
        Self {
            reason: "local-embedder feature is not compiled into this binary".to_string(),
            mode: "local",
        }
    }

    fn err(&self) -> EmbedderError {
        EmbedderError::Unavailable {
            retryable: false,
            message: self.reason.clone(),
        }
    }
}

impl EmbedderBackend for DisabledBackend {
    fn mode(&self) -> &'static str {
        self.mode
    }

    fn is_ready(&self) -> bool {
        false
    }

    fn embed_queries<'a>(
        &'a self,
        _texts: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedderError>> {
        Box::pin(async move { Err(self.err()) })
    }

    fn embed_documents<'a>(
        &'a self,
        _texts: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedderError>> {
        Box::pin(async move { Err(self.err()) })
    }

    fn truncate_document<'a>(
        &'a self,
        _text: &'a str,
    ) -> BoxFuture<'a, Result<(String, bool), EmbedderError>> {
        Box::pin(async move { Err(self.err()) })
    }

    fn warm<'a>(&'a self) -> BoxFuture<'a, Result<(), EmbedderError>> {
        Box::pin(async move { Err(self.err()) })
    }
}

// ---------------------------------------------------------------------------
// Remote `embedd` HTTP / Unix Domain Socket backend
// ---------------------------------------------------------------------------

struct RemoteEmbedderBackend {
    raw_url: String,
    base_url: String,
    client: Result<reqwest::Client, String>,
    dims: usize,
    expected_model: String,
    query_timeout: Duration,
    document_timeout: Duration,
    ready: AtomicBool,
}

impl RemoteEmbedderBackend {
    /// Construct lazily: ZERO network I/O occurs here.
    fn new(raw_url: String, config: &EmbedderConfig, shared_http: reqwest::Client) -> Self {
        let trimmed = raw_url.trim().to_string();
        let (base_url, client) = if let Some(sock) = trimmed.strip_prefix("unix://") {
            if sock.is_empty() {
                (
                    "http://longhouse-embedd".to_string(),
                    Err("unix:// embedder URL must include a socket path".to_string()),
                )
            } else {
                #[cfg(unix)]
                let built = reqwest::Client::builder()
                    .unix_socket(sock)
                    .connect_timeout(Duration::from_secs(5))
                    .pool_idle_timeout(Duration::from_secs(60))
                    .redirect(reqwest::redirect::Policy::none())
                    .no_proxy()
                    .build()
                    .map_err(|e| format!("failed to build unix socket client: {e}"));
                #[cfg(not(unix))]
                let built = Err("unix:// embedder URLs are only supported on Unix".to_string());
                ("http://longhouse-embedd".to_string(), built)
            }
        } else if trimmed.is_empty() {
            (
                String::new(),
                Err("remote embedder URL cannot be empty".to_string()),
            )
        } else {
            (trimmed.trim_end_matches('/').to_string(), Ok(shared_http))
        };

        Self {
            raw_url: trimmed,
            base_url,
            client,
            dims: config.dims,
            expected_model: config.model.clone(),
            query_timeout: config.query_timeout,
            document_timeout: config.document_timeout,
            ready: AtomicBool::new(false),
        }
    }

    fn http_client(&self) -> Result<&reqwest::Client, EmbedderError> {
        self.client.as_ref().map_err(|msg| EmbedderError::Unavailable {
            retryable: false,
            message: msg.clone(),
        })
    }

    async fn check_health(&self) -> Result<(), EmbedderError> {
        let client = self.http_client()?;
        let url = format!("{}/health", self.base_url);
        let resp = client
            .get(&url)
            .timeout(self.query_timeout)
            .send()
            .await
            .map_err(|err| {
                self.ready.store(false, Ordering::Release);
                EmbedderError::Transport(format!(
                    "remote embedder unreachable at {}: {err}",
                    self.raw_url
                ))
            })?;
        let status = resp.status();
        if status != StatusCode::OK {
            self.ready.store(false, Ordering::Release);
            return Err(EmbedderError::Unavailable {
                retryable: status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS,
                message: format!("remote embedder health returned HTTP {}", status.as_u16()),
            });
        }
        let payload: Value = resp.json().await.map_err(|err| {
            self.ready.store(false, Ordering::Release);
            EmbedderError::Unavailable {
                retryable: false,
                message: format!("remote embedder returned invalid health JSON: {err}"),
            }
        })?;
        if payload.get("ready").and_then(Value::as_bool) != Some(true) {
            self.ready.store(false, Ordering::Release);
            return Err(EmbedderError::Unavailable {
                retryable: true,
                message: "remote embedder is not ready".to_string(),
            });
        }
        let remote_dims = payload
            .get("dims")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        if remote_dims.is_none_or(|d| d < self.dims) {
            self.ready.store(false, Ordering::Release);
            return Err(EmbedderError::Unavailable {
                retryable: false,
                message: format!(
                    "remote embedder dims {remote_dims:?} incompatible with required {}",
                    self.dims
                ),
            });
        }
        let remote_model = payload
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !self.expected_model.is_empty() && remote_model != self.expected_model {
            self.ready.store(false, Ordering::Release);
            return Err(EmbedderError::Unavailable {
                retryable: false,
                message: format!(
                    "remote embedder model '{remote_model}' does not match expected '{}'",
                    self.expected_model
                ),
            });
        }
        self.ready.store(true, Ordering::Release);
        Ok(())
    }

    async fn post_json(
        &self,
        path: &str,
        payload: &Value,
        timeout: Duration,
    ) -> Result<Value, EmbedderError> {
        let client = self.http_client()?;
        let url = format!("{}{path}", self.base_url);
        let resp = client
            .post(&url)
            .json(payload)
            .timeout(timeout)
            .send()
            .await
            .map_err(|err| {
                // Only drop readiness on connection failure, not read timeout (daemon busy, not gone).
                if !err.is_timeout() || err.is_connect() {
                    self.ready.store(false, Ordering::Release);
                }
                EmbedderError::Transport(format!("remote embedder request failed: {err}"))
            })?;
        let status = resp.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let body_text = resp.text().await.unwrap_or_default();
            if let Ok(body) = serde_json::from_str::<Value>(&body_text) {
                if body.get("retryable").and_then(Value::as_bool) == Some(false) {
                    let detail = body
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("remote embedder overloaded");
                    return Err(EmbedderError::Unavailable {
                        retryable: false,
                        message: format!("remote embedder error: {detail}"),
                    });
                }
            }
            return Err(EmbedderError::Overloaded);
        }
        if status.is_server_error() {
            let body_text = resp.text().await.unwrap_or_default();
            let mut retryable = true;
            let mut detail = format!("HTTP {}", status.as_u16());
            if let Ok(body) = serde_json::from_str::<Value>(&body_text) {
                if let Some(err_str) = body.get("error").and_then(Value::as_str) {
                    detail = err_str.to_string();
                }
                if let Some(flag) = body.get("retryable").and_then(Value::as_bool) {
                    retryable = flag;
                }
            }
            if retryable {
                self.ready.store(false, Ordering::Release);
            }
            return Err(EmbedderError::Unavailable {
                retryable,
                message: format!("remote embedder error: {detail}"),
            });
        }
        if status != StatusCode::OK {
            let text = resp.text().await.unwrap_or_default();
            let snippet: String = text.chars().take(200).collect();
            return Err(EmbedderError::Unavailable {
                retryable: false,
                message: format!(
                    "remote embedder rejected request (HTTP {}): {snippet}",
                    status.as_u16()
                ),
            });
        }
        let data: Value = resp.json().await.map_err(|err| EmbedderError::Unavailable {
            retryable: false,
            message: format!("remote embedder returned non-JSON response: {err}"),
        })?;
        if !data.is_object() {
            return Err(EmbedderError::Unavailable {
                retryable: false,
                message: "remote embedder returned non-object response".to_string(),
            });
        }
        self.ready.store(true, Ordering::Release);
        Ok(data)
    }

    fn decode_response(
        &self,
        data: &Value,
        expected_count: usize,
    ) -> Result<Vec<Vec<f32>>, EmbedderError> {
        if expected_count == 0 {
            return Ok(Vec::new());
        }
        let dims = data
            .get("dims")
            .and_then(Value::as_u64)
            .ok_or_else(|| EmbedderError::Unavailable {
                retryable: false,
                message: "remote embedder returned malformed vector payload (dims)".to_string(),
            })? as usize;
        let count = data
            .get("count")
            .and_then(Value::as_u64)
            .ok_or_else(|| EmbedderError::Unavailable {
                retryable: false,
                message: "remote embedder returned malformed vector payload (count)".to_string(),
            })? as usize;
        let encoded = data
            .get("vectors_f32_b64")
            .and_then(Value::as_str)
            .ok_or_else(|| EmbedderError::Unavailable {
                retryable: false,
                message: "remote embedder returned malformed vector payload (vectors_f32_b64)"
                    .to_string(),
            })?;
        if count != expected_count || dims < self.dims {
            return Err(EmbedderError::Unavailable {
                retryable: false,
                message: format!(
                    "remote embedder returned shape ({count}, {dims}), expected ({expected_count}, >={})",
                    self.dims
                ),
            });
        }
        decode_vectors_f32_le_b64(encoded, expected_count, dims, self.dims)
    }
}

impl EmbedderBackend for RemoteEmbedderBackend {
    fn mode(&self) -> &'static str {
        "remote"
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    fn warm<'a>(&'a self) -> BoxFuture<'a, Result<(), EmbedderError>> {
        Box::pin(async move { self.check_health().await })
    }

    fn embed_queries<'a>(
        &'a self,
        texts: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedderError>> {
        Box::pin(async move {
            if texts.is_empty() {
                return Ok(Vec::new());
            }
            let data = self
                .post_json("/v1/embed/queries", &json!({ "texts": texts }), self.query_timeout)
                .await?;
            self.decode_response(&data, texts.len())
        })
    }

    fn embed_documents<'a>(
        &'a self,
        texts: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedderError>> {
        Box::pin(async move {
            if texts.is_empty() {
                return Ok(Vec::new());
            }
            let data = self
                .post_json(
                    "/v1/embed/documents",
                    &json!({ "texts": texts }),
                    self.document_timeout,
                )
                .await?;
            self.decode_response(&data, texts.len())
        })
    }

    fn truncate_document<'a>(
        &'a self,
        text: &'a str,
    ) -> BoxFuture<'a, Result<(String, bool), EmbedderError>> {
        Box::pin(async move {
            let items = self.truncate_documents(&[text.to_string()]).await?;
            items.into_iter().next().ok_or_else(|| EmbedderError::Unavailable {
                retryable: false,
                message: "remote embedder returned empty truncate batch".to_string(),
            })
        })
    }

    fn truncate_documents<'a>(
        &'a self,
        texts: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<(String, bool)>, EmbedderError>> {
        Box::pin(async move {
            if texts.is_empty() {
                return Ok(Vec::new());
            }
            let mut prepared: VecDeque<(String, bool)> = VecDeque::with_capacity(texts.len());
            for text in texts {
                prepared.push_back(clip_chars_sandwich(text, REMOTE_TRUNCATE_MAX_CHARS));
            }
            let mut result = Vec::with_capacity(texts.len());
            while !prepared.is_empty() {
                let mut batch: Vec<(String, bool)> = Vec::new();
                let mut chars = 0usize;
                while let Some((front_text, _)) = prepared.front() {
                    let front_len = front_text.chars().count();
                    if !batch.is_empty()
                        && (batch.len() >= REMOTE_TRUNCATE_BATCH_SIZE
                            || chars + front_len > REMOTE_TRUNCATE_BATCH_CHARS)
                    {
                        break;
                    }
                    let (t, clipped) = prepared.pop_front().unwrap();
                    chars += front_len;
                    batch.push((t, clipped));
                }
                let batch_texts: Vec<&str> = batch.iter().map(|(t, _)| t.as_str()).collect();
                let data = self
                    .post_json(
                        "/v1/truncate",
                        &json!({ "texts": batch_texts }),
                        self.document_timeout,
                    )
                    .await?;
                let items = data
                    .get("items")
                    .and_then(Value::as_array)
                    .filter(|arr| arr.len() == batch.len())
                    .ok_or_else(|| EmbedderError::Unavailable {
                        retryable: false,
                        message: "remote embedder returned invalid truncate batch".to_string(),
                    })?;
                for (item, (_, clipped)) in items.iter().zip(batch.iter()) {
                    let out_text = item
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| EmbedderError::Unavailable {
                            retryable: false,
                            message: "remote embedder returned invalid truncate payload".to_string(),
                        })?;
                    let was_truncated = item
                        .get("truncated")
                        .and_then(Value::as_bool)
                        .ok_or_else(|| EmbedderError::Unavailable {
                            retryable: false,
                            message: "remote embedder returned invalid truncate payload".to_string(),
                        })?;
                    result.push((out_text.to_string(), *clipped || was_truncated));
                }
            }
            Ok(result)
        })
    }

    fn shutdown(&self) {
        self.ready.store(false, Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// Local ONNX backend (behind `#[cfg(feature = "local-embedder")]`)
// ---------------------------------------------------------------------------

#[cfg(feature = "local-embedder")]
mod local_onnx {
    use super::*;
    use ort::session::Session;
    use ort::value::Tensor;
    use std::sync::{Condvar, Mutex as StdMutex, RwLock as StdRwLock};
    use tokenizers::{PaddingParams, Tokenizer, TruncationParams};

    struct PriorityGateState {
        active: bool,
        waiting_queries: usize,
    }

    /// Query-priority condvar matching `LocalEmbedder._acquire_query/_acquire_document_batch`
    /// when `query_threads == 0` (shared session mode).
    struct QueryPriorityGate {
        state: StdMutex<PriorityGateState>,
        cv: Condvar,
    }

    impl QueryPriorityGate {
        fn new() -> Self {
            Self {
                state: StdMutex::new(PriorityGateState {
                    active: false,
                    waiting_queries: 0,
                }),
                cv: Condvar::new(),
            }
        }

        fn acquire_query(&self) -> GateGuard<'_> {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.waiting_queries += 1;
            while g.active {
                g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            g.waiting_queries -= 1;
            g.active = true;
            GateGuard { gate: self }
        }

        fn acquire_document(&self) -> GateGuard<'_> {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            while g.active || g.waiting_queries > 0 {
                g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            g.active = true;
            GateGuard { gate: self }
        }
    }

    struct GateGuard<'a> {
        gate: &'a QueryPriorityGate,
    }

    impl Drop for GateGuard<'_> {
        fn drop(&mut self) {
            let mut g = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
            g.active = false;
            self.gate.cv.notify_all();
        }
    }

    struct LoadedOnnxRuntime {
        _env: ort::environment::Environment,
        doc_session: StdMutex<Session>,
        query_session: Option<StdMutex<Session>>,
        gate: QueryPriorityGate,
        tokenizer: Tokenizer,
        budget_tokenizer: Tokenizer,
        output_name: String,
        dims: usize,
        max_tokens: usize,
        query_prefix: String,
        document_prefix: String,
        document_microbatch: usize,
    }

    impl LoadedOnnxRuntime {
        fn build_session(
            env: &ort::environment::Environment,
            model_path: &Path,
            intra_threads: usize,
            label: &str,
        ) -> Result<Session, EmbedderError> {
            let builder = Session::builder(env).map_err(|err| EmbedderError::Unavailable {
                retryable: false,
                message: format!("failed to create ONNX {label} session builder: {err}"),
            })?;
            let builder =
                builder
                    .with_intra_threads(intra_threads)
                    .map_err(|err| EmbedderError::Unavailable {
                        retryable: false,
                        message: format!("failed to set ONNX {label} intra threads: {err}"),
                    })?;
            let mut builder =
                builder
                    .with_inter_threads(1)
                    .map_err(|err| EmbedderError::Unavailable {
                        retryable: false,
                        message: format!("failed to set ONNX {label} inter threads: {err}"),
                    })?;
            builder
                .commit_from_file(model_path)
                .map_err(|err| EmbedderError::Unavailable {
                    retryable: false,
                    message: format!(
                        "failed to load ONNX {label} model at {}: {err}",
                        model_path.display()
                    ),
                })
        }

        fn load(model_dir: &Path, config: &EmbedderConfig) -> Result<Self, EmbedderError> {
            let model_path = model_dir.join("model_fp16.onnx");
            let tokenizer_path = model_dir.join("tokenizer.json");
            verify_regular_non_symlink(&model_path, "embedding model")?;
            verify_regular_non_symlink(&tokenizer_path, "embedding tokenizer")?;

            let env = ort::init().build().map_err(|err| EmbedderError::Unavailable {
                retryable: false,
                message: format!("failed to initialize ONNX Runtime environment: {err}"),
            })?;

            let doc_session =
                Self::build_session(&env, &model_path, config.intra_op_threads, "document")?;

            // Never blindly pick output 0: require exact output name match.
            let output_names: Vec<String> = doc_session
                .outputs()
                .iter()
                .map(|o| o.name().to_string())
                .collect();
            if !output_names.iter().any(|n| n == &config.output_name) {
                return Err(EmbedderError::Unavailable {
                    retryable: false,
                    message: format!(
                        "model exposes no {} output, found {:?}",
                        config.output_name, output_names
                    ),
                });
            }

            let query_session = if config.query_threads > 0 {
                let qs = Self::build_session(&env, &model_path, config.query_threads, "query")?;
                Some(StdMutex::new(qs))
            } else {
                None
            };

            let mut tokenizer =
                Tokenizer::from_file(&tokenizer_path).map_err(|err| EmbedderError::Unavailable {
                    retryable: false,
                    message: format!(
                        "failed to load tokenizer at {}: {err}",
                        tokenizer_path.display()
                    ),
                })?;
            tokenizer.with_padding(Some(PaddingParams::default()));
            tokenizer
                .with_truncation(Some(TruncationParams {
                    max_length: config.max_tokens,
                    ..TruncationParams::default()
                }))
                .map_err(|err| EmbedderError::Unavailable {
                    retryable: false,
                    message: format!("failed to configure tokenizer truncation: {err}"),
                })?;

            // Second untruncated tokenizer instance for exact budget measurement.
            let mut budget_tokenizer =
                Tokenizer::from_file(&tokenizer_path).map_err(|err| EmbedderError::Unavailable {
                    retryable: false,
                    message: format!(
                        "failed to load budget tokenizer at {}: {err}",
                        tokenizer_path.display()
                    ),
                })?;
            budget_tokenizer.with_padding(None);
            budget_tokenizer
                .with_truncation(None)
                .map_err(|err| EmbedderError::Unavailable {
                    retryable: false,
                    message: format!("failed to disable budget tokenizer truncation: {err}"),
                })?;

            tracing::info!(
                model = %model_path.display(),
                threads = config.intra_op_threads,
                query_threads = if query_session.is_some() { config.query_threads } else { 0 },
                "Local ONNX embedder loaded"
            );

            Ok(Self {
                _env: env,
                doc_session: StdMutex::new(doc_session),
                query_session,
                gate: QueryPriorityGate::new(),
                tokenizer,
                budget_tokenizer,
                output_name: config.output_name.clone(),
                dims: config.dims,
                max_tokens: config.max_tokens,
                query_prefix: config.query_prefix.clone(),
                document_prefix: config.document_prefix.clone(),
                document_microbatch: config.document_microbatch.max(1),
            })
        }

        fn truncate_document(&self, text: &str) -> Result<(String, bool), EmbedderError> {
            let prefix_len = self
                .budget_tokenizer
                .encode(self.document_prefix.as_str(), true)
                .map_err(|err| EmbedderError::Unavailable {
                    retryable: false,
                    message: format!("tokenizer prefix encode failed: {err}"),
                })?
                .get_ids()
                .len();
            let budget = self.max_tokens.saturating_sub(prefix_len).max(1);
            let encoding = self
                .budget_tokenizer
                .encode(text, true)
                .map_err(|err| EmbedderError::Unavailable {
                    retryable: false,
                    message: format!("tokenizer document encode failed: {err}"),
                })?;
            let ids = encoding.get_ids();
            if ids.len() <= budget {
                return Ok((text.to_string(), false));
            }
            let head = ((budget as f64) * 0.67) as usize;
            let tail = budget.saturating_sub(head);
            let head_str = self
                .budget_tokenizer
                .decode(&ids[..head], true)
                .map_err(|err| EmbedderError::Unavailable {
                    retryable: false,
                    message: format!("tokenizer head decode failed: {err}"),
                })?;
            let tail_str = if tail > 0 {
                self.budget_tokenizer
                    .decode(&ids[ids.len() - tail..], true)
                    .map_err(|err| EmbedderError::Unavailable {
                        retryable: false,
                        message: format!("tokenizer tail decode failed: {err}"),
                    })?
            } else {
                String::new()
            };
            Ok((format!("{head_str}\n...\n{tail_str}"), true))
        }

        fn encode_with_session(
            &self,
            session: &mut Session,
            prefixed: Vec<String>,
        ) -> Result<Vec<Vec<f32>>, EmbedderError> {
            if prefixed.is_empty() {
                return Ok(Vec::new());
            }
            let batch_len = prefixed.len();
            let encodings = self
                .tokenizer
                .encode_batch(prefixed, true)
                .map_err(|err| EmbedderError::Unavailable {
                    retryable: false,
                    message: format!("tokenizer batch encode failed: {err}"),
                })?;
            let seq_len = encodings.first().map(|e| e.get_ids().len()).unwrap_or(0);
            if seq_len == 0 {
                return Err(EmbedderError::InvalidInput(
                    "tokenized input sequence length is zero".to_string(),
                ));
            }
            let mut ids_flat = Vec::with_capacity(batch_len * seq_len);
            let mut mask_flat = Vec::with_capacity(batch_len * seq_len);
            for enc in &encodings {
                let ids = enc.get_ids();
                let mask = enc.get_attention_mask();
                if ids.len() != seq_len || mask.len() != seq_len {
                    return Err(EmbedderError::Unavailable {
                        retryable: false,
                        message: "tokenizer batch produced inconsistent padded sequence lengths"
                            .to_string(),
                    });
                }
                for &id in ids {
                    ids_flat.push(i64::from(id));
                }
                for &m in mask {
                    mask_flat.push(i64::from(m));
                }
            }

            let ids_tensor = Tensor::from_array(([batch_len, seq_len], ids_flat)).map_err(
                |err| EmbedderError::Unavailable {
                    retryable: false,
                    message: format!("failed to create input_ids tensor: {err}"),
                },
            )?;
            let mask_tensor = Tensor::from_array(([batch_len, seq_len], mask_flat)).map_err(
                |err| EmbedderError::Unavailable {
                    retryable: false,
                    message: format!("failed to create attention_mask tensor: {err}"),
                },
            )?;

            let outputs = session
                .run(ort::inputs![
                    "input_ids" => ids_tensor,
                    "attention_mask" => mask_tensor
                ])
                .map_err(|err| EmbedderError::Unavailable {
                    retryable: false,
                    message: format!("ONNX inference failed: {err}"),
                })?;

            let out_val =
                outputs
                    .get(&self.output_name)
                    .ok_or_else(|| EmbedderError::Unavailable {
                        retryable: false,
                        message: format!("model output '{}' missing at runtime", self.output_name),
                    })?;
            let (shape, data) =
                out_val
                    .try_extract_tensor::<f32>()
                    .map_err(|err| EmbedderError::Unavailable {
                        retryable: false,
                        message: format!("failed to extract f32 output tensor: {err}"),
                    })?;
            if shape.len() != 2 || shape[0] as usize != batch_len {
                return Err(EmbedderError::Unavailable {
                    retryable: false,
                    message: format!("model returned invalid embedding shape {:?}", shape),
                });
            }
            let raw_dims = shape[1] as usize;
            if raw_dims < self.dims || data.len() != batch_len * raw_dims {
                return Err(EmbedderError::Unavailable {
                    retryable: false,
                    message: format!(
                        "model returned {raw_dims} dims (len {}), need at least {}",
                        data.len(),
                        self.dims
                    ),
                });
            }

            let mut vectors = Vec::with_capacity(batch_len);
            for i in 0..batch_len {
                let row = &data[i * raw_dims..(i + 1) * raw_dims];
                vectors.push(truncate_and_l2_normalize(row, self.dims)?);
            }
            Ok(vectors)
        }

        fn embed_queries(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedderError> {
            if texts.is_empty() {
                return Ok(Vec::new());
            }
            let prefixed: Vec<String> = texts
                .iter()
                .map(|t| format!("{}{t}", self.query_prefix))
                .collect();
            if let Some(ref q_sess) = self.query_session {
                let mut guard = q_sess.lock().unwrap_or_else(|e| e.into_inner());
                return self.encode_with_session(&mut guard, prefixed);
            }
            let _prio = self.gate.acquire_query();
            let mut guard = self.doc_session.lock().unwrap_or_else(|e| e.into_inner());
            self.encode_with_session(&mut guard, prefixed)
        }

        fn embed_documents(
            &self,
            texts: &[String],
            shutdown: &AtomicBool,
        ) -> Result<Vec<Vec<f32>>, EmbedderError> {
            if texts.is_empty() {
                return Ok(Vec::new());
            }
            let mut order: Vec<usize> = (0..texts.len()).collect();
            order.sort_by_key(|&i| texts[i].len());
            let mut restored: Vec<Option<Vec<f32>>> = vec![None; texts.len()];
            let microbatch = self.document_microbatch.max(1);
            for chunk in order.chunks(microbatch) {
                if shutdown.load(Ordering::Acquire) {
                    return Err(EmbedderError::Cancelled);
                }
                let prefixed: Vec<String> = chunk
                    .iter()
                    .map(|&idx| format!("{}{}", self.document_prefix, texts[idx]))
                    .collect();
                let packed = if self.query_session.is_some() {
                    let mut guard = self.doc_session.lock().unwrap_or_else(|e| e.into_inner());
                    self.encode_with_session(&mut guard, prefixed)?
                } else {
                    let _prio = self.gate.acquire_document();
                    let mut guard = self.doc_session.lock().unwrap_or_else(|e| e.into_inner());
                    self.encode_with_session(&mut guard, prefixed)?
                };
                for (&idx, vec) in chunk.iter().zip(packed.into_iter()) {
                    restored[idx] = Some(vec);
                }
            }
            Ok(restored.into_iter().map(|v| v.unwrap_or_default()).collect())
        }
    }

    pub struct LocalOnnxBackend {
        model_dir: PathBuf,
        config: EmbedderConfig,
        ready: AtomicBool,
        shutdown: Arc<AtomicBool>,
        init_lock: tokio::sync::Mutex<()>,
        loaded: StdRwLock<Option<Arc<LoadedOnnxRuntime>>>,
    }

    impl LocalOnnxBackend {
        /// Construct lazily: ZERO file reads, ZERO ONNX sessions, ZERO threads.
        pub fn new(model_dir: PathBuf, config: EmbedderConfig) -> Self {
            Self {
                model_dir,
                config,
                ready: AtomicBool::new(false),
                shutdown: Arc::new(AtomicBool::new(false)),
                init_lock: tokio::sync::Mutex::new(()),
                loaded: StdRwLock::new(None),
            }
        }

        async fn ensure_loaded(&self) -> Result<Arc<LoadedOnnxRuntime>, EmbedderError> {
            if self.shutdown.load(Ordering::Acquire) {
                return Err(EmbedderError::Cancelled);
            }
            if let Some(rt) = self.loaded.read().unwrap_or_else(|e| e.into_inner()).clone() {
                return Ok(rt);
            }
            let _init_guard = self.init_lock.lock().await;
            if self.shutdown.load(Ordering::Acquire) {
                return Err(EmbedderError::Cancelled);
            }
            if let Some(rt) = self.loaded.read().unwrap_or_else(|e| e.into_inner()).clone() {
                return Ok(rt);
            }
            let model_dir = self.model_dir.clone();
            let cfg = self.config.clone();
            let runtime = tokio::task::spawn_blocking(move || LoadedOnnxRuntime::load(&model_dir, &cfg))
                .await
                .map_err(|err| EmbedderError::Unavailable {
                    retryable: true,
                    message: format!("local embedder init task failed: {err}"),
                })??;
            let runtime = Arc::new(runtime);
            *self.loaded.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&runtime));
            self.ready.store(true, Ordering::Release);
            Ok(runtime)
        }
    }

    impl EmbedderBackend for LocalOnnxBackend {
        fn mode(&self) -> &'static str {
            "local"
        }

        fn is_ready(&self) -> bool {
            self.ready.load(Ordering::Acquire)
        }

        fn warm<'a>(&'a self) -> BoxFuture<'a, Result<(), EmbedderError>> {
            Box::pin(async move {
                self.ensure_loaded().await?;
                Ok(())
            })
        }

        fn embed_queries<'a>(
            &'a self,
            texts: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedderError>> {
            Box::pin(async move {
                if texts.is_empty() {
                    return Ok(Vec::new());
                }
                let rt = self.ensure_loaded().await?;
                let owned = texts.to_vec();
                tokio::task::spawn_blocking(move || rt.embed_queries(&owned))
                    .await
                    .map_err(|err| EmbedderError::Unavailable {
                        retryable: true,
                        message: format!("query embedding task failed: {err}"),
                    })?
            })
        }

        fn embed_documents<'a>(
            &'a self,
            texts: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedderError>> {
            Box::pin(async move {
                if texts.is_empty() {
                    return Ok(Vec::new());
                }
                let rt = self.ensure_loaded().await?;
                let owned = texts.to_vec();
                let shutdown = Arc::clone(&self.shutdown);
                tokio::task::spawn_blocking(move || rt.embed_documents(&owned, &shutdown))
                    .await
                    .map_err(|err| EmbedderError::Unavailable {
                        retryable: true,
                        message: format!("document embedding task failed: {err}"),
                    })?
            })
        }

        fn truncate_document<'a>(
            &'a self,
            text: &'a str,
        ) -> BoxFuture<'a, Result<(String, bool), EmbedderError>> {
            Box::pin(async move {
                let rt = self.ensure_loaded().await?;
                let owned = text.to_string();
                tokio::task::spawn_blocking(move || rt.truncate_document(&owned))
                    .await
                    .map_err(|err| EmbedderError::Unavailable {
                        retryable: true,
                        message: format!("document truncation task failed: {err}"),
                    })?
            })
        }

        fn truncate_documents<'a>(
            &'a self,
            texts: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<(String, bool)>, EmbedderError>> {
            Box::pin(async move {
                if texts.is_empty() {
                    return Ok(Vec::new());
                }
                let rt = self.ensure_loaded().await?;
                let owned = texts.to_vec();
                tokio::task::spawn_blocking(move || {
                    let mut out = Vec::with_capacity(owned.len());
                    for t in &owned {
                        out.push(rt.truncate_document(t)?);
                    }
                    Ok(out)
                })
                .await
                .map_err(|err| EmbedderError::Unavailable {
                    retryable: true,
                    message: format!("document batch truncation task failed: {err}"),
                })?
            })
        }

        fn shutdown(&self) {
            self.shutdown.store(true, Ordering::Release);
            self.ready.store(false, Ordering::Release);
            let dropped = self
                .loaded
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            drop(dropped);
        }
    }
}

// ---------------------------------------------------------------------------
// Admission guard & HostEmbedder
// ---------------------------------------------------------------------------

struct AdmitGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for AdmitGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct HostEmbedder {
    config: EmbedderConfig,
    backend: Arc<dyn EmbedderBackend>,
    configured: bool,
    query_sem: Arc<Semaphore>,
    document_sem: Arc<Semaphore>,
    inference_sem: Arc<Semaphore>,
    truncate_sem: Arc<Semaphore>,
    admitted: Arc<AtomicUsize>,
    shutdown: AtomicBool,
}

impl HostEmbedder {
    /// Create a host-wide embedder. Performs ZERO blocking I/O, loads NO ONNX models,
    /// and spawns NO background threads.
    pub fn new(config: EmbedderConfig, http: reqwest::Client) -> Self {
        let (backend, configured): (Arc<dyn EmbedderBackend>, bool) =
            if let Some(ref remote_url) = config.remote_url {
                (
                    Arc::new(RemoteEmbedderBackend::new(
                        remote_url.clone(),
                        &config,
                        http,
                    )),
                    true,
                )
            } else if let Some(ref model_dir) = config.model_dir {
                #[cfg(feature = "local-embedder")]
                {
                    (
                        Arc::new(local_onnx::LocalOnnxBackend::new(
                            model_dir.clone(),
                            config.clone(),
                        )),
                        true,
                    )
                }
                #[cfg(not(feature = "local-embedder"))]
                {
                    let _ = model_dir;
                    (Arc::new(DisabledBackend::unsupported_local_feature()), false)
                }
            } else {
                (Arc::new(DisabledBackend::unconfigured()), false)
            };

        Self::from_parts(config, backend, configured)
    }

    /// Construct a [`HostEmbedder`] backed by a custom/mock [`EmbedderBackend`] for tests.
    #[cfg(test)]
    pub fn with_mock_backend(config: EmbedderConfig, backend: Arc<dyn EmbedderBackend>) -> Self {
        Self::from_parts(config, backend, true)
    }

    fn from_parts(
        config: EmbedderConfig,
        backend: Arc<dyn EmbedderBackend>,
        configured: bool,
    ) -> Self {
        let concurrency = config.max_concurrency.max(1);
        let doc_concurrency = concurrency.saturating_sub(1).max(1);
        Self {
            config,
            backend,
            configured,
            query_sem: Arc::new(Semaphore::new(2)),
            document_sem: Arc::new(Semaphore::new(doc_concurrency)),
            inference_sem: Arc::new(Semaphore::new(concurrency)),
            truncate_sem: Arc::new(Semaphore::new(2)),
            admitted: Arc::new(AtomicUsize::new(0)),
            shutdown: AtomicBool::new(false),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.configured
    }

    pub fn is_ready(&self) -> bool {
        !self.shutdown.load(Ordering::Acquire) && self.backend.is_ready()
    }

    pub fn dims(&self) -> usize {
        self.config.dims
    }

    pub fn model_name(&self) -> &str {
        &self.config.model
    }

    pub fn projector_id(&self) -> &str {
        &self.config.projector_id
    }

    pub fn artifact_revision(&self) -> &str {
        &self.config.artifact_revision
    }

    pub fn max_tokens(&self) -> usize {
        self.config.max_tokens
    }

    pub fn config(&self) -> &EmbedderConfig {
        &self.config
    }

    pub fn status_snapshot(&self) -> EmbedderStatus {
        EmbedderStatus {
            mode: self.backend.mode(),
            configured: self.configured,
            ready: self.is_ready(),
            model: self.config.model.clone(),
            dims: self.config.dims,
            max_tokens: self.config.max_tokens,
            projector_id: self.config.projector_id.clone(),
        }
    }

    /// Explicitly initialize the backend (connect health check for remote, or load ONNX model).
    pub async fn warm(&self) -> Result<(), EmbedderError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(EmbedderError::Cancelled);
        }
        self.backend.warm().await
    }

    fn try_admit(&self, is_query: bool) -> Result<AdmitGuard, EmbedderError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(EmbedderError::Cancelled);
        }
        let limit = self
            .config
            .max_concurrency
            .max(1)
            .saturating_add(self.config.max_queue.max(1))
            .saturating_add(if is_query { 2 } else { 0 });
        let mut current = self.admitted.load(Ordering::Acquire);
        loop {
            if current >= limit {
                return Err(EmbedderError::Overloaded);
            }
            match self.admitted.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Ok(AdmitGuard {
                        counter: Arc::clone(&self.admitted),
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }

    async fn embed_queries_admitted(
        &self,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbedderError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(EmbedderError::Cancelled);
        }
        let _permit = self
            .query_sem
            .acquire()
            .await
            .map_err(|_| EmbedderError::Cancelled)?;
        let raw = self.backend.embed_queries(texts).await?;
        self.verify_batch_vectors(raw, texts.len())
    }

    async fn embed_documents_admitted(
        &self,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbedderError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(EmbedderError::Cancelled);
        }
        let _doc_permit = self
            .document_sem
            .acquire()
            .await
            .map_err(|_| EmbedderError::Cancelled)?;
        let _inf_permit = self
            .inference_sem
            .acquire()
            .await
            .map_err(|_| EmbedderError::Cancelled)?;
        let raw = self.backend.embed_documents(texts).await?;
        self.verify_batch_vectors(raw, texts.len())
    }

    async fn truncate_document_admitted(
        &self,
        text: &str,
    ) -> Result<(String, bool), EmbedderError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(EmbedderError::Cancelled);
        }
        let _permit = self
            .truncate_sem
            .acquire()
            .await
            .map_err(|_| EmbedderError::Cancelled)?;
        self.backend.truncate_document(text).await
    }

    async fn truncate_documents_admitted(
        &self,
        texts: &[String],
    ) -> Result<Vec<(String, bool)>, EmbedderError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(EmbedderError::Cancelled);
        }
        let _permit = self
            .truncate_sem
            .acquire()
            .await
            .map_err(|_| EmbedderError::Cancelled)?;
        self.backend.truncate_documents(texts).await
    }

    fn verify_batch_vectors(
        &self,
        vectors: Vec<Vec<f32>>,
        expected_count: usize,
    ) -> Result<Vec<Vec<f32>>, EmbedderError> {
        if vectors.len() != expected_count {
            return Err(EmbedderError::Unavailable {
                retryable: false,
                message: format!(
                    "embedder returned {} vectors, expected {expected_count}",
                    vectors.len()
                ),
            });
        }
        let mut normalized = Vec::with_capacity(vectors.len());
        for vec in vectors {
            normalized.push(truncate_and_l2_normalize(&vec, self.config.dims)?);
        }
        Ok(normalized)
    }

    pub async fn embed_queries(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedderError> {
        let _admit = self.try_admit(true)?;
        self.embed_queries_admitted(texts).await
    }

    pub async fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedderError> {
        let _admit = self.try_admit(false)?;
        self.embed_documents_admitted(texts).await
    }

    #[cfg(test)]
    pub async fn truncate_document(&self, text: &str) -> Result<(String, bool), EmbedderError> {
        let _admit = self.try_admit(false)?;
        self.truncate_document_admitted(text).await
    }

    pub async fn truncate_documents(
        &self,
        texts: &[String],
    ) -> Result<Vec<(String, bool)>, EmbedderError> {
        let _admit = self.try_admit(false)?;
        self.truncate_documents_admitted(texts).await
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.backend.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Standalone `embedd` HTTP router (exact wire parity with `embedd/server.py`)
// ---------------------------------------------------------------------------

enum BodyReadError {
    PayloadTooLarge(String),
    Invalid(String),
}

async fn read_json_body(headers: &HeaderMap, body: Body) -> Result<Value, BodyReadError> {
    if let Some(raw_len) = headers.get(CONTENT_LENGTH) {
        let len_str = raw_len
            .to_str()
            .map_err(|_| BodyReadError::Invalid("invalid Content-Length header".to_string()))?;
        let declared = len_str
            .trim()
            .parse::<usize>()
            .map_err(|_| BodyReadError::Invalid("invalid Content-Length header".to_string()))?;
        if declared > MAX_BODY_BYTES {
            return Err(BodyReadError::PayloadTooLarge(format!(
                "request body exceeds {MAX_BODY_BYTES} bytes"
            )));
        }
    }
    let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_| {
            BodyReadError::PayloadTooLarge(format!("request body exceeds {MAX_BODY_BYTES} bytes"))
        })?;
    let payload: Value = serde_json::from_slice(&bytes)
        .map_err(|_| BodyReadError::Invalid("invalid JSON body".to_string()))?;
    if !payload.is_object() {
        return Err(BodyReadError::Invalid(
            "JSON body must be an object".to_string(),
        ));
    }
    Ok(payload)
}

fn extract_texts(payload: &Value) -> Result<Vec<String>, String> {
    let arr = payload
        .get("texts")
        .and_then(Value::as_array)
        .ok_or_else(|| "'texts' must be a list of strings".to_string())?;
    if arr.len() > MAX_BATCH_TEXTS {
        return Err(format!("'texts' exceeds max batch size {MAX_BATCH_TEXTS}"));
    }
    let mut texts = Vec::with_capacity(arr.len());
    let mut total_chars = 0usize;
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| "every entry in 'texts' must be a string".to_string())?;
        let char_len = s.chars().count();
        if char_len > MAX_TEXT_CHARS {
            return Err(format!("text entry exceeds max length {MAX_TEXT_CHARS} chars"));
        }
        total_chars += char_len;
        if total_chars > MAX_BATCH_CHARS {
            return Err(format!(
                "total batch length exceeds {MAX_BATCH_CHARS} chars"
            ));
        }
        texts.push(s.to_string());
    }
    Ok(texts)
}

fn embedder_error_response(err: EmbedderError) -> Response {
    match err {
        EmbedderError::Overloaded => {
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({ "error": "embedd overloaded", "retryable": true })),
            )
                .into_response();
            resp.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("1"));
            resp
        }
        EmbedderError::InvalidInput(msg) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
        }
        EmbedderError::Cancelled => {
            let status = StatusCode::from_u16(499).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
            (status, Json(json!({ "error": "caller disconnected" }))).into_response()
        }
        EmbedderError::Unavailable { retryable, message } => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": message, "retryable": retryable })),
        )
            .into_response(),
        EmbedderError::Transport(msg) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": msg, "retryable": true })),
        )
            .into_response(),
    }
}

fn body_error_response(err: BodyReadError) -> Response {
    match err {
        BodyReadError::PayloadTooLarge(msg) => {
            (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": msg }))).into_response()
        }
        BodyReadError::Invalid(msg) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
        }
    }
}

async fn embedd_health_handler(State(embedder): State<Arc<HostEmbedder>>) -> Response {
    if !embedder.is_ready() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "unavailable", "ready": false })),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "ready": true,
            "dims": embedder.dims(),
            "max_tokens": embedder.max_tokens(),
            "model": embedder.model_name(),
        })),
    )
        .into_response()
}

async fn embedd_queries_handler(
    State(embedder): State<Arc<HostEmbedder>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let _admit = match embedder.try_admit(true) {
        Ok(g) => g,
        Err(err) => return embedder_error_response(err),
    };
    let payload = match read_json_body(&headers, body).await {
        Ok(p) => p,
        Err(err) => return body_error_response(err),
    };
    let texts = match extract_texts(&payload) {
        Ok(t) => t,
        Err(msg) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response(),
    };
    if !embedder.is_ready() {
        if let Err(err) = embedder.warm().await {
            return embedder_error_response(err);
        }
    }
    if texts.is_empty() {
        return (
            StatusCode::OK,
            Json(json!({
                "dims": embedder.dims(),
                "count": 0,
                "vectors_f32_b64": "",
            })),
        )
            .into_response();
    }
    let vectors = match embedder.embed_queries_admitted(&texts).await {
        Ok(v) => v,
        Err(err) => return embedder_error_response(err),
    };
    let encoded = match encode_vectors_f32_le_b64(&vectors, embedder.dims()) {
        Ok(s) => s,
        Err(err) => return embedder_error_response(err),
    };
    (
        StatusCode::OK,
        Json(json!({
            "dims": embedder.dims(),
            "count": vectors.len(),
            "vectors_f32_b64": encoded,
        })),
    )
        .into_response()
}

async fn embedd_documents_handler(
    State(embedder): State<Arc<HostEmbedder>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let _admit = match embedder.try_admit(false) {
        Ok(g) => g,
        Err(err) => return embedder_error_response(err),
    };
    let payload = match read_json_body(&headers, body).await {
        Ok(p) => p,
        Err(err) => return body_error_response(err),
    };
    let texts = match extract_texts(&payload) {
        Ok(t) => t,
        Err(msg) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response(),
    };
    if !embedder.is_ready() {
        if let Err(err) = embedder.warm().await {
            return embedder_error_response(err);
        }
    }
    if texts.is_empty() {
        return (
            StatusCode::OK,
            Json(json!({
                "dims": embedder.dims(),
                "count": 0,
                "vectors_f32_b64": "",
            })),
        )
            .into_response();
    }
    let vectors = match embedder.embed_documents_admitted(&texts).await {
        Ok(v) => v,
        Err(err) => return embedder_error_response(err),
    };
    let encoded = match encode_vectors_f32_le_b64(&vectors, embedder.dims()) {
        Ok(s) => s,
        Err(err) => return embedder_error_response(err),
    };
    (
        StatusCode::OK,
        Json(json!({
            "dims": embedder.dims(),
            "count": vectors.len(),
            "vectors_f32_b64": encoded,
        })),
    )
        .into_response()
}

async fn embedd_truncate_handler(
    State(embedder): State<Arc<HostEmbedder>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let _admit = match embedder.try_admit(false) {
        Ok(g) => g,
        Err(err) => return embedder_error_response(err),
    };
    if !embedder.is_ready() {
        if let Err(err) = embedder.warm().await {
            return embedder_error_response(err);
        }
    }
    let payload = match read_json_body(&headers, body).await {
        Ok(p) => p,
        Err(err) => return body_error_response(err),
    };
    if payload.get("texts").is_some() {
        let texts = match extract_texts(&payload) {
            Ok(t) => t,
            Err(msg) => {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
            }
        };
        let items = match embedder.truncate_documents_admitted(&texts).await {
            Ok(v) => v,
            Err(err) => return embedder_error_response(err),
        };
        let wire: Vec<Value> = items
            .into_iter()
            .map(|(text, truncated)| json!({ "text": text, "truncated": truncated }))
            .collect();
        return (StatusCode::OK, Json(json!({ "items": wire }))).into_response();
    }

    let Some(text) = payload.get("text").and_then(Value::as_str) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "'text' must be a string" })),
        )
            .into_response();
    };
    if text.chars().count() > MAX_TEXT_CHARS {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("'text' exceeds max length {MAX_TEXT_CHARS} chars") })),
        )
            .into_response();
    }
    match embedder.truncate_document_admitted(text).await {
        Ok((out_text, truncated)) => (
            StatusCode::OK,
            Json(json!({ "text": out_text, "truncated": truncated })),
        )
            .into_response(),
        Err(err) => embedder_error_response(err),
    }
}

/// Build the standalone `longhouse-embedd` HTTP/UDS router backed by a shared [`HostEmbedder`].
///
/// Routes:
/// - `GET  /health`
/// - `POST /v1/embed/queries`
/// - `POST /v1/embed/documents`
/// - `POST /v1/truncate`
pub fn embedd_router(embedder: Arc<HostEmbedder>) -> Router {
    let _keep = HeaderName::from_static("retry-after");
    Router::new()
        .route("/health", get(embedd_health_handler))
        .route("/v1/embed/queries", post(embedd_queries_handler))
        .route("/v1/embed/documents", post(embedd_documents_handler))
        .route("/v1/truncate", post(embedd_truncate_handler))
        .with_state(embedder)
        .layer(axum::extract::DefaultBodyLimit::disable())
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use tokio::sync::Notify;
    use tower::ServiceExt;

    struct DeterministicMockBackend {
        dims: usize,
        ready: AtomicBool,
        gate: Option<Arc<Notify>>,
        entered: Option<Arc<Notify>>,
    }

    impl DeterministicMockBackend {
        fn new(dims: usize) -> Self {
            Self {
                dims,
                ready: AtomicBool::new(true),
                gate: None,
                entered: None,
            }
        }

        fn vector_for(&self, prefix: &str, text: &str) -> Vec<f32> {
            let mut v = vec![0.0f32; self.dims];
            let mut acc: u64 = 0xcbf29ce484222325;
            for b in prefix.bytes().chain(text.bytes()) {
                acc ^= u64::from(b);
                acc = acc.wrapping_mul(0x100000001b3);
            }
            for (i, slot) in v.iter_mut().enumerate() {
                let mixed = acc.wrapping_add((i as u64).wrapping_mul(2654435761));
                *slot = ((mixed & 0xffff) as f32 / 32768.0) - 1.0;
            }
            // Deliberately unnormalized (scaled by 3.0) so HostEmbedder normalization is exercised.
            for slot in &mut v {
                *slot *= 3.0;
            }
            v
        }
    }

    impl EmbedderBackend for DeterministicMockBackend {
        fn mode(&self) -> &'static str {
            "mock"
        }

        fn is_ready(&self) -> bool {
            self.ready.load(Ordering::Acquire)
        }

        fn embed_queries<'a>(
            &'a self,
            texts: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedderError>> {
            Box::pin(async move {
                if !self.is_ready() {
                    return Err(EmbedderError::Unavailable {
                        retryable: true,
                        message: "mock not ready".to_string(),
                    });
                }
                if let Some(ref entered) = self.entered {
                    entered.notify_waiters();
                }
                if let Some(ref gate) = self.gate {
                    gate.notified().await;
                }
                Ok(texts.iter().map(|t| self.vector_for("q:", t)).collect())
            })
        }

        fn embed_documents<'a>(
            &'a self,
            texts: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedderError>> {
            Box::pin(async move {
                if !self.is_ready() {
                    return Err(EmbedderError::Unavailable {
                        retryable: true,
                        message: "mock not ready".to_string(),
                    });
                }
                if let Some(ref entered) = self.entered {
                    entered.notify_waiters();
                }
                if let Some(ref gate) = self.gate {
                    gate.notified().await;
                }
                Ok(texts.iter().map(|t| self.vector_for("d:", t)).collect())
            })
        }

        fn truncate_document<'a>(
            &'a self,
            text: &'a str,
        ) -> BoxFuture<'a, Result<(String, bool), EmbedderError>> {
            Box::pin(async move { Ok(clip_chars_sandwich(text, 24)) })
        }
    }

    #[test]
    fn matryoshka_truncation_l2_normalization_and_nan_rejection() {
        // Prefix truncation from 6 dims -> 4 dims then L2 renormalization.
        let raw = vec![3.0f32, 4.0, 0.0, 0.0, 99.0, -99.0];
        let norm = truncate_and_l2_normalize(&raw, 4).unwrap();
        assert_eq!(norm.len(), 4);
        assert!((norm[0] - 0.6).abs() < 1e-6);
        assert!((norm[1] - 0.8).abs() < 1e-6);
        let l2: f32 = norm.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((l2 - 1.0).abs() < 1e-6);

        // NaN rejected.
        assert!(matches!(
            truncate_and_l2_normalize(&[1.0, f32::NAN, 0.0], 3),
            Err(EmbedderError::Unavailable { retryable: false, .. })
        ));
        // Inf rejected.
        assert!(matches!(
            truncate_and_l2_normalize(&[f32::INFINITY, 1.0], 2),
            Err(EmbedderError::Unavailable { retryable: false, .. })
        ));
        // Near-zero norm rejected.
        assert!(matches!(
            truncate_and_l2_normalize(&[1e-9, -1e-9, 0.0], 3),
            Err(EmbedderError::Unavailable { retryable: false, .. })
        ));
        // Too few dims rejected.
        assert!(matches!(
            truncate_and_l2_normalize(&[1.0, 0.0], 4),
            Err(EmbedderError::Unavailable { retryable: false, .. })
        ));
    }

    #[test]
    fn base64_f32_roundtrip_and_shape_validation() {
        let v1 = truncate_and_l2_normalize(&[1.0, 2.0, 3.0, 4.0], 4).unwrap();
        let v2 = truncate_and_l2_normalize(&[4.0, 3.0, 2.0, 1.0], 4).unwrap();
        let b64 = encode_vectors_f32_le_b64(&[v1.clone(), v2.clone()], 4).unwrap();

        let decoded = decode_vectors_f32_le_b64(&b64, 2, 4, 4).unwrap();
        assert_eq!(decoded.len(), 2);
        for (a, b) in decoded[0].iter().zip(v1.iter()) {
            assert!((a - b).abs() < 1e-6);
        }

        // Prefix-truncating from 4 -> 2 during decode renormalizes properly.
        let truncated = decode_vectors_f32_le_b64(&b64, 2, 4, 2).unwrap();
        assert_eq!(truncated[0].len(), 2);
        let l2: f32 = truncated[0].iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((l2 - 1.0).abs() < 1e-6);

        // Wrong expected count rejected.
        assert!(decode_vectors_f32_le_b64(&b64, 3, 4, 4).is_err());
    }

    #[test]
    fn symlink_is_refused_for_model_artifacts() {
        let dir = std::env::temp_dir().join(format!(
            "longhouse-embedder-symlink-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let real_file = dir.join("real.onnx");
        std::fs::write(&real_file, b"onnx-placeholder").unwrap();
        assert!(verify_regular_non_symlink(&real_file, "embedding model").is_ok());

        #[cfg(unix)]
        {
            let link_file = dir.join("model_fp16.onnx");
            std::os::unix::fs::symlink(&real_file, &link_file).unwrap();
            let err = verify_regular_non_symlink(&link_file, "embedding model").unwrap_err();
            assert!(
                matches!(err, EmbedderError::Unavailable { retryable: false, .. }),
                "expected non-retryable Unavailable for symlink, got {err:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_host_embedder_is_strictly_lazy_and_unconfigured_is_clean() {
        let http = reqwest::Client::new();
        let embedder = HostEmbedder::new(EmbedderConfig::default(), http);
        assert!(!embedder.is_configured());
        assert!(!embedder.is_ready());
        let snap = embedder.status_snapshot();
        assert_eq!(snap.mode, "disabled");
        assert!(!snap.configured);
        assert!(!snap.ready);
        assert_eq!(snap.model, DEFAULT_EMBEDDING_MODEL);
        assert_eq!(snap.dims, DEFAULT_EMBEDDING_DIMS);
        assert_eq!(snap.projector_id, DEFAULT_EMBEDDING_PROJECTOR_ID);
    }

    #[tokio::test]
    async fn remote_client_roundtrips_against_embedd_router_over_http() {
        let mut server_cfg = EmbedderConfig::default();
        server_cfg.dims = 8;
        let mock = Arc::new(DeterministicMockBackend::new(8));
        let server_embedder = Arc::new(HostEmbedder::with_mock_backend(server_cfg, mock));
        let app = embedd_router(Arc::clone(&server_embedder));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut client_cfg = EmbedderConfig::default();
        client_cfg.dims = 8;
        client_cfg.remote_url = Some(format!("http://{addr}"));
        let client_embedder = HostEmbedder::new(client_cfg, reqwest::Client::new());

        assert!(client_embedder.is_configured());
        // Strictly lazy before first call!
        assert!(!client_embedder.is_ready());

        client_embedder.warm().await.unwrap();
        assert!(client_embedder.is_ready());

        let q_vecs = client_embedder
            .embed_queries(&["hello world".to_string(), "second query".to_string()])
            .await
            .unwrap();
        assert_eq!(q_vecs.len(), 2);
        assert_eq!(q_vecs[0].len(), 8);
        let norm: f32 = q_vecs[0].iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5);

        let d_vecs = client_embedder
            .embed_documents(&["doc one".to_string()])
            .await
            .unwrap();
        assert_eq!(d_vecs.len(), 1);
        assert_eq!(d_vecs[0].len(), 8);

        let (trunc_text, was_trunc) = client_embedder
            .truncate_document("abcdefghijklmnopqrstuvwxyz0123456789")
            .await
            .unwrap();
        assert!(was_trunc);
        assert!(trunc_text.contains("\n...\n"));

        server_task.abort();
    }

    #[tokio::test]
    async fn embedd_router_enforces_validation_and_overload_429() {
        let mut cfg = EmbedderConfig::default();
        cfg.dims = 4;
        cfg.max_concurrency = 1;
        cfg.max_queue = 1; // doc admission limit = 1 + 1 = 2; query reserve adds +2.

        let gate = Arc::new(Notify::new());
        let entered = Arc::new(Notify::new());
        let mock = Arc::new(DeterministicMockBackend {
            dims: 4,
            ready: AtomicBool::new(true),
            gate: Some(Arc::clone(&gate)),
            entered: Some(Arc::clone(&entered)),
        });
        let embedder = Arc::new(HostEmbedder::with_mock_backend(cfg, mock));
        let app = embedd_router(Arc::clone(&embedder));

        // 1. Bad JSON / missing texts -> 400
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/embed/queries")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"texts": "not-a-list"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 2. Oversized Content-Length -> 413
        let resp_big = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/embed/documents")
                    .header("content-length", (MAX_BODY_BYTES + 1).to_string())
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_big.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 3. Saturate document admission (limit = 2), 3rd document returns 429 + Retry-After: 1
        let app1 = app.clone();
        let t1 = tokio::spawn(async move {
            app1.oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/embed/documents")
                    .body(Body::from(r#"{"texts": ["a"]}"#))
                    .unwrap(),
            )
            .await
            .unwrap()
        });
        entered.notified().await;

        let app2 = app.clone();
        let t2 = tokio::spawn(async move {
            app2.oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/embed/documents")
                    .body(Body::from(r#"{"texts": ["b"]}"#))
                    .unwrap(),
            )
            .await
            .unwrap()
        });
        // Give t2 a moment to enter admission and queue on semaphore.
        tokio::time::sleep(Duration::from_millis(30)).await;

        let resp_429 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/embed/documents")
                    .body(Body::from(r#"{"texts": ["c"]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_429.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            resp_429
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );

        // Release blocked tasks cleanly.
        gate.notify_waiters();
        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.notify_waiters();
        let r1 = t1.await.unwrap();
        let r2 = t2.await.unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        assert_eq!(r2.status(), StatusCode::OK);
    }

    #[test]
    fn parses_real_models_json_embedding_contract() {
        let sample = r#"{
            "embedding": {
                "default": {
                    "provider": "local-onnx",
                    "model": "google/embeddinggemma-300m",
                    "dims": 256,
                    "outputName": "sentence_embedding",
                    "queryPrefix": "task: search result | query: ",
                    "documentPrefix": "title: none | text: ",
                    "artifact": {
                        "revision": "5090578d9565bb06545b4552f76e6bc2c93e4a66"
                    }
                }
            }
        }"#;
        let parsed = parse_models_embedding_contract(sample).unwrap();
        assert_eq!(parsed.model, DEFAULT_EMBEDDING_MODEL);
        assert_eq!(parsed.dims, 256);
        assert_eq!(parsed.projector_id, DEFAULT_EMBEDDING_PROJECTOR_ID);
    }
}
