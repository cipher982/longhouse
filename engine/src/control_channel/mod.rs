//! Machine Agent managed-control WebSocket client.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use futures_util::{Sink, SinkExt, StreamExt};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::OpenOptions;
use std::io::Write;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::Message;

use crate::antigravity_acp::{
    start_antigravity_acp_turn, AntigravityAcpRunConfig, ANTIGRAVITY_ACP_ADAPTER,
};
use crate::build_identity;
use crate::claude_channel_control::{
    interrupt as claude_channel_interrupt, send_text as claude_channel_send_text,
    terminate as claude_channel_terminate, ClaudeChannelControlError, ClaudeChannelInterruptConfig,
    ClaudeChannelSendConfig,
};
use crate::claude_print::{start_claude_print_turn, ClaudePrintRunConfig, CLAUDE_PRINT_ADAPTER};
use crate::codex_bridge::{
    cmd_codex_bridge_interrupt, cmd_codex_bridge_pause_response, cmd_codex_bridge_send,
    cmd_codex_bridge_steer, validate_codex_bridge_attached, BridgeInterruptConfig,
    BridgePauseResponseConfig, BridgeSendConfig, BridgeSteerConfig, BridgeSteerError,
};
use crate::codex_exec::{start_codex_exec_once, CodexExecRunConfig, CODEX_EXEC_ADAPTER};
use crate::config::ShipperConfig;
use crate::console_adapter::ConsoleSteerOutcome;
use crate::cursor_print::{start_cursor_print_turn, CursorPrintRunConfig, CURSOR_PRINT_ADAPTER};
use crate::omp_print::{start_omp_print_turn, OmpPrintRunConfig, OMP_PRINT_ADAPTER};
use crate::opencode_run::{start_opencode_run_turn, OpenCodeRunConfig, OPENCODE_RUN_ADAPTER};
use crate::pi_print::{start_pi_print_turn, PiPrintRunConfig, PI_PRINT_ADAPTER};
use crate::turn_claims::{default_registry as default_turn_claim_registry, ClaimOutcome};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

mod capabilities;
mod connection;
mod dispatch;
mod follow_ups;
pub(crate) mod live_previews;
mod preview;
mod receipts;
mod reports;
mod turn_start;

use self::capabilities::*;
#[cfg(test)]
use self::connection::*;
use self::dispatch::*;
use self::receipts::*;
use self::turn_start::*;

pub(crate) use self::capabilities::granted_control_operations;
pub use self::connection::spawn_control_channel;
pub(crate) use self::dispatch::steer_local_session;
pub(crate) use self::reports::{is_linked, linked, send as send_report};

const COMMAND_SEND_TEXT: &str = "session.send_text";
/// The send result field naming the transcript event an owner send became.
/// The Runtime Host links the send's receipt to that event by identity.
const TRANSCRIPT_EVENT_ID_FIELD: &str = "transcript_event_id";
const COMMAND_INTERRUPT: &str = "session.interrupt";
const COMMAND_STEER_TEXT: &str = "session.steer_text";
const COMMAND_ANSWER_PAUSE: &str = "session.answer_pause";
const COMMAND_TERMINATE: &str = "session.terminate";
const COMMAND_TURN_START: &str = "session.turn.start";
const COMMAND_INVOCATION_CLOSE: &str = "session.invocation.close";
const COMMAND_TURN_INTERRUPT: &str = "session.turn.interrupt";
const COMMAND_TURN_STEER: &str = "session.turn.steer";
/// Stop the running reply and hand over the messages the provider holds. Its own
/// command, not a flag on the interrupt: an engine that ignored the flag would
/// stop the turn and drop them.
const COMMAND_TURN_DELIVER_QUEUED: &str = "session.turn.deliver_queued";
const COMMAND_PROVIDER_SIGN_IN_START: &str = "provider.sign_in.start";
const COMMAND_PROVIDER_SIGN_IN_CODE: &str = "provider.sign_in.code";
const COMMAND_PROVIDER_SIGN_IN_CANCEL: &str = "provider.sign_in.cancel";
const COMMAND_PROVIDER_MODELS_REFRESH: &str = "provider.models.refresh";
const COMMAND_PROVIDER_PROBE_MODEL: &str = "provider.probe_model";
/// Which of the folders the Runtime Host names exist on this machine, so a new
/// session is only offered folders it can start in.
const COMMAND_WORKSPACE_CHECK: &str = "workspace.check";
// A command frame that omits `provider` is routed here. This was five
// unexplained copies of the literal "codex", which silently sent an unknown or
// missing provider into the Codex bridge and contradicts the repo's
// no-silent-fallbacks invariant. It stays for wire compatibility with older
// callers that never sent the field; the constant makes the fallback one
// reviewable decision instead of five invisible ones.
const DEFAULT_COMMAND_PROVIDER: &str = "codex";
const COMMAND_ARCHIVE_BACKLOG_CONTROL: &str = "archive.backlog_control";
const COMMAND_ARCHIVE_BACKLOG_CONTROL_V2: &str = "archive.backlog_control.v2";
/// Advertised so the server sends `attachments` on `session.turn.steer` only to
/// engines that stage and deliver them; an older engine would drop the images.
const CAPABILITY_CONSOLE_TURN_STEER_ATTACHMENTS: &str = "console.turn_steer_attachments";
/// Control command allowing the Runtime Host to request an on-demand read-only
/// compressed snapshot of local provider state (e.g. Antigravity SQLite `.db`).
const COMMAND_EXPORT_NATIVE_STATE: &str = "session.export_native_state";
/// Advertised when this engine can download, decompress, re-key, and resume a
/// cross-device Antigravity native fork from cached native state.
const CAPABILITY_ANTIGRAVITY_NATIVE_FORK: &str = "antigravity.native_fork";
const DEFAULT_CURSOR_BIN: &str = "cursor-agent";
const DEFAULT_OPENCODE_BIN: &str = "opencode";
const DEFAULT_LONGHOUSE_BIN: &str = "longhouse";
// Re-exported rather than restated. `warm_pool_compatible` only reuses a
// prewarmed Console worker when the spawn config equals these exact values, so
// a second copy that drifted would silently cost every Console turn its warm
// start with nothing failing to say so.
use crate::codex_exec::DEFAULT_CONSOLE_APPROVAL_POLICY as REMOTE_CODEX_EXEC_APPROVAL_POLICY;
use crate::codex_exec::DEFAULT_CONSOLE_SANDBOX as REMOTE_CODEX_EXEC_SANDBOX;
// Generated beside the server's copy from the same schema, so advertised
// supports[] and server-side contracts cannot drift silently. This copy omits the
// source digests the engine never reads; they change on every adapter edit.
const MANAGED_PROVIDER_CONTRACTS_JSON: &str =
    include_str!("../managed_provider_contracts.generated.json");
const REPORT_STAGE_DEADLINE_SECS: u64 = 8;
const COMPLETED_COMMAND_CACHE_CAPACITY: usize = 256;
const COMPLETED_COMMAND_CACHE_TTL_SECS: u64 = 5 * 60;
// This receipt fence covers only provider-affecting managed controls. It is
// deliberately separate from turn_claims: a lost control response must not
// make a later engine process inject the same command a second time.
const COMMAND_RECEIPT_RESULT_MAX_BYTES: usize = 64 * 1024;
const COMMAND_RECEIPT_DIR: &str = "control-command-receipts";
// Keep this below uvicorn/websockets' default ping timeout. Tungstenite may
// queue protocol pongs internally and flush them on the next write, so the
// app-level heartbeat also keeps server keepalive pongs moving through proxies.
const HEARTBEAT_INTERVAL_SECS: u64 = 10;
/// How often the engine re-probes provider CLIs and readiness after hello.
/// Only a change is sent, so a quiet machine costs one probe pass a minute.
const READINESS_REFRESH_SECS: u64 = 60;
const CONTROL_CONNECT_TIMEOUT_SECS: u64 = 15;
/// Three missed heartbeat answers and a little. The host drops a silent engine
/// after the same time (`CONTROL_HEARTBEAT_TIMEOUT_SECS`).
const CONTROL_SILENCE_TIMEOUT_SECS: u64 = 35;
const CONTROL_UPDATE_CONNECT_TIMEOUT_SECS: u64 = 3;
const CONTROL_UPDATE_RETRY_MILLIS: u64 = 500;
const CONTROL_WRITE_TIMEOUT_SECS: u64 = 5;
const CONTROL_HEARTBEAT_LATE_WARN_MS: u128 = 500;
const CONTROL_RECONNECT_SHORT_MAX_BACKOFF_SECS: u64 = 5;
const CONTROL_RECONNECT_SUSTAINED_MAX_BACKOFF_SECS: u64 = 30;
const CONTROL_RECONNECT_SHORT_WINDOW_SECS: u64 = 60;
static MANAGED_PROVIDER_CONTRACTS: OnceLock<Value> = OnceLock::new();

#[derive(Clone, Debug)]
pub struct ControlChannelStatus {
    inner: Arc<Mutex<ControlChannelStatusInner>>,
}

#[derive(Clone, Debug)]
struct ControlChannelStatusInner {
    enabled: bool,
    status: String,
    ws_url: Option<String>,
    last_connected_at: Option<String>,
    last_disconnected_at: Option<String>,
    last_error_code: Option<String>,
    last_error_message: Option<String>,
    reconnect_backoff_seconds: Option<u64>,
    last_heartbeat_lateness_ms: Option<u64>,
    max_heartbeat_lateness_ms: Option<u64>,
    last_write_elapsed_ms: Option<u64>,
    max_write_elapsed_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ControlChannelStatusSnapshot {
    pub enabled: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ws_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_connected_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_disconnected_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconnect_backoff_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_heartbeat_lateness_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_heartbeat_lateness_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_write_elapsed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_write_elapsed_ms: Option<u64>,
    pub supports: Vec<String>,
}

pub fn new_control_channel_status() -> ControlChannelStatus {
    ControlChannelStatus {
        inner: Arc::new(Mutex::new(ControlChannelStatusInner {
            enabled: false,
            status: "disabled".to_string(),
            ws_url: None,
            last_connected_at: None,
            last_disconnected_at: None,
            last_error_code: None,
            last_error_message: None,
            reconnect_backoff_seconds: None,
            last_heartbeat_lateness_ms: None,
            max_heartbeat_lateness_ms: None,
            last_write_elapsed_ms: None,
            max_write_elapsed_ms: None,
        })),
    }
}

impl ControlChannelStatus {
    pub fn snapshot(&self) -> ControlChannelStatusSnapshot {
        let inner = self
            .inner
            .lock()
            .expect("control channel status lock poisoned");
        ControlChannelStatusSnapshot {
            enabled: inner.enabled,
            status: inner.status.clone(),
            ws_url: inner.ws_url.clone(),
            last_connected_at: inner.last_connected_at.clone(),
            last_disconnected_at: inner.last_disconnected_at.clone(),
            last_error_code: inner.last_error_code.clone(),
            last_error_message: inner.last_error_message.clone(),
            reconnect_backoff_seconds: inner.reconnect_backoff_seconds,
            last_heartbeat_lateness_ms: inner.last_heartbeat_lateness_ms,
            max_heartbeat_lateness_ms: inner.max_heartbeat_lateness_ms,
            last_write_elapsed_ms: inner.last_write_elapsed_ms,
            max_write_elapsed_ms: inner.max_write_elapsed_ms,
            supports: if inner.enabled {
                control_supports()
            } else {
                Vec::new()
            },
        }
    }

    fn set_disabled(&self) {
        let mut inner = self
            .inner
            .lock()
            .expect("control channel status lock poisoned");
        inner.enabled = false;
        inner.status = "disabled".to_string();
        inner.ws_url = None;
        inner.reconnect_backoff_seconds = None;
        inner.last_error_code = None;
        inner.last_error_message = None;
        inner.last_heartbeat_lateness_ms = None;
        inner.max_heartbeat_lateness_ms = None;
        inner.last_write_elapsed_ms = None;
        inner.max_write_elapsed_ms = None;
    }

    fn set_connected(&self, ws_url: &str) {
        let mut inner = self
            .inner
            .lock()
            .expect("control channel status lock poisoned");
        inner.enabled = true;
        inner.status = "connected".to_string();
        inner.ws_url = Some(ws_url.to_string());
        inner.last_connected_at = Some(timestamp_now());
        inner.reconnect_backoff_seconds = None;
        inner.last_error_code = None;
        inner.last_error_message = None;
        inner.last_heartbeat_lateness_ms = None;
        inner.max_heartbeat_lateness_ms = None;
        inner.last_write_elapsed_ms = None;
        inner.max_write_elapsed_ms = None;
    }

    fn set_disconnected(
        &self,
        ws_url: Option<&str>,
        error_code: Option<&str>,
        error_message: Option<&str>,
        reconnect_backoff_seconds: Option<u64>,
    ) {
        let mut inner = self
            .inner
            .lock()
            .expect("control channel status lock poisoned");
        let was_up = inner.status == "connected";
        inner.enabled = true;
        inner.status = "disconnected".to_string();
        if let Some(ws_url) = ws_url {
            inner.ws_url = Some(ws_url.to_string());
        }
        // When the link was lost, not when it last failed to come back.
        if was_up || inner.last_disconnected_at.is_none() {
            inner.last_disconnected_at = Some(timestamp_now());
        }
        inner.last_error_code = error_code.map(str::to_string);
        inner.last_error_message = error_message.map(str::to_string);
        inner.reconnect_backoff_seconds = reconnect_backoff_seconds;
    }

    fn record_heartbeat_lateness(&self, lateness: Duration) {
        let millis = duration_millis_u64(lateness);
        let mut inner = self
            .inner
            .lock()
            .expect("control channel status lock poisoned");
        inner.last_heartbeat_lateness_ms = Some(millis);
        inner.max_heartbeat_lateness_ms = Some(
            inner
                .max_heartbeat_lateness_ms
                .map(|current| current.max(millis))
                .unwrap_or(millis),
        );
    }

    fn record_write_elapsed(&self, elapsed: Duration) {
        let millis = duration_millis_u64(elapsed);
        let mut inner = self
            .inner
            .lock()
            .expect("control channel status lock poisoned");
        inner.last_write_elapsed_ms = Some(millis);
        inner.max_write_elapsed_ms = Some(
            inner
                .max_write_elapsed_ms
                .map(|current| current.max(millis))
                .unwrap_or(millis),
        );
    }
}

fn duration_millis_u64(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

fn timestamp_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The websocket URL for the control channel.
///
/// Plaintext is judged by the shared rule (`plaintext_http`): everything on
/// this channel is sensitive (the never-expiring device token rides as a
/// header and every transcript ships through it), and the engine authenticates
/// to the server but the server never authenticates back, so whoever answers
/// the handshake can start turns on this machine. `ws://` is therefore allowed
/// only to loopback, to a Tailscale address (WireGuard encrypts it), or to a
/// LAN address the user opted into. A Tailscale address also needs Tailscale
/// to be up, which `run_once` checks before each connect.
fn control_ws_url(api_url: &str, allow_insecure_http: bool) -> Result<String> {
    let base = api_url.trim().trim_end_matches('/');
    let outcome = crate::plaintext_http::check(base, allow_insecure_http);
    if !outcome.usable() {
        bail!(
            "{}",
            crate::plaintext_http::refusal_message(api_url, outcome)
        );
    }
    match crate::plaintext_http::split_http_scheme(base) {
        Some(("http", rest)) => Ok(format!("ws://{rest}/api/agents/control/ws")),
        Some((_, rest)) => Ok(format!("wss://{rest}/api/agents/control/ws")),
        None => bail!("api_url must start with http:// or https://"),
    }
}

fn required_string(frame: &Value, key: &'static str) -> std::result::Result<String, CommandError> {
    frame
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| CommandError {
            code: "invalid_command".to_string(),
            message: format!("{key} is required"),
        })
}

fn attachment_http_client() -> std::result::Result<reqwest::Client, CommandError> {
    crate::runtime_http::client_builder()
        .timeout(std::time::Duration::from_secs(25))
        .build()
        .map_err(|error| CommandError {
            code: "attachments_unavailable".to_string(),
            message: format!("cannot create attachment client: {error}"),
        })
}

fn attachment_stage_command_error(message: String) -> CommandError {
    let lower = message.to_ascii_lowercase();
    let retryable = lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("exceeded")
        || lower.contains("fetching attachment")
        || lower.contains("reading body for attachment")
        || lower.contains("http 429")
        || lower.contains("http 500")
        || lower.contains("http 502")
        || lower.contains("http 503")
        || lower.contains("http 504");
    CommandError {
        code: if retryable {
            "attachment_stage_outcome_unknown".to_string()
        } else {
            "attachment_stage_failed".to_string()
        },
        message,
    }
}

/// Helm attachments for non-Codex providers: fetch the blobs into an
/// input-scoped tmpdir the provider can read. Codex Helm fetches inside its
/// own bridge, so this returns nothing for it. Antigravity Helm carries a
/// plain string to its hook inbox, so its images are staged here and named as
/// file paths in the injected message.
async fn stage_helm_attachments(
    config: &ShipperConfig,
    session_id: &str,
    provider: &str,
    input_id: Option<&str>,
    attachments: &[crate::codex_attachments::AttachmentRef],
) -> std::result::Result<Vec<crate::input_attachments::StagedAttachment>, CommandError> {
    if attachments.is_empty() || provider.eq_ignore_ascii_case("codex") {
        // Codex's app-server bridge fetches the durable refs itself. Staging
        // here would fetch every blob twice and leave an unused input cache.
        return Ok(Vec::new());
    }
    if crate::input_attachments::attachment_delivery(provider, "helm").is_none() {
        return Err(CommandError {
            code: "unsupported_command".to_string(),
            message: format!("{provider} Helm does not accept image attachments"),
        });
    }
    let api_token = config
        .api_token
        .as_deref()
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| CommandError {
            code: "attachments_unavailable".to_string(),
            message: "cannot fetch attachments without the Machine Agent token".to_string(),
        })?;
    // The durable command id scopes the staging directory when it is a plain
    // token; anything else gets a fresh UUID rather than a rejected path.
    let dir = input_id
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| crate::input_attachments::helm_staging_dir(session_id, value).ok())
        .map(Ok)
        .unwrap_or_else(|| {
            crate::input_attachments::helm_staging_dir(
                session_id,
                &uuid::Uuid::new_v4().to_string(),
            )
        })
        .map_err(CommandError::command_failed)?;
    let http = attachment_http_client()?;
    crate::input_attachments::stage(
        &http,
        &config.api_url,
        api_token,
        session_id,
        attachments,
        &dir,
    )
    .await
    .map_err(CommandError::command_failed)
}

