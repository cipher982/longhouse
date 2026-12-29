//! HTTP client for the Longhouse Machine Agent surface.
//!
//! Storage-v2 envelopes, media objects, source manifests, and the small JSON
//! posts around them. `api_url` still carries the historical
//! `/api/agents/ingest` suffix as the string every other path is derived from;
//! the route itself no longer exists on either side.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use flate2::write::GzEncoder;
use flate2::Compression;
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_ENCODING, CONTENT_TYPE, USER_AGENT};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::io::Write;

use crate::config::ShipperConfig;
use crate::host_link::HostLink;
use crate::scheduler::SHIPPING_IN_FLIGHT_CAP;

/// Attempts and spacing for the startup capability negotiation.
///
/// The window is deliberately short: it exists to survive a deploy or a blip,
/// not to hold a caller open against a host that is genuinely gone. Covering a
/// long outage requires capturing locally without a negotiated capability,
/// which needs cached capabilities and a renegotiation path so a cached tenant
/// can never outlive the tenant it was issued for.
pub(crate) const STARTUP_NEGOTIATION_ATTEMPTS: usize = 4;
#[cfg(not(test))]
pub(crate) const STARTUP_NEGOTIATION_BACKOFF: Duration = Duration::from_secs(5);
/// Unit tests exercise the retry count and error surfacing, not the wall-clock
/// spacing; 5 s here cost the engine suite a minute of real sleep.
#[cfg(test)]
pub(crate) const STARTUP_NEGOTIATION_BACKOFF: Duration = Duration::from_millis(10);
pub(crate) const STARTUP_NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(5);
use crate::pipeline::compressor::{content_encoding, CompressionAlgo};
use crate::storage_v2_wire::{
    MachineIdentityMismatch, StorageV2BodyEncoding, StorageV2Capabilities, StorageV2Envelope,
    StorageV2Receipt, StorageV2ResumeQuery, StorageV2SourceManifest, StorageV2SourceResume,
};
use crate::storage_v2_wire::{
    STORAGE_V2_CAPABILITIES_PATH, STORAGE_V2_LANE_HEADER, STORAGE_V2_SOURCE_EPOCHS_PATH,
};

/// zstd level for runtime-event batches. Level 3 encodes a 2 MiB batch in a
/// few milliseconds, against round trips of 140 ms and more.
const RUNTIME_BATCH_ZSTD_LEVEL: i32 = 3;
/// A journal request this small fits a new connection's first flight (ten
/// packets), so encoding it saves no time.
const JOURNAL_PLAIN_BYTES: usize = 12 * 1024;
/// How long a refused zstd runtime batch keeps this client sending plain.
/// A host older than the encoding costs one refused, already-compressed
/// request per window; a batch refused for its content rather than its
/// encoding (a poison event, isolated plain) costs plain-speed delivery for
/// one window, not for the life of the process.
const RUNTIME_BATCH_ZSTD_RETRY: Duration = Duration::from_secs(15 * 60);
/// Longest pause one host-wide restart refusal may impose on every request.
/// The runtime's K1 `Retry-After` is at most the claim's remaining
/// `expected_back_by` window, capped at 5 s server-side; 10 s bounds a buggy or
/// hostile header without starving liveness.
const MAX_HOST_RETRY_AFTER: Duration = Duration::from_secs(10);
/// Longest pause one lane's 429/503 `Retry-After` may impose on later
/// requests to that same lane. The server's own backpressure hints are a few
/// seconds; 30 s bounds a pathological header.
const MAX_LANE_RETRY_AFTER: Duration = Duration::from_secs(30);

/// Origin of a process-local monotonic clock, for refusal timestamps an
/// atomic can hold.
static RUNTIME_CLOCK_START: std::sync::LazyLock<std::time::Instant> =
    std::sync::LazyLock::new(std::time::Instant::now);

fn runtime_clock_ms() -> u64 {
    RUNTIME_CLOCK_START.elapsed().as_millis() as u64
}

const STORAGE_BACKPRESSURE_HEADER: &str = "X-Longhouse-Storage-Backpressure";

#[derive(Debug, Clone)]
pub struct StorageV2Backpressure {
    pub lane: String,
    pub retry_after: Duration,
    /// The refusal was a typed planned restart (`runtime_restarting` /
    /// `runtime_unreachable`), not a busy lane. Retries are the same; the
    /// error names the code so restart-shaped classification can see it.
    pub restart_code: Option<String>,
    /// The refusal was `import_budget_reached` for imported history: holds
    /// history only and must not penalize non-history repair traffic.
    pub import_budget_reached: bool,
    /// Why the host refused, for counting: `storage_lane_busy`, `rate_limited`,
    /// `import_budget_reached`, a restart code, or the catalog error code.
    pub reason: String,
}

impl std::fmt::Display for StorageV2Backpressure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.import_budget_reached {
            return write!(
                formatter,
                "storage-v2 {} lane import budget reached; retry after {}ms",
                self.lane,
                self.retry_after.as_millis()
            );
        }
        match &self.restart_code {
            Some(code) => write!(
                formatter,
                "storage-v2 {} lane paused: {code}; retry after {}ms",
                self.lane,
                self.retry_after.as_millis()
            ),
            None => write!(
                formatter,
                "storage-v2 {} lane busy; retry after {}ms",
                self.lane,
                self.retry_after.as_millis()
            ),
        }
    }
}

impl std::error::Error for StorageV2Backpressure {}

#[derive(Debug, Clone)]
pub struct StorageV2Conflict {
    pub code: String,
    pub message: String,
    pub details: serde_json::Value,
    pub response_body: String,
}

impl std::fmt::Display for StorageV2Conflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "storage-v2 conflict {}: {}",
            self.code, self.message
        )
    }
}

impl std::error::Error for StorageV2Conflict {}

/// The Runtime Host refused an envelope as structurally invalid.
///
/// Distinct from a conflict: a conflict is about lineage the host might later
/// accept, this is about bytes it will never accept. Retrying a stored request
/// body verbatim cannot change the verdict, so this has to be terminal or the
/// envelope retries until someone notices.
#[derive(Debug, Clone)]
pub struct StorageV2EnvelopeRejected {
    pub code: String,
    pub message: String,
    pub response_body: String,
}

impl std::fmt::Display for StorageV2EnvelopeRejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "storage-v2 envelope rejected {}: {}",
            self.code, self.message
        )
    }
}

impl std::error::Error for StorageV2EnvelopeRejected {}

/// The Runtime Host refused an envelope because its session was deleted
/// (410 `session_deleted`). The host's tombstone is permanent: no retry of
/// this or any later envelope for the session can be accepted.
#[derive(Debug, Clone)]
pub struct StorageV2SessionDeleted {
    pub message: String,
    #[allow(dead_code)]
    pub response_body: String,
}

impl std::fmt::Display for StorageV2SessionDeleted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "storage-v2 session deleted: {}", self.message)
    }
}

impl std::error::Error for StorageV2SessionDeleted {}

#[derive(Debug, Clone)]
pub struct StorageV2HttpError {
    pub status: u16,
    pub status_text: String,
    pub body: String,
}

impl std::fmt::Display for StorageV2HttpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "storage-v2 envelope POST returned {}: {}",
            self.status_text, self.body
        )
    }
}

impl std::error::Error for StorageV2HttpError {}

#[derive(Debug, Clone)]
pub struct StorageV2SourceNotFound {
    pub source_epoch: String,
    pub response_body: String,
}

impl std::fmt::Display for StorageV2SourceNotFound {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "storage-v2 source epoch {} was not found",
            self.source_epoch
        )
    }
}

impl std::error::Error for StorageV2SourceNotFound {}

#[derive(Deserialize)]
struct StorageV2ErrorResponse {
    detail: StorageV2ErrorDetail,
}

#[derive(Deserialize)]
struct StorageV2ErrorDetail {
    code: String,
    message: String,
    #[serde(default)]
    details: serde_json::Value,
}

/// 4xx statuses that a later attempt can still satisfy.
const RETRYABLE_CLIENT_STATUS: &[u16] = &[
    401, // token refreshed between queue and drain
    403, // transient authorization, same shape as 401 here
    408, // server-side request timeout
    429, // rate limited
];

/// Failure from a small JSON POST where callers need to distinguish a
/// permanent HTTP rejection from a retryable transport failure.
#[derive(Debug)]
pub enum JsonPostError {
    Transport(String),
    Http {
        status: u16,
        body: String,
        retry_after: Option<Duration>,
    },
}

#[derive(Debug)]
pub struct HeartbeatPostResponse {
    pub headers: HeaderMap,
    pub raw_bytes: usize,
    pub wire_bytes: usize,
}

const HEARTBEAT_ENCODING_HEADER: &str = "X-Longhouse-Request-Encodings";
const MACHINE_FRESH_HORIZON_HEADER: &str = "X-Longhouse-Machine-Fresh-Horizon";

#[derive(Debug)]
struct JsonPostResponse {
    headers: HeaderMap,
    wire_bytes: usize,
    /// The unread body.
    response: reqwest::Response,
}

/// What the Runtime Host says it did with journaled events.
#[derive(Debug)]
pub(crate) enum JournalReply {
    /// A receipt (sequence, status) for each event it reached, in order.
    Receipts {
        id: String,
        receipts: Vec<(i64, String)>,
    },
    /// A host from before the journal: it committed, and confirms no event.
    LegacyCommit(u64),
}
#[derive(Debug)]
pub struct HeartbeatPostFailure {
    pub error: JsonPostError,
    pub raw_bytes: usize,
    pub wire_bytes: usize,
}

