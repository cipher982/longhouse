//! Native device command surface.
use crate::config;
use anyhow::Context;
use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use std::time::SystemTime;

// The installed device product is two paired Rust binaries: `longhouse` (the
// public device command) and `longhouse-engine` (the Machine Agent, provider
// bridges and health evidence). The Runtime Host is a separate service that runs
// where the web app and database live; the device installer never installs
// Python, `uv` or a server command. This JSON is the single list of device
// commands and provider launchers. Provider binaries stay user-owned, and a
// provider is either offered as a complete native surface or not offered, never
// routed through a second implementation.
const NATIVE_DEVICE_ENTRYPOINTS_JSON: &str =
    include_str!("../../config/native_device_entrypoints.json");
// Scoped freshness: engine pulse (this file's age), projection generation, last
// full reconciliation and per-row observation time are separate clocks. A fresh
// pulse with old evidence means "alive, reconciling"; only a stale pulse means
// stopped. Raising these thresholds to hide a slow scan was rejected: fix the
// producer instead.
const ENGINE_FRESH_SECONDS: u64 = 30;
const ENGINE_STALE_SECONDS: u64 = 60;
const PROJECTION_STALE_SECONDS: u64 = 60;
// Healthy work is collected on a 100ms tick and should leave within one
// 20s POST timeout; observed live-lane POST p95 is about 4.5s. At 60s the
// alarm is 3x the timeout and 13.3x p95, leaving 39.9s beyond one timeout
// (399 extra collection ticks) for ordinary scheduling variance.
const RUNTIME_EVENT_OUTBOX_STALE_SECONDS: u64 = 60;
// Allow the next scheduled pass to finish; a refresh in flight is not failure.
const RECONCILIATION_STALE_SECONDS: u64 =
    2 * crate::daemon::MANAGED_FULL_RECONCILIATION_INTERVAL_SECS;
const CURRENT_TRANSPORT_ERROR_DEGRADED_MIN_COUNT: u64 = 2;
const TRANSPORT_ERROR_DEGRADED_MIN_COUNT: u64 = 3;
const TRANSPORT_ERROR_DEGRADED_MIN_RATE: f64 = 0.25;
const DEFAULT_FALLBACK_SCAN_SECS: u64 = 300;
const DEFAULT_SPOOL_REPLAY_SECS: u64 = 30;
const OUTCOME_RECOVERY_ACTIVE_GRACE: Duration = Duration::from_secs(10);
const DEFAULT_COMPRESSION: &str = "zstd";
const LAUNCHD_LABEL: &str = "com.longhouse.shipper";
const SYSTEMD_UNIT: &str = "longhouse-shipper";
// The service unit does not inherit a login shell, and the engine advertises a
// provider only when its CLI resolves on this PATH. Provider vendor installers
// put CLIs in their own directories (opencode, bun, npm user prefix, pnpm,
// volta, cargo); without them a Linux machine with every provider installed
// silently advertises almost none. Missing directories are harmless.
const COMMON_SERVICE_PATH_SUFFIXES: &[&str] = &[
    ".local/bin",
    "bin",
    ".opencode/bin",
    ".bun/bin",
    ".npm-global/bin",
    ".local/share/pnpm",
    ".volta/bin",
    ".cargo/bin",
    "/opt/homebrew/bin",
    "/opt/homebrew/sbin",
    "/usr/local/bin",
    "/usr/local/sbin",
    "/home/linuxbrew/.linuxbrew/bin",
    "/home/linuxbrew/.linuxbrew/sbin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
];

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NativeDeviceContract {
    pub schema_version: u64,
    pub native_owner: NativeOwner,
    #[serde(default)]
    pub commands: Vec<DeviceCommandPlan>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NativeOwner {
    pub binary: String,
    pub namespace: String,
    pub status: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DeviceCommandPlan {
    pub id: String,
    pub status: String,
    pub native_target_command: String,
    pub providers: Value,
    pub provider_binary_ownership: String,
    pub token_policy: String,
    pub cwd_policy: String,
    pub notes: String,
}

#[derive(Debug, Clone, Serialize)]
struct DeviceStatus<'a> {
    schema_version: u64,
    native_owner: &'a NativeOwner,
    commands: Vec<DeviceCommandStatus<'a>>,
}

#[derive(Debug, Clone, Serialize)]
struct DeviceCommandStatus<'a> {
    id: &'a str,
    status: &'a str,
    native_target_command: &'a str,
    providers: &'a Value,
}

#[derive(Debug, Clone, Serialize)]
struct NativeLocalHealth {
    schema_version: u64,
    collection_tier: &'static str,
    health_state: String,
    headline: String,
    reasons: Vec<String>,
    engine_status: NativeEngineStatus,
    transport: NativeTransportStatus,
    heartbeat_transport: NativeHeartbeatTransportStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    host_link: Option<Value>,
    managed_sessions: NativeManagedSessionsStatus,
    managed_launch_recovery: NativeManagedLaunchRecoveryStatus,
    runtime_event_outbox: NativeRuntimeEventOutboxStatus,
    /// Whether this machine was ever authorized to a Runtime Host. Absent only
    /// where the producer did not look (the repair plan reports its own
    /// `machine_state`); present on every `local-health` run.
    #[serde(skip_serializing_if = "Option::is_none")]
    machine_setup: Option<NativeMachineSetupStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    control_channel: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build: Option<Value>,
}

/// Configuration facts, independent of engine evidence. A machine that was
/// never authorized has no engine to be stale, so "not set up" is reported as
/// its own fact instead of as missing or expired liveness evidence.
#[derive(Debug, Clone, Serialize)]
struct NativeMachineSetupStatus {
    configured: bool,
    machine_state_present: bool,
    runtime_url_present: bool,
    machine_name_present: bool,
    device_token_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct NativeEngineStatus {
    path: String,
    exists: bool,
    fresh: bool,
    age_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_age_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_updated: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    daemon_pid: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_offline: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_database_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reconciliation: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
struct NativeTransportStatus {
    status: String,
    status_reason: String,
    status_summary: String,
}

#[derive(Debug, Clone, Serialize)]
struct NativeHeartbeatTransportStatus {
    state: String,
    evidence_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_attempt_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_success_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_failure_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence_refusal_summary: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct NativeRuntimeEventOutboxStatus {
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    oldest_pending_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    age_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    observed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_count_is_lower_bound: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    saturated: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
struct NativeManagedSessionsStatus {
    count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct NativeManagedLaunchRecoveryStatus {
    pub exhausted_count: usize,
    pub active_count: usize,
    pub scan_error: bool,
}

/// The envelope `longhouse local-health --json` emits for Longhouse.app.
///
/// The Desktop app decodes this into `HealthSnapshot`, whose `severity` and
/// `suggested_actions` are non-optional and whose `managed_sessions` is an
/// array. The native payload satisfied none of that, so the app could not
/// decode it at all.
///
/// Contract rule for every field here: an omission must render as **unknown**
/// in the panel, never as zero, clear, none, or healthy. A missing block is a
/// false negative, not a blank — so anything this producer cannot establish is
/// left absent rather than defaulted to a reassuring value.
#[derive(Debug, Clone, Serialize)]
struct NativeDesktopHealth {
    schema_version: u64,
    collection_tier: &'static str,
    collected_at: String,
    health_state: String,
    severity: String,
    headline: String,
    reasons: Vec<String>,
    suggested_actions: Vec<String>,
    suggested_action_ids: Vec<String>,
    engine_status: NativeDesktopEngineStatus,
    transport: NativeTransportStatus,
    heartbeat_transport: NativeHeartbeatTransportStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    host_link: Option<Value>,
    runtime_event_outbox: NativeRuntimeEventOutboxStatus,
    /// Absent when session evidence could not be read at all. An empty array
    /// here is a positive claim that the engine reported no sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    managed_sessions: Option<Vec<NativeDesktopSession>>,
    managed_summary: NativeDesktopManagedSummary,
    managed_launch_recovery: NativeManagedLaunchRecoveryStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    machine_setup: Option<NativeMachineSetupStatus>,
    /// Required before the app will open the Runtime Host projection stream.
    /// Without it `presentation` and `activity` stay null forever and every
    /// session renders activity-unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    realtime: Option<NativeDesktopRealtime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    control_channel: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build: Option<Value>,
}

/// Swift reads engine data from `engine_status.payload`, not from flat keys.
#[derive(Debug, Clone, Serialize)]
struct NativeDesktopEngineStatus {
    path: String,
    exists: bool,
    fresh: bool,
    age_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
struct NativeDesktopRealtime {
    runtime_url: String,
    machine_name: String,
    token_path: String,
    /// The user opted into plain http to a LAN address; the app applies the
    /// same plaintext-http rule the engine does. Emitted only when true.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    allow_insecure_http: bool,
}

/// Counts are emitted only when session evidence was actually read.
///
/// `orphan_bridge_count` is absent because this producer does not scan for
/// orphaned bridges. Emitting `0` would assert "no orphans" on the strength of
/// not having looked, which is the false-negative the Desktop contract forbids.
#[derive(Debug, Clone, Serialize)]
struct NativeDesktopManagedSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    attached_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detached_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    degraded_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_activity_at: Option<String>,
}

/// One managed session row.
///
/// `presentation`, `activity`, and `control` are deliberately absent. Those are
/// Runtime Host authority, delivered over the projection stream; the Python
/// producer sets `phase_overlay = None` for the same reason. Emitting a locally
/// invented value here would put unverified phase data behind a field the panel
/// treats as authoritative.
#[derive(Debug, Clone, Serialize)]
struct NativeDesktopSession {
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeline_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_user_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bridge_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bridge_pid: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bridge_heartbeat_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    launch_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ui_attached: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ui_presence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason_codes: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
struct NativeRepairPlan {
    schema_version: u64,
    collection_tier: &'static str,
    read_only: bool,
    recommendation: String,
    headline: String,
    reasons: Vec<String>,
    machine_state: NativeMachineStateStatus,
    engine_health: NativeLocalHealth,
    suggested_actions: Vec<NativeRepairAction>,
    notes: Vec<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
struct NativeMachineStateStatus {
    path: String,
    exists: bool,
    readable: bool,
    configured: bool,
    runtime_url_present: bool,
    machine_name_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct NativeRepairAction {
    id: &'static str,
    label: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    status: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct NativeRepairExecution {
    schema_version: u64,
    collection_tier: &'static str,
    repair_mode: &'static str,
    dry_run: bool,
    state: String,
    headline: String,
    actions: Vec<NativeRepairExecutionAction>,
    machine_state: NativeMachineStateStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    service: Option<NativeRepairServiceStatus>,
    before_health: NativeLocalHealth,
    #[serde(skip_serializing_if = "Option::is_none")]
    after_health: Option<NativeLocalHealth>,
    notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct NativeRepairExecutionAction {
    id: &'static str,
    label: &'static str,
    status: &'static str,
    platform: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct NativeRepairServiceStatus {
    path: String,
    exists: bool,
    platform: &'static str,
    longhouse_home_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    longhouse_home_matches: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_engine_matches: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum NativeServicePlatform {
    Macos,
    Linux,
    Unsupported,
}

#[derive(Debug, Clone)]
struct NativeRestartCommand {
    program: &'static str,
    args: Vec<String>,
    display: String,
}

#[derive(Debug)]
struct NativeServiceCommandFailure {
    exit_code: Option<i32>,
    message: String,
}

impl From<String> for NativeServiceCommandFailure {
    fn from(message: String) -> Self {
        Self {
            exit_code: None,
            message,
        }
    }
}

#[derive(Debug, Clone)]
struct NativeServiceManagerCommand {
    id: &'static str,
    label: &'static str,
    program: &'static str,
    args: Vec<String>,
    display: String,
}

#[derive(Debug, Clone)]
struct NativeMachineStateDetail {
    status: NativeMachineStateStatus,
    runtime_url: String,
    machine_name: String,
    config_generation: Option<String>,
    state_hash: String,
}

#[derive(Debug, Clone)]
struct NativeServiceArtifactPlan {
    service_path: PathBuf,
    log_dir: PathBuf,
    content: String,
    platform: NativeServicePlatform,
    redactions: Vec<String>,
}

#[derive(Debug, Clone)]
struct NativeEngineExecutable {
    path: PathBuf,
}

#[derive(Debug, Clone, Default)]
struct NativeServiceRepairOptions {
    allow_scratch_home: bool,
    engine_executable_override: Option<PathBuf>,
}

pub fn cmd_device_plan(json: bool) -> anyhow::Result<()> {
    let contract = embedded_contract()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&contract)?);
    } else {
        print_contract_plan(&contract);
    }
    Ok(())
}

pub fn cmd_device_status(json: bool) -> anyhow::Result<()> {
    let contract = embedded_contract()?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&status_from_contract(&contract))?
        );
    } else {
        print_contract_status(&contract);
    }
    Ok(())
}

/// Show the retained evidence behind blocked storage-v2 sources.
///
/// Health output has pointed users at `longhouse shipping inspect` from eight
/// places in this file since before the command existed. The only affordance
/// was a button in the macOS panel, so resolving the 2026-08-04 block meant
/// hand-editing SQLite — which is not a thing a product should require.
pub fn cmd_shipping_inspect(
    source_epoch: Option<&str>,
    all: bool,
    json: bool,
) -> anyhow::Result<()> {
    let db_path = config::get_agent_db_path()?;
    if !db_path.exists() {
        anyhow::bail!("no local shipper database at {}", db_path.display());
    }
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening SQLite DB: {}", db_path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let sources = load_shipping_sources(&conn, source_epoch, all)?;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "database": db_path.display().to_string(),
                "sources": sources,
            }))?
        );
        return Ok(());
    }

    if sources.is_empty() {
        match source_epoch {
            Some(epoch) => println!("No retained source evidence for {epoch}."),
            None if all => println!("No active sources."),
            None => {
                println!("Nothing is blocked or queued. Pass --all to list every active source.")
            }
        }
        return Ok(());
    }
    for source in &sources {
        print_shipping_source_evidence(source);
    }
    Ok(())
}

/// The opaque-source-id prefix Cursor conversations carry. The SQL above
/// matches its shape rather than this constant.
const CURSOR_OPAQUE_SOURCE_PREFIX: &str = "cursor-store-v1:";

fn load_shipping_sources(
    conn: &Connection,
    source_epoch: Option<&str>,
    all: bool,
) -> anyhow::Result<Vec<Value>> {
    let mut statement = conn.prepare(
        "SELECT epoch.source_epoch, epoch.provider, epoch.opaque_source_id,
                epoch.bound_session_id,
                pending.source_path, pending.range_start, pending.range_end,
                pending.event_count, pending.raw_bytes, pending.attempt_count,
                pending.created_at, pending.blocked_at, pending.block_kind,
                pending.block_detail, pending.wake_at,
                lane.last_position, lane.updated_at,
                root.root_blob_id, root.message_blob_ids_json, root.updated_at,
                capture.last_blob_id, capture.updated_at,
                (SELECT COUNT(*) FROM pending_source_envelope_supersession AS supersession
                 WHERE supersession.source_epoch = epoch.source_epoch),
                (SELECT binding.path
                 FROM session_binding AS binding
                 WHERE binding.provider = epoch.provider
                   AND binding.provider_session_id IS NOT NULL
                   AND binding.provider_session_id = COALESCE(
                         NULLIF(epoch.provider_session_id, ''),
                         CASE WHEN epoch.opaque_source_id LIKE 'cursor-store-v1:%'
                              THEN substr(epoch.opaque_source_id, instr(epoch.opaque_source_id, ':') + 1)
                              ELSE epoch.opaque_source_id END)
                 ORDER BY binding.updated_at DESC
                 LIMIT 1),
                epoch.provider_session_id, epoch.ended_at, epoch.end_reason
         FROM source_epoch_registry AS epoch
         LEFT JOIN pending_source_envelope AS pending
           ON pending.source_epoch = epoch.source_epoch
         LEFT JOIN source_epoch_lane_state AS lane
           ON lane.source_epoch = epoch.source_epoch AND lane.lane = 'durable'
         LEFT JOIN cursor_store_root_state AS root
           ON root.conversation_uuid =
              CASE WHEN epoch.opaque_source_id LIKE 'cursor-store-v1:%'
                   THEN substr(epoch.opaque_source_id, instr(epoch.opaque_source_id, ':') + 1)
                   ELSE epoch.opaque_source_id END
         LEFT JOIN cursor_store_capture_cursor AS capture
           ON capture.source_epoch = epoch.source_epoch
         -- Unscoped: active epochs only, and by default only those holding an
         -- upload (blocked or queued), which is what anyone sent here needs.
         -- A registry keeps every epoch it has ever rotated through, which is
         -- history, not a queue; naming one explicitly still reaches it, and
         -- --all shows every active source, including a frozen capture with
         -- nothing pending.
         WHERE (?1 IS NULL OR epoch.source_epoch = ?1)
           AND (?1 IS NOT NULL OR (epoch.ended_at IS NULL
                                   AND (?2 OR pending.source_epoch IS NOT NULL)))
         ORDER BY pending.blocked_at IS NULL, epoch.provider, epoch.opaque_source_id, epoch.created_at",
    )?;
    let rows = statement.query_map(params![source_epoch, all], |row| {
        let provider: String = row.get(1)?;
        let opaque_source_id: String = row.get(2)?;
        let pending_path: Option<String> = row.get(4)?;
        let binding_path: Option<String> = row.get(23)?;
        let block_kind: Option<String> = row.get(12)?;
        let provider_session_id: Option<String> = row.get(24)?;
        let source_path = shipping_source_path(
            &provider,
            &opaque_source_id,
            provider_session_id.as_deref(),
            pending_path.as_deref(),
            binding_path.as_deref(),
        );
        let source_file = source_path
            .as_deref()
            .and_then(|path| fs::metadata(path).ok())
            .map(|metadata| {
                let mtime = metadata
                    .modified()
                    .ok()
                    .map(chrono::DateTime::<chrono::Utc>::from)
                    .map(|value| value.to_rfc3339());
                serde_json::json!({
                    "present": true,
                    "size": metadata.len(),
                    "mtime": mtime,
                })
            })
            .unwrap_or_else(|| {
                serde_json::json!({
                    "present": false,
                    "size": Value::Null,
                    "mtime": Value::Null,
                })
            });
        let capture_updated_at: Option<String> = row.get(21)?;
        let shipping_updated_at: Option<String> = row.get(16)?;
        let root_order_relation =
            recorded_root_order_relation(row.get::<_, Option<String>>(18)?.as_deref());
        let pending = pending_path.as_ref().map(|path| {
            serde_json::json!({
                "source_epoch": row.get::<_, String>(0).unwrap_or_default(),
                "source_path": path,
                "range_start": row.get::<_, Option<i64>>(5).unwrap_or(None),
                "range_end": row.get::<_, Option<i64>>(6).unwrap_or(None),
                "event_count": row.get::<_, Option<i64>>(7).unwrap_or(None),
                "raw_bytes": row.get::<_, Option<i64>>(8).unwrap_or(None),
                "attempt_count": row.get::<_, Option<i64>>(9).unwrap_or(None),
                "created_at": row.get::<_, Option<String>>(10).unwrap_or(None),
                "blocked_at": row.get::<_, Option<String>>(11).unwrap_or(None),
                "block_kind": block_kind.clone(),
                "block_detail": row.get::<_, Option<String>>(13).unwrap_or(None),
                "next_examination_at": row.get::<_, Option<String>>(14).unwrap_or(None),
            })
        });
        let reconciling =
            crate::state::pending_source_envelope::block_kind_is_reconciling(block_kind.as_deref());
        let capture_position = row.get::<_, Option<String>>(20)?;
        let shipping_position = row.get::<_, Option<i64>>(15)?;
        Ok(serde_json::json!({
            "source_epoch": row.get::<_, String>(0)?,
            "provider": provider,
            "opaque_source_id": opaque_source_id,
            "bound_session_id": row.get::<_, Option<String>>(3)?,
            "source_path": source_path,
            "source_file_present": source_file["present"],
            "source_file_size": source_file["size"],
            "source_file_mtime": source_file["mtime"],
            "root_blob_id": row.get::<_, Option<String>>(17)?,
            "root_ordering": root_order_relation,
            "root_updated_at": row.get::<_, Option<String>>(19)?,
            "capture_position": capture_position,
            "capture_position_updated_at": capture_updated_at.clone(),
            "capture_position_age_seconds": shipping_age_seconds(capture_updated_at.as_deref()),
            "shipping_last_position": shipping_position,
            "shipping_position_updated_at": shipping_updated_at.clone(),
            "shipping_position_age_seconds": shipping_age_seconds(shipping_updated_at.as_deref()),
            "supersession_count": row.get::<_, i64>(22)?,
            "pending": pending,
            "range_start": row.get::<_, Option<i64>>(5)?,
            "range_end": row.get::<_, Option<i64>>(6)?,
            "event_count": row.get::<_, Option<i64>>(7)?,
            "raw_bytes": row.get::<_, Option<i64>>(8)?,
            "attempt_count": row.get::<_, Option<i64>>(9)?,
            "created_at": row.get::<_, Option<String>>(10)?,
            "blocked_at": row.get::<_, Option<String>>(11)?,
            "block_kind": block_kind,
            "block_detail": row.get::<_, Option<String>>(13)?,
            "next_examination_at": row.get::<_, Option<String>>(14)?,
            "local_recovery_in_progress": reconciling,
            "provider_session_id": provider_session_id,
            "ended_at": row.get::<_, Option<String>>(25)?,
            "end_reason": row.get::<_, Option<String>>(26)?,
        }))
    })?;
    let sources: Vec<Value> = rows.collect::<rusqlite::Result<_>>()?;
    Ok(sources)
}
fn shipping_source_path(
    provider: &str,
    opaque_source_id: &str,
    provider_session_id: Option<&str>,
    pending_path: Option<&str>,
    binding_path: Option<&str>,
) -> Option<String> {
    if let Some(path) = pending_path {
        return Some(path.to_string());
    }
    if let Some(path) = binding_path {
        return Some(path.to_string());
    }
    if provider.eq_ignore_ascii_case("cursor") {
        let conversation = provider_session_id
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| {
                opaque_source_id
                    .strip_prefix(CURSOR_OPAQUE_SOURCE_PREFIX)
                    .map(str::to_string)
            });
        if let Some(conversation) = conversation {
            return crate::cursor_visibility::configured_cursor_store(&conversation)
                .map(|path| path.display().to_string());
        }
    }
    // A file source's opaque id is a hash of its path, which is not reversible,
    // so a source with neither a pending envelope nor a session binding has no
    // path to report. Reject the hashed forms by name before touching the
    // filesystem: a file that happens to be named like a hash must not turn an
    // identity into a path.
    if opaque_source_id.starts_with("path-sha256:") {
        return None;
    }
    let path = Path::new(opaque_source_id);
    (path.is_absolute() || path.exists()).then(|| opaque_source_id.to_string())
}

fn truncate_shipping_identifier(value: &str) -> String {
    const MAX_CHARS: usize = 96;
    let mut chars = value.chars();
    let prefix: String = chars.by_ref().take(MAX_CHARS - 1).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        value.to_string()
    }
}

fn recorded_root_order_relation(raw_ids: Option<&str>) -> &'static str {
    match raw_ids {
        Some(raw)
            if serde_json::from_str::<Value>(raw)
                .ok()
                .is_some_and(|value| value.is_array()) =>
        {
            "recorded"
        }
        Some(_) => "inconclusive",
        None => "not_recorded",
    }
}

fn shipping_age_seconds(updated_at: Option<&str>) -> Option<u64> {
    let updated_at = updated_at?.parse::<chrono::DateTime<chrono::Utc>>().ok()?;
    Some(
        chrono::Utc::now()
            .signed_duration_since(updated_at)
            .num_seconds()
            .max(0) as u64,
    )
}

fn print_shipping_source_evidence(source: &Value) {
    let epoch = source["source_epoch"].as_str().unwrap_or("?");
    println!("Source epoch {epoch}");
    println!(
        "  provider     {}",
        source["provider"].as_str().unwrap_or("?")
    );
    println!(
        "  source id    {}",
        source["opaque_source_id"]
            .as_str()
            .map(truncate_shipping_identifier)
            .unwrap_or_else(|| "?".to_string())
    );
    println!(
        "  bound session {}",
        source["bound_session_id"].as_str().unwrap_or("none")
    );
    if let Some(ended_at) = source["ended_at"].as_str() {
        println!(
            "  lifecycle    ended {ended_at} ({})",
            source["end_reason"].as_str().unwrap_or("unknown reason")
        );
    }
    println!(
        "  file         {}",
        source["source_path"].as_str().unwrap_or("?")
    );
    println!(
        "  file present {}",
        if source["source_file_present"].as_bool() == Some(true) {
            "yes"
        } else {
            "no"
        }
    );
    println!(
        "  file stat    {} bytes, mtime {}",
        source["source_file_size"],
        source["source_file_mtime"].as_str().unwrap_or("unknown")
    );
    println!(
        "  capture root {} ({}, updated {})",
        source["root_blob_id"].as_str().unwrap_or("none"),
        source["root_ordering"].as_str().unwrap_or("unknown"),
        source["root_updated_at"].as_str().unwrap_or("unknown")
    );
    println!(
        "  capture     {} (updated {}, age {}s)",
        source["capture_position"].as_str().unwrap_or("none"),
        source["capture_position_updated_at"]
            .as_str()
            .unwrap_or("unknown"),
        source["capture_position_age_seconds"]
            .as_u64()
            .map(|age| age.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    );
    println!(
        "  shipping    position {} (updated {}, age {}s)",
        source["shipping_last_position"],
        source["shipping_position_updated_at"]
            .as_str()
            .unwrap_or("unknown"),
        source["shipping_position_age_seconds"]
            .as_u64()
            .map(|age| age.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    );
    println!(
        "  superseded   {} envelope(s)",
        source["supersession_count"]
    );
    if source["pending"].is_null() {
        println!("  pending      none");
    } else {
        println!(
            "  retained     {} events, {} bytes, range {}..{}",
            source["event_count"], source["raw_bytes"], source["range_start"], source["range_end"]
        );
        match source["blocked_at"].as_str() {
            Some(blocked_at) => {
                println!(
                    "  blocked      {} ({})",
                    blocked_at,
                    source["block_kind"].as_str().unwrap_or("unknown kind")
                );
                if source["block_kind"].as_str()
                    == Some(crate::state::pending_source_envelope::SERVER_OLDER_KIND)
                {
                    println!(
                        "  reason       {}",
                        crate::state::pending_source_envelope::SERVER_OLDER_MESSAGE
                    );
                }
                println!(
                    "  recovery     {}",
                    if source["local_recovery_in_progress"].as_bool() == Some(true) {
                        "a local path is retrying this; no action needed yet"
                    } else {
                        "nothing local can clear this; it needs the Runtime Host"
                    }
                );
                println!(
                    "  next look    {}",
                    source["next_examination_at"].as_str().unwrap_or("?")
                );
                if let Some(detail) = source["block_detail"].as_str() {
                    println!("  detail       {detail}");
                }
                println!(
                    "  discard with longhouse shipping discard --source-epoch {epoch} --confirm"
                );
            }
            None => println!("  status       queued, not blocked"),
        }
    }
    println!();
}

/// Re-derive durability from the source files and the sealed payload files and
/// compare it with what this machine and the host claim. Read-only. Each epoch
/// is re-derived from source and compared against the lane cursor and host
/// receipts; an unverifiable epoch is named, never counted as a pass. A live
/// proof against a locked archive and a crash-point matrix at every
/// file/row/POST/receipt boundary have not been recorded.
pub fn cmd_durability_audit(
    receipts: Option<&Path>,
    sample_bytes: Option<u64>,
    limit: Option<usize>,
    json: bool,
) -> anyhow::Result<()> {
    let db_path = config::get_agent_db_path()?;
    if !db_path.exists() {
        anyhow::bail!("no local shipper database at {}", db_path.display());
    }
    let receipts: std::collections::HashMap<String, u64> = match receipts {
        Some(path) => {
            let bytes = std::fs::read(path)
                .with_context(|| format!("reading receipts {}", path.display()))?;
            serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing receipts {}", path.display()))?
        }
        None => std::collections::HashMap::new(),
    };
    let report = crate::durability_audit::audit(&db_path, &receipts, sample_bytes, limit)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "durability audit: {} audited, {} clean, {} alarmed, {} unverifiable",
            report.audited_epochs,
            report.clean_epochs,
            report.alarmed_epochs,
            report.unverifiable_epochs
        );
        for epoch in &report.epochs {
            let status = match epoch.status() {
                crate::durability_audit::EpochStatus::Clean => "clean",
                crate::durability_audit::EpochStatus::Unverifiable => "unverifiable",
                crate::durability_audit::EpochStatus::Alarmed => "ALARMED",
            };
            if status == "clean" {
                continue;
            }
            println!(
                "  {status} {} {} cursor={} host={} source_len={} payload_files={}",
                epoch.provider,
                epoch.source_epoch,
                epoch.lane_cursor,
                epoch
                    .host_accepted_through
                    .map_or("unknown".to_string(), |value| value.to_string()),
                epoch
                    .source_len
                    .map_or("unknown".to_string(), |value| value.to_string()),
                epoch.payload_files,
            );
            for alarm in &epoch.alarms {
                println!("      alarm {alarm}");
            }
        }
    }
    if !report.is_clean() {
        anyhow::bail!(
            "durability audit found {} alarm(s)",
            report
                .epochs
                .iter()
                .map(|epoch| epoch.alarms.len())
                .sum::<usize>()
        );
    }
    Ok(())
}

/// Drop a blocked source's retained envelope.
///
/// No `retry` counterpart on purpose: re-posting an identical envelope the host
/// structurally refused cannot change the admission fact, so offering it would
/// be an action that only looks like one.
pub fn cmd_shipping_resume(session_id: &str) -> anyhow::Result<()> {
    let db_path = config::get_agent_db_path()?;
    let conn = crate::state::db::open_db(Some(&db_path))?;
    if crate::state::deleted_session::clear(&conn, session_id)? {
        println!(
            "Session {session_id} will ship again from its next turn. If the host still has it \
             deleted, the next upload records that again."
        );
    } else {
        println!("Session {session_id} is not recorded as deleted on this machine.");
    }
    Ok(())
}

pub fn cmd_shipping_discard(source_epoch: &str, confirm: bool) -> anyhow::Result<()> {
    let db_path = config::get_agent_db_path()?;
    let mut conn = crate::state::db::open_db(Some(&db_path))?;
    let existing: Option<(String, Option<String>, u64)> = conn
        .query_row(
            "SELECT source_path, blocked_at, range_end FROM pending_source_envelope WHERE source_epoch = ?1",
            [source_epoch],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok();
    let Some((source_path, blocked_at, range_end)) = existing else {
        anyhow::bail!("no retained envelope for source epoch {source_epoch}");
    };
    if blocked_at.is_none() {
        anyhow::bail!(
            "source epoch {source_epoch} is queued, not blocked; discarding live work is not \
             what this command is for"
        );
    }
    if !confirm {
        let present = Path::new(&source_path).exists();
        println!("Would discard the retained envelope for {source_epoch}.");
        println!("  source file: {source_path}");
        println!(
            "  {}",
            if present {
                "The transcript is still on disk, so this drops the upload attempt, not the data."
            } else {
                "WARNING: the source file is gone. This envelope is the only copy."
            }
        );
        println!("Re-run with --confirm to proceed.");
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE source_epoch_lane_state
         SET last_position = max(last_position, ?1), updated_at = ?2
         WHERE source_epoch = ?3 AND lane = 'durable'",
        params![range_end, chrono::Utc::now().to_rfc3339(), source_epoch],
    )?;
    let removed = tx.execute(
        "DELETE FROM pending_source_envelope WHERE source_epoch = ?1 AND blocked_at IS NOT NULL",
        [source_epoch],
    )?;
    if removed == 0 {
        anyhow::bail!("source epoch {source_epoch} was not discarded; it may have unblocked");
    }
    tx.commit()?;
    println!("Discarded the retained envelope for {source_epoch}.");
    Ok(())
}

pub fn cmd_device_local_health(json: bool, state_root: Option<&Path>) -> anyhow::Result<()> {
    let status_path = engine_status_path(state_root)?;
    let mut health = collect_native_local_health(&status_path);
    let setup = collect_native_machine_setup(
        &machine_state_path(state_root)?,
        &machine_token_path(state_root)?,
    );
    apply_native_machine_setup(&mut health, setup);
    if let Ok(home) = home_dir() {
        let machine_state = std::fs::read_to_string(machine_state_path(state_root)?)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .filter(|value| value.is_object());
        let platform = NativeServicePlatform::current();
        let service = collect_native_repair_service_status(platform, &home, state_root);
        let no_service_manager = platform == NativeServicePlatform::Linux && !systemd_booted();
        apply_native_service_reason(
            &mut health,
            native_service_repair_reason(machine_state.as_ref(), &service),
            no_service_manager,
        );
        apply_native_sync_not_running(
            &mut health,
            configured_runtime_url(state_root)
                .as_deref()
                .is_some_and(runtime_url_is_loopback),
            agent_db_path(state_root).is_ok_and(|path| path.exists()),
            no_service_manager,
        );
    }
    if json {
        // JSON is what Longhouse.app consumes, so it must satisfy the Desktop
        // contract. The human-readable path keeps the terse operator view.
        println!(
            "{}",
            serde_json::to_string_pretty(&collect_native_desktop_health(state_root, health)?)?
        );
    } else {
        print_native_local_health(&health);
        print_native_versions(state_root);
    }
    Ok(())
}

fn collect_native_machine_setup(state_path: &Path, token_path: &Path) -> NativeMachineSetupStatus {
    let state = collect_native_machine_state(state_path);
    // Only an absent token is "not signed in". A token that exists but cannot
    // be read is a fault on a configured machine, not a first run.
    let (device_token_present, token_error) = match std::fs::read_to_string(token_path) {
        Ok(token) => (!token.trim().is_empty(), None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (false, None),
        Err(err) => (false, Some(format!("reading device token: {err}"))),
    };
    NativeMachineSetupStatus {
        configured: state.configured && device_token_present,
        machine_state_present: state.exists,
        runtime_url_present: state.runtime_url_present,
        machine_name_present: state.machine_name_present,
        device_token_present,
        error: state.error.or(token_error),
    }
}

/// Reasons that only restate "no configured engine has run here". On a machine
/// that was never authorized they are consequences of the missing setup, not
/// independent faults, and presenting them as stale evidence sends a new user
/// to a repair that cannot help.
const UNCONFIGURED_CONSEQUENCE_REASONS: &[&str] = &[
    "engine_status_missing",
    "engine_status_stale",
    "engine_status_aging",
    "engine_status_age_unknown",
    "engine_reconciliation_stale",
    "engine_reconciling",
    "engine_projection_stale",
    "engine_offline",
    "transport_unavailable",
    "heartbeat_post_failed",
    "heartbeat_stale",
];

/// How long after a transcript record was skipped local health still says so.
const SKIPPED_RECORD_ATTENTION_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Reasons that make a machine broken rather than degraded.
/// `storage_v2_sources_unresolved` is only reported when retained evidence is
/// at risk, and `managed_launch_recovery_unreadable` when the recovery scan
/// failed.
const BROKEN_REASONS: &[&str] = &[
    "engine_status_unreadable",
    "engine_status_missing",
    "engine_startup_refused",
    "payload_rejected",
    "payload_too_large",
    "storage_v2_outbox_unreadable",
    "storage_v2_sources_unresolved",
    "managed_launch_recovery_unreadable",
];

/// Faults in data this machine still holds that signing in does not fix: local
/// evidence that has not reached the Runtime Host, or whose state cannot be
/// read to prove it has. Signing in restores shipping; it does not replay a
/// dead letter, unblock a refused source, resume a paused archive repair, or
/// retry an exhausted recovery.
///
/// Transport-window reasons (`payload_rejected`, `payload_too_large`,
/// `parse_errors`, `ship_stalled`, ...) are absent on purpose:
/// setup-required needs an engine that is not fresh, and a non-fresh engine's
/// transport is already reported as `transport_unavailable` because last-hour
/// counters from a stopped engine are not current health. The durable facts
/// behind them are here instead.
const RETAINED_DATA_FAULT_REASONS: &[&str] = &[
    "engine_status_unreadable",
    "archive_dead_lettered",
    "runtime_events_backlogged",
    "archive_repair_paused",
    "storage_v2_outbox_unreadable",
    "storage_v2_sources_blocked",
    "storage_v2_sources_proof_unknown",
    "storage_v2_sources_unresolved",
    "managed_launch_recovery_exhausted",
    "managed_launch_recovery_unreadable",
];

/// Classify a machine that was never authorized as setup-required.
///
/// Two facts must both hold: the machine has no usable configuration (no
/// runtime URL, machine name, or device token), and no engine is currently
/// reporting. A fresh engine is evidence that this machine ships through some
/// other configuration, so it keeps its ordinary classification. An unreadable
/// machine state is a fault, not a first run, and is left alone too.
///
/// A deauthorized machine can still hold data at risk. When any
/// `RETAINED_DATA_FAULT_REASONS` remain, the machine keeps its headline and is
/// classified by the reasons that survive, so the fault is not hidden behind
/// "sign in" and a consequence of the missing setup cannot make it red;
/// `machine_setup_required` still leads its reasons, so signing in is offered
/// alongside the fault.
fn apply_native_machine_setup(health: &mut NativeLocalHealth, setup: NativeMachineSetupStatus) {
    let setup_required = !setup.configured && setup.error.is_none() && !health.engine_status.fresh;
    if setup_required {
        health
            .reasons
            .retain(|reason| !UNCONFIGURED_CONSEQUENCE_REASONS.contains(&reason.as_str()));
        health
            .reasons
            .insert(0, "machine_setup_required".to_string());
        let retained_data_fault = health
            .reasons
            .iter()
            .any(|reason| RETAINED_DATA_FAULT_REASONS.contains(&reason.as_str()));
        if !retained_data_fault {
            health.health_state = "setup_required".to_string();
            health.headline = "Sign in to connect this machine to Longhouse".to_string();
        } else if health
            .reasons
            .iter()
            .any(|reason| BROKEN_REASONS.contains(&reason.as_str()))
        {
            health.health_state = "broken".to_string();
        } else {
            health.health_state = "degraded".to_string();
        }
    }
    health.machine_setup = Some(setup);
}

fn machine_token_path(state_root: Option<&Path>) -> anyhow::Result<PathBuf> {
    if let Some(root) = state_root {
        return Ok(root.join("machine").join("device-token"));
    }
    Ok(config::get_machine_dir()?.join("device-token"))
}

fn collect_native_desktop_health(
    state_root: Option<&Path>,
    mut health: NativeLocalHealth,
) -> anyhow::Result<NativeDesktopHealth> {
    let status_path = engine_status_path(state_root)?;
    let engine_payload = std::fs::read_to_string(&status_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(|value| value.is_object());
    health.build = Some(native_build_snapshot(
        engine_payload.as_ref(),
        collect_installed_native_pair(),
    ));

    let machine_state = std::fs::read_to_string(machine_state_path(state_root)?)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(|value| value.is_object());

    // Only advertise a token path the app can actually read; a realtime block
    // pointing at a missing token would fail the stream on every attempt.
    let token_path = machine_token_path(state_root)
        .ok()
        .filter(|path| path.is_file())
        .map(|path| path.display().to_string());

    Ok(native_desktop_health_from_parts(
        health,
        engine_payload,
        machine_state.as_ref(),
        token_path,
        chrono::Utc::now().to_rfc3339(),
    ))
}

fn complete_identity_commit(identity: &Value) -> Option<&str> {
    if identity.get("error").is_some_and(|error| !error.is_null()) {
        return None;
    }
    for field in ["version", "commit", "commit_short", "built_at", "channel"] {
        if identity.get(field)?.as_str()?.trim().is_empty() {
            return None;
        }
    }
    identity.get("dirty")?.as_bool()?;
    if !matches!(identity.get("channel")?.as_str()?, "dev" | "release") {
        return None;
    }
    let commit = identity.get("commit")?.as_str()?.trim();
    let short = identity.get("commit_short")?.as_str()?.trim();
    commit
        .get(..short.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(short))?;
    Some(commit)
}

fn collect_installed_native_pair() -> Value {
    let facade = env::current_exe().ok().and_then(|engine| {
        engine.parent().map(|parent| {
            parent.join(if cfg!(windows) {
                "longhouse.exe"
            } else {
                "longhouse"
            })
        })
    });
    let Some(facade) = facade.filter(|path| path.is_file()) else {
        return serde_json::json!({"error": "unavailable", "detail": "paired native facade is unavailable"});
    };
    let mut command = Command::new(&facade);
    command.args(["build-identity", "--json"]);
    let Some(output) =
        crate::process_identity::output_with_timeout(command, Duration::from_secs(2))
    else {
        return serde_json::json!({"error": "unavailable", "detail": "native pair identity probe did not complete"});
    };
    if !output.status.success() {
        return serde_json::json!({"error": "unavailable", "detail": String::from_utf8_lossy(&output.stderr).trim()});
    }
    let Ok(mut pair) = serde_json::from_slice::<Value>(&output.stdout) else {
        return serde_json::json!({"error": "corrupt", "detail": "native pair identity is not JSON"});
    };
    let valid = pair
        .get("facade")
        .and_then(complete_identity_commit)
        .zip(pair.get("engine").and_then(complete_identity_commit))
        .is_some_and(|(facade_commit, engine_commit)| {
            facade_commit.eq_ignore_ascii_case(engine_commit)
        })
        && pair
            .get("engine_path")
            .and_then(Value::as_str)
            .is_some_and(|path| !path.is_empty());
    if !valid {
        return serde_json::json!({"error": "corrupt", "detail": "native pair identity is incomplete or mismatched"});
    }
    if let Some(object) = pair.as_object_mut() {
        object.insert(
            "path".to_string(),
            Value::String(facade.display().to_string()),
        );
    }
    pair
}

fn native_build_snapshot(engine_payload: Option<&Value>, installed_native: Value) -> Value {
    let running_engine = engine_payload.and_then(|payload| payload.get("build"));
    let commit_mismatch = installed_native
        .get("engine")
        .and_then(complete_identity_commit)
        .zip(running_engine.and_then(complete_identity_commit))
        .map(|(installed, running)| !installed.eq_ignore_ascii_case(running));
    let timestamp = |key| {
        engine_payload?
            .get(key)?
            .as_str()
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
    };
    let binary_newer_than_daemon = timestamp("binary_mtime")
        .zip(timestamp("daemon_started_at"))
        .map(|(modified, started)| modified > started);
    let restart_pending = if commit_mismatch == Some(true) || binary_newer_than_daemon == Some(true)
    {
        Some(true)
    } else if commit_mismatch == Some(false) {
        Some(false)
    } else {
        None
    };
    serde_json::json!({
        "python_package": null,
        "installed_native": installed_native,
        "running_engine": running_engine,
        "engine_restart_pending": restart_pending,
        "restart_pending_reasons": {
            "native_engine_commit_mismatch": commit_mismatch,
            "binary_newer_than_daemon": binary_newer_than_daemon,
        },
    })
}

fn native_service_repair_reason(
    machine_state: Option<&Value>,
    service: &NativeRepairServiceStatus,
) -> Option<&'static str> {
    let state = machine_state?;
    if !state
        .get("runtime_url")
        .and_then(Value::as_str)
        .is_some_and(runtime_url_looks_configured)
        || !state
            .get("machine_name")
            .and_then(Value::as_str)
            .is_some_and(machine_name_looks_configured)
        || service.error.is_some()
    {
        return None;
    }
    if !service.exists {
        Some("service_not_installed")
    } else if service.longhouse_home_matches == Some(false)
        || service.native_engine_matches == Some(false)
    {
        Some("service_artifact_mismatch")
    } else {
        None
    }
}

/// Whether systemd is this machine's init (sd_booted). Without it, a
/// container or WSL without systemd, there is no user manager to run the
/// Machine Agent service.
fn systemd_booted() -> bool {
    Path::new("/run/systemd/system").is_dir()
}

/// Record a missing or mismatched Machine Agent service, and when nothing is
/// running the Machine Agent because its service was never installed, say so
/// in the headline. Otherwise the missing engine status reads as stale session
/// discovery, which sends the user after the wrong problem.
fn apply_native_service_reason(
    health: &mut NativeLocalHealth,
    reason: Option<&'static str>,
    no_service_manager: bool,
) {
    let Some(reason) = reason else {
        return;
    };
    health.reasons.push(reason.to_string());
    let explains_headline = reason == "service_not_installed"
        && !health.engine_status.fresh
        && !health
            .reasons
            .iter()
            .any(|reason| reason == "machine_setup_required" || reason == "engine_startup_refused");
    if !explains_headline {
        return;
    }
    health.headline = if no_service_manager {
        "The Machine Agent service is not installed, and this machine has no systemd to run it. \
Enable a systemd user session and run `longhouse machine repair --repair-service`, \
or keep `longhouse-engine connect` running yourself"
    } else {
        "The Machine Agent service is not installed. \
Run `longhouse machine repair --repair-service`"
    }
    .to_string();
}

fn agent_db_path(state_root: Option<&Path>) -> anyhow::Result<PathBuf> {
    if let Some(root) = state_root {
        return Ok(root.join("agent").join("longhouse-shipper.db"));
    }
    config::get_agent_db_path()
}

fn runtime_url_is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
}

/// A machine that is its own Runtime Host (a local trial at a loopback
/// address, which needs no sign-in) and imported its sessions once, with
/// nothing running the Machine Agent since, is not a first run: its sessions
/// are there and new ones are not syncing. That happens where `longhouse-server
/// onboard` finds no service manager (WSL without systemd, a container). Say
/// so, and how to start sync, instead of asking it to sign in.
fn apply_native_sync_not_running(
    health: &mut NativeLocalHealth,
    loopback_runtime_host: bool,
    imported_before: bool,
    no_service_manager: bool,
) {
    if health.health_state != "setup_required" || !loopback_runtime_host || !imported_before {
        return;
    }
    for reason in &mut health.reasons {
        if reason == "machine_setup_required" {
            *reason = "sync_not_running".to_string();
        }
    }
    health.health_state = "broken".to_string();
    health.headline = if no_service_manager {
        "Sync is not running. Sessions were imported once, but nothing keeps the Machine Agent \
running on this machine (it has no systemd). Keep `longhouse-engine connect` running, \
or enable a systemd user session and run `longhouse machine repair --repair-service`"
    } else {
        "Sync is not running. Sessions were imported once, but the Machine Agent service is not \
installed. Run `longhouse machine repair --repair-service`"
    }
    .to_string();
}

pub fn cmd_device_repair_plan(json: bool, state_root: Option<&Path>) -> anyhow::Result<()> {
    let plan = collect_native_repair_plan(state_root)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        print_native_repair_plan(&plan);
    }
    Ok(())
}

pub fn cmd_device_repair(
    json: bool,
    dry_run: bool,
    repair_service: bool,
    state_root: Option<&Path>,
) -> anyhow::Result<()> {
    eprintln!("Longhouse repair: checking the local service and retained state.");
    let started = std::time::Instant::now();
    let mut execution = collect_native_repair_execution(state_root, dry_run, repair_service)?;
    if !dry_run && execution.state == "completed" {
        let status_path = engine_status_path(state_root)?;
        eprintln!("Longhouse repair: waiting for new Machine Agent evidence; archive catch-up is separate.");
        settle_native_repair(&mut execution, started + Duration::from_secs(120), || {
            collect_native_local_health(&status_path)
        });
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&execution)?);
    } else {
        print_native_repair_execution(&execution);
    }
    Ok(())
}

/// Service-manager success is not evidence that the restarted agent can work.
/// Require a new producer sample; an old cached green sample cannot settle repair.
fn settle_native_repair(
    execution: &mut NativeRepairExecution,
    deadline: std::time::Instant,
    mut sample: impl FnMut() -> NativeLocalHealth,
) {
    loop {
        let after = sample();
        let new_sample = after.engine_status.last_updated.is_some()
            && after.engine_status.last_updated
                != execution.before_health.engine_status.last_updated;
        let new_owner = after.engine_status.daemon_pid.is_some()
            && after.engine_status.daemon_pid != execution.before_health.engine_status.daemon_pid;
        let blocking_reasons = native_repair_blocking_reasons(&after);
        let useful_service =
            new_sample && new_owner && after.engine_status.fresh && blocking_reasons.is_empty();
        let terminal = after.health_state == "broken" && new_sample && new_owner;
        execution.after_health = Some(after);
        if useful_service || terminal || std::time::Instant::now() >= deadline {
            let after = execution.after_health.as_ref().expect("sampled above");
            if useful_service && !terminal {
                execution.state = "service_recovered".to_string();
                execution.headline = "The local Machine Agent is running again".to_string();
                execution.notes.push(
                    "New local service evidence is verified. Remote connectivity and archive catch-up remain separate health facts.".to_string(),
                );
            } else {
                execution.state = "recovery_pending".to_string();
                execution.headline =
                    "Repair ran, but useful Machine Agent service is not yet verified".to_string();
                let blocking_reasons = native_repair_blocking_reasons(after);
                // A refused start leaves transport unknown too, but the refusal
                // is the cause and names the fix; transport is its consequence.
                let refused = after
                    .reasons
                    .iter()
                    .any(|reason| reason == "engine_startup_refused");
                execution.notes.push(if !blocking_reasons.is_empty() && !refused {
                    native_repair_remaining_action_note(&blocking_reasons)
                } else if after.reasons.is_empty() {
                    "No new producer identity and status were observed. The previous cached snapshot is not recovery proof.".to_string()
                } else {
                    let actions = native_desktop_suggested_action_ids(&after.reasons)
                        .into_iter()
                        .map(|action_id| native_desktop_action_text(&action_id, &after.reasons))
                        .collect::<Vec<_>>();
                    if actions.is_empty() {
                        format!("Remaining local health reasons: {}", after.reasons.join(", "))
                    } else {
                        format!(
                            "Remaining local health reasons: {}. Remaining action: {}",
                            after.reasons.join(", "),
                            actions.join(" ")
                        )
                    }
                });
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn native_repair_blocking_reasons(health: &NativeLocalHealth) -> Vec<String> {
    let mut reasons = health
        .reasons
        .iter()
        .filter(|reason| {
            matches!(
                reason.as_str(),
                "engine_projection_stale"
                    | "engine_reconciliation_failed"
                    | "engine_reconciliation_stale"
                    | "engine_reconciling"
                    | "storage_v2_outbox_unreadable"
                    | "storage_v2_sources_unresolved"
                    | "storage_v2_sources_proof_unknown"
                    | "transport_unavailable"
                    | "ship_stalled"
            )
        })
        .cloned()
        .collect::<Vec<_>>();
    if matches!(
        health.transport.status_reason.as_str(),
        "transport_unavailable" | "ship_stalled"
    ) && !reasons
        .iter()
        .any(|reason| reason == &health.transport.status_reason)
    {
        reasons.push(health.transport.status_reason.clone());
    }
    reasons
}

fn native_repair_remaining_action_note(reasons: &[String]) -> String {
    let actions = native_desktop_suggested_action_ids(reasons)
        .into_iter()
        .map(|action_id| native_desktop_action_text(&action_id, reasons))
        .collect::<Vec<_>>();
    if actions.is_empty() {
        format!(
            "The service restart was observed, but local work remains blocked by: {}.",
            reasons.join(", ")
        )
    } else {
        format!(
            "The service restart was observed, but local work remains blocked by: {}. Remaining action: {}",
            reasons.join(", "),
            actions.join(" ")
        )
    }
}

pub fn embedded_contract() -> anyhow::Result<NativeDeviceContract> {
    contract_from_str(NATIVE_DEVICE_ENTRYPOINTS_JSON)
}

pub fn contract_from_str(raw: &str) -> anyhow::Result<NativeDeviceContract> {
    let contract: NativeDeviceContract =
        serde_json::from_str(raw).context("parsing native device entrypoint contract")?;
    if contract.schema_version != 2 {
        anyhow::bail!(
            "native device command contract schema_version must be 2, got {}",
            contract.schema_version
        );
    }
    if contract.native_owner.binary != "longhouse" {
        anyhow::bail!("native device owner binary must be longhouse");
    }
    if contract.native_owner.namespace != "device" {
        anyhow::bail!("native device owner namespace must be device");
    }
    Ok(contract)
}

fn status_from_contract(contract: &NativeDeviceContract) -> DeviceStatus<'_> {
    DeviceStatus {
        schema_version: contract.schema_version,
        native_owner: &contract.native_owner,
        commands: contract
            .commands
            .iter()
            .map(|command| DeviceCommandStatus {
                id: &command.id,
                status: &command.status,
                native_target_command: &command.native_target_command,
                providers: &command.providers,
            })
            .collect(),
    }
}

fn print_contract_plan(contract: &NativeDeviceContract) {
    println!("native device commands");
    println!();
    print_owner(contract);
    println!("- command groups:");
    for command in &contract.commands {
        println!(
            "  - {}: {} ({})",
            command.id, command.native_target_command, command.status
        );
        println!("    notes: {}", command.notes);
    }
}

fn print_contract_status(contract: &NativeDeviceContract) {
    println!("native device status");
    println!();
    print_owner(contract);
    println!("- command groups:");
    for command in &contract.commands {
        println!(
            "  - {}: {} -> {}",
            command.id, command.status, command.native_target_command
        );
    }
}

fn print_owner(contract: &NativeDeviceContract) {
    println!(
        "- owner: {} {} ({})",
        contract.native_owner.binary, contract.native_owner.namespace, contract.native_owner.status
    );
}

fn engine_status_path(state_root: Option<&Path>) -> anyhow::Result<PathBuf> {
    if let Some(root) = state_root {
        return Ok(root.join("agent").join("engine-status.json"));
    }
    config::get_agent_status_path()
}

fn machine_state_path(state_root: Option<&Path>) -> anyhow::Result<PathBuf> {
    if let Some(root) = state_root {
        return Ok(root.join("machine").join("state.json"));
    }
    Ok(config::get_machine_dir()?.join("state.json"))
}

fn collect_native_local_health(status_path: &Path) -> NativeLocalHealth {
    match std::fs::metadata(status_path) {
        Ok(metadata) => {
            let age_seconds = metadata.modified().ok().map(age_seconds_since);
            match std::fs::read_to_string(status_path) {
                Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                    Ok(Value::Object(map)) => native_health_from_parts(
                        status_path,
                        true,
                        age_seconds,
                        Some(Value::Object(map)),
                        None,
                    ),
                    Ok(_) => native_health_from_parts(
                        status_path,
                        true,
                        age_seconds,
                        None,
                        Some("engine status payload must be a JSON object".to_string()),
                    ),
                    Err(err) => native_health_from_parts(
                        status_path,
                        true,
                        age_seconds,
                        None,
                        Some(format!("parsing engine status JSON: {err}")),
                    ),
                },
                Err(err) => native_health_from_parts(
                    status_path,
                    true,
                    age_seconds,
                    None,
                    Some(format!("reading engine status file: {err}")),
                ),
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            native_health_from_parts(status_path, false, None, None, None)
        }
        Err(err) => native_health_from_parts(
            status_path,
            false,
            None,
            None,
            Some(format!("stat engine status file: {err}")),
        ),
    }
}

/// Summarise launch-recovery receipts, counting only what is still true.
///
/// `known_session_ids` is the set of managed sessions this machine can still
/// see. A receipt says "this launch could not reach the Runtime Host"; once the
/// session it names is gone, that is a past event, not a current fault. Counting
/// those held local health amber indefinitely for a session that had already
/// exited — on the author's machine, a launch that failed during a hosted
/// deploy window kept the menu bar in "needs attention" hours later with
/// nothing wrong and nothing to do.
///
/// This filter is the second line. It cannot trust an empty list (see below),
/// so on a machine with no live managed session every stale receipt counted
/// again. The daemon's observation pass now retires receipts for sessions a
/// complete enumeration no longer sees
/// (`managed_launch_lifecycle::retire_unobserved_retry_receipts`), which is
/// what keeps this alarm about the present. The resumable contract lives in a
/// separate file and is untouched by that.
fn collect_managed_launch_recovery(
    status_path: &Path,
    known_session_ids: &std::collections::HashSet<String>,
) -> NativeManagedLaunchRecoveryStatus {
    let Some(agent_dir) = status_path.parent() else {
        return NativeManagedLaunchRecoveryStatus {
            exhausted_count: 0,
            active_count: 0,
            scan_error: false,
        };
    };
    let mut exhausted_count = 0usize;
    let mut active_count = 0usize;
    let mut scan_error = false;
    for directory_name in ["registration-retries", "outcome-retries"] {
        let directory = agent_dir.join("managed-local").join(directory_name);
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                scan_error = true;
                continue;
            }
        };
        for entry in entries {
            let path = match entry {
                Ok(entry) => entry.path(),
                Err(_) => {
                    scan_error = true;
                    continue;
                }
            };
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let raw = match std::fs::read_to_string(&path) {
                Ok(raw) => Some(raw),
                // A receipt retired between this scan's readdir and its read is
                // ordinary: settling and pruning both rewrite this directory
                // while health walks it. Only a receipt that is present and
                // unreadable is evidence that something is wrong.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => None,
            };
            let payload = match raw.and_then(|raw| serde_json::from_str::<Value>(&raw).ok()) {
                Some(Value::Object(payload)) => payload,
                _ => {
                    scan_error = true;
                    continue;
                }
            };
            // Modern registration receipts settle to `stopped` when the
            // provider exits. That state is direct lifecycle authority: the
            // retry is over and there is no running degraded launch left to
            // surface, even when the provider scan itself returned no rows.
            // `exhausted` is different because a non-retryable failure can
            // exhaust recovery while the provider is still running. Detached
            // launchers use the distinct `abandoned` state for the same reason.
            if directory_name == "registration-retries"
                && matches!(
                    payload.get("registration_state").and_then(Value::as_str),
                    Some("stopped" | "recovered")
                )
            {
                continue;
            }
            // A receipt for a session this machine no longer sees describes a
            // launch that is over. Reporting it as needing attention is a
            // permanent alarm about the past.
            let session_id = payload
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    path.file_stem()
                        .and_then(|stem| stem.to_str())
                        .map(str::to_string)
                });
            // Suppress only against a list we can actually trust. An empty set
            // is not evidence that every session is gone — a provider scan that
            // failed collapses to an empty vector, and treating that as "no
            // sessions exist" would hide every real degraded launch at exactly
            // the moment observation is broken. Same trap
            // `managed_contract_janitor` documents for retained sets.
            let can_trust_the_list = !known_session_ids.is_empty();
            let names_a_known_session = session_id
                .as_deref()
                .is_some_and(|id| known_session_ids.contains(id));
            if can_trust_the_list && !names_a_known_session {
                continue;
            }
            let exhausted =
                payload.get("recovery_exhausted").and_then(Value::as_bool) == Some(true);
            if exhausted {
                exhausted_count = exhausted_count.saturating_add(1);
            } else if directory_name == "registration-retries"
                || payload
                    .get("created_at")
                    .and_then(Value::as_str)
                    .and_then(|created_at| {
                        chrono::DateTime::parse_from_rfc3339(created_at)
                            .ok()
                            .map(|created| {
                                chrono::Utc::now()
                                    .signed_duration_since(created.with_timezone(&chrono::Utc))
                                    .to_std()
                                    .map(|age| age >= OUTCOME_RECOVERY_ACTIVE_GRACE)
                                    .unwrap_or(true)
                            })
                    })
                    .unwrap_or(true)
            {
                // A successful launch leaves an outcome receipt briefly while
                // the detached confirmer runs. Only surface an outcome retry
                // as active recovery after that normal convergence grace.
                active_count = active_count.saturating_add(1);
            }
        }
    }
    NativeManagedLaunchRecoveryStatus {
        exhausted_count,
        active_count,
        scan_error,
    }
}

fn native_runtime_event_outbox_status(value: Option<&Value>) -> NativeRuntimeEventOutboxStatus {
    let Some(object) = value.and_then(Value::as_object) else {
        return NativeRuntimeEventOutboxStatus {
            status: "unknown",
            pending_count: None,
            oldest_pending_at: None,
            age_seconds: None,
            observed_at: None,
            pending_count_is_lower_bound: None,
            saturated: None,
        };
    };
    let pending_count = object.get("pending_count").and_then(Value::as_u64);
    let oldest_pending_at = object
        .get("oldest_pending_at")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    let observed_at = object
        .get("observed_at")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    // Age as of the pass that measured it, the same reading Sauron takes from
    // the heartbeat. A status file that stopped updating is the engine-status
    // freshness check's finding, not a growing queue.
    let parse = |value: &str| {
        chrono::DateTime::parse_from_rfc3339(value)
            .ok()
            .map(|at| at.with_timezone(&chrono::Utc))
    };
    let observed = observed_at.as_deref().and_then(parse);
    let observation_is_valid = observed.is_some();
    let oldest_age = oldest_pending_at
        .as_deref()
        .and_then(parse)
        .zip(observed)
        .map(|(oldest, observed)| {
            observed.signed_duration_since(oldest).num_seconds().max(0) as u64
        });
    let lower_bound = object
        .get("pending_count_is_lower_bound")
        .and_then(Value::as_bool)
        == Some(true)
        || object.get("saturated").and_then(Value::as_bool) == Some(true);
    // The oldest file's wait decides a backlog whatever the count says: an
    // oversized record the pass could not count still waited. Only a count of
    // zero from a pass that saw everything is clear.
    let status = if !observation_is_valid {
        "unknown"
    } else if oldest_age.is_some_and(|age| age >= RUNTIME_EVENT_OUTBOX_STALE_SECONDS) {
        "backlogged"
    } else {
        match pending_count {
            Some(0) if !lower_bound => "clear",
            Some(count) if count > 0 && oldest_age.is_some() => "pending",
            _ => "unknown",
        }
    };
    NativeRuntimeEventOutboxStatus {
        status,
        pending_count,
        oldest_pending_at,
        age_seconds: oldest_age,
        observed_at,
        pending_count_is_lower_bound: object
            .get("pending_count_is_lower_bound")
            .and_then(Value::as_bool),
        saturated: object.get("saturated").and_then(Value::as_bool),
    }
}

fn native_health_from_parts(
    status_path: &Path,
    exists: bool,
    age_seconds: Option<u64>,
    payload: Option<Value>,
    error: Option<String>,
) -> NativeLocalHealth {
    let object = payload.as_ref().and_then(Value::as_object);
    let startup_refused = object
        .and_then(|value| value.get("startup_refused"))
        .and_then(Value::as_bool)
        == Some(true);
    let startup_reason = object
        .and_then(|value| value.get("startup_refusal_kind"))
        .and_then(Value::as_str);
    let local_projection = object
        .and_then(|value| value.get("local_projection"))
        .and_then(Value::as_object);
    let pulse_age_seconds = local_projection
        .and_then(|value| value.get("engine_pulse_at"))
        .and_then(Value::as_str)
        .and_then(rfc3339_age_seconds);
    let effective_age_seconds = pulse_age_seconds.or(age_seconds);
    let is_offline = object
        .and_then(|value| value.get("is_offline"))
        .and_then(Value::as_bool);
    let storage_outbox_value = object.and_then(|value| value.get("storage_v2_outbox"));
    let storage_outbox = storage_outbox_value.and_then(Value::as_object);
    let runtime_event_outbox_value = object.and_then(|value| value.get("runtime_event_outbox"));
    let runtime_event_outbox = native_runtime_event_outbox_status(runtime_event_outbox_value);
    let storage_counter_is_invalid = |key: &str| {
        storage_outbox
            .and_then(|value| value.get(key))
            .is_some_and(|value| value.as_u64().is_none())
    };
    let blocked_source_count = storage_outbox
        .and_then(|value| value.get("blocked_source_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let unresolved_blocked_source_count = storage_outbox
        .and_then(|value| value.get("unresolved_blocked_source_count"))
        .and_then(Value::as_u64);
    let storage_counter_proof_unknown = [
        "blocked_source_count",
        "reconciling_blocked_source_count",
        "unresolved_blocked_source_count",
    ]
    .into_iter()
    .any(storage_counter_is_invalid);
    let blocked_evidence_at_risk_count = storage_outbox
        .and_then(|value| value.get("blocked_evidence_at_risk_count"))
        .and_then(Value::as_u64);
    // Red must mean something is at stake, or it stops being read. A blocked
    // source whose transcript is still on disk is a stuck upload that needs a
    // person eventually and loses nothing; one whose source file is gone is the
    // last copy. Both used to render as a broken machine, which is how 84KB of
    // Aug-3 transcript held this laptop red for three days.
    //
    // Not a weighted score. Two fixed cases, and the unknown case stays red:
    // an engine too old to emit the new counter is not evidence of safety, and
    // the health contract forbids inventing green.
    let storage_block_requires_repair = match (
        unresolved_blocked_source_count,
        blocked_evidence_at_risk_count,
    ) {
        (Some(0), _) => false,
        (Some(_), Some(at_risk)) => at_risk > 0,
        // Unresolved blocks present, but this payload cannot say whether any
        // evidence is at risk. Fail loud.
        (Some(_), None) => true,
        // A legacy payload has no aggregate proof. The latest block kind
        // cannot classify older retained sources without risking false green.
        (None, _) => false,
    };
    let storage_block_proof_unknown = storage_counter_proof_unknown
        || (unresolved_blocked_source_count.is_none() && blocked_source_count > 0);
    let storage_outbox_unreadable = match storage_outbox_value {
        Some(value) if !value.is_object() => true,
        Some(_) => storage_outbox
            .and_then(|value| value.get("error"))
            .is_some_and(|error| match error {
                Value::String(value) => !value.trim().is_empty(),
                _ => !error.is_null(),
            }),
        None => false,
    };
    // A transcript record too large to sync went out as a notice instead.
    // Nothing is stuck, but bytes were left out, so say so while the skip is
    // recent; an old one does not keep the machine yellow for good.
    let transcript_records_skipped = storage_outbox.is_some_and(|value| {
        value
            .get("skipped_record_count")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
            && value
                .get("latest_skipped_record_at")
                .and_then(Value::as_str)
                .and_then(rfc3339_age_seconds)
                .is_some_and(|age| age <= SKIPPED_RECORD_ATTENTION_SECONDS)
    });
    let archive_backlog = object
        .and_then(|value| value.get("archive_backlog"))
        .and_then(Value::as_object);
    let archive_repair_paused = archive_backlog.is_some_and(|value| {
        value.get("mode").and_then(Value::as_str) == Some("paused")
            || value.get("state").and_then(Value::as_str) == Some("paused")
    });
    let archive_dead_lettered = archive_backlog.is_some_and(|value| {
        value
            .get("dead_ranges")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
            || value.get("dead_bytes").and_then(Value::as_u64).unwrap_or(0) > 0
    });
    let mut transport = native_transport_status(object);
    let heartbeat_transport = native_heartbeat_transport_status(object);
    let host_link = object.and_then(|value| value.get("host_link")).cloned();
    let host_link_status = host_link.as_ref().and_then(|value| {
        serde_json::from_value::<crate::host_link::HostLinkStatus>(value.clone()).ok()
    });
    let host_claim_is_valid = host_link_status
        .as_ref()
        .is_some_and(|link| link.has_valid_claim_at(chrono::Utc::now()));
    let host_link_state = host_link_status.as_ref().map(|link| link.state_now());
    let fresh_horizon_secs = host_link_status
        .as_ref()
        .and_then(|link| link.fresh_horizon_secs)
        .filter(|seconds| *seconds > 0)
        .unwrap_or(120);
    let heartbeat_ack_at = host_link_status
        .as_ref()
        .and_then(|link| link.last_acknowledged_at.as_deref())
        .or(heartbeat_transport.last_success_at.as_deref())
        .or_else(|| {
            object
                .and_then(|value| value.get("daemon_started_at"))
                .and_then(Value::as_str)
        });
    let heartbeat_is_stale = heartbeat_ack_at
        .and_then(rfc3339_age_seconds)
        .is_some_and(|age| age >= fresh_horizon_secs);
    let managed_session_count = object
        .and_then(|value| value.get("managed_sessions"))
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let known_session_ids = object
        .and_then(|value| value.get("managed_sessions"))
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get("session_id").and_then(Value::as_str))
                .map(str::to_string)
                .collect::<std::collections::HashSet<_>>()
        })
        .unwrap_or_default();
    let managed_launch_recovery = collect_managed_launch_recovery(status_path, &known_session_ids);

    // A refused start writes the reason and nothing else, so surface it ahead of
    // the generic liveness verdicts. Without this the operator sees only
    // "engine_status_missing", which is true and tells them nothing.
    let startup_refusal = object
        .and_then(|value| value.get("startup_refusal"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut reasons = Vec::new();
    if host_link_state.as_deref() == Some("workspace_gone") {
        reasons.push("workspace_deleted".to_string());
    } else if host_claim_is_valid {
        match host_link_state.as_deref() {
            Some("updating") => reasons.push("host_updating".to_string()),
            Some("slow_update") => reasons.push("host_update_slow".to_string()),
            _ => {}
        }
    } else if heartbeat_is_stale {
        reasons.push("heartbeat_post_failed".to_string());
    }
    if matches!(
        heartbeat_transport.evidence_state.as_str(),
        "disabled" | "failed" | "oversize_evidence" | "rejected" | "unsupported_schema"
    ) {
        reasons.push("heartbeat_evidence_rejected".to_string());
    }
    if heartbeat_transport.evidence_state == "partial" {
        reasons.push("heartbeat_evidence_partial".to_string());
    }
    if let Some(refusal) = startup_refusal.as_deref() {
        reasons.push(format!("startup_refused: {refusal}"));
    }
    // The refusal's own kind leads: it names the fix, while the stale
    // evidence it leaves behind is only a consequence of it.
    if startup_refused {
        reasons.push("engine_startup_refused".to_string());
        if let Some(reason) = startup_reason {
            reasons.push(reason.to_string());
        }
    }
    if error.is_some() {
        reasons.push("engine_status_unreadable".to_string());
    } else if !exists {
        reasons.push("engine_status_missing".to_string());
    } else if effective_age_seconds
        .map(|age| age >= ENGINE_STALE_SECONDS)
        .unwrap_or(false)
    {
        reasons.push("engine_status_stale".to_string());
    } else if effective_age_seconds
        .map(|age| age > ENGINE_FRESH_SECONDS)
        .unwrap_or(false)
    {
        reasons.push("engine_status_aging".to_string());
    } else if exists && error.is_none() && effective_age_seconds.is_none() {
        reasons.push("engine_status_age_unknown".to_string());
    }
    let reconciliation = local_projection
        .and_then(|value| value.get("reconciliation"))
        .and_then(Value::as_object);
    let reconciliation_state = reconciliation
        .and_then(|value| value.get("state"))
        .and_then(Value::as_str);
    let reconciliation_failure_reason = reconciliation
        .and_then(|value| value.get("failure_reason"))
        .and_then(Value::as_str)
        .filter(|reason| !reason.trim().is_empty());
    let last_reconciled_at = local_projection
        .and_then(|value| value.get("last_reconciled_at"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty());
    let last_reconciled_age = last_reconciled_at.and_then(rfc3339_age_seconds);
    let reconciliation_receipt_stale = last_reconciled_at.is_none()
        || last_reconciled_age.is_none_or(|age| age >= RECONCILIATION_STALE_SECONDS);
    if reconciliation_state == Some("failed") || reconciliation_failure_reason.is_some() {
        reasons.push("engine_reconciliation_failed".to_string());
    }
    if reconciliation_state == Some("reconciling")
        && (reconciliation_receipt_stale || reconciliation_failure_reason.is_some())
    {
        // Preserve failure during retry, but do not alarm on routine refresh
        // while a recent completed observation remains valid.
        reasons.push("engine_reconciling".to_string());
        if last_reconciled_at.is_some() && reconciliation_receipt_stale {
            reasons.push("engine_reconciliation_stale".to_string());
        }
    } else if reconciliation_state != Some("failed") && reconciliation_receipt_stale {
        // A pulse or projection refresh does not prove complete session
        // discovery. The first startup attempt gets a more precise reason;
        // an idle/unknown state with no current receipt is stale evidence.
        reasons.push("engine_reconciliation_stale".to_string());
    }
    let projection_age = local_projection
        .and_then(|value| value.get("generated_at"))
        .and_then(Value::as_str)
        .and_then(rfc3339_age_seconds);
    let projection_stale = projection_age.is_some_and(|age| age >= PROJECTION_STALE_SECONDS);
    if projection_stale {
        reasons.push("engine_projection_stale".to_string());
    }
    if startup_refused
        || !exists
        || error.is_some()
        || effective_age_seconds.is_none_or(|age| age >= ENGINE_STALE_SECONDS)
        || projection_stale
    {
        transport = transport_status(
            "unknown",
            "transport_unavailable",
            "Current shipping evidence is unavailable; last-known transport is not current health.",
        );
    }
    if is_offline == Some(true) {
        reasons.push("engine_offline".to_string());
    }
    if archive_dead_lettered {
        reasons.push("archive_dead_lettered".to_string());
    }
    if archive_repair_paused {
        reasons.push("archive_repair_paused".to_string());
    }
    if transcript_records_skipped {
        reasons.push("transcript_records_skipped".to_string());
    }
    if blocked_source_count > 0 && !storage_block_requires_repair {
        reasons.push("storage_v2_sources_blocked".to_string());
        if storage_outbox
            .and_then(|value| value.get("latest_block_kind"))
            .and_then(Value::as_str)
            == Some(crate::state::pending_source_envelope::SERVER_OLDER_KIND)
        {
            reasons.push("server_older_than_engine".to_string());
        }
    }
    if storage_block_proof_unknown {
        reasons.push("storage_v2_sources_proof_unknown".to_string());
    }
    if storage_block_requires_repair {
        reasons.push("storage_v2_sources_unresolved".to_string());
    }
    if storage_outbox_unreadable {
        reasons.push("storage_v2_outbox_unreadable".to_string());
    }
    if runtime_event_outbox.status == "backlogged" {
        reasons.push("runtime_events_backlogged".to_string());
    }
    if managed_launch_recovery.exhausted_count > 0 {
        reasons.push("managed_launch_recovery_exhausted".to_string());
    }
    if managed_launch_recovery.active_count > 0 {
        reasons.push("managed_launch_recovery_active".to_string());
    }
    if managed_launch_recovery.scan_error {
        reasons.push("managed_launch_recovery_unreadable".to_string());
    }
    if reasons.is_empty() && transport.status_reason != "healthy" {
        // Specific local prerequisites and retained-evidence faults own the
        // primary action; transport uncertainty is the fallback explanation.
        reasons.push(transport.status_reason.clone());
    }

    let health_state = if reasons
        .iter()
        .any(|reason| BROKEN_REASONS.contains(&reason.as_str()))
    {
        "broken"
    } else if reasons.is_empty() {
        "healthy"
    } else {
        "degraded"
    }
    .to_string();

    let headline = if startup_refused {
        match startup_reason {
            Some("state_database_corrupt") => {
                "Local state is damaged; retained data needs safe recovery"
            }
            Some("state_database_locked") => "Local state is locked by another writer",
            Some("state_database_readonly") => "The Machine Agent cannot write its local state",
            Some("disk_full") => "The Machine Agent needs free disk space",
            Some("runtime_unavailable") => "The Machine Agent cannot reach the Runtime Host",
            Some("runtime_protocol_unsupported") => {
                "The Runtime Host cannot accept this Machine Agent"
            }
            Some("machine_identity_mismatch") => {
                "This machine's name does not match its device token"
            }
            Some("machine_identity_changed") => {
                "This machine's upload history belongs to a different device"
            }
            _ => "The local Machine Agent could not start",
        }
    } else if reasons
        .iter()
        .any(|reason| reason == "storage_v2_sources_unresolved")
    {
        "Longhouse has unresolved durable source evidence"
    } else if reasons
        .iter()
        .any(|reason| reason == "runtime_events_backlogged")
    {
        "Runtime events are waiting to reach the Runtime Host"
    } else if reasons
        .iter()
        .any(|reason| reason == "managed_launch_recovery_unreadable")
    {
        "Managed session recovery state is unreadable"
    } else if reasons
        .iter()
        .any(|reason| reason == "storage_v2_outbox_unreadable")
    {
        "Source upload state unavailable"
    } else if reasons
        .iter()
        .any(|reason| reason == "managed_launch_recovery_exhausted")
    {
        "Managed session recovery needs attention"
    } else if reasons
        .iter()
        .any(|reason| reason == "engine_reconciliation_failed")
    {
        "Session discovery failed"
    } else if reasons.iter().any(|reason| reason == "engine_reconciling") {
        "Session discovery is in progress"
    } else if reasons
        .iter()
        .any(|reason| reason == "engine_reconciliation_stale")
    {
        "Session discovery is stale"
    } else if reasons
        .iter()
        .any(|reason| reason == "engine_projection_stale")
    {
        "Local status collection stopped making progress"
    } else if reasons.iter().any(|reason| reason == "workspace_deleted") {
        "This workspace was deleted. Run `longhouse uninstall` to remove this machine"
    } else if reasons
        .iter()
        .any(|reason| reason == "server_older_than_engine")
    {
        crate::state::pending_source_envelope::SERVER_OLDER_MESSAGE
    } else if reasons.iter().any(|reason| reason == "host_update_slow") {
        "Update is taking longer than usual"
    } else if reasons.iter().any(|reason| reason == "host_updating") {
        "Longhouse is updating"
    } else if reasons.iter().any(|reason| reason == "engine_status_stale") {
        "The local Machine Agent stopped reporting"
    } else if reasons.iter().any(|reason| reason == "ship_stalled") {
        "Pending uploads are not making progress"
    } else if reasons
        .iter()
        .any(|reason| reason == "transcript_records_skipped")
    {
        "A transcript record was too large to sync"
    } else {
        match health_state.as_str() {
            "healthy" => "Longhouse native health is healthy",
            "degraded" => "Longhouse native health needs attention",
            _ => "Longhouse native health is broken",
        }
    }
    .to_string();

    NativeLocalHealth {
        schema_version: 1,
        collection_tier: "native",
        health_state,
        headline,
        reasons,
        engine_status: NativeEngineStatus {
            path: status_path.display().to_string(),
            exists,
            fresh: exists
                && error.is_none()
                && !startup_refused
                && effective_age_seconds
                    .map(|age| age <= ENGINE_FRESH_SECONDS)
                    .unwrap_or(false),
            age_seconds: effective_age_seconds,
            file_age_seconds: age_seconds,
            error: error.or_else(|| {
                object
                    .and_then(|value| value.get("startup_refusal"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            }),
            last_updated: object
                .and_then(|value| value.get("last_updated"))
                .and_then(Value::as_str)
                .map(str::to_string),
            daemon_pid: object.and_then(|value| value.get("daemon_pid")).cloned(),
            is_offline,
            local_database_bytes: object
                .and_then(|value| value.get("local_database_bytes"))
                .and_then(Value::as_u64),
            reconciliation: local_projection
                .and_then(|value| value.get("reconciliation"))
                .cloned(),
        },
        transport,
        heartbeat_transport,
        host_link,
        managed_sessions: NativeManagedSessionsStatus {
            count: managed_session_count,
        },
        managed_launch_recovery,
        runtime_event_outbox,
        machine_setup: None,
        control_channel: object
            .and_then(|value| value.get("control_channel"))
            .cloned(),
        build: object.and_then(|value| value.get("build")).cloned(),
    }
}

/// Project the native health plus raw engine evidence into the envelope
/// Longhouse.app can decode.
fn native_desktop_health_from_parts(
    health: NativeLocalHealth,
    engine_payload: Option<Value>,
    machine_state: Option<&Value>,
    token_path: Option<String>,
    now: String,
) -> NativeDesktopHealth {
    // Distinguish "the engine reported no sessions" from "we could not read
    // session evidence". The first is a fact; the second must not render as an
    // empty, reassuring session list.
    let session_rows: Option<Vec<NativeDesktopSession>> = engine_payload
        .as_ref()
        .and_then(|value| value.get("sessions"))
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter(|row| row.get("control_path").and_then(Value::as_str) == Some("managed"))
                .map(native_desktop_session_from_row)
                .collect()
        });

    let count_with_state = |state: &str| {
        session_rows.as_ref().map(|rows| {
            rows.iter()
                .filter(|session| session.state.as_deref() == Some(state))
                .count()
        })
    };
    let attached_count = count_with_state("attached");
    let detached_count = count_with_state("detached");
    let degraded_count = count_with_state("degraded");

    let severity = if native_health_is_host_update_only(&health.reasons) {
        "info"
    } else {
        match health.health_state.as_str() {
            "healthy" => "green",
            "degraded" | "setup_required" => "yellow",
            _ => "red",
        }
    }
    .to_string();

    let realtime = machine_state.and_then(|state| {
        let runtime_url = state.get("runtime_url").and_then(Value::as_str)?;
        let machine_name = state.get("machine_name").and_then(Value::as_str)?;
        let token_path = token_path?;
        Some(NativeDesktopRealtime {
            runtime_url: runtime_url.to_string(),
            machine_name: machine_name.to_string(),
            token_path,
            allow_insecure_http: state
                .get("allow_insecure_http")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    });

    let suggested_actions =
        native_desktop_suggested_actions(engine_payload.as_ref(), &health.reasons);
    let suggested_action_ids = native_desktop_suggested_action_ids(&health.reasons);

    NativeDesktopHealth {
        schema_version: 1,
        collection_tier: "native",
        collected_at: now,
        health_state: health.health_state,
        severity,
        headline: health.headline,
        reasons: health.reasons,
        heartbeat_transport: health.heartbeat_transport,
        host_link: health.host_link,
        suggested_actions,
        suggested_action_ids,
        engine_status: NativeDesktopEngineStatus {
            path: health.engine_status.path,
            exists: health.engine_status.exists,
            fresh: health.engine_status.fresh,
            age_seconds: health.engine_status.age_seconds,
            error: health.engine_status.error,
            payload: native_desktop_engine_payload(engine_payload.as_ref()),
        },
        transport: health.transport,
        runtime_event_outbox: health.runtime_event_outbox,
        managed_summary: NativeDesktopManagedSummary {
            attached_count,
            detached_count,
            degraded_count,
            latest_activity_at: None,
        },
        managed_launch_recovery: health.managed_launch_recovery,
        machine_setup: health.machine_setup,
        managed_sessions: session_rows,
        realtime,
        control_channel: health.control_channel,
        build: health.build,
    }
}

/// Prune raw engine-status evidence down to high-signal facts consumed by Desktop
/// health and operator diagnostics, dropping high-cardinality machine evidence
/// blobs (hundreds of continuation contracts, transcript scopes, identities)
/// that inflate local-health output by thousands of lines.
fn native_desktop_engine_payload(payload: Option<&Value>) -> Option<Value> {
    let object = payload.and_then(Value::as_object)?;
    let mut pruned = serde_json::Map::new();
    for key in [
        "version",
        "daemon_pid",
        "last_ship_at",
        "last_updated",
        "storage_v2_outbox",
        "runtime_event_outbox",
        "archive_backlog",
        "parse_error_count_1h",
        "source_rotations_deferred_1h",
        "disk_free_bytes",
        "is_offline",
        "local_projection",
        "shipping_progress",
        "heartbeat_transport",
        "startup_refused",
        "startup_refusal_kind",
        "startup_refusal",
        "sessions",
        "build",
    ] {
        if let Some(value) = object.get(key) {
            pruned.insert(key.to_string(), value.clone());
        }
    }
    Some(Value::Object(pruned))
}

fn native_desktop_action_text(action_id: &str, reasons: &[String]) -> String {
    match action_id {
        "sign_in" => {
            "Sign in: longhouse auth --url <your-longhouse-url>, then longhouse machine repair --repair-service"
                .to_string()
        }
        "adopt_device_identity" => format!(
            "Connect as the device the token belongs to: {}",
            crate::config::adopt_device_identity_command()
        ),
        "uninstall_machine" => {
            "This workspace was deleted. Run: longhouse uninstall (it skips the server step when the workspace is gone)"
                .to_string()
        }
        "inspect_local_health" => "Run: longhouse local-health --json".to_string(),
        "inspect_storage_source" => {
            "Run: longhouse shipping inspect --json and inspect the retained source evidence."
                .to_string()
        }
        "inspect_storage_outbox" => {
            "Inspect the storage-v2 outbox with: longhouse local-health --json".to_string()
        }
        "inspect_runtime_event_outbox" => {
            "Inspect runtime_event_outbox in engine-status.json and read Machine Agent logs; do not remove queued event files.".to_string()
        }
        "inspect_shipping"
            if reasons
                .iter()
                .any(|reason| reason == "transcript_records_skipped") =>
        {
            "A transcript record too large to sync was skipped. The rest of the session synced, and its timeline shows a notice where the record was. Details: longhouse local-health --json (storage_v2_outbox).".to_string()
        }
        "inspect_shipping" => {
            "Inspect shipping evidence with: longhouse shipping inspect --json".to_string()
        }
        "inspect_transport" => {
            "Inspect transport and retry state with: longhouse local-health --json".to_string()
        }
        "repair_machine"
            if reasons.iter().any(|reason| {
                matches!(
                    reason.as_str(),
                    "service_not_installed" | "service_artifact_mismatch"
                )
            }) =>
        {
            "Run: longhouse machine repair --repair-service --json".to_string()
        }
        "inspect_managed_session" => {
            "Inspect the affected managed session and local recovery files.".to_string()
        }
        "repair_machine" => "Run: longhouse machine repair --json".to_string(),
        "free_disk_space" => {
            "Free local disk space, then rerun: longhouse local-health --json".to_string()
        }
        "stop_managed_bridge" => "Inspect the exact managed bridge before stopping it.".to_string(),
        "inspect_archive" => "Inspect archive repair state with: longhouse local-health --json".to_string(),
        "inspect_provider" => {
            "Inspect the installed provider and its supported Longhouse surface.".to_string()
        }
        _ => format!("Run the scoped Longhouse action: {action_id}"),
    }
}

fn native_desktop_suggested_actions(
    engine_payload: Option<&Value>,
    reasons: &[String],
) -> Vec<String> {
    let mut actions = Vec::new();
    let has_storage_action = reasons.iter().any(|reason| {
        matches!(
            reason.as_str(),
            "storage_v2_sources_blocked"
                | "storage_v2_sources_unresolved"
                | "storage_v2_sources_proof_unknown"
        )
    });
    let storage_proof_unknown = reasons
        .iter()
        .any(|reason| reason == "storage_v2_sources_proof_unknown");
    let has_storage_outbox_action = reasons
        .iter()
        .any(|reason| reason == "storage_v2_outbox_unreadable");
    let has_managed_session_action = reasons.iter().any(|reason| {
        matches!(
            reason.as_str(),
            "managed_launch_recovery_exhausted"
                | "managed_launch_recovery_active"
                | "managed_launch_recovery_unreadable"
        )
    });
    if has_storage_action {
        let outbox = engine_payload
            .and_then(|value| value.get("storage_v2_outbox"))
            .and_then(Value::as_object);
        let unresolved_count = outbox
            .and_then(|value| value.get("unresolved_blocked_source_count"))
            .and_then(Value::as_u64);
        let source_epoch = outbox
            .and_then(|value| {
                if unresolved_count.unwrap_or(0) > 0 {
                    value.get("latest_unresolved_block_source_epoch")
                } else {
                    value.get("latest_block_source_epoch")
                }
            })
            .and_then(Value::as_str);
        let inspect_command = source_epoch
            .filter(|value| !value.trim().is_empty())
            .map(|value| format!("longhouse shipping inspect --source-epoch {value} --json"))
            .unwrap_or_else(|| "longhouse shipping inspect --json".to_string());
        actions.extend(match unresolved_count {
            Some(unresolved) if unresolved > 0 => vec![
                format!("Inspect retained source evidence with {inspect_command} before retrying or discarding it."),
            ],
            Some(_) if !storage_proof_unknown => vec![
                format!("Inspect retained source evidence: {inspect_command}."),
            ],
            _ => vec![
                "Update Longhouse and inspect the retained source evidence."
                    .to_string(),
            ],
        });
    }
    if has_storage_outbox_action {
        actions.extend([
            "Run: longhouse local-health --json".to_string(),
            "Inspect the storage-v2 outbox error in engine-status.json.".to_string(),
        ]);
    }
    if reasons
        .iter()
        .any(|reason| reason == "managed_launch_recovery_exhausted")
    {
        actions.push(
            "Automatic managed-launch recovery has stopped. Inspect the affected session and local recovery files, then use the scoped managed-session action.".to_string(),
        );
    }
    if reasons.iter().any(|reason| {
        matches!(
            reason.as_str(),
            "managed_launch_recovery_active" | "managed_launch_recovery_unreadable"
        )
    }) {
        actions.push(
            "Inspect the affected managed session and local recovery files while registration recovers."
                .to_string(),
        );
    }
    if !actions.is_empty() {
        for action_id in native_desktop_suggested_action_ids(reasons) {
            let already_explained = match action_id.as_str() {
                "inspect_storage_source" => has_storage_action,
                "inspect_storage_outbox" => has_storage_outbox_action,
                "inspect_managed_session" => has_managed_session_action,
                _ => false,
            };
            if !already_explained {
                actions.push(native_desktop_action_text(&action_id, reasons));
            }
        }
        return actions;
    }
    native_desktop_suggested_action_ids(reasons)
        .into_iter()
        .map(|action_id| native_desktop_action_text(&action_id, reasons))
        .collect()
}

fn native_health_is_host_update_only(reasons: &[String]) -> bool {
    !reasons.is_empty()
        && reasons
            .iter()
            .all(|reason| matches!(reason.as_str(), "host_updating" | "host_update_slow"))
}

fn native_desktop_suggested_action_ids(reasons: &[String]) -> Vec<String> {
    let mut action_ids = Vec::new();
    for reason in reasons {
        let action_id = match reason.as_str() {
            "machine_setup_required" => "sign_in",
            "machine_identity_mismatch" => "adopt_device_identity",
            "service_stopped"
            | "engine_status_missing"
            | "engine_status_unreadable"
            | "engine_status_stale"
            | "engine_projection_stale"
            | "state_database_corrupt" => "repair_machine",
            "engine_status_age_unknown"
            | "engine_status_aging"
            | "engine_status_sessions_invalid"
            | "engine_status_sessions_missing"
            | "state_database_locked"
            | "state_database_readonly"
            | "engine_reconciliation_failed"
            | "engine_reconciliation_stale"
            | "engine_reconciling"
            | "state_database_unavailable" => "inspect_local_health",
            "workspace_deleted" => "uninstall_machine",
            "storage_v2_sources_blocked"
            | "storage_v2_sources_unresolved"
            | "storage_v2_sources_proof_unknown" => "inspect_storage_source",
            "storage_v2_outbox_unreadable" => "inspect_storage_outbox",
            "runtime_events_backlogged" => "inspect_runtime_event_outbox",
            "reported_offline"
            | "heartbeat_post_failed"
            | "heartbeat_evidence_rejected"
            | "heartbeat_evidence_partial"
            | "heartbeat_stale"
            | "engine_offline"
            | "transport_unavailable"
            | "runtime_unavailable"
            | "runtime_protocol_unsupported"
            | "server_errors"
            | "connect_errors"
            | "ship_stalled"
            | "rate_limited"
            | "retryable_client_errors" => "inspect_transport",
            "payload_rejected"
            | "payload_too_large"
            | "parse_errors"
            | "spool_dead"
            | "spool_dead_letters"
            | "outbox_stuck"
            | "transcript_records_skipped" => "inspect_shipping",
            "archive_dead_lettered" | "archive_repair_paused" => "inspect_archive",
            "disk_critically_low" | "disk_low" | "disk_full" => "free_disk_space",
            "managed_session_control_degraded"
            | "managed_session_detached"
            | "managed_unknown_phase"
            | "managed_launch_recovery_exhausted"
            | "managed_launch_recovery_active"
            | "managed_launch_recovery_unreadable" => "inspect_managed_session",
            "orphaned_managed_bridge" => "stop_managed_bridge",
            "provider_cli_version_unknown"
            | "provider_live_route_e2e_warning"
            | "provider_release_blocked"
            | "provider_support_needs_attention" => "inspect_provider",
            "service_generation_mismatch"
            | "service_artifact_mismatch"
            | "service_machine_name_mismatch"
            | "service_not_installed"
            | "sync_not_running"
            | "service_state_hash_mismatch" => "repair_machine",
            _ => continue,
        };
        if !action_ids.iter().any(|existing| existing == action_id) {
            action_ids.push(action_id.to_string());
        }
    }
    if !reasons.is_empty() && action_ids.is_empty() && !native_health_is_host_update_only(reasons) {
        action_ids.push("inspect_local_health".to_string());
    }
    action_ids
}

fn native_desktop_session_from_row(row: &Value) -> NativeDesktopSession {
    let text = |key: &str| row.get(key).and_then(Value::as_str).map(str::to_string);
    let bridge = row.get("bridge");
    NativeDesktopSession {
        session_id: text("session_id"),
        provider: text("provider"),
        workspace_label: row
            .get("workspace")
            .and_then(|value| value.get("label"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| text("workspace_label")),
        timeline_title: text("timeline_title"),
        first_user_message: text("first_user_message"),
        title_state: text("title_state"),
        title_source: text("title_source"),
        state: text("state"),
        bridge_status: bridge
            .and_then(|value| value.get("status"))
            .and_then(Value::as_str)
            .map(str::to_string),
        bridge_pid: bridge
            .and_then(|value| value.get("pid"))
            .and_then(Value::as_u64),
        bridge_heartbeat_at: bridge
            .and_then(|value| value.get("heartbeat_at"))
            .and_then(Value::as_str)
            .map(str::to_string),
        launch_mode: bridge
            .and_then(|value| value.get("launch_mode"))
            .and_then(Value::as_str)
            .map(str::to_string),
        ui_attached: bridge
            .and_then(|value| value.get("ui_attached"))
            .and_then(Value::as_bool),
        ui_presence: bridge
            .and_then(|value| value.get("ui_presence"))
            .and_then(Value::as_str)
            .map(str::to_string),
        reason_codes: row
            .get("reason_codes")
            .and_then(Value::as_array)
            .map(|codes| {
                codes
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            }),
    }
}

fn rfc3339_age_seconds(value: &str) -> Option<u64> {
    let observed = chrono::DateTime::parse_from_rfc3339(value)
        .ok()?
        .with_timezone(&chrono::Utc);
    Some(
        chrono::Utc::now()
            .signed_duration_since(observed)
            .num_seconds()
            .max(0) as u64,
    )
}

fn collect_native_repair_plan(state_root: Option<&Path>) -> anyhow::Result<NativeRepairPlan> {
    let status_path = engine_status_path(state_root)?;
    let machine_path = machine_state_path(state_root)?;
    let engine_health = collect_native_local_health(&status_path);
    let machine_state = collect_native_machine_state(&machine_path);
    Ok(native_repair_plan_from_parts(
        engine_health,
        machine_state,
        state_root.map(|path| path.display().to_string()),
    ))
}

fn collect_native_repair_execution(
    state_root: Option<&Path>,
    dry_run: bool,
    repair_service: bool,
) -> anyhow::Result<NativeRepairExecution> {
    let home = home_dir()?;
    if repair_service {
        collect_native_service_artifact_repair_execution_with_runner(
            state_root,
            dry_run,
            NativeServicePlatform::current(),
            &home,
            NativeServiceRepairOptions::default(),
            run_service_manager_command,
        )
    } else {
        let existing_service = service_path(NativeServicePlatform::current(), &home);
        collect_native_repair_execution_with_runner(
            state_root,
            dry_run,
            NativeServicePlatform::current(),
            &home,
            |command| run_restart_command(command, existing_service.as_deref()),
        )
    }
}

fn collect_native_repair_execution_with_runner<F>(
    state_root: Option<&Path>,
    dry_run: bool,
    platform: NativeServicePlatform,
    home: &Path,
    mut restart_runner: F,
) -> anyhow::Result<NativeRepairExecution>
where
    F: FnMut(&NativeRestartCommand) -> Result<(), String>,
{
    let status_path = engine_status_path(state_root)?;
    let machine_path = machine_state_path(state_root)?;
    let before_health = collect_native_local_health(&status_path);
    let machine_state = collect_native_machine_state(&machine_path);

    if !machine_state.configured {
        return Ok(native_repair_execution_result(
            dry_run,
            "rejected_native_setup",
            "Longhouse needs machine setup before native repair can run",
            Vec::new(),
            machine_state,
            None,
            before_health,
            None,
            vec![
                "Authenticate first with LONGHOUSE_DEVICE_TOKEN=... longhouse auth --url <runtime-url>.",
                "Then run longhouse machine repair --repair-service to install the native Machine Agent service.",
            ],
        ));
    }

    let service = collect_native_repair_service_status(platform, home, state_root);
    if platform == NativeServicePlatform::Unsupported {
        return Ok(native_repair_execution_result(
            dry_run,
            "rejected_unsupported_platform",
            "Native repair is not available on this platform yet",
            Vec::new(),
            machine_state,
            Some(service),
            before_health,
            None,
            vec!["Repair supports existing launchd and systemd user services only."],
        ));
    }

    if !service.exists {
        return Ok(native_repair_execution_result(
            dry_run,
            "rejected_no_service",
            "Longhouse has no existing Machine Agent service to restart",
            Vec::new(),
            machine_state,
            Some(service),
            before_health,
            None,
            vec![
                "Run longhouse machine repair --repair-service to create the native Machine Agent service.",
            ],
        ));
    }

    if service.error.is_some() {
        return Ok(native_repair_execution_result(
            dry_run,
            "failed",
            "Longhouse could not inspect the existing Machine Agent service",
            Vec::new(),
            machine_state,
            Some(service),
            before_health,
            None,
            vec!["Native repair refused to restart a service it could not inspect."],
        ));
    }

    if service.longhouse_home_matches != Some(true) {
        return Ok(native_repair_execution_result(
            dry_run,
            "rejected_service_mismatch",
            "Longhouse refused to restart a service for a different state root",
            Vec::new(),
            machine_state,
            Some(service),
            before_health,
            None,
            vec![
                "The existing service must declare the same LONGHOUSE_HOME as the requested state root.",
                "Native repair avoids touching ambiguous or unrelated installs.",
            ],
        ));
    }

    if service.native_engine_matches != Some(true) {
        return Ok(native_repair_execution_result(
            dry_run,
            "rejected_service_mismatch",
            "Longhouse refused to restart an unrecognized Machine Agent service",
            Vec::new(),
            machine_state,
            Some(service),
            before_health,
            None,
            vec!["The service must use the paired longhouse-engine executable."],
        ));
    }

    let Some(command) = restart_command(platform) else {
        return Ok(native_repair_execution_result(
            dry_run,
            "rejected_unsupported_platform",
            "Native repair is not available on this platform yet",
            Vec::new(),
            machine_state,
            Some(service),
            before_health,
            None,
            vec!["Repair supports existing launchd and systemd user services only."],
        ));
    };

    // A structurally corrupt state database is a different fault with a
    // different remedy, and restarting into it just resumes the failure loop —
    // the observed machine logged 290,944 identical open failures that way.
    let corrupt_state_db = state_database_needs_recovery(&status_path);
    if let Some(db_path) = corrupt_state_db {
        let Some((stop_command, start_command)) =
            recovery_service_commands(platform, Path::new(&service.path))
        else {
            unreachable!("supported repair platform must have recovery service commands")
        };
        return Ok(native_repair_state_recovery(
            dry_run,
            platform,
            &stop_command,
            &start_command,
            &db_path,
            machine_state,
            service,
            before_health,
            &status_path,
            restart_runner,
        ));
    }

    if dry_run {
        return Ok(native_repair_execution_result(
            true,
            "dry_run_planned",
            "Longhouse can restart the existing Machine Agent service",
            vec![NativeRepairExecutionAction {
                id: "restart_machine_agent_service",
                label: "Restart existing Machine Agent service",
                status: "planned",
                platform: platform.as_str(),
                command: Some(command.display),
                error: None,
            }],
            machine_state,
            Some(service),
            before_health,
            None,
            vec![
                "Dry run only; no service restart was attempted.",
                "Native repair does not regenerate service files, hooks, desktop artifacts, or tokens.",
            ],
        ));
    }

    match restart_runner(&command) {
        Ok(()) => {
            let after_health = collect_native_local_health(&status_path);
            Ok(native_repair_execution_result(
                false,
                "completed",
                "Longhouse restarted the existing Machine Agent service",
                vec![NativeRepairExecutionAction {
                    id: "restart_machine_agent_service",
                    label: "Restart existing Machine Agent service",
                    status: "completed",
                    platform: platform.as_str(),
                    command: Some(command.display),
                    error: None,
                }],
                machine_state,
                Some(service),
                before_health,
                Some(after_health),
                vec![
                    "Native repair restarted only the existing service manager entry.",
                    "Native health is sampled immediately after restart and may still be warming up.",
                ],
            ))
        }
        Err(error) => Ok(native_repair_execution_result(
            false,
            "failed",
            "Longhouse failed to restart the existing Machine Agent service",
            vec![NativeRepairExecutionAction {
                id: "restart_machine_agent_service",
                label: "Restart existing Machine Agent service",
                status: "failed",
                platform: platform.as_str(),
                command: Some(command.display),
                error: Some(error),
            }],
            machine_state,
            Some(service),
            before_health,
            None,
            vec![
                "Native repair did not attempt any fallback process killing or file regeneration.",
            ],
        )),
    }
}

/// The shipper database when it is present and structurally corrupt, otherwise
/// `None`.
///
/// Resolved from the engine status path rather than the raw `state_root`, which
/// is `None` for the ordinary invocation — the status file already sits in the
/// agent directory the database shares, so one resolution serves both.
fn state_database_needs_recovery(status_path: &Path) -> Option<PathBuf> {
    let db_path = status_path.parent()?.join("longhouse-shipper.db");
    if !db_path.exists() {
        return None;
    }
    crate::state::recover::needs_recovery(&db_path).then_some(db_path)
}

/// Recover the state database, then restart the agent onto it.
#[allow(clippy::too_many_arguments)]
fn native_repair_state_recovery<F>(
    dry_run: bool,
    platform: NativeServicePlatform,
    stop_command: &NativeRestartCommand,
    start_command: &NativeRestartCommand,
    db_path: &Path,
    machine_state: NativeMachineStateStatus,
    service: NativeRepairServiceStatus,
    before_health: NativeLocalHealth,
    status_path: &Path,
    mut command_runner: F,
) -> NativeRepairExecution
where
    F: FnMut(&NativeRestartCommand) -> Result<(), String>,
{
    if dry_run {
        return native_repair_execution_result(
            true,
            "dry_run_planned",
            "Longhouse can stop the Machine Agent, recover its corrupt state database, and start it again",
            vec![
                NativeRepairExecutionAction {
                    id: "stop_machine_agent_service",
                    label: "Stop existing Machine Agent service",
                    status: "planned",
                    platform: platform.as_str(),
                    command: Some(stop_command.display.clone()),
                    error: None,
                },
                NativeRepairExecutionAction {
                    id: "recover_state_database",
                    label: "Recover the corrupt shipper state database",
                    status: "planned",
                    platform: platform.as_str(),
                    command: Some(format!("recover {} after service stop", db_path.display())),
                    error: None,
                },
                NativeRepairExecutionAction {
                    id: "start_machine_agent_service",
                    label: "Start existing Machine Agent service",
                    status: "planned",
                    platform: platform.as_str(),
                    command: Some(start_command.display.clone()),
                    error: None,
                },
            ],
            machine_state,
            Some(service),
            before_health,
            None,
            vec![
                "Dry run only; the service was not stopped and the state database was not modified.",
                "The corrupt database is kept alongside the recovered one, never deleted.",
            ],
        );
    }

    let stopped_action = match command_runner(stop_command) {
        Ok(()) => NativeRepairExecutionAction {
            id: "stop_machine_agent_service",
            label: "Stop existing Machine Agent service",
            status: "completed",
            platform: platform.as_str(),
            command: Some(stop_command.display.clone()),
            error: None,
        },
        Err(error) => {
            return native_repair_execution_result(
                false,
                "failed",
                "Longhouse could not stop the Machine Agent safely",
                vec![NativeRepairExecutionAction {
                    id: "stop_machine_agent_service",
                    label: "Stop existing Machine Agent service",
                    status: "failed",
                    platform: platform.as_str(),
                    command: Some(stop_command.display.clone()),
                    error: Some(error),
                }],
                machine_state,
                Some(service),
                before_health,
                None,
                vec!["The database was not modified because the writer could not be stopped."],
            );
        }
    };

    let recovery = match crate::state::recover::recover_state_database(db_path, false) {
        Ok(report) => report,
        Err(error) => {
            return native_repair_execution_result(
                false,
                "failed",
                "Longhouse could not recover the shipper state database",
                vec![
                    stopped_action,
                    NativeRepairExecutionAction {
                        id: "recover_state_database",
                        label: "Recover the corrupt shipper state database",
                        status: "failed",
                        platform: platform.as_str(),
                        command: Some(format!("recover {}", db_path.display())),
                        error: Some(error.to_string()),
                    },
                ],
                machine_state,
                Some(service),
                before_health,
                None,
                vec![
                    "Recovery installs nothing until every check passes, and restores the \
                     original if the final swap fails.",
                    "The service remains stopped so it cannot retry against a corrupt database.",
                ],
            );
        }
    };

    let recovered_action = NativeRepairExecutionAction {
        id: "recover_state_database",
        label: "Recover the corrupt shipper state database",
        status: "completed",
        platform: platform.as_str(),
        command: Some(format!(
            "recovered {} rows into {}",
            recovery.total_recovered(),
            db_path.display()
        )),
        error: None,
    };

    match command_runner(start_command) {
        Ok(()) => {
            let after_health = collect_native_local_health(status_path);
            native_repair_execution_result(
                false,
                "completed",
                "Longhouse recovered the state database and restarted the Machine Agent",
                vec![
                    stopped_action,
                    recovered_action,
                    NativeRepairExecutionAction {
                        id: "start_machine_agent_service",
                        label: "Start existing Machine Agent service",
                        status: "completed",
                        platform: platform.as_str(),
                        command: Some(start_command.display.clone()),
                        error: None,
                    },
                ],
                machine_state,
                Some(service),
                before_health,
                Some(after_health),
                vec![
                    "Recovered lanes resync to the host watermark on their next ship.",
                    "The corrupt database was kept, not deleted.",
                ],
            )
        }
        Err(error) => native_repair_execution_result(
            false,
            "failed",
            "Longhouse recovered the state database but could not restart the Machine Agent",
            vec![
                stopped_action,
                recovered_action,
                NativeRepairExecutionAction {
                    id: "start_machine_agent_service",
                    label: "Start existing Machine Agent service",
                    status: "failed",
                    platform: platform.as_str(),
                    command: Some(start_command.display.clone()),
                    error: Some(error),
                },
            ],
            machine_state,
            Some(service),
            before_health,
            None,
            vec!["The database is recovered; the service still needs a restart."],
        ),
    }
}

fn native_repair_execution_result(
    dry_run: bool,
    state: &str,
    headline: &str,
    actions: Vec<NativeRepairExecutionAction>,
    machine_state: NativeMachineStateStatus,
    service: Option<NativeRepairServiceStatus>,
    before_health: NativeLocalHealth,
    after_health: Option<NativeLocalHealth>,
    notes: Vec<&'static str>,
) -> NativeRepairExecution {
    NativeRepairExecution {
        schema_version: 1,
        collection_tier: "native_write",
        repair_mode: "existing_service_restart",
        dry_run,
        state: state.to_string(),
        headline: headline.to_string(),
        actions,
        machine_state,
        service,
        before_health,
        after_health,
        notes: notes.into_iter().map(str::to_string).collect(),
    }
}

fn collect_native_service_artifact_repair_execution_with_runner<F>(
    state_root: Option<&Path>,
    dry_run: bool,
    platform: NativeServicePlatform,
    home: &Path,
    options: NativeServiceRepairOptions,
    mut command_runner: F,
) -> anyhow::Result<NativeRepairExecution>
where
    F: FnMut(&NativeServiceManagerCommand) -> Result<(), String>,
{
    let status_path = engine_status_path(state_root)?;
    let machine_path = machine_state_path(state_root)?;
    let before_health = collect_native_local_health(&status_path);
    let machine_status = collect_native_machine_state(&machine_path);

    if platform == NativeServicePlatform::Unsupported {
        return Ok(native_service_repair_execution_result(
            dry_run,
            "rejected_unsupported_platform",
            "Native service repair is not available on this platform yet",
            Vec::new(),
            machine_status,
            None,
            before_health,
            None,
            vec!["Service repair supports launchd and systemd user services only."],
        ));
    }

    if !options.allow_scratch_home {
        if let Some(reason) = stable_home_rejection(state_root, home) {
            return Ok(native_service_repair_execution_result(
                dry_run,
                "rejected_scratch_home",
                "Longhouse refused to install a global service for scratch state",
                Vec::new(),
                machine_status,
                None,
                before_health,
                None,
                vec![reason],
            ));
        }
    }

    let machine_detail = match collect_native_machine_state_detail(&machine_path) {
        Ok(detail) => detail,
        Err((state, status, note)) => {
            return Ok(native_service_repair_execution_result(
                dry_run,
                state,
                "Longhouse needs complete machine state before native service repair can run",
                Vec::new(),
                status,
                None,
                before_health,
                None,
                vec![note],
            ));
        }
    };

    let service = collect_native_repair_service_status(platform, home, state_root);
    if service.exists {
        if service.error.is_some() {
            return Ok(native_service_repair_execution_result(
                dry_run,
                "rejected_existing_service_ambiguous",
                "Longhouse could not safely inspect the existing Machine Agent service",
                Vec::new(),
                machine_detail.status,
                Some(service),
                before_health,
                None,
                vec![
                    "Native service repair refused to rewrite a service file it could not inspect.",
                ],
            ));
        }
        if service.longhouse_home_matches == Some(false) {
            return Ok(native_service_repair_execution_result(
                dry_run,
                "rejected_existing_service_mismatch",
                "Longhouse refused to rewrite a service for a different state root",
                Vec::new(),
                machine_detail.status,
                Some(service),
                before_health,
                None,
                vec!["The existing service must declare the target LONGHOUSE_HOME before native service repair can rewrite it."],
            ));
        }
        if service.longhouse_home_matches != Some(true) {
            return Ok(native_service_repair_execution_result(
                dry_run,
                "rejected_existing_service_ambiguous",
                "Longhouse refused to rewrite an ambiguous Machine Agent service",
                Vec::new(),
                machine_detail.status,
                Some(service),
                before_health,
                None,
                vec!["The existing service must positively identify its LONGHOUSE_HOME before native service repair can rewrite it."],
            ));
        }
        if let Some(reason) = existing_service_rewrite_rejection(platform, home) {
            return Ok(native_service_repair_execution_result(
                dry_run,
                "rejected_existing_service_ambiguous",
                "Longhouse refused to rewrite an unsafe service artifact",
                Vec::new(),
                machine_detail.status,
                Some(service),
                before_health,
                None,
                vec![reason],
            ));
        }
    }

    let artifact = match build_native_service_artifact_plan(
        platform,
        home,
        state_root,
        &machine_detail,
        options.engine_executable_override.as_deref(),
    ) {
        Ok(plan) => plan,
        Err(note) => {
            return Ok(native_service_repair_execution_result(
                dry_run,
                "rejected_engine_executable_unavailable",
                "Longhouse could not resolve an installed longhouse-engine binary",
                Vec::new(),
                machine_detail.status,
                Some(service),
                before_health,
                None,
                vec![note],
            ));
        }
    };

    if dry_run {
        return Ok(native_service_repair_execution_result(
            true,
                "dry_run_planned",
                "Longhouse can repair the stable Machine Agent service artifact",
            service_artifact_actions(&artifact, true, service.exists, None),
            machine_detail.status,
            Some(service),
            before_health,
            None,
            vec![
                "Dry run only; no service file was written and no service manager command was run.",
                "Native service repair does not touch tokens, hooks, Desktop App artifacts, backlog, or machine state.",
            ],
        ));
    }

    let mut actions = Vec::new();
    let predecessor = if service.exists {
        match fs::read_to_string(&artifact.service_path) {
            Ok(content) => Some(content),
            Err(error) => {
                actions.push(NativeRepairExecutionAction {
                    id: "read_service_file",
                    label: "Retain existing Machine Agent service file",
                    status: "failed",
                    platform: artifact.platform.as_str(),
                    command: Some(format!("read {}", artifact.service_path.display())),
                    error: Some(redact_service_error(
                        &format!("reading predecessor service file: {error}"),
                        &artifact.redactions,
                    )),
                });
                return Ok(native_service_repair_execution_result(
                    false,
                    "failed",
                    "Longhouse could not retain the existing Machine Agent service artifact",
                    actions,
                    machine_detail.status,
                    Some(service),
                    before_health,
                    None,
                    vec![
                        "Native service repair refused to replace a positively identified service without retaining its original bytes.",
                    ],
                ));
            }
        }
    } else {
        None
    };
    if let Err(error) = write_service_artifact(&artifact) {
        actions.push(NativeRepairExecutionAction {
            id: "write_service_file",
            label: "Write Machine Agent service file",
            status: "failed",
            platform: artifact.platform.as_str(),
            command: Some(format!("write {}", artifact.service_path.display())),
            error: Some(redact_service_error(&error, &artifact.redactions)),
        });
        return Ok(native_service_repair_execution_result(
            false,
            "failed",
            "Longhouse failed to write the Machine Agent service artifact",
            actions,
            machine_detail.status,
            Some(service),
            before_health,
            None,
            vec!["Native service repair stopped before running service-manager commands."],
        ));
    }
    actions.push(NativeRepairExecutionAction {
        id: "write_service_file",
        label: "Write Machine Agent service file",
        status: "completed",
        platform: artifact.platform.as_str(),
        command: Some(format!("write {}", artifact.service_path.display())),
        error: None,
    });

    let mut completed_manager_commands = Vec::new();
    for command in service_manager_commands(&artifact, service.exists) {
        match command_runner(&command) {
            Ok(()) => {
                completed_manager_commands.push(command.clone());
                actions.push(NativeRepairExecutionAction {
                    id: command.id,
                    label: command.label,
                    status: "completed",
                    platform: artifact.platform.as_str(),
                    command: Some(command.display),
                    error: None,
                });
            }
            Err(error) => {
                actions.push(NativeRepairExecutionAction {
                    id: command.id,
                    label: command.label,
                    status: "failed",
                    platform: artifact.platform.as_str(),
                    command: Some(command.display),
                    error: Some(redact_service_error(&error, &artifact.redactions)),
                });
                let (rollback_actions, rollback_notes) = rollback_service_artifact(
                    &artifact,
                    service.exists,
                    predecessor.as_deref(),
                    &completed_manager_commands,
                    &mut command_runner,
                );
                let rollback_failed = rollback_actions
                    .iter()
                    .any(|action| action.status == "failed");
                actions.extend(rollback_actions);
                let mut notes =
                    vec!["Native service repair does not kill fallback processes.".to_string()];
                notes.extend(rollback_notes);
                if rollback_failed {
                    notes.push(
                        "The service artifact or its prior authority could not be fully restored; native service state is unverified.".to_string(),
                    );
                }
                return Ok(native_service_repair_execution_result(
                    false,
                    "failed",
                    "Longhouse failed to activate the Machine Agent service artifact",
                    actions,
                    machine_detail.status,
                    Some(service),
                    before_health,
                    None,
                    notes,
                ));
            }
        }
    }

    let after_health = collect_native_local_health(&status_path);
    Ok(native_service_repair_execution_result(
        false,
        "completed",
        "Longhouse repaired and activated the Machine Agent service artifact",
        actions,
        machine_detail.status,
        Some(collect_native_repair_service_status(platform, home, state_root)),
        before_health,
        Some(after_health),
        vec![
            "Native service repair wrote only the service artifact and log directory.",
            "Native health is sampled immediately after service activation and may still be warming up.",
        ],
    ))
}

fn native_service_repair_execution_result<S: Into<String>>(
    dry_run: bool,
    state: &str,
    headline: &str,
    actions: Vec<NativeRepairExecutionAction>,
    machine_state: NativeMachineStateStatus,
    service: Option<NativeRepairServiceStatus>,
    before_health: NativeLocalHealth,
    after_health: Option<NativeLocalHealth>,
    notes: Vec<S>,
) -> NativeRepairExecution {
    NativeRepairExecution {
        schema_version: 1,
        collection_tier: "native_write",
        repair_mode: "service_artifact",
        dry_run,
        state: state.to_string(),
        headline: headline.to_string(),
        actions,
        machine_state,
        service,
        before_health,
        after_health,
        notes: notes.into_iter().map(Into::into).collect(),
    }
}

fn collect_native_machine_state(path: &Path) -> NativeMachineStateStatus {
    match std::fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(object)) => {
                let runtime_url_present = object
                    .get("runtime_url")
                    .and_then(Value::as_str)
                    .map(runtime_url_looks_configured)
                    .unwrap_or(false);
                let machine_name_present = object
                    .get("machine_name")
                    .and_then(Value::as_str)
                    .map(machine_name_looks_configured)
                    .unwrap_or(false);
                NativeMachineStateStatus {
                    path: path.display().to_string(),
                    exists: true,
                    readable: true,
                    configured: runtime_url_present && machine_name_present,
                    runtime_url_present,
                    machine_name_present,
                    error: None,
                }
            }
            Ok(_) => machine_state_error(path, true, "machine state payload must be a JSON object"),
            Err(err) => {
                machine_state_error(path, true, &format!("parsing machine state JSON: {err}"))
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => NativeMachineStateStatus {
            path: path.display().to_string(),
            exists: false,
            readable: false,
            configured: false,
            runtime_url_present: false,
            machine_name_present: false,
            error: None,
        },
        Err(err) => machine_state_error(path, true, &format!("reading machine state file: {err}")),
    }
}

fn collect_native_machine_state_detail(
    path: &Path,
) -> Result<NativeMachineStateDetail, (&'static str, NativeMachineStateStatus, &'static str)> {
    let status = collect_native_machine_state(path);
    if status.error.is_some() {
        return Err((
            "rejected_machine_state_unreadable",
            status,
            "Native service repair requires readable canonical machine state.",
        ));
    }
    if !status.exists {
        return Err((
            "rejected_machine_state_incomplete",
            status,
            "Authenticate with LONGHOUSE_DEVICE_TOKEN=... longhouse auth --url <runtime-url> to create canonical machine state.",
        ));
    }

    let raw = fs::read_to_string(path).map_err(|_| {
        (
            "rejected_machine_state_unreadable",
            status.clone(),
            "Native service repair requires readable canonical machine state.",
        )
    })?;
    let value: Value = serde_json::from_str(&raw).map_err(|_| {
        (
            "rejected_machine_state_unreadable",
            status.clone(),
            "Native service repair requires parseable canonical machine state.",
        )
    })?;
    let Some(object) = value.as_object() else {
        return Err((
            "rejected_machine_state_unreadable",
            status,
            "Canonical machine state must be a JSON object.",
        ));
    };

    let runtime_url = object
        .get("runtime_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| runtime_url_looks_configured(value))
        .map(str::to_string);
    let machine_name = object
        .get("machine_name")
        .and_then(Value::as_str)
        .and_then(sanitize_machine_name);

    let (Some(runtime_url), Some(machine_name)) = (runtime_url, machine_name) else {
        return Err((
            "rejected_machine_state_incomplete",
            status,
            "Canonical machine state must include runtime_url and machine_name before native service repair can run.",
        ));
    };

    let schema_version = object
        .get("schema_version")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let desktop_app_enabled = object.get("desktop_app_enabled").and_then(Value::as_bool);
    let desired_bundle_version = object
        .get("desired_bundle_version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let config_generation = object
        .get("config_generation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let state_hash = machine_state_hash(
        schema_version,
        &runtime_url,
        &machine_name,
        desktop_app_enabled,
        desired_bundle_version.as_deref(),
    );

    Ok(NativeMachineStateDetail {
        status,
        runtime_url,
        machine_name,
        config_generation,
        state_hash,
    })
}

fn machine_state_error(path: &Path, exists: bool, error: &str) -> NativeMachineStateStatus {
    NativeMachineStateStatus {
        path: path.display().to_string(),
        exists,
        readable: false,
        configured: false,
        runtime_url_present: false,
        machine_name_present: false,
        error: Some(error.to_string()),
    }
}

fn runtime_url_looks_configured(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.contains("typer.models.OptionInfo")
        || trimmed.contains('<')
        || trimmed.contains('>')
    {
        return false;
    }
    let Some(rest) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("").trim();
    !authority.is_empty()
        && !authority.starts_with('/')
        && !authority.contains(char::is_whitespace)
        && !authority.starts_with(':')
}

fn machine_name_looks_configured(value: &str) -> bool {
    let normalized = value
        .trim()
        .chars()
        .filter(|ch| !matches!(ch, '&' | '<' | '>' | '"' | '\''))
        .collect::<String>();
    !normalized.trim_matches('-').trim().is_empty()
}

fn sanitize_machine_name(value: &str) -> Option<String> {
    let mut normalized = value.split_whitespace().collect::<Vec<_>>().join("-");
    normalized = normalized
        .chars()
        .filter(|ch| !matches!(ch, '&' | '<' | '>' | '"' | '\'') && !ch.is_control())
        .collect::<String>();
    while normalized.contains("--") {
        normalized = normalized.replace("--", "-");
    }
    let normalized = normalized
        .trim_matches('-')
        .chars()
        .take(64)
        .collect::<String>();
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn machine_state_hash(
    schema_version: u64,
    runtime_url: &str,
    machine_name: &str,
    desktop_app_enabled: Option<bool>,
    desired_bundle_version: Option<&str>,
) -> String {
    let mut payload = BTreeMap::new();
    payload.insert("schema_version", Value::from(schema_version));
    payload.insert("runtime_url", Value::from(runtime_url.to_string()));
    payload.insert("machine_name", Value::from(machine_name.to_string()));
    payload.insert(
        "desktop_app_enabled",
        desktop_app_enabled.map(Value::from).unwrap_or(Value::Null),
    );
    payload.insert(
        "desired_bundle_version",
        desired_bundle_version
            .map(|value| Value::from(value.to_string()))
            .unwrap_or(Value::Null),
    );
    // Only hosted installs need the migration signal. Self-hosted installs
    // already use the historical drain default and should not hash-rotate.
    if default_archive_repair_mode_for_url(runtime_url) == "trickle" {
        payload.insert("archive_repair_mode", Value::from("trickle"));
    }
    let encoded = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    format!("{:x}", Sha256::digest(encoded.as_bytes()))
}

fn native_repair_plan_from_parts(
    engine_health: NativeLocalHealth,
    machine_state: NativeMachineStateStatus,
    state_root: Option<String>,
) -> NativeRepairPlan {
    let mut reasons = Vec::new();
    if machine_state.error.is_some() {
        reasons.push("machine_state_unreadable".to_string());
    } else if !machine_state.exists {
        reasons.push("machine_state_missing".to_string());
    } else if !machine_state.runtime_url_present {
        reasons.push("machine_state_missing_runtime_url".to_string());
    } else if !machine_state.machine_name_present {
        reasons.push("machine_state_missing_machine_name".to_string());
    }
    for reason in &engine_health.reasons {
        if !reasons.contains(reason) {
            reasons.push(reason.clone());
        }
    }

    let (recommendation, headline, suggested_actions) = if !machine_state.configured {
        (
            "native_setup",
            "Longhouse needs machine setup",
            vec![
                NativeRepairAction {
                    id: "native_auth",
                    label: "Authenticate this machine",
                    command: Some(
                        "LONGHOUSE_DEVICE_TOKEN=... longhouse auth --url <runtime-url>".to_string(),
                    ),
                    status: "native",
                },
                NativeRepairAction {
                    id: "native_service_install",
                    label: "Install the native Machine Agent service",
                    command: Some("longhouse machine repair --repair-service".to_string()),
                    status: "native",
                },
            ],
        )
    } else if engine_health.health_state == "healthy" {
        ("healthy", "Longhouse is healthy and configured", Vec::new())
    } else if engine_health_needs_repair(&engine_health) {
        (
            "machine_repair",
            "Longhouse local shipping needs native repair planning",
            repair_actions_with_inspection(&engine_health, state_root.as_deref()),
        )
    } else {
        (
            "inspect_logs",
            "Longhouse local shipping needs inspection",
            inspect_actions(&engine_health, state_root.as_deref()),
        )
    };

    NativeRepairPlan {
        schema_version: 1,
        collection_tier: "native",
        read_only: true,
        recommendation: recommendation.to_string(),
        headline: headline.to_string(),
        reasons,
        machine_state,
        engine_health,
        suggested_actions,
        notes: vec![
            "This command only reports native repair recommendations; use the listed native commands to act.",
            "Normal installed-device commands use the paired native binaries.",
        ],
    }
}

fn engine_health_needs_repair(health: &NativeLocalHealth) -> bool {
    health.reasons.iter().any(|reason| {
        matches!(
            reason.as_str(),
            "engine_status_missing"
                | "engine_status_unreadable"
                | "engine_status_stale"
                | "engine_projection_stale"
                | "state_database_corrupt"
        )
    })
}

fn repair_actions_with_inspection(
    health: &NativeLocalHealth,
    state_root: Option<&str>,
) -> Vec<NativeRepairAction> {
    let mut actions = vec![NativeRepairAction {
        id: "machine_repair",
        label: "Repair the configured Longhouse machine",
        command: Some("longhouse machine repair".to_string()),
        status: "available",
    }];
    if !health.reasons.is_empty() {
        actions.push(NativeRepairAction {
            id: "inspect_native_status",
            label: "Inspect native local health details",
            command: Some(native_local_health_command(state_root)),
            status: "native",
        });
    }
    actions
}

fn inspect_actions(
    health: &NativeLocalHealth,
    state_root: Option<&str>,
) -> Vec<NativeRepairAction> {
    let mut actions = vec![NativeRepairAction {
        id: "inspect_native_status",
        label: "Inspect native local health details",
        command: Some(native_local_health_command(state_root)),
        status: "native",
    }];
    if health.transport.status != "healthy" && health.transport.status != "unknown" {
        actions.push(NativeRepairAction {
            id: "inspect_engine_logs",
            label: "Inspect Machine Agent logs",
            command: None,
            status: "operator_action",
        });
    }
    actions
}

fn native_local_health_command(state_root: Option<&str>) -> String {
    match state_root {
        Some(path) => format!(
            "longhouse-engine device local-health --json --state-root {}",
            shell_quote(path)
        ),
        None => "longhouse-engine device local-health --json".to_string(),
    }
}

fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    let safe = value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-' | ':'));
    if safe {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn stable_home_rejection(state_root: Option<&Path>, home: &Path) -> Option<&'static str> {
    let canonical = canonical_longhouse_home(home);
    if let Some(root) = state_root {
        if !paths_match(root, &canonical) {
            return Some("Native service repair only writes the stable ~/.longhouse service.");
        }
    }
    if let Ok(value) = env::var("LONGHOUSE_HOME") {
        if !value.trim().is_empty() && !paths_match(Path::new(value.trim()), &canonical) {
            return Some("LONGHOUSE_HOME targets scratch state; native service repair refused to install a global service.");
        }
    }
    if let Ok(value) = env::var("CLAUDE_CONFIG_DIR") {
        if !value.trim().is_empty() {
            let mapped = provider_home_to_longhouse_home(Path::new(value.trim()));
            if !paths_match(&mapped, &canonical) {
                return Some("CLAUDE_CONFIG_DIR maps to scratch state; native service repair refused to install a global service.");
            }
        }
    }
    let effective = state_root
        .map(Path::to_path_buf)
        .or_else(|| config::get_longhouse_home().ok())
        .unwrap_or_else(|| canonical.clone());
    if !paths_match(&effective, &canonical) {
        return Some("Effective Longhouse home is scratch state; native service repair refused to install a global service.");
    }
    None
}

fn canonical_longhouse_home(home: &Path) -> PathBuf {
    home.join(".longhouse")
}

fn provider_home_to_longhouse_home(path: &Path) -> PathBuf {
    if matches!(
        path.file_name().and_then(|value| value.to_str()),
        Some(".longhouse")
    ) {
        return path.to_path_buf();
    }
    path.parent()
        .map(|parent| parent.join(".longhouse"))
        .unwrap_or_else(|| path.join(".longhouse"))
}

impl NativeServicePlatform {
    fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::Macos
        }
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            Self::Unsupported
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Macos => "macos",
            Self::Linux => "linux",
            Self::Unsupported => "unsupported",
        }
    }
}

fn home_dir() -> anyhow::Result<PathBuf> {
    env::var("HOME").map(PathBuf::from).context("HOME not set")
}

fn collect_native_repair_service_status(
    platform: NativeServicePlatform,
    home: &Path,
    state_root: Option<&Path>,
) -> NativeRepairServiceStatus {
    let Some(path) = service_path(platform, home) else {
        return NativeRepairServiceStatus {
            path: String::new(),
            exists: false,
            platform: platform.as_str(),
            longhouse_home_present: false,
            longhouse_home_matches: None,
            native_engine_matches: None,
            error: Some("unsupported service manager platform".to_string()),
        };
    };

    match std::fs::read_to_string(&path) {
        Ok(raw) => {
            let service_home = extract_service_longhouse_home(platform, &raw);
            let expected_home = state_root
                .map(Path::to_path_buf)
                .or_else(|| config::get_longhouse_home().ok());
            let longhouse_home_matches = match (service_home.as_deref(), expected_home.as_deref()) {
                (Some(actual), Some(expected)) => Some(paths_match(Path::new(actual), expected)),
                (None, Some(_)) if state_root.is_some() => Some(false),
                (Some(_), None) => None,
                (None, _) => None,
            };
            let native_engine_matches =
                extract_service_engine_executable(platform, &raw).and_then(|actual| {
                    resolve_native_service_engine_executable(home, None)
                        .ok()
                        .map(|expected| paths_match(Path::new(&actual), &expected.path))
                });
            NativeRepairServiceStatus {
                path: path.display().to_string(),
                exists: true,
                platform: platform.as_str(),
                longhouse_home_present: service_home.is_some(),
                longhouse_home_matches,
                native_engine_matches,
                error: None,
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => NativeRepairServiceStatus {
            path: path.display().to_string(),
            exists: false,
            platform: platform.as_str(),
            longhouse_home_present: false,
            longhouse_home_matches: None,
            native_engine_matches: None,
            error: None,
        },
        Err(err) => NativeRepairServiceStatus {
            path: path.display().to_string(),
            exists: true,
            platform: platform.as_str(),
            longhouse_home_present: false,
            longhouse_home_matches: None,
            native_engine_matches: None,
            error: Some(format!("reading service file: {err}")),
        },
    }
}

/// Path to the service definition actually installed on this machine.
///
/// Exposed so the update path can read the *installed* restart policy rather
/// than assume the one this binary would generate. Duplicating the label
/// literals at the call site is how those two drift apart.
#[allow(dead_code)]
pub(crate) fn installed_service_definition_path(home: &Path) -> Option<PathBuf> {
    service_path(NativeServicePlatform::current(), home)
}

fn service_path(platform: NativeServicePlatform, home: &Path) -> Option<PathBuf> {
    match platform {
        NativeServicePlatform::Macos => Some(
            home.join("Library")
                .join("LaunchAgents")
                .join(format!("{LAUNCHD_LABEL}.plist")),
        ),
        NativeServicePlatform::Linux => Some(
            home.join(".config")
                .join("systemd")
                .join("user")
                .join(format!("{SYSTEMD_UNIT}.service")),
        ),
        NativeServicePlatform::Unsupported => None,
    }
}

fn build_native_service_artifact_plan(
    platform: NativeServicePlatform,
    home: &Path,
    state_root: Option<&Path>,
    machine: &NativeMachineStateDetail,
    engine_executable_override: Option<&Path>,
) -> Result<NativeServiceArtifactPlan, String> {
    let Some(service_path) = service_path(platform, home) else {
        return Err("Unsupported service manager platform.".to_string());
    };
    let longhouse_home = state_root
        .map(Path::to_path_buf)
        .or_else(|| config::get_longhouse_home().ok())
        .unwrap_or_else(|| canonical_longhouse_home(home));
    let log_dir = longhouse_home.join("agent").join("logs");
    let engine = resolve_native_service_engine_executable(home, engine_executable_override)?;
    let archive_mode = default_archive_repair_mode_for_url(&machine.runtime_url);

    let content = match platform {
        NativeServicePlatform::Macos => generate_launchd_plist(
            &engine.path,
            &longhouse_home,
            &log_dir,
            machine,
            archive_mode,
            home,
        ),
        NativeServicePlatform::Linux => generate_systemd_unit(
            &engine.path,
            &longhouse_home,
            &log_dir,
            machine,
            archive_mode,
            home,
        ),
        NativeServicePlatform::Unsupported => {
            return Err("Unsupported service manager platform.".to_string())
        }
    };

    Ok(NativeServiceArtifactPlan {
        service_path,
        log_dir,
        content,
        platform,
        redactions: vec![machine.runtime_url.clone(), machine.machine_name.clone()],
    })
}

fn resolve_native_service_engine_executable(
    home: &Path,
    override_path: Option<&Path>,
) -> Result<NativeEngineExecutable, String> {
    if let Some(path) = override_path {
        let path = path.to_path_buf();
        if is_executable_file(&path) {
            return Ok(NativeEngineExecutable { path });
        }
        return Err(format!(
            "Injected engine executable does not exist or is not executable: {}",
            path.display()
        ));
    }

    let candidate = home.join(".local").join("bin").join("longhouse-engine");
    if is_executable_file(&candidate) {
        return Ok(NativeEngineExecutable { path: candidate });
    }

    if let Ok(current) = env::current_exe() {
        if is_executable_file(&current)
            && matches!(
                current.file_name().and_then(|value| value.to_str()),
                Some("longhouse-engine")
            )
        {
            return Ok(NativeEngineExecutable { path: current });
        }
    }

    if let Some(path) = find_executable_on_path("longhouse-engine") {
        return Ok(NativeEngineExecutable { path });
    }

    Err(format!(
        "Installed longhouse-engine not found at {}, current executable, or PATH.",
        candidate.display()
    ))
}

fn find_executable_on_path(name: &str) -> Option<PathBuf> {
    let path_env = env::var_os("PATH")?;
    env::split_paths(&path_env)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn default_archive_repair_mode_for_url(url: &str) -> &'static str {
    let lower = url.to_ascii_lowercase();
    let host = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower)
        .split(['/', '?', '#', ':'])
        .next()
        .unwrap_or("")
        .trim_end_matches('.');
    if host == "longhouse.ai" || host.ends_with(".longhouse.ai") {
        "trickle"
    } else {
        "drain"
    }
}

fn generate_launchd_plist(
    engine_path: &Path,
    longhouse_home: &Path,
    log_dir: &Path,
    machine: &NativeMachineStateDetail,
    archive_mode: &str,
    home: &Path,
) -> String {
    let mut args = vec![
        engine_path.display().to_string(),
        "connect".to_string(),
        "--fallback-scan-secs".to_string(),
        DEFAULT_FALLBACK_SCAN_SECS.to_string(),
        "--spool-replay-secs".to_string(),
        DEFAULT_SPOOL_REPLAY_SECS.to_string(),
        "--archive-repair-mode".to_string(),
        archive_mode.to_string(),
        "--compression".to_string(),
        DEFAULT_COMPRESSION.to_string(),
        "--machine-name".to_string(),
        machine.machine_name.clone(),
    ];
    let program_args = args
        .drain(..)
        .map(|arg| format!("        <string>{}</string>", xml_escape(&arg)))
        .collect::<Vec<_>>()
        .join("\n");

    let environment_xml = service_environment(longhouse_home, log_dir, machine, home)
        .into_iter()
        .map(|(key, value)| {
            format!(
                "        <key>{}</key>\n        <string>{}</string>",
                xml_escape(&key),
                xml_escape(&value)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{program_args}
    </array>
    <key>EnvironmentVariables</key>
    <dict>
{environment_xml}
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{log_dir}/engine.stdout.log</string>
    <key>StandardErrorPath</key>
    <string>{log_dir}/engine.stdout.log</string>
    <key>ProcessType</key>
    <string>Background</string>
    <key>ThrottleInterval</key>
    <integer>30</integer>
    <key>Nice</key>
    <integer>10</integer>
    <key>LowPriorityIO</key>
    <true/>
</dict>
</plist>
"#,
        label = LAUNCHD_LABEL,
        log_dir = xml_escape(&log_dir.display().to_string())
    )
}

fn generate_systemd_unit(
    engine_path: &Path,
    longhouse_home: &Path,
    log_dir: &Path,
    machine: &NativeMachineStateDetail,
    archive_mode: &str,
    home: &Path,
) -> String {
    let exec_args = [
        engine_path.display().to_string(),
        "connect".to_string(),
        "--fallback-scan-secs".to_string(),
        DEFAULT_FALLBACK_SCAN_SECS.to_string(),
        "--spool-replay-secs".to_string(),
        DEFAULT_SPOOL_REPLAY_SECS.to_string(),
        "--archive-repair-mode".to_string(),
        archive_mode.to_string(),
        "--compression".to_string(),
        DEFAULT_COMPRESSION.to_string(),
        "--machine-name".to_string(),
        machine.machine_name.clone(),
    ];
    let exec_start = exec_args
        .iter()
        .map(|arg| systemd_quote_arg(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let environment_block = service_environment(longhouse_home, log_dir, machine, home)
        .into_iter()
        .map(|(key, value)| format!("Environment=\"{}={}\"", key, systemd_escape_value(&value)))
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        r#"[Unit]
Description=Longhouse Engine - Session Sync
After=network-online.target
Wants=network-online.target
# Widened to match Restart=always below: a planned restart per release must not
# spend the burst allowance that exists to catch crash loops. These directives
# live in [Unit], not [Service] — systemd moved them in v229 and silently
# ignores them in the wrong section.
StartLimitIntervalSec=300
StartLimitBurst=10

[Service]
Type=simple
ExecStart={exec_start}
# `always`, not `on-failure`. The engine exits cleanly on purpose after
# installing a native update, so the supervisor is what brings it back running
# the new binary. Under `on-failure` a clean exit would stop the service
# permanently and leave the machine with no Machine Agent at all — strictly
# worse than running one release behind. This matches launchd, which runs the
# same job with KeepAlive=true.
Restart=always
RestartSec=10
# Leave spawned Console provider processes alive across an engine restart so
# the replacement daemon can recover them instead of cutting turns off mid-flight.
KillMode=process
{environment_block}

[Install]
WantedBy=default.target
"#
    )
}

fn service_environment(
    longhouse_home: &Path,
    log_dir: &Path,
    machine: &NativeMachineStateDetail,
    home: &Path,
) -> Vec<(String, String)> {
    // CLAUDE_CONFIG_DIR is deliberately absent. It used to be exported here as
    // `home/.claude` -- always the default, never a user choice -- on the
    // assumption that naming the directory Claude would pick anyway is a no-op.
    // It is not. Claude Code keys its stored credential on whether the config
    // dir was configured, so exporting the default made the CLI stop finding a
    // credential it holds, and every Console turn answered
    // "Not logged in · Please run /login" on a machine whose own terminal
    // reported a healthy Max subscription.
    //
    // Measured on macOS, where that credential lives in the login Keychain:
    //
    //     HOME+PATH                  loggedIn=false
    //     +USER                      loggedIn=true
    //     +CLAUDE_CONFIG_DIR         loggedIn=false
    //     +USER +CLAUDE_CONFIG_DIR   loggedIn=false
    //
    // This plist carried USER and CLAUDE_CONFIG_DIR, which is the bottom row.
    // Unset, Claude resolves the same ~/.claude for transcripts and state, so
    // dropping it changes nothing else.
    let mut env = vec![
        ("HOME".to_string(), home.display().to_string()),
        (
            "LONGHOUSE_HOME".to_string(),
            longhouse_home.display().to_string(),
        ),
        (
            "LONGHOUSE_LOG_DIR".to_string(),
            log_dir.display().to_string(),
        ),
        ("PATH".to_string(), common_service_path(home)),
    ];
    if let Some(generation) = &machine.config_generation {
        env.push((
            "LONGHOUSE_MACHINE_GENERATION".to_string(),
            generation.clone(),
        ));
    }
    env.push((
        "LONGHOUSE_MACHINE_STATE_HASH".to_string(),
        machine.state_hash.clone(),
    ));
    env
}

fn common_service_path(home: &Path) -> String {
    COMMON_SERVICE_PATH_SUFFIXES
        .iter()
        .map(|suffix| {
            if suffix.starts_with('/') {
                (*suffix).to_string()
            } else {
                home.join(suffix).display().to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(":")
}

fn extract_service_longhouse_home(platform: NativeServicePlatform, raw: &str) -> Option<String> {
    match platform {
        NativeServicePlatform::Macos => extract_plist_key_value(raw, "LONGHOUSE_HOME"),
        NativeServicePlatform::Linux => extract_systemd_environment_value(raw, "LONGHOUSE_HOME"),
        NativeServicePlatform::Unsupported => None,
    }
}

fn extract_service_engine_executable(platform: NativeServicePlatform, raw: &str) -> Option<String> {
    match platform {
        NativeServicePlatform::Macos => {
            let rest = raw.split_once("<key>ProgramArguments</key>")?.1;
            let array = rest.split_once("<array>")?.1.split_once("</array>")?.0;
            array
                .split_once("<string>")?
                .1
                .split_once("</string>")
                .map(|(value, _)| xml_unescape(value))
        }
        NativeServicePlatform::Linux => raw.lines().find_map(|line| {
            line.trim()
                .strip_prefix("ExecStart=")?
                .split_whitespace()
                .next()
                .map(str::to_string)
        }),
        NativeServicePlatform::Unsupported => None,
    }
}

fn extract_plist_key_value(raw: &str, key: &str) -> Option<String> {
    let key_tag = format!("<key>{key}</key>");
    let rest = raw.split_once(&key_tag)?.1;
    let rest = rest.split_once("<string>")?.1;
    let value = rest.split_once("</string>")?.0;
    Some(xml_unescape(value))
}

fn xml_unescape(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn systemd_quote_arg(value: &str) -> String {
    let escaped = systemd_escape_value(value);
    let safe = escaped
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-' | ':' | '='));
    if safe {
        escaped
    } else {
        format!("\"{escaped}\"")
    }
}

fn systemd_escape_value(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
}

fn extract_systemd_environment_value(raw: &str, key: &str) -> Option<String> {
    for line in raw.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("Environment=") else {
            continue;
        };
        for entry in systemd_environment_entries(rest) {
            if let Some(value) = entry.strip_prefix(&format!("{key}=")) {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn systemd_environment_entries(rest: &str) -> Vec<String> {
    let mut entries = Vec::new();
    let mut current = String::new();
    let mut chars = rest.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
            }
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
            }
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    entries.push(std::mem::take(&mut current));
                }
            }
            None if ch == '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        entries.push(current);
    }
    entries
}

fn existing_service_rewrite_rejection(
    platform: NativeServicePlatform,
    home: &Path,
) -> Option<String> {
    let path = service_path(platform, home)?;
    let metadata = fs::symlink_metadata(&path).ok()?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Some(format!(
            "Refusing to rewrite symlinked service file at {}.",
            path.display()
        ));
    }
    if !file_type.is_file() {
        return Some(format!(
            "Refusing to rewrite non-regular service file at {}.",
            path.display()
        ));
    }
    let raw = fs::read_to_string(&path).ok()?;
    if !looks_like_longhouse_service(platform, &raw) {
        return Some(format!(
            "Refusing to rewrite service file at {} because it does not look like Longhouse's Machine Agent service.",
            path.display()
        ));
    }
    None
}

fn looks_like_longhouse_service(platform: NativeServicePlatform, raw: &str) -> bool {
    match platform {
        NativeServicePlatform::Macos => {
            let has_label = raw.contains(&format!("<string>{LAUNCHD_LABEL}</string>"));
            let native_engine =
                raw.contains("longhouse-engine") && raw.contains("<string>connect</string>");
            has_label && native_engine
        }
        NativeServicePlatform::Linux => {
            let has_description = raw.contains("Description=Longhouse Engine - Session Sync");
            let native_engine = raw.contains("longhouse-engine") && raw.contains(" connect");
            has_description && native_engine
        }
        NativeServicePlatform::Unsupported => false,
    }
}

fn service_artifact_actions(
    artifact: &NativeServiceArtifactPlan,
    planned: bool,
    existing_service: bool,
    error: Option<String>,
) -> Vec<NativeRepairExecutionAction> {
    let status = if error.is_some() {
        "failed"
    } else if planned {
        "planned"
    } else {
        "completed"
    };
    let mut actions = vec![NativeRepairExecutionAction {
        id: "write_service_file",
        label: "Write Machine Agent service file",
        status,
        platform: artifact.platform.as_str(),
        command: Some(format!("write {}", artifact.service_path.display())),
        error,
    }];
    for command in service_manager_commands(artifact, existing_service) {
        actions.push(NativeRepairExecutionAction {
            id: command.id,
            label: command.label,
            status: if planned { "planned" } else { "pending" },
            platform: artifact.platform.as_str(),
            command: Some(command.display),
            error: None,
        });
    }
    actions
}

fn rollback_service_artifact<F>(
    artifact: &NativeServiceArtifactPlan,
    existing_service: bool,
    predecessor: Option<&str>,
    completed_manager_commands: &[NativeServiceManagerCommand],
    command_runner: &mut F,
) -> (Vec<NativeRepairExecutionAction>, Vec<String>)
where
    F: FnMut(&NativeServiceManagerCommand) -> Result<(), String>,
{
    let mut actions = Vec::new();
    let mut notes = Vec::new();
    let restore_status = if existing_service {
        match predecessor {
            Some(content) => match write_text_atomic(&artifact.service_path, content) {
                Ok(()) => {
                    notes.push(
                        "Restored the original bytes of the positively identified predecessor service artifact.".to_string(),
                    );
                    "completed"
                }
                Err(error) => {
                    notes.push(format!(
                        "Could not restore the predecessor service artifact: {}",
                        redact_service_error(&error, &artifact.redactions)
                    ));
                    "failed"
                }
            },
            None => {
                notes.push(
                    "The existing service was positively identified, but its predecessor bytes were unavailable for rollback.".to_string(),
                );
                "failed"
            }
        }
    } else {
        match fs::remove_file(&artifact.service_path) {
            Ok(()) => {
                notes.push(
                    "Removed the newly written service artifact to preserve the previously absent-service state.".to_string(),
                );
                "completed"
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                notes.push(
                    "The newly written service artifact was already absent; the previously absent-service state is preserved.".to_string(),
                );
                "completed"
            }
            Err(error) => {
                notes.push(format!(
                    "Could not remove the newly written service artifact: {error}"
                ));
                "failed"
            }
        }
    };
    actions.push(NativeRepairExecutionAction {
        id: "rollback_service_file",
        label: if existing_service {
            "Restore predecessor Machine Agent service file"
        } else {
            "Remove newly written Machine Agent service file"
        },
        status: restore_status,
        platform: artifact.platform.as_str(),
        command: Some(if existing_service {
            format!("restore {}", artifact.service_path.display())
        } else {
            format!("remove {}", artifact.service_path.display())
        }),
        error: if restore_status == "failed" {
            notes.last().cloned()
        } else {
            None
        },
    });

    for command in
        service_manager_rollback_commands(artifact, existing_service, completed_manager_commands)
    {
        match command_runner(&command) {
            Ok(()) => actions.push(NativeRepairExecutionAction {
                id: command.id,
                label: command.label,
                status: "completed",
                platform: artifact.platform.as_str(),
                command: Some(command.display),
                error: None,
            }),
            Err(error) => {
                let error = redact_service_error(&error, &artifact.redactions);
                notes.push(format!(
                    "Could not restore predecessor service authority with {}: {error}",
                    command.display
                ));
                actions.push(NativeRepairExecutionAction {
                    id: command.id,
                    label: command.label,
                    status: "failed",
                    platform: artifact.platform.as_str(),
                    command: Some(command.display),
                    error: Some(error),
                });
            }
        }
    }

    let unload_completed = completed_manager_commands
        .iter()
        .any(|command| command.id == "unload_launchd_service");
    if existing_service && artifact.platform == NativeServicePlatform::Macos && !unload_completed {
        let error =
            "Predecessor launchd authority was not reactivated because unloading it did not complete; service state is unverified.";
        notes.push(error.to_string());
        actions.push(NativeRepairExecutionAction {
            id: "rollback_load_launchd_service",
            label: "Re-activate predecessor launchd service",
            status: "failed",
            platform: artifact.platform.as_str(),
            command: None,
            error: Some(error.to_string()),
        });
    }

    (actions, notes)
}

fn service_manager_rollback_commands(
    artifact: &NativeServiceArtifactPlan,
    existing_service: bool,
    completed_manager_commands: &[NativeServiceManagerCommand],
) -> Vec<NativeServiceManagerCommand> {
    let completed = |id: &str| {
        completed_manager_commands
            .iter()
            .any(|command| command.id == id)
    };
    match artifact.platform {
        NativeServicePlatform::Macos if existing_service && completed("unload_launchd_service") => {
            vec![NativeServiceManagerCommand {
                id: "rollback_load_launchd_service",
                label: "Re-activate predecessor launchd service",
                program: "launchctl",
                args: vec![
                    "load".to_string(),
                    artifact.service_path.display().to_string(),
                ],
                display: format!(
                    "launchctl load {}",
                    shell_quote(&artifact.service_path.display().to_string())
                ),
            }]
        }
        NativeServicePlatform::Linux if existing_service && completed("systemd_daemon_reload") => {
            service_manager_commands(artifact, true)
        }
        NativeServicePlatform::Linux
            if !existing_service
                && (completed("systemd_enable_service") || completed("systemd_start_service")) =>
        {
            vec![
                systemd_unit_command(
                    "rollback_systemd_stop_service",
                    "Stop newly started systemd user service",
                    "stop",
                ),
                systemd_unit_command(
                    "rollback_systemd_disable_service",
                    "Disable newly enabled systemd user service",
                    "disable",
                ),
                systemd_daemon_reload_command(
                    "rollback_systemd_daemon_reload",
                    "Reload systemd user manager after rollback",
                ),
            ]
        }
        NativeServicePlatform::Linux if !existing_service && completed("systemd_daemon_reload") => {
            vec![systemd_daemon_reload_command(
                "rollback_systemd_daemon_reload",
                "Reload systemd user manager after rollback",
            )]
        }
        _ => Vec::new(),
    }
}

fn systemd_unit_command(
    id: &'static str,
    label: &'static str,
    verb: &'static str,
) -> NativeServiceManagerCommand {
    NativeServiceManagerCommand {
        id,
        label,
        program: "systemctl",
        args: vec![
            "--user".to_string(),
            verb.to_string(),
            SYSTEMD_UNIT.to_string(),
        ],
        display: format!("systemctl --user {verb} {SYSTEMD_UNIT}"),
    }
}

fn systemd_daemon_reload_command(
    id: &'static str,
    label: &'static str,
) -> NativeServiceManagerCommand {
    NativeServiceManagerCommand {
        id,
        label,
        program: "systemctl",
        args: vec!["--user".to_string(), "daemon-reload".to_string()],
        display: "systemctl --user daemon-reload".to_string(),
    }
}

fn service_manager_commands(
    artifact: &NativeServiceArtifactPlan,
    existing_service: bool,
) -> Vec<NativeServiceManagerCommand> {
    match artifact.platform {
        NativeServicePlatform::Macos => {
            let mut commands = Vec::new();
            if existing_service {
                commands.push(NativeServiceManagerCommand {
                    id: "unload_launchd_service",
                    label: "Unload existing launchd service",
                    program: "launchctl",
                    args: vec![
                        "unload".to_string(),
                        artifact.service_path.display().to_string(),
                    ],
                    display: format!(
                        "launchctl unload {}",
                        shell_quote(&artifact.service_path.display().to_string())
                    ),
                });
            }
            commands.push(NativeServiceManagerCommand {
                id: "load_launchd_service",
                label: "Load launchd service",
                program: "launchctl",
                args: vec![
                    "load".to_string(),
                    artifact.service_path.display().to_string(),
                ],
                display: format!(
                    "launchctl load {}",
                    shell_quote(&artifact.service_path.display().to_string())
                ),
            });
            commands
        }
        NativeServicePlatform::Linux => vec![
            NativeServiceManagerCommand {
                id: "systemd_daemon_reload",
                label: "Reload systemd user manager",
                program: "systemctl",
                args: vec!["--user".to_string(), "daemon-reload".to_string()],
                display: "systemctl --user daemon-reload".to_string(),
            },
            NativeServiceManagerCommand {
                id: "systemd_enable_service",
                label: "Enable systemd user service",
                program: "systemctl",
                args: vec![
                    "--user".to_string(),
                    "enable".to_string(),
                    SYSTEMD_UNIT.to_string(),
                ],
                display: format!("systemctl --user enable {SYSTEMD_UNIT}"),
            },
            NativeServiceManagerCommand {
                id: if existing_service {
                    "systemd_restart_service"
                } else {
                    "systemd_start_service"
                },
                label: if existing_service {
                    "Restart systemd user service"
                } else {
                    "Start systemd user service"
                },
                program: "systemctl",
                args: vec![
                    "--user".to_string(),
                    if existing_service { "restart" } else { "start" }.to_string(),
                    SYSTEMD_UNIT.to_string(),
                ],
                display: format!(
                    "systemctl --user {} {SYSTEMD_UNIT}",
                    if existing_service { "restart" } else { "start" }
                ),
            },
        ],
        NativeServicePlatform::Unsupported => Vec::new(),
    }
}

fn write_service_artifact(artifact: &NativeServiceArtifactPlan) -> Result<(), String> {
    if let Some(parent) = artifact.service_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("creating service directory {}: {err}", parent.display()))?;
    }
    fs::create_dir_all(&artifact.log_dir).map_err(|err| {
        format!(
            "creating log directory {}: {err}",
            artifact.log_dir.display()
        )
    })?;
    write_text_atomic(&artifact.service_path, &artifact.content)
}

fn write_text_atomic(path: &Path, content: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("service path has no parent: {}", path.display()))?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("longhouse-service"),
        std::process::id()
    ));
    fs::write(&tmp, content)
        .map_err(|err| format!("writing temp service file {}: {err}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        format!("installing service file {}: {err}", path.display())
    })
}

fn run_service_manager_command(command: &NativeServiceManagerCommand) -> Result<(), String> {
    run_bounded_service_command(command.program, &command.args, Duration::from_secs(10))
        .map_err(|failure| failure.message)
}

fn redact_service_error(error: &str, redactions: &[String]) -> String {
    let mut redacted = error.to_string();
    for value in redactions {
        if !value.is_empty() {
            redacted = redacted.replace(value, "<redacted>");
        }
    }
    redacted
}

fn paths_match(actual: &Path, expected: &Path) -> bool {
    normalize_path(actual) == normalize_path(expected)
}

fn normalize_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn restart_command(platform: NativeServicePlatform) -> Option<NativeRestartCommand> {
    match platform {
        NativeServicePlatform::Macos => {
            let target = format!("gui/{}/com.longhouse.shipper", current_uid());
            Some(NativeRestartCommand {
                program: "launchctl",
                args: vec!["kickstart".to_string(), "-k".to_string(), target.clone()],
                display: format!("launchctl kickstart -k {}", shell_quote(&target)),
            })
        }
        NativeServicePlatform::Linux => Some(NativeRestartCommand {
            program: "systemctl",
            args: vec![
                "--user".to_string(),
                "restart".to_string(),
                "longhouse-shipper".to_string(),
            ],
            display: "systemctl --user restart longhouse-shipper".to_string(),
        }),
        NativeServicePlatform::Unsupported => None,
    }
}

/// Commands that create a real no-writer window around database recovery.
///
/// `kickstart -k` is intentionally not used here: launchd can start the next
/// process before recovery has swapped the file. Booting the job out and
/// bootstrapping the same inspected plist makes the boundary explicit.
fn recovery_service_commands(
    platform: NativeServicePlatform,
    service_path: &Path,
) -> Option<(NativeRestartCommand, NativeRestartCommand)> {
    match platform {
        NativeServicePlatform::Macos => {
            let target = format!("gui/{}/com.longhouse.shipper", current_uid());
            Some((
                NativeRestartCommand {
                    program: "launchctl",
                    args: vec!["bootout".to_string(), target.clone()],
                    display: format!("launchctl bootout {}", shell_quote(&target)),
                },
                NativeRestartCommand {
                    program: "launchctl",
                    args: vec![
                        "bootstrap".to_string(),
                        format!("gui/{}", current_uid()),
                        service_path.display().to_string(),
                    ],
                    display: format!(
                        "launchctl bootstrap {} {}",
                        shell_quote(&format!("gui/{}", current_uid())),
                        shell_quote(&service_path.display().to_string())
                    ),
                },
            ))
        }
        NativeServicePlatform::Linux => Some((
            NativeRestartCommand {
                program: "systemctl",
                args: vec![
                    "--user".to_string(),
                    "stop".to_string(),
                    "longhouse-shipper".to_string(),
                ],
                display: "systemctl --user stop longhouse-shipper".to_string(),
            },
            NativeRestartCommand {
                program: "systemctl",
                args: vec![
                    "--user".to_string(),
                    "start".to_string(),
                    "longhouse-shipper".to_string(),
                ],
                display: "systemctl --user start longhouse-shipper".to_string(),
            },
        )),
        NativeServicePlatform::Unsupported => None,
    }
}

fn current_uid() -> u32 {
    #[cfg(unix)]
    {
        unsafe { libc::getuid() as u32 }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

fn run_restart_command(
    command: &NativeRestartCommand,
    existing_service: Option<&Path>,
) -> Result<(), String> {
    match run_bounded_service_command(command.program, &command.args, Duration::from_secs(10)) {
        Err(failure)
            if failure.exit_code == Some(113)
                && command.program == "launchctl"
                && command.args.first().is_some_and(|arg| arg == "kickstart") =>
        {
            // launchctl 113 means the inspected service is not registered (an unloaded
            // launchd definition made kickstart fail this way on a dogfood Mac).
            // Load its existing definition; do not regenerate it or treat
            // permission failures and unknown service state as absence.
            let path = existing_service.ok_or(failure.message)?;
            let (_, start) = recovery_service_commands(NativeServicePlatform::Macos, path)
                .expect("macOS has a service bootstrap command");
            eprintln!(
                "Longhouse repair: loading the existing, unregistered Machine Agent service."
            );
            run_bounded_service_command(start.program, &start.args, Duration::from_secs(10))
                .map_err(|failure| failure.message)
        }
        result => result.map_err(|failure| failure.message),
    }
}

/// Bound the service-manager client, never signal the service's provider children.
fn run_bounded_service_command(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> Result<(), NativeServiceCommandFailure> {
    use std::io::Read;
    use std::process::Stdio;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("starting {program}: {error}"))?;
    let mut stderr = child.stderr.take().expect("stderr was piped");
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let reader = std::thread::spawn(move || {
        let mut retained = Vec::new();
        let mut chunk = [0u8; 1024];
        while let Ok(count) = stderr.read(&mut chunk) {
            if count == 0 {
                break;
            }
            let keep = count.min(2048usize.saturating_sub(retained.len()));
            retained.extend_from_slice(&chunk[..keep]);
        }
        let _ = sender.send(retained);
    });
    let deadline = std::time::Instant::now() + timeout;
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                match receiver
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                {
                    Ok(stderr) => {
                        break if status.success() {
                            Ok(())
                        } else {
                            Err(NativeServiceCommandFailure {
                                exit_code: status.code(),
                                message: format_process_failure(status.code(), &[], &stderr),
                            })
                        }
                    }
                    Err(_) => {
                        break Err(format!(
                            "{program} output did not close within {}s",
                            timeout.as_secs()
                        )
                        .into())
                    }
                }
            }
            Err(error) => break Err(format!("waiting for {program}: {error}").into()),
            Ok(None) if std::time::Instant::now() >= deadline => {
                break Err(format!(
                    "{program} did not finish within {}s; service state remains unverified",
                    timeout.as_secs()
                )
                .into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    if result.is_err() {
        #[cfg(unix)]
        if let Ok(pgid) = i32::try_from(child.id()) {
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    // Killing the owned client group closes its pipes, including forked clients.
    let _ = reader.join();
    result
}

fn format_process_failure(status_code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> String {
    let mut parts = vec![format!(
        "exit status {}",
        status_code
            .map(|code| code.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    )];
    let stderr = truncate_output(stderr);
    if !stderr.is_empty() {
        parts.push(format!("stderr: {stderr}"));
    }
    let stdout = truncate_output(stdout);
    if !stdout.is_empty() {
        parts.push(format!("stdout: {stdout}"));
    }
    parts.join("; ")
}

fn truncate_output(output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(3)
        .collect::<Vec<_>>()
        .join(" ");
    if text.len() > 240 {
        format!("{}...", text.chars().take(240).collect::<String>())
    } else {
        text
    }
}

fn native_heartbeat_transport_status(
    object: Option<&serde_json::Map<String, Value>>,
) -> NativeHeartbeatTransportStatus {
    let raw = object
        .and_then(|value| value.get("heartbeat_transport"))
        .and_then(Value::as_object);
    let optional_string = |key: &str| {
        raw.and_then(|value| value.get(key))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string)
    };
    let state = match raw
        .and_then(|value| value.get("state"))
        .and_then(Value::as_str)
    {
        Some("healthy") | Some("degraded") | Some("unknown") => raw
            .and_then(|value| value.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        _ => "unknown".to_string(),
    };
    let evidence_state = match raw
        .and_then(|value| value.get("evidence_state"))
        .and_then(Value::as_str)
    {
        Some(value)
            if matches!(
                value,
                "applied"
                    | "disabled"
                    | "failed"
                    | "no_evidence"
                    | "oversize_evidence"
                    | "partial"
                    | "rejected"
                    | "unsupported_schema"
                    | "unknown"
            ) =>
        {
            value.to_string()
        }
        _ => "unknown".to_string(),
    };
    NativeHeartbeatTransportStatus {
        state,
        evidence_state,
        last_attempt_at: optional_string("last_attempt_at"),
        last_success_at: optional_string("last_success_at"),
        last_failure_at: optional_string("last_failure_at"),
        last_error: optional_string("last_error"),
        evidence_refusal_summary: optional_string("evidence_refusal_summary"),
    }
}

fn native_transport_status(
    object: Option<&serde_json::Map<String, Value>>,
) -> NativeTransportStatus {
    let Some(object) = object else {
        return transport_status(
            "unknown",
            "transport_unavailable",
            "Shipping transport fields unavailable.",
        );
    };

    let is_offline = object
        .get("is_offline")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let parse_errors = get_u64(object, "parse_error_count_1h");
    let payload_rejections = get_u64(object, "ship_payload_rejections_1h");
    let payload_too_large = get_u64(object, "ship_payload_too_large_1h");
    let attempts_active = object.get("ship_attempts_10m").and_then(Value::as_u64);
    let connect_errors = get_u64(object, "ship_connect_errors_10m");
    let server_errors = get_u64(object, "ship_server_errors_10m");
    let rate_limited = get_u64(object, "ship_rate_limited_10m");
    let retryable_client_errors = get_u64(object, "ship_retryable_client_errors_10m");
    let last_ship_result = object.get("last_ship_result").and_then(Value::as_str);
    let pending_work = native_payload_has_pending_work(object);
    let progress = object.get("shipping_progress").and_then(|value| {
        serde_json::from_value::<crate::heartbeat::ShippingProgress>(value.clone()).ok()
    });
    let progress_age = progress
        .as_ref()
        .and_then(|value| rfc3339_age_seconds(&value.observed_at));
    let progress_is_unavailable =
        progress.is_none() || progress_age.is_none_or(|age| age >= ENGINE_STALE_SECONDS);
    let progress_claims_pending = progress.as_ref().is_some_and(|value| value.pending_work);
    let effective_pending_work = match (
        pending_work,
        progress.as_ref().map(|value| value.pending_work),
    ) {
        (Some(projected), Some(current)) => Some(projected || current),
        (projected, current) => projected.or(current),
    };

    let connect_error_burst = is_transport_error_burst(
        connect_errors,
        attempts_active.unwrap_or(0),
        last_ship_result,
        "connect_error",
    );
    let server_error_burst = is_transport_error_burst(
        server_errors,
        attempts_active.unwrap_or(0),
        last_ship_result,
        "server_error",
    );
    let rate_limited_burst = is_transport_error_burst(
        rate_limited,
        attempts_active.unwrap_or(0),
        last_ship_result,
        "rate_limited",
    );
    let retryable_client_error_burst = is_transport_error_burst(
        retryable_client_errors,
        attempts_active.unwrap_or(0),
        last_ship_result,
        "retryable_client_error",
    );

    if payload_rejections > 0 {
        transport_status(
            "broken",
            "payload_rejected",
            &format!("{payload_rejections} ship payload rejection(s) in the last hour."),
        )
    } else if payload_too_large > 0 {
        transport_status(
            "broken",
            "payload_too_large",
            &format!("{payload_too_large} ship payload too-large rejection(s) in the last hour."),
        )
    } else if is_offline {
        transport_status("offline", "reported_offline", "Engine reported offline.")
    } else if parse_errors > 0 {
        transport_status(
            "degraded",
            "parse_errors",
            &format!("{parse_errors} parse error(s) in the last hour."),
        )
    } else if effective_pending_work == Some(true)
        && !progress_is_unavailable
        && progress.as_ref().is_some_and(|progress| {
            progress.pending_work
                && (progress.stalled
                    || progress
                        .seconds_without_progress
                        .saturating_add(progress_age.unwrap_or(0))
                        >= 60)
        })
    {
        transport_status(
            "degraded",
            "ship_stalled",
            "Pending uploads are not making useful progress.",
        )
    } else if effective_pending_work != Some(false)
        && (progress_is_unavailable || (pending_work != Some(false) && !progress_claims_pending))
    {
        transport_status(
            "unknown", "transport_unavailable",
            "Pending upload progress is unavailable; historical receipts cannot prove current health.",
        )
    } else if attempts_active.is_none() {
        transport_status(
            "unknown",
            "transport_unavailable",
            "Shipping transport window is unavailable.",
        )
    } else if connect_error_burst {
        transport_status(
            "degraded",
            "connect_errors",
            &format!("{connect_errors} ship connect error(s) in the active window."),
        )
    } else if server_error_burst {
        transport_status(
            "degraded",
            "server_errors",
            &format!("{server_errors} ship server error(s) in the active window."),
        )
    } else if rate_limited_burst {
        transport_status(
            "degraded",
            "rate_limited",
            &format!("{rate_limited} rate-limit response(s) in the active window."),
        )
    } else if retryable_client_error_burst {
        transport_status(
            "degraded",
            "retryable_client_errors",
            &format!("{retryable_client_errors} retryable client error(s) in the active window."),
        )
    } else {
        transport_status("healthy", "healthy", "Shipping healthy.")
    }
}

/// Mirror `heartbeat::payload_has_pending_work` at the native JSON boundary.
/// Compact/legacy status fixtures are reduced conservatively so a newly
/// observed lane can never be treated as zero.
fn native_payload_has_pending_work(object: &serde_json::Map<String, Value>) -> Option<bool> {
    let archive_paused = object
        .get("archive_backlog")
        .and_then(Value::as_object)
        .is_some_and(|archive| {
            archive.get("mode").and_then(Value::as_str) == Some("paused")
                || archive.get("state").and_then(Value::as_str) == Some("paused")
        });
    let mut observed_lane = false;
    let mut pending = false;

    if let Some(value) = object.get("storage_v2_outbox") {
        let outbox = value.as_object()?;
        let count = outbox.get("pending_count").and_then(Value::as_u64)?;
        observed_lane = true;
        pending |= count > 0 && !archive_paused;
    }

    if let Some(value) = object.get("archive_backlog") {
        let archive = value.as_object()?;
        if let Some(value) = archive.get("pending_ranges") {
            observed_lane = true;
            pending |= value.as_u64()? > 0 && !archive_paused;
        }
        if let Some(value) = archive.get("pending_bytes") {
            observed_lane = true;
            pending |= value.as_u64()? > 0 && !archive_paused;
        }
    }

    if let Some(value) = object.get("ship_scheduler") {
        let scheduler = value.as_object()?;
        for key in [
            "ready_live",
            "in_flight_live",
            "ready_retry",
            "ready_scan",
            "in_flight_retry",
            "in_flight_scan",
            "ready_backlog",
            "in_flight_backlog",
        ] {
            if let Some(value) = scheduler.get(key) {
                observed_lane = true;
                let count = value.as_u64()?;
                let archive_work =
                    !archive_paused && !matches!(key, "ready_live" | "in_flight_live");
                pending |=
                    count > 0 && (archive_work || matches!(key, "ready_live" | "in_flight_live"));
            }
        }
    }

    observed_lane.then_some(pending)
}

fn print_native_repair_plan(plan: &NativeRepairPlan) {
    println!("{} ({})", plan.headline, plan.recommendation);
    println!("Machine State");
    println!("  path: {}", plan.machine_state.path);
    println!(
        "  configured: {}",
        if plan.machine_state.configured {
            "yes"
        } else {
            "no"
        }
    );
    if let Some(error) = &plan.machine_state.error {
        println!("  error: {error}");
    }
    println!("Engine");
    println!("  health: {}", plan.engine_health.health_state);
    println!("  status file: {}", plan.engine_health.engine_status.path);
    if !plan.reasons.is_empty() {
        println!("Reasons");
        for reason in &plan.reasons {
            println!("  - {reason}");
        }
    }
    if !plan.suggested_actions.is_empty() {
        println!("Suggested Actions");
        for action in &plan.suggested_actions {
            match &action.command {
                Some(command) => println!("  - {}: {}", action.label, command),
                None => println!("  - {}", action.label),
            }
        }
    }
    println!("Note");
    println!("  {}", plan.notes[0]);
}

fn print_native_repair_execution(execution: &NativeRepairExecution) {
    println!("{} ({})", execution.headline, execution.state);
    println!("Machine State");
    println!("  path: {}", execution.machine_state.path);
    println!(
        "  configured: {}",
        if execution.machine_state.configured {
            "yes"
        } else {
            "no"
        }
    );
    if let Some(service) = &execution.service {
        println!("Service");
        println!("  path: {}", service.path);
        println!("  exists: {}", if service.exists { "yes" } else { "no" });
        println!("  platform: {}", service.platform);
        if let Some(matches) = service.longhouse_home_matches {
            println!(
                "  LONGHOUSE_HOME matches: {}",
                if matches { "yes" } else { "no" }
            );
        }
        if let Some(error) = &service.error {
            println!("  error: {error}");
        }
    }
    println!("Before");
    println!("  health: {}", execution.before_health.health_state);
    if let Some(after) = &execution.after_health {
        println!("After");
        println!("  health: {}", after.health_state);
    }
    if !execution.actions.is_empty() {
        println!("Actions");
        for action in &execution.actions {
            match (&action.command, &action.error) {
                (Some(command), Some(error)) => {
                    println!(
                        "  - {} ({}): {} [{error}]",
                        action.label, action.status, command
                    )
                }
                (Some(command), None) => {
                    println!("  - {} ({}): {}", action.label, action.status, command)
                }
                (None, Some(error)) => {
                    println!("  - {} ({}): {error}", action.label, action.status)
                }
                (None, None) => println!("  - {} ({})", action.label, action.status),
            }
        }
    }
    if let Some(note) = execution.notes.first() {
        println!("Note");
        println!("  {note}");
    }
}

fn transport_status(status: &str, reason: &str, summary: &str) -> NativeTransportStatus {
    NativeTransportStatus {
        status: status.to_string(),
        status_reason: reason.to_string(),
        status_summary: summary.to_string(),
    }
}

fn is_transport_error_burst(
    error_count: u64,
    ship_attempts: u64,
    last_ship_result: Option<&str>,
    result_kind: &str,
) -> bool {
    if error_count == 0 {
        return false;
    }
    if last_ship_result == Some(result_kind)
        && error_count >= CURRENT_TRANSPORT_ERROR_DEGRADED_MIN_COUNT
    {
        return true;
    }
    if result_kind != "connect_error" {
        return false;
    }
    if ship_attempts == 0 || error_count < TRANSPORT_ERROR_DEGRADED_MIN_COUNT {
        return false;
    }
    (error_count as f64 / ship_attempts as f64) >= TRANSPORT_ERROR_DEGRADED_MIN_RATE
}

fn get_u64(object: &serde_json::Map<String, Value>, key: &str) -> u64 {
    object.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn age_seconds_since(modified: SystemTime) -> u64 {
    SystemTime::now()
        .duration_since(modified)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// The native pair (`longhouse`, `longhouse-engine`) is upgraded by the
/// installer and its self-update; `longhouse-server` only by `uv tool upgrade`.
const RUNTIME_HOST_UPGRADE_COMMAND: &str = "uv tool upgrade longhouse";
const NATIVE_INSTALL_COMMAND: &str = "curl -fsSL https://get.longhouse.ai/install.sh | bash";
const RUNTIME_HOST_HEALTH_TIMEOUT: Duration = Duration::from_secs(3);

/// The release (major, minor, patch) of a build string: "0.1.95",
/// "0.1.95 (7ac808c0)" and "0.1.95-dev+7ac808c0" are all 0.1.95. Dev builds
/// compare by release, never by commit.
fn release_triplet(version: &str) -> Option<(u64, u64, u64)> {
    let core = version
        .trim()
        .trim_start_matches('v')
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()?;
    let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
    let triplet = (parts.next()??, parts.next()??, parts.next()??);
    Some(triplet)
}

/// One plain line when this machine and its Runtime Host run different
/// releases, naming the fix for whichever side is older. None when they match
/// or either version is unknown.
fn version_skew_line(machine: &str, host: &str, host_is_hosted: bool) -> Option<String> {
    let machine_release = release_triplet(machine)?;
    let host_release = release_triplet(host)?;
    let show = |(major, minor, patch): (u64, u64, u64)| format!("{major}.{minor}.{patch}");
    let (machine_text, host_text) = (show(machine_release), show(host_release));
    match machine_release.cmp(&host_release) {
        std::cmp::Ordering::Equal => None,
        std::cmp::Ordering::Less => Some(format!(
            "This machine runs {machine_text}, older than the Runtime Host's {host_text}. \
Update this machine: {NATIVE_INSTALL_COMMAND}"
        )),
        std::cmp::Ordering::Greater if host_is_hosted => Some(format!(
            "The Runtime Host runs {host_text}, older than this machine's {machine_text}. \
Longhouse updates hosted Runtime Hosts itself."
        )),
        std::cmp::Ordering::Greater => Some(format!(
            "The Runtime Host runs {host_text}, older than this machine's {machine_text}. \
On the Runtime Host, run: {RUNTIME_HOST_UPGRADE_COMMAND}"
        )),
    }
}

/// The Runtime Host's build as `/api/health` reports it ("0.1.95 (7ac808c0)"
/// for a release, "0.1.95-dev+7ac808c0" otherwise), or None when it reports none.
fn runtime_host_build_label(health: &Value) -> Option<String> {
    let build = health.get("build")?;
    let version = build.get("version")?.as_str()?.trim();
    if version.is_empty() {
        return None;
    }
    let short = build
        .get("commit_short")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            build
                .get("commit")
                .and_then(Value::as_str)
                .map(|commit| commit.chars().take(8).collect())
        })
        .filter(|short| !short.is_empty());
    let release = build.get("channel").and_then(Value::as_str) == Some("release");
    Some(match short {
        Some(short) if release => format!("{version} ({short})"),
        Some(short) => format!("{version}-dev+{short}"),
        None => version.to_string(),
    })
}

fn runtime_url_is_hosted(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| host == "longhouse.ai" || host.ends_with(".longhouse.ai"))
}

/// Ask the Runtime Host for its build. A short timeout: this is one line of a
/// health report, not a reason to hang it.
fn fetch_runtime_host_build(runtime_url: &str) -> Result<String, String> {
    let url = format!("{}/api/health", runtime_url.trim_end_matches('/'));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| err.to_string())?;
    let body: Value = runtime.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(RUNTIME_HOST_HEALTH_TIMEOUT)
            .build()
            .map_err(|err| err.to_string())?;
        // An unhealthy host answers 503 with the same body, build included.
        let response = client.get(&url).send().await.map_err(|err| {
            if err.is_timeout() {
                "timed out".to_string()
            } else if err.is_connect() {
                "not answering".to_string()
            } else {
                err.to_string()
            }
        })?;
        response
            .json::<Value>()
            .await
            .map_err(|_| "answered without a version".to_string())
    })?;
    runtime_host_build_label(&body).ok_or_else(|| "answered without a version".to_string())
}

/// The Versions block of `longhouse local-health`: this machine's engine, the
/// Runtime Host's server, and one line when their releases differ.
fn native_versions_lines(
    machine: &str,
    runtime_url: Option<&str>,
    host: Option<&Result<String, String>>,
) -> Vec<String> {
    let mut lines = vec!["Versions".to_string(), format!("  this machine: {machine}")];
    match (runtime_url, host) {
        (Some(url), Some(Ok(host_build))) => {
            lines.push(format!("  Runtime Host: {host_build} at {url}"));
            if let Some(skew) = version_skew_line(machine, host_build, runtime_url_is_hosted(url)) {
                lines.push(format!("  {skew}"));
            }
        }
        (Some(url), Some(Err(error))) => {
            lines.push(format!("  Runtime Host: unknown ({url} {error})"));
        }
        _ => lines.push("  Runtime Host: not set up on this machine".to_string()),
    }
    lines
}

fn configured_runtime_url(state_root: Option<&Path>) -> Option<String> {
    let raw = std::fs::read_to_string(machine_state_path(state_root).ok()?).ok()?;
    let state = serde_json::from_str::<Value>(&raw).ok()?;
    let url = state.get("runtime_url")?.as_str()?.trim();
    runtime_url_looks_configured(url).then(|| url.to_string())
}

fn print_native_versions(state_root: Option<&Path>) {
    let machine = crate::build_identity::BuildIdentity::current().qualified();
    let runtime_url = configured_runtime_url(state_root);
    let host = runtime_url.as_deref().map(fetch_runtime_host_build);
    for line in native_versions_lines(&machine, runtime_url.as_deref(), host.as_ref()) {
        println!("{line}");
    }
}

fn print_native_local_health(health: &NativeLocalHealth) {
    println!("{} ({})", health.headline, health.health_state);
    println!("Engine");
    println!("  status file: {}", health.engine_status.path);
    println!(
        "  exists: {}",
        if health.engine_status.exists {
            "yes"
        } else {
            "no"
        }
    );
    println!(
        "  age: {}",
        health
            .engine_status
            .age_seconds
            .map(|age| format!("{age}s"))
            .unwrap_or_else(|| "-".to_string())
    );
    if let Some(error) = &health.engine_status.error {
        println!("  error: {error}");
    }
    if let Some(bytes) = health.engine_status.local_database_bytes {
        println!("  database bytes: {bytes}");
    }
    println!("Runtime Event Outbox");
    println!("  state: {}", health.runtime_event_outbox.status);
    println!(
        "  oldest age: {}",
        health
            .runtime_event_outbox
            .age_seconds
            .map(|age| format!("{age}s"))
            .unwrap_or_else(|| "unknown".to_string())
    );
    let pending_count = health
        .runtime_event_outbox
        .pending_count
        .map(|count| {
            if health.runtime_event_outbox.pending_count_is_lower_bound == Some(true) {
                format!("at least {count}")
            } else {
                count.to_string()
            }
        })
        .unwrap_or_else(|| "unknown".to_string());
    println!("  pending: {pending_count}");
    println!(
        "  oldest: {}",
        health
            .runtime_event_outbox
            .oldest_pending_at
            .as_deref()
            .unwrap_or("unknown")
    );
    println!(
        "  observed: {}",
        health
            .runtime_event_outbox
            .observed_at
            .as_deref()
            .unwrap_or("unknown")
    );
    println!("Transport");
    println!("  status: {}", health.transport.status);
    println!("  summary: {}", health.transport.status_summary);
    if let Some(control_channel) = &health.control_channel {
        if let Some(status) = control_channel.get("status").and_then(Value::as_str) {
            println!("Control Channel");
            println!("  status: {status}");
        }
    }
    if !health.reasons.is_empty() {
        println!("Reasons");
        for reason in &health.reasons {
            println!("  - {reason}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn release_triplet_reads_release_dev_and_display_forms() {
        assert_eq!(release_triplet("0.1.95"), Some((0, 1, 95)));
        assert_eq!(release_triplet("0.1.95 (7ac808c0)"), Some((0, 1, 95)));
        assert_eq!(
            release_triplet("0.1.95-dev+7ac808c0.dirty"),
            Some((0, 1, 95))
        );
        assert_eq!(release_triplet("v0.2.0"), Some((0, 2, 0)));
        assert_eq!(release_triplet("unknown"), None);
        assert_eq!(release_triplet("0.1"), None);
    }

    #[test]
    fn version_skew_compares_releases_not_commits() {
        // Same release, different commits and channels: no skew.
        assert_eq!(
            version_skew_line("0.1.95-dev+aaaaaaaa", "0.1.95 (bbbbbbbb)", false),
            None
        );
        let machine_older = version_skew_line("0.1.94 (aaaaaaaa)", "0.1.95-dev+bbbbbbbb", false)
            .expect("an older machine is skew");
        assert_eq!(
            machine_older,
            "This machine runs 0.1.94, older than the Runtime Host's 0.1.95. \
Update this machine: curl -fsSL https://get.longhouse.ai/install.sh | bash"
        );
        let host_older = version_skew_line("0.1.96 (aaaaaaaa)", "0.1.95 (bbbbbbbb)", false)
            .expect("an older Runtime Host is skew");
        assert_eq!(
            host_older,
            "The Runtime Host runs 0.1.95, older than this machine's 0.1.96. \
On the Runtime Host, run: uv tool upgrade longhouse"
        );
        let hosted = version_skew_line("0.1.96", "0.1.95", true).unwrap();
        assert!(!hosted.contains("uv tool"), "{hosted}");
        assert!(!hosted.contains('\u{2014}'), "no em dashes in user copy");
        assert_eq!(version_skew_line("0.1.96", "garbage", false), None);
    }

    #[test]
    fn runtime_host_build_label_reads_api_health_build() {
        let release = json!({"status": "healthy", "build": {
            "version": "0.1.95", "commit": "7ac808c098ecd898", "commit_short": "7ac808c0", "channel": "release"
        }});
        assert_eq!(
            runtime_host_build_label(&release).as_deref(),
            Some("0.1.95 (7ac808c0)")
        );
        let dev = json!({"build": {"version": "0.1.95", "commit": "7ac808c098ecd898", "channel": "main"}});
        assert_eq!(
            runtime_host_build_label(&dev).as_deref(),
            Some("0.1.95-dev+7ac808c0")
        );
        let missing = json!({"build": {"error": "missing", "detail": "no identity"}});
        assert_eq!(runtime_host_build_label(&missing), None);
    }

    #[test]
    fn local_health_versions_block_names_both_sides_and_the_fix() {
        let host = Ok("0.1.94 (bbbbbbbb)".to_string());
        let lines = native_versions_lines(
            "0.1.95-dev+aaaaaaaa",
            Some("http://127.0.0.1:8080"),
            Some(&host),
        );
        assert_eq!(
            lines,
            vec![
                "Versions",
                "  this machine: 0.1.95-dev+aaaaaaaa",
                "  Runtime Host: 0.1.94 (bbbbbbbb) at http://127.0.0.1:8080",
                "  The Runtime Host runs 0.1.94, older than this machine's 0.1.95. \
On the Runtime Host, run: uv tool upgrade longhouse",
            ]
        );
        let same = Ok("0.1.95 (bbbbbbbb)".to_string());
        assert_eq!(
            native_versions_lines(
                "0.1.95-dev+aaaaaaaa",
                Some("http://127.0.0.1:8080"),
                Some(&same)
            )
            .len(),
            3
        );
        let unreachable = Err("not answering".to_string());
        assert_eq!(
            native_versions_lines("0.1.95", Some("http://127.0.0.1:8080"), Some(&unreachable))[2],
            "  Runtime Host: unknown (http://127.0.0.1:8080 not answering)"
        );
        assert_eq!(
            native_versions_lines("0.1.95", None, None)[2],
            "  Runtime Host: not set up on this machine"
        );
        assert!(runtime_url_is_hosted("https://david010.longhouse.ai"));
        assert!(!runtime_url_is_hosted("http://127.0.0.1:8080"));
    }

    #[test]
    fn native_build_snapshot_compares_full_native_identity() {
        let installed = json!({
            "version": "0.1.64",
            "commit": "bbbbbbbb2222222222222222222222222222cccc",
            "commit_short": "bbbbbbbb",
            "dirty": false,
            "built_at": "2026-10-01T07:17:14Z",
            "channel": "dev",
        });
        let pair = json!({"facade": installed, "engine": installed});
        let mut payload = json!({"build": installed});
        assert_eq!(
            native_build_snapshot(Some(&payload), pair.clone())["engine_restart_pending"],
            false,
        );
        payload["build"]["commit_short"] = json!("bbbb");
        assert_eq!(
            native_build_snapshot(Some(&payload), pair.clone())["engine_restart_pending"],
            false,
        );
        payload["build"]["commit"] = json!("bbbbbbbb3333333333333333333333333333dddd");
        assert_eq!(
            native_build_snapshot(Some(&payload), pair)["engine_restart_pending"],
            true,
        );
    }

    #[test]
    fn native_build_snapshot_keeps_unknown_and_replacement_evidence_distinct() {
        let unavailable = json!({"error": "unavailable"});
        let mut payload = json!({"build": {"commit_short": "bbbbbbbb"}});
        assert!(native_build_snapshot(Some(&payload), unavailable.clone())
            ["engine_restart_pending"]
            .is_null(),);
        payload["binary_mtime"] = json!("2026-10-03T12:00:00Z");
        payload["daemon_started_at"] = json!("2026-10-01T12:00:00Z");
        assert_eq!(
            native_build_snapshot(Some(&payload), unavailable)["engine_restart_pending"],
            true,
        );
    }

    #[test]
    fn service_path_includes_provider_vendor_install_dirs() {
        // A Linux workbench with codex (npm user prefix), opencode, and a
        // bun-installed CLI advertised none of them until they were symlinked
        // into ~/.local/bin by hand.
        let path = common_service_path(Path::new("/home/u"));
        let entries: Vec<&str> = path.split(':').collect();
        for expected in [
            "/home/u/.local/bin",
            "/home/u/.opencode/bin",
            "/home/u/.bun/bin",
            "/home/u/.npm-global/bin",
            "/usr/bin",
        ] {
            assert!(
                entries.contains(&expected),
                "{expected} missing from {path}"
            );
        }
        assert_eq!(
            entries[0], "/home/u/.local/bin",
            "~/.local/bin keeps precedence"
        );
    }

    #[test]
    fn service_repair_requires_configured_machine_and_positive_artifact_evidence() {
        let configured = json!({
            "runtime_url": "https://example.longhouse.ai",
            "machine_name": "cinder",
        });
        let mut service = NativeRepairServiceStatus {
            path: "/example/service".to_string(),
            exists: false,
            platform: "macos",
            longhouse_home_present: false,
            longhouse_home_matches: None,
            native_engine_matches: None,
            error: None,
        };
        assert_eq!(
            native_service_repair_reason(Some(&configured), &service),
            Some("service_not_installed")
        );
        assert_eq!(native_service_repair_reason(None, &service), None);
        assert_eq!(
            native_service_repair_reason(Some(&json!({})), &service),
            None
        );
        service.error = Some("permission denied".to_string());
        assert_eq!(
            native_service_repair_reason(Some(&configured), &service),
            None
        );
        service.error = None;
        service.exists = true;
        assert_eq!(
            native_service_repair_reason(Some(&configured), &service),
            None
        );
        service.longhouse_home_matches = Some(true);
        service.native_engine_matches = Some(true);
        assert_eq!(
            native_service_repair_reason(Some(&configured), &service),
            None
        );
        service.native_engine_matches = Some(false);
        assert_eq!(
            native_service_repair_reason(Some(&configured), &service),
            Some("service_artifact_mismatch")
        );
        service.native_engine_matches = Some(true);
        service.longhouse_home_matches = Some(false);
        assert_eq!(
            native_service_repair_reason(Some(&configured), &service),
            Some("service_artifact_mismatch")
        );
    }

    fn connected_machine_without_engine(dir: &Path) -> NativeLocalHealth {
        write_machine_setup(
            dir,
            Some(json!({
                "runtime_url": "https://example.longhouse.ai",
                "machine_name": "box",
            })),
            Some("token"),
        );
        let path = dir.join("agent").join("engine-status.json");
        let mut health = native_health_from_parts(&path, false, None, None, None);
        apply_native_machine_setup(&mut health, setup_for(dir));
        health
    }

    #[test]
    fn local_health_names_a_missing_service_instead_of_stale_discovery() {
        let dir = tempfile::tempdir().unwrap();
        // A connected container: credentials stored, no service, no engine.
        let mut health = connected_machine_without_engine(dir.path());
        assert_eq!(health.headline, "Session discovery is stale");
        apply_native_service_reason(&mut health, Some("service_not_installed"), true);
        assert!(
            health.headline.starts_with(
                "The Machine Agent service is not installed, and this machine has no systemd"
            ),
            "{}",
            health.headline
        );
        assert!(health
            .headline
            .contains("`longhouse machine repair --repair-service`"));
        assert!(health
            .reasons
            .contains(&"service_not_installed".to_string()));

        let mut health = connected_machine_without_engine(dir.path());
        apply_native_service_reason(&mut health, Some("service_not_installed"), false);
        assert_eq!(
            health.headline,
            "The Machine Agent service is not installed. Run `longhouse machine repair --repair-service`"
        );
    }

    #[test]
    fn local_health_says_sync_stopped_after_a_one_shot_local_import() {
        // `longhouse-server onboard` with no systemd: the local trial URL is stored
        // (no machine name, no token: a loopback trial needs no sign-in), the
        // sessions were imported once, and nothing runs the Machine Agent.
        let dir = tempfile::tempdir().unwrap();
        write_machine_setup(
            dir.path(),
            Some(json!({"runtime_url": "http://127.0.0.1:8080", "machine_name": null})),
            None,
        );
        let path = dir.path().join("agent").join("engine-status.json");
        let trial = || {
            let mut health = native_health_from_parts(&path, false, None, None, None);
            apply_native_machine_setup(&mut health, setup_for(dir.path()));
            assert_eq!(health.health_state, "setup_required");
            health
        };

        let mut health = trial();
        apply_native_sync_not_running(&mut health, true, true, true);
        assert_eq!(health.health_state, "broken");
        assert!(
            health.headline.starts_with("Sync is not running."),
            "{}",
            health.headline
        );
        assert!(health.headline.contains("`longhouse-engine connect`"));
        assert!(health
            .headline
            .contains("`longhouse machine repair --repair-service`"));
        assert!(!health.headline.contains('\u{2014}'));
        assert_eq!(health.reasons, vec!["sync_not_running".to_string()]);
        assert_eq!(
            native_desktop_suggested_action_ids(&health.reasons),
            vec!["repair_machine".to_string()]
        );

        // Never imported, or a remote Runtime Host that needs a sign-in: still a first run.
        let mut health = trial();
        apply_native_sync_not_running(&mut health, true, false, true);
        assert_eq!(
            health.headline,
            "Sign in to connect this machine to Longhouse"
        );
        let mut health = trial();
        apply_native_sync_not_running(&mut health, false, true, true);
        assert_eq!(health.health_state, "setup_required");

        assert!(runtime_url_is_loopback("http://127.0.0.1:8080"));
        assert!(runtime_url_is_loopback("http://localhost:8080"));
        assert!(runtime_url_is_loopback("http://[::1]:8080"));
        assert!(!runtime_url_is_loopback("https://david010.longhouse.ai"));
    }

    #[test]
    fn local_health_keeps_stale_discovery_when_the_service_exists() {
        let dir = tempfile::tempdir().unwrap();
        let mut health = connected_machine_without_engine(dir.path());
        apply_native_service_reason(&mut health, None, false);
        assert_eq!(health.headline, "Session discovery is stale");

        // A mismatched service is a repair reason, not the headline.
        let mut health = connected_machine_without_engine(dir.path());
        apply_native_service_reason(&mut health, Some("service_artifact_mismatch"), false);
        assert_eq!(health.headline, "Session discovery is stale");
        assert!(health
            .reasons
            .contains(&"service_artifact_mismatch".to_string()));

        // Signing in comes first on a machine that is not set up.
        let mut health = native_health_from_parts(
            &dir.path().join("none").join("engine-status.json"),
            false,
            None,
            None,
            None,
        );
        apply_native_machine_setup(&mut health, setup_for(&dir.path().join("none")));
        apply_native_service_reason(&mut health, Some("service_not_installed"), true);
        assert_eq!(
            health.headline,
            "Sign in to connect this machine to Longhouse"
        );
    }

    #[test]
    fn embedded_contract_describes_available_native_commands() {
        let contract = embedded_contract().unwrap();
        assert_eq!(contract.native_owner.binary, "longhouse");
        assert_eq!(contract.native_owner.namespace, "device");
        assert_eq!(contract.native_owner.status, "available");
        assert!(contract.commands.len() >= 6);
        assert!(contract
            .commands
            .iter()
            .all(|command| matches!(command.status.as_str(), "available" | "excluded")));
    }

    #[test]
    fn desktop_envelope_satisfies_the_consumer_contract() {
        let engine_payload = serde_json::json!({
            "version": "test",
            "local_database_bytes": 123456,
            "sessions": [{
                "session_id": "s1",
                "provider": "claude",
                "control_path": "managed",
                "state": "attached",
                "timeline_title": "Review the panel",
                "workspace": {"label": "longhouse"},
                "bridge": {
                    "status": "ready",
                    "pid": 42,
                    "launch_mode": "tui",
                    "ui_attached": true,
                    "ui_presence": "foreground_tui"
                },
                "reason_codes": ["a"],
            }],
        });
        let machine_state = serde_json::json!({
            "runtime_url": "https://example.longhouse.ai",
            "machine_name": "cinder",
        });
        let health = native_health_from_parts(
            Path::new("/tmp/engine-status.json"),
            true,
            Some(0),
            Some(engine_payload.clone()),
            None,
        );
        assert_eq!(health.engine_status.local_database_bytes, Some(123456));

        let envelope = native_desktop_health_from_parts(
            health,
            Some(engine_payload),
            Some(&machine_state),
            Some("/tmp/device-token".to_string()),
            "2026-08-03T16:00:00Z".to_string(),
        );
        let value = serde_json::to_value(&envelope).unwrap();

        // Swift declares these non-optional; their absence is what made the
        // whole payload undecodable.
        assert!(value["severity"].is_string());
        assert!(value["suggested_actions"].is_array());
        assert!(value["collected_at"].is_string());
        // Swift declares managed_sessions as an array, not {count}.
        assert_eq!(value["managed_sessions"].as_array().unwrap().len(), 1);
        assert_eq!(value["managed_sessions"][0]["workspace_label"], "longhouse");
        assert_eq!(value["managed_sessions"][0]["bridge_pid"], 42);
        assert_eq!(value["managed_sessions"][0]["launch_mode"], "tui");
        assert_eq!(value["managed_sessions"][0]["ui_attached"], true);
        assert_eq!(
            value["managed_sessions"][0]["ui_presence"],
            "foreground_tui"
        );
        // Swift reads engine data from engine_status.payload, not flat keys.
        assert_eq!(value["engine_status"]["payload"]["version"], "test");
        // Without realtime the app never opens the projection stream and every
        // session renders activity-unknown forever.
        assert_eq!(value["realtime"]["machine_name"], "cinder");
        assert_eq!(value["managed_summary"]["attached_count"], 1);
        // Never claimed, because this producer does not look for orphan bridges.
        assert!(value["managed_summary"]
            .get("orphan_bridge_count")
            .is_none());
    }

    fn quiet_native_payload() -> Value {
        let now = chrono::Utc::now().to_rfc3339();
        json!({
            "storage_v2_outbox": {"pending_count": 0},
            "ship_attempts_10m": 1,
            "daemon_started_at": now.clone(),
            "shipping_progress": {
                "pending_work": false,
                "stalled": false,
                "seconds_without_progress": 0,
                "observed_at": now.clone()
            },
            "local_projection": {
                "engine_pulse_at": now.clone(),
                "generated_at": now.clone(),
                "last_reconciled_at": now.clone(),
                "reconciliation": {"state": "idle"}
            },
        })
    }

    #[test]
    fn native_health_says_the_workspace_was_deleted_instead_of_updating() {
        let now = chrono::Utc::now().to_rfc3339();
        let mut payload = quiet_native_payload();
        payload["host_link"] = json!({
            "state": "workspace_gone",
            "since": now.clone(),
            "claim": null,
            "claim_started_at": null,
            "last_acknowledged_at": null,
            "fresh_horizon_secs": 120,
            "runtime_epoch": null,
            "workspace_gone": true
        });
        let health = native_health_from_parts(
            Path::new("/tmp/engine-status.json"),
            true,
            Some(0),
            Some(payload),
            None,
        );
        assert!(health
            .reasons
            .iter()
            .any(|reason| reason == "workspace_deleted"));
        assert!(!health
            .reasons
            .iter()
            .any(|reason| reason == "host_updating"));
        assert!(health.headline.contains("This workspace was deleted"));
        assert!(health.headline.contains("longhouse uninstall"));
        assert_eq!(
            native_desktop_suggested_action_ids(&health.reasons),
            vec!["uninstall_machine".to_string()]
        );
    }

    #[test]
    fn native_health_names_a_server_older_than_the_engine() {
        let mut payload = quiet_native_payload();
        payload["storage_v2_outbox"] = json!({
            "pending_count": 1,
            "blocked_source_count": 1,
            "reconciling_blocked_source_count": 1,
            "unresolved_blocked_source_count": 0,
            "latest_block_kind": "server_older_than_engine"
        });
        let health = native_health_from_parts(
            Path::new("/tmp/engine-status.json"),
            true,
            Some(0),
            Some(payload),
            None,
        );
        assert!(health
            .reasons
            .iter()
            .any(|reason| reason == "server_older_than_engine"));
        assert_eq!(
            health.headline,
            "The server is older than this engine and rejected uploads; waiting for the server to update."
        );
    }

    #[test]
    fn native_health_waits_for_the_host_freshness_horizon_after_a_failed_post() {
        let now = chrono::Utc::now().to_rfc3339();
        let mut payload = json!({
            "storage_v2_outbox": {"pending_count": 0},
            "ship_attempts_10m": 1,
            "daemon_started_at": now.clone(),
            "shipping_progress": {
                "pending_work": false,
                "stalled": false,
                "seconds_without_progress": 0,
                "observed_at": now.clone()
            },
            "local_projection": {
                "engine_pulse_at": now.clone(),
                "generated_at": now.clone(),
                "last_reconciled_at": now.clone(),
                "reconciliation": {"state": "idle"}
            },
            "heartbeat_transport": {
                "state": "degraded",
                "last_attempt_at": now.clone(),
                "last_failure_at": now.clone(),
                "last_error": "POST returned 503: rejected"
            }
        });
        let failure = native_health_from_parts(
            Path::new("/tmp/engine-status.json"),
            true,
            Some(0),
            Some(payload.clone()),
            None,
        );
        assert_eq!(failure.heartbeat_transport.state, "degraded");
        assert!(!failure
            .reasons
            .iter()
            .any(|reason| reason == "heartbeat_post_failed"));
        assert_eq!(
            failure.heartbeat_transport.last_error.as_deref(),
            Some("POST returned 503: rejected")
        );

        let old = (chrono::Utc::now() - chrono::Duration::seconds(121)).to_rfc3339();
        payload["daemon_started_at"] = json!(old.clone());
        payload["heartbeat_transport"] = json!({
            "state": "degraded",
            "last_failure_at": now.clone(),
            "last_error": "POST returned 503: rejected"
        });
        payload["host_link"] = json!({
            "state": "unreachable",
            "since": old.clone(),
            "claim": null,
            "claim_started_at": null,
            "last_acknowledged_at": old.clone(),
            "fresh_horizon_secs": 120,
            "runtime_epoch": "runtime-a"
        });
        let stale = native_health_from_parts(
            Path::new("/tmp/engine-status.json"),
            true,
            Some(0),
            Some(payload.clone()),
            None,
        );
        assert!(stale
            .reasons
            .iter()
            .any(|reason| reason == "heartbeat_post_failed"));

        let claim_expected = (chrono::Utc::now() + chrono::Duration::seconds(60)).to_rfc3339();
        let claim_deadline = (chrono::Utc::now() + chrono::Duration::seconds(120)).to_rfc3339();
        let claim_cutoff = (chrono::Utc::now() + chrono::Duration::seconds(300)).to_rfc3339();
        payload["host_link"] = json!({
            "state": "updating",
            "since": now.clone(),
            "claim": {
                "type": "host.lifecycle",
                "state": "updating",
                "runtime_epoch": "runtime-b",
                "attempt_id": "attempt",
                "phase": "drain",
                "expected_back_by": claim_expected,
                "deadline": claim_deadline,
                "cutoff": claim_cutoff
            },
            "claim_started_at": now.clone(),
            "last_acknowledged_at": old.clone(),
            "fresh_horizon_secs": 120,
            "runtime_epoch": "runtime-b"
        });
        let updating = native_health_from_parts(
            Path::new("/tmp/engine-status.json"),
            true,
            Some(0),
            Some(payload.clone()),
            None,
        );
        assert!(updating
            .reasons
            .iter()
            .any(|reason| reason == "host_updating"));
        assert!(!updating
            .reasons
            .iter()
            .any(|reason| reason == "heartbeat_post_failed"));
        assert!(native_desktop_suggested_action_ids(&updating.reasons).is_empty());
        assert_eq!(updating.host_link, Some(payload["host_link"].clone()));
        let updating_desktop = native_desktop_health_from_parts(
            updating,
            None,
            None,
            None,
            chrono::Utc::now().to_rfc3339(),
        );
        assert_eq!(updating_desktop.severity, "info");
        assert!(updating_desktop.suggested_action_ids.is_empty());
        payload["host_link"]["claim"]["expected_back_by"] =
            json!((chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339());
        let slow = native_health_from_parts(
            Path::new("/tmp/engine-status.json"),
            true,
            Some(0),
            Some(payload.clone()),
            None,
        );
        assert!(slow
            .reasons
            .iter()
            .any(|reason| reason == "host_update_slow"));
        assert!(!slow
            .reasons
            .iter()
            .any(|reason| reason == "heartbeat_post_failed"));
        assert!(native_desktop_suggested_action_ids(&slow.reasons).is_empty());
        assert_eq!(slow.host_link, Some(payload["host_link"].clone()));
        let slow_desktop = native_desktop_health_from_parts(
            slow,
            None,
            None,
            None,
            chrono::Utc::now().to_rfc3339(),
        );
        assert_eq!(slow_desktop.severity, "info");
        assert!(slow_desktop.suggested_action_ids.is_empty());
    }

    #[test]
    fn native_health_degrades_refused_machine_evidence_without_calling_machine_offline() {
        let now = chrono::Utc::now().to_rfc3339();
        let mut payload = json!({
            "is_offline": false,
            "storage_v2_outbox": {"pending_count": 0},
            "ship_attempts_10m": 1,
            "shipping_progress": {
                "pending_work": false,
                "stalled": false,
                "seconds_without_progress": 0,
                "observed_at": now.clone()
            },
            "local_projection": {
                "engine_pulse_at": now.clone(),
                "generated_at": now.clone(),
                "last_reconciled_at": now,
                "reconciliation": {"state": "idle"}
            },
            "heartbeat_transport": {
                "state": "healthy",
                "evidence_state": "rejected",
                "last_success_at": "2026-09-18T12:00:00Z"
            }
        });
        let refused = native_health_from_parts(
            Path::new("/tmp/engine-status.json"),
            true,
            Some(0),
            Some(payload.clone()),
            None,
        );
        assert_eq!(refused.heartbeat_transport.state, "healthy");
        assert_eq!(refused.heartbeat_transport.evidence_state, "rejected");
        assert_eq!(refused.health_state, "degraded");
        assert!(refused
            .reasons
            .iter()
            .any(|reason| reason == "heartbeat_evidence_rejected"));
        assert!(!refused
            .reasons
            .iter()
            .any(|reason| reason == "engine_offline"));
        assert_eq!(refused.engine_status.is_offline, Some(false));

        payload["heartbeat_transport"]["evidence_state"] = json!("applied");
        let recovered = native_health_from_parts(
            Path::new("/tmp/engine-status.json"),
            true,
            Some(0),
            Some(payload),
            None,
        );
        assert_eq!(recovered.heartbeat_transport.evidence_state, "applied");
        assert!(!recovered
            .reasons
            .iter()
            .any(|reason| reason == "heartbeat_evidence_rejected"));
    }

    #[test]
    fn native_transport_health_reports_parse_errors() {
        let payload = json!({
            "parse_error_count_1h": 2,
            "ship_attempts_10m": 1,
        });

        let transport = native_transport_status(payload.as_object());

        assert_eq!(transport.status, "degraded");
        assert_eq!(transport.status_reason, "parse_errors");
        assert_eq!(
            transport.status_summary,
            "2 parse error(s) in the last hour."
        );
    }

    #[test]
    fn desktop_envelope_never_promotes_unmanaged_rows_to_managed_sessions() {
        let mut sessions = (0..47)
            .map(|index| {
                json!({
                    "provider": "antigravity",
                    "provider_session_id": format!("shadow-{index}"),
                    "control_path": "unmanaged",
                    "state": "unmanaged"
                })
            })
            .collect::<Vec<_>>();
        sessions.push(json!({
            "session_id": "managed-codex",
            "provider": "codex",
            "control_path": "managed",
            "state": "attached",
            "bridge": {"status": "ready"}
        }));
        let engine_payload = json!({"sessions": sessions});
        let health = native_health_from_parts(
            Path::new("/tmp/engine-status.json"),
            true,
            Some(0),
            Some(engine_payload.clone()),
            None,
        );

        let value = serde_json::to_value(native_desktop_health_from_parts(
            health,
            Some(engine_payload),
            None,
            None,
            "2026-08-31T12:00:00Z".to_string(),
        ))
        .unwrap();

        assert_eq!(value["managed_sessions"].as_array().unwrap().len(), 1);
        assert_eq!(value["managed_sessions"][0]["session_id"], "managed-codex");
        assert_eq!(value["managed_summary"]["attached_count"], 1);
        assert_eq!(value["managed_summary"]["detached_count"], 0);
        assert_eq!(value["managed_summary"]["degraded_count"], 0);
    }

    #[test]
    fn native_desktop_health_scopes_storage_actions_by_block_kind() {
        let reconciling = serde_json::json!({
            "storage_v2_outbox": {
                "blocked_source_count": 1,
                "unresolved_blocked_source_count": 0,
                "latest_block_source_epoch": "01234567-89ab-cdef-0123-456789abcdef",
                "latest_block_kind": "source_epoch_conflict"
            }
        });
        let unresolved = serde_json::json!({
            "storage_v2_outbox": {
                "unresolved_blocked_source_count": 1,
                "latest_block_source_epoch": "fedcba98-7654-3210-fedc-ba9876543210",
                "latest_unresolved_block_source_epoch": "abcdefab-cdef-abcd-efab-cdefabcdefab",
                "latest_block_kind": "source_epoch_conflict_unresolved"
            }
        });
        let reasons = vec!["storage_v2_sources_blocked".to_string()];

        let reconciling_actions = native_desktop_suggested_actions(Some(&reconciling), &reasons);
        let unresolved_actions = native_desktop_suggested_actions(Some(&unresolved), &reasons);

        assert_eq!(
            reconciling_actions,
            vec![
                "Inspect retained source evidence: longhouse shipping inspect --source-epoch 01234567-89ab-cdef-0123-456789abcdef --json."
            ]
        );
        assert_eq!(
            unresolved_actions,
            vec![
                "Inspect retained source evidence with longhouse shipping inspect --source-epoch abcdefab-cdef-abcd-efab-cdefabcdefab --json before retrying or discarding it."
            ]
        );
        assert_eq!(
            native_desktop_suggested_action_ids(&[
                "storage_v2_sources_blocked".to_string(),
                "storage_v2_sources_unresolved".to_string(),
                "storage_v2_sources_proof_unknown".to_string(),
            ]),
            vec!["inspect_storage_source"]
        );
    }

    #[test]
    fn native_desktop_health_scopes_unresolved_storage_action_by_block_kind() {
        let unresolved = serde_json::json!({
            "storage_v2_outbox": {
                "unresolved_blocked_source_count": 2,
                "latest_unresolved_block_source_epoch": "f43d0939-160b-4725-82c9-02daaacf5516",
                "latest_block_kind": "source_epoch_conflict_unresolved"
            }
        });

        assert_eq!(
            native_desktop_suggested_actions(
                Some(&unresolved),
                &["storage_v2_sources_unresolved".to_string()]
            ),
            vec![
                "Inspect retained source evidence with longhouse shipping inspect --source-epoch f43d0939-160b-4725-82c9-02daaacf5516 --json before retrying or discarding it."
            ]
        );
    }

    #[test]
    fn shipping_discard_advances_durable_lane_cursor() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let db_path = agent_dir.join("longhouse-shipper.db");
        let conn = crate::state::db::open_db(Some(&db_path)).unwrap();
        let epoch = uuid::Uuid::new_v4();
        let source_file = dir.path().join("transcript.jsonl");
        std::fs::write(&source_file, b"data").unwrap();

        conn.execute(
            "INSERT INTO source_epoch_registry (
                source_epoch, provider, opaque_source_id, file_incarnation,
                predecessor_epoch, start_reason, max_observed_len,
                source_revision, bound_session_id, created_at, updated_at
             ) VALUES (?1, 'claude', 'opaque-1', 'file-1', NULL, 'initial', 100, NULL, NULL, 'now', 'now')",
            [epoch.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO source_epoch_lane_state (
                source_epoch, lane, last_position, updated_at
             ) VALUES (?1, 'durable', 0, 'now')",
            [epoch.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pending_source_envelope (
                source_epoch, source_path, range_start, range_end, envelope_id,
                request_body_zstd, media_objects_zstd, raw_bytes, event_count,
                has_reply_evidence, has_more, created_at, attempt_count,
                blocked_at, block_kind, block_detail
             ) VALUES (?1, ?2, 0, 100, 'env-1', X'', X'', 100, 1, 0, 0, 'now', 1, 'now', 'blocked', 'detail')",
            params![epoch.to_string(), source_file.to_str().unwrap()],
        )
        .unwrap();

        temp_env::with_var("LONGHOUSE_HOME", Some(dir.path()), || {
            // Dry run
            cmd_shipping_discard(&epoch.to_string(), false).unwrap();
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM pending_source_envelope WHERE source_epoch = ?1",
                    [epoch.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);

            // Confirm
            cmd_shipping_discard(&epoch.to_string(), true).unwrap();
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM pending_source_envelope WHERE source_epoch = ?1",
                    [epoch.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 0);
            let pos: u64 = conn
                .query_row(
                    "SELECT last_position FROM source_epoch_lane_state WHERE source_epoch = ?1 AND lane = 'durable'",
                    [epoch.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                pos, 100,
                "discard must advance lane position so daemon does not re-read from 0"
            );

            // Inspect should succeed read-only without errors
            cmd_shipping_inspect(Some(&epoch.to_string()), false, true).unwrap();
        });
    }

    #[test]
    fn shipping_inspect_lists_frozen_and_healthy_sources_without_pending_envelopes() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("longhouse-shipper.db");
        let conn = crate::state::db::open_db(Some(&db_path)).unwrap();
        let frozen_epoch = uuid::Uuid::new_v4();
        let healthy_epoch = uuid::Uuid::new_v4();
        let hashed_epoch = uuid::Uuid::new_v4();
        let ended_epoch = uuid::Uuid::new_v4();
        let frozen_conversation = uuid::Uuid::new_v4().to_string();
        let healthy_conversation = uuid::Uuid::new_v4().to_string();
        let frozen_store = dir.path().join("frozen.store.db");
        let healthy_store = dir.path().join("healthy.store.db");
        std::fs::write(&frozen_store, b"newer source bytes").unwrap();
        std::fs::write(&healthy_store, b"healthy source bytes").unwrap();
        let frozen_updated = (chrono::Utc::now() - chrono::Duration::hours(5)).to_rfc3339();
        let healthy_updated = chrono::Utc::now().to_rfc3339();

        // Cursor sources carry a conversation in the opaque id and record the
        // provider's own identity beside it; the path is only reachable through
        // the session binding, which is what a source with no pending envelope
        // has to fall back on.
        for (epoch, conversation, store, updated, position, blob) in [
            (
                frozen_epoch,
                frozen_conversation.as_str(),
                &frozen_store,
                frozen_updated.as_str(),
                12_i64,
                "frozen-blob",
            ),
            (
                healthy_epoch,
                healthy_conversation.as_str(),
                &healthy_store,
                healthy_updated.as_str(),
                24_i64,
                "healthy-blob",
            ),
        ] {
            let epoch = epoch.to_string();
            let store_path = store.to_string_lossy().to_string();
            conn.execute(
                "INSERT INTO source_epoch_registry (
                    source_epoch, provider, opaque_source_id, file_incarnation,
                    start_reason, max_observed_len, bound_session_id,
                    provider_session_id, created_at, updated_at
                 ) VALUES (?1, 'cursor', ?2, 'fixture', 'initial', 100, ?3, ?4, ?5, ?5)",
                params![
                    epoch,
                    format!("cursor-store-v1:{conversation}"),
                    format!("session-{conversation}"),
                    conversation,
                    updated
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_binding (path, session_id, provider, updated_at, provider_session_id)
                 VALUES (?1, ?2, 'cursor', ?3, ?4)",
                params![store_path, format!("session-{conversation}"), updated, conversation],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO source_epoch_lane_state (
                    source_epoch, lane, last_position, updated_at
                 ) VALUES (?1, 'durable', ?2, ?3)",
                params![epoch, position, updated],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cursor_store_root_state (
                    conversation_uuid, root_blob_id, message_blob_ids_json, updated_at
                 ) VALUES (?1, ?2, '[\"message-1\"]', ?3)",
                params![conversation, blob, updated],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cursor_store_capture_cursor (
                    source_epoch, last_blob_id, updated_at
                 ) VALUES (?1, ?2, ?3)",
                params![epoch, blob, updated],
            )
            .unwrap();
        }

        // A file source keeps only a hash of its path, so with nothing pending
        // and no binding there is no path to report — and saying so is the
        // point, because the old output simply omitted the source.
        conn.execute(
            "INSERT INTO source_epoch_registry (
                source_epoch, provider, opaque_source_id, file_incarnation,
                start_reason, max_observed_len, created_at, updated_at
             ) VALUES (?1, 'claude', 'path-sha256:deadbeef', 'fixture', 'initial', 10, ?2, ?2)",
            params![hashed_epoch.to_string(), healthy_updated.as_str()],
        )
        .unwrap();

        // An epoch that has already ended is history. An unscoped listing is for
        // finding live sources, so it must not drown in every epoch the registry
        // has ever rotated through.
        conn.execute(
            "INSERT INTO source_epoch_registry (
                source_epoch, provider, opaque_source_id, file_incarnation,
                start_reason, max_observed_len, created_at, updated_at,
                ended_at, end_reason
             ) VALUES (?1, 'claude', 'path-sha256:feedface', 'fixture', 'initial', 10, ?2, ?2, ?2, 'replaced')",
            params![ended_epoch.to_string(), healthy_updated.as_str()],
        )
        .unwrap();

        assert!(
            load_shipping_sources(&conn, None, false)
                .unwrap()
                .is_empty(),
            "with nothing blocked or queued, the default view is empty"
        );
        let sources = load_shipping_sources(&conn, None, true).unwrap();
        assert_eq!(
            sources.len(),
            3,
            "ended epochs are not part of the live view"
        );
        let frozen = sources
            .iter()
            .find(|source| source["capture_position"] == "frozen-blob")
            .unwrap();
        let healthy = sources
            .iter()
            .find(|source| source["capture_position"] == "healthy-blob")
            .unwrap();
        assert!(frozen["pending"].is_null());
        assert_eq!(frozen["source_file_present"], true);
        assert_eq!(frozen["root_ordering"], "recorded");
        assert_eq!(
            frozen["source_path"].as_str(),
            Some(frozen_store.to_string_lossy().as_ref()),
            "a no-pending source resolves its path through the provider session binding"
        );
        assert!(
            frozen["capture_position_age_seconds"].as_u64().unwrap()
                > healthy["capture_position_age_seconds"].as_u64().unwrap()
        );
        assert!(
            frozen["shipping_position_age_seconds"].as_u64().unwrap()
                > healthy["shipping_position_age_seconds"].as_u64().unwrap()
        );

        let hashed = sources
            .iter()
            .find(|source| source["source_epoch"] == hashed_epoch.to_string())
            .unwrap();
        assert!(
            hashed["source_path"].is_null(),
            "a hashed opaque id is not a path and must not be reported as one"
        );
        assert_eq!(hashed["source_file_present"], false);

        // Naming an ended epoch explicitly still reaches it.
        let ended = load_shipping_sources(&conn, Some(&ended_epoch.to_string()), false).unwrap();
        assert_eq!(ended.len(), 1);
        assert!(ended[0]["ended_at"].is_string());
    }

    #[test]
    fn shipping_source_path_never_invents_a_path_from_a_hashed_identity() {
        // The fixture above cannot create a file named like a hash in the
        // process's own directory, which is exactly the case this guards.
        assert_eq!(
            shipping_source_path("claude", "path-sha256:deadbeef", None, None, None),
            None
        );
        assert_eq!(
            shipping_source_path("cursor", "cursor-store-v1:whatever", None, None, None),
            None,
            "a Cursor conversation with no configured store still reports no path"
        );
        assert_eq!(
            shipping_source_path("claude", "/tmp/real-source.jsonl", None, None, None),
            Some("/tmp/real-source.jsonl".to_string()),
            "an opaque id that is genuinely a path is still usable"
        );
        assert_eq!(
            shipping_source_path(
                "claude",
                "path-sha256:deadbeef",
                None,
                None,
                Some("/tmp/bound.jsonl")
            ),
            Some("/tmp/bound.jsonl".to_string()),
            "a session binding outranks the opaque id"
        );
    }

    #[test]
    fn native_action_ids_match_canonical_health_contract() {
        let contract: Value =
            serde_json::from_str(include_str!("../../schemas/health_action_ids.json")).unwrap();
        let mapping = contract["reason_to_action"].as_object().unwrap();
        let canonical_actions: BTreeSet<String> = mapping
            .values()
            .map(|action| action.as_str().unwrap().to_string())
            .collect();
        let native_actions: BTreeSet<String> = mapping
            .keys()
            .flat_map(|reason| native_desktop_suggested_action_ids(std::slice::from_ref(reason)))
            .collect();
        assert_eq!(
            native_actions, canonical_actions,
            "native action map must expose exactly the canonical action set"
        );
        for (reason, action) in mapping {
            assert_eq!(
                native_desktop_suggested_action_ids(std::slice::from_ref(reason)),
                vec![action.as_str().unwrap().to_string()],
                "native action mapping drifted for {reason}"
            );
        }
    }

    /// The canonical envelope both the Rust golden test and the Swift consumer
    /// fixture are built from. Synthetic on purpose: deterministic, and it keeps
    /// real machine paths, URLs, and session ids out of the repo.
    fn canonical_desktop_envelope() -> Value {
        let engine_payload = serde_json::json!({
            "version": "0.1.33",
            "daemon_pid": 4242,
            "last_updated": "2026-08-03T16:00:00Z",
            "storage_v2_outbox": {"pending_count": 0},
            "ship_attempts_10m": 0,
            "sessions": [{
                "session_id": "00000000-0000-4000-8000-000000000001",
                "provider": "claude",
                "control_path": "managed",
                "state": "attached",
                "timeline_title": "Review the panel",
                "first_user_message": "example",
                "title_state": "pending",
                "title_source": "prompt",
                "workspace": {"label": "longhouse"},
                "bridge": {
                    "status": "ready",
                    "pid": 4243,
                    "heartbeat_at": "2026-08-03T16:00:00Z",
                    "launch_mode": "tui",
                    "ui_attached": true,
                    "ui_presence": "foreground_tui",
                },
                "reason_codes": [],
            }],
        });
        let machine_state = serde_json::json!({
            "runtime_url": "https://example.longhouse.ai",
            "machine_name": "example-machine",
        });
        let health = native_health_from_parts(
            Path::new("/example/.longhouse/agent/engine-status.json"),
            true,
            Some(0),
            Some(engine_payload.clone()),
            None,
        );
        serde_json::to_value(native_desktop_health_from_parts(
            health,
            Some(engine_payload),
            Some(&machine_state),
            Some("/example/.longhouse/machine/device-token".to_string()),
            "2026-08-03T16:00:00Z".to_string(),
        ))
        .unwrap()
    }

    /// Golden check against the fixture the Swift consumer test decodes.
    ///
    /// Without this the fixture is hand-maintained and independent of what Rust
    /// actually emits, so the producer could drop a required field while the
    /// Swift test kept passing on a stale fixture — the same blind spot that let
    /// an undecodable replacement ship in the first place.
    #[test]
    fn desktop_envelope_matches_the_swift_consumer_fixture() {
        let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("desktop/LonghouseMenuBarHarness/Tests/LonghouseMenuBarCoreTests/Fixtures/native-desktop-health.json");
        let fixture: Value =
            serde_json::from_str(&std::fs::read_to_string(&fixture_path).unwrap()).unwrap();

        let emitted = canonical_desktop_envelope();

        // Set LONGHOUSE_UPDATE_FIXTURES=1 to rewrite the fixture after an
        // intentional envelope change.
        if std::env::var("LONGHOUSE_UPDATE_FIXTURES").as_deref() == Ok("1") {
            std::fs::write(
                &fixture_path,
                format!("{}\n", serde_json::to_string_pretty(&emitted).unwrap()),
            )
            .unwrap();
        }

        // Compare the whole recursive shape, not a handful of key names. Key
        // presence alone would let a type change through -- and a type change is
        // exactly what breaks Swift decoding, which is the failure this test
        // exists to catch.
        fn shape(value: &Value) -> Value {
            match value {
                Value::Object(map) => Value::Object(
                    map.iter()
                        .map(|(key, child)| (key.clone(), shape(child)))
                        .collect(),
                ),
                // Compare the element shape, not the element count, so a fixture
                // with one session still pins the row structure.
                Value::Array(items) => Value::Array(
                    items
                        .first()
                        .map(|item| vec![shape(item)])
                        .unwrap_or_default(),
                ),
                Value::String(_) => Value::String("string".into()),
                Value::Number(number) => {
                    Value::String(if number.is_f64() { "number" } else { "integer" }.into())
                }
                Value::Bool(_) => Value::String("bool".into()),
                Value::Null => Value::String("null".into()),
            }
        }

        assert_eq!(
            shape(&fixture),
            shape(&emitted),
            "native envelope no longer matches the Swift consumer fixture.\n\
             Regenerate it with:\n  \
             cargo run --bin longhouse -- local-health --json > {}",
            fixture_path.display()
        );
        // The false-negative the Desktop contract forbids must stay absent.
        assert!(fixture["managed_summary"]
            .get("orphan_bridge_count")
            .is_none());
    }

    #[test]
    fn desktop_envelope_omits_realtime_when_the_token_is_missing() {
        let machine_state = serde_json::json!({
            "runtime_url": "https://example.longhouse.ai",
            "machine_name": "cinder",
        });
        let health = native_health_from_parts(
            Path::new("/tmp/engine-status.json"),
            false,
            None,
            None,
            None,
        );

        let envelope = native_desktop_health_from_parts(
            health,
            None,
            Some(&machine_state),
            None,
            "2026-08-03T16:00:00Z".to_string(),
        );
        let value = serde_json::to_value(&envelope).unwrap();

        // Advertising a stream the app cannot authenticate would fail on every
        // attempt; absent is the honest answer.
        assert!(value.get("realtime").is_none());
        // No session evidence was readable, so the field is absent rather than
        // an empty array. An empty array asserts "the engine reported no
        // sessions", which is a different and unearned claim.
        assert!(value.get("managed_sessions").is_none());
        assert!(value["managed_summary"].get("attached_count").is_none());
        // And never a zero orphan-bridge count from a producer that does not
        // scan for orphaned bridges.
        assert!(value["managed_summary"]
            .get("orphan_bridge_count")
            .is_none());
    }

    #[test]
    fn desktop_envelope_carries_the_lan_opt_in_only_when_it_is_set() {
        let realtime_for = |opt_in: Option<bool>| {
            let mut machine_state = serde_json::json!({
                "runtime_url": "http://192.168.1.20:8080",
                "machine_name": "cinder",
            });
            if let Some(value) = opt_in {
                machine_state["allow_insecure_http"] = serde_json::json!(value);
            }
            let health = native_health_from_parts(
                Path::new("/tmp/engine-status.json"),
                false,
                None,
                None,
                None,
            );
            let envelope = native_desktop_health_from_parts(
                health,
                None,
                Some(&machine_state),
                Some("/example/.longhouse/machine/device-token".to_string()),
                "2026-08-03T16:00:00Z".to_string(),
            );
            serde_json::to_value(&envelope).unwrap()["realtime"].clone()
        };

        // The Desktop app applies the same plaintext-http rule the engine does,
        // so it is told about the opt-in; everyone else sees no new field.
        assert_eq!(realtime_for(Some(true))["allow_insecure_http"], true);
        assert!(realtime_for(Some(false))
            .get("allow_insecure_http")
            .is_none());
        assert!(realtime_for(None).get("allow_insecure_http").is_none());
    }

    #[test]
    fn status_projection_keeps_core_fields() {
        let contract = embedded_contract().unwrap();
        let status = status_from_contract(&contract);
        let value = serde_json::to_value(status).unwrap();
        assert_eq!(value["schema_version"].as_u64(), Some(2));
        assert_eq!(value["native_owner"]["status"].as_str(), Some("available"));
        assert!(value["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|command| command["id"] == "codex-managed"
                && command["native_target_command"] == "longhouse codex"));
    }

    #[test]
    fn contract_rejects_wrong_schema_version() {
        let err = contract_from_str(
            r#"{
                "schema_version": 1,
                "native_owner": {"binary": "longhouse", "namespace": "device", "status": "available"},
                "commands": []
            }"#,
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("schema_version must be 2"));
    }

    fn local_health_with_runtime_event_outbox(
        runtime_event_outbox: Option<Value>,
    ) -> NativeLocalHealth {
        let now = chrono::Utc::now().to_rfc3339();
        let mut payload = json!({
            "storage_v2_outbox": {"pending_count": 0},
            "ship_attempts_10m": 0,
            "is_offline": false,
            "local_projection": {
                "generated_at": now.clone(),
                "engine_pulse_at": now.clone(),
                "last_reconciled_at": now,
                "reconciliation": {"state": "idle"}
            }
        });
        if let Some(runtime_event_outbox) = runtime_event_outbox {
            payload["runtime_event_outbox"] = runtime_event_outbox;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        native_health_from_parts(&path, true, Some(1), Some(payload), None)
    }

    #[test]
    fn local_health_warns_on_stale_runtime_event_outbox_age() {
        let observed_at = chrono::Utc::now();
        let oldest_pending_at =
            observed_at - chrono::Duration::seconds(RUNTIME_EVENT_OUTBOX_STALE_SECONDS as i64 + 1);
        let health = local_health_with_runtime_event_outbox(Some(json!({
            "pending_count": 4,
            "pending_count_is_lower_bound": true,
            "inspected_count": 4,
            "saturated": true,
            "oldest_pending_at": oldest_pending_at.to_rfc3339(),
            "observed_at": observed_at.to_rfc3339()
        })));

        assert_eq!(health.health_state, "degraded");
        assert_eq!(health.runtime_event_outbox.status, "backlogged");
        assert!(health
            .runtime_event_outbox
            .age_seconds
            .is_some_and(|age| age >= RUNTIME_EVENT_OUTBOX_STALE_SECONDS));
        assert!(health
            .reasons
            .contains(&"runtime_events_backlogged".to_string()));
        assert_eq!(
            health.headline,
            "Runtime events are waiting to reach the Runtime Host"
        );
        assert!(native_desktop_suggested_action_ids(&health.reasons)
            .contains(&"inspect_runtime_event_outbox".to_string()));
        assert!(
            native_desktop_action_text("inspect_runtime_event_outbox", &health.reasons)
                .contains("do not remove queued event files")
        );
    }

    #[test]
    fn local_health_keeps_fresh_runtime_event_outbox_pending_but_not_backlogged() {
        let observed_at = chrono::Utc::now();
        let oldest_pending_at = observed_at - chrono::Duration::seconds(10);
        let health = local_health_with_runtime_event_outbox(Some(json!({
            "pending_count": 1,
            "pending_count_is_lower_bound": false,
            "inspected_count": 1,
            "saturated": false,
            "oldest_pending_at": oldest_pending_at.to_rfc3339(),
            "observed_at": observed_at.to_rfc3339()
        })));

        assert_eq!(health.health_state, "healthy");
        assert_eq!(health.runtime_event_outbox.status, "pending");
        assert!(health
            .runtime_event_outbox
            .age_seconds
            .is_some_and(|age| age < RUNTIME_EVENT_OUTBOX_STALE_SECONDS));
        assert!(!health
            .reasons
            .contains(&"runtime_events_backlogged".to_string()));
    }

    #[test]
    fn local_health_reads_missing_runtime_event_outbox_as_unknown() {
        let health = local_health_with_runtime_event_outbox(None);

        assert_eq!(health.health_state, "healthy");
        assert_eq!(health.runtime_event_outbox.status, "unknown");
        assert_eq!(health.runtime_event_outbox.pending_count, None);
        assert_eq!(health.runtime_event_outbox.age_seconds, None);
        assert!(!health
            .reasons
            .contains(&"runtime_events_backlogged".to_string()));
    }

    /// Zero is clear only from a pass that saw everything; a file the pass
    /// could not count still decides a backlog by how long it has waited.
    #[test]
    fn runtime_event_outbox_zero_is_clear_only_when_complete() {
        let observed_at = chrono::Utc::now();
        let status = |lower_bound: bool, oldest: Option<chrono::DateTime<chrono::Utc>>| {
            native_runtime_event_outbox_status(Some(&json!({
                "pending_count": 0,
                "pending_count_is_lower_bound": lower_bound,
                "saturated": false,
                "oldest_pending_at": oldest.map(|at| at.to_rfc3339()),
                "observed_at": observed_at.to_rfc3339()
            })))
            .status
        };

        assert_eq!(status(false, None), "clear");
        assert_eq!(status(true, None), "unknown");
        let waited =
            observed_at - chrono::Duration::seconds(RUNTIME_EVENT_OUTBOX_STALE_SECONDS as i64 + 1);
        assert_eq!(status(true, Some(waited)), "backlogged");
        let saturated_zero = native_runtime_event_outbox_status(Some(&json!({
            "pending_count": 0,
            "pending_count_is_lower_bound": false,
            "saturated": true,
            "observed_at": observed_at.to_rfc3339()
        })));
        assert_eq!(saturated_zero.status, "unknown");
        let no_count = native_runtime_event_outbox_status(Some(&json!({
            "observed_at": observed_at.to_rfc3339()
        })));
        assert_eq!(no_count.status, "unknown");
    }

    #[test]
    fn native_local_health_reports_fresh_status_file() {
        let now = chrono::Utc::now().to_rfc3339();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let health = native_health_from_parts(
            &path,
            true,
            Some(2),
            Some(json!({
                "last_updated": "2026-06-29T00:00:00Z",
                "daemon_pid": 1234,
                "storage_v2_outbox": {"pending_count": 0},
                "ship_attempts_10m": 0,
                "is_offline": false,
                "managed_sessions": [{"session_id": "s1"}],
                "control_channel": {"status": "connected"},
                "build": {"commit_short": "abc123"},
                "local_projection": {
                    "generated_at": now.clone(),
                    "engine_pulse_at": now.clone(),
                    "last_reconciled_at": now,
                    "reconciliation": {"state": "idle"}
                }
            })),
            None,
        );

        assert_eq!(health.schema_version, 1);
        assert_eq!(health.collection_tier, "native");
        assert_eq!(health.health_state, "healthy");
        assert_eq!(health.transport.status, "healthy");
        assert!(health.engine_status.fresh);
        assert_eq!(health.managed_sessions.count, 1);
        assert_eq!(
            health
                .control_channel
                .unwrap()
                .get("status")
                .and_then(Value::as_str),
            Some("connected")
        );
    }

    #[test]
    fn native_local_health_reports_blocked_storage_sources() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let health = native_health_from_parts(
            &path,
            true,
            Some(2),
            Some(json!({
                "last_updated": "2026-06-29T00:00:00Z",
                "daemon_pid": 1234,
                "storage_v2_outbox": {
                    "blocked_source_count": 2,
                    "reconciling_blocked_source_count": 2,
                    "unresolved_blocked_source_count": 0,
                    "latest_block_kind": "source_epoch_conflict"
                }
            })),
            None,
        );

        assert_eq!(health.health_state, "degraded");
        assert!(health
            .reasons
            .contains(&"storage_v2_sources_blocked".to_string()));
    }

    #[test]
    fn native_local_health_reports_unreadable_storage_outbox() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let health = native_health_from_parts(
            &path,
            true,
            Some(2),
            Some(json!({
                "storage_v2_outbox": {"error": "database locked"},
                "ship_attempts_10m": 0
            })),
            None,
        );

        assert_eq!(health.health_state, "broken");
        assert!(health
            .reasons
            .contains(&"storage_v2_outbox_unreadable".to_string()));
        assert!(native_desktop_suggested_action_ids(&health.reasons)
            .contains(&"inspect_storage_outbox".to_string()));
    }

    #[test]
    fn native_local_health_prioritizes_broken_outbox_headline_over_exhausted_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let retry_dir = path
            .parent()
            .unwrap()
            .join("managed-local")
            .join("registration-retries");
        std::fs::create_dir_all(&retry_dir).unwrap();
        std::fs::write(
            retry_dir.join("exhausted.json"),
            r#"{"recovery_exhausted":true}"#,
        )
        .unwrap();
        let health = native_health_from_parts(
            &path,
            true,
            Some(2),
            Some(json!({
                "storage_v2_outbox": {"error": "database locked"},
                // The receipt only counts while the machine can still see the
                // session it names; otherwise it describes a finished launch.
                "managed_sessions": [{"session_id": "exhausted"}]
            })),
            None,
        );

        assert_eq!(health.health_state, "broken");
        assert_eq!(health.headline, "Source upload state unavailable");
        assert!(health
            .reasons
            .contains(&"managed_launch_recovery_exhausted".to_string()));
    }

    #[test]
    fn native_local_health_does_not_treat_malformed_storage_count_as_zero() {
        let now = chrono::Utc::now().to_rfc3339();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let health = native_health_from_parts(
            &path,
            true,
            Some(2),
            Some(json!({
                "storage_v2_outbox": {
                    "blocked_source_count": 2.0,
                    "unresolved_blocked_source_count": 0
                },
                "ship_attempts_10m": 0,
                "local_projection": {
                    "generated_at": now.clone(),
                    "engine_pulse_at": now.clone(),
                    "last_reconciled_at": now,
                    "reconciliation": {"state": "idle"}
                }
            })),
            None,
        );

        assert_eq!(health.health_state, "degraded");
        assert_eq!(
            health.reasons,
            vec!["storage_v2_sources_proof_unknown".to_string()]
        );
        assert_eq!(
            native_desktop_suggested_actions(
                Some(&json!({
                    "storage_v2_outbox": {
                        "blocked_source_count": 2.0,
                        "unresolved_blocked_source_count": 0
                    }
                })),
                &health.reasons
            ),
            vec!["Update Longhouse and inspect the retained source evidence.".to_string()]
        );
    }

    #[test]
    fn native_local_health_reports_explicit_archive_pause_without_backlog() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let health = native_health_from_parts(
            &path,
            true,
            Some(2),
            Some(json!({
                "archive_backlog": {
                    "state": "complete",
                    "mode": "paused",
                    "pending_ranges": 0,
                    "pending_bytes": 0
                },
                "ship_attempts_10m": 0
            })),
            None,
        );

        assert_eq!(health.health_state, "degraded");
        assert!(health
            .reasons
            .contains(&"archive_repair_paused".to_string()));
        assert!(native_desktop_suggested_action_ids(&health.reasons)
            .contains(&"inspect_archive".to_string()));
    }

    #[test]
    fn native_local_health_reports_a_recent_skipped_transcript_record_only_while_recent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let health_at = |skipped_at: chrono::DateTime<chrono::Utc>| {
            native_health_from_parts(
                &path,
                true,
                Some(2),
                Some(json!({
                    "storage_v2_outbox": {
                        "pending_count": 0,
                        "blocked_source_count": 0,
                        "reconciling_blocked_source_count": 0,
                        "unresolved_blocked_source_count": 0,
                        "skipped_record_count": 1,
                        "skipped_record_bytes": 40 * 1024 * 1024,
                        "latest_skipped_record_at": skipped_at.to_rfc3339(),
                        "latest_skipped_record_path": "/tmp/transcript.jsonl"
                    },
                    "ship_attempts_10m": 0
                })),
                None,
            )
        };

        let recent = health_at(chrono::Utc::now() - chrono::Duration::hours(1));
        assert_eq!(recent.health_state, "degraded");
        assert!(recent
            .reasons
            .contains(&"transcript_records_skipped".to_string()));
        assert_eq!(
            native_desktop_suggested_action_ids(&["transcript_records_skipped".to_string()]),
            vec!["inspect_shipping".to_string()]
        );
        let text = native_desktop_action_text("inspect_shipping", &recent.reasons);
        assert!(text.contains("too large to sync was skipped"), "{text}");
        assert!(!text.contains('\u{2014}'));

        let old = health_at(chrono::Utc::now() - chrono::Duration::days(8));
        assert!(!old
            .reasons
            .contains(&"transcript_records_skipped".to_string()));
    }

    #[test]
    fn native_local_health_reports_archive_dead_letters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let health = native_health_from_parts(
            &path,
            true,
            Some(2),
            Some(json!({
                "archive_backlog": {
                    "state": "dead_lettered",
                    "mode": "trickle",
                    "dead_ranges": 2,
                    "dead_bytes": 4096
                },
                "ship_attempts_10m": 0
            })),
            None,
        );

        assert_eq!(health.health_state, "degraded");
        assert!(health
            .reasons
            .contains(&"archive_dead_lettered".to_string()));
        assert!(native_desktop_suggested_action_ids(&health.reasons)
            .contains(&"inspect_archive".to_string()));
    }

    #[test]
    fn native_local_health_reports_unresolved_storage_sources_as_broken() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let health = native_health_from_parts(
            &path,
            true,
            Some(2),
            Some(json!({
                "storage_v2_outbox": {
                    "blocked_source_count": 1,
                    "unresolved_blocked_source_count": 1,
                    "latest_block_kind": "source_epoch_conflict_unresolved"
                }
            })),
            None,
        );

        assert_eq!(health.health_state, "broken");
        assert!(!health
            .reasons
            .contains(&"storage_v2_sources_blocked".to_string()));
        assert!(health
            .reasons
            .contains(&"storage_v2_sources_unresolved".to_string()));
        assert_eq!(
            health.headline,
            "Longhouse has unresolved durable source evidence"
        );
    }

    #[test]
    fn native_local_health_does_not_infer_legacy_source_proof() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let health = native_health_from_parts(
            &path,
            true,
            Some(2),
            Some(json!({
                "storage_v2_outbox": {
                    "blocked_source_count": 2,
                    "latest_block_kind": "source_epoch_conflict"
                }
            })),
            None,
        );

        assert_eq!(health.health_state, "degraded");
        assert!(health
            .reasons
            .contains(&"storage_v2_sources_proof_unknown".to_string()));
        assert!(health
            .reasons
            .contains(&"storage_v2_sources_blocked".to_string()));
        assert!(!health
            .reasons
            .contains(&"storage_v2_sources_unresolved".to_string()));
    }

    #[test]
    fn a_changed_device_identity_names_the_refusal_and_carries_its_fix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let message = crate::state::shipping_identity::ShippingIdentityChanged {
            recorded_tenant: "t".to_string(),
            recorded_machine: "cube-bench".to_string(),
            tenant: "t".to_string(),
            machine: "cube-ws".to_string(),
        }
        .to_string();
        let health = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({
                "daemon_pid": 4242,
                "last_updated": "2026-11-29T19:00:00Z",
                "startup_refused": true,
                "startup_refusal_kind": "machine_identity_changed",
                "startup_refusal": message,
            })),
            None,
        );

        assert_eq!(health.health_state, "broken");
        assert_eq!(
            health.headline,
            "This machine's upload history belongs to a different device"
        );
        assert!(health
            .reasons
            .contains(&"machine_identity_changed".to_string()));
        let error = health.engine_status.error.as_deref().unwrap();
        assert!(error.contains("\"cube-bench\""), "{error}");
        assert!(
            error.contains("longhouse uninstall --local-only --purge"),
            "{error}"
        );
    }

    #[test]
    fn identity_refusal_is_a_typed_reason_with_the_adoption_fix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let message = "Runtime Host storage identity does not match this Machine Agent: this machine is configured as \"Manageds-VM.local\", but its device token belongs to \"stranger-vm\".";
        let health = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({
                "daemon_pid": 4242,
                "last_updated": "2026-09-27T19:00:00Z",
                "startup_refused": true,
                "startup_refusal_kind": "machine_identity_mismatch",
                "startup_refusal": message,
            })),
            None,
        );

        assert_eq!(health.health_state, "broken");
        assert_eq!(
            health.headline,
            "This machine's name does not match its device token"
        );
        assert!(health
            .reasons
            .contains(&"machine_identity_mismatch".to_string()));
        assert_eq!(health.engine_status.error.as_deref(), Some(message));
        assert_eq!(health.engine_status.daemon_pid, Some(json!(4242)));
        let action_ids = native_desktop_suggested_action_ids(&health.reasons);
        assert_eq!(
            action_ids.first().map(String::as_str),
            Some("adopt_device_identity"),
            "{:?}",
            health.reasons
        );
        let text = native_desktop_action_text("adopt_device_identity", &health.reasons);
        assert!(
            text.contains("longhouse auth && longhouse machine repair --repair-service"),
            "{text}"
        );
    }

    #[test]
    fn native_local_health_reports_missing_status_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let health = native_health_from_parts(&path, false, None, None, None);

        assert_eq!(health.health_state, "broken");
        assert!(!health.engine_status.exists);
        assert!(health
            .reasons
            .contains(&"engine_status_missing".to_string()));
    }

    fn write_machine_setup(root: &Path, state: Option<Value>, token: Option<&str>) {
        let machine = root.join("machine");
        fs::create_dir_all(&machine).unwrap();
        if let Some(state) = state {
            fs::write(machine.join("state.json"), state.to_string()).unwrap();
        }
        if let Some(token) = token {
            fs::write(machine.join("device-token"), token).unwrap();
        }
    }

    fn setup_for(root: &Path) -> NativeMachineSetupStatus {
        collect_native_machine_setup(
            &root.join("machine").join("state.json"),
            &root.join("machine").join("device-token"),
        )
    }

    #[test]
    fn never_configured_machine_is_setup_required_not_stale() {
        // The public installer leaves only the native pair and an install id.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let mut health = native_health_from_parts(&path, false, None, None, None);
        apply_native_machine_setup(&mut health, setup_for(dir.path()));

        assert_eq!(health.health_state, "setup_required");
        assert_eq!(health.reasons, vec!["machine_setup_required".to_string()]);
        assert_eq!(
            health.headline,
            "Sign in to connect this machine to Longhouse"
        );
        let setup = health.machine_setup.clone().unwrap();
        assert!(!setup.configured);
        assert!(!setup.machine_state_present);
        assert!(!setup.device_token_present);

        let desktop = serde_json::to_value(native_desktop_health_from_parts(
            health,
            None,
            None,
            None,
            "2026-09-27T00:00:00Z".to_string(),
        ))
        .unwrap();
        assert_eq!(desktop["health_state"], "setup_required");
        assert_eq!(desktop["severity"], "yellow");
        assert_eq!(desktop["suggested_action_ids"], json!(["sign_in"]));
        assert_eq!(desktop["machine_setup"]["configured"], false);
        assert!(desktop["suggested_actions"][0]
            .as_str()
            .unwrap()
            .contains("longhouse auth --url"));
    }

    #[test]
    fn cleared_credentials_do_not_hide_retained_data_faults_behind_sign_in() {
        // `longhouse auth --clear` nulls runtime_url and removes the token. The
        // engine that ran before left stale evidence and blocked sources.
        let dir = tempfile::tempdir().unwrap();
        write_machine_setup(
            dir.path(),
            Some(json!({"schema_version": 1, "runtime_url": null, "machine_name": "mac"})),
            None,
        );
        let path = dir.path().join("agent").join("engine-status.json");
        let mut health = native_health_from_parts(
            &path,
            true,
            Some(ENGINE_STALE_SECONDS + 1),
            Some(
                json!({"storage_v2_outbox": {"blocked_source_count": 2, "unresolved_blocked_source_count": 0}}),
            ),
            None,
        );
        apply_native_machine_setup(&mut health, setup_for(dir.path()));

        // The blocked sources keep the machine's own classification; signing
        // in is offered alongside them, not instead of them.
        assert_eq!(health.health_state, "degraded");
        assert_ne!(
            health.headline,
            "Sign in to connect this machine to Longhouse"
        );
        assert_eq!(health.reasons[0], "machine_setup_required");
        assert!(health
            .reasons
            .contains(&"storage_v2_sources_blocked".to_string()));
        assert!(!health.reasons.contains(&"engine_status_stale".to_string()));
        let actions = native_desktop_suggested_action_ids(&health.reasons);
        assert!(actions.contains(&"sign_in".to_string()), "{actions:?}");
        assert!(
            actions.contains(&"inspect_storage_source".to_string()),
            "{actions:?}"
        );

        // With only consequences of the missing setup left, sign-in is the
        // whole fix.
        let mut clean = native_health_from_parts(
            &path,
            true,
            Some(ENGINE_STALE_SECONDS + 1),
            Some(json!({})),
            None,
        );
        apply_native_machine_setup(&mut clean, setup_for(dir.path()));
        assert_eq!(clean.health_state, "setup_required");
    }

    #[test]
    fn configured_machine_with_stale_engine_keeps_stale_classification() {
        let dir = tempfile::tempdir().unwrap();
        write_machine_setup(
            dir.path(),
            Some(json!({"runtime_url": "https://me.longhouse.ai", "machine_name": "mac"})),
            Some("zdt_example"),
        );
        let path = dir.path().join("agent").join("engine-status.json");
        let mut health = native_health_from_parts(
            &path,
            true,
            Some(ENGINE_STALE_SECONDS + 1),
            Some(json!({})),
            None,
        );
        apply_native_machine_setup(&mut health, setup_for(dir.path()));

        assert_eq!(health.health_state, "degraded");
        assert!(health.reasons.contains(&"engine_status_stale".to_string()));
        assert!(!health
            .reasons
            .contains(&"machine_setup_required".to_string()));
        assert!(health.machine_setup.unwrap().configured);
    }

    #[test]
    fn configured_machine_with_missing_engine_status_stays_broken() {
        let dir = tempfile::tempdir().unwrap();
        write_machine_setup(
            dir.path(),
            Some(json!({"runtime_url": "https://me.longhouse.ai", "machine_name": "mac"})),
            Some("zdt_example"),
        );
        let path = dir.path().join("agent").join("engine-status.json");
        let mut health = native_health_from_parts(&path, false, None, None, None);
        apply_native_machine_setup(&mut health, setup_for(dir.path()));

        assert_eq!(health.health_state, "broken");
        assert!(health
            .reasons
            .contains(&"engine_status_missing".to_string()));
    }

    #[test]
    fn unreadable_machine_state_is_a_fault_not_a_first_run() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        fs::create_dir_all(&machine).unwrap();
        fs::write(machine.join("state.json"), "{not json").unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let mut health = native_health_from_parts(&path, false, None, None, None);
        apply_native_machine_setup(&mut health, setup_for(dir.path()));

        assert_eq!(health.health_state, "broken");
        assert!(!health
            .reasons
            .contains(&"machine_setup_required".to_string()));
        assert!(health.machine_setup.unwrap().error.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_device_token_is_a_fault_not_a_first_run() {
        let dir = tempfile::tempdir().unwrap();
        write_machine_setup(
            dir.path(),
            Some(json!({"runtime_url": "https://me.longhouse.ai", "machine_name": "mac"})),
            None,
        );
        // A directory where the token file belongs cannot be read as a file.
        fs::create_dir_all(dir.path().join("machine").join("device-token")).unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let mut health = native_health_from_parts(&path, false, None, None, None);
        apply_native_machine_setup(&mut health, setup_for(dir.path()));

        assert_eq!(health.health_state, "broken");
        assert!(!health
            .reasons
            .contains(&"machine_setup_required".to_string()));
        assert!(health.machine_setup.unwrap().error.is_some());
    }

    #[test]
    fn native_local_health_reports_stale_status_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let health = native_health_from_parts(
            &path,
            true,
            Some(ENGINE_STALE_SECONDS + 1),
            Some(json!({})),
            None,
        );

        assert_eq!(health.health_state, "degraded");
        assert!(!health.engine_status.fresh);
        assert!(health.reasons.contains(&"engine_status_stale".to_string()));
    }

    #[test]
    fn native_local_health_expires_cached_evidence_despite_live_pulse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let now = chrono::Utc::now();
        let health = native_health_from_parts(
            &path,
            true,
            Some(0),
            Some(json!({
                "ship_attempts_10m": 0,
                "is_offline": false,
                "local_projection": {
                    "generated_at": (now - chrono::Duration::seconds(65)).to_rfc3339(),
                    "engine_pulse_at": now.to_rfc3339(),
                    "reconciliation": {"state": "reconciling", "reason": "local_status"}
                }
            })),
            None,
        );
        assert_ne!(health.health_state, "healthy");
        assert!(health
            .reasons
            .contains(&"engine_projection_stale".to_string()));
        assert_eq!(health.transport.status, "unknown");
        let desktop = native_desktop_health_from_parts(
            health.clone(),
            None,
            None,
            None,
            chrono::Utc::now().to_rfc3339(),
        );
        assert!(desktop
            .suggested_action_ids
            .contains(&"repair_machine".to_string()));
        assert!(engine_health_needs_repair(&health));
    }

    #[test]
    fn native_transport_only_expires_receipt_progress_when_work_is_pending() {
        let observed_at = chrono::Utc::now().to_rfc3339();
        let mut payload = json!({
            "ship_attempts_10m": 0,
            "is_offline": false,
            "storage_v2_outbox": {"pending_count": 1},
            "shipping_progress": {
                "pending_work": true,
                "stalled": false,
                "seconds_without_progress": 61,
                "observed_at": observed_at
            }
        });
        assert_eq!(
            native_transport_status(payload.as_object()).status_reason,
            "ship_stalled"
        );
        payload["storage_v2_outbox"]["pending_count"] = json!(0);
        payload["shipping_progress"]["pending_work"] = json!(false);
        assert_eq!(
            native_transport_status(payload.as_object()).status,
            "healthy"
        );
    }

    #[test]
    fn native_transport_prioritizes_current_stall_over_cached_counts_and_retry_bursts() {
        let mut payload = json!({
            "ship_attempts_10m": 0,
            "storage_v2_outbox": {"pending_count": 0},
            "shipping_progress": {
                "pending_work": true,
                "stalled": true,
                "seconds_without_progress": 56,
                "observed_at": chrono::Utc::now().to_rfc3339()
            }
        });
        assert_eq!(
            native_transport_status(payload.as_object()).status_reason,
            "ship_stalled"
        );

        payload["ship_attempts_10m"] = json!(4);
        payload["ship_retryable_client_errors_10m"] = json!(4);
        payload["last_ship_result"] = json!("retryable_client_error");
        assert_eq!(
            native_transport_status(payload.as_object()).status_reason,
            "ship_stalled"
        );

        payload["shipping_progress"]["observed_at"] =
            json!((chrono::Utc::now() - chrono::Duration::minutes(2)).to_rfc3339());
        assert_eq!(
            native_transport_status(payload.as_object()).status_reason,
            "transport_unavailable"
        );
    }

    #[test]
    fn native_transport_missing_progress_checks_every_pending_lane() {
        let payload = json!({
            "ship_attempts_10m": 0,
            "storage_v2_outbox": {"pending_count": 1},
            "archive_backlog": {"pending_ranges": 0, "pending_bytes": 0},
            "ship_scheduler": {
                "ready_live": 0,
                "in_flight_live": 0,
                "ready_retry": 0,
                "ready_scan": 0,
                "in_flight_retry": 0,
                "in_flight_scan": 0,
                "ready_backlog": 0,
                "in_flight_backlog": 0
            }
        });

        assert_eq!(
            native_payload_has_pending_work(payload.as_object().unwrap()),
            Some(true)
        );
        assert_eq!(
            native_transport_status(payload.as_object()).status_reason,
            "transport_unavailable"
        );

        let archive_payload = json!({
            "ship_attempts_10m": 0,
            "storage_v2_outbox": {"pending_count": 0},
            "archive_backlog": {"pending_ranges": 2, "pending_bytes": 128}
        });
        assert_eq!(
            native_payload_has_pending_work(archive_payload.as_object().unwrap()),
            Some(true)
        );
    }

    #[test]
    fn native_repair_does_not_settle_recovered_with_stalled_core_work() {
        let dir = tempfile::tempdir().unwrap();
        let status_path = dir.path().join("agent").join("engine-status.json");
        let now = chrono::Utc::now().to_rfc3339();
        let before = native_health_from_parts(
            &status_path,
            true,
            Some(0),
            Some(json!({
                "last_updated": "before",
                "daemon_pid": 1,
                "ship_attempts_10m": 0,
                "shipping_progress": {
                    "pending_work": true,
                    "stalled": true,
                    "seconds_without_progress": 61,
                    "observed_at": now
                }
            })),
            None,
        );
        let after = native_health_from_parts(
            &status_path,
            true,
            Some(0),
            Some(json!({
                "last_updated": "after",
                "daemon_pid": 2,
                "ship_attempts_10m": 0,
                "storage_v2_outbox": {"pending_count": 1},
                "shipping_progress": {
                    "pending_work": true,
                    "stalled": true,
                    "seconds_without_progress": 61,
                    "observed_at": chrono::Utc::now().to_rfc3339()
                }
            })),
            None,
        );
        let mut execution = native_repair_execution_result(
            false,
            "completed",
            "restart observed",
            Vec::new(),
            NativeMachineStateStatus {
                path: dir.path().display().to_string(),
                exists: true,
                readable: true,
                configured: true,
                runtime_url_present: true,
                machine_name_present: true,
                error: None,
            },
            None,
            before,
            None,
            Vec::<&'static str>::new(),
        );

        settle_native_repair(&mut execution, std::time::Instant::now(), || after.clone());

        assert_eq!(execution.state, "recovery_pending");
    }

    #[test]
    fn native_repair_settles_on_a_refused_start_and_names_its_fix() {
        let dir = tempfile::tempdir().unwrap();
        let status_path = dir.path().join("agent").join("engine-status.json");
        let refusal = |pid: u32, at: &str| {
            native_health_from_parts(
                &status_path,
                true,
                Some(0),
                Some(json!({
                    "daemon_pid": pid,
                    "last_updated": at,
                    "startup_refused": true,
                    "startup_refusal_kind": "machine_identity_mismatch",
                    "startup_refusal": "configured as \"a\", token belongs to \"b\"",
                })),
                None,
            )
        };
        let before = refusal(1, "2026-09-27T19:00:00Z");
        let after = refusal(2, "2026-09-27T19:00:05Z");
        let mut execution = native_repair_execution_result(
            false,
            "completed",
            "restart observed",
            Vec::new(),
            NativeMachineStateStatus {
                path: dir.path().display().to_string(),
                exists: true,
                readable: true,
                configured: true,
                runtime_url_present: true,
                machine_name_present: true,
                error: None,
            },
            None,
            before,
            None,
            Vec::<&'static str>::new(),
        );
        // A deadline far away: only the refused restart's own sample may end it.
        let started = std::time::Instant::now();
        settle_native_repair(&mut execution, started + Duration::from_secs(60), || {
            after.clone()
        });

        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(execution.state, "recovery_pending");
        let note = execution.notes.last().unwrap();
        assert!(note.contains("machine_identity_mismatch"), "{note}");
        assert!(
            note.contains("longhouse auth && longhouse machine repair --repair-service"),
            "{note}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn native_service_manager_hang_has_bounded_completion() {
        let started = std::time::Instant::now();
        let result = run_bounded_service_command(
            "/bin/sh",
            &["-c".to_string(), "sleep 30".to_string()],
            Duration::from_millis(100),
        );
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn native_local_health_surfaces_failed_reconciliation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let now = chrono::Utc::now().to_rfc3339();
        let health = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({
                "local_projection": {
                    "generated_at": now.clone(),
                    "engine_pulse_at": now,
                    "reconciliation": {"state": "failed", "reason": "process_inventory"}
                }
            })),
            None,
        );

        assert_eq!(health.health_state, "degraded");
        assert!(health
            .reasons
            .contains(&"engine_reconciliation_failed".to_string()));
        assert!(health.engine_status.fresh);
    }

    #[test]
    fn native_local_health_keeps_optional_unmanaged_retry_independent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let now = chrono::Utc::now().to_rfc3339();
        let health = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({
                "storage_v2_outbox": {"pending_count": 0},
                "ship_attempts_10m": 0,
                "is_offline": false,
                "local_projection": {
                    "generated_at": now.clone(),
                    "engine_pulse_at": now.clone(),
                    "last_reconciled_at": now,
                    "reconciliation": {
                        "state": "reconciling",
                        "reason": "unmanaged_binding"
                    }
                }
            })),
            None,
        );

        assert_eq!(health.health_state, "healthy");
        assert!(health
            .reasons
            .iter()
            .all(|reason| !reason.starts_with("engine_reconciliation")));
        assert_eq!(health.transport.status_reason, "healthy");
    }

    #[test]
    fn native_reconciliation_failure_retry_and_completion_keep_discovery_truthful() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let now = chrono::Utc::now().to_rfc3339();
        let failure = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({
                "storage_v2_outbox": {"pending_count": 0},
                "ship_attempts_10m": 0,
                "is_offline": false,
                "local_projection": {
                    "generated_at": now.clone(),
                    "engine_pulse_at": now.clone(),
                    "last_reconciled_at": "",
                    "reconciliation": {
                        "state": "failed",
                        "reason": "process_inventory"
                    }
                }
            })),
            None,
        );
        assert_eq!(failure.health_state, "degraded");
        assert!(failure
            .reasons
            .contains(&"engine_reconciliation_failed".to_string()));
        assert_eq!(failure.transport.status_reason, "healthy");

        let retry = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({
                "storage_v2_outbox": {"pending_count": 0},
                "ship_attempts_10m": 0,
                "is_offline": false,
                "local_projection": {
                    "generated_at": now.clone(),
                    "engine_pulse_at": now.clone(),
                    "last_reconciled_at": "",
                    "reconciliation": {
                        "state": "reconciling",
                        "reason": "full_reconciliation",
                        "failure_reason": "process_inventory"
                    }
                }
            })),
            None,
        );
        assert_eq!(retry.health_state, "degraded");
        let retry_plan = native_repair_plan_from_parts(
            retry.clone(),
            NativeMachineStateStatus {
                path: dir.path().join("machine/state.json").display().to_string(),
                exists: true,
                readable: true,
                configured: true,
                runtime_url_present: true,
                machine_name_present: true,
                error: None,
            },
            None,
        );
        assert_eq!(retry_plan.recommendation, "inspect_logs");
        assert_eq!(
            native_desktop_suggested_action_ids(&retry.reasons),
            vec!["inspect_local_health"]
        );
        assert!(native_repair_blocking_reasons(&retry).contains(&"engine_reconciling".to_string()));

        let stale = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({
                "storage_v2_outbox": {"pending_count": 0},
                "ship_attempts_10m": 0,
                "is_offline": false,
                "local_projection": {
                    "generated_at": now.clone(),
                    "engine_pulse_at": now.clone(),
                    "last_reconciled_at":
                        (chrono::Utc::now() - chrono::Duration::seconds(RECONCILIATION_STALE_SECONDS as i64 + 1))
                            .to_rfc3339(),
                    "reconciliation": {"state": "idle"}
                }
            })),
            None,
        );
        assert_eq!(stale.health_state, "degraded");
        assert!(stale
            .reasons
            .contains(&"engine_reconciliation_stale".to_string()));

        assert!(retry
            .reasons
            .contains(&"engine_reconciliation_failed".to_string()));
        assert!(retry.reasons.contains(&"engine_reconciling".to_string()));
        assert_eq!(retry.transport.status_reason, "healthy");

        let complete = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({
                "storage_v2_outbox": {"pending_count": 0},
                "ship_attempts_10m": 0,
                "is_offline": false,
                "local_projection": {
                    "generated_at": now.clone(),
                    "engine_pulse_at": now.clone(),
                    "last_reconciled_at": now,
                    "reconciliation": {"state": "idle"}
                }
            })),
            None,
        );
        assert_eq!(complete.health_state, "healthy");
        assert!(complete.reasons.is_empty());
        assert_eq!(complete.transport.status_reason, "healthy");

        let refreshing = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({
                "storage_v2_outbox": {"pending_count": 0},
                "ship_attempts_10m": 0,
                "is_offline": false,
                "local_projection": {
                    "generated_at": chrono::Utc::now().to_rfc3339(),
                    "engine_pulse_at": chrono::Utc::now().to_rfc3339(),
                    "last_reconciled_at":
                        (chrono::Utc::now() - chrono::Duration::seconds(
                            crate::daemon::MANAGED_FULL_RECONCILIATION_INTERVAL_SECS as i64 + 1
                        )).to_rfc3339(),
                    "reconciliation": {"state": "reconciling", "reason": "full_reconciliation"}
                }
            })),
            None,
        );
        assert_eq!(refreshing.health_state, "healthy");
        assert!(refreshing.reasons.is_empty());

        let shipping_failure = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({
                "storage_v2_outbox": {"pending_count": 0},
                "ship_attempts_10m": 4,
                "ship_server_errors_10m": 3,
                "last_ship_result": "server_error",
                "is_offline": false,
                "local_projection": {
                    "generated_at": chrono::Utc::now().to_rfc3339(),
                    "engine_pulse_at": chrono::Utc::now().to_rfc3339(),
                    "last_reconciled_at": chrono::Utc::now().to_rfc3339(),
                    "reconciliation": {"state": "idle"}
                }
            })),
            None,
        );
        assert_eq!(shipping_failure.health_state, "degraded");
        assert_eq!(shipping_failure.transport.status_reason, "server_errors");
        assert!(shipping_failure
            .reasons
            .contains(&"server_errors".to_string()));
    }

    #[test]
    fn native_local_health_rejects_stale_projection_pulse_on_fresh_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let stale = (chrono::Utc::now() - chrono::Duration::seconds(180)).to_rfc3339();
        let health = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({
                "local_projection": {
                    "generated_at": stale.clone(),
                    "engine_pulse_at": stale,
                    "reconciliation": {"state": "idle"}
                }
            })),
            None,
        );

        assert_eq!(health.health_state, "degraded");
        assert!(!health.engine_status.fresh);
        assert!(health.reasons.contains(&"engine_status_stale".to_string()));
    }

    #[test]
    fn native_local_health_reports_unreadable_status_payload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let health = native_health_from_parts(
            &path,
            true,
            Some(1),
            None,
            Some("parsing engine status JSON: expected value".to_string()),
        );

        assert_eq!(health.health_state, "broken");
        assert_eq!(
            health.engine_status.error.as_deref(),
            Some("parsing engine status JSON: expected value")
        );
        assert!(health
            .reasons
            .contains(&"engine_status_unreadable".to_string()));
    }

    #[test]
    fn native_local_health_reports_transport_payload_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let now = chrono::Utc::now().to_rfc3339();
        let health = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({
                "ship_payload_rejections_1h": 1,
                "storage_v2_outbox": {"pending_count": 0},
                "is_offline": false,
                "local_projection": {
                    "generated_at": now.clone(),
                    "engine_pulse_at": now.clone(),
                    "last_reconciled_at": now,
                    "reconciliation": {"state": "idle"}
                }
            })),
            None,
        );

        assert_eq!(health.health_state, "broken");
        assert_eq!(health.transport.status, "broken");
        assert_eq!(health.transport.status_reason, "payload_rejected");
        assert!(health.reasons.contains(&"payload_rejected".to_string()));
    }

    #[test]
    fn native_local_health_reports_transport_error_burst() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let now = chrono::Utc::now().to_rfc3339();
        let health = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({
                "ship_attempts_10m": 4,
                "ship_server_errors_10m": 3,
                "last_ship_result": "server_error",
                "storage_v2_outbox": {"pending_count": 0},
                "is_offline": false,
                "local_projection": {
                    "generated_at": now.clone(),
                    "engine_pulse_at": now.clone(),
                    "last_reconciled_at": now,
                    "reconciliation": {"state": "idle"}
                }
            })),
            None,
        );

        assert_eq!(health.health_state, "degraded");
        assert_eq!(health.transport.status_reason, "server_errors");
        assert!(health.reasons.contains(&"server_errors".to_string()));
    }

    #[test]
    fn native_local_health_ignores_recovered_server_error_rate() {
        let now = chrono::Utc::now().to_rfc3339();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let health = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({
                "ship_attempts_10m": 674,
                "ship_server_errors_10m": 201,
                "last_ship_result": "ok",
                "storage_v2_outbox": {"pending_count": 0},
                "is_offline": false,
                "local_projection": {
                    "generated_at": now.clone(),
                    "engine_pulse_at": now.clone(),
                    "last_reconciled_at": now,
                    "reconciliation": {"state": "idle"}
                }
            })),
            None,
        );

        assert_eq!(health.health_state, "healthy");
        assert_eq!(health.transport.status_reason, "healthy");
        assert!(health.reasons.is_empty());
    }

    #[test]
    fn native_local_health_clamps_future_mtime_to_fresh() {
        let future = SystemTime::now() + std::time::Duration::from_secs(60);
        assert_eq!(age_seconds_since(future), 0);
    }

    #[test]
    fn native_local_health_reports_unknown_mtime_as_degraded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let health = native_health_from_parts(
            &path,
            true,
            None,
            Some(json!({
                "storage_v2_outbox": {"pending_count": 0},
                "is_offline": false
            })),
            None,
        );

        assert_eq!(health.health_state, "degraded");
        assert!(!health.engine_status.fresh);
        assert!(health
            .reasons
            .contains(&"engine_status_age_unknown".to_string()));
    }

    #[test]
    fn native_local_health_collects_malformed_status_file() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{not-json").unwrap();

        let health = collect_native_local_health(&path);

        assert_eq!(health.health_state, "broken");
        assert!(health
            .reasons
            .contains(&"engine_status_unreadable".to_string()));
        assert!(health
            .engine_status
            .error
            .as_deref()
            .unwrap()
            .contains("parsing engine status JSON"));
        assert_eq!(health.transport.status, "unknown");
        assert_eq!(health.transport.status_reason, "transport_unavailable");
    }

    #[test]
    fn native_local_health_collects_state_root_status_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = engine_status_path(Some(dir.path())).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        std::fs::write(
            &path,
            serde_json::to_string(&json!({
                "last_updated": "2026-06-29T00:00:00Z",
                "storage_v2_outbox": {"pending_count": 0},
                "is_offline": false,
                "local_projection": {
                    "generated_at": now.clone(),
                    "engine_pulse_at": now.clone(),
                    "last_reconciled_at": now,
                    "reconciliation": {"state": "idle"}
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let health = collect_native_local_health(&path);

        assert_eq!(health.health_state, "degraded");
        assert!(health
            .reasons
            .contains(&"transport_unavailable".to_string()));
        assert_eq!(health.engine_status.path, path.display().to_string());
        assert!(health.engine_status.exists);
    }

    #[test]
    fn native_local_health_collects_transport_failure_from_status_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        std::fs::write(
            &path,
            serde_json::to_string(&json!({
                "last_updated": now.clone(),
                "ship_payload_rejections_1h": 2,
                "storage_v2_outbox": {"pending_count": 0},
                "is_offline": false,
                "local_projection": {
                    "generated_at": now.clone(),
                    "engine_pulse_at": now.clone(),
                    "last_reconciled_at": now,
                    "reconciliation": {"state": "idle"}
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let health = collect_native_local_health(&path);

        assert_eq!(health.health_state, "broken");
        assert_eq!(health.transport.status_reason, "payload_rejected");
        assert!(health.reasons.contains(&"payload_rejected".to_string()));
    }

    #[test]
    fn managed_launch_recovery_uses_persisted_creation_time_for_outcome_grace() {
        let dir = tempfile::tempdir().unwrap();
        let status_path = dir.path().join("agent").join("engine-status.json");
        let retry_dir = status_path
            .parent()
            .unwrap()
            .join("managed-local")
            .join("outcome-retries");
        std::fs::create_dir_all(&retry_dir).unwrap();
        let path = retry_dir.join("pending.json");
        std::fs::write(
            &path,
            serde_json::to_string(&json!({
                "created_at": chrono::Utc::now().to_rfc3339(),
                "recovery_exhausted": false
            }))
            .unwrap(),
        )
        .unwrap();

        let fresh = collect_managed_launch_recovery(&status_path, &known_sessions(&["pending"]));
        assert_eq!(fresh.active_count, 0);

        std::fs::write(
            &path,
            serde_json::to_string(&json!({
                "created_at": (chrono::Utc::now() - chrono::Duration::seconds(20)).to_rfc3339(),
                "recovery_exhausted": false
            }))
            .unwrap(),
        )
        .unwrap();
        let aged = collect_managed_launch_recovery(&status_path, &known_sessions(&["pending"]));
        assert_eq!(aged.active_count, 1);
    }

    #[test]
    fn native_local_health_state_root_resolves_agent_status_path() {
        let root = PathBuf::from("/tmp/longhouse-state");
        assert_eq!(
            engine_status_path(Some(&root)).unwrap(),
            PathBuf::from("/tmp/longhouse-state/agent/engine-status.json")
        );
    }

    #[test]
    fn native_repair_plan_reports_healthy_when_configured_and_fresh() {
        let now = chrono::Utc::now().to_rfc3339();
        let dir = tempfile::tempdir().unwrap();
        let status_path = dir.path().join("agent").join("engine-status.json");
        let machine_path = dir.path().join("machine").join("state.json");
        let plan = native_repair_plan_from_parts(
            native_health_from_parts(
                &status_path,
                true,
                Some(2),
                Some(json!({
                    "storage_v2_outbox": {"pending_count": 0},
                    "is_offline": false,
                    "ship_attempts_10m": 0,
                    "local_projection": {
                        "generated_at": now.clone(),
                        "engine_pulse_at": now.clone(),
                        "last_reconciled_at": now,
                        "reconciliation": {"state": "idle"}
                    }
                })),
                None,
            ),
            NativeMachineStateStatus {
                path: machine_path.display().to_string(),
                exists: true,
                readable: true,
                configured: true,
                runtime_url_present: true,
                machine_name_present: true,
                error: None,
            },
            None,
        );

        assert_eq!(plan.recommendation, "healthy");
        assert_eq!(plan.suggested_actions.len(), 0);
        assert!(plan.read_only);
    }

    #[test]
    fn native_repair_plan_prefers_machine_repair_for_configured_missing_engine_status() {
        let dir = tempfile::tempdir().unwrap();
        let status_path = dir.path().join("agent").join("engine-status.json");
        let machine_path = dir.path().join("machine").join("state.json");
        let plan = native_repair_plan_from_parts(
            native_health_from_parts(&status_path, false, None, None, None),
            NativeMachineStateStatus {
                path: machine_path.display().to_string(),
                exists: true,
                readable: true,
                configured: true,
                runtime_url_present: true,
                machine_name_present: true,
                error: None,
            },
            None,
        );

        assert_eq!(plan.recommendation, "machine_repair");
        assert!(plan.reasons.contains(&"engine_status_missing".to_string()));
        assert!(plan
            .suggested_actions
            .iter()
            .any(|action| action.command.as_deref() == Some("longhouse machine repair")));
    }

    #[test]
    fn native_repair_plan_prefers_machine_repair_for_configured_stale_engine_status() {
        let dir = tempfile::tempdir().unwrap();
        let status_path = dir.path().join("agent").join("engine-status.json");
        let machine_path = dir.path().join("machine").join("state.json");
        let plan = native_repair_plan_from_parts(
            native_health_from_parts(
                &status_path,
                true,
                Some(ENGINE_STALE_SECONDS + 1),
                Some(json!({
                    "storage_v2_outbox": {"pending_count": 0},
                    "is_offline": false
                })),
                None,
            ),
            NativeMachineStateStatus {
                path: machine_path.display().to_string(),
                exists: true,
                readable: true,
                configured: true,
                runtime_url_present: true,
                machine_name_present: true,
                error: None,
            },
            None,
        );

        assert_eq!(plan.recommendation, "machine_repair");
        assert!(plan.reasons.contains(&"engine_status_stale".to_string()));
    }

    #[test]
    fn native_repair_plan_prefers_native_setup_when_machine_state_missing() {
        let dir = tempfile::tempdir().unwrap();
        let status_path = dir.path().join("agent").join("engine-status.json");
        let machine_path = dir.path().join("machine").join("state.json");
        let plan = native_repair_plan_from_parts(
            native_health_from_parts(
                &status_path,
                true,
                Some(2),
                Some(json!({
                    "storage_v2_outbox": {"pending_count": 0},
                    "is_offline": false
                })),
                None,
            ),
            collect_native_machine_state(&machine_path),
            None,
        );

        assert_eq!(plan.recommendation, "native_setup");
        assert!(plan.reasons.contains(&"machine_state_missing".to_string()));
        assert_eq!(
            plan.suggested_actions[0].command.as_deref(),
            Some("LONGHOUSE_DEVICE_TOKEN=... longhouse auth --url <runtime-url>")
        );
    }

    #[test]
    fn native_repair_plan_prefers_native_setup_when_machine_state_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let machine_path = dir.path().join("machine").join("state.json");
        std::fs::create_dir_all(machine_path.parent().unwrap()).unwrap();
        std::fs::write(
            &machine_path,
            serde_json::to_string(&json!({"runtime_url": "https://demo.longhouse.test"})).unwrap(),
        )
        .unwrap();

        let state = collect_native_machine_state(&machine_path);

        assert!(state.exists);
        assert!(state.readable);
        assert!(!state.configured);
        assert!(state.runtime_url_present);
        assert!(!state.machine_name_present);

        let status_path = dir.path().join("agent").join("engine-status.json");
        let plan = native_repair_plan_from_parts(
            native_health_from_parts(
                &status_path,
                true,
                Some(2),
                Some(json!({
                    "storage_v2_outbox": {"pending_count": 0},
                    "is_offline": false
                })),
                None,
            ),
            state,
            None,
        );

        assert_eq!(plan.recommendation, "native_setup");
        assert!(plan
            .reasons
            .contains(&"machine_state_missing_machine_name".to_string()));
    }

    #[test]
    fn native_repair_plan_prefers_native_setup_when_machine_state_unreadable() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let dir = tempfile::tempdir().unwrap();
        let machine_path = dir.path().join("machine").join("state.json");
        std::fs::create_dir_all(machine_path.parent().unwrap()).unwrap();
        std::fs::write(&machine_path, "{not-json").unwrap();

        let state = collect_native_machine_state(&machine_path);

        assert!(state.exists);
        assert!(!state.readable);
        assert!(!state.configured);
        assert!(state
            .error
            .as_deref()
            .unwrap()
            .contains("parsing machine state JSON"));

        let status_path = dir.path().join("agent").join("engine-status.json");
        let plan = native_repair_plan_from_parts(
            native_health_from_parts(
                &status_path,
                true,
                Some(2),
                Some(json!({
                    "storage_v2_outbox": {"pending_count": 0},
                    "is_offline": false
                })),
                None,
            ),
            state,
            None,
        );

        assert_eq!(plan.recommendation, "native_setup");
        assert!(plan
            .reasons
            .contains(&"machine_state_unreadable".to_string()));
    }

    #[test]
    fn native_repair_plan_matches_canonical_machine_state_completeness() {
        assert!(!runtime_url_looks_configured("https://?x"));
        assert!(!runtime_url_looks_configured("http:///path"));
        assert!(!runtime_url_looks_configured("ftp://demo.longhouse.test"));
        assert!(!runtime_url_looks_configured(
            "https://<typer.models.OptionInfo object>"
        ));
        assert!(runtime_url_looks_configured("http://127.0.0.1:8080"));
        assert!(runtime_url_looks_configured("https://demo.longhouse.test"));

        assert!(!machine_name_looks_configured("<>"));
        assert!(!machine_name_looks_configured("   "));
        assert!(machine_name_looks_configured("work macbook"));
    }

    #[test]
    fn native_repair_plan_uses_inspection_for_transport_only_failures() {
        let now = chrono::Utc::now().to_rfc3339();
        let dir = tempfile::tempdir().unwrap();
        let status_path = dir.path().join("agent").join("engine-status.json");
        let machine_path = dir.path().join("machine").join("state.json");
        let plan = native_repair_plan_from_parts(
            native_health_from_parts(
                &status_path,
                true,
                Some(2),
                Some(json!({
                    "ship_attempts_10m": 4,
                    "ship_server_errors_10m": 3,
                    "last_ship_result": "server_error",
                    "storage_v2_outbox": {"pending_count": 0},
                    "is_offline": false,
                    "local_projection": {
                        "generated_at": now.clone(),
                        "engine_pulse_at": now.clone(),
                        "last_reconciled_at": now,
                        "reconciliation": {"state": "idle"}
                    }
                })),
                None,
            ),
            NativeMachineStateStatus {
                path: machine_path.display().to_string(),
                exists: true,
                readable: true,
                configured: true,
                runtime_url_present: true,
                machine_name_present: true,
                error: None,
            },
            None,
        );

        assert_eq!(plan.recommendation, "inspect_logs");
        assert!(plan.reasons.contains(&"server_errors".to_string()));
        assert!(!plan
            .suggested_actions
            .iter()
            .any(|action| action.command.as_deref() == Some("longhouse machine repair")));
    }

    #[test]
    fn native_repair_plan_collects_from_state_root() {
        let now = chrono::Utc::now().to_rfc3339();
        let dir = tempfile::tempdir().unwrap();
        let status_path = engine_status_path(Some(dir.path())).unwrap();
        let machine_path = machine_state_path(Some(dir.path())).unwrap();
        std::fs::create_dir_all(status_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(machine_path.parent().unwrap()).unwrap();
        std::fs::write(
            &status_path,
            serde_json::to_string(&json!({
                "storage_v2_outbox": {"pending_count": 0},
                "is_offline": false,
                "ship_attempts_10m": 0,
                "local_projection": {
                    "generated_at": now.clone(),
                    "engine_pulse_at": now.clone(),
                    "last_reconciled_at": now,
                    "reconciliation": {"state": "idle"}
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &machine_path,
            serde_json::to_string(&json!({
                "runtime_url": "https://demo.longhouse.test",
                "machine_name": "cinder"
            }))
            .unwrap(),
        )
        .unwrap();

        let plan = collect_native_repair_plan(Some(dir.path())).unwrap();

        assert_eq!(plan.recommendation, "healthy");
        assert_eq!(
            plan.engine_health.engine_status.path,
            status_path.display().to_string()
        );
        assert_eq!(plan.machine_state.path, machine_path.display().to_string());
    }

    #[test]
    fn native_repair_plan_state_root_preserves_native_inspection_command_context() {
        let dir = tempfile::tempdir().unwrap();
        let status_path = engine_status_path(Some(dir.path())).unwrap();
        let machine_path = machine_state_path(Some(dir.path())).unwrap();
        std::fs::create_dir_all(status_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(machine_path.parent().unwrap()).unwrap();
        std::fs::write(
            &status_path,
            serde_json::to_string(&json!({
                "ship_attempts_10m": 4,
                "ship_server_errors_10m": 3,
                "last_ship_result": "server_error",
                "storage_v2_outbox": {"pending_count": 0},
                "is_offline": false
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &machine_path,
            serde_json::to_string(&json!({
                "runtime_url": "https://demo.longhouse.test",
                "machine_name": "cinder"
            }))
            .unwrap(),
        )
        .unwrap();

        let plan = collect_native_repair_plan(Some(dir.path())).unwrap();
        let expected = format!(
            "longhouse-engine device local-health --json --state-root {}",
            dir.path().display()
        );

        assert!(plan
            .suggested_actions
            .iter()
            .any(|action| action.command.as_deref() == Some(expected.as_str())));
    }

    #[test]
    fn native_repair_plan_quotes_state_root_in_suggested_commands() {
        assert_eq!(
            native_local_health_command(Some("/tmp/longhouse state;rm")),
            "longhouse-engine device local-health --json --state-root '/tmp/longhouse state;rm'"
        );
        assert_eq!(
            native_local_health_command(Some("/tmp/longhouse'root")),
            "longhouse-engine device local-health --json --state-root '/tmp/longhouse'\\''root'"
        );
    }

    #[test]
    fn native_repair_plan_json_does_not_include_machine_state_values_or_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let status_path = engine_status_path(Some(dir.path())).unwrap();
        let machine_path = machine_state_path(Some(dir.path())).unwrap();
        std::fs::create_dir_all(status_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(machine_path.parent().unwrap()).unwrap();
        std::fs::write(
            &status_path,
            serde_json::to_string(&json!({
                "storage_v2_outbox": {"pending_count": 0},
                "is_offline": false
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &machine_path,
            serde_json::to_string(&json!({
                "runtime_url": "https://demo.longhouse.test",
                "machine_name": "cinder",
                "device_token": "zdt_secret"
            }))
            .unwrap(),
        )
        .unwrap();

        let plan = collect_native_repair_plan(Some(dir.path())).unwrap();

        let raw = serde_json::to_string(&plan).unwrap();

        assert!(!raw.contains("demo.longhouse.test"));
        assert!(!raw.contains("cinder"));
        assert!(!raw.contains("zdt_secret"));
        assert!(!raw.contains("zdt_"));
        assert!(raw.contains("\"read_only\":true"));
    }

    #[test]
    fn native_repair_plan_state_root_resolves_machine_state_path() {
        let root = PathBuf::from("/tmp/longhouse-state");
        assert_eq!(
            machine_state_path(Some(&root)).unwrap(),
            PathBuf::from("/tmp/longhouse-state/machine/state.json")
        );
    }

    fn write_configured_machine_state(root: &Path) {
        let machine_path = machine_state_path(Some(root)).unwrap();
        std::fs::create_dir_all(machine_path.parent().unwrap()).unwrap();
        std::fs::write(
            &machine_path,
            serde_json::to_string(&json!({
                "runtime_url": "https://demo.longhouse.test",
                "machine_name": "cinder",
                "device_token": "zdt_secret"
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn write_healthy_engine_status(root: &Path) {
        let status_path = engine_status_path(Some(root)).unwrap();
        std::fs::create_dir_all(status_path.parent().unwrap()).unwrap();
        std::fs::write(
            &status_path,
            serde_json::to_string(&json!({
                "last_updated": "2026-06-29T00:00:00Z",
                "storage_v2_outbox": {"pending_count": 0},
                "is_offline": false
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn write_macos_service(home: &Path, longhouse_home: &Path) {
        let path = service_path(NativeServicePlatform::Macos, home).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let engine = home.join(".local/bin/longhouse-engine");
        std::fs::create_dir_all(engine.parent().unwrap()).unwrap();
        std::fs::write(&engine, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&engine, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            path,
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>connect</string></array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>LONGHOUSE_HOME</key>
    <string>{}</string>
  </dict>
</dict>
</plist>"#,
                engine.display(),
                longhouse_home.display()
            ),
        )
        .unwrap();
    }

    fn write_linux_service(home: &Path, longhouse_home: &Path) {
        let path = service_path(NativeServicePlatform::Linux, home).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let engine = home.join(".local/bin/longhouse-engine");
        std::fs::create_dir_all(engine.parent().unwrap()).unwrap();
        std::fs::write(&engine, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&engine, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            path,
            format!(
                r#"[Service]
ExecStart={} connect
Environment="CLAUDE_CONFIG_DIR=/tmp/claude" "LONGHOUSE_HOME={}" "PATH=/bin"
"#,
                engine.display(),
                longhouse_home.display()
            ),
        )
        .unwrap();
    }

    /// A corrupt state database must not be answered with a restart. The
    /// observed machine logged 290,944 identical open failures doing exactly
    /// that, because restarting reopens the same unreadable file.
    #[test]
    fn native_repair_plans_state_recovery_when_the_database_is_unreadable() {
        use std::io::Write;

        let home = tempfile::tempdir().unwrap();
        let state_root = home.path().join(".longhouse");
        let agent = state_root.join("agent");
        std::fs::create_dir_all(&agent).unwrap();

        // A real SQLite file whose magic has been destroyed.
        let db_path = agent.join("longhouse-shipper.db");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("CREATE TABLE file_state (path TEXT PRIMARY KEY);")
                .unwrap();
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&db_path)
            .unwrap();
        file.write_all(&[0u8; 16]).unwrap();
        file.flush().unwrap();
        drop(file);

        assert!(
            state_database_needs_recovery(&agent.join("engine-status.json")).is_some(),
            "an unopenable database must be recognized as needing recovery"
        );
    }

    #[test]
    fn native_repair_stops_before_recovering_and_starts_afterward() {
        use std::io::Write;

        let home = tempfile::tempdir().unwrap();
        let state_root = home.path().join(".longhouse");
        let agent = state_root.join("agent");
        std::fs::create_dir_all(&agent).unwrap();
        write_configured_machine_state(&state_root);
        write_macos_service(home.path(), &state_root);

        let db_path = agent.join("longhouse-shipper.db");
        drop(rusqlite::Connection::open(&db_path).unwrap());
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&db_path)
            .unwrap();
        file.write_all(&[0u8; 16]).unwrap();
        file.flush().unwrap();

        let execution = collect_native_repair_execution_with_runner(
            Some(&state_root),
            true,
            NativeServicePlatform::Macos,
            home.path(),
            |_| panic!("dry run must not touch the service"),
        )
        .unwrap();

        let action_ids = execution
            .actions
            .iter()
            .map(|action| action.id)
            .collect::<Vec<_>>();
        assert_eq!(
            action_ids,
            vec![
                "stop_machine_agent_service",
                "recover_state_database",
                "start_machine_agent_service"
            ]
        );
        assert!(execution.actions[0]
            .command
            .as_deref()
            .unwrap()
            .contains("launchctl bootout"));
        assert!(execution.actions[2]
            .command
            .as_deref()
            .unwrap()
            .contains("launchctl bootstrap"));
    }

    /// A database that passes SQLite's structural check remains outside the
    /// recovery path.
    #[test]
    fn native_repair_leaves_a_readable_database_alone() {
        let home = tempfile::tempdir().unwrap();
        let state_root = home.path().join(".longhouse");
        let agent = state_root.join("agent");
        std::fs::create_dir_all(&agent).unwrap();
        let db_path = agent.join("longhouse-shipper.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE file_state (path TEXT PRIMARY KEY);")
            .unwrap();
        drop(conn);

        assert!(state_database_needs_recovery(&agent.join("engine-status.json")).is_none());
    }

    #[test]
    fn native_repair_execution_rejects_unconfigured_machine_before_service_touch() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();

        let execution = collect_native_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            |_| panic!("restart must not run for an unconfigured machine"),
        )
        .unwrap();

        assert_eq!(execution.state, "rejected_native_setup");
        assert!(execution.service.is_none());
        assert!(execution.actions.is_empty());
        assert!(execution.after_health.is_none());
    }

    #[test]
    fn native_repair_execution_rejects_missing_existing_service() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_configured_machine_state(state.path());

        let execution = collect_native_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            |_| panic!("restart must not run without a service file"),
        )
        .unwrap();

        assert_eq!(execution.state, "rejected_no_service");
        assert!(!execution.service.unwrap().exists);
        assert!(execution.actions.is_empty());
    }

    #[test]
    fn native_repair_execution_dry_run_plans_macos_restart_without_running_it() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_configured_machine_state(state.path());
        write_healthy_engine_status(state.path());
        write_macos_service(home.path(), state.path());

        let execution = collect_native_repair_execution_with_runner(
            Some(state.path()),
            true,
            NativeServicePlatform::Macos,
            home.path(),
            |_| panic!("dry run must not restart the service"),
        )
        .unwrap();

        assert_eq!(execution.state, "dry_run_planned");
        assert!(execution.dry_run);
        assert_eq!(execution.actions[0].status, "planned");
        assert_eq!(execution.actions[0].platform, "macos");
        assert!(execution.actions[0]
            .command
            .as_deref()
            .unwrap()
            .starts_with("launchctl kickstart -k gui/"));
        assert_eq!(
            execution.service.unwrap().longhouse_home_matches,
            Some(true)
        );
        assert!(execution.after_health.is_none());
    }

    #[test]
    fn native_repair_execution_completes_existing_service_restart() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_configured_machine_state(state.path());
        write_healthy_engine_status(state.path());
        write_macos_service(home.path(), state.path());
        let mut called = false;

        let execution = collect_native_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            |command| {
                called = true;
                assert_eq!(command.program, "launchctl");
                Ok(())
            },
        )
        .unwrap();

        assert!(called);
        assert_eq!(execution.state, "completed");
        assert_eq!(execution.actions[0].status, "completed");
        assert!(execution.after_health.is_some());
    }

    #[test]
    fn native_repair_execution_reports_restart_failure_without_fallbacks() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_configured_machine_state(state.path());
        write_macos_service(home.path(), state.path());

        let execution = collect_native_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            |_| Err("launchctl bootstrap failed".to_string()),
        )
        .unwrap();

        assert_eq!(execution.state, "failed");
        assert_eq!(execution.actions[0].status, "failed");
        assert_eq!(
            execution.actions[0].error.as_deref(),
            Some("launchctl bootstrap failed")
        );
        assert!(execution.after_health.is_none());
        assert!(execution.notes[0].contains("fallback"));
    }

    #[test]
    fn native_repair_execution_rejects_state_root_service_mismatch() {
        let state = tempfile::tempdir().unwrap();
        let other_state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_configured_machine_state(state.path());
        write_macos_service(home.path(), other_state.path());

        let execution = collect_native_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            |_| panic!("restart must not run for a mismatched service"),
        )
        .unwrap();

        assert_eq!(execution.state, "rejected_service_mismatch");
        assert_eq!(
            execution.service.unwrap().longhouse_home_matches,
            Some(false)
        );
        assert!(execution.actions.is_empty());
    }

    #[test]
    fn native_repair_refuses_to_restart_an_unrecognized_service() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_configured_machine_state(state.path());
        let path = service_path(NativeServicePlatform::Macos, home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!(
                r#"<plist><dict><key>ProgramArguments</key><array><string>/usr/bin/python3</string><string>-m</string><string>zerg</string></array><key>EnvironmentVariables</key><dict><key>LONGHOUSE_HOME</key><string>{}</string></dict></dict></plist>"#,
                state.path().display()
            ),
        )
        .unwrap();

        let execution = collect_native_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            |_| panic!("unrecognized service must not be restarted"),
        )
        .unwrap();

        assert_eq!(execution.state, "rejected_service_mismatch");
        assert!(execution.actions.is_empty());
    }

    #[test]
    fn native_repair_execution_rejects_state_root_service_without_longhouse_home() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_configured_machine_state(state.path());
        let path = service_path(NativeServicePlatform::Macos, home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "<plist><dict></dict></plist>").unwrap();

        let execution = collect_native_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            |_| panic!("restart must not run for an ambiguous service"),
        )
        .unwrap();

        assert_eq!(execution.state, "rejected_service_mismatch");
        assert_eq!(
            execution.service.unwrap().longhouse_home_matches,
            Some(false)
        );
    }

    #[test]
    fn native_repair_execution_rejects_default_service_without_longhouse_home() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_configured_machine_state(state.path());
        let path = service_path(NativeServicePlatform::Macos, home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "<plist><dict></dict></plist>").unwrap();

        temp_env::with_vars(
            [
                ("LONGHOUSE_HOME", Some(state.path().display().to_string())),
                ("HOME", Some(home.path().display().to_string())),
                ("CLAUDE_CONFIG_DIR", None::<String>),
            ],
            || {
                let execution = collect_native_repair_execution_with_runner(
                    None,
                    false,
                    NativeServicePlatform::Macos,
                    home.path(),
                    |_| panic!("restart must not run for an ambiguous default service"),
                )
                .unwrap();

                assert_eq!(execution.state, "rejected_service_mismatch");
                assert_eq!(execution.service.unwrap().longhouse_home_matches, None);
            },
        );
    }

    #[test]
    fn native_repair_execution_dry_run_supports_linux_user_service() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_configured_machine_state(state.path());
        write_linux_service(home.path(), state.path());

        let execution = collect_native_repair_execution_with_runner(
            Some(state.path()),
            true,
            NativeServicePlatform::Linux,
            home.path(),
            |_| panic!("dry run must not restart the service"),
        )
        .unwrap();

        assert_eq!(execution.state, "dry_run_planned");
        assert_eq!(execution.actions[0].platform, "linux");
        assert_eq!(
            execution.actions[0].command.as_deref(),
            Some("systemctl --user restart longhouse-shipper")
        );
        assert_eq!(
            execution.service.unwrap().longhouse_home_matches,
            Some(true)
        );
    }

    #[test]
    fn native_repair_execution_reports_unsupported_platform() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_configured_machine_state(state.path());

        let execution = collect_native_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Unsupported,
            home.path(),
            |_| panic!("restart must not run for unsupported platforms"),
        )
        .unwrap();

        assert_eq!(execution.state, "rejected_unsupported_platform");
        assert!(execution.service.unwrap().error.is_some());
    }

    #[test]
    fn native_repair_service_parsers_extract_longhouse_home() {
        assert_eq!(
            extract_service_longhouse_home(
                NativeServicePlatform::Macos,
                "<key>LONGHOUSE_HOME</key><string>/tmp/longhouse&amp;state</string>"
            )
            .as_deref(),
            Some("/tmp/longhouse&state")
        );
        assert_eq!(
            extract_service_longhouse_home(
                NativeServicePlatform::Linux,
                r#"Environment="CLAUDE_CONFIG_DIR=/tmp/claude" "LONGHOUSE_HOME=/tmp/longhouse state" PATH=/bin"#
            )
            .as_deref(),
            Some("/tmp/longhouse state")
        );
    }

    #[test]
    fn native_repair_execution_json_does_not_echo_machine_state_values_or_tokens() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_configured_machine_state(state.path());
        write_macos_service(home.path(), state.path());

        let execution = collect_native_repair_execution_with_runner(
            Some(state.path()),
            true,
            NativeServicePlatform::Macos,
            home.path(),
            |_| panic!("dry run must not restart the service"),
        )
        .unwrap();
        let raw = serde_json::to_string(&execution).unwrap();

        assert!(!raw.contains("demo.longhouse.test"));
        assert!(!raw.contains("cinder"));
        assert!(!raw.contains("zdt_secret"));
        assert!(!raw.contains("zdt_"));
        assert!(raw.contains("dry_run_planned"));
    }

    fn write_machine_state_payload(root: &Path, payload: Value) -> String {
        let machine_path = machine_state_path(Some(root)).unwrap();
        std::fs::create_dir_all(machine_path.parent().unwrap()).unwrap();
        let raw = serde_json::to_string_pretty(&payload).unwrap() + "\n";
        std::fs::write(&machine_path, &raw).unwrap();
        raw
    }

    fn write_fake_engine(home: &Path) -> PathBuf {
        let path = home.join(".local").join("bin").join("longhouse-engine");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&path, permissions).unwrap();
        }
        path
    }

    fn service_repair_options(engine: &Path) -> NativeServiceRepairOptions {
        NativeServiceRepairOptions {
            allow_scratch_home: true,
            engine_executable_override: Some(engine.to_path_buf()),
        }
    }

    #[test]
    fn native_service_repair_public_stable_home_dry_run_is_allowed() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join(".longhouse");
        write_configured_machine_state(&state);
        write_fake_engine(home.path());

        temp_env::with_vars(
            [
                ("HOME", Some(home.path().display().to_string())),
                ("LONGHOUSE_HOME", None::<String>),
                ("CLAUDE_CONFIG_DIR", None::<String>),
            ],
            || {
                let execution = collect_native_service_artifact_repair_execution_with_runner(
                    Some(&state),
                    true,
                    NativeServicePlatform::Macos,
                    home.path(),
                    NativeServiceRepairOptions::default(),
                    |_| panic!("dry run must not run service-manager commands"),
                )
                .unwrap();

                assert_eq!(execution.repair_mode, "service_artifact");
                assert_eq!(execution.state, "dry_run_planned");
                assert_eq!(execution.actions[0].id, "write_service_file");
                assert_eq!(execution.actions[1].id, "load_launchd_service");
                assert!(!service_path(NativeServicePlatform::Macos, home.path())
                    .unwrap()
                    .exists());
            },
        );
    }

    #[test]
    fn native_service_repair_public_rejects_scratch_state_root() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_configured_machine_state(state.path());
        write_fake_engine(home.path());

        temp_env::with_vars(
            [
                ("HOME", Some(home.path().display().to_string())),
                ("LONGHOUSE_HOME", None::<String>),
                ("CLAUDE_CONFIG_DIR", None::<String>),
            ],
            || {
                let execution = collect_native_service_artifact_repair_execution_with_runner(
                    Some(state.path()),
                    true,
                    NativeServicePlatform::Macos,
                    home.path(),
                    NativeServiceRepairOptions::default(),
                    |_| panic!("scratch rejection must not run service-manager commands"),
                )
                .unwrap();

                assert_eq!(execution.state, "rejected_scratch_home");
                assert!(execution.actions.is_empty());
            },
        );
    }

    #[test]
    fn native_service_repair_public_rejects_scratch_longhouse_home_env() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let home = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let state = home.path().join(".longhouse");
        write_configured_machine_state(&state);
        write_fake_engine(home.path());

        temp_env::with_vars(
            [
                ("HOME", Some(home.path().display().to_string())),
                ("LONGHOUSE_HOME", Some(scratch.path().display().to_string())),
                ("CLAUDE_CONFIG_DIR", None::<String>),
            ],
            || {
                let execution = collect_native_service_artifact_repair_execution_with_runner(
                    Some(&state),
                    true,
                    NativeServicePlatform::Macos,
                    home.path(),
                    NativeServiceRepairOptions::default(),
                    |_| panic!("scratch env rejection must not run service-manager commands"),
                )
                .unwrap();

                assert_eq!(execution.state, "rejected_scratch_home");
                assert!(execution.actions.is_empty());
            },
        );
    }

    #[test]
    fn native_service_repair_public_rejects_scratch_claude_config_dir_env() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let home = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let state = home.path().join(".longhouse");
        write_configured_machine_state(&state);
        write_fake_engine(home.path());

        temp_env::with_vars(
            [
                ("HOME", Some(home.path().display().to_string())),
                ("LONGHOUSE_HOME", None::<String>),
                (
                    "CLAUDE_CONFIG_DIR",
                    Some(scratch.path().join(".claude").display().to_string()),
                ),
            ],
            || {
                let execution = collect_native_service_artifact_repair_execution_with_runner(
                    Some(&state),
                    true,
                    NativeServicePlatform::Macos,
                    home.path(),
                    NativeServiceRepairOptions::default(),
                    |_| panic!("scratch env rejection must not run service-manager commands"),
                )
                .unwrap();

                assert_eq!(execution.state, "rejected_scratch_home");
                assert!(execution.actions.is_empty());
            },
        );
    }

    #[test]
    fn native_service_repair_rejects_missing_machine_state() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let engine = write_fake_engine(home.path());

        let execution = collect_native_service_artifact_repair_execution_with_runner(
            Some(state.path()),
            true,
            NativeServicePlatform::Macos,
            home.path(),
            service_repair_options(&engine),
            |_| panic!("missing machine state must not run service-manager commands"),
        )
        .unwrap();

        assert_eq!(execution.state, "rejected_machine_state_incomplete");
        assert!(execution.actions.is_empty());
    }

    #[test]
    fn native_service_repair_rejects_unreadable_machine_state_json() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let engine = write_fake_engine(home.path());
        let machine_path = machine_state_path(Some(state.path())).unwrap();
        std::fs::create_dir_all(machine_path.parent().unwrap()).unwrap();
        std::fs::write(&machine_path, "{not-json").unwrap();

        let execution = collect_native_service_artifact_repair_execution_with_runner(
            Some(state.path()),
            true,
            NativeServicePlatform::Macos,
            home.path(),
            service_repair_options(&engine),
            |_| panic!("unreadable machine state must not run service-manager commands"),
        )
        .unwrap();

        assert_eq!(execution.state, "rejected_machine_state_unreadable");
        assert!(execution.actions.is_empty());
    }

    #[test]
    fn native_service_repair_rejects_incomplete_machine_state() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let engine = write_fake_engine(home.path());
        write_machine_state_payload(
            state.path(),
            json!({
                "runtime_url": "https://demo.longhouse.test"
            }),
        );

        let execution = collect_native_service_artifact_repair_execution_with_runner(
            Some(state.path()),
            true,
            NativeServicePlatform::Macos,
            home.path(),
            service_repair_options(&engine),
            |_| panic!("incomplete machine state must not run service-manager commands"),
        )
        .unwrap();

        assert_eq!(execution.state, "rejected_machine_state_incomplete");
        assert!(execution.actions.is_empty());
    }

    #[test]
    fn native_service_repair_rejects_unsupported_platform() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_configured_machine_state(state.path());

        let execution = collect_native_service_artifact_repair_execution_with_runner(
            Some(state.path()),
            true,
            NativeServicePlatform::Unsupported,
            home.path(),
            NativeServiceRepairOptions {
                allow_scratch_home: true,
                engine_executable_override: None,
            },
            |_| panic!("unsupported platform must not run service-manager commands"),
        )
        .unwrap();

        assert_eq!(execution.state, "rejected_unsupported_platform");
        assert!(execution.actions.is_empty());
    }

    #[test]
    fn native_service_repair_rejects_unavailable_engine_executable() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let path_dir = tempfile::tempdir().unwrap();
        write_configured_machine_state(state.path());
        std::fs::write(path_dir.path().join("longhouse-engine"), "not executable").unwrap();

        temp_env::with_var("PATH", Some(path_dir.path().display().to_string()), || {
            let execution = collect_native_service_artifact_repair_execution_with_runner(
                Some(state.path()),
                true,
                NativeServicePlatform::Macos,
                home.path(),
                NativeServiceRepairOptions {
                    allow_scratch_home: true,
                    engine_executable_override: None,
                },
                |_| panic!("missing engine must not run service-manager commands"),
            )
            .unwrap();

            assert_eq!(execution.state, "rejected_engine_executable_unavailable");
            assert!(execution.actions.is_empty());
        });
    }

    #[test]
    fn native_service_repair_writes_macos_plist_and_loads_service() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let engine = write_fake_engine(home.path());
        write_machine_state_payload(
            state.path(),
            json!({
                "schema_version": 1,
                "config_generation": "gen-123",
                "runtime_url": "https://david010.longhouse.ai",
                "machine_name": "work macbook & <dev>",
                "desktop_app_enabled": true,
                "desired_bundle_version": "0.1.26",
                "device_token": "zdt_secret"
            }),
        );
        let mut commands = Vec::new();
        let execution = collect_native_service_artifact_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            service_repair_options(&engine),
            |command| {
                commands.push(command.id);
                Ok(())
            },
        )
        .unwrap();

        let service_path = service_path(NativeServicePlatform::Macos, home.path()).unwrap();
        let content = std::fs::read_to_string(service_path).unwrap();

        assert_eq!(execution.state, "completed");
        assert_eq!(commands, vec!["load_launchd_service"]);
        assert!(content.contains("<string>com.longhouse.shipper</string>"));
        assert!(content.contains("<string>connect</string>"));
        assert!(content.contains("<string>--archive-repair-mode</string>"));
        assert!(content.contains("<string>trickle</string>"));
        assert!(content.contains("<string>work-macbook-dev</string>"));
        assert!(content.contains("<key>LONGHOUSE_MACHINE_GENERATION</key>"));
        assert!(content.contains("<key>LONGHOUSE_MACHINE_STATE_HASH</key>"));
        // Exporting CLAUDE_CONFIG_DIR here, even as the default ~/.claude that
        // Claude would resolve on its own, made the CLI stop finding its stored
        // credential. Every Console turn on this machine then answered
        // "Not logged in · Please run /login" while the user's own terminal
        // reported a healthy Max subscription, because a login shell can read
        // the macOS Keychain entry and a launchd service with this variable set
        // cannot. Naming the default is not a no-op.
        assert!(
            !content.contains("CLAUDE_CONFIG_DIR"),
            "the service must not export CLAUDE_CONFIG_DIR: {content}"
        );
        assert!(state.path().join("agent").join("logs").exists());
    }

    #[test]
    fn native_service_repair_writes_linux_unit_with_expected_order() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let engine = write_fake_engine(home.path());
        write_machine_state_payload(
            state.path(),
            json!({
                "runtime_url": "https://selfhost.example.test",
                "machine_name": "linux box"
            }),
        );
        let mut commands = Vec::new();
        let execution = collect_native_service_artifact_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Linux,
            home.path(),
            service_repair_options(&engine),
            |command| {
                commands.push(command.id);
                Ok(())
            },
        )
        .unwrap();

        let service_path = service_path(NativeServicePlatform::Linux, home.path()).unwrap();
        let content = std::fs::read_to_string(service_path).unwrap();

        assert_eq!(execution.state, "completed");
        assert_eq!(
            commands,
            vec![
                "systemd_daemon_reload",
                "systemd_enable_service",
                "systemd_start_service"
            ]
        );
        assert!(content.contains("ExecStart="));
        assert!(content.contains("--archive-repair-mode drain"));
        assert!(content.contains("--machine-name linux-box"));
        assert!(content.contains("Environment=\"LONGHOUSE_HOME="));
    }

    #[test]
    fn native_service_repair_rewrites_existing_matching_service() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let engine = write_fake_engine(home.path());
        write_configured_machine_state(state.path());
        let machine_detail =
            collect_native_machine_state_detail(&machine_state_path(Some(state.path())).unwrap())
                .unwrap();
        let plan = build_native_service_artifact_plan(
            NativeServicePlatform::Macos,
            home.path(),
            Some(state.path()),
            &machine_detail,
            Some(&engine),
        )
        .unwrap();
        write_service_artifact(&plan).unwrap();
        let mut commands = Vec::new();
        let execution = collect_native_service_artifact_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            service_repair_options(&engine),
            |command| {
                commands.push(command.id);
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(execution.state, "completed");
        assert_eq!(
            commands,
            vec!["unload_launchd_service", "load_launchd_service"]
        );
    }

    #[test]
    fn native_service_repair_rejects_an_unrecognized_service() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let engine = write_fake_engine(home.path());
        write_configured_machine_state(state.path());
        let path = service_path(NativeServicePlatform::Macos, home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!(
                r#"<plist><dict><key>Label</key><string>{LAUNCHD_LABEL}</string><key>ProgramArguments</key><array><string>/usr/bin/python3</string><string>-m</string><string>zerg</string></array><key>EnvironmentVariables</key><dict><key>LONGHOUSE_HOME</key><string>{}</string></dict></dict></plist>"#,
                state.path().display()
            ),
        )
        .unwrap();

        let execution = collect_native_service_artifact_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            service_repair_options(&engine),
            |_| panic!("unrecognized service must not be rewritten"),
        )
        .unwrap();

        assert_eq!(execution.state, "rejected_existing_service_ambiguous");
    }

    #[test]
    fn native_service_repair_rejects_existing_service_mismatch() {
        let state = tempfile::tempdir().unwrap();
        let other_state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let engine = write_fake_engine(home.path());
        write_configured_machine_state(state.path());
        write_macos_service(home.path(), other_state.path());

        let execution = collect_native_service_artifact_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            service_repair_options(&engine),
            |_| panic!("mismatched service must not be rewritten"),
        )
        .unwrap();

        assert_eq!(execution.state, "rejected_existing_service_mismatch");
    }

    #[cfg(unix)]
    #[test]
    fn native_service_repair_rejects_symlink_service_file() {
        use std::os::unix::fs::symlink;

        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let engine = write_fake_engine(home.path());
        write_configured_machine_state(state.path());
        let service_path = service_path(NativeServicePlatform::Macos, home.path()).unwrap();
        std::fs::create_dir_all(service_path.parent().unwrap()).unwrap();
        let target = home.path().join("target.plist");
        let machine_detail =
            collect_native_machine_state_detail(&machine_state_path(Some(state.path())).unwrap())
                .unwrap();
        let plan = build_native_service_artifact_plan(
            NativeServicePlatform::Macos,
            home.path(),
            Some(state.path()),
            &machine_detail,
            Some(&engine),
        )
        .unwrap();
        std::fs::write(&target, plan.content).unwrap();
        symlink(&target, &service_path).unwrap();

        let execution = collect_native_service_artifact_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            service_repair_options(&engine),
            |_| panic!("symlink service must not be rewritten"),
        )
        .unwrap();

        assert_eq!(execution.state, "rejected_existing_service_ambiguous");
    }

    #[test]
    fn native_service_repair_reports_service_manager_failure_with_redaction() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let engine = write_fake_engine(home.path());
        write_machine_state_payload(
            state.path(),
            json!({
                "runtime_url": "https://david010.longhouse.ai",
                "machine_name": "secret machine"
            }),
        );

        let execution = collect_native_service_artifact_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            service_repair_options(&engine),
            |_| Err("failed for https://david010.longhouse.ai secret-machine".to_string()),
        )
        .unwrap();
        let raw = serde_json::to_string(&execution).unwrap();

        assert_eq!(execution.state, "failed");
        assert!(!raw.contains("david010.longhouse.ai"));
        assert!(!raw.contains("secret-machine"));
        assert!(raw.contains("<redacted>"));
    }

    #[test]
    fn native_service_repair_restores_predecessor_after_activation_failure() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let engine = write_fake_engine(home.path());
        write_configured_machine_state(state.path());
        let machine_detail =
            collect_native_machine_state_detail(&machine_state_path(Some(state.path())).unwrap())
                .unwrap();
        let plan = build_native_service_artifact_plan(
            NativeServicePlatform::Macos,
            home.path(),
            Some(state.path()),
            &machine_detail,
            Some(&engine),
        )
        .unwrap();
        write_service_artifact(&plan).unwrap();
        let predecessor = format!("{}\n<!-- predecessor -->\n", plan.content);
        std::fs::write(&plan.service_path, &predecessor).unwrap();

        let mut calls = Vec::new();
        let mut failed_load = false;
        let execution = collect_native_service_artifact_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            service_repair_options(&engine),
            |command| {
                calls.push(command.id);
                if command.id == "load_launchd_service" && !failed_load {
                    failed_load = true;
                    Err("load failed".to_string())
                } else {
                    Ok(())
                }
            },
        )
        .unwrap();

        assert_eq!(execution.state, "failed");
        assert_eq!(
            calls,
            vec![
                "unload_launchd_service",
                "load_launchd_service",
                "rollback_load_launchd_service"
            ]
        );
        assert_eq!(
            std::fs::read_to_string(&plan.service_path).unwrap(),
            predecessor
        );
        assert!(execution.actions.iter().any(|action| {
            action.id == "rollback_service_file" && action.status == "completed"
        }));
        assert!(execution.actions.iter().any(|action| {
            action.id == "rollback_load_launchd_service" && action.status == "completed"
        }));
    }

    #[test]
    fn native_service_repair_preserves_absent_service_after_activation_failure() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let engine = write_fake_engine(home.path());
        write_configured_machine_state(state.path());
        let service_path = service_path(NativeServicePlatform::Macos, home.path()).unwrap();
        let execution = collect_native_service_artifact_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            service_repair_options(&engine),
            |command| {
                assert_eq!(command.id, "load_launchd_service");
                Err("load failed".to_string())
            },
        )
        .unwrap();

        assert_eq!(execution.state, "failed");
        assert!(!service_path.exists());
        assert!(execution.actions.iter().any(|action| {
            action.id == "rollback_service_file" && action.status == "completed"
        }));
    }

    #[test]
    fn native_service_repair_does_not_mutate_machine_state_or_echo_secrets() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let engine = write_fake_engine(home.path());
        let original = write_machine_state_payload(
            state.path(),
            json!({
                "runtime_url": "https://demo.longhouse.test",
                "machine_name": "cinder",
                "device_token": "zdt_secret"
            }),
        );

        let execution = collect_native_service_artifact_repair_execution_with_runner(
            Some(state.path()),
            false,
            NativeServicePlatform::Macos,
            home.path(),
            service_repair_options(&engine),
            |_| Ok(()),
        )
        .unwrap();
        let raw = serde_json::to_string(&execution).unwrap();
        let after =
            std::fs::read_to_string(machine_state_path(Some(state.path())).unwrap()).unwrap();

        assert_eq!(after, original);
        assert!(!state
            .path()
            .join("machine")
            .join("state-journal.jsonl")
            .exists());
        assert!(!raw.contains("demo.longhouse.test"));
        assert!(!raw.contains("cinder"));
        assert!(!raw.contains("zdt_secret"));
        assert!(!raw.contains("zdt_"));
    }

    #[test]
    fn native_service_repair_hash_matches_python_contract_vector() {
        let hash = machine_state_hash(
            1,
            "https://demo.longhouse.test",
            "cinder",
            Some(true),
            Some("0.1.26"),
        );

        assert_eq!(
            hash,
            "323c324778672b567522d29687b14f1e273951dbba28ff1dc10f3bd8c5d2c09f"
        );
    }

    /// Sessions the machine can still see, for launch-recovery health.
    fn known_sessions(ids: &[&str]) -> std::collections::HashSet<String> {
        ids.iter().map(|id| (*id).to_string()).collect()
    }

    /// The degraded-launch receipt writer and this health reader are in
    /// different binaries and only agree by convention. If either side changes
    /// the directory or the `recovery_exhausted` key, a degraded launch stops
    /// being visible in the menu bar and `longhouse local-health` while still being
    /// degraded, which is the exact failure this contract exists to prevent.
    #[test]
    fn a_receipt_for_a_session_the_machine_no_longer_sees_is_not_a_current_fault() {
        // A launch-retry receipt records that a launch could not reach the
        // Runtime Host. Once that session is gone the receipt describes the
        // past, and counting it pinned local health to "needs attention"
        // permanently: a launch that failed during a hosted deploy window kept
        // the menu bar amber hours later with nothing running and nothing to do.
        //
        // Deleting the receipt is the wrong fix — the session stays resumable
        // and its contract is legitimately retained. The signal was wrong, not
        // the storage.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent").join("engine-status.json");
        let retry_dir = path
            .parent()
            .unwrap()
            .join("managed-local")
            .join("registration-retries");
        std::fs::create_dir_all(&retry_dir).unwrap();
        std::fs::write(
            retry_dir.join("departed.json"),
            r#"{"session_id":"departed","recovery_exhausted":true}"#,
        )
        .unwrap();

        // The list has to be non-empty to be trusted: an empty one means the
        // provider scan produced nothing, which is a broken observation rather
        // than proof that no session exists.
        let gone = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({"managed_sessions": [{"session_id": "someone-else"}]})),
            None,
        );
        assert!(
            !gone
                .reasons
                .contains(&"managed_launch_recovery_exhausted".to_string()),
            "a finished launch must not report as needing attention: {:?}",
            gone.reasons
        );

        let present = native_health_from_parts(
            &path,
            true,
            Some(1),
            Some(json!({"managed_sessions": [{"session_id": "departed"}]})),
            None,
        );
        assert!(
            present
                .reasons
                .contains(&"managed_launch_recovery_exhausted".to_string()),
            "a live session whose launch never recovered must still surface"
        );

        // No observations at all is broken observation, not an empty machine.
        // Suppressing here would hide every degraded launch at exactly the
        // moment the scanner that would prove otherwise has failed.
        let unobservable = native_health_from_parts(
            &path,
            true,
            Some(0),
            Some(json!({"managed_sessions": []})),
            None,
        );
        assert!(
            unobservable
                .reasons
                .contains(&"managed_launch_recovery_exhausted".to_string()),
            "an empty session list must not be read as proof the session is gone"
        );
    }

    #[test]
    fn degraded_launch_receipts_drive_native_recovery_health() {
        let root = tempfile::tempdir().unwrap();
        let agent_dir = root.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let status_path = agent_dir.join("engine-status.json");

        let quiet = collect_managed_launch_recovery(&status_path, &known_sessions(&["session-a"]));
        assert_eq!(quiet.active_count, 0);
        assert_eq!(quiet.exhausted_count, 0);
        assert!(!quiet.scan_error);

        crate::managed_launch_lifecycle::record_registration_retry(
            &agent_dir,
            "session-a",
            "Codex",
            false,
        )
        .unwrap();
        let retrying =
            collect_managed_launch_recovery(&status_path, &known_sessions(&["session-a"]));
        assert_eq!(
            retrying.active_count, 1,
            "a retrying launch must read as active recovery"
        );
        assert_eq!(retrying.exhausted_count, 0);

        crate::managed_launch_lifecycle::record_registration_retry(
            &agent_dir,
            "session-a",
            "Codex",
            true,
        )
        .unwrap();
        let exhausted =
            collect_managed_launch_recovery(&status_path, &known_sessions(&["session-a"]));
        assert_eq!(
            exhausted.active_count, 0,
            "an abandoned retry must stop reading as active"
        );
        assert_eq!(exhausted.exhausted_count, 1);

        crate::managed_launch_lifecycle::clear_registration_retry(&agent_dir, "session-a");
        let recovered =
            collect_managed_launch_recovery(&status_path, &known_sessions(&["session-a"]));
        assert_eq!(recovered.active_count, 0);
        assert_eq!(recovered.exhausted_count, 0);
    }

    #[test]
    fn stopped_registration_retry_is_not_a_current_fault_without_scan_rows() {
        let root = tempfile::tempdir().unwrap();
        let agent_dir = root.path().join("agent");
        let retry_dir = agent_dir.join("managed-local").join("registration-retries");
        std::fs::create_dir_all(&retry_dir).unwrap();
        std::fs::write(
            retry_dir.join("departed.json"),
            r#"{
                "schema_version": 2,
                "session_id": "departed",
                "registration_state": "stopped",
                "recovery_exhausted": true
            }"#,
        )
        .unwrap();

        let health = collect_managed_launch_recovery(
            &agent_dir.join("engine-status.json"),
            &std::collections::HashSet::new(),
        );
        assert_eq!(health.active_count, 0);
        assert_eq!(health.exhausted_count, 0);
        assert!(!health.scan_error);

        std::fs::write(
            retry_dir.join("departed.json"),
            r#"{
                "schema_version": 2,
                "session_id": "departed",
                "registration_state": "abandoned",
                "recovery_exhausted": true
            }"#,
        )
        .unwrap();
        let abandoned = collect_managed_launch_recovery(
            &agent_dir.join("engine-status.json"),
            &std::collections::HashSet::new(),
        );
        assert_eq!(abandoned.active_count, 0);
        assert_eq!(
            abandoned.exhausted_count, 1,
            "an abandoned detached provider may still be alive when scanning fails"
        );
    }

    #[test]
    fn degraded_launch_receipt_names_its_provider_and_missing_authority() {
        let root = tempfile::tempdir().unwrap();
        let agent_dir = root.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        crate::managed_launch_lifecycle::record_registration_retry(
            &agent_dir,
            "session-b",
            "OpenCode",
            false,
        )
        .unwrap();
        let raw = std::fs::read_to_string(
            agent_dir
                .join("managed-local")
                .join("registration-retries")
                .join("session-b.json"),
        )
        .unwrap();
        let payload: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(payload["provider"], "OpenCode");
        assert_eq!(payload["recovery_exhausted"], false);
        // A degraded launch never held coordination authority; the receipt must
        // not imply the running provider picks one up later.
        assert_eq!(payload["coordination_state"], "unavailable");
    }
}