fn payload_required_string(
    payload: &Value,
    key: &'static str,
) -> std::result::Result<String, CommandError> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| CommandError {
            code: "invalid_command".to_string(),
            message: format!("payload.{key} is required"),
        })
}

fn payload_optional_string(payload: &Value, key: &'static str) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn command_error(command_id: &str, code: &str, message: &str) -> Value {
    json!({
        "type": "command_result",
        "command_id": command_id,
        "ok": false,
        "error": {
            "code": code,
            "message": message,
        },
    })
}

#[derive(Debug)]
struct CommandError {
    code: String,
    message: String,
}

impl CommandError {
    fn command_failed(error: impl Into<anyhow::Error>) -> Self {
        Self {
            code: "command_failed".to_string(),
            message: error.into().to_string(),
        }
    }

    fn turn_ended(message: impl Into<String>) -> Self {
        Self {
            code: "turn_ended".to_string(),
            message: message.into(),
        }
    }

    fn delivery_unknown(error: impl Into<anyhow::Error>) -> Self {
        Self {
            code: "delivery_unknown".to_string(),
            message: error.into().to_string(),
        }
    }

    fn session_not_attached(error: impl Into<anyhow::Error>) -> Self {
        Self {
            code: "session_not_attached".to_string(),
            message: error.into().to_string(),
        }
    }
}