impl std::fmt::Display for HeartbeatPostFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(formatter)
    }
}

impl std::error::Error for HeartbeatPostFailure {}

#[derive(Clone, Copy)]
struct RetryAfterWindow {
    until: Instant,
    release_on_serving: bool,
    serving_generation: u64,
}

impl JsonPostError {
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Http { retry_after, .. } => *retry_after,
            Self::Transport(_) => None,
        }
    }

    /// A rejection is permanent only when retrying cannot change the outcome.
    ///
    /// Rate limits, auth refreshes, and request timeouts are 4xx but transient:
    /// dead-lettering them loses events exactly when the outbox is busiest, which
    /// is the failure this classification exists to prevent. This module already
    /// retries 429 with backoff on the archive path; the runtime lane must agree.
    pub fn permanent_status_code(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } if RETRYABLE_CLIENT_STATUS.contains(status) => None,
            Self::Http { status, .. } if (400..=499).contains(status) => Some(*status),
            Self::Transport(_) | Self::Http { .. } => None,
        }
    }

    pub fn response_body(&self) -> Option<&str> {
        match self {
            Self::Http { body, .. } => Some(body),
            Self::Transport(_) => None,
        }
    }
}

impl std::fmt::Display for JsonPostError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => write!(formatter, "POST failed: {error}"),
            Self::Http { status, body, .. } => write!(formatter, "POST returned {status}: {body}"),
        }
    }
}

impl std::error::Error for JsonPostError {}

/// Say what a request that never got an HTTP status actually ran into.
///
/// reqwest's own Display is "error sending request for url (...)" for a
/// timeout, a refused connection, a DNS miss and a TLS failure alike, so it
/// tells the reader nothing. The cause goes first and the destination last, so
/// a status line truncated for display still keeps the cause.
pub(crate) fn describe_transport_error(
    error: &reqwest::Error,
    request_timeout: Option<Duration>,
) -> String {
    let cause = if error.is_timeout() {
        match request_timeout {
            Some(limit) => format!("timed out: no response within {}", compact_duration(limit)),
            None => "timed out: no response before the client timeout".to_string(),
        }
    } else {
        let mut chain = Vec::new();
        let mut source = std::error::Error::source(error);
        while let Some(cause) = source {
            let text = cause.to_string();
            if chain.last() != Some(&text) {
                chain.push(text);
            }
            source = cause.source();
        }
        let detail = if chain.is_empty() {
            error.to_string()
        } else {
            chain.join(": ")
        };
        if error.is_connect() {
            format!("could not connect: {detail}")
        } else {
            detail
        }
    };
    match error.url() {
        Some(url) => format!("{cause} ({}{})", url.host_str().unwrap_or(""), url.path()),
        None => cause,
    }
}

fn compact_duration(duration: Duration) -> String {
    if duration.subsec_millis() == 0 {
        format!("{}s", duration.as_secs())
    } else {
        format!("{}ms", duration.as_millis())
    }
}

/// HTTP client with connection pooling and retry logic.
#[derive(Clone)]
pub struct ShipperClient {
    pub(crate) machine_name: String,
    /// Every request carries the device token; reach it through `client()`,
    /// which checks the Tailscale route first.
    http: reqwest::Client,
    /// The Runtime Host address when it is plain http to a Tailscale
    /// destination, so every request first checks Tailscale is up.
    tailscale_route_url: Option<Arc<str>>,
    /// Base URL every request path is derived from. Historical name: the
    /// `/api/agents/ingest` suffix is a string template, not a live route.
    ingest_url: String,
    /// Whether runtime-event batches are zstd-encoded: a zstd client's choice.
    runtime_batch_zstd: bool,
    /// `runtime_clock_ms()` of the last refused zstd batch; 0 when none was.
    /// Shared by every clone, since they all talk to the same Runtime Host.
    runtime_batch_zstd_refused_at: Arc<AtomicU64>,
    /// Whether the last journal reply came from a host that reads batches. One
    /// from before them refuses every batch, and finding that out again costs
    /// eight refused requests per event.
    journal_batches: Arc<AtomicBool>,
    /// Whether the Runtime Host explicitly advertised gzip for heartbeat requests.
    heartbeat_gzip_negotiated: Arc<AtomicBool>,
    /// A gzip 400, 413 or 415 permanently disables heartbeat gzip for this process.
    heartbeat_gzip_disabled: Arc<AtomicBool>,
    host_link: HostLink,
    retry_after: Arc<Mutex<Option<RetryAfterWindow>>>,
    /// Caller-local `Retry-After` windows, keyed by request lane (path, plus
    /// the storage-v2 lane). A 429 or lane 503 paces only later requests on
    /// the same lane, so backpressure on one route never stalls another.
    lane_retry_after: Arc<Mutex<std::collections::HashMap<String, Instant>>>,
    /// Whether requests through this handle ship imported history (see
    /// `import_history`): they carry the history header and pace on their own
    /// retry lane, so a budget refusal never slows live work.
    import_history: bool,
}

impl ShipperClient {
    /// Create a new client with specific compression algorithm.
    pub fn with_compression(config: &ShipperConfig, compression: CompressionAlgo) -> Result<Self> {
        let mut default_headers = HeaderMap::new();
        // Always send a user agent: presence POSTs without one were blocked at the edge (403, error 1010)
        // while curl to the same URL worked.
        default_headers.insert(
            USER_AGENT,
            HeaderValue::from_str(&format!("longhouse-engine/{}", env!("CARGO_PKG_VERSION")))
                .context("invalid user-agent header value")?,
        );
        default_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        default_headers.insert(
            CONTENT_ENCODING,
            HeaderValue::from_static(content_encoding(compression)),
        );
        default_headers.insert(
            "X-Longhouse-Machine-Id",
            HeaderValue::from_str(&config.machine_name)
                .context("invalid machine identity header value")?,
        );

        if let Some(ref token) = config.api_token {
            default_headers.insert(
                "X-Agents-Token",
                HeaderValue::from_str(token).context("invalid token header value")?,
            );
        }

        let client = crate::runtime_http::client_builder()
            .default_headers(default_headers)
            .timeout(Duration::from_secs(config.timeout_seconds))
            .connect_timeout(Duration::from_secs(5))
            .pool_idle_timeout(Duration::from_secs(120))
            .pool_max_idle_per_host(SHIPPING_IN_FLIGHT_CAP)
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .context("building HTTP client")?;

        let ingest_url = format!("{}/api/agents/ingest", config.api_url.trim_end_matches('/'));

        Ok(Self {
            http: client,
            machine_name: config.machine_name.clone(),
            tailscale_route_url: crate::plaintext_http::needs_tailscale_route(&config.api_url)
                .then(|| Arc::from(config.api_url.as_str())),
            ingest_url,
            runtime_batch_zstd: matches!(compression, CompressionAlgo::Zstd),
            runtime_batch_zstd_refused_at: Arc::new(AtomicU64::new(0)),
            journal_batches: Arc::new(AtomicBool::new(true)),
            heartbeat_gzip_negotiated: Arc::new(AtomicBool::new(false)),
            heartbeat_gzip_disabled: Arc::new(AtomicBool::new(false)),
            host_link: HostLink::new(),
            retry_after: Arc::new(Mutex::new(None)),
            lane_retry_after: Arc::new(Mutex::new(std::collections::HashMap::new())),
            import_history: false,
        })
    }

    pub fn host_link(&self) -> &HostLink {
        &self.host_link
    }

    /// The HTTP client, once a plain-http Tailscale address has evidence the
    /// request will travel over Tailscale. Checked per request, not per
    /// client: Tailscale can go down while the engine runs.
    async fn client(&self) -> Result<&reqwest::Client> {
        if let Some(url) = &self.tailscale_route_url {
            check_tailscale_route(url).await?;
        }
        Ok(&self.http)
    }

    pub async fn poll_runtime_admission(&self) -> Result<()> {
        let url = self.ingest_url.replace("/api/agents/ingest", "/api/health");
        let response = self
            .client()
            .await?
            .get(url)
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .context("Runtime Host health poll failed")?;
        if is_workspace_gone(response.status().as_u16(), response.headers()) {
            self.host_link.observe_workspace_gone();
        }
        if !response.status().is_success() {
            anyhow::bail!("Runtime Host health poll returned {}", response.status());
        }
        let value = response
            .json::<serde_json::Value>()
            .await
            .context("Runtime Host health response is invalid JSON")?;
        let runtime = value.get("runtime");
        self.host_link.observe_runtime_admission(
            runtime
                .and_then(|runtime| runtime.get("epoch"))
                .and_then(serde_json::Value::as_str),
            runtime
                .and_then(|runtime| runtime.get("admission"))
                .and_then(serde_json::Value::as_str),
        );
        Ok(())
    }
    /// A handle for shipping imported history: same connection and shared
    /// state, history header and retry lane.
    pub fn for_history_import(&self) -> Self {
        Self {
            import_history: true,
            ..self.clone()
        }
    }

    fn history_retry_lane(&self, lane: String) -> String {
        if self.import_history {
            format!("{lane}-history")
        } else {
            lane
        }
    }

    fn short_circuit_history_hold(&self, lane: &str) -> Option<StorageV2Backpressure> {
        if !self.import_history {
            return None;
        }
        let remaining = crate::import_history::hold_remaining()?;
        Some(StorageV2Backpressure {
            lane: lane.to_string(),
            retry_after: remaining,
            restart_code: None,
            import_budget_reached: true,
            reason: "import_budget_reached".to_string(),
        })
    }

    /// Wait out both the host-wide restart pause and this lane's cooldown.
    /// Both are re-read after every sleep, so a pause or a longer cooldown
    /// recorded by a concurrent request while this one waits still applies.
    /// How long `lane` is still asked to wait after a 429/503, if it is.
    /// The runtime-event outbox checks this instead of sleeping inside its
    /// pass: a pass asleep on a throttled observation held every later event
    /// behind it, a session's terminal included (engine-compat, 2026-12-07).
    pub fn lane_retry_remaining(&self, lane: &str) -> Option<Duration> {
        let now = Instant::now();
        self.lane_retry_after
            .lock()
            .get(lane)
            .map(|until| until.saturating_duration_since(now))
            .filter(|remaining| !remaining.is_zero())
    }

    async fn wait_for_retry_after(&self, lane: &str) {
        loop {
            if self.import_history && crate::import_history::hold_remaining().is_some() {
                return;
            }
            self.wait_for_host_retry_after().await;
            if self.import_history && crate::import_history::hold_remaining().is_some() {
                return;
            }
            let remaining = {
                let now = Instant::now();
                let mut windows = self.lane_retry_after.lock();
                // Prune every expired window, not only this lane's, so keys of
                // lanes that are never revisited cannot accumulate.
                windows.retain(|_, until| *until > now);
                windows
                    .get(lane)
                    .map(|until| until.saturating_duration_since(now))
            };
            match remaining {
                Some(remaining) if !remaining.is_zero() => {
                    tokio::time::sleep(remaining.min(MAX_LANE_RETRY_AFTER)).await;
                }
                _ => return,
            }
        }
    }