#[cfg(test)]
// Tests serialize process-wide env mutations with std::sync::Mutex guards across .await.
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use uuid::Uuid;

    const COMMAND_LAUNCH: &str = "session.launch";

    // Poison-tolerant on purpose: every mutation under this lock is made through an
    // RAII guard whose Drop restores the previous value, and Drop runs while unwinding.
    // So a panicking test leaves the environment clean, and the poison flag carries no
    // information -- it only converts one real failure into a wall of PoisonError noise
    // from every other test that shares the lock.

    fn command_cache() -> CompletedCommandCache {
        CompletedCommandCache::new(16, Duration::from_secs(60))
    }

    fn test_config() -> ShipperConfig {
        ShipperConfig {
            api_url: "http://localhost:8000".to_string(),
            api_token: Some("test-token".to_string()),
            machine_name: "test-machine".to_string(),
            ..ShipperConfig::default()
        }
    }

    #[test]
    fn console_interrupt_refuses_a_foreign_process_group() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        temp_env::with_var("LONGHOUSE_HOME", Some(temp.path()), || {
            runtime.block_on(async {
                for (provider, adapter) in [
                    ("claude", CLAUDE_PRINT_ADAPTER),
                    ("cursor", CURSOR_PRINT_ADAPTER),
                    ("opencode", OPENCODE_RUN_ADAPTER),
                    ("pi", PI_PRINT_ADAPTER),
                    ("omp", OMP_PRINT_ADAPTER),
                    ("antigravity", ANTIGRAVITY_ACP_ADAPTER),
                ] {
                    let mut owner = tokio::process::Command::new("sleep")
                        .arg("30")
                        .process_group(0)
                        .kill_on_drop(true)
                        .spawn()
                        .unwrap();
                    let mut unrelated = tokio::process::Command::new("sleep")
                        .arg("30")
                        .process_group(0)
                        .kill_on_drop(true)
                        .spawn()
                        .unwrap();
                    let pid = owner.id().unwrap();
                    let run_id = Uuid::new_v4().to_string();
                    let session_id = Uuid::new_v4().to_string();
                    let thread_id = Uuid::new_v4().to_string();
                    use std::os::unix::fs::OpenOptionsExt;
                    let rpc_dir = temp.path().join(format!("{provider}-{run_id}"));
                    std::fs::create_dir_all(&rpc_dir).unwrap();
                    let stdout_path = rpc_dir.join("stdout.log");
                    let stderr_path = rpc_dir.join("stderr.log");
                    let _rpc_reader = if matches!(provider, "pi" | "omp") {
                        let fifo = rpc_dir.join(crate::console_rpc::RPC_STDIN);
                        crate::console_rpc::create_fifo(&fifo).unwrap();
                        Some(
                            std::fs::OpenOptions::new()
                                .read(true)
                                .write(true)
                                .custom_flags(libc::O_NONBLOCK)
                                .open(fifo)
                                .unwrap(),
                        )
                    } else {
                        None
                    };
                    let registry = crate::turn_claims::default_registry().unwrap();
                    registry
                        .claim(
                            &run_id,
                            &session_id,
                            &thread_id,
                            Some("turn"),
                            None,
                            provider,
                        )
                        .unwrap();
                    registry
                        .mark_spawned_invocation(
                            &run_id,
                            pid,
                            unrelated.id().unwrap() as i32,
                            crate::turn_claims::process_start_time_for_pid(Some(pid)),
                            adapter,
                            "launch",
                            None,
                            &stdout_path.to_string_lossy(),
                            &stderr_path.to_string_lossy(),
                            json!({}),
                        )
                        .unwrap();
                    let command = json!({
                        "command_type": COMMAND_TURN_INTERRUPT,
                        "session_id": session_id,
                        "payload": {
                            "provider": provider, "run_id": run_id,
                            "thread_id": thread_id, "turn_id": "turn"
                        }
                    });
                    let refused = execute_command(&command, &test_config()).await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    assert!(
                        refused.is_err(),
                        "{provider} accepted a foreign process group"
                    );
                    assert!(
                        unrelated.try_wait().unwrap().is_none()
                            && owner.try_wait().unwrap().is_none(),
                        "{provider} signalled an unowned group"
                    );
                    assert!(registry
                        .read(&run_id)
                        .unwrap()
                        .cancel_requested_at
                        .is_none());

                    registry
                        .mark_spawned_invocation(
                            &run_id,
                            pid,
                            pid as i32,
                            crate::turn_claims::process_start_time_for_pid(Some(pid)),
                            adapter,
                            "launch",
                            None,
                            &stdout_path.to_string_lossy(),
                            &stderr_path.to_string_lossy(),
                            json!({}),
                        )
                        .unwrap();
                    // Production has a provider monitor reaping the child while
                    // an interrupt may synchronously verify group termination.
                    let mut owner_wait = tokio::spawn(async move { owner.wait().await });
                    let accepted = execute_command(&command, &test_config()).await;
                    let owner_exited =
                        tokio::time::timeout(Duration::from_secs(2), &mut owner_wait).await;
                    if owner_exited.is_err() {
                        owner_wait.abort();
                        let _ = owner_wait.await;
                    }
                    let unrelated_survived = unrelated.try_wait().unwrap().is_none();
                    let _ = unrelated.kill().await;
                    assert!(
                        accepted.is_ok(),
                        "{provider} refused its owned group: {accepted:?}"
                    );
                    assert!(
                        matches!(owner_exited, Ok(Ok(Ok(_)))),
                        "{provider} did not interrupt its owner"
                    );
                    assert!(
                        unrelated_survived,
                        "{provider} interrupted the unrelated process"
                    );
                }
            });
        });
    }

    fn write_test_executable(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        #[cfg(unix)]
        {
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
    }

    fn manifest_machine_control_supports() -> Vec<String> {
        managed_provider_contract_items()
            .iter()
            .flat_map(|contract| {
                contract
                    .get("machine_control_supports")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
            })
            .collect()
    }

    #[derive(Debug)]
    struct RecordedHttpRequest {
        target: String,
        body: String,
    }

    type RecordedHttpRequestRx = tokio::sync::oneshot::Receiver<RecordedHttpRequest>;

    struct FakeRuntimeHost {
        api_url: String,
        open_at: Arc<Mutex<Option<Instant>>>,
        reconnect_at_rx: tokio::sync::oneshot::Receiver<Instant>,
        outbox_event_rx: tokio::sync::oneshot::Receiver<Value>,
        tasks: Vec<tokio::task::JoinHandle<()>>,
    }

    async fn read_fake_http_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 8192];
        let header_end = loop {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "fake Runtime Host received an incomplete request");
            bytes.extend_from_slice(&chunk[..read]);
            if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break end;
            }
        };
        let headers = String::from_utf8_lossy(&bytes[..header_end]).to_ascii_lowercase();
        let request_line = headers.lines().next().unwrap_or_default().to_string();
        let content_length = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.trim() == "content-length")
            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            .unwrap_or_default();
        let body_start = header_end + 4;
        let mut body = bytes.get(body_start..).unwrap_or_default().to_vec();
        body.truncate(content_length);
        while body.len() < content_length {
            let remaining = content_length - body.len();
            let limit = remaining.min(chunk.len());
            let read = stream.read(&mut chunk[..limit]).await.unwrap();
            assert!(read > 0, "fake Runtime Host received a truncated body");
            body.extend_from_slice(&chunk[..read]);
        }
        (request_line, body)
    }

    async fn write_fake_http_response(stream: &mut TcpStream, status: u16, body: &[u8]) {
        let reason = match status {
            200 => "OK",
            204 => "No Content",
            404 => "Not Found",
            _ => "Test Response",
        };
        let headers = format!(
            "HTTP/1.1 {status} {reason}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(headers.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
    }

    async fn spawn_fake_runtime_host() -> FakeRuntimeHost {
        let http_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let websocket_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let websocket_addr = websocket_listener.local_addr().unwrap();
        let front_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let front_addr = front_listener.local_addr().unwrap();
        let open_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let (reconnect_at_tx, reconnect_at_rx) = tokio::sync::oneshot::channel();
        let (outbox_event_tx, outbox_event_rx) = tokio::sync::oneshot::channel();

        let http_open_at = open_at.clone();
        let http_task = tokio::spawn(async move {
            let mut outbox_event_tx = Some(outbox_event_tx);
            loop {
                let (mut stream, _) = http_listener.accept().await.unwrap();
                let (request, body) = read_fake_http_request(&mut stream).await;
                let path = request.split_whitespace().nth(1).unwrap_or_default();
                if path == "/api/health" {
                    let is_open = match *http_open_at.lock() {
                        Some(opens_at) => Instant::now() >= opens_at,
                        None => false,
                    };
                    let response = if is_open {
                        json!({"runtime":{"epoch":"runtime-new","admission":"open"}})
                    } else {
                        json!({"runtime":{"epoch":"runtime-old","admission":"draining"}})
                    };
                    write_fake_http_response(
                        &mut stream,
                        200,
                        &serde_json::to_vec(&response).unwrap(),
                    )
                    .await;
                } else if path == "/api/agents/runtime/events/batch" {
                    if let (Some(sender), Ok(payload)) = (
                        outbox_event_tx.take(),
                        serde_json::from_slice::<Value>(&body),
                    ) {
                        let _ = sender.send(payload);
                    }
                    write_fake_http_response(&mut stream, 204, &[]).await;
                } else {
                    write_fake_http_response(&mut stream, 404, b"{}").await;
                }
            }
        });

        let websocket_open_at = open_at.clone();
        let websocket_task = tokio::spawn(async move {
            let mut first_connection = true;
            let mut reconnect_at_tx = Some(reconnect_at_tx);
            loop {
                let (stream, _) = websocket_listener.accept().await.unwrap();
                if first_connection {
                    first_connection = false;
                    let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
                    let hello = websocket.next().await.unwrap().unwrap();
                    let Message::Text(hello) = hello else {
                        panic!("expected the engine hello frame");
                    };
                    assert_eq!(
                        serde_json::from_str::<Value>(hello.as_ref()).unwrap()["type"],
                        "hello"
                    );
                    let now = chrono::Utc::now();
                    let open_time = Instant::now() + Duration::from_secs(3);
                    *websocket_open_at.lock() = Some(open_time);
                    let timestamp =
                        |seconds| (now + chrono::Duration::seconds(seconds)).to_rfc3339();
                    let lifecycle = json!({
                        "type": "host.lifecycle",
                        "state": "updating",
                        "runtime_epoch": "runtime-old",
                        "attempt_id": "fake-attempt",
                        "phase": "drain",
                        "expected_back_by": timestamp(30),
                        "deadline": timestamp(360),
                        "cutoff": timestamp(960)
                    });
                    websocket
                        .send(Message::Text(lifecycle.to_string().into()))
                        .await
                        .unwrap();
                    websocket
                        .send(Message::Close(Some(
                            tokio_tungstenite::tungstenite::protocol::frame::CloseFrame {
                                code: CloseCode::Restart,
                                reason: "host.lifecycle".into(),
                            },
                        )))
                        .await
                        .unwrap();
                    continue;
                }

                let opens_at = *websocket_open_at.lock();
                if opens_at.is_none_or(|opens_at| Instant::now() < opens_at) {
                    drop(stream);
                    continue;
                }
                let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let hello = websocket.next().await.unwrap().unwrap();
                let Message::Text(hello) = hello else {
                    panic!("expected the engine reconnect hello frame");
                };
                assert_eq!(
                    serde_json::from_str::<Value>(hello.as_ref()).unwrap()["type"],
                    "hello"
                );
                if let Some(sender) = reconnect_at_tx.take() {
                    let _ = sender.send(Instant::now());
                }
                let serving = json!({
                    "type": "host.lifecycle",
                    "state": "serving",
                    "runtime_epoch": "runtime-new",
                    "attempt_id": null,
                    "phase": null,
                    "expected_back_by": null,
                    "deadline": null,
                    "cutoff": null
                });
                websocket
                    .send(Message::Text(serving.to_string().into()))
                    .await
                    .unwrap();
                while let Some(message) = websocket.next().await {
                    if matches!(message, Ok(Message::Close(_)) | Err(_)) {
                        break;
                    }
                }
            }
        });

        let proxy_http_addr = http_addr;
        let proxy_websocket_addr = websocket_addr;
        let proxy_task = tokio::spawn(async move {
            loop {
                let (mut incoming, _) = front_listener.accept().await.unwrap();
                let http_addr = proxy_http_addr;
                let websocket_addr = proxy_websocket_addr;
                tokio::spawn(async move {
                    let mut request_line = Vec::new();
                    loop {
                        let mut byte = [0_u8; 1];
                        let Ok(read) = incoming.read(&mut byte).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        request_line.push(byte[0]);
                        if request_line.ends_with(b"\r\n") {
                            break;
                        }
                    }
                    let target = String::from_utf8_lossy(&request_line);
                    let backend_addr = if target.contains("/api/agents/control/ws") {
                        websocket_addr
                    } else {
                        http_addr
                    };
                    let Ok(mut backend) = TcpStream::connect(backend_addr).await else {
                        return;
                    };
                    if backend.write_all(&request_line).await.is_ok() {
                        let _ = tokio::io::copy_bidirectional(&mut incoming, &mut backend).await;
                    }
                });
            }
        });

        FakeRuntimeHost {
            api_url: format!("http://{front_addr}"),
            open_at,
            reconnect_at_rx,
            outbox_event_rx,
            tasks: vec![http_task, websocket_task, proxy_task],
        }
    }

    #[test]
    fn fake_runtime_host_reconnects_within_one_second_and_flushes_the_outbox() {
        let _guard = crate::console_adapter::agent_state_guard();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let empty_path = tempfile::tempdir().unwrap();
        let vars = [
            ("HOME", Some(temp.path().as_os_str())),
            ("LONGHOUSE_HOME", Some(temp.path().as_os_str())),
            ("PATH", Some(empty_path.path().as_os_str())),
            ("LONGHOUSE_CODEX_BIN", None::<&std::ffi::OsStr>),
            ("LONGHOUSE_CLAUDE_BIN", None::<&std::ffi::OsStr>),
            ("LONGHOUSE_OPENCODE_BIN", None::<&std::ffi::OsStr>),
            ("LONGHOUSE_ANTIGRAVITY_BIN", None::<&std::ffi::OsStr>),
            ("LONGHOUSE_CURSOR_BIN", None::<&std::ffi::OsStr>),
            ("LONGHOUSE_PI_BIN", None::<&std::ffi::OsStr>),
            ("LONGHOUSE_OMP_BIN", None::<&std::ffi::OsStr>),
        ];
        temp_env::with_vars(vars, || {
            runtime.block_on(async {
                let mut fake_host = spawn_fake_runtime_host().await;
                let db_path = temp.path().join("runtime-host-test.sqlite");
                let config = ShipperConfig {
                    api_url: fake_host.api_url.clone(),
                    api_token: Some("fake-device-token".to_string()),
                    machine_name: "fake-machine".to_string(),
                    db_path: Some(db_path),
                    ..ShipperConfig::default()
                };
                let client = crate::shipping::client::ShipperClient::with_compression(
                    &config,
                    crate::pipeline::compressor::CompressionAlgo::Gzip,
                )
                .unwrap();
                let host_link = client.host_link().clone();
                let status = new_control_channel_status();
                let reconnect_task =
                    tokio::spawn(run_reconnect_loop(config, status, host_link.clone()));

                let outbox_dir = temp.path().join("runtime-event-outbox");
                let queued_event = json!({
                    "runtime_key": "claude:fake-session",
                    "session_id": "fake-session",
                    "provider": "claude",
                    "device_id": "fake-machine",
                    "source": "claude_channel_wrapper",
                    "kind": "terminal_signal",
                    "occurred_at": chrono::Utc::now().to_rfc3339(),
                    "dedupe_key": "fake-terminal-signal",
                    "payload": {
                        "terminal_state": "session_ended",
                        "terminal_reason": "provider_exit",
                        "terminal_source": "claude_channel_wrapper",
                        "provider_session_id": "fake-session",
                        "exit_code": 0
                    }
                });
                crate::outbox::enqueue_runtime_event(&outbox_dir, &queued_event).unwrap();

                let polling_client = client.clone();
                let polling_link = host_link.clone();
                let poll_task = tokio::spawn(async move {
                    loop {
                        if polling_link.is_updating() {
                            let _ = polling_client.poll_runtime_admission().await;
                            if polling_link.snapshot().state == "serving" {
                                return;
                            }
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        } else if polling_link.snapshot().state == "serving" {
                            return;
                        } else {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    }
                });

                let flush_link = host_link.clone();
                let flush_client = client.clone();
                let flush_dir = outbox_dir.clone();
                let flush_task = tokio::spawn(async move {
                    let mut changed = flush_link.subscribe();
                    loop {
                        if flush_link.serving_generation() > 0
                            && flush_link.snapshot().state == "serving"
                        {
                            return crate::outbox::drain_runtime_event_outbox(
                                &flush_dir,
                                &flush_client,
                            )
                            .await;
                        }
                        if changed.changed().await.is_err() {
                            return (0, 1);
                        }
                    }
                });

                let reconnect_at =
                    tokio::time::timeout(Duration::from_secs(8), &mut fake_host.reconnect_at_rx)
                        .await
                        .expect("engine did not reconnect after Runtime Host opened")
                        .expect("fake Runtime Host reconnect observer stopped");
                let opened_at = (*fake_host.open_at.lock())
                    .expect("fake Runtime Host did not schedule its open");
                let reconnect_latency = reconnect_at.duration_since(opened_at);
                println!(
                    "fake Runtime Host reconnect latency: {} ms",
                    reconnect_latency.as_millis()
                );
                assert!(
                    reconnect_latency <= Duration::from_secs(1),
                    "engine reconnect took {:?} after admission opened",
                    reconnect_latency
                );

                let (sent, kept) = tokio::time::timeout(Duration::from_secs(3), flush_task)
                    .await
                    .expect("queued runtime-event outbox item was not flushed")
                    .unwrap();
                assert_eq!((sent, kept), (1, 0));
                let posted =
                    tokio::time::timeout(Duration::from_secs(2), &mut fake_host.outbox_event_rx)
                        .await
                        .expect("fake Runtime Host did not receive the queued event")
                        .expect("outbox receiver stopped");
                assert_eq!(posted["events"][0]["session_id"], "fake-session");

                reconnect_task.abort();
                poll_task.abort();
                for task in fake_host.tasks.drain(..) {
                    task.abort();
                }
            });
        });
    }
    /// A serving host that announces `runtime-a` on every control socket and
    /// counts the sockets it accepted.
    async fn spawn_serving_control_host() -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = connections.clone();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let Ok(mut websocket) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    let Some(Ok(Message::Text(_hello))) = websocket.next().await else {
                        return;
                    };
                    let serving = json!({"type": "host.lifecycle", "state": "serving", "runtime_epoch": "runtime-a"});
                    let ack = json!({"type": "hello_ack", "runtime_epoch": "runtime-a", "admission": "open"});
                    let _ = websocket
                        .send(Message::Text(serving.to_string().into()))
                        .await;
                    let _ = websocket.send(Message::Text(ack.to_string().into())).await;
                    while let Some(message) = websocket.next().await {
                        if matches!(message, Ok(Message::Close(_)) | Err(_)) {
                            break;
                        }
                    }
                });
            }
        });
        (format!("http://{addr}"), connections, task)
    }

    /// A host whose first control socket is taken by another agent for this
    /// machine (closed with 4409 after hello); later sockets are accepted.
    /// Records every frame it was sent.
    async fn spawn_host_whose_machine_is_taken_once() -> (
        String,
        Arc<std::sync::Mutex<Vec<Value>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hellos = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let recorded = hellos.clone();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let Ok(mut websocket) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    let Some(Ok(Message::Text(hello))) = websocket.next().await else {
                        return;
                    };
                    let first = {
                        let mut hellos = recorded.lock().unwrap();
                        hellos.push(serde_json::from_str(&hello).unwrap());
                        hellos.len() == 1
                    };
                    if first {
                        let _ = websocket
                            .send(Message::Close(Some(
                                tokio_tungstenite::tungstenite::protocol::frame::CloseFrame {
                                    code: CloseCode::from(connection::CLOSE_DEVICE_TAKEN),
                                    reason: "replaced by a newer connection for this machine"
                                        .into(),
                                },
                            )))
                            .await;
                        return;
                    }
                    let ack = json!({"type": "hello_ack", "runtime_epoch": "runtime-a", "admission": "open"});
                    let _ = websocket.send(Message::Text(ack.to_string().into())).await;
                    while let Some(message) = websocket.next().await {
                        match message {
                            Ok(Message::Text(frame)) => recorded
                                .lock()
                                .unwrap()
                                .push(serde_json::from_str(&frame).unwrap()),
                            Ok(Message::Close(_)) | Err(_) => break,
                            _ => {}
                        }
                    }
                });
            }
        });
        (format!("http://{addr}"), hellos, task)
    }

    /// A host that answers the first report on a connection with its JSON and
    /// hangs up on the second without answering.
    async fn spawn_host_that_answers_one_report() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let Ok(mut websocket) = tokio_tungstenite::accept_async(stream).await else {
                    continue;
                };
                let _hello = websocket.next().await;
                let ack =
                    json!({"type": "hello_ack", "runtime_epoch": "runtime-a", "admission": "open"});
                let _ = websocket.send(Message::Text(ack.to_string().into())).await;
                let mut answered = false;
                while let Some(Ok(message)) = websocket.next().await {
                    let Message::Binary(frame) = message else {
                        continue;
                    };
                    if answered {
                        break;
                    }
                    answered = true;
                    assert_eq!(frame[..16], [0; 16]);
                    let report_id = u64::from_be_bytes(frame[16..24].try_into().unwrap());
                    let report = zstd::decode_all(&frame[24..]).unwrap();
                    for (id, evidence) in [(report_id + 1, "not yours"), (report_id, "applied")] {
                        let ack = json!({
                            "type": "machine_report_ack",
                            "report_id": id,
                            "evidence": evidence,
                            "echo": serde_json::from_slice::<Value>(&report).unwrap(),
                        });
                        let _ = websocket.send(Message::Text(ack.to_string().into())).await;
                    }
                }
            }
        });
        (format!("http://{addr}"), task)
    }

    #[test]
    fn a_report_travels_on_the_link_and_fails_with_it() {
        let _guard = crate::console_adapter::agent_state_guard();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let empty_path = tempfile::tempdir().unwrap();
        let vars = [
            ("HOME", Some(temp.path().as_os_str())),
            ("LONGHOUSE_HOME", Some(temp.path().as_os_str())),
            ("PATH", Some(empty_path.path().as_os_str())),
        ];
        temp_env::with_vars(vars, || {
            runtime.block_on(async {
                let report = || zstd::encode_all(br#"{"version":"1"}"#.as_slice(), 3).unwrap();
                let refused = send_report(report()).await.unwrap_err();
                assert_eq!(refused, "not connected to the Runtime Host");

                let (api_url, host_task) = spawn_host_that_answers_one_report().await;
                let config = ShipperConfig {
                    api_url,
                    api_token: Some("fake-device-token".to_string()),
                    machine_name: "fake-machine".to_string(),
                    db_path: Some(temp.path().join("control.sqlite")),
                    ..ShipperConfig::default()
                };
                let reconnect_task = tokio::spawn(run_reconnect_loop(
                    config,
                    new_control_channel_status(),
                    crate::host_link::HostLink::new(),
                ));
                let soon = Duration::from_secs(10);
                let link_up = async || {
                    while !is_linked() {
                        linked().await;
                    }
                };
                tokio::time::timeout(soon, link_up()).await.expect("linked");
                let answer = send_report(report()).await.unwrap();
                assert_eq!(answer["evidence"], "applied");
                assert_eq!(answer["echo"]["version"], "1");

                // The wait ends with the link, long before its own limit, and
                // the next link is announced so the report can go again.
                let started = Instant::now();
                let lost = send_report(report()).await.unwrap_err();
                assert!(lost.contains("closed before it answered"), "{lost}");
                assert!(started.elapsed() < soon);
                tokio::time::timeout(soon, link_up())
                    .await
                    .expect("linked again");

                reconnect_task.abort();
                let _ = reconnect_task.await;
                host_task.abort();
                assert!(!is_linked());
            });
        });
    }

    #[test]
    fn an_agent_another_one_replaced_backs_off_and_asks_to_yield() {
        // Two agents for one machine would otherwise take the control channel
        // from each other on every reconnect, splitting a steer and its
        // follow-up between them.
        let _guard = crate::console_adapter::agent_state_guard();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let empty_path = tempfile::tempdir().unwrap();
        let vars = [
            ("HOME", Some(temp.path().as_os_str())),
            ("LONGHOUSE_HOME", Some(temp.path().as_os_str())),
            ("PATH", Some(empty_path.path().as_os_str())),
        ];
        temp_env::with_vars(vars, || {
            runtime.block_on(async {
                let (api_url, hellos, host_task) = spawn_host_whose_machine_is_taken_once().await;
                let config = ShipperConfig {
                    api_url,
                    api_token: Some("fake-device-token".to_string()),
                    machine_name: "fake-machine".to_string(),
                    db_path: Some(temp.path().join("control.sqlite")),
                    ..ShipperConfig::default()
                };
                let status = new_control_channel_status();
                let reconnect_task = tokio::spawn(run_reconnect_loop(
                    config,
                    status.clone(),
                    crate::host_link::HostLink::new(),
                ));
                let deadline = Instant::now() + Duration::from_secs(5);
                while status.snapshot().last_error_code.as_deref() != Some("device_taken") {
                    assert!(
                        Instant::now() < deadline,
                        "the 4409 close was not read as a taken machine"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                // The ordinary reconnect backoff is one second; a replaced
                // agent must not come straight back and take the channel.
                tokio::time::sleep(Duration::from_millis(1500)).await;
                assert_eq!(
                    hellos.lock().unwrap().len(),
                    1,
                    "the replaced agent reconnected at once"
                );

                let deadline = Instant::now() + Duration::from_secs(5);
                while hellos.lock().unwrap().len() < 2 {
                    assert!(
                        Instant::now() < deadline,
                        "the replaced agent never checked again"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                while hellos.lock().unwrap().len() < 3 {
                    assert!(
                        Instant::now() < deadline,
                        "the model list never followed the hello"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let frames = hellos.lock().unwrap().clone();
                assert_eq!(frames[0]["yield"], false);
                assert_eq!(
                    frames[1]["yield"], true,
                    "the recheck must not take the machine back"
                );
                // The model list is most of a hello's bytes, and the host waits
                // only seconds for one: it follows once the host has answered.
                assert!(frames[1]["supports"].is_array());
                assert!(frames[1].get("provider_models").is_none());
                assert_eq!(frames[2]["type"], "readiness_update");
                assert!(!frames[2]["provider_models"].as_object().unwrap().is_empty());
                reconnect_task.abort();
                host_task.abort();
            });
        });
    }

    #[test]
    fn fresh_control_channel_survives_serving_evidence_from_its_own_host() {
        // engine-compat 2026-12-07 (Release run 47940169637): the first sight
        // of a serving host made every fresh connection drop itself and
        // reconnect, and a send landing in that gap failed "offline".
        let _guard = crate::console_adapter::agent_state_guard();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let empty_path = tempfile::tempdir().unwrap();
        let vars = [
            ("HOME", Some(temp.path().as_os_str())),
            ("LONGHOUSE_HOME", Some(temp.path().as_os_str())),
            ("PATH", Some(empty_path.path().as_os_str())),
            ("LONGHOUSE_CODEX_BIN", None::<&std::ffi::OsStr>),
            ("LONGHOUSE_CLAUDE_BIN", None::<&std::ffi::OsStr>),
            ("LONGHOUSE_OPENCODE_BIN", None::<&std::ffi::OsStr>),
            ("LONGHOUSE_ANTIGRAVITY_BIN", None::<&std::ffi::OsStr>),
            ("LONGHOUSE_CURSOR_BIN", None::<&std::ffi::OsStr>),
            ("LONGHOUSE_PI_BIN", None::<&std::ffi::OsStr>),
            ("LONGHOUSE_OMP_BIN", None::<&std::ffi::OsStr>),
        ];
        temp_env::with_vars(vars, || {
            runtime.block_on(async {
                use std::sync::atomic::Ordering;
                let (api_url, connections, host_task) = spawn_serving_control_host().await;
                let config = ShipperConfig {
                    api_url,
                    api_token: Some("fake-device-token".to_string()),
                    machine_name: "fake-machine".to_string(),
                    db_path: Some(temp.path().join("control.sqlite")),
                    ..ShipperConfig::default()
                };
                let host_link = crate::host_link::HostLink::new();
                let status = new_control_channel_status();
                let reconnect_task = tokio::spawn(run_reconnect_loop(
                    config,
                    status.clone(),
                    host_link.clone(),
                ));
                let deadline = Instant::now() + Duration::from_secs(5);
                while status.snapshot().last_connected_at.is_none() {
                    assert!(Instant::now() < deadline, "control channel never connected");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                // The shipper's HTTP replies report the same host serving.
                host_link.observe_serving_evidence(Some("runtime-a"));
                tokio::time::sleep(Duration::from_millis(1500)).await;
                assert_eq!(
                    connections.load(Ordering::SeqCst),
                    1,
                    "a fresh control channel reconnected on its own host's serving evidence"
                );

                // A different host serving means this socket reached the old one.
                host_link.observe_serving_evidence(Some("runtime-b"));
                let deadline = Instant::now() + Duration::from_secs(5);
                while connections.load(Ordering::SeqCst) < 2 {
                    assert!(
                        Instant::now() < deadline,
                        "control channel did not move to the newly serving Runtime Host"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                reconnect_task.abort();
                host_task.abort();
            });
        });
    }

    async fn spawn_single_http_request_server() -> (String, RecordedHttpRequestRx) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut header_end = None;
            let mut content_length = 0usize;
            loop {
                let mut chunk = [0u8; 1024];
                let read = stream.read(&mut chunk).await.unwrap();
                if read == 0 {
                    break;
                }
                bytes.extend_from_slice(&chunk[..read]);
                if header_end.is_none() {
                    header_end = http_header_end(&bytes);
                    if let Some(end) = header_end {
                        let head = String::from_utf8_lossy(&bytes[..end]);
                        content_length = http_content_length(&head);
                    }
                }
                if let Some(end) = header_end {
                    if bytes.len() >= end + 4 + content_length {
                        break;
                    }
                }
            }
            let request = parse_http_request(&bytes);
            let _ = tx.send(request);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                )
                .await
                .unwrap();
        });
        (format!("http://{addr}"), rx)
    }

    async fn spawn_claude_inject_server() -> (u16, tokio::sync::mpsc::Receiver<RecordedHttpRequest>)
    {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let mut header_end = None;
                    let mut content_length = 0usize;
                    loop {
                        let mut chunk = [0u8; 1024];
                        let read = stream.read(&mut chunk).await.unwrap();
                        if read == 0 {
                            break;
                        }
                        bytes.extend_from_slice(&chunk[..read]);
                        if header_end.is_none() {
                            header_end = http_header_end(&bytes);
                            if let Some(end) = header_end {
                                let head = String::from_utf8_lossy(&bytes[..end]);
                                content_length = http_content_length(&head);
                            }
                        }
                        if let Some(end) = header_end {
                            if bytes.len() >= end + 4 + content_length {
                                break;
                            }
                        }
                    }
                    let request = parse_http_request(&bytes);
                    let _ = tx.send(request).await;
                    stream
                        .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await
                        .unwrap();
                });
            }
        });
        (port, rx)
    }

    fn write_claude_channel_state(home: &Path, session_id: &str, port: u16) {
        let state_path = home
            .join(".claude/channels/longhouse/sessions")
            .join(format!("{session_id}.json"));
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        std::fs::write(
            state_path,
            serde_json::to_vec(&json!({
                "session_id": session_id,
                "provider_session_id": "claude-provider-1",
                "auth_token": "test-channel-token",
                "port": port,
                "claude_pid": 12345,
                "ready": true,
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn http_header_end(bytes: &[u8]) -> Option<usize> {
        bytes.windows(4).position(|window| window == b"\r\n\r\n")
    }

    fn http_content_length(head: &str) -> usize {
        head.lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0)
    }

    fn parse_http_request(bytes: &[u8]) -> RecordedHttpRequest {
        let text = String::from_utf8_lossy(bytes);
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let target = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap()
            .to_string();
        RecordedHttpRequest {
            target,
            body: body.to_string(),
        }
    }

    fn write_opencode_control_state(config_dir: &Path, session_id: &str, server_url: &str) {
        let state_dir = config_dir.join("managed-local").join("opencode-server");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(
            state_dir.join(format!("{session_id}.json")),
            serde_json::to_string(&json!({
                "schema_version": 1,
                "session_id": session_id,
                "provider_session_id": "ses_native",
                "server_url": server_url,
                "cwd": "/tmp/native opencode",
                "username": "opencode",
                "password": "secret-password",
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn control_ws_url_converts_http_and_https() {
        assert_eq!(
            control_ws_url("http://localhost:8000", false).unwrap(),
            "ws://localhost:8000/api/agents/control/ws"
        );
        assert_eq!(
            control_ws_url("https://demo.longhouse.ai/", false).unwrap(),
            "wss://demo.longhouse.ai/api/agents/control/ws"
        );
    }

    #[test]
    fn control_ws_url_allows_plaintext_to_loopback_and_tailscale_only() {
        for (allowed, ws) in [
            ("http://127.0.0.1:8000", "ws://127.0.0.1:8000"),
            ("http://localhost:8000", "ws://localhost:8000"),
            ("http://[::1]:8000", "ws://[::1]:8000"),
            ("http://100.64.0.1:8000/", "ws://100.64.0.1:8000"),
            (
                "http://box.tail1234.ts.net:8000",
                "ws://box.tail1234.ts.net:8000",
            ),
            (
                "http://[fd7a:115c:a1e0::1]:8000",
                "ws://[fd7a:115c:a1e0::1]:8000",
            ),
        ] {
            assert_eq!(
                control_ws_url(allowed, false).unwrap(),
                format!("{ws}/api/agents/control/ws"),
                "{allowed} should be allowed"
            );
        }
        for refused in [
            "http://demo.longhouse.ai",
            "http://100.63.255.255:8000",
            "http://100.128.0.0:8000",
            "http://localhost.attacker.example:8000",
            "http://user@evil.example/",
        ] {
            // Not even the LAN opt-in opens a public address.
            for allow in [false, true] {
                let err = control_ws_url(refused, allow).unwrap_err().to_string();
                assert!(
                    err.contains("Refusing plaintext"),
                    "{refused} should be refused, got: {err}"
                );
            }
        }
    }

    #[test]
    fn control_ws_url_reads_the_scheme_case_insensitively() {
        assert_eq!(
            control_ws_url("HTTP://100.64.0.1:8000", false).unwrap(),
            "ws://100.64.0.1:8000/api/agents/control/ws"
        );
        assert_eq!(
            control_ws_url("Https://demo.longhouse.ai", false).unwrap(),
            "wss://demo.longhouse.ai/api/agents/control/ws"
        );
        assert!(control_ws_url("HTTP://demo.longhouse.ai", false)
            .unwrap_err()
            .to_string()
            .contains("Refusing plaintext"));
    }

    #[test]
    fn control_ws_url_keeps_a_lan_address_behind_the_opt_in() {
        let refused = control_ws_url("http://192.168.1.20:8000", false)
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("--allow-insecure-http"),
            "the refusal must name the opt-in, got: {refused}"
        );
        assert_eq!(
            control_ws_url("http://192.168.1.20:8000", true).unwrap(),
            "ws://192.168.1.20:8000/api/agents/control/ws"
        );
    }

    #[test]
    fn heartbeat_frame_uses_server_schema() {
        assert_eq!(heartbeat_frame(), json!({"type": "heartbeat"}));
    }

    #[test]
    fn readiness_update_is_sent_only_when_capabilities_change() {
        let models = json!({"cursor": {"models": [{"model": "kimi-k3"}]}});
        let signed_out = json!({
            "supports": ["claude.turn_start"],
            "provider_readiness": {"claude": {"state": "not_authenticated"}},
            "provider_models": models,
        });
        let signed_in = json!({
            "supports": ["claude.turn_start"],
            "provider_readiness": {"claude": {"state": "ready", "detail": "max plan"}},
            "provider_models": models,
        });
        let mut switched_model = signed_in.clone();
        switched_model["provider_models"] = json!({"cursor": {"models": [{"model": "grok-4.7"}]}});

        assert_eq!(readiness_update_frame(&signed_out, &signed_out), None);
        assert_eq!(
            readiness_update_frame(&signed_out, &signed_in),
            Some(json!({
                "type": "readiness_update",
                "supports": ["claude.turn_start"],
                "provider_readiness": {"claude": {"state": "ready", "detail": "max plan"}},
                "provider_models": models,
            }))
        );
        assert_eq!(
            readiness_update_frame(&signed_in, &switched_model).unwrap()["provider_models"],
            switched_model["provider_models"]
        );
    }

    #[test]
    fn heartbeat_interval_stays_inside_server_keepalive_window() {
        const {
            assert!(HEARTBEAT_INTERVAL_SECS <= 10);
        }
    }

    #[test]
    fn reconnect_backoff_stays_short_then_backs_off_for_sustained_outages() {
        let short_window = Duration::from_secs(CONTROL_RECONNECT_SHORT_WINDOW_SECS - 1);
        assert_eq!(
            next_reconnect_backoff(Duration::from_secs(4), short_window),
            Duration::from_secs(CONTROL_RECONNECT_SHORT_MAX_BACKOFF_SECS)
        );

        let sustained = Duration::from_secs(CONTROL_RECONNECT_SHORT_WINDOW_SECS + 1);
        assert_eq!(
            next_reconnect_backoff(
                Duration::from_secs(CONTROL_RECONNECT_SHORT_MAX_BACKOFF_SECS),
                sustained
            ),
            Duration::from_secs(CONTROL_RECONNECT_SHORT_MAX_BACKOFF_SECS * 2)
        );
        assert_eq!(
            next_reconnect_backoff(Duration::from_secs(20), sustained),
            Duration::from_secs(CONTROL_RECONNECT_SUSTAINED_MAX_BACKOFF_SECS)
        );
    }

    #[test]
    fn control_channel_status_tracks_connection_state() {
        let _guard = crate::console_adapter::agent_state_guard();
        let status = new_control_channel_status();
        assert!(!status.snapshot().enabled);
        assert_eq!(status.snapshot().status, "disabled");

        status.set_disconnected(
            Some("wss://example.test/api/agents/control/ws"),
            Some("connect_failed"),
            Some("tls handshake failed"),
            Some(4),
        );
        let disconnected = status.snapshot();
        assert!(disconnected.enabled);
        assert_eq!(disconnected.status, "disconnected");
        assert_eq!(
            disconnected.ws_url.as_deref(),
            Some("wss://example.test/api/agents/control/ws")
        );
        assert_eq!(
            disconnected.last_error_code.as_deref(),
            Some("connect_failed")
        );
        assert_eq!(disconnected.supports, control_supports());

        status.set_connected("wss://example.test/api/agents/control/ws");
        let connected = status.snapshot();
        assert_eq!(connected.status, "connected");
        assert_eq!(connected.last_error_code, None);
        assert_eq!(connected.reconnect_backoff_seconds, None);
        assert!(connected.last_connected_at.is_some());
    }

    #[test]
    fn control_channel_keeps_codex_console_and_helm_controls_without_remote_launch() {
        let codex_contract = managed_provider_contract_items()
            .iter()
            .find(|item| item.get("provider").and_then(Value::as_str) == Some("codex"))
            .expect("codex contract exists");
        let supports = codex_contract
            .get("machine_control_supports")
            .and_then(Value::as_array)
            .expect("codex contract has machine_control_supports");
        assert!(supports
            .iter()
            .any(|item| item.as_str() == Some("codex.send")));
        assert!(!supports
            .iter()
            .any(|item| item.as_str() == Some("codex.run_once")));
        assert!(!supports
            .iter()
            .any(|item| item.as_str() == Some("codex.resume_run_once")));
        assert!(supports
            .iter()
            .any(|item| item.as_str() == Some("codex.turn_start")));
        assert!(!supports
            .iter()
            .any(|item| item.as_str() == Some("codex.launch")));
        assert!(!supports
            .iter()
            .any(|item| item.as_str() == Some("codex.continue")));
        assert_eq!(
            codex_contract.get("launch_local").and_then(Value::as_bool),
            Some(true)
        );
    }

    #[test]
    fn control_channel_keeps_claude_helm_controls_without_remote_launch() {
        let claude_contract = managed_provider_contract_items()
            .iter()
            .find(|item| item.get("provider").and_then(Value::as_str) == Some("claude"))
            .expect("claude contract exists");
        let supports = claude_contract
            .get("machine_control_supports")
            .and_then(Value::as_array)
            .expect("claude contract has machine_control_supports");
        assert!(supports
            .iter()
            .any(|item| item.as_str() == Some("claude.send")));
        assert!(supports
            .iter()
            .any(|item| item.as_str() == Some("claude.answer_pause")));
        assert!(!supports
            .iter()
            .any(|item| item.as_str() == Some("claude.launch")));
        assert!(!supports
            .iter()
            .any(|item| item.as_str() == Some("claude.continue")));
        assert_eq!(
            claude_contract.get("can_resume").and_then(Value::as_bool),
            Some(true)
        );
    }

    #[test]
    fn console_turn_provider_admission_covers_every_admitted_console_adapter() {
        for provider in ["codex", "claude", "opencode", "cursor", "pi"] {
            assert!(
                console_turn_provider_supported(provider),
                "{provider} must reach its Console adapter"
            );
        }
        assert!(console_turn_provider_supported("antigravity"));
        assert!(!console_turn_provider_supported("unknown"));
    }

    #[test]
    fn console_provider_uses_the_exact_staged_binary_override() {
        let staged = OsString::from("/provider/codex-1.2.3/codex");
        let resolved = console_provider_binary_with_env("codex", &|name| {
            (name == "LONGHOUSE_CODEX_BIN").then(|| staged.clone())
        });
        assert_eq!(resolved, "/provider/codex-1.2.3/codex");
        assert_eq!(
            console_provider_binary_with_env("codex", &|_| None),
            "codex"
        );

        let staged_claude = OsString::from("/provider/claude-4.5.0/claude-staged");
        let resolved_claude = console_provider_binary_with_env("claude", &|name| {
            (name == "LONGHOUSE_CLAUDE_BIN").then(|| staged_claude.clone())
        });
        assert_eq!(resolved_claude, "/provider/claude-4.5.0/claude-staged");
    }
    #[test]
    fn provider_readiness_snapshot_never_discovers_ambient_provider_clis() {
        let _guard = crate::console_adapter::agent_state_guard();
        let empty_path = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let snapshot = temp_env::with_vars(
            [
                ("PATH", Some(empty_path.path().as_os_str())),
                ("LONGHOUSE_CODEX_BIN", None::<&OsStr>),
                ("LONGHOUSE_CLAUDE_BIN", None::<&OsStr>),
                ("LONGHOUSE_OPENCODE_BIN", None::<&OsStr>),
                ("LONGHOUSE_ANTIGRAVITY_BIN", None::<&OsStr>),
                ("LONGHOUSE_CURSOR_BIN", None::<&OsStr>),
                ("LONGHOUSE_PI_BIN", None::<&OsStr>),
                ("LONGHOUSE_OMP_BIN", None::<&OsStr>),
            ],
            || runtime.block_on(provider_readiness_snapshot()),
        );

        let entries = snapshot.as_object().unwrap();
        assert!(!entries.is_empty());
        assert!(entries
            .values()
            .all(|entry| { entry.get("state").and_then(Value::as_str) == Some("cli_missing") }));
    }

    #[test]
    fn provider_readiness_snapshot_runs_only_an_explicit_binary_override() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let empty_path_entry = temp.path().join("empty");
        let fake_codex = temp.path().join("codex");
        write_test_executable(&fake_codex, "#!/bin/sh\nexit 0\n");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let snapshot = temp_env::with_vars(
            [
                ("PATH", Some(empty_path_entry.as_os_str())),
                ("LONGHOUSE_CODEX_BIN", Some(fake_codex.as_os_str())),
                ("LONGHOUSE_CLAUDE_BIN", None::<&OsStr>),
                ("LONGHOUSE_OPENCODE_BIN", None::<&OsStr>),
                ("LONGHOUSE_ANTIGRAVITY_BIN", None::<&OsStr>),
                ("LONGHOUSE_CURSOR_BIN", None::<&OsStr>),
                ("LONGHOUSE_PI_BIN", None::<&OsStr>),
                ("LONGHOUSE_OMP_BIN", None::<&OsStr>),
            ],
            || runtime.block_on(provider_readiness_snapshot()),
        );

        assert_eq!(snapshot["codex"]["state"], "ready");
        for provider in ["claude", "opencode", "antigravity", "cursor", "pi", "omp"] {
            assert_eq!(snapshot[provider]["state"], "cli_missing", "{provider}");
        }
    }

    /// What each real CLI prints with an empty home (Clifford, 2026-12-27). An
    /// `unknown` agent is still offered, so one that cannot say it is signed out
    /// is offered signed out, and its first turn fails.
    #[test]
    fn every_agent_that_needs_an_account_says_it_is_signed_out() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let clis = [
            (
                "claude",
                "LONGHOUSE_CLAUDE_BIN",
                "echo '{\"loggedIn\": false}'",
            ),
            ("codex", "LONGHOUSE_CODEX_BIN", "exit 1"),
            (
                "cursor",
                "LONGHOUSE_CURSOR_BIN",
                "echo '{\"isAuthenticated\": false}'",
            ),
            ("antigravity", "LONGHOUSE_ANTIGRAVITY_BIN", "exit 1"),
            ("omp", "LONGHOUSE_OMP_BIN", "echo '{\"models\":[]}'"),
            (
                "pi",
                "LONGHOUSE_PI_BIN",
                "echo 'No models available. Use /login'",
            ),
            ("opencode", "LONGHOUSE_OPENCODE_BIN", "exit 1"),
        ];
        let mut env = vec![
            ("CURSOR_API_KEY", None),
            ("CURSOR_AUTH_TOKEN", None),
            ("GEMINI_API_KEY", None),
        ];
        for (provider, var, body) in clis {
            let path = temp.path().join(provider);
            write_test_executable(&path, &format!("#!/bin/sh\n{body}\n"));
            env.push((var, Some(path.into_os_string())));
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let snapshot = temp_env::with_vars(env, || runtime.block_on(provider_readiness_snapshot()));
        for (provider, entry) in snapshot.as_object().unwrap() {
            let expected = if provider == "opencode" {
                "ready"
            } else {
                "not_authenticated"
            };
            assert_eq!(entry["state"], expected, "{provider}");
        }
    }

    #[test]
    fn managed_provider_contract_manifest_includes_operation_evidence() {
        let payload: Value = serde_json::from_str(MANAGED_PROVIDER_CONTRACTS_JSON).unwrap();
        validate_managed_provider_contract_manifest(&payload).unwrap();
        assert_eq!(payload["schema_version"].as_u64(), Some(1));
        let providers = payload["providers"].as_array().unwrap();
        for provider in providers {
            let provider_name = provider["provider"].as_str().unwrap();
            let evidence = provider["operation_evidence"].as_object().unwrap();
            for operation in [
                "launch_local",
                "reattach",
                "send_input",
                "interrupt",
                "steer_active_turn",
                "answer_pause",
                "turn_start",
                "terminate",
                "tail_output",
                "runtime_phase",
                "transcript_binding",
                "fork_thread",
            ] {
                let supported = provider[operation].as_bool().unwrap();
                let level = evidence[operation]["level"].as_str().unwrap();
                assert!(
                    !evidence[operation]["source"]
                        .as_str()
                        .unwrap_or_default()
                        .trim()
                        .is_empty(),
                    "{provider_name}.{operation} missing evidence source"
                );
                assert_eq!(
                    level == "none",
                    !supported,
                    "{provider_name}.{operation} support and evidence level diverged"
                );
            }
        }
    }

    #[test]
    fn managed_provider_contract_manifest_validation_rejects_evidence_drift() {
        let mut payload: Value = serde_json::from_str(MANAGED_PROVIDER_CONTRACTS_JSON).unwrap();
        let first_provider = payload["providers"][0].as_object_mut().unwrap();
        first_provider
            .get_mut("operation_evidence")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert(
                "made_up".to_string(),
                json!({"level": "none", "source": "test"}),
            );

        let error = validate_managed_provider_contract_manifest(&payload).unwrap_err();
        assert!(error.contains("unknown operation_evidence key made_up"));
    }

    #[test]
    fn managed_provider_contract_manifest_rejects_unadmitted_console_support() {
        let mut payload: Value = serde_json::from_str(MANAGED_PROVIDER_CONTRACTS_JSON).unwrap();
        let antigravity = payload["providers"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|provider| provider["provider"] == "antigravity")
            .unwrap();
        // Divergence in either direction is the defect. Asserting it against a
        // provider the engine *does* admit keeps this test honest as providers
        // are promoted: it cannot quietly start passing because the example
        // provider gained a Console adapter.
        assert!(console_turn_provider_supported("antigravity"));
        antigravity["turn_start"] = json!(false);
        // Keep the per-operation support/evidence pair self-consistent so the
        // Console-admission check is the one that fires, not the earlier
        // evidence-level guard.
        antigravity["operation_evidence"]["turn_start"]["level"] = json!("none");

        let error = validate_managed_provider_contract_manifest(&payload).unwrap_err();
        assert!(error.contains("manifest support and real Console admission diverge"));
    }

    #[test]
    fn managed_provider_contract_manifest_rejects_console_control_for_maintenance_tier() {
        let mut payload: Value = serde_json::from_str(MANAGED_PROVIDER_CONTRACTS_JSON).unwrap();
        let codex = payload["providers"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|provider| provider["provider"] == "codex")
            .unwrap();
        codex["support_tier"] = json!("maintenance");

        let error = validate_managed_provider_contract_manifest(&payload).unwrap_err();
        assert!(error.contains("maintenance providers cannot advertise Console control"));
    }

    #[test]
    fn managed_provider_contract_manifest_rejects_invocation_close_without_pending_work() {
        let mut payload: Value = serde_json::from_str(MANAGED_PROVIDER_CONTRACTS_JSON).unwrap();
        let pi = payload["providers"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|provider| provider["provider"] == "pi")
            .unwrap();
        pi["machine_control_supports"]
            .as_array_mut()
            .unwrap()
            .push(json!("pi.invocation_close"));

        let error = validate_managed_provider_contract_manifest(&payload).unwrap_err();
        assert!(error.contains("invocation_close is only admitted"));
    }
    /// Operations the engine routes although the manifest does not advertise
    /// them. Safe in one direction only: the Runtime Host sends a control
    /// command only when the machine advertises it, so an unadvertised path is
    /// never reached. Each entry is a deliberate decision, not drift.
    const DISPATCHED_BUT_UNADVERTISED: &[(&str, &str, &str)] = &[(
        "cursor",
        "turn_steer",
        "cursor_acp steers a running ACP turn, but legacy cursor_print turns cannot and no \
         live cursor-agent proof covers it yet; advertise it once one does",
    )];

    /// One (command, payload) probe per manifest operation, shaped so the real
    /// dispatcher reaches its provider routing and then fails harmlessly: no
    /// session, run or claim exists, cwd does not exist, and PATH is empty.
    fn dispatch_probe(provider: &str, operation: &str) -> Value {
        let session_id = uuid::Uuid::new_v4().to_string();
        let run_id = uuid::Uuid::new_v4().to_string();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let missing_cwd = "/nonexistent/longhouse-dispatch-parity";
        let (command_type, command_id, payload) = match operation {
            "send" => (
                COMMAND_SEND_TEXT,
                uuid::Uuid::new_v4().to_string(),
                json!({"provider": provider, "text": "probe"}),
            ),
            "interrupt" => (
                COMMAND_INTERRUPT,
                uuid::Uuid::new_v4().to_string(),
                json!({"provider": provider}),
            ),
            "steer" => (
                COMMAND_STEER_TEXT,
                uuid::Uuid::new_v4().to_string(),
                json!({"provider": provider, "text": "probe"}),
            ),
            "terminate" => (
                COMMAND_TERMINATE,
                uuid::Uuid::new_v4().to_string(),
                json!({"provider": provider}),
            ),
            "answer_pause" => (
                COMMAND_ANSWER_PAUSE,
                uuid::Uuid::new_v4().to_string(),
                json!({"provider": provider, "request_key": "probe", "provider_request_id": "probe", "decision": "answer"}),
            ),
            "turn_start" => (
                COMMAND_TURN_START,
                run_id.clone(),
                json!({"provider": provider, "run_id": run_id, "thread_id": thread_id, "cwd": missing_cwd}),
            ),
            "turn_steer" => (
                COMMAND_TURN_STEER,
                uuid::Uuid::new_v4().to_string(),
                json!({"provider": provider, "run_id": run_id, "text": "probe"}),
            ),
            "turn_interrupt" => (
                COMMAND_TURN_INTERRUPT,
                uuid::Uuid::new_v4().to_string(),
                json!({"provider": provider, "run_id": run_id, "turn_id": turn_id, "thread_id": thread_id}),
            ),
            "invocation_close" => (
                COMMAND_INVOCATION_CLOSE,
                format!("{run_id}:close"),
                json!({"provider": provider, "run_id": run_id, "thread_id": thread_id, "reason": "user_stop"}),
            ),
            other => panic!("no dispatch probe for manifest operation {other}; add one"),
        };
        json!({
            "command_type": command_type,
            "command_id": command_id,
            "session_id": session_id,
            "payload": payload,
        })
    }

    /// The manifest is the only list of what each provider supports. This
    /// drives the real `execute_command` for every manifest provider and every
    /// operation the manifest knows, and requires the dispatcher to refuse
    /// (`unsupported_command` or `provider_unsupported`) exactly when
    /// `<provider>.<operation>` is undeclared, apart from the documented
    /// `DISPATCHED_BUT_UNADVERTISED` entries.
    #[test]
    fn dispatch_matches_manifest_for_every_provider_operation() {
        let supports = manifest_machine_control_supports();
        let providers: std::collections::BTreeSet<String> = managed_provider_contract_items()
            .iter()
            .filter_map(|contract| contract.get("provider").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        let operations: std::collections::BTreeSet<String> = supports
            .iter()
            .filter_map(|support| support.split_once('.').map(|(_, op)| op.to_string()))
            .collect();
        assert!(!providers.is_empty() && !operations.is_empty());
        for (provider, operation, _reason) in DISPATCHED_BUT_UNADVERTISED {
            assert!(
                !supports.contains(&format!("{provider}.{operation}")),
                "{provider}.{operation} is advertised now; drop it from DISPATCHED_BUT_UNADVERTISED"
            );
        }
        // A private agent state dir and an empty PATH, so no provider binary or
        // real session can be found; handshake waits (Claude channel ready,
        // Antigravity hook claim) are shortened on this thread only.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let empty_path = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut mismatches = Vec::new();
        for provider in &providers {
            for operation in &operations {
                let frame = dispatch_probe(provider, operation);
                let outcome = temp_env::with_vars(
                    [
                        ("LONGHOUSE_HOME", Some(temp.path().as_os_str())),
                        ("HOME", Some(temp.path().as_os_str())),
                        ("PATH", Some(empty_path.path().as_os_str())),
                        ("LONGHOUSE_CODEX_BIN", None::<&std::ffi::OsStr>),
                        ("LONGHOUSE_CLAUDE_BIN", None::<&std::ffi::OsStr>),
                        ("LONGHOUSE_OPENCODE_BIN", None::<&std::ffi::OsStr>),
                        ("LONGHOUSE_ANTIGRAVITY_BIN", None::<&std::ffi::OsStr>),
                        ("LONGHOUSE_CURSOR_BIN", None::<&std::ffi::OsStr>),
                        ("LONGHOUSE_PI_BIN", None::<&std::ffi::OsStr>),
                        ("LONGHOUSE_OMP_BIN", None::<&std::ffi::OsStr>),
                    ],
                    || {
                        crate::control_wait::with_test_control_wait(
                            std::time::Duration::from_millis(50),
                            || runtime.block_on(execute_command(&frame, &ShipperConfig::default())),
                        )
                    },
                );
                let refused = matches!(
                    &outcome,
                    Err(error) if error.code == "unsupported_command" || error.code == "provider_unsupported"
                );
                let declared = supports.contains(&format!("{provider}.{operation}"));
                let exempt = DISPATCHED_BUT_UNADVERTISED
                    .iter()
                    .any(|(p, op, _)| p == provider && op == operation);
                // Declared → must dispatch; undeclared → must refuse, except the
                // documented exemptions, which must still dispatch.
                let expect_refused = !declared && !exempt;
                if refused != expect_refused {
                    mismatches.push(format!(
                        "{provider}.{operation}: declared={declared} refused={refused} ({outcome:?})"
                    ));
                }
            }
        }
        assert!(
            mismatches.is_empty(),
            "dispatch disagrees with the manifest:\n{}",
            mismatches.join("\n")
        );
    }

    #[test]
    fn reducer_control_grants_follow_dispatch_manifest_and_connection_state() {
        assert_eq!(
            granted_control_operations("cursor", true),
            ["interrupt", "send_input", "terminate"]
        );
        // Antigravity grants interrupt, send and terminate: the hook inbox
        // delivers a user turn or a terminate-at-next-boundary interrupt, and
        // the launcher records the process group terminate stops. Steer rides
        // on send_input.
        assert_eq!(
            granted_control_operations("antigravity", true),
            ["interrupt", "send_input", "terminate"]
        );
        // Detached means the hook has not been seen; the grant goes with it.
        assert!(granted_control_operations("antigravity", false).is_empty());
        assert!(granted_control_operations("antigravity", false).is_empty());
        assert!(granted_control_operations("cursor", false).is_empty());
        assert!(granted_control_operations("unknown", true).is_empty());
    }

    #[test]
    fn invocation_close_support_is_limited_to_work_owning_adapters() {
        let supports = manifest_machine_control_supports();
        for provider in ["claude", "codex"] {
            let support = format!("{provider}.invocation_close");
            assert!(supports.contains(&support), "missing {support}");
        }
        for provider in ["antigravity", "cursor", "omp", "opencode", "pi"] {
            let support = format!("{provider}.invocation_close");
            assert!(!supports.contains(&support), "unexpected {support}");
        }
    }

    #[test]
    fn invocation_close_for_unknown_run_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let run_id = uuid::Uuid::new_v4().to_string();
        let session_id = uuid::Uuid::new_v4().to_string();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let frame = json!({
            "command_type": COMMAND_INVOCATION_CLOSE,
            "command_id": format!("{run_id}:close"),
            "session_id": session_id,
            "payload": {
                "provider": "claude",
                "run_id": run_id,
                "thread_id": thread_id,
                "reason": "user_stop",
            }
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = temp_env::with_var("LONGHOUSE_HOME", Some(temp.path()), || {
            runtime.block_on(async {
                execute_command(&frame, &ShipperConfig::default())
                    .await
                    .unwrap()
            })
        });
        assert_eq!(result["closed"], false);
        assert!(result["invocation_id"].is_null());
        assert_eq!(result["stopped"], json!([]));
    }

    struct CloseTestInput;

    impl crate::console_lifecycle::ConsoleInput for CloseTestInput {
        fn send_input<'a>(
            &'a self,
            _text: &'a str,
            _images: &'a [PathBuf],
        ) -> crate::console_lifecycle::InputFuture<'a> {
            Box::pin(async { Ok(()) })
        }

        fn close_input(&self) -> crate::console_lifecycle::InputFuture<'_> {
            Box::pin(async { Ok(()) })
        }
    }

    #[test]
    fn invocation_close_dispatches_to_claude_and_posts_close_snapshot() {
        exercise_claude_invocation_close(false);
    }

    #[test]
    fn invocation_close_outbox_failure_still_closes_and_unregisters() {
        exercise_claude_invocation_close(true);
    }

    fn exercise_claude_invocation_close(outbox_failure: bool) {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        if outbox_failure {
            let agent_dir = temp.path().join("agent");
            std::fs::create_dir_all(&agent_dir).unwrap();
            std::fs::write(agent_dir.join("runtime-events-outbox"), "not a directory").unwrap();
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        temp_env::with_var("LONGHOUSE_HOME", Some(temp.path()), || {
            runtime.block_on(async {
                let mut child = tokio::process::Command::new("sleep")
                    .arg("30")
                    .process_group(0)
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap();
                let pid = child.id().unwrap();
                let process_group_id = i32::try_from(pid).unwrap();
                let child_reaper = tokio::spawn(async move { child.wait().await.unwrap() });
                let run_id = Uuid::new_v4().to_string();
                let session_id = Uuid::new_v4().to_string();
                let thread_id = Uuid::new_v4().to_string();
                let provider_thread_id = Uuid::new_v4().to_string();
                let launch_id = Uuid::new_v4().to_string();
                let registry = default_turn_claim_registry().unwrap();
                registry
                    .claim(&run_id, &session_id, &thread_id, None, None, "claude")
                    .unwrap();
                registry
                    .mark_spawned_invocation(
                        &run_id,
                        pid,
                        process_group_id,
                        crate::turn_claims::process_start_time_for_pid(Some(pid)),
                        CLAUDE_PRINT_ADAPTER,
                        &launch_id,
                        Some(&provider_thread_id),
                        "",
                        "",
                        json!({"transport": "claude_print"}),
                    )
                    .unwrap();
                registry
                    .record_invocation_turn(&run_id, "user", false)
                    .unwrap();
                let pending = crate::console_lifecycle::PendingItem {
                    id: "task-1".to_string(),
                    kind: "monitor".to_string(),
                    status: "running".to_string(),
                    description: Some("watch files".to_string()),
                    ..Default::default()
                };
                registry
                    .record_invocation_pending_items(&run_id, vec![pending.clone()])
                    .unwrap();
                registry
                    .mark_terminal(&run_id, "run_completed", None)
                    .unwrap();
                registry
                    .record_invocation_state(&run_id, "parked", 1)
                    .unwrap();
                let invocation = Arc::new(crate::console_lifecycle::ConsoleInvocation::new(
                    "claude",
                    provider_thread_id,
                    launch_id.clone(),
                    pid,
                    process_group_id,
                    crate::console_lifecycle::TurnBinding {
                        run_id: run_id.clone(),
                        turn_id: None,
                        client_request_id: None,
                        origin: crate::console_lifecycle::TurnOrigin::User,
                    },
                    Arc::new(CloseTestInput),
                ));
                invocation.replace_pending(vec![pending], Vec::new());
                invocation
                    .idle(crate::console_lifecycle::IdleSignal {
                        terminal_state: "run_completed".to_string(),
                        exit_code: Some(0),
                        stderr: None,
                        terminal_reason: None,
                    })
                    .unwrap();
                crate::console_lifecycle::register(invocation).unwrap();
                let frame = json!({
                    "command_type": COMMAND_INVOCATION_CLOSE,
                    "command_id": format!("{run_id}:close"),
                    "session_id": session_id,
                    "payload": {
                        "provider": "claude",
                        "run_id": run_id,
                        "thread_id": thread_id,
                        "reason": "user_stop",
                    }
                });
                assert!(command_requires_restart_fence(&frame));
                let mut config = test_config();
                config.machine_name = "close-test-machine".to_string();
                let result = execute_command(&frame, &config).await.unwrap();
                assert_eq!(result["closed"], true);
                assert_eq!(result["cleanup"], "complete");
                assert!(result.get("error_note").is_none());
                assert_eq!(result["invocation_id"], launch_id);
                assert_eq!(result["stopped"][0]["id"], "task-1");
                assert_eq!(result["stopped"][0]["kind"], "monitor");
                assert_eq!(result["stopped"][0]["description"], "watch files");
                let status = child_reaper.await.unwrap();
                assert!(!status.success());
                let closed_claim = registry.read(&run_id).unwrap();
                assert_eq!(closed_claim.invocation_state.as_deref(), Some("closed"));
                assert_eq!(closed_claim.pending_count, 1);
                assert_eq!(closed_claim.pending_items[0].id, "task-1");
                assert!(crate::console_lifecycle::lookup_launch(&launch_id).is_none());
                assert!(!crate::process_group::group_is_alive(process_group_id));
                let outbox = crate::config::get_agent_runtime_events_outbox_dir().unwrap();
                let retained = closed_claim
                    .invocation_close_event
                    .as_ref()
                    .expect("close event is retained for replay");
                assert_eq!(retained["kind"], "invocation_closed");
                assert_eq!(retained["payload"]["reason"], "user_stop");
                assert!(closed_claim.invocation_close_event_handed_off);
                {
                    let events = crate::execution_journal::captured(&outbox);
                    let closed = events
                        .iter()
                        .find(|event| {
                            event["session_id"] == session_id
                                && event["kind"] == "invocation_closed"
                        })
                        .expect("close event is durable");
                    assert_eq!(closed["payload"]["reason"], "user_stop");
                    assert!(events.iter().any(|event| {
                        event["session_id"] == session_id
                            && event["kind"] == "delegation_signal"
                            && event["payload"]["delegation"]["count"] == 0
                    }));
                }
            });
        });
    }

    #[test]
    fn unsupported_engine_dispatch_paths_stay_unadvertised() {
        let supports = manifest_machine_control_supports();
        for (provider, operation) in [
            ("opencode", "run_once"),
            ("opencode", "resume_run_once"),
            ("opencode", "launch"),
            ("antigravity", "launch"),
            ("claude", "run_once"),
            ("claude", "resume_run_once"),
            ("claude", "launch"),
            ("claude", "continue"),
            ("codex", "terminate"),
            ("codex", "run_once"),
            ("codex", "resume_run_once"),
            ("codex", "launch"),
            ("codex", "continue"),
            ("antigravity", "invocation_close"),
            ("cursor", "invocation_close"),
            ("opencode", "invocation_close"),
            ("pi", "invocation_close"),
        ] {
            let support = format!("{provider}.{operation}");
            assert!(
                !supports.contains(&support),
                "manifest must not advertise unsupported dispatch path {support}"
            );
        }
    }

    #[test]
    fn control_supports_are_gated_by_installed_provider_commands() {
        let unique = format!(
            "lh-control-supports-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();

        fn write_executable(dir: &std::path::Path, name: &str) {
            let path = dir.join(name);
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            #[cfg(unix)]
            {
                let mut perms = std::fs::metadata(&path).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&path, perms).unwrap();
            }
        }

        write_executable(&dir, "opencode");
        let supports = control_supports_for_path_with_env(Some(dir.as_os_str()), &|_| None, true);
        assert_eq!(
            supports,
            vec![
                "archive.backlog_control".to_string(),
                "archive.backlog_control.v2".to_string(),
                "console.turn_steer_attachments".to_string(),
                "provider.models.refresh".to_string(),
                "provider.probe_model".to_string(),
                "workspace.check".to_string(),
                "opencode.send".to_string(),
                "opencode.interrupt".to_string(),
                "opencode.steer".to_string(),
                "opencode.answer_pause".to_string(),
                "opencode.terminate".to_string(),
                "opencode.turn_start".to_string(),
                "opencode.turn_interrupt".to_string(),
                "opencode.turn_steer".to_string(),
                "opencode.archive_resume".to_string(),
            ]
        );

        write_executable(&dir, "longhouse");
        let supports = control_supports_for_path_with_env(Some(dir.as_os_str()), &|_| None, true);
        assert_eq!(
            supports,
            vec![
                "archive.backlog_control".to_string(),
                "archive.backlog_control.v2".to_string(),
                "console.turn_steer_attachments".to_string(),
                "provider.models.refresh".to_string(),
                "provider.probe_model".to_string(),
                "workspace.check".to_string(),
                "opencode.send".to_string(),
                "opencode.interrupt".to_string(),
                "opencode.steer".to_string(),
                "opencode.answer_pause".to_string(),
                "opencode.terminate".to_string(),
                "opencode.turn_start".to_string(),
                "opencode.turn_interrupt".to_string(),
                "opencode.turn_steer".to_string(),
                "opencode.archive_resume".to_string(),
            ]
        );

        write_executable(&dir, "custom-codex");
        let supports = control_supports_for_path_with_env(
            Some(dir.as_os_str()),
            &|name| {
                if name == "LONGHOUSE_CODEX_BIN" {
                    Some(dir.join("custom-codex").into_os_string())
                } else {
                    None
                }
            },
            true,
        );
        assert!(!supports.contains(&"codex.launch".to_string()));
        assert!(!supports.contains(&"codex.continue".to_string()));
        assert!(!supports.contains(&"codex.run_once".to_string()));
        assert!(!supports.contains(&"codex.resume_run_once".to_string()));
        assert!(supports.contains(&"codex.turn_start".to_string()));

        // Capability discovery and Console dispatch resolve the same exact
        // staged Claude executable even though no binary named `claude`
        // exists on PATH.
        write_executable(&dir, "custom-claude");
        let staged_claude = dir.join("custom-claude").into_os_string();
        let env_lookup =
            |name: &str| (name == "LONGHOUSE_CLAUDE_BIN").then(|| staged_claude.clone());
        let supports = control_supports_for_path_with_env(Some(dir.as_os_str()), &env_lookup, true);
        assert!(supports.contains(&"claude.turn_start".to_string()));
        assert_eq!(
            console_provider_binary_with_env("claude", &env_lookup),
            dir.join("custom-claude").to_string_lossy()
        );

        write_executable(&dir, "codex");
        write_executable(&dir, "claude");
        write_executable(&dir, "agy");
        write_executable(&dir, "cursor-agent");
        write_executable(&dir, "pi");
        write_executable(&dir, "omp");
        let supports = control_supports_for_path_with_env(Some(dir.as_os_str()), &|_| None, true);
        let mut expected = vec![
            "archive.backlog_control".to_string(),
            "archive.backlog_control.v2".to_string(),
            "console.turn_steer_attachments".to_string(),
            "provider.models.refresh".to_string(),
            "provider.probe_model".to_string(),
            "workspace.check".to_string(),
        ];
        for contract in managed_provider_contract_items() {
            expected.extend(
                contract
                    .get("machine_control_supports")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string),
            );
            let provider = contract.get("provider").and_then(Value::as_str).unwrap();
            if capabilities::ARCHIVE_RESUME_PROVIDERS.contains(&provider) {
                expected.push(format!("{provider}.archive_resume"));
            }
            if provider == "antigravity" {
                expected.push("session.export_native_state".to_string());
                expected.push("antigravity.native_fork".to_string());
            }
            if crate::sign_in::declared_sign_in(contract).is_some() {
                expected.push(format!("{provider}.sign_in"));
            }
        }
        assert_eq!(supports, expected);
        assert!(supports.contains(&"claude.sign_in".to_string()));
        assert!(supports.contains(&"codex.sign_in".to_string()));
        assert!(!supports.contains(&"codex.launch".to_string()));
        assert!(!supports.contains(&"codex.continue".to_string()));
        assert!(!supports.contains(&"codex.run_once".to_string()));
        assert!(!supports.contains(&"codex.resume_run_once".to_string()));
        assert!(supports.contains(&"codex.turn_start".to_string()));
        assert!(!supports.contains(&"claude.launch".to_string()));
        assert!(!supports.contains(&"claude.continue".to_string()));
        assert!(supports.contains(&"claude.send".to_string()));
        assert!(supports.contains(&"claude.turn_start".to_string()));

        let not_ready = control_supports_for_path_with_env(Some(dir.as_os_str()), &|_| None, false);
        assert!(not_ready.contains(&"claude.send".to_string()));
        assert!(not_ready.contains(&"claude.turn_interrupt".to_string()));
        assert!(!not_ready.contains(&"claude.turn_start".to_string()));
        assert!(!supports.contains(&"opencode.launch".to_string()));
        assert!(supports.contains(&"opencode.terminate".to_string()));
        assert!(supports.contains(&"opencode.turn_start".to_string()));
        assert!(supports.contains(&"antigravity.send".to_string()));
        assert!(supports.contains(&"antigravity.interrupt".to_string()));
        assert!(supports.contains(&"antigravity.steer".to_string()));
        assert!(!supports.contains(&"antigravity.launch".to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handle_command_frame_rejects_missing_command_id() {
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "session_id": "22222222-2222-4222-8222-222222222222",
                "command_type": COMMAND_SEND_TEXT,
                "payload": {"text": "continue"},
            }),
            &mut cache,
            &test_config(),
        )
        .await;

        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "invalid_command");
    }

    #[tokio::test]
    async fn handle_command_frame_rejects_unsupported_command_type() {
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-1",
                "session_id": "22222222-2222-4222-8222-222222222222",
                "command_type": "session.unknown",
                "payload": {},
            }),
            &mut cache,
            &test_config(),
        )
        .await;

        assert_eq!(result["command_id"], "cmd-1");
        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "unsupported_command");
    }

    #[tokio::test]
    async fn handle_command_frame_refuses_a_session_id_that_is_not_a_uuid() {
        // Handlers join the session id onto state directories, so a traversal
        // or any non-UUID shape is refused before a handler sees it.
        for session_id in ["../x", "../../etc/passwd", "a/b", "session-1"] {
            for (provider, command_type) in [
                ("cursor", COMMAND_SEND_TEXT),
                ("opencode", COMMAND_SEND_TEXT),
                ("claude", COMMAND_INTERRUPT),
            ] {
                let mut cache = command_cache();
                let result = handle_command_frame(
                    json!({
                        "type": "command",
                        "command_id": "cmd-traversal",
                        "session_id": session_id,
                        "command_type": command_type,
                        "payload": {"provider": provider, "text": "continue"},
                    }),
                    &mut cache,
                    &test_config(),
                )
                .await;
                assert_eq!(result["ok"], false, "{session_id} {provider}: {result}");
                assert_eq!(
                    result["error"]["code"], "invalid_command",
                    "{session_id} {provider}: {result}"
                );
            }
        }
    }

    #[tokio::test]
    async fn handle_command_frame_rejects_missing_attached_session() {
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-missing-session",
                "session_id": "00000000-0000-4000-8000-00000000dead",
                "command_type": COMMAND_SEND_TEXT,
                "payload": {"text": "continue"},
            }),
            &mut cache,
            &test_config(),
        )
        .await;

        assert_eq!(result["command_id"], "cmd-missing-session");
        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "session_not_attached");
    }

    #[tokio::test]
    async fn handle_command_frame_rejects_turn_interrupt_without_exact_identity() {
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-malformed-turn-interrupt",
                "session_id": "22222222-2222-4222-8222-222222222222",
                "command_type": COMMAND_TURN_INTERRUPT,
                "payload": {
                    "provider": "cursor",
                    "run_id": "run-1",
                },
            }),
            &mut cache,
            &test_config(),
        )
        .await;

        assert_eq!(result["command_id"], "cmd-malformed-turn-interrupt");
        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "invalid_command");
        assert!(result["error"]["message"]
            .as_str()
            .unwrap()
            .contains("payload.turn_id"));
    }

    #[tokio::test]
    async fn handle_command_frame_rejects_malformed_codex_attachments_before_dispatch() {
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-bad-attachments",
                "session_id": "00000000-0000-4000-8000-00000000dead",
                "command_type": COMMAND_SEND_TEXT,
                "payload": {
                    "provider": "codex",
                    "text": "continue",
                    "attachments": [{"id": "not-a-uuid"}],
                },
            }),
            &mut cache,
            &test_config(),
        )
        .await;

        assert_eq!(result["command_id"], "cmd-bad-attachments");
        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "command_failed");
        assert!(result["error"]["message"]
            .as_str()
            .unwrap()
            .contains("attachments[0] is not a valid AttachmentRef"));
    }

    /// Serve `body` for any GET on a loopback port; returns the base URL.
    async fn serve_blob(body: Vec<u8>) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let served = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buffer = [0u8; 2048];
                    let _ = socket.read(&mut buffer).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        (url, hits)
    }

    /// The ref shape `attachment_ref_for_engine` builds on the server.
    fn console_steer_ref(session_id: &str, bytes: &[u8]) -> Value {
        use sha2::{Digest, Sha256};
        let id = uuid::Uuid::new_v4().to_string();
        json!({
            "id": id,
            "mime_type": "image/png",
            "sha256": format!("{:x}", Sha256::digest(bytes)),
            "blob_url": format!("/api/agents/sessions/{session_id}/inputs/1/attachments/{id}/blob"),
        })
    }

    #[test]
    fn engine_advertises_console_turn_steer_attachments_without_any_provider() {
        // The server gates `attachments` on a Console steer behind this string, so
        // it is an engine-level capability, present even with no provider installed.
        let dir = tempfile::tempdir().unwrap();
        let supports =
            control_supports_for_path_with_env(Some(dir.path().as_os_str()), &|_| None, true);
        assert!(
            supports.contains(&"console.turn_steer_attachments".to_string()),
            "{supports:?}"
        );
    }

    #[tokio::test]
    async fn console_steer_refuses_attachments_for_a_provider_without_image_delivery() {
        let session_id = uuid::Uuid::new_v4().to_string();
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-steer-unsupported",
                "session_id": session_id,
                "command_type": COMMAND_TURN_STEER,
                "payload": {
                    "provider": "gemini",
                    "run_id": uuid::Uuid::new_v4().to_string(),
                    "turn_id": uuid::Uuid::new_v4().to_string(),
                    "text": "look",
                    "attachments": [console_steer_ref(&session_id, b"png")],
                },
            }),
            &mut cache,
            &test_config(),
        )
        .await;
        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "attachments_unsupported");
    }

    #[tokio::test]
    async fn console_steer_stages_attachments_before_the_provider_refuses_the_turn() {
        // Claude with no live claim refuses the steer, but only after the images
        // were fetched through the shared Console staging path.
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe { std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse")) };
        let session_id = uuid::Uuid::new_v4().to_string();
        let bytes = b"\x89PNG fake image".to_vec();
        let mut config = test_config();
        let (api_url, hits) = serve_blob(bytes.clone()).await;
        config.api_url = api_url;
        let reference = console_steer_ref(&session_id, &bytes);
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-steer-claude-images",
                "session_id": session_id,
                "command_type": COMMAND_TURN_STEER,
                "payload": {
                    "provider": "claude",
                    "run_id": uuid::Uuid::new_v4().to_string(),
                    "turn_id": uuid::Uuid::new_v4().to_string(),
                    "text": "look",
                    "attachments": [reference],
                },
            }),
            &mut cache,
            &config,
        )
        .await;
        match previous_home {
            Some(value) => unsafe { std::env::set_var("LONGHOUSE_HOME", value) },
            None => unsafe { std::env::remove_var("LONGHOUSE_HOME") },
        }
        assert_eq!(result["ok"], false, "{result}");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "image was not fetched"
        );
        assert_eq!(result["error"]["code"], "turn_not_steerable", "{result}");
    }

    #[tokio::test]
    async fn console_steer_fails_loudly_when_an_attachment_cannot_be_fetched() {
        let session_id = uuid::Uuid::new_v4().to_string();
        let mut config = test_config();
        // Nothing listens here: the fetch fails and the steer must not proceed text-only.
        config.api_url = "http://127.0.0.1:1".to_string();
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-steer-fetch-fails",
                "session_id": session_id,
                "command_type": COMMAND_TURN_STEER,
                "payload": {
                    "provider": "codex",
                    "run_id": uuid::Uuid::new_v4().to_string(),
                    "turn_id": uuid::Uuid::new_v4().to_string(),
                    "text": "look",
                    "attachments": [console_steer_ref(&session_id, b"png")],
                },
            }),
            &mut cache,
            &config,
        )
        .await;
        assert_eq!(result["ok"], false, "{result}");
        assert_ne!(result["error"]["code"], "turn_not_steerable", "{result}");
    }

    #[tokio::test]
    async fn handle_command_frame_returns_cached_result_for_duplicate_command_id() {
        let mut cache = command_cache();
        let first = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-duplicate",
                "session_id": "22222222-2222-4222-8222-222222222222",
                "command_type": "session.unknown",
                "payload": {},
            }),
            &mut cache,
            &test_config(),
        )
        .await;
        let second = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-duplicate",
                "session_id": "00000000-0000-4000-8000-00000000dead",
                "command_type": COMMAND_SEND_TEXT,
                "payload": {"text": "continue"},
            }),
            &mut cache,
            &test_config(),
        )
        .await;

        assert_eq!(first, second);
        assert_eq!(second["error"]["code"], "unsupported_command");
    }

    #[tokio::test]
    async fn handle_command_frame_routes_claude_control_natively() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let (port, mut rx) = spawn_claude_inject_server().await;
        let session_id = "11111111-1111-4111-8111-111111111111";
        write_claude_channel_state(temp.path(), session_id, port);

        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", temp.path().as_os_str());
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-claude-send",
                "session_id": session_id,
                "command_type": COMMAND_SEND_TEXT,
                "payload": {"provider": "claude", "text": "hello"},
            }),
            &mut cache,
            &test_config(),
        )
        .await;
        assert_eq!(result["ok"], true);
        assert_eq!(result["result"]["provider"], "claude");
        assert_eq!(result["result"]["transport"], "claude_channel_bridge");
        let request = rx.recv().await.unwrap();
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(request.target, "/inject");
        assert_eq!(body["content"], "hello");
        assert_eq!(body["meta"]["from"], "session-owner");
        assert_eq!(body["meta"]["longhouse_session_id"], session_id);

        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-claude-steer",
                "session_id": session_id,
                "command_type": COMMAND_STEER_TEXT,
                "payload": {"provider": "claude", "text": "course correct"},
            }),
            &mut cache,
            &test_config(),
        )
        .await;
        // No turn is running, so the steer is refused with turn_ended (the
        // Runtime Host offers "queue instead"), never injected as a message.
        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "turn_ended");
        assert!(
            rx.try_recv().is_err(),
            "a refused steer must not reach the channel"
        );

        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-claude-answer-pause",
                "session_id": session_id,
                "command_type": COMMAND_ANSWER_PAUSE,
                "payload": {
                    "provider": "claude",
                    "request_key": "pause-key",
                    "message": "Use the smaller plan",
                },
            }),
            &mut cache,
            &test_config(),
        )
        .await;
        // No mod holds a question open: an answer could only be a chat
        // message, which cannot close Claude's dialog, so it is refused.
        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "question_not_answerable");
        assert!(
            rx.try_recv().is_err(),
            "a pause answer must never reach the channel as a message"
        );

        if let Some(value) = old_home {
            std::env::set_var("HOME", value);
        } else {
            std::env::remove_var("HOME");
        }
    }

    #[tokio::test]
    async fn handle_command_frame_routes_antigravity_send_through_the_hook_inbox() {
        // Antigravity Helm send no longer subprocesses to the (nonexistent)
        // `longhouse antigravity-channel send` CLI. The engine writes the
        // hook-inbox message file directly (see antigravity_channel_control.rs)
        // and waits for the shipped hook to claim it. This test plays the
        // hook's part: it watches for the queued message and drops a claim
        // receipt, then asserts the command surfaces that claim.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("LONGHOUSE_HOME");
        std::env::set_var("LONGHOUSE_HOME", temp.path());

        let session_id = "22222222-2222-4222-8222-222222222222";
        let inbox_dir = temp
            .path()
            .join("managed-local")
            .join("antigravity")
            .join("inbox")
            .join(session_id);

        let claimer = tokio::spawn({
            let inbox_dir = inbox_dir.clone();
            async move {
                let message_path = loop {
                    if let Ok(entries) = std::fs::read_dir(&inbox_dir) {
                        if let Some(entry) = entries
                            .filter_map(|entry| entry.ok())
                            .find(|entry| entry.file_name().to_string_lossy().starts_with("msg-"))
                        {
                            break entry.path();
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                };
                let message_id = message_path
                    .file_stem()
                    .unwrap()
                    .to_string_lossy()
                    .strip_prefix("msg-")
                    .unwrap()
                    .to_string();
                let claimed_dir = inbox_dir.join("claimed");
                std::fs::create_dir_all(&claimed_dir).unwrap();
                std::fs::write(
                    claimed_dir.join(format!("claimed-msg-{message_id}.json")),
                    serde_json::to_vec(&json!({
                        "id": message_id,
                        "claimed_at": "2026-01-01T00:00:00.000000Z",
                    }))
                    .unwrap(),
                )
                .unwrap();
            }
        });

        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-antigravity-send",
                "session_id": session_id,
                "command_type": COMMAND_SEND_TEXT,
                "payload": {"provider": "antigravity", "text": "hello"},
            }),
            &mut cache,
            &test_config(),
        )
        .await;
        claimer.await.unwrap();

        if let Some(value) = old_home {
            std::env::set_var("LONGHOUSE_HOME", value);
        } else {
            std::env::remove_var("LONGHOUSE_HOME");
        }

        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["result"]["transport"], "antigravity_hook_inbox");
        assert_eq!(
            result["result"]["claimed_at"], "2026-01-01T00:00:00.000000Z",
            "{result}"
        );
    }

    #[tokio::test]
    async fn handle_command_frame_routes_antigravity_steer_through_the_hook_inbox() {
        // Helm steer is the same hook inbox as send, queued with a steer
        // intent: agy's PreInvocation hook claims it after the tool call in
        // flight. This test plays the hook, records what it claimed, and checks
        // the message the engine queued.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("LONGHOUSE_HOME");
        std::env::set_var("LONGHOUSE_HOME", temp.path());
        let session_id = "33333333-3333-4333-8333-333333333333";
        let inbox_dir = temp
            .path()
            .join("managed-local")
            .join("antigravity")
            .join("inbox")
            .join(session_id);
        let claimer = tokio::spawn({
            let inbox_dir = inbox_dir.clone();
            async move {
                let message_path = loop {
                    if let Ok(entries) = std::fs::read_dir(&inbox_dir) {
                        if let Some(entry) = entries
                            .filter_map(|entry| entry.ok())
                            .find(|entry| entry.file_name().to_string_lossy().starts_with("msg-"))
                        {
                            break entry.path();
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                };
                let queued: Value =
                    serde_json::from_slice(&std::fs::read(&message_path).unwrap()).unwrap();
                let message_id = queued["id"].as_str().unwrap().to_string();
                let claimed_dir = inbox_dir.join("claimed");
                std::fs::create_dir_all(&claimed_dir).unwrap();
                std::fs::write(
                    claimed_dir.join(format!("claimed-msg-{message_id}.json")),
                    serde_json::to_vec(&json!({
                        "id": message_id,
                        "claimed_at": "2026-01-01T00:00:00.000000Z",
                    }))
                    .unwrap(),
                )
                .unwrap();
                queued
            }
        });
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-antigravity-steer-hook",
                "session_id": session_id,
                "command_type": COMMAND_STEER_TEXT,
                "payload": {"provider": "antigravity", "text": "change course"},
            }),
            &mut cache,
            &test_config(),
        )
        .await;
        let queued = claimer.await.unwrap();
        if let Some(value) = old_home {
            std::env::set_var("LONGHOUSE_HOME", value);
        } else {
            std::env::remove_var("LONGHOUSE_HOME");
        }
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["result"]["transport"], "antigravity_hook_inbox");
        assert_eq!(queued["intent"], "steer");
        assert_eq!(queued["text"], "change course");
    }

    /// Continuing a second account's session on the default one would send its
    /// history there and bill the turn to it.
    #[test]
    fn a_turn_for_a_second_accounts_session_is_refused_with_its_own_command() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::TempDir::new().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let day = home.join(".codex-work/sessions/2026/12/21");
        std::fs::create_dir_all(&day).unwrap();
        let native_id = "0199c0de-0000-7000-8000-000000000001";
        std::fs::write(day.join(format!("rollout-2026-{native_id}.jsonl")), "{}\n").unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        temp_env::with_vars(
            [
                ("HOME", Some(home.clone())),
                ("LONGHOUSE_HOME", Some(home.join(".longhouse"))),
                ("CODEX_HOME", None),
                ("CLAUDE_CONFIG_DIR", None),
            ],
            || {
                for field in ["resume_provider_thread_id", "fork_from_provider_thread_id"] {
                    let run_id = Uuid::new_v4().to_string();
                    let mut payload = json!({
                        "provider": "codex",
                        "thread_id": Uuid::new_v4().to_string(),
                        "run_id": run_id,
                        "cwd": home,
                        "message": "go on",
                    });
                    payload[field] = json!(native_id);
                    let response = runtime.block_on(handle_command_frame(
                        json!({
                            "type": "command",
                            "command_id": run_id,
                            "session_id": Uuid::new_v4().to_string(),
                            "command_type": COMMAND_TURN_START,
                            "payload": payload,
                        }),
                        &mut command_cache(),
                        &test_config(),
                    ));
                    assert_eq!(response["ok"], false, "{field}: {response}");
                    let text = response.to_string();
                    assert!(text.contains("session_on_other_account"), "{field}: {text}");
                    assert!(
                        text.contains(&format!("codex resume {native_id}")),
                        "{field}: {text}"
                    );
                }
            },
        );
    }

    #[tokio::test]
    async fn handle_command_frame_routes_opencode_send_through_native_control() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::TempDir::new().unwrap();
        let empty_path = temp.path().join("empty-path");
        let config_dir = temp.path().join("claude-config");
        std::fs::create_dir_all(&empty_path).unwrap();
        let (server_url, request_rx) = spawn_single_http_request_server().await;
        let session_id = "11111111-1111-4111-8111-111111111111";
        write_opencode_control_state(&config_dir, session_id, &server_url);

        let old_path = std::env::var_os("PATH");
        let old_claude_config_dir = std::env::var_os("CLAUDE_CONFIG_DIR");
        std::env::set_var("PATH", empty_path.as_os_str());
        std::env::set_var("CLAUDE_CONFIG_DIR", config_dir.as_os_str());
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-opencode-native-send",
                "session_id": session_id,
                "command_type": COMMAND_SEND_TEXT,
                "payload": {"provider": "opencode", "text": "hello native"},
            }),
            &mut cache,
            &test_config(),
        )
        .await;
        if let Some(value) = old_path {
            std::env::set_var("PATH", value);
        } else {
            std::env::remove_var("PATH");
        }
        if let Some(value) = old_claude_config_dir {
            std::env::set_var("CLAUDE_CONFIG_DIR", value);
        } else {
            std::env::remove_var("CLAUDE_CONFIG_DIR");
        }

        assert_eq!(result["ok"], true);
        assert_eq!(result["result"]["provider"], "opencode");
        assert_eq!(result["result"]["transport"], "opencode_server_bridge");
        assert_eq!(result["result"]["provider_session_id"], "ses_native");
        let request = request_rx.await.unwrap();
        assert_eq!(
            request.target,
            "/session/ses_native/prompt_async?directory=%2Ftmp%2Fnative+opencode"
        );
        let body = serde_json::from_str::<Value>(&request.body).unwrap();
        assert_eq!(body["parts"][0]["text"], "hello native");
        // The send names its text part, so its result names the row it becomes.
        let part_id = body["parts"][0]["id"].as_str().unwrap();
        assert_eq!(
            result["result"]["transcript_event_id"],
            crate::opencode_db::stable_event_uuid("ses_native", part_id, "text")
        );
    }

    #[tokio::test]
    async fn handle_command_frame_routes_opencode_steer_through_native_control() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::TempDir::new().unwrap();
        let empty_path = temp.path().join("empty-path");
        let config_dir = temp.path().join("claude-config");
        std::fs::create_dir_all(&empty_path).unwrap();
        let (server_url, request_rx) = spawn_single_http_request_server().await;
        let session_id = "11111111-1111-4111-8111-111111111111";
        write_opencode_control_state(&config_dir, session_id, &server_url);

        let old_path = std::env::var_os("PATH");
        let old_claude_config_dir = std::env::var_os("CLAUDE_CONFIG_DIR");
        std::env::set_var("PATH", empty_path.as_os_str());
        std::env::set_var("CLAUDE_CONFIG_DIR", config_dir.as_os_str());
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-opencode-native-steer",
                "session_id": session_id,
                "command_type": COMMAND_STEER_TEXT,
                "payload": {"provider": "opencode", "text": "change course"},
            }),
            &mut cache,
            &test_config(),
        )
        .await;
        if let Some(value) = old_path {
            std::env::set_var("PATH", value);
        } else {
            std::env::remove_var("PATH");
        }
        if let Some(value) = old_claude_config_dir {
            std::env::set_var("CLAUDE_CONFIG_DIR", value);
        } else {
            std::env::remove_var("CLAUDE_CONFIG_DIR");
        }

        assert_eq!(result["ok"], true);
        assert_eq!(result["result"]["provider"], "opencode");
        assert_eq!(result["result"]["transport"], "opencode_server_bridge");
        assert_eq!(result["result"]["provider_session_id"], "ses_native");
        let request = request_rx.await.unwrap();
        assert_eq!(
            request.target,
            "/session/ses_native/prompt_async?directory=%2Ftmp%2Fnative+opencode"
        );
        let body = serde_json::from_str::<Value>(&request.body).unwrap();
        assert_eq!(body["parts"][0]["type"], "text");
        assert_eq!(body["parts"][0]["text"], "change course");
        assert!(body["parts"][0]["id"].as_str().unwrap().starts_with("prt_"));
    }

    #[tokio::test]
    async fn handle_command_frame_routes_opencode_interrupt_through_native_control() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::TempDir::new().unwrap();
        let empty_path = temp.path().join("empty-path");
        let config_dir = temp.path().join("claude-config");
        std::fs::create_dir_all(&empty_path).unwrap();
        let (server_url, request_rx) = spawn_single_http_request_server().await;
        let session_id = "11111111-1111-4111-8111-111111111111";
        write_opencode_control_state(&config_dir, session_id, &server_url);

        let old_path = std::env::var_os("PATH");
        let old_claude_config_dir = std::env::var_os("CLAUDE_CONFIG_DIR");
        std::env::set_var("PATH", empty_path.as_os_str());
        std::env::set_var("CLAUDE_CONFIG_DIR", config_dir.as_os_str());
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-opencode-native-interrupt",
                "session_id": session_id,
                "command_type": COMMAND_INTERRUPT,
                "payload": {"provider": "opencode"},
            }),
            &mut cache,
            &test_config(),
        )
        .await;
        if let Some(value) = old_path {
            std::env::set_var("PATH", value);
        } else {
            std::env::remove_var("PATH");
        }
        if let Some(value) = old_claude_config_dir {
            std::env::set_var("CLAUDE_CONFIG_DIR", value);
        } else {
            std::env::remove_var("CLAUDE_CONFIG_DIR");
        }

        assert_eq!(result["ok"], true);
        assert_eq!(result["result"]["provider"], "opencode");
        assert_eq!(result["result"]["transport"], "opencode_server_bridge");
        assert_eq!(result["result"]["provider_session_id"], "ses_native");
        let request = request_rx.await.unwrap();
        assert_eq!(
            request.target,
            "/session/ses_native/abort?directory=%2Ftmp%2Fnative+opencode"
        );
        assert!(request.body.is_empty());
    }

    #[tokio::test]
    async fn handle_command_frame_routes_opencode_terminate_through_native_control() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::TempDir::new().unwrap();
        let empty_path = temp.path().join("empty-path");
        let config_dir = temp.path().join("claude-config");
        std::fs::create_dir_all(&empty_path).unwrap();
        let session_id = "11111111-1111-4111-8111-111111111111";
        write_opencode_control_state(&config_dir, session_id, "http://127.0.0.1:12345");

        let old_path = std::env::var_os("PATH");
        let old_claude_config_dir = std::env::var_os("CLAUDE_CONFIG_DIR");
        std::env::set_var("PATH", empty_path.as_os_str());
        std::env::set_var("CLAUDE_CONFIG_DIR", config_dir.as_os_str());
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-opencode-native-terminate",
                "session_id": session_id,
                "command_type": COMMAND_TERMINATE,
                "payload": {"provider": "opencode"},
            }),
            &mut cache,
            &test_config(),
        )
        .await;
        if let Some(value) = old_path {
            std::env::set_var("PATH", value);
        } else {
            std::env::remove_var("PATH");
        }
        if let Some(value) = old_claude_config_dir {
            std::env::set_var("CLAUDE_CONFIG_DIR", value);
        } else {
            std::env::remove_var("CLAUDE_CONFIG_DIR");
        }

        assert_eq!(result["ok"], true);
        assert_eq!(result["result"]["provider"], "opencode");
        assert_eq!(result["result"]["transport"], "opencode_server_bridge");
        assert_eq!(result["result"]["pid"], Value::Null);
        assert_eq!(result["result"]["stopped"], false);
    }

    #[tokio::test]
    async fn handle_command_frame_rejects_non_opencode_terminate() {
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-codex-terminate",
                "session_id": "11111111-1111-4111-8111-111111111111",
                "command_type": COMMAND_TERMINATE,
                "payload": {"provider": "codex"},
            }),
            &mut cache,
            &test_config(),
        )
        .await;

        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "unsupported_command");
    }

    #[test]
    fn completed_command_cache_evicts_oldest_result() {
        let mut cache = CompletedCommandCache::new(1, Duration::from_secs(60));
        cache.insert("cmd-1".to_string(), json!({"command_id": "cmd-1"}));
        cache.insert("cmd-2".to_string(), json!({"command_id": "cmd-2"}));

        assert_eq!(cache.get("cmd-1"), None);
        assert_eq!(cache.get("cmd-2").unwrap()["command_id"], "cmd-2");
    }

    #[tokio::test]
    async fn restart_fence_returns_indeterminate_instead_of_replaying_accepted_control() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("longhouse-shipper.db");
        let command_id = "managed-control:session-1:session.send_text:req-1";
        let frame = json!({
            "type": "command",
            "command_id": command_id,
            "session_id": "session-1",
            "command_type": COMMAND_SEND_TEXT,
            "payload": {
                "provider": "codex",
                "text": "continue",
                "longhouse_control_grant": {
                    "lease_generation": "lease-generation-1",
                    "run_id": "run-1",
                    "connection_id": "connection-1"
                }
            }
        });
        let identity = command_receipt_identity(&frame, command_id);
        let store = Arc::new(DurableCommandReceiptStore::for_db_path(&db_path));
        assert!(matches!(
            store.claim(&identity).unwrap(),
            DurableCommandReceiptOutcome::Claimed
        ));
        drop(store);

        // Reopening the store models an engine restart. The accepted boundary
        // is durable even though no provider side effect is run by this test.
        let restarted_store = Arc::new(DurableCommandReceiptStore::for_db_path(&db_path));
        let mut cache = command_cache().with_durable_receipts(Some(restarted_store));
        let result = handle_command_frame(frame, &mut cache, &test_config()).await;

        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "command_indeterminate");
    }

    #[tokio::test]
    async fn restart_fence_covers_accepted_console_turn_interrupt() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("longhouse-shipper.db");
        let command_id = "run-1:interrupt";
        let frame = json!({
            "type": "command",
            "command_id": command_id,
            "session_id": "session-1",
            "command_type": COMMAND_TURN_INTERRUPT,
            "payload": {
                "provider": "claude",
                "run_id": "run-1",
                "turn_id": "turn-1",
                "thread_id": "thread-1"
            }
        });
        let identity = command_receipt_identity(&frame, command_id);
        let store = Arc::new(DurableCommandReceiptStore::for_db_path(&db_path));
        assert!(matches!(
            store.claim(&identity).unwrap(),
            DurableCommandReceiptOutcome::Claimed
        ));
        drop(store);

        // Console turn interrupts reuse run_id:interrupt after a reconnect. The
        // durable acceptance boundary must win over a replay after restart.
        let restarted_store = Arc::new(DurableCommandReceiptStore::for_db_path(&db_path));
        let mut cache = command_cache().with_durable_receipts(Some(restarted_store));
        let result = handle_command_frame(frame, &mut cache, &test_config()).await;

        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "command_indeterminate");
    }

    #[tokio::test]
    async fn retired_session_run_once_command_is_rejected() {
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-run-once-retired",
                "session_id": "00000000-0000-0000-0000-000000000101",
                "command_type": "session.run_once",
                "payload": {
                    "provider": "codex",
                    "cwd": "/tmp",
                    "run_id": "00000000-0000-0000-0000-000000000201",
                    "initial_prompt": "do it",
                },
            }),
            &mut cache,
            &test_config(),
        )
        .await;

        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "unsupported_command");
    }

    #[tokio::test]
    async fn session_launch_is_unsupported_command() {
        let mut cache = command_cache();
        let result = handle_command_frame(
            json!({
                "type": "command",
                "command_id": "cmd-launch-removed",
                "session_id": "00000000-0000-0000-0000-000000000001",
                "command_type": COMMAND_LAUNCH,
                "payload": {
                    "provider": "codex",
                    "cwd": "/tmp",
                },
            }),
            &mut cache,
            &test_config(),
        )
        .await;

        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "unsupported_command");
        assert!(result["error"]["message"]
            .as_str()
            .unwrap()
            .contains(COMMAND_LAUNCH));
    }

    #[test]
    fn opencode_console_turn_start_runs_an_owned_server_and_resumes_the_native_session() {
        let _guard = crate::console_adapter::agent_state_guard();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let temp = tempfile::TempDir::new().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let fake = temp.path().join("opencode");
        write_test_executable(&fake, crate::opencode_run::fake_server::SCRIPT);
        let requests = temp.path().join("requests.log");
        let longhouse_home = temp.path().join("longhouse");
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let native = crate::opencode_run::fake_server::SESSION;

        let vars = vec![
            (
                "LONGHOUSE_HOME".to_string(),
                Some(longhouse_home.display().to_string()),
            ),
            (
                "LONGHOUSE_OPENCODE_BIN".to_string(),
                Some(fake.display().to_string()),
            ),
            (
                "OPENCODE_FAKE_LOG".to_string(),
                Some(requests.display().to_string()),
            ),
        ];
        temp_env::with_vars(vars, || {
            let run_turn = |resume: Option<&str>| {
                let run_id = Uuid::new_v4().to_string();
                let mut payload = json!({
                    "provider": "opencode",
                    "thread_id": thread_id,
                    "turn_id": Uuid::new_v4().to_string(),
                    "run_id": run_id,
                    "client_request_id": format!("request-{run_id}"),
                    "cwd": workspace,
                    "message": "reply once",
                    "permission_mode": "bypass",
                });
                if let Some(provider_thread_id) = resume {
                    payload["resume_provider_thread_id"] = json!(provider_thread_id);
                }
                let mut cache = command_cache();
                let response = runtime.block_on(handle_command_frame(
                    json!({
                        "type": "command",
                        "command_id": run_id,
                        "session_id": session_id,
                        "command_type": COMMAND_TURN_START,
                        "payload": payload,
                    }),
                    &mut cache,
                    &test_config(),
                ));
                assert_eq!(response["ok"], true, "{response}");
                // A server the engine owns, never a `run` and never a session flag.
                let argv = response["result"]["argv"].as_array().unwrap();
                assert!(argv.iter().any(|value| value == "serve"));
                assert!(!argv.iter().any(|value| {
                    matches!(
                        value.as_str(),
                        Some("run" | "--auto" | "--session" | "--attach" | "--continue")
                    )
                }));
                let deadline = std::time::Instant::now() + Duration::from_secs(20);
                loop {
                    let claim = crate::turn_claims::default_registry()
                        .unwrap()
                        .read(&run_id)
                        .unwrap();
                    if claim.state == "terminal" {
                        assert_eq!(claim.provider_thread_id.as_deref(), Some(native));
                        assert_eq!(claim.result.unwrap()["terminal_state"], "run_completed");
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "OpenCode fake turn timed out"
                    );
                    runtime.block_on(async { tokio::time::sleep(Duration::from_millis(20)).await });
                }
                response
            };

            let created = |log: &Path| {
                std::fs::read_to_string(log)
                    .unwrap_or_default()
                    .lines()
                    .filter(|line| *line == "POST /session")
                    .count()
            };
            run_turn(None);
            assert_eq!(created(&requests), 1);
            run_turn(Some(native));
            // The resume turn looked the session up and did not create another.
            assert_eq!(created(&requests), 1);
            assert!(std::fs::read_to_string(&requests)
                .unwrap()
                .lines()
                .any(|line| line == format!("GET /session/{native}")));
        });
    }

    #[test]
    fn antigravity_console_claim_survives_dispatch_and_recovers_its_native_source() {
        let _guard_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let longhouse_home = temp.path().join("longhouse");
        let native_id = Uuid::new_v4().to_string();
        let session_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let transcript = home
            .join(".gemini/antigravity-cli/brain")
            .join(&native_id)
            .join(".system_generated/logs/transcript_full.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let fake = temp.path().join("agy");
        write_test_executable(
            &fake,
            &format!(
                r#"#!/usr/bin/env python3
# A one-turn `agy acp`: answers the handshake and one prompt, then exits the
# way a turn-scoped process does once its monitor has gone.
import json, pathlib, sys
assert sys.argv[1:] == ["acp", "--dangerously-skip-permissions"], sys.argv
transcript = pathlib.Path("{transcript}")
def out(value):
    sys.stdout.write(json.dumps(value) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    message = json.loads(line)
    method, mid = message.get("method"), message.get("id")
    if method == "initialize":
        out({{"jsonrpc": "2.0", "id": mid, "result": {{"protocolVersion": 1}}}})
    elif method == "session/new":
        transcript.write_text(json.dumps({{"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "created_at": "2026-09-06T22:07:35Z", "content": "hello"}}) + "\n")
        out({{"jsonrpc": "2.0", "id": mid, "result": {{"sessionId": "{native_id}"}}}})
    elif method == "session/prompt":
        out({{"jsonrpc": "2.0", "id": mid, "result": {{"stopReason": "end_turn", "usage": {{"inputTokens": 1}}}}}})
        break
"#,
                transcript = transcript.display(),
                native_id = native_id,
            ),
        );
        let db_path = temp.path().join("state.db");
        crate::state::db::open_db(Some(&db_path)).unwrap();
        let mut config = test_config();
        config.db_path = Some(db_path.clone());
        temp_env::with_vars(
            [
                ("HOME", Some(home.as_os_str())),
                ("LONGHOUSE_HOME", Some(longhouse_home.as_os_str())),
                ("LONGHOUSE_ANTIGRAVITY_BIN", Some(fake.as_os_str())),
            ],
            || {
                // A current-thread runtime returns from dispatch before the spawned
                // monitor is polled. Dropping it models losing the engine monitor,
                // while the provider's structured stdout survives.
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let mut cache = command_cache();
                let response = runtime.block_on(handle_command_frame(
                    json!({
                        "type": "command",
                        "command_id": run_id,
                        "session_id": session_id,
                        "command_type": COMMAND_TURN_START,
                        "payload": {
                            "provider": "antigravity",
                            "thread_id": Uuid::new_v4().to_string(),
                            "run_id": run_id,
                            "cwd": temp.path(),
                            "message": "reply once",
                            "permission_mode": "bypass"
                        }
                    }),
                    &mut cache,
                    &config,
                ));
                assert_eq!(response["ok"], true, "{response}");
                let registry = crate::turn_claims::default_registry().unwrap();
                let claim = registry.read(&run_id).unwrap();
                assert_eq!(claim.adapter.as_deref(), Some(ANTIGRAVITY_ACP_ADAPTER));
                let pid = claim.pid.unwrap() as i32;
                let mut status = 0;
                assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
                assert!(libc::WIFEXITED(status));
                assert_eq!(libc::WEXITSTATUS(status), 0);
                drop(runtime);
                assert_eq!(registry.read(&run_id).unwrap().state, "spawned");

                let recovered = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                // Older dispatchers mislabeled this exact provider invocation as
                // codex_exec. Codex recovery must not settle another provider, and
                // Antigravity must recognize its recorded transport on recovery.
                registry
                    .mark_spawned(
                        &run_id,
                        claim.pid,
                        claim.process_group_id,
                        claim.process_start_time,
                        "codex_exec",
                        claim.result.unwrap(),
                    )
                    .unwrap();
                recovered
                    .block_on(crate::codex_exec::recover_codex_exec_turns(
                        "test-machine",
                        Some(db_path.clone()),
                    ))
                    .unwrap();
                assert_eq!(registry.read(&run_id).unwrap().state, "spawned");
                recovered
                    .block_on(crate::antigravity_acp::recover_antigravity_acp_turns(
                        "test-machine",
                        Some(db_path.clone()),
                    ))
                    .unwrap();
                let settled = registry.read(&run_id).unwrap();
                assert_eq!(settled.state, "terminal");
                assert_eq!(settled.result.unwrap()["terminal_state"], "run_completed");
                assert_eq!(
                    settled.provider_thread_id.as_deref(),
                    Some(native_id.as_str())
                );
                // The launcher's durable authority is the claim file; the
                // database binding is the daemon's projection of it. Assert the
                // end state discovery actually reads, through the real
                // projection, rather than a binding written by the launcher.
                let claim = crate::managed_source_claim::read_claim(&session_id)
                    .unwrap()
                    .expect("recovery confirms the source claim");
                assert_eq!(claim.native_session_id.as_deref(), Some(native_id.as_str()));
                crate::managed_source_claim::project_claims(&db_path).unwrap();
                let conn = crate::state::db::open_db(Some(&db_path)).unwrap();
                assert_eq!(
                    crate::state::session_binding::SessionBinding::new(&conn)
                        .get_for_provider(
                            &std::fs::canonicalize(&transcript)
                                .unwrap()
                                .to_string_lossy(),
                            "antigravity"
                        )
                        .unwrap(),
                    Some(session_id.clone()),
                );
            },
        );
    }

    #[test]
    fn claude_console_turn_start_is_bounded_bound_and_natively_resumable() {
        let _guard = crate::console_adapter::agent_state_guard();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let temp = tempfile::TempDir::new().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let args_path = temp.path().join("claude-args.txt");
        let env_path = temp.path().join("claude-env.txt");
        let prompt_path = temp.path().join("claude-prompt.json");
        let fake = temp.path().join("claude");
        write_test_executable(
            &fake,
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > '{}'
printf '%s|%s|%s|%s\n' "$LONGHOUSE_MANAGED_SESSION_ID" "$LONGHOUSE_RUN_ID" "$LONGHOUSE_CHANNEL_SESSION_ID" "$LONGHOUSE_PERMISSION_HOOK_ENABLED" > '{}'
IFS= read -r input
printf '%s\n' "$input" > '{}'
provider_id=""
previous=""
for value in "$@"; do
  if [ "$previous" = "--session-id" ] || [ "$previous" = "--resume" ]; then provider_id="$value"; fi
  previous="$value"
done
printf '{{"type":"system","subtype":"init","session_id":"%s"}}\n' "$provider_id"
printf '%s\n' "$input" | sed 's/^{{/{{"isReplay":true,/'
case "$input" in *'sleep prompt'*) sleep 30;; esac
printf '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"done"}}]}}}}\n'
printf '{{"type":"result","subtype":"success","is_error":false}}\n'
"#,
                args_path.display(),
                env_path.display(),
                prompt_path.display(),
            ),
        );
        let claude_home = temp.path().join("claude-home");
        let hook_dir = claude_home.join("hooks");
        std::fs::create_dir_all(&hook_dir).unwrap();
        std::fs::write(hook_dir.join("longhouse-hook.sh"), "#!/bin/sh\n").unwrap();
        std::fs::write(
            claude_home.join("settings.json"),
            serde_json::to_vec(&json!({
                "hooks": {"SessionStart": [{"hooks": [{"command": hook_dir.join("longhouse-hook.sh")}]}]}
            }))
            .unwrap(),
        )
        .unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let vars = vec![
            (
                "LONGHOUSE_HOME".to_string(),
                Some(longhouse_home.display().to_string()),
            ),
            (
                "CLAUDE_CONFIG_DIR".to_string(),
                Some(claude_home.display().to_string()),
            ),
            (
                "LONGHOUSE_CLAUDE_BIN".to_string(),
                Some(fake.display().to_string()),
            ),
            (
                "LONGHOUSE_MANAGED_SESSION_ID".to_string(),
                Some("outer-session".to_string()),
            ),
            (
                "LONGHOUSE_RUN_ID".to_string(),
                Some("outer-run".to_string()),
            ),
            (
                "LONGHOUSE_CHANNEL_SESSION_ID".to_string(),
                Some("must-clear".to_string()),
            ),
            (
                "LONGHOUSE_PERMISSION_HOOK_ENABLED".to_string(),
                Some("1".to_string()),
            ),
        ];
        temp_env::with_vars(vars, || {
            let run_turn = |resume: Option<&str>| {
                let run_id = Uuid::new_v4().to_string();
                let mut payload = json!({
                    "provider": "claude",
                    "thread_id": thread_id,
                    "turn_id": Uuid::new_v4().to_string(),
                    "run_id": run_id,
                    "client_request_id": format!("request-{run_id}"),
                    "cwd": workspace,
                    "message": "private prompt",
                    "permission_mode": "bypass",
                });
                if let Some(provider_thread_id) = resume {
                    payload["resume_provider_thread_id"] = json!(provider_thread_id);
                }
                let mut cache = command_cache();
                let response = runtime.block_on(handle_command_frame(
                    json!({
                        "type": "command",
                        "command_id": run_id,
                        "session_id": session_id,
                        "command_type": COMMAND_TURN_START,
                        "payload": payload,
                    }),
                    &mut cache,
                    &test_config(),
                ));
                assert_eq!(response["ok"], true, "{response}");
                let argv = response["result"]["argv"].as_array().unwrap();
                assert!(argv.iter().any(|value| value == "--input-format"));
                assert!(argv.iter().any(|value| value == "stream-json"));
                assert!(argv.iter().any(|value| value == "--replay-user-messages"));
                assert!(!argv.iter().any(|value| value == "private prompt"));
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                loop {
                    let claim = crate::turn_claims::default_registry()
                        .unwrap()
                        .read(&run_id)
                        .unwrap();
                    // The fake exits after each result. Wait for the monitor
                    // to close the invocation too: a turn started while the
                    // exited process still reads as parked would be written
                    // into its dead stdin instead of resuming natively, and
                    // that race was hidden only by slower claim writes.
                    if claim.state == "terminal"
                        && claim.invocation_state.as_deref() == Some("closed")
                    {
                        assert!(claim.provider_identity_confirmed);
                        assert_eq!(claim.result.unwrap()["terminal_state"], "run_completed");
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "Claude fake turn timed out"
                    );
                    runtime.block_on(async { tokio::time::sleep(Duration::from_millis(20)).await });
                }
                let submitted: Value =
                    serde_json::from_str(&std::fs::read_to_string(&prompt_path).unwrap()).unwrap();
                assert_eq!(
                    submitted,
                    json!({
                        "type": "user",
                        "message": {
                            "role": "user",
                            "content": [{"type": "text", "text": "private prompt"}]
                        },
                        "uuid": crate::input_identity::input_event_id(
                            &session_id,
                            &format!("request-{run_id}")
                        )
                    })
                );
                assert_eq!(std::fs::read_to_string(&env_path).unwrap().trim(), "|||");
                response
            };

            let first = run_turn(None);
            let provider_thread_id = first["result"]["provider_thread_id"]
                .as_str()
                .unwrap()
                .to_string();
            let first_args = std::fs::read_to_string(&args_path).unwrap();
            assert!(first_args.contains("--session-id"));
            assert!(first_args.contains(&provider_thread_id));
            assert!(!first_args.contains("private prompt"));

            let second = run_turn(Some(&provider_thread_id));
            assert_eq!(second["result"]["provider_thread_id"], provider_thread_id);
            let second_args = std::fs::read_to_string(&args_path).unwrap();
            assert!(second_args.contains("--resume"));
            assert!(second_args.contains(&provider_thread_id));

            let interrupt_run_id = Uuid::new_v4().to_string();
            let interrupt_turn_id = Uuid::new_v4().to_string();
            let mut cache = command_cache();
            let started = runtime.block_on(handle_command_frame(
                json!({
                    "type": "command",
                    "command_id": interrupt_run_id,
                    "session_id": session_id,
                    "command_type": COMMAND_TURN_START,
                    "payload": {
                        "provider": "claude",
                        "thread_id": thread_id,
                        "turn_id": interrupt_turn_id,
                        "run_id": interrupt_run_id,
                        "client_request_id": "claude-interrupt",
                        "cwd": workspace,
                        "message": "sleep prompt",
                        "permission_mode": "bypass",
                        "resume_provider_thread_id": provider_thread_id,
                    },
                }),
                &mut cache,
                &test_config(),
            ));
            assert_eq!(started["ok"], true, "{started}");
            let interrupt_deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                let claim = crate::turn_claims::default_registry()
                    .unwrap()
                    .read(&interrupt_run_id)
                    .unwrap();
                if claim.provider_identity_confirmed {
                    break;
                }
                assert!(std::time::Instant::now() < interrupt_deadline);
                runtime.block_on(async { tokio::time::sleep(Duration::from_millis(20)).await });
            }
            crate::claude_print::interrupt_claude_print_turn(
                &interrupt_run_id,
                &session_id,
                &thread_id,
                &interrupt_turn_id,
            )
            .unwrap();
            let cancel_deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                let claim = crate::turn_claims::default_registry()
                    .unwrap()
                    .read(&interrupt_run_id)
                    .unwrap();
                if claim.state == "terminal" {
                    assert_eq!(claim.result.unwrap()["terminal_state"], "run_cancelled");
                    break;
                }
                assert!(std::time::Instant::now() < cancel_deadline);
                runtime.block_on(async { tokio::time::sleep(Duration::from_millis(20)).await });
            }

            // A wake binds a run to a response Claude already started; it
            // carries no input, so an empty message must not be rejected
            // (2026-10-07: every wake failed "payload.message is required").
            let wake_run_id = Uuid::new_v4().to_string();
            let mut cache = command_cache();
            let wake = runtime.block_on(handle_command_frame(
                json!({
                    "type": "command",
                    "command_id": wake_run_id,
                    "session_id": session_id,
                    "command_type": COMMAND_TURN_START,
                    "payload": {
                        "provider": "claude",
                        "thread_id": thread_id,
                        "turn_id": Uuid::new_v4().to_string(),
                        "run_id": wake_run_id,
                        "client_request_id": "wake:gone:1",
                        "cwd": workspace,
                        "message": "",
                        "permission_mode": "bypass",
                        "origin": "wake",
                        "wake_id": "gone:1",
                        "invocation_id": "gone",
                        "resume_provider_thread_id": provider_thread_id,
                    },
                }),
                &mut cache,
                &test_config(),
            ));
            assert_eq!(wake["ok"], true, "{wake}");
        });
    }

    fn open_claude_question() -> crate::claude_owner_input::OpenQuestion {
        crate::claude_owner_input::OpenQuestion {
            tool_use_id: "toolu_01".to_string(),
            instance: "copy-1".to_string(),
            questions: json!([
                {"question": "Which timeline?", "header": "Timeline", "options": [], "multiSelect": true},
                {"question": "What counts as success?", "header": "Success", "options": [], "multiSelect": false},
            ]),
            opened_at: "2026-11-23T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn claude_question_answer_must_name_the_open_question() {
        let open = open_claude_question();
        let missing = claude_question_answer(&json!({"message": "ship it"}), &open).unwrap_err();
        assert_eq!(missing.code, "invalid_command");
        assert!(
            missing.message.contains("provider_request_id"),
            "{}",
            missing.message
        );
        let blank = claude_question_answer(
            &json!({"provider_request_id": "  ", "message": "ship it"}),
            &open,
        )
        .unwrap_err();
        assert_eq!(blank.code, "invalid_command");
        let earlier = claude_question_answer(
            &json!({"provider_request_id": "toolu_00", "message": "ship it"}),
            &open,
        )
        .unwrap_err();
        assert_eq!(earlier.code, "question_not_answerable");
        let declined_earlier = claude_question_answer(
            &json!({"provider_request_id": "toolu_00", "decision": "reject"}),
            &open,
        )
        .unwrap_err();
        assert_eq!(declined_earlier.code, "question_not_answerable");
        let answered = claude_question_answer(
            &json!({"provider_request_id": "toolu_01", "message": "ship it"}),
            &open,
        )
        .unwrap();
        assert_eq!(answered.tool_use_id, "toolu_01");
    }

    #[test]
    fn claude_question_answer_keys_answers_by_question_text() {
        let payload = json!({
            "provider_request_id": "toolu_01",
            "answers": {
                "question_1": ["Two weeks", "Show HN"],
                "What counts as success?": "Real users",
            },
        });
        let answer = claude_question_answer(&payload, &open_claude_question()).unwrap();
        assert_eq!(answer.tool_use_id, "toolu_01");
        assert_eq!(answer.answers["Which timeline?"], "Two weeks, Show HN");
        assert_eq!(answer.answers["What counts as success?"], "Real users");
        assert_eq!(answer.response, None);
        assert!(!answer.declined);
    }

    #[test]
    fn claude_question_answer_takes_free_text_and_declines() {
        let open = open_claude_question();
        let id = "toolu_01";
        let free = claude_question_answer(
            &json!({"provider_request_id": id, "message": " ship it "}),
            &open,
        )
        .unwrap();
        assert_eq!(free.response.as_deref(), Some("ship it"));
        assert!(free.answers.is_empty());

        let declined = claude_question_answer(
            &json!({"provider_request_id": id, "decision": "reject"}),
            &open,
        )
        .unwrap();
        assert!(declined.declined);

        let unknown = claude_question_answer(
            &json!({"provider_request_id": id, "answers": {"question_9": "x"}}),
            &open,
        );
        assert_eq!(unknown.unwrap_err().code, "invalid_command");
        let empty = claude_question_answer(&json!({"provider_request_id": id}), &open);
        assert_eq!(empty.unwrap_err().code, "invalid_command");
    }

    #[test]
    fn transient_attachment_stage_failure_is_not_cached_for_replay() {
        let mut cache = CompletedCommandCache::new(8, Duration::from_secs(60));
        cache.insert(
            "stalled".to_string(),
            command_error("stalled", "attachment_stage_outcome_unknown", "exceeded 8s"),
        );
        assert!(cache.get("stalled").is_none());
        cache.insert(
            "missing".to_string(),
            command_error("missing", "attachment_stage_failed", "HTTP 404"),
        );
        assert!(cache.get("missing").is_some());
    }

    #[test]
    fn attachment_stage_errors_keep_transient_fetches_queued() {
        assert_eq!(
            attachment_stage_command_error("attachment staging exceeded 8s".to_string()).code,
            "attachment_stage_outcome_unknown"
        );
        assert_eq!(
            attachment_stage_command_error("attachment_fetch_failed: HTTP 404".to_string()).code,
            "attachment_stage_failed"
        );
    }

    #[tokio::test]
    async fn failed_claim_replay_follows_prompt_fence_not_pid() {
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let lh = temp.path().join("longhouse");
        std::fs::create_dir_all(&lh).unwrap();
        let prev = std::env::var_os("LONGHOUSE_HOME");
        std::env::set_var("LONGHOUSE_HOME", &lh);

        let registry = crate::turn_claims::default_registry().unwrap();
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let pre_write_spawned = Uuid::new_v4().to_string();
        let post_write_intended = Uuid::new_v4().to_string();
        let live_replayed = Uuid::new_v4().to_string();

        // Case 1: process spawned, failed BEFORE prompt write (e.g. bad model /
        // auth during handshake) -> PromptFence::Unsent -> retryable provider_launch_failed.
        registry
            .claim(
                &pre_write_spawned,
                &session_id,
                &thread_id,
                None,
                None,
                "antigravity",
            )
            .unwrap();
        registry
            .mark_spawned_invocation(
                &pre_write_spawned,
                4242,
                4242,
                None,
                "antigravity_acp",
                "launch-1",
                None,
                "",
                "",
                json!({}),
            )
            .unwrap();
        registry
            .mark_failed(&pre_write_spawned, "invalid model during set_model")
            .unwrap();

        // Case 2: prompt write intent persisted (even before mark_spawned, e.g.
        // Cursor ACP failure after session/prompt write) -> non-retryable delivery_unknown.
        registry
            .claim(
                &post_write_intended,
                &session_id,
                &thread_id,
                None,
                None,
                "cursor",
            )
            .unwrap();
        registry
            .record_prompt_write_intended(&post_write_intended)
            .unwrap();
        registry
            .mark_failed(&post_write_intended, "claim persistence failed after write")
            .unwrap();

        // Case 3: live spawned claim with Accepted fence whose stored `result`
        // omitted `prompt_delivered` must replay `prompt_delivered: true`.
        let self_pid = std::process::id();
        let self_pgid = i32::try_from(self_pid).unwrap();
        registry
            .claim(&live_replayed, &session_id, &thread_id, None, None, "codex")
            .unwrap();
        registry
            .mark_spawned_invocation(
                &live_replayed,
                self_pid,
                self_pgid,
                crate::turn_claims::process_start_time_for_pid(Some(self_pid)),
                "codex_exec",
                "launch-live",
                None,
                "",
                "",
                json!({"run_id": live_replayed}),
            )
            .unwrap();
        registry.record_prompt_accepted(&live_replayed).unwrap();

        let cfg = test_config();
        let pre_err = turn_start::execute_turn_start(
            &json!({"command_id": pre_write_spawned}),
            &json!({
                "session_id": session_id,
                "thread_id": thread_id,
                "run_id": pre_write_spawned,
                "provider": "antigravity",
                "cwd": temp.path().to_string_lossy(),
                "message": "hi"
            }),
            &session_id,
            &cfg,
        )
        .await
        .unwrap_err();
        assert_eq!(pre_err.code, "provider_launch_failed");

        let post_err = turn_start::execute_turn_start(
            &json!({"command_id": post_write_intended}),
            &json!({
                "session_id": session_id,
                "thread_id": thread_id,
                "run_id": post_write_intended,
                "provider": "cursor",
                "cwd": temp.path().to_string_lossy(),
                "message": "hi"
            }),
            &session_id,
            &cfg,
        )
        .await
        .unwrap_err();
        assert_eq!(post_err.code, "delivery_unknown");

        let replayed = turn_start::execute_turn_start(
            &json!({"command_id": live_replayed}),
            &json!({
                "session_id": session_id,
                "thread_id": thread_id,
                "run_id": live_replayed,
                "provider": "codex",
                "cwd": temp.path().to_string_lossy(),
                "message": "hi"
            }),
            &session_id,
            &cfg,
        )
        .await
        .unwrap();
        assert_eq!(replayed["prompt_delivered"], json!(true));

        match prev {
            Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
            None => std::env::remove_var("LONGHOUSE_HOME"),
        }
    }
}