    async fn wait_for_host_retry_after(&self) {
        let mut host_link_changed = self.host_link.subscribe();
        loop {
            let window = *self.retry_after.lock();
            let Some(window) = window else {
                return;
            };
            if window.release_on_serving
                && self.host_link.serving_generation() > window.serving_generation
            {
                *self.retry_after.lock() = None;
                return;
            }
            let remaining = window.until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let mut current = self.retry_after.lock();
                if current.is_some_and(|current| current.until <= Instant::now()) {
                    *current = None;
                }
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(remaining) => {}
                changed = host_link_changed.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
    }

    fn record_retry_after(&self, retry_after: Option<Duration>) {
        let Some(retry_after) = retry_after else {
            return;
        };
        let window = RetryAfterWindow {
            until: Instant::now() + retry_after.min(MAX_HOST_RETRY_AFTER),
            release_on_serving: self.host_link.has_valid_claim(),
            serving_generation: self.host_link.serving_generation(),
        };
        let mut current = self.retry_after.lock();
        if current.is_none_or(|current| window.until > current.until) {
            *current = Some(window);
        }
    }

    /// Feed a non-2xx response to the host link and return its `Retry-After`.
    /// A host-wide K1 restart refusal pauses every request to this host; any
    /// other 429/503 `Retry-After` paces only the lane that received it, so it
    /// can never stall heartbeat liveness or unrelated writes.
    fn note_rejection(
        &self,
        lane: &str,
        status: u16,
        headers: &HeaderMap,
        body: &str,
    ) -> Option<Duration> {
        if is_workspace_gone(status, headers) {
            self.host_link.observe_workspace_gone();
        }
        let host_wide = self.host_link.observe_http_rejection(status, body);
        let retry_after = parse_retry_after_seconds(headers).map(Duration::from_secs_f64);
        let is_import_budget =
            self.import_history && is_import_budget_reached_response(status, headers, body);
        if is_import_budget {
            crate::import_history::hold_for(
                retry_after.unwrap_or(crate::import_history::MAX_BUDGET_HOLD),
            );
        }
        if host_wide {
            self.record_retry_after(retry_after);
        } else if !is_import_budget {
            if let (true, Some(delay)) = (matches!(status, 429 | 503), retry_after) {
                let until = Instant::now() + delay.min(MAX_LANE_RETRY_AFTER);
                let mut windows = self.lane_retry_after.lock();
                let entry = windows.entry(lane.to_string()).or_insert(until);
                if until > *entry {
                    *entry = until;
                }
            }
        }
        retry_after
    }

    /// POST a small JSON payload with an optional request-level timeout.
    pub async fn post_json_with_timeout(
        &self,
        path_suffix: &str,
        body: Vec<u8>,
        request_timeout: Option<Duration>,
    ) -> Result<()> {
        self.post_json_with_timeout_headers(path_suffix, body, request_timeout)
            .await
            .map(|_| ())
    }

    /// POST a small JSON payload and retain response headers from a successful request.
    pub async fn post_json_with_timeout_headers(
        &self,
        path_suffix: &str,
        body: Vec<u8>,
        request_timeout: Option<Duration>,
    ) -> Result<HeaderMap> {
        self.post_json_response(path_suffix, body, "identity", request_timeout)
            .await
            .map(|response| response.headers)
            .map_err(anyhow::Error::new)
    }

    /// Heartbeats use gzip only after this Runtime Host explicitly advertises it.
    pub async fn post_heartbeat_json(
        &self,
        body: Vec<u8>,
        request_timeout: Option<Duration>,
    ) -> std::result::Result<HeartbeatPostResponse, HeartbeatPostFailure> {
        let raw_bytes = body.len();
        let path = "/api/agents/heartbeat";
        if self.heartbeat_gzip_negotiated.load(Ordering::Relaxed)
            && !self.heartbeat_gzip_disabled.load(Ordering::Relaxed)
        {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
            if let Err(error) = encoder.write_all(&body) {
                return Err(HeartbeatPostFailure {
                    error: JsonPostError::Transport(format!("gzip encoding failed: {error}")),
                    raw_bytes,
                    wire_bytes: 0,
                });
            }
            let encoded = match encoder.finish() {
                Ok(encoded) => encoded,
                Err(error) => {
                    return Err(HeartbeatPostFailure {
                        error: JsonPostError::Transport(format!("gzip encoding failed: {error}")),
                        raw_bytes,
                        wire_bytes: 0,
                    });
                }
            };
            let compressed_bytes = encoded.len();
            match self
                .post_json_response(path, encoded, "gzip", request_timeout)
                .await
            {
                Ok(response) => {
                    return Ok(HeartbeatPostResponse {
                        headers: response.headers,
                        raw_bytes,
                        wire_bytes: response.wire_bytes,
                    });
                }
                Err(JsonPostError::Http {
                    status: 400 | 413 | 415,
                    ..
                }) => {
                    self.heartbeat_gzip_negotiated
                        .store(false, Ordering::Relaxed);
                    self.heartbeat_gzip_disabled.store(true, Ordering::Relaxed);
                    match self
                        .post_json_response(path, body, "identity", request_timeout)
                        .await
                    {
                        Ok(response) => {
                            return Ok(HeartbeatPostResponse {
                                headers: response.headers,
                                raw_bytes,
                                wire_bytes: compressed_bytes + response.wire_bytes,
                            });
                        }
                        Err(error) => {
                            return Err(HeartbeatPostFailure {
                                error,
                                raw_bytes,
                                wire_bytes: compressed_bytes + raw_bytes,
                            });
                        }
                    }
                }
                Err(error) => {
                    return Err(HeartbeatPostFailure {
                        error,
                        raw_bytes,
                        wire_bytes: compressed_bytes,
                    });
                }
            }
        }

        match self
            .post_json_response(path, body, "identity", request_timeout)
            .await
        {
            Ok(response) => Ok(HeartbeatPostResponse {
                headers: response.headers,
                raw_bytes,
                wire_bytes: response.wire_bytes,
            }),
            Err(error) => Err(HeartbeatPostFailure {
                error,
                raw_bytes,
                wire_bytes: raw_bytes,
            }),
        }
    }

    fn update_gzip_negotiation(&self, headers: &HeaderMap) {
        if self.heartbeat_gzip_disabled.load(Ordering::Relaxed) {
            return;
        }
        let advertised = headers
            .get(HEARTBEAT_ENCODING_HEADER)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(',')
                    .any(|encoding| encoding.trim().eq_ignore_ascii_case("gzip"))
            });
        self.heartbeat_gzip_negotiated
            .store(advertised, Ordering::Relaxed);
    }
    async fn post_json_response(
        &self,
        path_suffix: &str,
        body: Vec<u8>,
        content_encoding: &'static str,
        request_timeout: Option<Duration>,
    ) -> std::result::Result<JsonPostResponse, JsonPostError> {
        self.post_json_response_for_lane(
            path_suffix,
            path_suffix,
            body,
            content_encoding,
            request_timeout,
        )
        .await
    }

    async fn post_json_response_for_lane(
        &self,
        path_suffix: &str,
        retry_lane: &str,
        body: Vec<u8>,
        content_encoding: &'static str,
        request_timeout: Option<Duration>,
    ) -> std::result::Result<JsonPostResponse, JsonPostError> {
        self.wait_for_retry_after(retry_lane).await;
        let url = self.ingest_url.replace("/api/agents/ingest", path_suffix);
        let wire_bytes = body.len();
        let mut request = self
            .client()
            .await
            .map_err(|error| JsonPostError::Transport(format!("{error:#}")))?
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_ENCODING, content_encoding)
            .body(body);
        if let Some(request_timeout) = request_timeout {
            request = request.timeout(request_timeout);
        }
        request = crate::request_id::tag(request, &url);
        let response = request.send().await.map_err(|error| {
            JsonPostError::Transport(describe_transport_error(&error, request_timeout))
        })?;
        let status = response.status();
        let headers = response.headers().clone();
        let runtime_epoch = headers
            .get("X-Longhouse-Runtime-Epoch")
            .and_then(|value| value.to_str().ok());
        self.host_link.note_runtime_epoch(runtime_epoch);
        if path_suffix == "/api/agents/heartbeat" {
            self.update_gzip_negotiation(&headers);
            self.host_link.observe_fresh_horizon(
                headers
                    .get(MACHINE_FRESH_HORIZON_HEADER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<u64>().ok()),
            );
        }
        if status.is_success() {
            self.host_link.observe_serving_evidence(runtime_epoch);
            return Ok(JsonPostResponse {
                headers,
                wire_bytes,
                response,
            });
        }
        let body = response.text().await.unwrap_or_default();
        let retry_after = self.note_rejection(retry_lane, status.as_u16(), &headers, &body);
        Err(JsonPostError::Http {
            status: status.as_u16(),
            body,
            retry_after,
        })
    }

    /// POST JSON while preserving whether a failure came from HTTP or the
    /// transport. Runtime-event outbox callers use 4xx as a dead-letter
    /// decision and keep 5xx/transport failures queued for retry.
    pub async fn post_json_with_timeout_classified(
        &self,
        path_suffix: &str,
        retry_lane: &str,
        body: Vec<u8>,
        request_timeout: Option<Duration>,
    ) -> std::result::Result<(), JsonPostError> {
        self.post_json_classified(path_suffix, retry_lane, body, "identity", request_timeout)
            .await
    }

    /// Whether the next runtime-event batch goes out zstd-encoded.
    pub fn encodes_runtime_batches(&self) -> bool {
        let refused_at = self.runtime_batch_zstd_refused_at.load(Ordering::Relaxed);
        self.runtime_batch_zstd
            && (refused_at == 0
                || runtime_clock_ms().saturating_sub(refused_at)
                    >= RUNTIME_BATCH_ZSTD_RETRY.as_millis() as u64)
    }

    /// POST a runtime-event batch, zstd-encoded when this client encodes them.
    ///
    /// The wire, not the Runtime Host, bounds a flooded outbox's drain: on
    /// 2026-10-05 cinder's uplink to HEL1 carried ~3 MB/s while a local
    /// Runtime Host ingested 60+ MB/s, and runtime events are JSON that
    /// restates its keys, ids and growing preview text event after event.
    ///
    /// A host older than the encoding cannot read the body and refuses it with
    /// a 4xx. That refusal is the client's, not the events': encoding stops
    /// (see `RUNTIME_BATCH_ZSTD_RETRY`), and the batch goes again plain if it
    /// is within `plain_limit`. A larger one is reported as not delivered, to
    /// be rebuilt within the plain limit: resending 6 MiB plain could miss the
    /// host's request timeout on a slow uplink every time. Only a refusal of a
    /// plain body is returned as a refusal, so an encoding mismatch never
    /// reaches rejection isolation or dead-letter.
    pub async fn post_runtime_event_batch(
        &self,
        path_suffix: &str,
        retry_lane: &str,
        body: Vec<u8>,
        plain_limit: usize,
        request_timeout: Option<Duration>,
    ) -> std::result::Result<(), JsonPostError> {
        if !self.encodes_runtime_batches() {
            // Built while encoding was on, and another session's refusal has
            // switched it off since: too big to send plain as is.
            if body.len() > plain_limit {
                return Err(JsonPostError::Transport(
                    "batch sized for zstd; its events go again in plain requests".into(),
                ));
            }
            return self
                .post_json_classified(path_suffix, retry_lane, body, "identity", request_timeout)
                .await;
        }
        let encoded = zstd::stream::encode_all(body.as_slice(), RUNTIME_BATCH_ZSTD_LEVEL)
            .map_err(|error| JsonPostError::Transport(format!("zstd encoding failed: {error}")))?;
        match self
            .post_json_classified(path_suffix, retry_lane, encoded, "zstd", request_timeout)
            .await
        {
            Err(refusal) if refusal.permanent_status_code().is_some() => {
                self.runtime_batch_zstd_refused_at
                    .store(runtime_clock_ms().max(1), Ordering::Relaxed);
                tracing::warn!(
                    refusal = %refusal,
                    retry_after_secs = RUNTIME_BATCH_ZSTD_RETRY.as_secs(),
                    "Runtime Host refused a zstd runtime batch; sending plain"
                );
                if body.len() > plain_limit {
                    return Err(JsonPostError::Transport(
                        "zstd batch refused; its events go again in plain requests".into(),
                    ));
                }
                self.post_json_classified(
                    path_suffix,
                    retry_lane,
                    body,
                    "identity",
                    request_timeout,
                )
                .await
            }
            result => result,
        }
    }

    async fn post_json_classified(
        &self,
        path_suffix: &str,
        retry_lane: &str,
        body: Vec<u8>,
        content_encoding: &'static str,
        request_timeout: Option<Duration>,
    ) -> std::result::Result<(), JsonPostError> {
        self.post_json_response_for_lane(
            path_suffix,
            retry_lane,
            body,
            content_encoding,
            request_timeout,
        )
        .await
        .map(|_| ())
    }

    /// Send journaled events. A `batch` is encoded when that saves round trips;
    /// one event goes plain, in the form every host reads.
    pub(crate) async fn post_journal(
        &self,
        body: Vec<u8>,
        batch: bool,
        timeout: Duration,
    ) -> std::result::Result<JournalReply, JsonPostError> {
        let (body, encoding) =
            if batch && body.len() > JOURNAL_PLAIN_BYTES && self.encodes_runtime_batches() {
                let encoded = zstd::stream::encode_all(body.as_slice(), RUNTIME_BATCH_ZSTD_LEVEL)
                    .map_err(|error| {
                    JsonPostError::Transport(format!("zstd encoding failed: {error}"))
                })?;
                (encoded, "zstd")
            } else {
                (body, "identity")
            };
        let reply = self
            .post_json_response_for_lane(
                "/api/agents/runtime/events/batch",
                "runtime-lifecycle",
                body,
                encoding,
                Some(timeout),
            )
            .await?;
        let headers = reply.headers;
        let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        let mut body: serde_json::Value = reply.response.json().await.map_err(|error| {
            JsonPostError::Transport(describe_transport_error(&error, Some(timeout)))
        })?;
        let journal = body["journal"].take();
        self.journal_batches
            .store(!journal.is_null(), Ordering::Relaxed);
        if !journal.is_null() {
            return Ok(JournalReply::Receipts {
                id: journal["id"].as_str().unwrap_or_default().to_owned(),
                receipts: serde_json::from_value(journal["receipts"].clone()).unwrap_or_default(),
            });
        }
        // A host from before batches answers its one event in a header.
        if let Some(receipt) = header("x-longhouse-journal-receipt") {
            let mut parts = receipt.splitn(3, ':');
            let one = (|| {
                let id = parts.next()?.to_string();
                let seq = parts.next()?.parse().ok()?;
                Some((id, vec![(seq, parts.next()?.to_string())]))
            })();
            let (id, receipts) = one.unwrap_or_default();
            return Ok(JournalReply::Receipts { id, receipts });
        }
        match header("x-catalog-commit-seq").and_then(|v| v.parse::<u64>().ok()) {
            Some(commit) => Ok(JournalReply::LegacyCommit(commit)),
            None => Ok(JournalReply::Receipts {
                id: String::new(),
                receipts: Vec::new(),
            }),
        }
    }

    pub(crate) fn sends_journal_batches(&self) -> bool {
        self.journal_batches.load(Ordering::Relaxed)
    }

    /// POST JSON and decode a JSON response with an optional request timeout.
    pub async fn post_json_decode_with_timeout<T: DeserializeOwned>(
        &self,
        path_suffix: &str,
        body: Vec<u8>,
        request_timeout: Option<Duration>,
    ) -> Result<T> {
        if let Some(hold) = self.short_circuit_history_hold("repair") {
            return Err(hold.into());
        }
        self.wait_for_retry_after(path_suffix).await;
        let url = self.ingest_url.replace("/api/agents/ingest", path_suffix);
        let mut request = self
            .client()
            .await?
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::CONTENT_ENCODING, "identity")
            .body(body);
        if let Some(request_timeout) = request_timeout {
            request = request.timeout(request_timeout);
        }
        request = crate::request_id::tag(request, &url);
        let response = request.send().await.context("POST failed")?;
        let status = response.status();
        let headers = response.headers().clone();
        let runtime_epoch = headers
            .get("X-Longhouse-Runtime-Epoch")
            .and_then(|value| value.to_str().ok());
        self.host_link.note_runtime_epoch(runtime_epoch);
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            self.note_rejection(path_suffix, status.as_u16(), &headers, &body);
            anyhow::bail!("POST returned {status}: {body}");
        }
        self.host_link.observe_serving_evidence(runtime_epoch);
        response
            .json::<T>()
            .await
            .context("POST returned invalid JSON")
    }

    /// PUT raw bytes to a machine-authenticated route.
    pub async fn put_bytes_with_timeout(
        &self,
        path_suffix: &str,
        content_type: &str,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        request_timeout: Option<Duration>,
    ) -> Result<()> {
        // Media objects have per-object URLs; pace them by route and storage
        // lane, so a refusal slows every same-lane upload and only those.
        let storage_lane = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(STORAGE_V2_LANE_HEADER))
            .map(|(_, value)| value.clone())
            .unwrap_or_else(|| "default".to_string());
        if let Some(hold) = self.short_circuit_history_hold(&storage_lane) {
            return Err(hold.into());
        }
        let retry_lane = self.history_retry_lane(format!("media-put#{storage_lane}"));
        self.wait_for_retry_after(&retry_lane).await;
        let url = self.ingest_url.replace("/api/agents/ingest", path_suffix);
        let mut request = self
            .client()
            .await?
            .put(&url)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .header(reqwest::header::CONTENT_ENCODING, "identity")
            .body(body);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if self.import_history {
            request = request.header(
                crate::import_history::IMPORT_HEADER,
                crate::import_history::IMPORT_HEADER_VALUE,
            );
        }
        if let Some(request_timeout) = request_timeout {
            request = request.timeout(request_timeout);
        }
        request = crate::request_id::tag(request, &url);
        let response = request.send().await.context("PUT failed")?;
        let status = response.status();
        let response_headers = response.headers().clone();
        let runtime_epoch = response_headers
            .get("X-Longhouse-Runtime-Epoch")
            .and_then(|value| value.to_str().ok());
        self.host_link.note_runtime_epoch(runtime_epoch);
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            self.note_rejection(&retry_lane, status.as_u16(), &response_headers, &body);
            if let Some(backpressure) = parse_storage_v2_backpressure(
                status.as_u16(),
                &response_headers,
                &body,
                &storage_lane,
            ) {
                return Err(backpressure.into());
            }
            anyhow::bail!("PUT returned {status}: {body}");
        }
        self.host_link.observe_serving_evidence(runtime_epoch);
        Ok(())
    }

    /// Negotiate storage-v2 once at process startup. Only a literal 404 means
    /// an older Runtime Host; auth, transport, and server failures are errors.
    pub async fn storage_v2_capabilities(
        &self,
        machine_id: &str,
        request_timeout: Option<Duration>,
    ) -> Result<Option<StorageV2Capabilities>> {
        let url = self
            .ingest_url
            .replace("/api/agents/ingest", STORAGE_V2_CAPABILITIES_PATH);
        let mut request = self
            .client()
            .await?
            .get(&url)
            .header("X-Longhouse-Machine-Id", machine_id);
        if let Some(request_timeout) = request_timeout {
            request = request.timeout(request_timeout);
        }
        request = crate::request_id::tag(request, &url);
        let response = request
            .send()
            .await
            .context("storage-v2 capability request failed")?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = response
            .error_for_status()
            .context("storage-v2 capability request returned non-2xx")?;
        let capabilities = response
            .json::<StorageV2Capabilities>()
            .await
            .context("storage-v2 capability response is invalid")?;
        capabilities.validate(machine_id)?;
        Ok(Some(capabilities))
    }

    /// Negotiate storage-v2 with the bounded retry every startup path needs.
    ///
    /// One slow answer is not a refusal. The daemon already retried here; the
    /// one-shot `ship` path did not, so a single loaded-host timeout failed the
    /// whole run while a long-lived engine on the same host recovered. The
    /// per-attempt timeout stays short on purpose: this survives a deploy or a
    /// blip, not a host that is genuinely gone.
    pub async fn negotiate_storage_v2_at_startup(
        &self,
        machine_id: &str,
    ) -> Result<Option<StorageV2Capabilities>> {
        let mut last_error = None;
        for attempt in 1..=STARTUP_NEGOTIATION_ATTEMPTS {
            match self
                .storage_v2_capabilities(machine_id, Some(STARTUP_NEGOTIATION_TIMEOUT))
                .await
            {
                Ok(negotiated) => {
                    // A host that answered and does not offer storage-v2 is a
                    // refusal, not a blip: retrying cannot change its mind.
                    if attempt > 1 && negotiated.is_some() {
                        tracing::info!(attempt, "Runtime Host answered after a startup retry");
                    }
                    return Ok(negotiated);
                }
                // The host answered and named another device: deterministic,
                // so waiting out the retry window only delays the real fix.
                Err(error) if error.is::<MachineIdentityMismatch>() => return Err(error),
                Err(error) => {
                    tracing::warn!(
                        attempt,
                        attempts = STARTUP_NEGOTIATION_ATTEMPTS,
                        error = %error,
                        "Runtime Host capability negotiation failed"
                    );
                    last_error = Some(error);
                    if attempt < STARTUP_NEGOTIATION_ATTEMPTS {
                        tokio::time::sleep(STARTUP_NEGOTIATION_BACKOFF).await;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("capability negotiation never ran")))
    }

    #[allow(dead_code)] // Kept as the typed convenience boundary for callers/tests.
    pub async fn ship_storage_v2_envelope(
        &self,
        ingest_path: &str,
        lane: &str,
        envelope: &StorageV2Envelope,
        request_timeout: Option<Duration>,
    ) -> Result<StorageV2Receipt> {
        let body = serde_json::to_vec(envelope).context("serializing storage-v2 envelope")?;
        self.ship_storage_v2_body(
            ingest_path,
            lane,
            body,
            StorageV2BodyEncoding::Identity,
            &envelope.expected_envelope_id,
            request_timeout,
        )
        .await
    }

    /// Ship a previously persisted storage-v2 request body without
    /// reserializing it. Ambiguous outcomes must retry these exact bytes.
    pub async fn ship_storage_v2_body(
        &self,
        ingest_path: &str,
        lane: &str,
        body: Vec<u8>,
        encoding: StorageV2BodyEncoding,
        expected_envelope_id: &str,
        request_timeout: Option<Duration>,
    ) -> Result<StorageV2Receipt> {
        if lane != "live" && lane != "repair" {
            anyhow::bail!("storage-v2 lane must be live or repair");
        }
        if let Some(hold) = self.short_circuit_history_hold(lane) {
            return Err(hold.into());
        }
        let retry_lane = self.history_retry_lane(format!("{ingest_path}#{lane}"));
        // The ship trace includes this wait in engine_prepare. Distinguish
        // host-directed cooldowns from slow local writes in the same job.
        let waiting = Instant::now();
        self.wait_for_retry_after(&retry_lane).await;
        let retry_wait_ms = waiting.elapsed().as_millis() as u64;
        if lane == "live" && retry_wait_ms >= 250 {
            tracing::info!(
                retry_wait_ms,
                "Live transcript waited for host retry window"
            );
        }
        let url = self.ingest_url.replace("/api/agents/ingest", ingest_path);
        let mut request = self
            .client()
            .await?
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::CONTENT_ENCODING, encoding.header_value())
            .header(STORAGE_V2_LANE_HEADER, lane)
            .body(body);
        if self.import_history {
            request = request.header(
                crate::import_history::IMPORT_HEADER,
                crate::import_history::IMPORT_HEADER_VALUE,
            );
        }
        if let Some(request_timeout) = request_timeout {
            request = request.timeout(request_timeout);
        }
        request = crate::request_id::tag(request, &url);
        // Live envelopes carry the job's timing (crate::ship_trace).
        let traced = lane == "live";
        if traced {
            let sent_at_ms = chrono::Utc::now().timestamp_millis();
            if let Some(value) = crate::ship_trace::header_value(sent_at_ms) {
                request = request.header(crate::ship_trace::SHIP_TRACE_HEADER, value);
            }
        }
        let sent = std::time::Instant::now();
        let response = request
            .send()
            .await
            .context("storage-v2 envelope POST failed")?;
        let status = response.status();
        let headers = response.headers().clone();
        if traced && status.is_success() {
            crate::ship_trace::record_round_trip(
                sent.elapsed(),
                headers
                    .get(crate::ship_trace::SERVER_MS_HEADER)
                    .and_then(|value| value.to_str().ok()),
            );
        }
        let runtime_epoch = headers
            .get("X-Longhouse-Runtime-Epoch")
            .and_then(|value| value.to_str().ok());
        self.host_link.note_runtime_epoch(runtime_epoch);
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            self.note_rejection(&retry_lane, status.as_u16(), &headers, &body);
            if let Some(backpressure) =
                parse_storage_v2_backpressure(status.as_u16(), &headers, &body, lane)
            {
                return Err(backpressure.into());
            }
            if let Some(conflict) = parse_storage_v2_conflict(status.as_u16(), &body) {
                return Err(conflict.into());
            }
            if let Some(rejected) = parse_storage_v2_envelope_rejected(status.as_u16(), &body) {
                return Err(rejected.into());
            }
            if let Some(deleted) = parse_storage_v2_session_deleted(status.as_u16(), &body) {
                return Err(deleted.into());
            }
            return Err(StorageV2HttpError {
                status: status.as_u16(),
                status_text: status.to_string(),
                body,
            }
            .into());
        }
        self.host_link.observe_serving_evidence(runtime_epoch);
        let receipt = response
            .json::<StorageV2Receipt>()
            .await
            .context("storage-v2 envelope receipt is invalid JSON")?;
        receipt.validate(expected_envelope_id)?;
        Ok(receipt)
    }

    pub async fn storage_v2_source_manifest(
        &self,
        source_epoch: &str,
        after_position: u64,
        request_timeout: Option<Duration>,
    ) -> Result<StorageV2SourceManifest> {
        let path = format!(
            "{STORAGE_V2_SOURCE_EPOCHS_PATH}/{source_epoch}/manifest?after_position={after_position}&limit=1000"
        );
        let url = self.ingest_url.replace("/api/agents/ingest", &path);
        let mut request = self.client().await?.get(&url);
        if let Some(request_timeout) = request_timeout {
            request = request.timeout(request_timeout);
        }
        request = crate::request_id::tag(request, &url);
        let response = request
            .send()
            .await
            .context("storage-v2 manifest request failed")?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            if status == reqwest::StatusCode::NOT_FOUND {
                if let Ok(parsed) = serde_json::from_str::<StorageV2ErrorResponse>(&body) {
                    if parsed.detail.code == "source_epoch_not_found" {
                        return Err(StorageV2SourceNotFound {
                            source_epoch: source_epoch.to_string(),
                            response_body: body,
                        }
                        .into());
                    }
                }
            }
            anyhow::bail!("storage-v2 manifest returned {status}: {body}");
        }
        response
            .json::<StorageV2SourceManifest>()
            .await
            .context("storage-v2 manifest response is invalid JSON")
    }

    /// Ask the host what it already holds for these sources (one read-only call).
    pub async fn storage_v2_source_resume(
        &self,
        resume_path: &str,
        sources: &[StorageV2ResumeQuery],
        request_timeout: Option<Duration>,
    ) -> Result<StorageV2SourceResume> {
        let url = self.ingest_url.replace("/api/agents/ingest", resume_path);
        let mut request = self
            .client()
            .await?
            .post(&url)
            .json(&serde_json::json!({ "sources": sources }));
        if let Some(request_timeout) = request_timeout {
            request = request.timeout(request_timeout);
        }
        request = crate::request_id::tag(request, &url);
        let response = request
            .send()
            .await
            .context("storage-v2 source resume request failed")?;
        let status = response.status();
        let headers = response.headers().clone();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            if let Some(backpressure) =
                parse_storage_v2_backpressure(status.as_u16(), &headers, &body, "repair")
            {
                return Err(backpressure.into());
            }
            anyhow::bail!("storage-v2 source resume returned {status}: {body}");
        }
        response
            .json::<StorageV2SourceResume>()
            .await
            .context("storage-v2 source resume response is invalid JSON")
    }
}

/// The edge's answer for a workspace that no longer exists: 404 with the
/// route marker `no-route`. A tenant that is merely restarting is routed, so it
/// answers 502/503 (or its own typed refusal), never this pair.
pub fn is_workspace_gone(status: u16, headers: &HeaderMap) -> bool {
    status == 404
        && headers
            .get("x-longhouse-route")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("no-route"))
}

/// Classify an envelope the host refused as invalid. The refusal is the host's
/// verdict at one moment, not proof the envelope is wrong; see `reconcile`.
fn parse_storage_v2_envelope_rejected(
    status: u16,
    body: &str,
) -> Option<StorageV2EnvelopeRejected> {
    if !matches!(status, 400 | 422) {
        return None;
    }
    let parsed = serde_json::from_str::<StorageV2ErrorResponse>(body).ok()?;
    Some(StorageV2EnvelopeRejected {
        code: parsed.detail.code,
        message: parsed.detail.message,
        response_body: body.to_string(),
    })
}

fn parse_storage_v2_session_deleted(status: u16, body: &str) -> Option<StorageV2SessionDeleted> {
    if status != reqwest::StatusCode::GONE.as_u16() {
        return None;
    }
    let parsed = serde_json::from_str::<StorageV2ErrorResponse>(body).ok()?;
    if parsed.detail.code != "session_deleted" {
        return None;
    }
    Some(StorageV2SessionDeleted {
        message: parsed.detail.message,
        response_body: body.to_string(),
    })
}

fn parse_storage_v2_conflict(status: u16, body: &str) -> Option<StorageV2Conflict> {
    if status != reqwest::StatusCode::CONFLICT.as_u16() {
        return None;
    }
    let parsed = serde_json::from_str::<StorageV2ErrorResponse>(body).ok()?;
    if parsed.detail.code != "source_epoch_conflict" {
        return None;
    }
    Some(StorageV2Conflict {
        code: parsed.detail.code,
        message: parsed.detail.message,
        details: parsed.detail.details,
        response_body: body.to_string(),
    })
}

fn is_import_budget_reached_response(status_code: u16, headers: &HeaderMap, body: &str) -> bool {
    status_code == 503
        && (parse_header_string(headers, "X-Longhouse-Storage-Admission-State")
            .is_some_and(|state| state == crate::import_history::BUDGET_REACHED_CODE)
            || body.contains(crate::import_history::BUDGET_REACHED_CODE))
}

pub(crate) fn parse_storage_v2_backpressure(
    status_code: u16,
    headers: &reqwest::header::HeaderMap,
    body: &str,
    lane: &str,
) -> Option<StorageV2Backpressure> {
    if is_import_budget_reached_response(status_code, headers, body) {
        return Some(StorageV2Backpressure {
            lane: lane.to_string(),
            retry_after: parse_retry_after_seconds(headers)
                .map(Duration::from_secs_f64)
                .unwrap_or(crate::import_history::MAX_BUDGET_HOLD)
                .min(crate::import_history::MAX_BUDGET_HOLD),
            restart_code: None,
            import_budget_reached: true,
            reason: "import_budget_reached".to_string(),
        });
    }
    let typed_runtime_unavailable = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("code")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .filter(|code| code == "runtime_restarting" || code == "runtime_unreachable");
    let typed_busy = parse_header_string(headers, STORAGE_BACKPRESSURE_HEADER)
        .is_some_and(|kind| kind == "storage_lane_busy");
    // A catalogd deadline expiry reaches the shipper as `catalog_unavailable`.
    // A busy catalog read/write lane reaches the storage route as a 503
    // `resource_exhausted` response. Both are transient: storage-v2 manifests
    // are keyed by envelope and content hash, so an exact replay returns the
    // durable receipt instead of writing twice.
    let catalog_error = serde_json::from_str::<StorageV2ErrorResponse>(body).ok();
    let catalog_backpressure = catalog_error.as_ref().is_some_and(|response| {
        response.detail.code == "catalog_unavailable"
            // The render worker failed or timed out; its message tells the
            // caller to retry the same envelope.
            || response.detail.code == "storage_worker_unavailable"
            || (response.detail.code == "resource_exhausted"
                && response.detail.message.contains("catalog"))
    });
    if status_code == 429 {
        return Some(StorageV2Backpressure {
            lane: lane.to_string(),
            retry_after: parse_retry_after_seconds(headers)
                .map(Duration::from_secs_f64)
                .unwrap_or(Duration::from_secs(5)),
            restart_code: None,
            import_budget_reached: false,
            reason: "rate_limited".to_string(),
        });
    }
    if status_code != 503
        || (!typed_busy
            && !body.contains("storage_lane_busy")
            && !catalog_backpressure
            && typed_runtime_unavailable.is_none())
    {
        return None;
    }
    let reason = if let Some(code) = &typed_runtime_unavailable {
        code.clone()
    } else if typed_busy || body.contains("storage_lane_busy") {
        "storage_lane_busy".to_string()
    } else {
        catalog_error
            .map(|response| response.detail.code)
            .unwrap_or_else(|| "unknown".to_string())
    };
    Some(StorageV2Backpressure {
        lane: lane.to_string(),
        retry_after: parse_retry_after_seconds(headers)
            .map(Duration::from_secs_f64)
            .unwrap_or(Duration::from_secs(5)),
        restart_code: typed_runtime_unavailable,
        import_budget_reached: false,
        reason,
    })
}

fn parse_header_string(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_retry_after_seconds(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    headers
        .get("Retry-After")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
}

/// A request to a plain-http Tailscale address that was not sent because
/// Tailscale does not look connected
/// (`plaintext_http::tailscale_route_problem`). The daemon treats it like an
/// unreachable host: offline, retried on the usual backoff.
#[derive(Debug, Clone)]
pub struct TailscaleRouteUnavailable(pub String);

impl std::fmt::Display for TailscaleRouteUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for TailscaleRouteUnavailable {}

/// Check, off the async workers (it may resolve a name), that plain http to
/// the Tailscale address `url` will travel over Tailscale. Every client that
/// keeps sending the device token to one address calls this before each
/// connection or request.
pub async fn check_tailscale_route(url: &str) -> Result<()> {
    if !crate::plaintext_http::needs_tailscale_route(url) {
        return Ok(());
    }
    let url = url.to_string();
    let problem = tokio::task::spawn_blocking(move || {
        crate::plaintext_http::tailscale_route_problem(&url, &crate::plaintext_http::SystemNetwork)
    })
    .await
    .context("Tailscale route check task failed")?;
    match problem {
        Some(problem) => Err(anyhow::Error::new(TailscaleRouteUnavailable(problem))),
        None => Ok(()),
    }
}

/// Whether an anyhow error chain bottoms out in a transport failure.
///
/// Storage-v2 uses anyhow contexts around reqwest, so checking only the outer
/// error silently bypasses the daemon's shared offline circuit during DNS and
/// connection outages.
pub fn is_connect_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|source| source.is_connect() || source.is_timeout())
            || cause.is::<TailscaleRouteUnavailable>()
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reqwest::header::{HeaderMap, HeaderValue};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::{
        is_connect_error, parse_storage_v2_backpressure, parse_storage_v2_conflict, ShipperClient,
    };

    async fn spawn_heartbeat_server(
        statuses: Vec<u16>,
    ) -> (String, tokio::task::JoinHandle<Vec<(String, usize)>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::with_capacity(statuses.len());
            for status in statuses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0_u8; 8192];
                let header_end = loop {
                    let read = stream.read(&mut chunk).await.unwrap();
                    assert!(read > 0, "client closed before sending HTTP headers");
                    bytes.extend_from_slice(&chunk[..read]);
                    if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                        break index;
                    }
                };
                let headers = String::from_utf8_lossy(&bytes[..header_end]).to_ascii_lowercase();
                let content_length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.trim() == "content-length")
                    .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                    .unwrap_or_default();
                assert!(
                    headers.lines().any(|line| line
                        .strip_prefix("x-longhouse-request-id: ")
                        .is_some_and(|id| id.len() == 36)),
                    "every shipped request carries a minted request id: {headers}"
                );
                let body_start = header_end + 4;
                let mut remaining =
                    content_length.saturating_sub(bytes.len().saturating_sub(body_start));
                while remaining > 0 {
                    let chunk_len = remaining.min(chunk.len());
                    let read = stream.read(&mut chunk[..chunk_len]).await.unwrap();
                    assert!(read > 0, "client closed before sending the HTTP body");
                    remaining -= read;
                }
                let encoding = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.trim() == "content-encoding")
                    .map(|(_, value)| value.trim().to_string())
                    .unwrap_or_default();
                requests.push((encoding, content_length));

                let reason = match status {
                    204 => "No Content",
                    400 => "Bad Request",
                    413 => "Payload Too Large",
                    415 => "Unsupported Media Type",
                    _ => "Test Response",
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\n\
                     Content-Length: 0\r\n\
                     X-Longhouse-Request-Encodings: gzip\r\n\
                     X-Longhouse-Machine-Fresh-Horizon: 120\r\n\
                     Connection: close\r\n\r\n"
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            requests
        });
        (format!("http://{address}"), server)
    }

    fn heartbeat_client(api_url: String) -> ShipperClient {
        let config = crate::config::ShipperConfig {
            api_url,
            ..Default::default()
        };
        ShipperClient::with_compression(&config, crate::pipeline::compressor::CompressionAlgo::Gzip)
            .unwrap()
    }

    #[tokio::test]
    async fn heartbeat_timeout_names_the_timeout_and_its_limit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // Accept and hold the connection without ever answering.
        let holder = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(socket);
        });
        let client = heartbeat_client(format!("http://{address}"));
        let error = client
            .post_heartbeat_json(b"{}".to_vec(), Some(Duration::from_millis(300)))
            .await
            .unwrap_err()
            .to_string();
        holder.abort();
        assert_eq!(
            error,
            format!(
                "POST failed: timed out: no response within 300ms ({}/api/agents/heartbeat)",
                address.ip()
            )
        );
        assert!(crate::host_link::restart_shaped_failure(&error));
    }

    #[tokio::test]
    async fn heartbeat_refused_connection_names_the_refusal() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let client = heartbeat_client(format!("http://{address}"));
        let error = client
            .post_heartbeat_json(b"{}".to_vec(), Some(Duration::from_secs(3)))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("POST failed: could not connect: "),
            "{error}"
        );
        assert!(error.to_ascii_lowercase().contains("refused"), "{error}");
        assert!(!error.contains("error sending request"), "{error}");
        assert!(crate::host_link::restart_shaped_failure(&error));
    }

    #[tokio::test]
    async fn heartbeat_negotiates_gzip_then_disables_it_after_413_and_retries_identity() {
        let (api_url, server) = spawn_heartbeat_server(vec![204, 413, 204, 204]).await;
        let client = heartbeat_client(api_url);
        client
            .post_heartbeat_json(b"{}".to_vec(), None)
            .await
            .unwrap();

        const DECODED_LIMIT_EXCEEDED_BYTES: usize = 9 * 1024 * 1024;
        let mut oversized = Vec::with_capacity(DECODED_LIMIT_EXCEEDED_BYTES + 2);
        oversized.push(b'"');
        oversized.resize(DECODED_LIMIT_EXCEEDED_BYTES + 1, b' ');
        oversized.push(b'"');
        let raw_bytes = oversized.len();
        let fallback = client
            .post_heartbeat_json(oversized, Some(Duration::from_secs(10)))
            .await
            .unwrap();
        assert_eq!(fallback.raw_bytes, raw_bytes);
        assert!(fallback.wire_bytes > raw_bytes);
        assert!(client
            .heartbeat_gzip_disabled
            .load(std::sync::atomic::Ordering::Relaxed));

        client
            .post_heartbeat_json(b"{}".to_vec(), None)
            .await
            .unwrap();
        let requests = server.await.unwrap();
        assert_eq!(
            requests
                .iter()
                .map(|(encoding, _)| encoding.as_str())
                .collect::<Vec<_>>(),
            ["identity", "gzip", "identity", "identity"]
        );
        assert_eq!(requests[2].1, raw_bytes);
        assert_eq!(requests[3].1, 2);
    }

    #[tokio::test]
    async fn heartbeat_retries_400_and_415_gzip_refusals_as_identity_and_disables_gzip() {
        for refusal in [400, 415] {
            let (api_url, server) = spawn_heartbeat_server(vec![204, refusal, 204, 204]).await;
            let client = heartbeat_client(api_url);
            client
                .post_heartbeat_json(b"{}".to_vec(), None)
                .await
                .unwrap();
            client
                .post_heartbeat_json(b"{\"refresh\":true}".to_vec(), None)
                .await
                .unwrap();
            client
                .post_heartbeat_json(b"{}".to_vec(), None)
                .await
                .unwrap();
            assert!(client
                .heartbeat_gzip_disabled
                .load(std::sync::atomic::Ordering::Relaxed));

            let requests = server.await.unwrap();
            assert_eq!(
                requests
                    .iter()
                    .map(|(encoding, _)| encoding.as_str())
                    .collect::<Vec<_>>(),
                ["identity", "gzip", "identity", "identity"]
            );
        }
    }
    #[test]
    fn only_a_404_with_the_no_route_marker_means_the_workspace_is_gone() {
        let mut gone = HeaderMap::new();
        gone.insert("x-longhouse-route", HeaderValue::from_static("no-route"));
        assert!(super::is_workspace_gone(404, &gone));
        assert!(!super::is_workspace_gone(503, &gone));
        assert!(!super::is_workspace_gone(404, &HeaderMap::new()));
        let mut routed = HeaderMap::new();
        routed.insert("x-longhouse-route", HeaderValue::from_static("tenant"));
        assert!(!super::is_workspace_gone(404, &routed));
    }

    #[test]
    fn a_refused_tailscale_route_reads_as_offline() {
        let refused = anyhow::Error::new(super::TailscaleRouteUnavailable(
            "Tailscale does not look connected".to_string(),
        ))
        .context("storage-v2 envelope POST failed");
        assert!(is_connect_error(&refused));
    }

    #[tokio::test]
    async fn only_a_plain_http_tailscale_address_checks_the_route_per_request() {
        for (url, checked) in [
            ("http://100.64.0.1:8080", true),
            ("http://box.tail1234.ts.net:8080", true),
            ("https://100.64.0.1:8080", false),
            ("https://demo.longhouse.ai", false),
            ("http://127.0.0.1:8080", false),
            ("http://192.168.1.20:8080", false),
        ] {
            let client = heartbeat_client(url.to_string());
            assert_eq!(client.tailscale_route_url.is_some(), checked, "{url}");
            if !checked {
                // Never blocks on a lookup or reads interfaces.
                assert!(super::check_tailscale_route(url).await.is_ok(), "{url}");
            }
        }
    }

    #[tokio::test]
    async fn context_wrapped_storage_transport_error_reaches_offline_classifier() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);

        let source = reqwest::Client::builder()
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap()
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap_err();
        let error = anyhow::Error::new(source).context("storage-v2 envelope POST failed");

        assert!(is_connect_error(&error));
        assert!(!is_connect_error(&anyhow::anyhow!("HTTP 409 conflict")));
    }

    /// The negotiated encoding is what goes on the wire.
    #[tokio::test]
    async fn storage_v2_envelope_post_declares_the_negotiated_encoding() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut buffer).await.unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            socket
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8_lossy(&request).to_ascii_lowercase()
        });

        let config = crate::config::ShipperConfig {
            api_url: format!("http://{address}"),
            ..Default::default()
        };
        let client = super::ShipperClient::with_compression(
            &config,
            crate::pipeline::compressor::CompressionAlgo::Gzip,
        )
        .unwrap();
        let _ = client
            .ship_storage_v2_body(
                crate::storage_v2_wire::STORAGE_V2_ENVELOPES_PATH,
                "repair",
                b"compressed".to_vec(),
                crate::storage_v2_wire::StorageV2BodyEncoding::Zstd,
                "envelope",
                Some(Duration::from_secs(5)),
            )
            .await;
        let request = server.await.unwrap();
        assert!(request.contains("content-encoding: zstd\r\n"), "{request}");
    }

    /// History is marked on the wire, a budget refusal holds history only, and
    /// the hold ends on its own.
    #[tokio::test]
    async fn history_requests_carry_the_marker_and_a_budget_refusal_holds_only_history() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _hold_guard = crate::import_history::hold_test_guard();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut buffer).await.unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            let body = r#"{"detail":{"code":"historical_admission_paused","details":{"reason":"import_budget_reached"}}}"#;
            let response = format!(
                "HTTP/1.1 503 Service Unavailable\r\nretry-after: 600\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&request).to_ascii_lowercase()
        });
        let config = crate::config::ShipperConfig {
            api_url: format!("http://{address}"),
            ..Default::default()
        };
        let live = super::ShipperClient::with_compression(
            &config,
            crate::pipeline::compressor::CompressionAlgo::Gzip,
        )
        .unwrap();
        let history = live.for_history_import();
        crate::import_history::clear_hold();
        let result = history
            .ship_storage_v2_body(
                crate::storage_v2_wire::STORAGE_V2_ENVELOPES_PATH,
                "repair",
                b"{}".to_vec(),
                crate::storage_v2_wire::StorageV2BodyEncoding::Identity,
                "envelope",
                Some(Duration::from_secs(5)),
            )
            .await;
        assert!(result.is_err());
        let request = server.await.unwrap();
        assert!(
            request.contains("x-longhouse-import: history\r\n"),
            "{request}"
        );
        // Process-wide, so a hold set by one history job gates them all.
        let hold = crate::import_history::hold_remaining().expect("refusal holds history");
        assert!(hold > Duration::from_secs(590) && hold <= Duration::from_secs(600));
        // A refusal's Retry-After is capped at one hour.
        let mut headers = HeaderMap::new();
        headers.insert("Retry-After", HeaderValue::from_static("86400"));
        crate::import_history::clear_hold();
        live.note_rejection("lane", 503, &headers, "import_budget_reached");
        assert!(crate::import_history::hold_remaining().is_none());
        history.note_rejection("lane", 503, &headers, "import_budget_reached");
        let capped = crate::import_history::hold_remaining().unwrap();
        assert!(capped <= crate::import_history::MAX_BUDGET_HOLD);
        assert!(capped > Duration::from_secs(3000));
        crate::import_history::clear_hold();
    }

    #[tokio::test]
    async fn history_requests_short_circuit_immediately_while_held_without_lane_retry_after() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _hold_guard = crate::import_history::hold_test_guard();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests_seen = std::sync::Arc::new(AtomicUsize::new(0));
        let requests_seen_server = requests_seen.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            requests_seen_server.fetch_add(1, Ordering::SeqCst);
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut buffer).await.unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            let body = r#"{"detail":{"code":"historical_admission_paused","details":{"reason":"import_budget_reached"}}}"#;
            let response = format!(
                "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 900\r\nX-Longhouse-Storage-Admission-State: import_budget_reached\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let config = crate::config::ShipperConfig {
            api_url: format!("http://{address}"),
            ..Default::default()
        };
        let client = super::ShipperClient::with_compression(
            &config,
            crate::pipeline::compressor::CompressionAlgo::Gzip,
        )
        .unwrap();
        let history = client.for_history_import();

        let first = history
            .ship_storage_v2_body(
                crate::storage_v2_wire::STORAGE_V2_ENVELOPES_PATH,
                "repair",
                b"{}".to_vec(),
                crate::storage_v2_wire::StorageV2BodyEncoding::Identity,
                "envelope",
                Some(Duration::from_secs(5)),
            )
            .await
            .expect_err("503 import_budget_reached must fail with backpressure");
        server.await.unwrap();
        let bp = first
            .downcast_ref::<super::StorageV2Backpressure>()
            .expect("import_budget_reached must produce StorageV2Backpressure");
        assert!(bp.import_budget_reached);
        assert_eq!(bp.retry_after, Duration::from_secs(900));
        assert!(
            history.lane_retry_after.lock().is_empty(),
            "import_budget_reached must not also populate lane_retry_after"
        );

        // Subsequent history envelope and media requests must short-circuit
        // immediately without sleeping 30 s or touching the network.
        let started = std::time::Instant::now();
        let second = history
            .ship_storage_v2_body(
                crate::storage_v2_wire::STORAGE_V2_ENVELOPES_PATH,
                "repair",
                b"{}".to_vec(),
                crate::storage_v2_wire::StorageV2BodyEncoding::Identity,
                "envelope",
                Some(Duration::from_secs(5)),
            )
            .await
            .expect_err("held history envelope must short-circuit");
        let media = history
            .put_bytes_with_timeout(
                "/api/agents/storage/v2/media/deadbeef",
                "image/png",
                vec![(
                    crate::storage_v2_wire::STORAGE_V2_LANE_HEADER.to_string(),
                    "repair".to_string(),
                )],
                b"png".to_vec(),
                Some(Duration::from_secs(5)),
            )
            .await
            .expect_err("held history media PUT must short-circuit");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "short-circuit must not sleep in wait_for_retry_after: {:?}",
            started.elapsed()
        );
        assert!(second
            .downcast_ref::<super::StorageV2Backpressure>()
            .is_some_and(|bp| bp.import_budget_reached));
        assert!(media
            .downcast_ref::<super::StorageV2Backpressure>()
            .is_some_and(|bp| bp.import_budget_reached));
        assert_eq!(requests_seen.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn media_put_503_import_budget_reached_parses_as_backpressure_and_sets_hold() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _hold_guard = crate::import_history::hold_test_guard();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut buffer).await.unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            let body = r#"{"detail":{"code":"historical_admission_paused","details":{"reason":"import_budget_reached"}}}"#;
            let response = format!(
                "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 600\r\nX-Longhouse-Storage-Admission-State: import_budget_reached\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&request).to_ascii_lowercase()
        });

        let config = crate::config::ShipperConfig {
            api_url: format!("http://{address}"),
            ..Default::default()
        };
        let client = super::ShipperClient::with_compression(
            &config,
            crate::pipeline::compressor::CompressionAlgo::Gzip,
        )
        .unwrap()
        .for_history_import();
        let err = client
            .put_bytes_with_timeout(
                "/api/agents/storage/v2/media/deadbeef",
                "image/png",
                vec![(
                    crate::storage_v2_wire::STORAGE_V2_LANE_HEADER.to_string(),
                    "repair".to_string(),
                )],
                b"png".to_vec(),
                Some(Duration::from_secs(5)),
            )
            .await
            .expect_err("media PUT 503 import_budget_reached must fail");
        let request = server.await.unwrap();
        assert!(request.contains("x-longhouse-import: history\r\n"));
        let bp = err
            .downcast_ref::<super::StorageV2Backpressure>()
            .expect("media PUT 503 import_budget_reached must return StorageV2Backpressure");
        assert!(bp.import_budget_reached);
        assert_eq!(bp.lane, "repair");
        assert_eq!(bp.retry_after, Duration::from_secs(600));
        assert!(crate::import_history::hold_remaining().is_some());
        assert!(client.lane_retry_after.lock().is_empty());
    }

    #[test]
    fn storage_v2_busy_lane_is_typed_backpressure_with_retry_floor() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "X-Longhouse-Storage-Backpressure",
            HeaderValue::from_static("storage_lane_busy"),
        );
        headers.insert("Retry-After", HeaderValue::from_static("7"));
        let detail = parse_storage_v2_backpressure(503, &headers, "{}", "repair")
            .expect("typed storage saturation should be backpressure");
        assert_eq!(detail.lane, "repair");
        assert_eq!(detail.retry_after, Duration::from_secs(7));
        assert_eq!(detail.reason, "storage_lane_busy");
        assert!(parse_storage_v2_backpressure(500, &headers, "{}", "repair").is_none());
    }

    #[test]
    fn storage_v2_ingest_limiter_429_is_typed_backpressure_with_retry_after() {
        let mut headers = HeaderMap::new();
        headers.insert("Retry-After", HeaderValue::from_static("7"));

        let detail = parse_storage_v2_backpressure(429, &headers, "too many requests", "live")
            .expect("the device ingest limiter must preserve the envelope for retry");
        assert_eq!(detail.lane, "live");
        assert_eq!(detail.retry_after, Duration::from_secs(7));
        assert_eq!(detail.reason, "rate_limited");
    }

    /// A catalogd deadline expiry is transient, and storage-v2 writes are keyed
    /// by envelope and content hash so replaying one returns the durable
    /// receipt. Treating it as a hard failure meant a moment of catalog
    /// contention under load failed an entire ship instead of retrying it.
    #[test]
    fn storage_v2_catalog_unavailable_is_retryable_backpressure() {
        let headers = HeaderMap::new();
        let body = r#"{"detail":{"code":"catalog_unavailable","message":"Storage-v2 catalog is temporarily unavailable."}}"#;

        let detail = parse_storage_v2_backpressure(503, &headers, body, "live")
            .expect("a transient catalog stall should be retryable, not fatal");
        assert_eq!(detail.lane, "live");
        assert_eq!(detail.retry_after, Duration::from_secs(5));

        // Still scoped: a non-503, and a 503 that is neither condition, are not
        // silently retried.
        assert!(parse_storage_v2_backpressure(500, &headers, body, "live").is_none());
        assert!(
            parse_storage_v2_backpressure(503, &headers, r#"{"detail":"nope"}"#, "live").is_none()
        );
    }

    #[test]
    fn storage_v2_catalog_read_lane_saturation_is_retryable_backpressure() {
        let headers = HeaderMap::new();
        let body = r#"{"detail":{"code":"resource_exhausted","message":"catalog read lane is full","details":{}}}"#;

        let detail = parse_storage_v2_backpressure(503, &headers, body, "live")
            .expect("catalog lane saturation should be retried");
        assert_eq!(detail.lane, "live");
        assert_eq!(detail.retry_after, Duration::from_secs(5));
    }

    #[test]
    fn storage_v2_non_catalog_resource_exhaustion_is_not_retried() {
        let headers = HeaderMap::new();
        let body = r#"{"detail":{"code":"resource_exhausted","message":"device token limit reached","details":{}}}"#;

        assert!(parse_storage_v2_backpressure(503, &headers, body, "live").is_none());
    }

    #[test]
    fn storage_v2_source_conflict_is_not_transport_backpressure() {
        let body =
            r#"{"detail":{"code":"source_epoch_conflict","message":"overlap","details":{}}}"#;
        let conflict = parse_storage_v2_conflict(409, body).unwrap();
        assert_eq!(conflict.code, "source_epoch_conflict");
        assert_eq!(conflict.message, "overlap");
        assert_eq!(conflict.details, serde_json::json!({}));
        assert_eq!(conflict.response_body, body);
        assert!(parse_storage_v2_conflict(503, body).is_none());
        assert!(
            parse_storage_v2_conflict(409, r#"{"detail":{"code":"other","message":"no"}}"#)
                .is_none()
        );
    }
}
