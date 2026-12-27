//! Outbox drain for presence events.
//!
//! Hook integrations write small JSON files to `~/.longhouse/agent/outbox/` instead of
//! calling the API directly. This eliminates network I/O from the hook hot path,
//! allowing hooks to run as `async: false` without risking stalls.
//!
//! The daemon drains the outbox on a short tick: reads all ready files,
//! coalesces ordinary activity by session_id (latest state wins), while
//! retaining the newest registry-bearing snapshot per session/run. It returns
//! local phase signals, persists managed transcript bindings, POSTs to
//! `/api/agents/presence`, and deletes files on success. Files are kept on
//! failure and retried next tick. Registry bytes retain their producer's
//! original occurred_at/observed_at; a resend never renews that clock.
//! Durable local writes belong here rather than in the provider hook process,
//! where SQLite contention can block the provider. Ordinary presence files
//! older than `STALE_SECS` are deleted without posting; registry snapshots and
//! managed transcript-binding intents are retained until delivered/persisted.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use futures_util::stream::{self, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use tracing::warn;

use crate::shipping::client::{JsonPostError, ShipperClient};
use crate::state::session_phase::{PhaseSource, SessionPhaseSignal, SessionPhaseStore};
use crate::state::unmanaged_process_binding::{
    UnmanagedProcessBindingSignal, UnmanagedProcessBindingStore,
};

/// Maximum age for an outbox file before it is considered stale and deleted.
const STALE_SECS: u64 = 600; // 10 minutes
const PRESENCE_POST_TIMEOUT: Duration = Duration::from_secs(3);
const PRESENCE_POST_CONCURRENCY: usize = 8;
const RUNTIME_EVENT_POST_TIMEOUT: Duration = Duration::from_secs(20);
/// Events one runtime POST may carry: `RuntimeEventBatchIngest`'s own limit in
/// server/zerg/services/session_runtime.py. One POST is one catalogd apply:
/// against a local catalogd a whole request of 128 slim progress events took
/// 9 ms and of 128 delegation snapshots 23 ms (2026-10-05), so 1,024 is
/// ~70-180 ms, well inside the server's 2 s apply budget.
///
/// A session's requests go one at a time, so a session drains at most one
/// request per round trip. At 128 events, 1 KB each, and a 140 ms round trip to
/// HEL1 that is ~0.9 MB/s however fast the link is.
const RUNTIME_EVENT_BATCH_LIMIT: usize = 1024;
/// Bytes one plain runtime POST may carry, unless it carries a single event.
///
/// The ceiling is the catalogd frame, 8 MiB (`MAX_PAYLOAD_BYTES` in
/// server/zerg/catalogd/protocol.py): on 2026-10-05 a count-only limit let 128
/// OMP progress events reach 8.3 MiB and that batch was refused for ten hours.
/// The server's re-encoding adds at most ~87 bytes per event (1.005x overall,
/// measured on 3,000 queued events), 89 KB at 1,024 events.
///
/// A session's requests go one at a time, so its drain is bytes per round
/// trip. A plain body is also bounded by the Runtime Host's 15 s request
/// timeout, which upload counts against: 2 MiB fits it on any uplink over
/// 0.14 MB/s (4 MiB would need 0.28 MB/s). A request that cannot finish in
/// time is retried forever, which is the stall these limits exist to prevent.
const RUNTIME_EVENT_BATCH_BYTES: usize = 2 * 1024 * 1024;
/// Bytes one zstd runtime POST may carry before encoding. It crosses the wire
/// at a fraction of that (runtime events restate keys, ids and preview text:
/// 5x and more), so the frame, not upload time, is the bound: 6 MiB plus the
/// 89 KB re-encoding leaves ~1.9 MiB under 8 MiB. One request per 140 ms round
/// trip to HEL1 then moves ~45 MB/s of events for one session.
const RUNTIME_EVENT_ENCODED_BATCH_BYTES: usize = 6 * 1024 * 1024;
const RUNTIME_EVENT_BATCH_PREFIX: &[u8] = br#"{"events":["#;
const RUNTIME_EVENT_BATCH_SUFFIX: &[u8] = b"]}";
const RUNTIME_EVENT_DEAD_LETTER_DIR: &str = "dead-letter";
/// Upper bound on directory entries inspected in one collection pass.
/// Collection holds every inspected event in memory, so an unbounded directory
/// is an unbounded allocation on a 100ms tick. Anything left over is collected
/// next pass, or reduced by the sweep below.
const RUNTIME_EVENT_COLLECT_LIMIT: usize = 8_192;
/// Memory a single collection pass may hold in event payloads. Live preview
/// text is bounded per event but not per directory.
const RUNTIME_EVENT_COLLECT_BYTES: usize = 32 * 1024 * 1024;
/// Events handed to one POST worker: everything the pass read. A smaller hand
/// over left the rest of the pass's reads to be repeated by the next pass: on
/// cinder 256 of up to 8,192 inspected files went out per pass, and collection
/// took as long as delivery.
const RUNTIME_EVENT_POST_LIMIT: usize = RUNTIME_EVENT_COLLECT_LIMIT;
/// Entries one background sweep pass may inspect while reducing a flooded
/// outbox in place. Large, because the sweep runs off the live lane.
pub const RUNTIME_EVENT_SWEEP_LIMIT: usize = 50_000;
/// Workers the sweep uses to read and remove. The device does thousands of
/// each per second; one thread does not.
const RUNTIME_EVENT_SWEEP_WORKERS: usize = 8;
/// Paths one sweep pass materializes before working. Enumeration is cheap,
/// but a million owned paths is not: the rest waits for the next pass.
const RUNTIME_EVENT_SWEEP_PATHS: usize = 200_000;
/// Requests in flight to the Runtime Host. One at a time leaves the link idle
/// for a whole round trip between batches, which is how a backlog that the
/// device can clear in minutes takes hours to deliver.
const RUNTIME_EVENT_POST_CONCURRENCY: usize = 8;
/// No single runtime event can legitimately reach this size, and one that
/// does would defeat every budget below it.
const RUNTIME_EVENT_MAX_FILE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
struct PresenceOutboxPayload {
    session_id: String,
    #[serde(default)]
    provider_session_id: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    tool_name: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    transcript_path: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    control_path: Option<String>,
    #[serde(default)]
    provider_pid: Option<u32>,
    /// Captured by the producer while the hook still observed its provider
    /// process. A drain-time PID lookup alone is unsafe after PID reuse.
    #[serde(default)]
    provider_process_start_time: Option<String>,
    /// A provider task registry is a separate replaceable fact. Keep it
    /// independent from latest activity so a newer phase cannot erase it.
    #[serde(default)]
    delegation: Option<Value>,
    #[serde(default)]
    delegation_update: Option<Value>,
    #[serde(default)]
    occurred_at: Option<String>,
    /// Provider adapters use this for local-health-only phase evidence. It is
    /// persisted by the daemon but never POSTed as machine presence.
    #[serde(default)]
    local_only: bool,
    #[serde(default)]
    phase_source: Option<String>,
    /// The run the producing provider was launched into, when it knew one.
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default)]
    hook_event_name: Option<String>,
    #[serde(default)]
    session_usage: Option<Value>,
    #[serde(default)]
    session_crons: Option<Value>,
    #[serde(default)]
    permission_mode: Option<String>,
    #[serde(default)]
    git_branch: Option<String>,
    /// A turn the provider failed (Claude's `StopFailure`): its error type
    /// and words. It is the only record of failures the provider does not
    /// write to its transcript, so it never coalesces away behind a phase.
    #[serde(default)]
    provider_failure: Option<Value>,
}

#[derive(Debug, Clone)]
struct PendingPresenceFile {
    path: PathBuf,
    bytes: Vec<u8>,
    payload: PresenceOutboxPayload,
    observed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainedPresenceSignal {
    pub session_id: String,
    pub provider: String,
    pub phase: String,
    pub observed_at: DateTime<Utc>,
    pub transcript_path: Option<PathBuf>,
}

#[derive(Debug, Default)]
#[cfg_attr(not(test), allow(dead_code))]
pub struct OutboxDrainResult {
    pub sent: usize,
    pub kept: usize,
    pub signals: Vec<DrainedPresenceSignal>,
}

#[derive(Debug, Default)]
pub struct OutboxLocalDrainResult {
    pub signals: Vec<DrainedPresenceSignal>,
    pub posts: Vec<PendingPresencePost>,
}

#[derive(Debug)]
pub struct PendingPresencePost {
    path: PathBuf,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct PendingRuntimeEventPost {
    /// The durable file this event came from, if it came from one. Status read
    /// from a session's slot has no file to delete: the slot is the durable
    /// copy, and the next tick simply sends the newer value.
    path: Option<PathBuf>,
    event: Value,
}

impl PendingRuntimeEventPost {
    /// An event to deliver that owns no file.
    pub fn from_event(event: Value) -> Self {
        Self { path: None, event }
    }

    pub fn session_id(&self) -> String {
        text_field(self.event.get("session_id"))
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeEventPermanentRejection {
    pub(crate) session_id: String,
    pub(crate) status: u16,
}

#[derive(Debug, Default)]
pub(crate) struct RuntimeEventPostOutcome {
    pub(crate) sent: usize,
    pub(crate) kept: usize,
    pub(crate) permanent_rejections: Vec<RuntimeEventPermanentRejection>,
}

/// Is this event's phase one an adapter is allowed to ship?
///
/// Only `phase_signal` is constrained. A terminal or binding signal carries its
/// meaning in the payload and legitimately ships `finished`, which the contract
/// marks local-health-only.
fn runtime_event_phase_is_shippable(event: &Value) -> bool {
    if event.get("kind").and_then(Value::as_str) != Some("phase_signal") {
        return true;
    }
    match event.get("phase").and_then(Value::as_str) {
        None => true,
        Some(phase) => crate::managed_phase_contract::is_wire_phase(phase),
    }
}

/// Durably enqueue one runtime event for the daemon's shared retrying outbox.
/// Writers never POST directly: an atomic rename makes an event visible to the
/// drain loop only after its complete JSON payload reaches disk.
pub fn enqueue_runtime_event(dir: &Path, event: &Value) -> anyhow::Result<()> {
    enqueue_runtime_event_for_handoff(dir, event).map(|_| ())
}

/// Durably enqueue one runtime event and report whether a file was actually
/// created. Terminal claim retirement must not treat a fault-injected drop as a
/// successful handoff.
pub fn enqueue_runtime_event_for_handoff(dir: &Path, event: &Value) -> anyhow::Result<bool> {
    // The spill path drops too, or a fault-injected terminal would simply take
    // the durable route and arrive anyway.
    if crate::fault_injection::should_drop_runtime_event(event) {
        return Ok(false);
    }
    // Ingest rejects a phase_signal outside the contract, which dead-letters it.
    // Refuse at the producer instead, so the bug surfaces as a local error rather
    // than a 422 in production. This is deliberately an error and not a
    // debug_assert: the engine ships and tests in release, where debug assertions
    // are compiled out and the guard would never fire.
    if !runtime_event_phase_is_shippable(event) {
        anyhow::bail!("phase_signal carries a phase outside the managed phase contract: {event}");
    }
    std::fs::create_dir_all(dir)?;
    let bytes = serde_json::to_vec(event)?;
    let nonce = uuid::Uuid::new_v4();
    let temporary = dir.join(format!(".{nonce}.tmp"));
    let ready = dir.join(format!("{nonce}.json"));
    // Only lifecycle/control edges (binding, terminal, pause, wake, delegation)
    // pay for hardware F_FULLFSYNC durability; replaceable phase/progress
    // previews rely on atomic VFS rename so streaming tokens cannot stall Tokio.
    let critical = is_critical_runtime_event(event);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    file.write_all(&bytes)?;
    if critical {
        file.sync_all()?;
    }
    drop(file);
    std::fs::rename(&temporary, &ready)?;
    if critical {
        sync_directory(dir)?;
    }
    Ok(true)
}

/// Retry one exact terminal event retained in its claim and acknowledge it only
/// after its durable outbox handoff succeeds. A true result permits retirement.
pub fn retry_retained_terminal_event(
    registry: &crate::turn_claims::TurnClaimRegistry,
    outbox_dir: &Path,
    run_id: &str,
) -> anyhow::Result<bool> {
    let Some(event) = registry.pending_terminal_event(run_id)? else {
        return registry.terminal_event_handed_off(run_id);
    };
    if !enqueue_runtime_event_for_handoff(outbox_dir, &event)? {
        return Ok(false);
    }
    registry.mark_terminal_event_handed_off(run_id, &event)
}

pub fn retry_retained_invocation_close_event(
    registry: &crate::turn_claims::TurnClaimRegistry,
    outbox_dir: &Path,
    run_id: &str,
) -> anyhow::Result<bool> {
    let claim = registry.read(run_id)?;
    if claim.terminal_event.is_some()
        && !claim.terminal_event_handed_off
        && !retry_retained_terminal_event(registry, outbox_dir, run_id)?
    {
        return Ok(false);
    }
    if claim.invocation_close_event_handed_off {
        return Ok(true);
    }
    let Some(event) = claim.invocation_close_event else {
        return Ok(false);
    };
    // A closed invocation owns no pending work. The empty delegation snapshot
    // is derived from the retained close event and handed off with it, so a
    // replay restores both; its dedupe key makes a repeat harmless.
    if !enqueue_runtime_event_for_handoff(outbox_dir, &delegation_cleared_by(&event))? {
        return Ok(false);
    }
    if !enqueue_runtime_event_for_handoff(outbox_dir, &event)? {
        return Ok(false);
    }
    registry.mark_invocation_close_event_handed_off(run_id, &event)
}

/// The empty delegation snapshot that follows an `invocation_closed` event,
/// observed one nanosecond after it so it orders after any earlier snapshot.
pub(crate) fn delegation_cleared_by(close: &Value) -> Value {
    let observed_at = close
        .get("occurred_at")
        .and_then(Value::as_str)
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc))
        .unwrap_or_else(Utc::now)
        + chrono::Duration::nanoseconds(1);
    let observed_at = observed_at.to_rfc3339();
    let invocation_id = close
        .pointer("/payload/invocation_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut event = serde_json::Map::new();
    for key in [
        "runtime_key",
        "session_id",
        "thread_id",
        "run_id",
        "provider",
        "device_id",
        "source",
    ] {
        if let Some(value) = close.get(key) {
            event.insert(key.to_string(), value.clone());
        }
    }
    event.insert("kind".into(), Value::from("delegation_signal"));
    event.insert("occurred_at".into(), Value::from(observed_at.clone()));
    event.insert(
        "dedupe_key".into(),
        Value::from(format!("close:{invocation_id}:delegation")),
    );
    event.insert(
        "payload".into(),
        serde_json::json!({
            "delegation": {
                "count": 0,
                "kinds": {},
                "items": [],
                "recent_items": [],
                "observed_at": observed_at,
            }
        }),
    );
    Value::Object(event)
}

/// Commit a terminal fact/event into its claim, then hand the retained exact
/// event to the runtime outbox. The bool is safe-to-retire, not merely enqueue
/// success; failed writes leave the event pending in the claim for recovery.
pub fn retain_and_enqueue_terminal_event(
    registry: &crate::turn_claims::TurnClaimRegistry,
    outbox_dir: &Path,
    run_id: &str,
    terminal_state: &str,
    error: Option<String>,
    event: Value,
) -> anyhow::Result<(Option<Value>, bool)> {
    let retained = registry.mark_terminal_with_event(run_id, terminal_state, error, event)?;
    let safe_to_retire = match retry_retained_terminal_event(registry, outbox_dir, run_id) {
        Ok(safe_to_retire) => safe_to_retire,
        Err(error) => {
            tracing::warn!(%error, run_id, "Failed to hand off retained terminal event");
            false
        }
    };
    Ok((retained, safe_to_retire))
}

/// Drain all ready presence events from the outbox directory.
///
/// Returns `(sent, kept)`:
/// - `sent`: number of events successfully POSTed (files deleted)
/// - `kept`: number of files kept for retry (POST failed)
#[cfg_attr(not(test), allow(dead_code))]
pub async fn drain_outbox(dir: &Path, client: &ShipperClient) -> (usize, usize) {
    let result = drain_outbox_impl(dir, client, None, false).await;
    (result.sent, result.kept)
}

/// Same as `drain_outbox`, but also mirrors the latest coalesced phase into
/// the local agent DB so local-health can render accurate per-session phase.
#[cfg_attr(not(test), allow(dead_code))]
pub async fn drain_outbox_with_local_state(
    dir: &Path,
    client: &ShipperClient,
    db_path: Option<&Path>,
) -> (usize, usize) {
    let result = drain_outbox_impl(dir, client, db_path, true).await;
    (result.sent, result.kept)
}

/// Drain outbox files and return locally valid phase signals so the daemon can
/// schedule transcript catch-up work for the same sessions. Signals are returned
/// even when the presence POST fails because transcript shipping is local truth
/// and should not depend on the runtime accepting a presence update first.
#[cfg_attr(not(test), allow(dead_code))]
pub async fn drain_outbox_with_local_state_result(
    dir: &Path,
    client: &ShipperClient,
    db_path: Option<&Path>,
) -> OutboxDrainResult {
    drain_outbox_impl(dir, client, db_path, true).await
}

async fn drain_outbox_impl(
    dir: &Path,
    client: &ShipperClient,
    db_path: Option<&Path>,
    persist_local_state: bool,
) -> OutboxDrainResult {
    let local = collect_outbox_impl(dir, db_path, persist_local_state);
    let (sent, kept) = post_pending_presence_files(client, local.posts).await;
    OutboxDrainResult {
        sent,
        kept,
        signals: local.signals,
    }
}

pub fn collect_outbox_with_local_state_result(
    dir: &Path,
    db_path: Option<&Path>,
) -> OutboxLocalDrainResult {
    collect_outbox_impl(dir, db_path, true)
}

fn collect_outbox_impl(
    dir: &Path,
    db_path: Option<&Path>,
    persist_local_state: bool,
) -> OutboxLocalDrainResult {
    // Nothing to do if outbox doesn't exist yet.
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return OutboxLocalDrainResult::default(),
    };

    let now = SystemTime::now();
    // session_id → latest ordinary presence observation — newest state wins
    let mut by_session: HashMap<String, PendingPresenceFile> = HashMap::new();
    // Registry-bearing observations have a longer, independent lifetime.
    // Keep one newest snapshot per provider/session/run so a run transition
    // cannot make the reducer miss either side of its fence.
    let mut delegation_by_session_run: HashMap<
        (String, String, Option<String>),
        PendingPresenceFile,
    > = HashMap::new();
    let mut delegation_paths = HashSet::new();
    // Partial lifecycle edges: completion (`remove`) and snapshot-bearing
    // callbacks are retained verbatim; pure child `observe` updates coalesce
    // to the newest progress per (provider, session, run, agent).
    let mut delegation_updates: Vec<PendingPresenceFile> = Vec::new();
    let mut delegation_observe_by_agent: HashMap<
        (String, String, Option<String>, String),
        PendingPresenceFile,
    > = HashMap::new();
    let mut delegation_sync_agents_by_session_run: HashMap<
        (String, String, Option<String>),
        PendingPresenceFile,
    > = HashMap::new();
    let mut metadata_by_session_kind: HashMap<(String, String, &'static str), PendingPresenceFile> =
        HashMap::new();
    let mut metadata_paths = HashSet::new();
    // Local phase observations are durable evidence for the engine's own
    // health projection. Keep them separate: they must reach SQLite but never
    // become hosted presence traffic.
    let mut local_phase_by_session: HashMap<String, PendingPresenceFile> = HashMap::new();
    // Binding intents are durable until the daemon has persisted them. Do not
    // let presence coalescing discard an older managed observation whose
    // transcript path is the only durable identity we have.
    let mut managed_binding_paths = HashSet::new();
    let mut managed_binding_payloads = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();

        // Skip non-JSON and in-progress tmp files (start with '.')
        let file_name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_owned(),
            None => continue,
        };
        if !file_name.ends_with(".json") || file_name.starts_with('.') {
            // Prune stale dot-files (orphaned atomic-write temps) — they will never
            // be renamed to prs.*.json and would otherwise accumulate forever.
            if file_name.starts_with('.') {
                if let Ok(meta) = entry.metadata() {
                    if let Ok(modified) = meta.modified() {
                        if let Ok(age) = now.duration_since(modified) {
                            if age > Duration::from_secs(STALE_SECS) {
                                let _ = std::fs::remove_file(&path);
                            }
                        }
                    }
                }
            }
            continue;
        }

        // Read and validate JSON.
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(_) => continue, // file disappeared between read_dir and read
        };
        let bytes = reattribute_inherited_antigravity_worker(bytes);
        let payload: PresenceOutboxPayload = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => {
                // Malformed JSON — delete to avoid indefinite retry.
                let _ = std::fs::remove_file(&path);
                continue;
            }
        };

        // Must have a non-empty session_id.
        let sid = payload.session_id.trim().to_string();
        if sid.is_empty() {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let state = payload.state.as_deref().unwrap_or_default().trim();
        let managed_binding_required = is_managed_binding_payload(&payload);
        let delegation_required = has_delegation_snapshot(&payload);
        let update_required = payload
            .delegation_update
            .as_ref()
            .is_some_and(Value::is_object);
        let metadata_kind = session_metadata_kind(&payload);
        let metadata_required = metadata_kind.is_some();
        if state.is_empty() && !delegation_required && !update_required && !metadata_required {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        // Presence is ephemeral, but a managed transcript binding and a
        // registry snapshot are durable identity/state evidence. Keep either
        // intent through daemon outages so the first healthy collector can
        // persist or post it before deleting.
        if let Ok(meta) = entry.metadata() {
            if let Ok(modified) = meta.modified() {
                if let Ok(age) = now.duration_since(modified) {
                    if age > Duration::from_secs(STALE_SECS)
                        && !managed_binding_required
                        && !delegation_required
                        && !update_required
                        && !metadata_required
                    {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                }
            }
        }

        if managed_binding_required {
            managed_binding_paths.insert(path.clone());
            managed_binding_payloads.push((path.clone(), payload.clone()));
        }
        let observed_at = observed_at_for_payload(&payload, &entry, now);
        let next_file = PendingPresenceFile {
            path: path.clone(),
            bytes,
            payload,
            observed_at,
        };

        if update_required {
            let sync_agents = !delegation_required
                && next_file
                    .payload
                    .delegation_update
                    .as_ref()
                    .is_some_and(|u| {
                        u.get("operation").and_then(Value::as_str) == Some("sync_agents")
                    });
            let pure_observe_agent = if !delegation_required {
                next_file
                    .payload
                    .delegation_update
                    .as_ref()
                    .filter(|u| {
                        u.get("operation").and_then(Value::as_str) == Some("observe")
                            && matches!(
                                u.get("source_event").and_then(Value::as_str),
                                Some("PreToolUse" | "PostToolUse" | "PostToolUseFailure")
                            )
                    })
                    .and_then(|u| u.get("source_agent_id").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
            } else {
                None
            };
            if sync_agents {
                let key = (
                    normalize_provider(next_file.payload.provider.as_deref()).to_string(),
                    sid.clone(),
                    next_file.payload.run_id.clone(),
                );
                match delegation_sync_agents_by_session_run.get(&key) {
                    Some(existing) => {
                        let existing_meta = session_metadata_kind(&existing.payload);
                        if next_file.observed_at >= existing.observed_at {
                            let metadata_safe_to_drop =
                                existing_meta.is_none() || existing_meta == metadata_kind;
                            if metadata_safe_to_drop {
                                if !managed_binding_paths.contains(&existing.path) {
                                    let _ = std::fs::remove_file(&existing.path);
                                }
                            } else {
                                delegation_updates.push(existing.clone());
                            }
                            delegation_sync_agents_by_session_run.insert(key, next_file);
                        } else {
                            let metadata_safe_to_drop =
                                metadata_kind.is_none() || metadata_kind == existing_meta;
                            if metadata_safe_to_drop {
                                if !managed_binding_paths.contains(&path) {
                                    let _ = std::fs::remove_file(&path);
                                }
                            } else {
                                delegation_updates.push(next_file);
                            }
                        }
                    }
                    None => {
                        delegation_sync_agents_by_session_run.insert(key, next_file);
                    }
                }
            } else if let Some(agent_id) = pure_observe_agent {
                let key = (
                    normalize_provider(next_file.payload.provider.as_deref()).to_string(),
                    sid.clone(),
                    next_file.payload.run_id.clone(),
                    agent_id,
                );
                match delegation_observe_by_agent.get(&key) {
                    Some(existing) => {
                        if next_file.observed_at >= existing.observed_at {
                            if !managed_binding_paths.contains(&existing.path) {
                                let _ = std::fs::remove_file(&existing.path);
                            }
                            delegation_observe_by_agent.insert(key, next_file);
                        } else if !managed_binding_paths.contains(&path) {
                            let _ = std::fs::remove_file(&path);
                        }
                    }
                    None => {
                        delegation_observe_by_agent.insert(key, next_file);
                    }
                }
            } else {
                // A callback can carry a full snapshot and an exact completion
                // edge together. Retain the whole source observation: coalescing
                // the snapshot must never discard that nonreplaceable edge.
                delegation_updates.push(next_file);
            }
            continue;
        }
        if delegation_required {
            delegation_paths.insert(path.clone());
            let delegation_key = (
                normalize_provider(next_file.payload.provider.as_deref()).to_string(),
                sid.clone(),
                next_file.payload.run_id.clone(),
            );
            let next_registry_at = delegation_observed_at(&next_file);
            let replace = delegation_by_session_run
                .get(&delegation_key)
                .map(|existing| next_registry_at > delegation_observed_at(existing))
                .unwrap_or(true);
            if replace {
                delegation_by_session_run.insert(delegation_key, next_file.clone());
            }
        }
        if let Some(kind) = metadata_kind {
            if !delegation_required {
                metadata_paths.insert(path.clone());
                let key = (
                    normalize_provider(next_file.payload.provider.as_deref()).to_string(),
                    sid.clone(),
                    kind,
                );
                let replace = metadata_by_session_kind
                    .get(&key)
                    .map(|existing| next_file.observed_at > existing.observed_at)
                    .unwrap_or(true);
                if replace {
                    metadata_by_session_kind.insert(key, next_file.clone());
                }
            }
        }
        if next_file
            .payload
            .state
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
        {
            continue;
        }

        if next_file.payload.local_only {
            match local_phase_by_session.get(&sid) {
                Some(existing) => {
                    if next_file.observed_at > existing.observed_at {
                        let _ = std::fs::remove_file(&existing.path);
                        local_phase_by_session.insert(sid, next_file);
                    } else {
                        let _ = std::fs::remove_file(&path);
                    }
                }
                None => {
                    local_phase_by_session.insert(sid, next_file);
                }
            }
            continue;
        }

        match by_session.get(&sid) {
            Some(existing) => {
                if next_file.observed_at > existing.observed_at {
                    if !managed_binding_paths.contains(&existing.path)
                        && !has_delegation_snapshot(&existing.payload)
                        && !metadata_paths.contains(&existing.path)
                    {
                        let _ = std::fs::remove_file(&existing.path);
                    }
                    by_session.insert(sid, next_file);
                } else {
                    if !managed_binding_paths.contains(&path)
                        && !delegation_required
                        && !metadata_required
                    {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
            None => {
                by_session.insert(sid, next_file);
            }
        }
    }

    let mut result = OutboxLocalDrainResult::default();
    let mut local_state = LocalStatePass::default();
    let local_phase_conn = if persist_local_state
        && (!by_session.is_empty()
            || !local_phase_by_session.is_empty()
            || !delegation_by_session_run.is_empty()
            || !delegation_updates.is_empty()
            || !delegation_observe_by_agent.is_empty()
            || !delegation_sync_agents_by_session_run.is_empty()
            || !metadata_by_session_kind.is_empty())
    {
        match crate::state::db::resolve_db_path(db_path)
            .and_then(|path| crate::state::db::open_connection(&path))
        {
            Ok(conn) => Some(conn),
            Err(err) => {
                local_state.fail("open", &err);
                None
            }
        }
    } else {
        None
    };

    let persisted_binding_paths = match local_phase_conn.as_ref() {
        Some(conn) => persist_managed_bindings(&managed_binding_payloads, conn, &mut local_state),
        None => HashSet::new(),
    };
    let mut persisted_local_phase_paths = HashSet::new();
    if let Some(conn) = local_phase_conn.as_ref() {
        for pending in local_phase_by_session.values() {
            let payload = &pending.payload;
            let provider = normalize_provider(payload.provider.as_deref());
            let source = payload
                .phase_source
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| PhaseSource::for_hook_provider(provider).as_str());
            let signal = SessionPhaseSignal {
                session_id: payload.session_id.trim().to_string(),
                provider: provider.to_string(),
                phase: payload
                    .state
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                tool_name: payload.tool_name.clone(),
                source: source.to_string(),
                observed_at: pending.observed_at,
                run_id: payload.run_id.clone(),
            };
            match SessionPhaseStore::new(conn).record(&signal) {
                Ok(_) => {
                    persisted_local_phase_paths.insert(pending.path.clone());
                }
                Err(err) => local_state.fail("local_only_phase", &err),
            }
        }
    }
    for path in persisted_local_phase_paths {
        let _ = std::fs::remove_file(path);
    }

    let mut selected_paths: HashSet<PathBuf> = by_session
        .values()
        .map(|pending| pending.path.clone())
        .collect();
    selected_paths.extend(
        delegation_by_session_run
            .values()
            .map(|pending| pending.path.clone()),
    );
    selected_paths.extend(
        delegation_updates
            .iter()
            .chain(delegation_observe_by_agent.values())
            .chain(delegation_sync_agents_by_session_run.values())
            .chain(metadata_by_session_kind.values())
            .map(|pending| pending.path.clone()),
    );
    for path in persisted_binding_paths.difference(&selected_paths) {
        let _ = std::fs::remove_file(path);
    }
    // Keep only the newest registry snapshot per session/run. Its original
    // observed_at remains in the bytes; retries never manufacture a new clock.
    for path in delegation_paths.difference(&selected_paths) {
        if !managed_binding_paths.contains(path) {
            let _ = std::fs::remove_file(path);
        }
    }
    for path in metadata_paths.difference(&selected_paths) {
        if !managed_binding_paths.contains(path) && !delegation_paths.contains(path) {
            let _ = std::fs::remove_file(path);
        }
    }

    // One process inventory for the whole drain, collected only if a payload
    // actually needs a process lookup.
    let mut drain_process_facts: Option<HashMap<u32, crate::process_identity::ProcessFact>> = None;
    let ordinary_paths: HashSet<PathBuf> = by_session
        .values()
        .map(|pending| pending.path.clone())
        .collect();
    let mut seen_selected_paths = ordinary_paths.clone();
    let mut selected_presence: Vec<PendingPresenceFile> = by_session.into_values().collect();
    for pending in delegation_by_session_run
        .into_values()
        .chain(metadata_by_session_kind.into_values())
    {
        if seen_selected_paths.insert(pending.path.clone()) {
            selected_presence.push(pending);
        }
    }
    selected_presence.extend(delegation_updates);
    selected_presence.extend(delegation_observe_by_agent.into_values());
    selected_presence.extend(delegation_sync_agents_by_session_run.into_values());
    selected_presence.sort_by_key(|pending| pending.observed_at);
    for pending in selected_presence {
        let PendingPresenceFile {
            path,
            bytes,
            payload,
            observed_at,
        } = pending;
        let provider = normalize_provider(payload.provider.as_deref()).to_string();
        let session_id = payload.session_id.trim().to_string();
        let phase = payload
            .state
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_string();
        let transcript_path = normalize_transcript_path(payload.transcript_path.as_deref());

        let managed_binding_required = is_managed_binding_payload(&payload);
        let binding_persisted = persisted_binding_paths.contains(&path);
        if managed_binding_required && !binding_persisted {
            // Kept on disk for the next pass; counted in the pass summary.
            local_state.deferred_bindings += 1;
            continue;
        }

        if !phase.is_empty() {
            result.signals.push(DrainedPresenceSignal {
                session_id: session_id.clone(),
                provider: provider.clone(),
                phase: phase.clone(),
                observed_at,
                transcript_path,
            });
        }
        result.posts.push(PendingPresencePost { path, bytes });

        if let Some(conn) = local_phase_conn.as_ref().filter(|_| !phase.is_empty()) {
            let signal = SessionPhaseSignal {
                session_id: session_id.clone(),
                provider: provider.clone(),
                phase: phase.clone(),
                tool_name: payload.tool_name.clone(),
                source: PhaseSource::for_hook_provider(&provider)
                    .as_str()
                    .to_string(),
                observed_at,
                run_id: payload.run_id.clone(),
            };
            if let Err(err) = SessionPhaseStore::new(conn).record(&signal) {
                local_state.fail("phase", &err);
            }
            if let Some(binding_signal) = unmanaged_binding_signal_for_payload(
                &payload,
                &provider,
                &session_id,
                observed_at,
                &mut drain_process_facts,
            ) {
                if let Err(err) = UnmanagedProcessBindingStore::new(conn).record(&binding_signal) {
                    local_state.fail("unmanaged_binding", &err);
                }
            }
        }
    }

    // A drain without local state (the one-shot CLI path) never persists
    // bindings; its held-back intents wait for the daemon and are not a fault.
    if persist_local_state {
        local_state.report(local_phase_conn.is_some());
    }
    result
}

pub async fn post_pending_presence_files(
    client: &ShipperClient,
    posts: Vec<PendingPresencePost>,
) -> (usize, usize) {
    post_pending_presence_files_with_timeout(client, posts, PRESENCE_POST_TIMEOUT).await
}

/// Kinds whose delivery no later event can restate.
const CRITICAL_RUNTIME_EVENT_KINDS: [&str; 7] = [
    "wake_signal",
    "delegation_signal",
    "invocation_closed",
    "terminal_signal",
    "binding_signal",
    "pause_request",
    "pause_resolution",
];

/// Identity of a *repeated statement*: the whole event minus the fields that
/// only say when it was said.
///
/// Reducing status in the Machine Agent is only safe when it cannot change
/// meaning, and the Machine Agent does not know the Runtime Host's reducer
/// branches. Three review rounds established that the hard way: keying on
/// session and run dropped pause resolutions; adding the phase value still
/// dropped lease refreshes; adding source and provider still collapsed two
/// tool previews in one turn. Any key short of the event itself is a bet that
/// the client knows which differences matter.
///
/// So the rule is the one that needs no such knowledge: two status events
/// collapse only when every field except `occurred_at` and the timestamped
/// `dedupe_key` is identical. Then keeping the newest cannot lose a
/// distinction the server would have acted on, because there is none. During
/// the 2026-09-17 flood 9,382 of a session's 9,394 queued events were
/// byte-identical `thinking` repeats, so this still collapses the incident by
/// three orders of magnitude.
///
/// Semantic reduction — knowing that one preview supersedes another — belongs
/// to the producer, which does know its own meaning (see `status_slot.rs`).
///
/// Rejected while draining the 2026-09-17 backlog (446k files cleared in about
/// 14 minutes with producers still running, ~11k files/s across 8 workers
/// against ~42/s before): moving the outbox aside (strands a record
/// mid-rename), coalescing by session (drops transitions the server acts on),
/// treating an unreadable file size as worst case (dead-lettered ~3,900 live
/// events; the real cause was a concurrent removal), and a single-threaded 50k
/// cap (could not outrun the producer).
fn duplicate_statement_key(event: &Value) -> Option<String> {
    let kind = event.get("kind").and_then(Value::as_str)?;
    if !matches!(kind, "phase_signal" | "progress_signal") {
        return None;
    }
    let mut normalized = event.clone();
    let object = normalized.as_object_mut()?;
    object.remove("occurred_at");
    object.remove("dedupe_key");
    // serde_json maps are ordered, so this is canonical for equal content.
    serde_json::to_string(&normalized).ok()
}

/// Dispose of a file too large to deliver, without reading it into memory.
///
/// A record no later event can restate is never dropped for being large: it
/// stays exactly where it is and says so, because a record that cannot be
/// delivered is still evidence, and the size limit here is the Machine
/// Agent's own, not a Runtime Host contract. Replaceable status is different:
/// a newer sample is already on its way, so the oversized copy goes to
/// dead-letter where it remains inspectable.
fn handle_oversized_runtime_event(path: &Path, file_bytes: usize) {
    // Reading only the head keeps this bounded even for a pathological file.
    let head = read_file_prefix(path, 4096).unwrap_or_default();
    let critical = CRITICAL_RUNTIME_EVENT_KINDS
        .iter()
        .any(|kind| head.contains(&format!("\"kind\":\"{kind}\"")));
    if critical {
        tracing::warn!(
            path = %path.display(),
            bytes = file_bytes,
            "Oversized runtime record retained: too large to deliver, too important to drop"
        );
        return;
    }
    // A file that has since disappeared is not a poison payload.
    if !path.exists() {
        return;
    }
    let post = PendingRuntimeEventPost {
        path: Some(path.to_path_buf()),
        event: Value::Null,
    };
    match write_runtime_event_dead_letter(
        &post,
        413,
        &format!("runtime event exceeds {RUNTIME_EVENT_MAX_FILE_BYTES} bytes"),
        "oversized runtime event",
    ) {
        Ok(dead_letter) => tracing::error!(
            source = %path.display(),
            dead_letter = %dead_letter.display(),
            bytes = file_bytes,
            "Oversized runtime status dead-lettered"
        ),
        Err(error) => tracing::warn!(
            source = %path.display(),
            error = %error,
            "Oversized runtime status could not be dead-lettered"
        ),
    }
}

fn read_file_prefix(path: &Path, limit: usize) -> Option<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buffer = vec![0u8; limit];
    let read = file.read(&mut buffer).ok()?;
    buffer.truncate(read);
    Some(String::from_utf8_lossy(&buffer).into_owned())
}

fn progress_sequence(event: &Value) -> u64 {
    event
        .get("payload")
        .and_then(|payload| payload.get("seq"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn is_critical_runtime_event(event: &Value) -> bool {
    event
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|kind| CRITICAL_RUNTIME_EVENT_KINDS.contains(&kind))
}

/// Remove the durable file behind a post, if it has one. Status sent from a
/// session's slot owns no file.
fn remove_post_file(post: &PendingRuntimeEventPost) -> bool {
    post.path
        .as_ref()
        .map(|path| std::fs::remove_file(path).is_ok())
        .unwrap_or(false)
}

fn post_path_display(post: &PendingRuntimeEventPost) -> String {
    post.path
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "<status slot>".to_string())
}
const RUNTIME_EVENT_RESPONSE_LOG_CHARS: usize = 1024;

/// Keep rejection diagnostics useful without allowing an untrusted response to
/// flood or structure the daemon log.
fn safe_response_body(body: &str) -> String {
    let mut safe: String = body
        .chars()
        .take(RUNTIME_EVENT_RESPONSE_LOG_CHARS)
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    if body.chars().nth(RUNTIME_EVENT_RESPONSE_LOG_CHARS).is_some() {
        safe.push('…');
    }
    safe
}

fn text_field(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn occurred_at_utc(event: &Value) -> Option<DateTime<Utc>> {
    event
        .get("occurred_at")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_utc)
}

/// One collection pass: the posts to send and the queue age/count observed
/// from the same file reads used to build those posts.
pub struct RuntimeEventCollection {
    pub rejected_count: usize,
    pub deferred_count: usize,
    pub posts: Vec<PendingRuntimeEventPost>,
    /// Number of valid event objects read during this pass.
    pub inspected_count: usize,
    /// Files that remain represented after in-pass duplicate reduction.
    pub pending_count: usize,
    /// True when the pass hit a cap or skipped a file it could not measure.
    pub pending_count_is_lower_bound: bool,
    /// When the oldest file still waiting after this pass was enqueued (its
    /// mtime); a copy the pass superseded and removed does not count. In
    /// health nothing waits longer than a POST; in a stall the same files are
    /// read pass after pass and this only gets older. Enqueue time, not
    /// `occurred_at`: an event observed long ago and queued just now has not
    /// waited.
    pub oldest_pending_at: Option<DateTime<Utc>>,
    /// None means the directory could not be opened for this pass.
    pub observed_at: Option<DateTime<Utc>>,
    pub saturated: bool,
}

struct ReducedRuntimeEvents {
    critical: Vec<PendingRuntimeEventPost>,
    durable: Vec<PendingRuntimeEventPost>,
    repeated: HashMap<
        String,
        (
            Option<DateTime<Utc>>,
            PendingRuntimeEventPost,
            Option<SystemTime>,
        ),
    >,
    inspected: usize,
    discarded: usize,
    measurement_is_lower_bound: bool,
    measurement_available: bool,
    /// Enqueue time of the oldest file still waiting when the pass ends; a
    /// copy this pass superseded and removed no longer counts.
    oldest_enqueued_at: Option<SystemTime>,
    saturated: bool,
}

/// Read ready runtime events, keeping the newest of each repeated statement
/// and deleting the copies it supersedes.
///
/// Re-sending a status observation that a later identical one has already
/// replaced cannot improve served truth. During the 2026-09-17 flood that was
/// the whole reason current truth never arrived: 250k queued observations at
/// ~66 events/s is hours of transmission for state the next tick restates.
fn reduce_ready_runtime_events(
    dir: &Path,
    entry_limit: usize,
    byte_limit: usize,
) -> ReducedRuntimeEvents {
    let mut reduced = ReducedRuntimeEvents {
        critical: Vec::new(),
        durable: Vec::new(),
        repeated: HashMap::new(),
        inspected: 0,
        discarded: 0,
        saturated: false,
        measurement_is_lower_bound: false,
        measurement_available: false,
        oldest_enqueued_at: None,
    };
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => {
            reduced.measurement_is_lower_bound = true;
            return reduced;
        }
    };
    reduced.measurement_available = true;

    let now = SystemTime::now();
    let mut entries_seen = 0usize;
    let mut bytes_held = 0usize;

    for entry in entries {
        let Ok(entry) = entry else {
            reduced.measurement_is_lower_bound = true;
            continue;
        };
        // The cap counts directory entries, not matches: a directory full of
        // skipped names is exactly as expensive to walk as a directory full of
        // ready ones.
        if entries_seen >= entry_limit {
            reduced.saturated = true;
            break;
        }
        entries_seen += 1;
        let path = entry.path();
        let file_name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_owned(),
            None => continue,
        };
        if !file_name.ends_with(".json") || file_name.starts_with('.') {
            // The dead-letter directory lives here too. Pruning targets stale
            // temp files, and remove_file on a directory merely fails, but say
            // so rather than relying on that.
            if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                prune_stale_dot_file(&entry, &path, now);
            }
            continue;
        }

        // Decide on size before reading anything, including the first file of
        // a pass: a budget enforced after the read is not a budget.
        //
        // A size that cannot be read means the entry is gone, not that it is
        // enormous. The sweep and the live pass walk this directory at the
        // same time by design, so losing a race with a removal is ordinary.
        // Treating that as an oversized payload sent real status events to
        // dead-letter on `cinder` within a minute of deploying it.
        let (file_bytes, enqueued_at) = match entry.metadata() {
            Ok(meta) => (meta.len() as usize, meta.modified().ok()),
            Err(_) => {
                reduced.measurement_is_lower_bound = true;
                continue;
            }
        };
        if file_bytes > RUNTIME_EVENT_MAX_FILE_BYTES {
            reduced.measurement_is_lower_bound = true;
            // A critical record stays where it is, still waiting.
            note_waiting_since(&mut reduced.oldest_enqueued_at, enqueued_at);
            handle_oversized_runtime_event(&path, file_bytes);
            continue;
        }
        if bytes_held > 0 && bytes_held.saturating_add(file_bytes) > byte_limit {
            reduced.saturated = true;
            break;
        }
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(_) => {
                reduced.measurement_is_lower_bound = true;
                continue;
            }
        };
        let event: Value = match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) if value.is_object() => value,
            Ok(_) | Err(_) => {
                let _ = std::fs::remove_file(&path);
                continue;
            }
        };
        reduced.inspected += 1;
        bytes_held = bytes_held.saturating_add(bytes.len());

        let Some(key) = duplicate_statement_key(&event) else {
            let post = PendingRuntimeEventPost {
                path: Some(path),
                event,
            };
            note_waiting_since(&mut reduced.oldest_enqueued_at, enqueued_at);
            if is_critical_runtime_event(&post.event) {
                reduced.critical.push(post);
            } else {
                reduced.durable.push(post);
            }
            continue;
        };
        let occurred_at = occurred_at_utc(&event);
        let candidate = PendingRuntimeEventPost {
            path: Some(path),
            event,
        };
        match reduced.repeated.get(&key) {
            Some((existing_at, _, _)) if *existing_at >= occurred_at => {
                // Count removals, not attempts: "this pass made progress" is
                // what stops the sweep rescheduling itself forever, so a
                // failed removal must not look like progress.
                if remove_post_file(&candidate) {
                    reduced.discarded += 1;
                } else {
                    note_waiting_since(&mut reduced.oldest_enqueued_at, enqueued_at);
                }
            }
            Some((_, existing, existing_enqueued_at)) => {
                if remove_post_file(existing) {
                    reduced.discarded += 1;
                } else {
                    let still_waiting = *existing_enqueued_at;
                    note_waiting_since(&mut reduced.oldest_enqueued_at, still_waiting);
                }
                reduced
                    .repeated
                    .insert(key, (occurred_at, candidate, enqueued_at));
            }
            None => {
                reduced
                    .repeated
                    .insert(key, (occurred_at, candidate, enqueued_at));
            }
        }
    }
    for (_, _, enqueued_at) in reduced.repeated.values() {
        note_waiting_since(&mut reduced.oldest_enqueued_at, *enqueued_at);
    }
    reduced
}

fn note_waiting_since(oldest: &mut Option<SystemTime>, enqueued_at: Option<SystemTime>) {
    if let Some(enqueued_at) = enqueued_at {
        if oldest.is_none_or(|current| enqueued_at < current) {
            *oldest = Some(enqueued_at);
        }
    }
}

pub fn collect_runtime_event_outbox(dir: &Path) -> Vec<PendingRuntimeEventPost> {
    collect_runtime_event_outbox_pass(dir).posts
}

// Hooks and old processes can only deposit files. Import before unlink so
// even a crash between those operations replays the same journal identity.
pub fn collect_for_replication(
    dir: &Path,
) -> (
    RuntimeEventCollection,
    Vec<crate::execution_journal::Record>,
) {
    let mut pass = collect_runtime_event_outbox_pass(dir);
    let root = crate::execution_journal::root(dir);
    let mut durable = Vec::new();
    pass.posts.retain(|post| {
        if crate::execution_journal::durable(&post.event) {
            durable.push(post.clone());
            false
        } else {
            true
        }
    });
    if !durable.is_empty() {
        let events: Vec<_> = durable.iter().map(|p| p.event.clone()).collect();
        match crate::execution_journal::append(&root, &events) {
            Ok(()) => {
                for post in &durable {
                    if remove_post_file(post) {
                        pass.pending_count = pass.pending_count.saturating_sub(1);
                    }
                }
            }
            Err(error) => {
                warn!(%error,"Cannot commit execution inbox");
                pass.pending_count_is_lower_bound = true;
            }
        }
    }
    let records = match crate::execution_journal::pending(&root, None) {
        Ok(batch) => {
            pass.pending_count += batch.count;
            pass.observed_at = Some(Utc::now());
            pass.deferred_count = batch.deferred;
            pass.rejected_count = batch.rejected;
            pass.inspected_count += batch.records.len();
            pass.oldest_pending_at = pass.oldest_pending_at.into_iter().chain(batch.oldest).min();
            batch.records
        }
        Err(error) => {
            warn!(%error,"Cannot read execution journal");
            pass.pending_count_is_lower_bound = true;
            Vec::new()
        }
    };
    (pass, records)
}

pub fn collect_runtime_event_outbox_pass(dir: &Path) -> RuntimeEventCollection {
    collect_runtime_event_outbox_bounded(
        dir,
        RUNTIME_EVENT_COLLECT_LIMIT,
        RUNTIME_EVENT_COLLECT_BYTES,
        RUNTIME_EVENT_POST_LIMIT,
    )
}

fn collect_runtime_event_outbox_bounded(
    dir: &Path,
    entry_limit: usize,
    byte_limit: usize,
    post_limit: usize,
) -> RuntimeEventCollection {
    let reduced = reduce_ready_runtime_events(dir, entry_limit, byte_limit);
    let inspected_count = reduced.inspected;
    let pending_count = reduced.inspected.saturating_sub(reduced.discarded);
    let pending_count_is_lower_bound = reduced.saturated || reduced.measurement_is_lower_bound;
    let observed_at = reduced.measurement_available.then(Utc::now);
    let oldest_pending_at = reduced.oldest_enqueued_at.map(DateTime::<Utc>::from);
    let saturated = reduced.saturated;
    let mut critical = reduced.critical;
    let mut durable = reduced.durable;
    let mut repeated: Vec<PendingRuntimeEventPost> = reduced
        .repeated
        .into_values()
        .map(|(_, post, _)| post)
        .collect();
    sort_by_observation(&mut critical);
    sort_by_observation(&mut durable);
    sort_by_observation(&mut repeated);

    // A terminal, binding, or interaction record is the one thing no later
    // event can restate, so it takes the batch first. Status fills what is
    // left: it will be restated in 100ms anyway.
    let mut posts = critical;
    posts.truncate(post_limit);
    let remaining = post_limit.saturating_sub(posts.len());
    let status_reserve = remaining / 2;
    let durable_budget = remaining.saturating_sub(status_reserve.min(repeated.len()));
    durable.truncate(durable_budget);
    posts.extend(durable);
    let status_budget = post_limit.saturating_sub(posts.len());
    repeated.truncate(status_budget);
    posts.extend(repeated);
    // Priority has to survive the batch, not just the selection: the POST
    // worker sends this vector in serial chunks, so a critical record placed
    // chronologically can still ride in the last chunk. Ordering critical
    // records first costs nothing semantically — a status observation older
    // than a delivered terminal is exactly what the Runtime Host discards
    // anyway — while chronology still holds among everything else.
    posts.sort_by(|left, right| {
        is_critical_runtime_event(&right.event)
            .cmp(&is_critical_runtime_event(&left.event))
            .then_with(|| observation_order(left).cmp(&observation_order(right)))
    });
    RuntimeEventCollection {
        rejected_count: 0,
        deferred_count: 0,
        posts,
        inspected_count,
        pending_count,
        pending_count_is_lower_bound,
        oldest_pending_at,
        observed_at,
        saturated,
    }
}

/// A session's own order must hold across the batch boundary, and file
/// enumeration is uuid order, which is no order at all. Observation time is
/// what the Runtime Host compares; the remaining keys only make equal-time
/// batches deterministic rather than dependent on map iteration order.
fn sort_by_observation(posts: &mut [PendingRuntimeEventPost]) {
    posts.sort_by_key(observation_order);
}

/// Observation time first — it is what the Runtime Host compares — then keys
/// that only make an equal-time batch deterministic instead of dependent on
/// map iteration order. An event with no parseable time sorts last rather
/// than silently ahead of everything.
fn observation_order(
    post: &PendingRuntimeEventPost,
) -> (bool, Option<DateTime<Utc>>, String, String, u64, String) {
    let observed_at = occurred_at_utc(&post.event);
    (
        observed_at.is_none(),
        observed_at,
        text_field(post.event.get("session_id")),
        text_field(post.event.get("kind")),
        progress_sequence(&post.event),
        text_field(post.event.get("dedupe_key")),
    )
}

/// Outcome of one in-place sweep of a flooded runtime outbox.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeOutboxSweep {
    pub inspected: usize,
    pub discarded: usize,
    /// The sweep hit its own cap, so more superseded status remains.
    pub more: bool,
}

/// Reduce a flooded outbox to current status in place.
///
/// In place, deliberately: the producer's durable enqueue is write temp file,
/// fsync, rename into the same directory. Moving the directory aside between
/// those steps would strand a completed terminal or binding record in an
/// orphaned directory. Nothing here moves, renames, or removes a directory;
/// the only deletions are files this sweep has read and found superseded by a
/// newer observation of the same statement.
pub fn sweep_runtime_event_outbox(dir: &Path, _entry_limit: usize) -> RuntimeOutboxSweep {
    sweep_runtime_event_outbox_with_workers(dir, RUNTIME_EVENT_SWEEP_WORKERS)
}

/// Reduce the whole directory, using the device rather than a tick budget.
///
/// The first version of this ran inside the 100ms collection tick with a
/// 50k-entry cap and one thread. On `cinder` it cleared about 42 files a
/// second against a producer writing 50, which is not a recovery, it is a
/// slower kind of flood. The device measured 2,400 reads and 2,900 unlinks a
/// second single-threaded and far more in parallel, so the cap was the whole
/// problem: a sweep that cannot outrun its producer never converges.
///
/// The pass now streams the directory, hashes each statement, and lets a small
/// pool of workers read and remove in parallel. Memory stays bounded because
/// only a 64-bit hash and the newest path per statement are retained.
pub fn sweep_runtime_event_outbox_with_workers(dir: &Path, workers: usize) -> RuntimeOutboxSweep {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return RuntimeOutboxSweep::default();
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut truncated = false;
    for entry in entries.flatten() {
        if paths.len() >= RUNTIME_EVENT_SWEEP_PATHS {
            truncated = true;
            break;
        }
        let is_ready = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.ends_with(".json") && !name.starts_with('.'));
        if is_ready {
            paths.push(entry.path());
        }
    }
    if paths.is_empty() {
        return RuntimeOutboxSweep::default();
    }

    let inspected = AtomicUsize::new(0);
    let discarded = AtomicUsize::new(0);
    // A 128-bit statement identity, not 64: this map decides which file gets
    // removed, and one collision would remove a different statement.
    let newest: Mutex<HashMap<(u64, u64), (Option<DateTime<Utc>>, PathBuf)>> =
        Mutex::new(HashMap::new());
    let next = AtomicUsize::new(0);
    let worker_count = workers.max(1).min(paths.len());

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(path) = paths.get(index) else {
                    return;
                };
                // The collector's size policy applies here too: eight workers
                // reading unbounded files is eight unbounded allocations.
                // Oversized files are left for the collector, which owns the
                // dead-letter decision.
                let too_large = std::fs::metadata(path)
                    .map(|meta| meta.len() as usize > RUNTIME_EVENT_MAX_FILE_BYTES)
                    .unwrap_or(true);
                if too_large {
                    continue;
                }
                let Ok(bytes) = std::fs::read(path) else {
                    continue;
                };
                let Ok(event) = serde_json::from_slice::<Value>(&bytes) else {
                    continue;
                };
                if !event.is_object() {
                    continue;
                }
                inspected.fetch_add(1, Ordering::Relaxed);
                let Some(key) = duplicate_statement_key(&event) else {
                    continue;
                };
                let hashed = hash_statement_key(&key);
                let occurred_at = occurred_at_utc(&event);
                let superseded = {
                    let mut newest = newest.lock().expect("sweep state mutex poisoned");
                    match newest.get(&hashed) {
                        Some((existing_at, _)) if *existing_at >= occurred_at => Some(path.clone()),
                        Some((_, existing)) => {
                            let previous = existing.clone();
                            newest.insert(hashed, (occurred_at, path.clone()));
                            Some(previous)
                        }
                        None => {
                            newest.insert(hashed, (occurred_at, path.clone()));
                            None
                        }
                    }
                };
                if let Some(stale) = superseded {
                    if std::fs::remove_file(&stale).is_ok() {
                        discarded.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });

    RuntimeOutboxSweep {
        inspected: inspected.load(Ordering::Relaxed),
        discarded: discarded.load(Ordering::Relaxed),
        // Another pass is worth running when this one was still finding copies
        // to remove, or when it did not reach the end of the directory. The
        // daemon schedules that on its ordinary tick rather than immediately:
        // chaining blocking passes back to back starves the other lanes.
        more: discarded.load(Ordering::Relaxed) > 0 || truncated,
    }
}

/// Two independent hashes of the same key. A single 64-bit hash over half a
/// million statements carries a real, if small, chance of deleting one
/// statement as though it were another; 128 bits removes it.
fn hash_statement_key(key: &str) -> (u64, u64) {
    use std::hash::{Hash, Hasher};
    let mut first = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut first);
    let mut second = std::collections::hash_map::DefaultHasher::new();
    key.len().hash(&mut second);
    second.write_u8(0xA5);
    key.hash(&mut second);
    (first.finish(), second.finish())
}

/// Deliver a batch, using the link instead of one round trip at a time.
///
/// Concurrency runs across sessions, never inside one. A session's events are
/// sent in order, one request at a time, and a transient failure stops that
/// session there rather than letting its later events overtake the ones still
/// waiting: a `pause_resolution` that arrives before its `pause_request` is
/// dropped by the Runtime Host, because there is nothing pending to resolve.
/// Sessions are independent, so they proceed in parallel.
///
/// Serial delivery across everything left the link idle for a full round trip
/// between batches, which on `cinder` meant 256 events every few minutes while
/// the device could have cleared the whole backlog in that time.
pub async fn post_pending_runtime_event_files(
    client: &ShipperClient,
    posts: Vec<PendingRuntimeEventPost>,
) -> (usize, usize) {
    let outcome = post_pending_runtime_event_files_with_outcome(client, posts).await;
    (outcome.sent, outcome.kept)
}

/// Deliver runtime events and retain which pathless status-slot observations
/// were permanently rejected. The daemon uses that distinction to suppress
/// a rejected slot until the assertion interval, without advancing its
/// accepted watermark.
pub(crate) async fn post_pending_runtime_event_files_with_outcome(
    client: &ShipperClient,
    posts: Vec<PendingRuntimeEventPost>,
) -> RuntimeEventPostOutcome {
    let sessions = group_posts_by_session(posts);

    let outcomes = stream::iter(
        sessions
            .into_iter()
            .map(|events| async move { post_session_runtime_events(client, &events).await }),
    )
    .buffer_unordered(RUNTIME_EVENT_POST_CONCURRENCY)
    .collect::<Vec<_>>()
    .await;

    outcomes
        .into_iter()
        .fold(RuntimeEventPostOutcome::default(), |mut total, outcome| {
            total.sent += outcome.sent;
            total.kept += outcome.kept;
            total
                .permanent_rejections
                .extend(outcome.permanent_rejections);
            total
        })
}

/// One group per session, each in the order the events were observed.
///
/// This is the unit of concurrency: groups may be sent in parallel, the
/// contents of a group may not.
fn group_posts_by_session(
    posts: Vec<PendingRuntimeEventPost>,
) -> Vec<Vec<PendingRuntimeEventPost>> {
    let mut by_session: HashMap<String, Vec<PendingRuntimeEventPost>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for post in posts {
        let session = text_field(post.event.get("session_id"));
        if !by_session.contains_key(&session) {
            order.push(session.clone());
        }
        by_session.entry(session).or_default().push(post);
    }
    order
        .into_iter()
        .filter_map(|session| by_session.remove(&session))
        .collect()
}

/// One session's events, in order, in as few requests as the batch limits
/// allow. Each event is serialized once, straight into the request body.
///
/// A request that is kept stops the session there: nothing may overtake an
/// event that is still waiting.
async fn post_session_runtime_events(
    client: &ShipperClient,
    events: &[PendingRuntimeEventPost],
) -> RuntimeEventPostOutcome {
    let mut outcome = RuntimeEventPostOutcome::default();
    let mut encoded = Vec::with_capacity(events.len());
    for post in events {
        match serde_json::to_vec(&post.event) {
            Ok(bytes) => encoded.push(bytes),
            Err(error) => {
                tracing::warn!(
                    source = %post_path_display(post),
                    error = %error,
                    "Runtime event could not be serialized; keeping it and what follows"
                );
                break;
            }
        }
    }
    // An unserializable event and everything after it stay queued.
    outcome.kept += events.len() - encoded.len();

    let mut start = 0;
    while start < encoded.len() {
        // A zstd body crosses the wire at a fraction of its size, so the
        // upload-time bound on plain bodies does not apply to it.
        let byte_budget = if client.encodes_runtime_batches() {
            RUNTIME_EVENT_ENCODED_BATCH_BYTES
        } else {
            RUNTIME_EVENT_BATCH_BYTES
        };
        let end = runtime_event_batch_end(&encoded, start, byte_budget);
        let batch = post_runtime_event_batch(
            client,
            &events[start..end],
            runtime_event_batch_body(&encoded[start..end]),
        )
        .await;
        outcome.sent += batch.sent;
        outcome.kept += batch.kept;
        outcome
            .permanent_rejections
            .extend(batch.permanent_rejections);
        if batch.kept > 0 {
            outcome.kept += encoded.len() - end;
            break;
        }
        start = end;
    }
    outcome
}

/// End of the request that starts at `start`: at most
/// `RUNTIME_EVENT_BATCH_LIMIT` events and `byte_budget` bytes, and always at
/// least one event.
fn runtime_event_batch_end(encoded: &[Vec<u8>], start: usize, byte_budget: usize) -> usize {
    let mut end = start;
    let mut bytes = RUNTIME_EVENT_BATCH_PREFIX.len() + RUNTIME_EVENT_BATCH_SUFFIX.len();
    while end < encoded.len() && end - start < RUNTIME_EVENT_BATCH_LIMIT {
        let next = encoded[end].len() + usize::from(end > start);
        if end > start && bytes + next > byte_budget {
            break;
        }
        bytes += next;
        end += 1;
    }
    end
}

fn runtime_event_batch_body(encoded: &[Vec<u8>]) -> Vec<u8> {
    let event_bytes: usize = encoded.iter().map(Vec::len).sum();
    let mut body = Vec::with_capacity(
        RUNTIME_EVENT_BATCH_PREFIX.len()
            + event_bytes
            + encoded.len()
            + RUNTIME_EVENT_BATCH_SUFFIX.len(),
    );
    body.extend_from_slice(RUNTIME_EVENT_BATCH_PREFIX);
    for (index, event) in encoded.iter().enumerate() {
        if index > 0 {
            body.push(b',');
        }
        body.extend_from_slice(event);
    }
    body.extend_from_slice(RUNTIME_EVENT_BATCH_SUFFIX);
    body
}

fn runtime_event_retry_lane(events: &[PendingRuntimeEventPost]) -> &'static str {
    if events.iter().any(|post| {
        matches!(
            post.event.get("kind").and_then(Value::as_str),
            Some(
                "binding_signal"
                    | "terminal_signal"
                    | "pause_request"
                    | "pause_resolution"
                    | "wake_signal"
                    | "invocation_closed"
            )
        )
    }) {
        "runtime-lifecycle"
    } else {
        "runtime-observation"
    }
}

pub(crate) fn foreign_device_rejection(
    error: &JsonPostError,
    client: &ShipperClient,
    event: &Value,
) -> bool {
    let JsonPostError::Http {
        status: 403, body, ..
    } = error
    else {
        return false;
    };
    let local = client.machine_name.trim();
    !local.is_empty()
        && event
            .get("device_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|id| !id.is_empty() && id != local)
        && serde_json::from_str::<Value>(body).is_ok_and(|response| {
            response.pointer("/detail/code").and_then(Value::as_str)
                == Some("device_token_wrong_machine")
        })
}

// A token refresh can repair a 403 for our own events. It cannot authorize
// a file from another machine. Split mixed batches before deciding per file.
fn runtime_rejection_status(
    error: &JsonPostError,
    client: &ShipperClient,
    batch: &[PendingRuntimeEventPost],
) -> Option<u16> {
    if batch
        .iter()
        .any(|post| post.path.is_some() && foreign_device_rejection(error, client, &post.event))
    {
        return Some(403);
    }
    error.permanent_status_code()
}

async fn post_runtime_event_batch(
    client: &ShipperClient,
    batch: &[PendingRuntimeEventPost],
    body: Vec<u8>,
) -> RuntimeEventPostOutcome {
    let mut outcome = RuntimeEventPostOutcome::default();
    let lane = runtime_event_retry_lane(batch);
    if let Some(remaining) = client.lane_retry_remaining(lane) {
        // Keep it for a later pass rather than sleeping in this one: the
        // pass would hold back events that arrive meanwhile, and a later pass
        // that batches this with a lifecycle event goes on the open lane.
        tracing::debug!(
            lane,
            remaining_ms = remaining.as_millis() as u64,
            event_count = batch.len(),
            "Runtime event batch waits for its lane's Retry-After"
        );
        outcome.kept += batch.len();
        return outcome;
    }
    match client
        .post_runtime_event_batch(
            "/api/agents/runtime/events/batch",
            lane,
            body,
            // One event goes however large it is: no smaller request exists.
            if batch.len() == 1 {
                usize::MAX
            } else {
                RUNTIME_EVENT_BATCH_BYTES
            },
            Some(RUNTIME_EVENT_POST_TIMEOUT),
        )
        .await
    {
        Ok(_) => {
            for post in batch {
                remove_post_file(post);
            }
            outcome.sent += batch.len();
        }
        // A 413 lands here too: the request was too large, not its events,
        // so isolation resends them one per request.
        Err(error) if runtime_rejection_status(&error, client, batch).is_some() => {
            outcome = isolate_permanent_runtime_event_rejection(client, batch).await;
        }
        Err(error) => {
            if client.host_link().explains_failure(&error.to_string()) {
                tracing::debug!(
                    error = %error,
                    event_count = batch.len(),
                    "Runtime event batch deferred during Runtime Host update"
                );
            } else {
                tracing::warn!(error = %error, event_count = batch.len(), "Runtime event batch kept for retry");
            }
            outcome.kept += batch.len();
        }
    }
    outcome
}

async fn isolate_permanent_runtime_event_rejection(
    client: &ShipperClient,
    chunk: &[PendingRuntimeEventPost],
) -> RuntimeEventPostOutcome {
    let mut outcome = RuntimeEventPostOutcome::default();
    for (index, post) in chunk.iter().enumerate() {
        let body = match serde_json::to_vec(&serde_json::json!({
            "events": [post.event.clone()],
        })) {
            Ok(body) => body,
            Err(error) => {
                tracing::warn!(
                    path = %post_path_display(post),
                    error = %error,
                    "Runtime event could not be serialized for rejection isolation"
                );
                outcome.kept += 1;
                continue;
            }
        };

        match client
            .post_json_with_timeout_classified(
                "/api/agents/runtime/events/batch",
                runtime_event_retry_lane(std::slice::from_ref(post)),
                body,
                Some(RUNTIME_EVENT_POST_TIMEOUT),
            )
            .await
            .map_err(|error| {
                let status = runtime_rejection_status(&error, client, std::slice::from_ref(post));
                (error, status)
            }) {
            Ok(()) => {
                remove_post_file(post);
                outcome.sent += 1;
            }
            Err((error, Some(status))) => {
                let response_body = error.response_body().unwrap_or_default();
                if post.path.is_none() {
                    // A status slot is the durable replacement-aware record.
                    // There is no file to dead-letter, and retaining it lets
                    // a server upgrade accept the same current observation.
                    tracing::warn!(
                        source = %post_path_display(post),
                        status,
                        response_body = %safe_response_body(response_body),
                        "Runtime status slot was permanently rejected; retaining current observation"
                    );
                    outcome
                        .permanent_rejections
                        .push(RuntimeEventPermanentRejection {
                            session_id: post.session_id(),
                            status,
                        });
                    outcome.kept += 1;
                } else {
                    match dead_letter_runtime_event(post, status, response_body, &error) {
                        Ok(path) => {
                            tracing::error!(
                                source = %post_path_display(post),
                                dead_letter = %path.display(),
                                status,
                                "Runtime event permanently rejected and dead-lettered"
                            );
                        }
                        Err(dead_letter_error) => {
                            tracing::warn!(
                                source = %post_path_display(post),
                                error = %dead_letter_error,
                                "Runtime event rejection could not be dead-lettered; keeping for retry"
                            );
                            outcome.kept += 1;
                        }
                    }
                }
            }
            Err((error, None)) => {
                if client.host_link().explains_failure(&error.to_string()) {
                    tracing::debug!(
                        path = %post_path_display(post),
                        error = %error,
                        "Runtime event retry deferred during Runtime Host update"
                    );
                } else {
                    tracing::warn!(
                        path = %post_path_display(post),
                        error = %error,
                        "Runtime event rejection isolation hit a transient failure; halting isolation"
                    );
                }
                outcome.kept += 1;
                let remaining = chunk.len().saturating_sub(index + 1);
                outcome.kept += remaining;
                break;
            }
        }
    }
    outcome
}

fn dead_letter_runtime_event(
    post: &PendingRuntimeEventPost,
    status: u16,
    response_body: &str,
    error: &JsonPostError,
) -> anyhow::Result<PathBuf> {
    write_runtime_event_dead_letter(post, status, response_body, &error.to_string())
}

fn write_runtime_event_dead_letter(
    post: &PendingRuntimeEventPost,
    status: u16,
    response_body: &str,
    error: &str,
) -> anyhow::Result<PathBuf> {
    let parent = post
        .path
        .as_deref()
        .and_then(Path::parent)
        .ok_or_else(|| anyhow::anyhow!("runtime event path has no parent"))?;
    let dead_letter_dir = parent.join(RUNTIME_EVENT_DEAD_LETTER_DIR);
    std::fs::create_dir_all(&dead_letter_dir)?;
    let nonce = uuid::Uuid::new_v4();
    let temporary = dead_letter_dir.join(format!(".{nonce}.tmp"));
    let ready = dead_letter_dir.join(format!("{nonce}.json"));
    let evidence = serde_json::json!({
        "schema": "runtime_event_dead_letter.v1",
        "dead_lettered_at": Utc::now().to_rfc3339(),
        "source_file": post.path.clone(),
        "status_code": status,
        "error": error,
        "response_body": response_body,
        "event": post.event,
    });
    let bytes = serde_json::to_vec_pretty(&evidence)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, &ready)?;
    sync_directory(&dead_letter_dir)?;
    if let Some(path) = post.path.as_ref() {
        std::fs::remove_file(path)?;
    }
    sync_directory(parent)?;
    Ok(ready)
}

pub(crate) fn sync_directory(dir: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        OpenOptions::new().read(true).open(dir)?.sync_all()?;
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
pub async fn drain_runtime_event_outbox(dir: &Path, client: &ShipperClient) -> (usize, usize) {
    let posts = collect_runtime_event_outbox(dir);
    post_pending_runtime_event_files(client, posts).await
}

async fn post_pending_presence_files_with_timeout(
    client: &ShipperClient,
    posts: Vec<PendingPresencePost>,
    request_timeout: Duration,
) -> (usize, usize) {
    // A disconnected Runtime Host used to turn N queued signals into N * 3s
    // of serial timeout. During that window the 100ms collector kept rescanning
    // and reparsing the same files. Presence is independent per session, so a
    // small fixed fan-out bounds recovery latency without creating an
    // unbounded request burst.
    let outcomes = stream::iter(posts.into_iter().map(|post| async move {
        match client
            .post_json_with_timeout("/api/agents/presence", post.bytes, Some(request_timeout))
            .await
        {
            Ok(_) => {
                let _ = std::fs::remove_file(&post.path);
                true
            }
            Err(_) => false,
        }
    }))
    .buffer_unordered(PRESENCE_POST_CONCURRENCY)
    .collect::<Vec<_>>()
    .await;
    let sent = outcomes.iter().filter(|sent| **sent).count();
    let kept = outcomes.len().saturating_sub(sent);
    (sent, kept)
}

fn observed_at_for_payload(
    payload: &PresenceOutboxPayload,
    entry: &std::fs::DirEntry,
    now: SystemTime,
) -> DateTime<Utc> {
    if let Some(parsed) = payload.occurred_at.as_deref().and_then(parse_rfc3339_utc) {
        return parsed;
    }

    if let Ok(metadata) = entry.metadata() {
        if let Ok(modified) = metadata.modified() {
            return DateTime::<Utc>::from(modified);
        }
    }

    DateTime::<Utc>::from(now)
}
fn has_delegation_snapshot(payload: &PresenceOutboxPayload) -> bool {
    payload.delegation.as_ref().is_some_and(Value::is_object)
}

fn session_metadata_kind(payload: &PresenceOutboxPayload) -> Option<&'static str> {
    if payload
        .provider_failure
        .as_ref()
        .is_some_and(Value::is_object)
    {
        Some("provider_failure")
    } else if payload.hook_event_name.as_deref() == Some("CwdChanged") {
        Some("cwd_changed")
    } else if payload
        .permission_mode
        .as_deref()
        .is_some_and(|v| !v.trim().is_empty())
    {
        Some("permission_mode")
    } else if payload.session_usage.is_some()
        || payload.session_crons.is_some()
        || payload
            .git_branch
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
    {
        Some("mod_metadata")
    } else {
        None
    }
}

fn delegation_observed_at(pending: &PendingPresenceFile) -> DateTime<Utc> {
    pending
        .payload
        .delegation
        .as_ref()
        .and_then(|delegation| delegation.get("observed_at"))
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_utc)
        .unwrap_or(pending.observed_at)
}

fn prune_stale_dot_file(entry: &std::fs::DirEntry, path: &Path, now: SystemTime) {
    if let Ok(meta) = entry.metadata() {
        if let Ok(modified) = meta.modified() {
            if let Ok(age) = now.duration_since(modified) {
                if age > Duration::from_secs(STALE_SECS) {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
}

fn parse_rfc3339_utc(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

fn normalize_provider(provider: Option<&str>) -> &str {
    provider
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("claude")
}

fn normalize_transcript_path(path: Option<&str>) -> Option<PathBuf> {
    path.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn is_managed_binding_payload(payload: &PresenceOutboxPayload) -> bool {
    payload.control_path.as_deref().map(str::trim) == Some("managed")
        && normalize_transcript_path(payload.transcript_path.as_deref()).is_some()
}

fn unmanaged_binding_signal_for_payload(
    payload: &PresenceOutboxPayload,
    provider: &str,
    session_id: &str,
    observed_at: DateTime<Utc>,
    process_facts: &mut Option<HashMap<u32, crate::process_identity::ProcessFact>>,
) -> Option<UnmanagedProcessBindingSignal> {
    if payload.control_path.as_deref().map(str::trim) != Some("unmanaged") {
        return None;
    }
    let pid = payload.provider_pid?;
    // A process this Machine Agent already runs as a Console invocation is
    // never an unmanaged terminal, even if an earlier hook missed its owner file.
    if crate::console_lifecycle::owns_pid(provider, pid) {
        return None;
    }
    let expected_start = payload
        .provider_process_start_time
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let facts = process_facts.get_or_insert_with(|| {
        crate::process_identity::try_collect_process_facts_by_pid().unwrap_or_default()
    });
    let process = crate::unmanaged_bindings::process_info_from_facts(facts, pid, provider)?;
    // The PID is meaningful only together with the identity captured by the
    // producer. A delayed hook must not bind its old session to a reused PID.
    if process.start_time_key != expected_start {
        return None;
    }
    let source_path = normalize_transcript_path(payload.transcript_path.as_deref())
        .map(|path| crate::discovery::canonical_transcript_hint(provider, &path).into_owned())?;
    let metadata = std::fs::metadata(&source_path).ok()?;
    if !metadata.is_file() {
        return None;
    }

    Some(UnmanagedProcessBindingSignal {
        provider: provider.to_string(),
        provider_session_id: session_id.to_string(),
        source_path: Some(source_path),
        pid,
        process_start_time: process.start_time,
        process_start_time_key: process.start_time_key,
        cwd: payload.cwd.clone(),
        observed_at,
    })
}

/// An Antigravity worker (`invoke_subagent`, a swarm member) runs inside its
/// parent's process and inherits the parent's `LONGHOUSE_MANAGED_SESSION_ID`.
/// A hook installed before it learned to notice reports the worker's events as
/// the parent's managed session, which binds the worker's transcript to the
/// parent and drives the parent's phase from the worker's tools. The parent's
/// own record of the spawn is the authority: the event is rewritten to what the
/// current hook reports, the worker's own conversation, unmanaged.
fn reattribute_inherited_antigravity_worker(bytes: Vec<u8>) -> Vec<u8> {
    let Ok(Value::Object(mut object)) = serde_json::from_slice::<Value>(&bytes) else {
        return bytes;
    };
    let text = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    };
    if !text("provider").eq_ignore_ascii_case("antigravity") || text("control_path") != "managed" {
        return bytes;
    }
    let transcript = text("transcript_path");
    if transcript.is_empty() {
        return bytes;
    }
    let transcript = Path::new(&transcript);
    let Some(own_session_id) =
        crate::pipeline::parser::antigravity_session_id_from_path(transcript)
    else {
        return bytes;
    };
    let inherited_session_id = text("session_id");
    if inherited_session_id == own_session_id
        || crate::antigravity_subagents::child_of(transcript).is_none()
    {
        return bytes;
    }
    warn!(
        inherited_session_id,
        own_session_id, "Antigravity worker hook event carried its parent's session id; attributing it to the worker"
    );
    object.insert("session_id".to_string(), Value::String(own_session_id));
    object.insert(
        "control_path".to_string(),
        Value::String("unmanaged".to_string()),
    );
    serde_json::to_vec(&Value::Object(object)).unwrap_or(bytes)
}

/// Local-state outcomes of one presence-outbox pass, logged once per pass.
///
/// On 2026-12-01 the shipper database on cube-ws went bad mid-run ("database
/// disk image is malformed", then `disk I/O error` on every statement until a
/// restart 45 minutes later). Every hook event leaves a managed binding intent
/// in the outbox, every pass retried every retained intent, and each one
/// logged its own warning: 2.4 million lines and a 765 MB log in one hour.
/// The intents are still kept and retried (they are the only durable record
/// of the transcript identity), but a pass now binds each distinct
/// transcript once and logs one summary, rate-limited across passes.
#[derive(Default)]
struct LocalStatePass {
    failures: usize,
    first_error: Option<(&'static str, String)>,
    deferred_bindings: usize,
}

/// Failing passes: the first and every 100th are logged, and the first good
/// pass after a run of failures logs the recovery. A broken shipper database
/// once made each presence pass warn once per retained binding intent: 2.4
/// million lines in an hour (2026-12-01). Binds are one per transcript per pass.
/// Corruption at runtime clears only on a restart or `longhouse machine repair`.
static LOCAL_STATE_ERRORS: std::sync::LazyLock<crate::error_tracker::ErrorTracker> =
    std::sync::LazyLock::new(crate::error_tracker::ErrorTracker::new);

impl LocalStatePass {
    fn fail(&mut self, stage: &'static str, error: &dyn std::fmt::Display) {
        self.failures += 1;
        if self.first_error.is_none() {
            self.first_error = Some((stage, error.to_string()));
        }
    }

    /// `database_open`: the pass reached the database, so a pass without
    /// failures is evidence it is healthy again.
    fn report(&self, database_open: bool) {
        if self.failures == 0 && self.deferred_bindings == 0 {
            if database_open {
                if let Some(failed_passes) = LOCAL_STATE_ERRORS.record_success() {
                    tracing::info!(
                        failed_passes,
                        "Presence outbox local state is writable again; retained binding intents persisted"
                    );
                }
            }
            return;
        }
        if LOCAL_STATE_ERRORS.record_error() {
            let (stage, error) = self
                .first_error
                .clone()
                .unwrap_or(("binding", "local state database unavailable".to_string()));
            warn!(
                failures = self.failures,
                deferred_bindings = self.deferred_bindings,
                stage,
                error = %error,
                "Presence outbox could not write local state; managed binding intents stay in the outbox and retry next pass (logged on the 1st and every 100th failing pass)"
            );
        }
    }
}

/// Persist the managed transcript identities that hooks handed to the daemon,
/// one bind per distinct (transcript, session, provider) however many retained
/// events carry it. Returns the outbox files whose binding is now persisted.
/// Best-effort: a file whose bind failed stays in the outbox for the next pass,
/// and the provider hook never waits for this write.
fn persist_managed_bindings(
    payloads: &[(PathBuf, PresenceOutboxPayload)],
    conn: &rusqlite::Connection,
    local_state: &mut LocalStatePass,
) -> HashSet<PathBuf> {
    let mut outcome_by_binding: HashMap<_, bool> = HashMap::new();
    let mut persisted = HashSet::new();
    for (path, payload) in payloads {
        let provider = normalize_provider(payload.provider.as_deref());
        let session_id = payload.session_id.trim();
        let Some(canonical) = managed_binding_source(payload, provider) else {
            persisted.insert(path.clone());
            continue;
        };
        let native = payload
            .provider_session_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let key = (canonical, session_id, provider, native);
        let bound = *outcome_by_binding.entry(key).or_insert_with_key(
            |(canonical, session_id, provider, native)| {
                match crate::state::session_binding::SessionBinding::new(conn).bind_from_hook(
                    &canonical.to_string_lossy(),
                    session_id,
                    provider,
                    *native,
                ) {
                    Ok(false) => {
                        warn!(
                            session_id,
                            provider, "ignored conflicting transcript claim from a hook"
                        );
                        true // terminal conflict, never retry it against a later owner
                    }
                    Ok(true) => true,
                    Err(error) => {
                        local_state.fail("managed_binding", &error);
                        false
                    }
                }
            },
        );
        if bound {
            persisted.insert(path.clone());
        }
    }
    persisted
}

/// The stable transcript path a managed payload binds, or `None` when the
/// payload carries no managed binding.
fn managed_binding_source(payload: &PresenceOutboxPayload, provider: &str) -> Option<PathBuf> {
    if payload.control_path.as_deref().map(str::trim) != Some("managed") {
        return None;
    }
    let transcript_path = normalize_transcript_path(payload.transcript_path.as_deref())?;
    let transcript_path = crate::discovery::canonical_transcript_hint(provider, &transcript_path);
    Some(crate::storage_v2_shipper::stable_source_path(
        &transcript_path,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use tempfile::TempDir;

    fn make_outbox() -> TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    #[test]
    fn delayed_unmanaged_hook_cannot_bind_a_reused_pid() {
        let source = tempfile::NamedTempFile::new().unwrap();
        let payload: PresenceOutboxPayload = serde_json::from_value(json!({
            "session_id": "native-old",
            "state": "idle",
            "provider": "claude",
            "control_path": "unmanaged",
            "provider_pid": 42,
            "provider_process_start_time": "old-birth",
            "transcript_path": source.path().to_string_lossy(),
        }))
        .unwrap();
        let mut facts = Some(HashMap::from([(
            42,
            crate::process_identity::ProcessFact {
                pid: 42,
                tty: "??".to_string(),
                stat: "S".to_string(),
                lstart: "new-birth".to_string(),
                command: "claude".to_string(),
                start_time: crate::process_identity::parse_rfc3339("2026-05-05T12:00:00Z"),
            },
        )]));

        assert!(
            unmanaged_binding_signal_for_payload(
                &payload,
                "claude",
                "native-old",
                Utc::now(),
                &mut facts,
            )
            .is_none(),
            "drain-time PID identity must not authorize an old hook"
        );
    }

    #[test]
    fn runtime_event_post_deadline_covers_ordered_server_apply_budget() {
        // The server accepts 1024 observations but applies them as eight
        // ordered 128-event catalogd calls, each with a two-second queue
        // budget. A shorter client deadline causes successful server commits
        // to be replayed from the durable outbox.
        assert!(RUNTIME_EVENT_POST_TIMEOUT >= Duration::from_secs(16));
    }

    #[test]
    fn enqueue_runtime_event_is_atomically_visible_to_the_shared_drain() {
        let dir = make_outbox();
        let event = serde_json::json!({"session_id":"cursor-session","kind":"progress_signal"});

        enqueue_runtime_event(dir.path(), &event).unwrap();

        let posts = collect_runtime_event_outbox(dir.path());
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].event, event);
        assert!(fs::read_dir(dir.path()).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with('.')));
    }

    fn write_presence(dir: &Path, name: &str, session_id: &str, state: &str) -> PathBuf {
        let path = dir.join(name);
        let json = serde_json::json!({
            "session_id": session_id,
            "state": state,
            "tool_name": "",
            "cwd": "/tmp",
            "transcript_path": "/tmp/transcript.jsonl"
        });
        fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
        path
    }

    fn write_presence_payload(dir: &Path, name: &str, payload: Value) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();
        path
    }

    fn write_registry_presence(
        dir: &Path,
        name: &str,
        session_id: &str,
        state: &str,
        occurred_at: &str,
        delegation: Value,
    ) -> PathBuf {
        write_presence_payload(
            dir,
            name,
            json!({
                "session_id": session_id,
                "state": state,
                "provider": "claude",
                "occurred_at": occurred_at,
                "delegation": delegation,
            }),
        )
    }

    fn write_runtime_event(dir: &Path, name: &str, session_id: &str) -> PathBuf {
        write_runtime_event_with_tool_name(dir, name, session_id, None).0
    }

    fn write_runtime_event_with_tool_name(
        dir: &Path,
        name: &str,
        session_id: &str,
        tool_name: Option<&str>,
    ) -> (PathBuf, Value) {
        let path = dir.join(name);
        let mut json = serde_json::json!({
            "runtime_key": format!("claude:{}", session_id),
            "session_id": session_id,
            "provider": "claude",
            "device_id": "work-laptop",
            "source": "claude_channel_wrapper",
            "kind": "terminal_signal",
            "occurred_at": "2026-05-20T21:06:20Z",
            "dedupe_key": format!("claude-terminal:{}:0:2026-05-20T21:06:20Z", session_id),
            "payload": {
                "terminal_state": "session_ended",
                "terminal_reason": "provider_exit",
                "terminal_source": "claude_channel_wrapper",
                "provider_session_id": session_id,
                "exit_code": 0
            }
        });
        if let Some(tool_name) = tool_name {
            json["tool_name"] = Value::String(tool_name.to_string());
        }
        fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
        (path, json)
    }

    fn posted_payloads(result: &OutboxLocalDrainResult) -> Vec<Value> {
        result
            .posts
            .iter()
            .map(|post| serde_json::from_slice(&post.bytes).unwrap())
            .collect()
    }

    #[test]
    fn registry_snapshot_survives_newer_activity_coalescing() {
        let dir = make_outbox();
        let snapshot_path = write_registry_presence(
            dir.path(),
            "prs.registry.json",
            "sess-registry",
            "idle",
            "2026-09-25T16:39:00Z",
            json!({
                "count": 1,
                "kinds": {"subagent": 1},
                "items": [{
                    "id": "task-1",
                    "kind": "subagent",
                    "status": "running",
                    "description": "Explore",
                }],
                "observed_at": "2026-09-25T16:39:00Z",
            }),
        );
        let activity_path = write_presence_payload(
            dir.path(),
            "prs.activity.json",
            json!({
                "session_id": "sess-registry",
                "state": "thinking",
                "provider": "claude",
                "occurred_at": "2026-09-25T16:40:00Z",
            }),
        );

        let result = collect_outbox_impl(dir.path(), None, false);
        let payloads = posted_payloads(&result);
        assert_eq!(payloads.len(), 2);
        let registry = payloads
            .iter()
            .find(|payload| payload.get("delegation").is_some())
            .expect("registry-bearing presence is independently retained");
        assert_eq!(registry["occurred_at"], "2026-09-25T16:39:00Z");
        assert_eq!(
            registry["delegation"]["observed_at"],
            "2026-09-25T16:39:00Z"
        );
        let retry_payloads = posted_payloads(&collect_outbox_impl(dir.path(), None, false));
        let retry_registry = retry_payloads
            .iter()
            .find(|payload| payload.get("delegation").is_some())
            .expect("retry retains the same registry observation");
        assert_eq!(
            retry_registry["delegation"]["observed_at"],
            "2026-09-25T16:39:00Z"
        );
        assert!(snapshot_path.exists());
        assert!(activity_path.exists());
    }

    #[test]
    fn a_provider_failure_survives_a_newer_phase() {
        let dir = make_outbox();
        write_presence_payload(
            dir.path(),
            "prs.failure.json",
            json!({
                "session_id": "sess-failed",
                "state": "idle",
                "provider": "claude",
                "occurred_at": "2026-12-08T10:00:00Z",
                "provider_failure": {
                    "error": "API Error: 401 Invalid bearer token",
                    "error_type": "authentication_failed",
                    "observed_at": "2026-12-08T10:00:00Z",
                },
            }),
        );
        write_presence_payload(
            dir.path(),
            "prs.next.json",
            json!({
                "session_id": "sess-failed",
                "state": "thinking",
                "provider": "claude",
                "occurred_at": "2026-12-08T10:00:05Z",
            }),
        );

        let payloads = posted_payloads(&collect_outbox_impl(dir.path(), None, false));
        assert_eq!(payloads.len(), 2, "{payloads:?}");
        let failure = payloads
            .iter()
            .find(|payload| payload.get("provider_failure").is_some())
            .expect("the failure is posted, not coalesced behind the newer phase");
        assert_eq!(
            failure["provider_failure"]["error_type"],
            "authentication_failed"
        );
    }

    #[test]
    fn empty_registry_snapshot_survives_newer_activity_coalescing() {
        let dir = make_outbox();
        let snapshot_path = write_registry_presence(
            dir.path(),
            "prs.empty-registry.json",
            "sess-empty",
            "idle",
            "2026-09-25T16:39:00Z",
            json!({
                "count": 0,
                "kinds": {},
                "items": [],
                "observed_at": "2026-09-25T16:39:00Z",
            }),
        );
        let activity_path = write_presence_payload(
            dir.path(),
            "prs.empty-activity.json",
            json!({
                "session_id": "sess-empty",
                "state": "running",
                "provider": "claude",
                "occurred_at": "2026-09-25T16:40:00Z",
            }),
        );

        let result = collect_outbox_impl(dir.path(), None, false);
        let payloads = posted_payloads(&result);
        assert_eq!(payloads.len(), 2);
        let registry = payloads
            .iter()
            .find(|payload| payload["delegation"]["count"] == json!(0))
            .expect("an explicit empty registry is retained");
        assert_eq!(
            registry["delegation"]["observed_at"],
            "2026-09-25T16:39:00Z"
        );
        assert!(snapshot_path.exists());
        assert!(activity_path.exists());
    }

    #[test]
    fn exact_completion_edge_survives_a_newer_registry_snapshot() {
        let dir = make_outbox();
        let completion = write_presence_payload(
            dir.path(),
            "prs.child-stop.json",
            json!({
                "session_id": "parent", "provider": "claude", "run_id": "run",
                "occurred_at": "2026-09-30T15:00:00Z",
                "delegation": {
                    "observed_at": "2026-09-30T15:00:00Z",
                    "items": [{"id": "child", "kind": "subagent", "status": "running"}]
                },
                "delegation_update": {
                    "operation": "remove", "membership": "existing_exact_link_only",
                    "source_event": "SubagentStop", "source_agent_id": "child",
                    "observed_at": "2026-09-30T15:00:00Z",
                    "item": {"id": "child", "kind": "subagent", "status": "completed"}
                }
            }),
        );
        let newer = write_presence_payload(
            dir.path(),
            "prs.later-registry.json",
            json!({
                "session_id": "parent", "provider": "claude", "run_id": "run",
                "occurred_at": "2026-09-30T15:00:10Z",
                "delegation": {"items": [], "observed_at": "2026-09-30T15:00:10Z"}
            }),
        );
        let drained = collect_outbox_impl(dir.path(), None, false);
        assert_eq!(
            drained.posts.len(),
            2,
            "snapshot replacement must not erase an exact lifecycle transition"
        );
        assert_eq!(drained.posts[0].path, completion);
        assert_eq!(drained.posts[1].path, newer);
        assert!(
            drained.signals.is_empty(),
            "child lifecycle evidence must not become parent activity"
        );
    }

    #[test]
    fn child_tool_observe_updates_coalesce_per_agent_without_dropping_start_or_completion_edges() {
        let dir = make_outbox();
        let start_a = write_presence_payload(
            dir.path(),
            "prs.child-start-a.json",
            json!({
                "session_id": "parent", "provider": "claude", "run_id": "run",
                "occurred_at": "2026-09-30T15:00:00Z",
                "delegation_update": {
                    "operation": "observe", "membership": "existing_exact_link_only",
                    "source_event": "SubagentStart", "source_agent_id": "agent-a",
                    "observed_at": "2026-09-30T15:00:00Z",
                    "item": {
                        "id": "agent-a", "kind": "subagent", "status": "running",
                        "agent_type": "general-purpose",
                        "parent_tool_call_id": "toolu_parent_a"
                    }
                }
            }),
        );
        let older_pre = write_presence_payload(
            dir.path(),
            "prs.child-pre-1.json",
            json!({
                "session_id": "parent", "provider": "claude", "run_id": "run",
                "occurred_at": "2026-09-30T15:00:01Z",
                "delegation_update": {
                    "operation": "observe", "membership": "existing_exact_link_only",
                    "source_event": "PreToolUse", "source_agent_id": "agent-a",
                    "observed_at": "2026-09-30T15:00:01Z",
                    "item": {
                        "id": "agent-a", "kind": "subagent", "status": "running",
                        "native_progress": {"observed_at": "2026-09-30T15:00:01Z", "status": "running", "current_tool": "Read"}
                    }
                }
            }),
        );
        let newest_pre = write_presence_payload(
            dir.path(),
            "prs.child-pre-2.json",
            json!({
                "session_id": "parent", "provider": "claude", "run_id": "run",
                "occurred_at": "2026-09-30T15:00:03Z",
                "delegation_update": {
                    "operation": "observe", "membership": "existing_exact_link_only",
                    "source_event": "PreToolUse", "source_agent_id": "agent-a",
                    "observed_at": "2026-09-30T15:00:03Z",
                    "item": {
                        "id": "agent-a", "kind": "subagent", "status": "running",
                        "native_progress": {"observed_at": "2026-09-30T15:00:03Z", "status": "running", "current_tool": "Bash"}
                    }
                }
            }),
        );
        let stop_b = write_presence_payload(
            dir.path(),
            "prs.child-stop-b.json",
            json!({
                "session_id": "parent", "provider": "claude", "run_id": "run",
                "occurred_at": "2026-09-30T15:00:02Z",
                "delegation_update": {
                    "operation": "remove", "membership": "existing_exact_link_only",
                    "source_event": "SubagentStop", "source_agent_id": "agent-b",
                    "observed_at": "2026-09-30T15:00:02Z",
                    "item": {"id": "agent-b", "kind": "subagent", "status": "completed"}
                }
            }),
        );

        let drained = collect_outbox_impl(dir.path(), None, false);
        let paths: Vec<_> = drained.posts.iter().map(|post| post.path.clone()).collect();
        assert_eq!(paths, vec![start_a, stop_b, newest_pre]);
        assert!(
            !older_pre.exists(),
            "superseded child tool observe outbox file should be removed during coalescing"
        );
    }

    #[test]
    fn sync_agents_coalesces_per_run_without_dropping_stop_shell_snapshot() {
        let dir = make_outbox();
        let stop_shell = write_presence_payload(
            dir.path(),
            "prs.stop-shell.json",
            json!({
                "session_id": "parent", "provider": "claude", "run_id": "run",
                "occurred_at": "2026-09-30T15:00:00Z",
                "delegation": {
                    "count": 1,
                    "kinds": {"shell": 1},
                    "observed_at": "2026-09-30T15:00:00Z",
                    "items": [{"id": "sh-1", "kind": "shell", "status": "running", "description": "Watch build"}]
                }
            }),
        );
        let older_mod = write_presence_payload(
            dir.path(),
            "prs.mod-1.json",
            json!({
                "session_id": "parent", "provider": "claude", "run_id": "run",
                "occurred_at": "2026-09-30T15:00:01Z",
                "delegation_update": {
                    "operation": "sync_agents",
                    "source_event": "ClaudeModState",
                    "observed_at": "2026-09-30T15:00:01Z",
                    "items": [{"id": "a1", "kind": "subagent", "status": "running"}]
                }
            }),
        );
        let newer_mod = write_presence_payload(
            dir.path(),
            "prs.mod-2.json",
            json!({
                "session_id": "parent", "provider": "claude", "run_id": "run",
                "occurred_at": "2026-09-30T15:00:02Z",
                "delegation_update": {
                    "operation": "sync_agents",
                    "source_event": "ClaudeModState",
                    "observed_at": "2026-09-30T15:00:02Z",
                    "items": []
                }
            }),
        );

        let drained = collect_outbox_impl(dir.path(), None, false);
        let paths: Vec<_> = drained.posts.iter().map(|post| post.path.clone()).collect();
        assert_eq!(paths, vec![stop_shell, newer_mod]);
        assert!(
            !older_mod.exists(),
            "superseded sync_agents outbox file should be removed during coalescing"
        );
    }

    #[test]
    fn registry_snapshots_are_retained_per_run_when_clocks_arrive_out_of_order() {
        let dir = make_outbox();
        let old_run = write_presence_payload(
            dir.path(),
            "prs.old-run.json",
            json!({
                "session_id": "sess-runs",
                "state": "idle",
                "provider": "claude",
                "run_id": "run-old",
                "occurred_at": "2026-09-25T16:40:00Z",
                "delegation": {
                    "count": 1,
                    "kinds": {"subagent": 1},
                    "items": [{
                        "id": "task-old",
                        "kind": "subagent",
                        "status": "running",
                        "description": null,
                    }],
                    "observed_at": "2026-09-25T16:40:00Z",
                },
            }),
        );
        let new_run = write_presence_payload(
            dir.path(),
            "prs.new-run.json",
            json!({
                "session_id": "sess-runs",
                "state": "idle",
                "provider": "claude",
                "run_id": "run-new",
                "occurred_at": "2026-09-25T16:39:00Z",
                "delegation": {
                    "count": 0,
                    "kinds": {},
                    "items": [],
                    "observed_at": "2026-09-25T16:39:00Z",
                },
            }),
        );
        let new_run_stale = write_presence_payload(
            dir.path(),
            "prs.new-run-stale.json",
            json!({
                "session_id": "sess-runs",
                "state": "idle",
                "provider": "claude",
                "run_id": "run-new",
                "occurred_at": "2026-09-25T16:38:00Z",
                "delegation": {
                    "count": 1,
                    "kinds": {"subagent": 1},
                    "items": [{
                        "id": "task-stale",
                        "kind": "subagent",
                        "status": "running",
                        "description": null,
                    }],
                    "observed_at": "2026-09-25T16:38:00Z",
                },
            }),
        );
        let activity = write_presence_payload(
            dir.path(),
            "prs.new-activity.json",
            json!({
                "session_id": "sess-runs",
                "state": "thinking",
                "provider": "claude",
                "run_id": "run-new",
                "occurred_at": "2026-09-25T16:41:00Z",
            }),
        );

        let result = collect_outbox_impl(dir.path(), None, false);
        let payloads = posted_payloads(&result);
        assert_eq!(payloads.len(), 3);
        let registry_runs: HashSet<String> = payloads
            .iter()
            .filter_map(|payload| {
                payload
                    .get("delegation")
                    .map(|_| payload["run_id"].as_str().unwrap().to_owned())
            })
            .collect();
        assert_eq!(
            registry_runs,
            HashSet::from(["run-old".to_string(), "run-new".to_string()])
        );
        let new_run_registry = payloads
            .iter()
            .find(|payload| {
                payload["run_id"] == json!("run-new") && payload.get("delegation").is_some()
            })
            .expect("newer same-run snapshot is retained");
        assert_eq!(new_run_registry["delegation"]["count"], json!(0));
        assert!(!new_run_stale.exists());
        assert!(old_run.exists());
        assert!(new_run.exists());
        assert!(activity.exists());
    }

    // ShipperClient can't be easily constructed without a real config, so
    // for unit tests we verify file-level behavior only (no HTTP).
    // HTTP behavior (delete-on-success, keep-on-failure) is validated in E2E.

    fn filter_ready(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                name.ends_with(".json") && !name.starts_with('.')
            })
            .collect()
    }

    #[test]
    fn test_skips_tmp_files() {
        let dir = make_outbox();
        // In-progress atomic write — starts with '.'
        let tmp = dir.path().join(".tmp.ABC123");
        fs::write(&tmp, b"{}").unwrap();
        // Also the old-style final name that was the bug: .tmp.ABC123.json
        let old_bad = dir.path().join(".tmp.ABC123.json");
        fs::write(&old_bad, b"{}").unwrap();
        // Correct final name from hook: prs.ABC123.json (no leading dot)
        write_presence(dir.path(), "prs.ABC123.json", "sess-1", "thinking");

        let ready = filter_ready(dir.path());
        assert_eq!(
            ready.len(),
            1,
            "only prs.*.json should be ready, not .tmp.* files"
        );
        assert_eq!(
            ready[0].file_name().unwrap().to_str().unwrap(),
            "prs.ABC123.json"
        );
    }

    #[test]
    fn test_hook_filename_pattern_is_picked_up() {
        // Verify the exact rename pattern the hook uses:
        //   mv "$TMPFILE" "${TMPFILE/\/.tmp\./\/prs.}.json"
        // which turns .tmp.XXXXXX → prs.XXXXXX.json
        let dir = make_outbox();
        let tmp_name = ".tmp.Zakvof";
        // Simulate the bash rename: replace /.tmp. with /prs. then append .json
        let final_name = tmp_name.replace(".tmp.", "prs.").to_owned() + ".json";
        assert_eq!(final_name, "prs.Zakvof.json");
        assert!(
            !final_name.starts_with('.'),
            "final name must not start with dot"
        );

        write_presence(dir.path(), &final_name, "sess-hook", "idle");
        let ready = filter_ready(dir.path());
        assert_eq!(
            ready.len(),
            1,
            "hook-produced filename must be picked up by drain"
        );
    }

    #[test]
    fn test_skips_nonexistent_dir() {
        // drain_outbox returns (0,0) when dir doesn't exist — no panic.
        let entries = std::fs::read_dir("/nonexistent/outbox/path/xyz");
        assert!(entries.is_err(), "nonexistent dir returns error");
        // drain_outbox handles this gracefully (returns (0,0))
    }

    // -----------------------------------------------------------------------
    // Integration tests — use a real inline HTTP server via tokio
    // -----------------------------------------------------------------------

    /// Write a presence file using the EXACT atomic rename pattern the hook uses:
    ///   mktemp .tmp.XXXXXX  →  mv to prs.XXXXXX.json
    /// This is the producer-consumer contract. If the naming convention drifts
    /// on either side, this test catches it.
    fn write_hook_style(
        dir: &std::path::Path,
        suffix: &str,
        session_id: &str,
        state: &str,
    ) -> std::path::PathBuf {
        let tmp = dir.join(format!(".tmp.{}", suffix));
        let final_path = dir.join(format!("prs.{}.json", suffix));
        let json = serde_json::json!({
            "session_id": session_id,
            "state": state,
            "tool_name": "",
            "cwd": "/tmp",
            "transcript_path": "/tmp/transcript.jsonl"
        });
        fs::write(&tmp, serde_json::to_vec(&json).unwrap()).unwrap();
        fs::rename(&tmp, &final_path).unwrap();
        final_path
    }

    /// Spawn a minimal HTTP server that returns `status` for every request.
    /// Returns the bound address, shared request log, and a task handle (call .abort() when done).
    /// Uses Arc<Mutex> for paths so the test can inspect them without awaiting the server task.
    async fn spawn_http_server(
        status: u16,
    ) -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let paths_clone = paths.clone();

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };

                // Read until end of HTTP headers
                let mut buf = vec![0u8; 4096];
                let mut total = 0;
                loop {
                    let n = socket.read(&mut buf[total..]).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }

                // Extract path from request line
                let head = String::from_utf8_lossy(&buf[..total]).into_owned();
                let path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                paths_clone.lock().unwrap().push(path);

                // Drain body so reqwest doesn't hang waiting for it to be consumed
                let content_len = head
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                    .and_then(|l| l.split(':').nth(1))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let header_end = buf[..total]
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .unwrap()
                    + 4;
                let mut body_read = total - header_end;
                while body_read < content_len {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    body_read += n;
                }

                let resp = format!(
                    "HTTP/1.1 {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    status
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        (addr, paths, handle)
    }

    /// Simulate Runtime Host validation: a batch containing an over-length
    /// tool_name is rejected with 422, while a valid batch is accepted.
    async fn spawn_runtime_validation_server() -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::Mutex<Vec<(u16, Value)>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests: Arc<Mutex<Vec<(u16, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let requests_clone = requests.clone();

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };

                let mut request = Vec::with_capacity(4096);
                let header_end = loop {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    request.extend_from_slice(&buf[..n]);
                    if let Some(position) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(position + 4);
                    }
                };
                let Some(header_end) = header_end else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_len = headers
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("content-length:"))
                    .and_then(|line| line.split(':').nth(1))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while request.len().saturating_sub(header_end) < content_len {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }

                let body_end = header_end.saturating_add(content_len).min(request.len());
                let body = serde_json::from_slice::<Value>(&request[header_end..body_end])
                    .unwrap_or_else(|_| serde_json::json!({}));
                let events = body.get("events").and_then(Value::as_array);
                let rejects = events.is_some_and(|events| {
                    events.iter().any(|event| {
                        event
                            .get("tool_name")
                            .and_then(Value::as_str)
                            .is_some_and(|tool_name| tool_name.chars().count() > 128)
                    })
                });
                let transient = events.is_some_and(|events| {
                    events.iter().any(|event| {
                        event.get("tool_name").and_then(Value::as_str) == Some("transient")
                    })
                });
                let wrong_machine = events.is_some_and(|events| {
                    events
                        .iter()
                        .any(|event| event["tool_name"] == "wrong-machine")
                });
                let status = if wrong_machine {
                    403
                } else if rejects {
                    422
                } else if transient {
                    503
                } else {
                    204
                };
                requests_clone.lock().unwrap().push((status, body));
                let response_body = if wrong_machine {
                    r#"{"detail":{"code":"device_token_wrong_machine"}}"#
                } else if rejects {
                    r#"{"detail":[{"loc":["body","events",0,"tool_name"],"msg":"String should have at most 128 characters","type":"string_too_long"}]}"#
                } else {
                    ""
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                    response_body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        (addr, requests, handle)
    }

    /// A Runtime Host that, like the real one, cannot forward a request larger
    /// than one catalog frame: a multi-event body over `frame_limit` gets 413.
    /// Reports each request's status, body size and event dedupe keys on the
    /// returned channel, before answering it.
    async fn spawn_frame_limited_runtime_server(
        frame_limit: usize,
    ) -> (
        std::net::SocketAddr,
        std::sync::mpsc::Receiver<(u16, usize, Vec<String>)>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (record, requests) = std::sync::mpsc::channel();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut request = Vec::with_capacity(64 * 1024);
                let mut buf = vec![0u8; 64 * 1024];
                let header_end = loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    request.extend_from_slice(&buf[..n]);
                    if let Some(position) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(position + 4);
                    }
                };
                let Some(header_end) = header_end else {
                    continue;
                };
                let content_len = String::from_utf8_lossy(&request[..header_end])
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("content-length:"))
                    .and_then(|line| line.split(':').nth(1))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while request.len().saturating_sub(header_end) < content_len {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                let body_end = header_end.saturating_add(content_len).min(request.len());
                let body = serde_json::from_slice::<Value>(&request[header_end..body_end])
                    .unwrap_or_else(|_| json!({}));
                let keys: Vec<String> = body["events"]
                    .as_array()
                    .map(|events| {
                        events
                            .iter()
                            .map(|event| text_field(event.get("dedupe_key")))
                            .collect()
                    })
                    .unwrap_or_default();
                let status = if keys.len() > 1 && content_len > frame_limit {
                    413
                } else {
                    204
                };
                let _ = record.send((status, content_len, keys));
                let response =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (addr, requests, handle)
    }

    fn padded_progress_posts(
        dir: &Path,
        count: u64,
        pad_bytes: usize,
    ) -> Vec<PendingRuntimeEventPost> {
        let pad = "x".repeat(pad_bytes);
        (0..count)
            .map(|seq| {
                let event = json!({
                    "runtime_key": "omp:s1",
                    "session_id": "s1",
                    "provider": "omp",
                    "run_id": "r1",
                    "source": "omp_print",
                    "kind": "progress_signal",
                    "occurred_at": format!("2026-10-05T04:30:{seq:02}Z"),
                    "dedupe_key": format!("omp-print:s1:r1:stdout:{seq}"),
                    "payload": {"progress_kind": "omp_print_stream", "seq": seq, "live_text": pad},
                });
                let path = dir.join(format!("{seq}.json"));
                fs::write(&path, serde_json::to_vec(&event).unwrap()).unwrap();
                PendingRuntimeEventPost {
                    path: Some(path),
                    event,
                }
            })
            .collect()
    }

    fn runtime_test_client(addr: std::net::SocketAddr) -> crate::shipping::client::ShipperClient {
        runtime_test_client_with(addr, crate::pipeline::compressor::CompressionAlgo::Gzip)
    }

    fn runtime_test_client_with(
        addr: std::net::SocketAddr,
        algo: crate::pipeline::compressor::CompressionAlgo,
    ) -> crate::shipping::client::ShipperClient {
        let url = format!("http://{addr}");
        let cfg = crate::config::ShipperConfig::default().with_overrides(
            Some(&url),
            None,
            None,
            None,
            None,
            None,
        );
        crate::shipping::client::ShipperClient::with_compression(&cfg, algo).unwrap()
    }

    /// A Runtime Host that reads zstd runtime batches, or (like a host older
    /// than the encoding) refuses them with 422. Reports each request's
    /// content encoding, wire size and event dedupe keys.
    async fn spawn_encoding_runtime_server(
        accept_zstd: bool,
    ) -> (
        std::net::SocketAddr,
        std::sync::mpsc::Receiver<(String, usize, Vec<String>)>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (record, requests) = std::sync::mpsc::channel();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut request = Vec::new();
                let mut buf = vec![0u8; 64 * 1024];
                let header_end = loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    request.extend_from_slice(&buf[..n]);
                    if let Some(position) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(position + 4);
                    }
                };
                let Some(header_end) = header_end else {
                    continue;
                };
                let head = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
                let header = |name: &str| {
                    head.lines()
                        .find_map(|line| line.strip_prefix(name))
                        .map(|value| value.trim().to_string())
                };
                let content_len = header("content-length:")
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(0);
                let encoding = header("content-encoding:").unwrap_or_else(|| "identity".into());
                while request.len().saturating_sub(header_end) < content_len {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                let wire = &request[header_end..(header_end + content_len).min(request.len())];
                let body = match encoding.as_str() {
                    "zstd" if accept_zstd => zstd::stream::decode_all(wire).unwrap_or_default(),
                    "zstd" => Vec::new(),
                    _ => wire.to_vec(),
                };
                let keys: Vec<String> = serde_json::from_slice::<Value>(&body)
                    .ok()
                    .and_then(|body| {
                        body["events"].as_array().map(|events| {
                            events
                                .iter()
                                .map(|event| text_field(event.get("dedupe_key")))
                                .collect()
                        })
                    })
                    .unwrap_or_default();
                let status = if keys.is_empty() { 422 } else { 204 };
                let _ = record.send((encoding, content_len, keys));
                let response =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (addr, requests, handle)
    }

    /// A zstd client sends runtime batches encoded: the uplink, not the
    /// Runtime Host, bounds a backlog's drain, and the events compress.
    #[tokio::test(flavor = "current_thread")]
    async fn a_zstd_client_sends_runtime_batches_encoded() {
        let (addr, requests, server) = spawn_encoding_runtime_server(true).await;
        let dir = tempfile::tempdir().unwrap();
        let posts = padded_progress_posts(dir.path(), 20, 10 * 1024);
        let client =
            runtime_test_client_with(addr, crate::pipeline::compressor::CompressionAlgo::Zstd);

        let outcome = post_pending_runtime_event_files_with_outcome(&client, posts).await;
        server.abort();

        assert_eq!((outcome.sent, outcome.kept), (20, 0));
        let requests: Vec<_> = requests.try_iter().collect();
        assert_eq!(requests.len(), 1);
        let (encoding, wire_bytes, keys) = &requests[0];
        assert_eq!(encoding, "zstd");
        assert!(
            *wire_bytes < 20 * 1024,
            "200 KB of events took {wire_bytes} bytes"
        );
        assert_eq!(keys.len(), 20);
    }

    /// A Runtime Host older than the encoding refuses a zstd batch. That is no
    /// verdict on the events: the batch goes again plain, nothing is
    /// dead-lettered, and later batches skip the doomed encoded attempt.
    #[tokio::test(flavor = "current_thread")]
    async fn a_host_that_refuses_zstd_gets_the_same_batch_plain() {
        let (addr, requests, server) = spawn_encoding_runtime_server(false).await;
        let dir = tempfile::tempdir().unwrap();
        let client =
            runtime_test_client_with(addr, crate::pipeline::compressor::CompressionAlgo::Zstd);

        let first = padded_progress_posts(dir.path(), 4, 1024);
        let outcome = post_pending_runtime_event_files_with_outcome(&client, first).await;
        assert_eq!((outcome.sent, outcome.kept), (4, 0));
        let later = padded_progress_posts(dir.path(), 4, 1024);
        let outcome = post_pending_runtime_event_files_with_outcome(&client, later).await;
        server.abort();

        assert_eq!((outcome.sent, outcome.kept), (4, 0));
        let encodings: Vec<String> = requests.try_iter().map(|request| request.0).collect();
        assert_eq!(encodings, ["zstd", "identity", "identity"]);
        assert!(!dir.path().join(RUNTIME_EVENT_DEAD_LETTER_DIR).exists());
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            0,
            "every file removed"
        );
    }

    /// A refused zstd batch larger than a plain request may be is not resent
    /// plain as is: on a slow uplink that upload could miss the host's
    /// request timeout every time. It waits one pass and goes again in plain
    /// requests within the plain limit.
    #[tokio::test(flavor = "current_thread")]
    async fn a_refused_zstd_batch_too_big_to_send_plain_goes_again_in_plain_sized_requests() {
        let (addr, requests, server) = spawn_encoding_runtime_server(false).await;
        let dir = tempfile::tempdir().unwrap();
        let client =
            runtime_test_client_with(addr, crate::pipeline::compressor::CompressionAlgo::Zstd);

        let posts = padded_progress_posts(dir.path(), 30, 100 * 1024);
        let outcome = post_pending_runtime_event_files_with_outcome(&client, posts).await;
        assert_eq!(
            (outcome.sent, outcome.kept),
            (0, 30),
            "refused, kept, not dead-lettered"
        );
        let posts = padded_progress_posts(dir.path(), 30, 100 * 1024);
        let outcome = post_pending_runtime_event_files_with_outcome(&client, posts).await;
        server.abort();

        assert_eq!((outcome.sent, outcome.kept), (30, 0));
        let requests: Vec<_> = requests.try_iter().collect();
        assert_eq!(requests[0].0, "zstd");
        assert!(requests[1..]
            .iter()
            .all(|request| request.0 == "identity" && request.1 <= RUNTIME_EVENT_BATCH_BYTES));
        assert!(!dir.path().join(RUNTIME_EVENT_DEAD_LETTER_DIR).exists());
    }

    /// A session whose events outweigh one request goes out in requests no
    /// larger than the byte budget, each event once and in order. Counting
    /// events alone put 8.3 MiB in one request on 2026-10-05.
    #[tokio::test(flavor = "current_thread")]
    async fn runtime_events_are_sent_in_requests_bounded_by_bytes() {
        let (addr, requests, server) = spawn_frame_limited_runtime_server(usize::MAX).await;
        let dir = tempfile::tempdir().unwrap();
        let posts = padded_progress_posts(dir.path(), 60, 100 * 1024);

        let outcome =
            post_pending_runtime_event_files_with_outcome(&runtime_test_client(addr), posts).await;
        server.abort();

        assert_eq!((outcome.sent, outcome.kept), (60, 0));
        let requests: Vec<_> = requests.try_iter().collect();
        let sizes: Vec<usize> = requests.iter().map(|request| request.1).collect();
        assert!(
            sizes.len() >= 3,
            "6 MB of events cannot ride one request: {sizes:?}"
        );
        assert!(
            sizes.iter().all(|size| *size <= RUNTIME_EVENT_BATCH_BYTES),
            "every request fits the byte budget: {sizes:?}"
        );
        let delivered: Vec<String> = requests.into_iter().flat_map(|request| request.2).collect();
        let expected: Vec<String> = (0..60)
            .map(|seq| format!("omp-print:s1:r1:stdout:{seq}"))
            .collect();
        assert_eq!(delivered, expected, "each event once, in order");
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            0,
            "every file removed"
        );
    }

    /// A 413 rejects the request, not its events: they are resent one per
    /// request, none is dead-lettered, and nothing is left queued. The Runtime
    /// Host used to answer this case with a retryable 503, forever.
    #[tokio::test(flavor = "current_thread")]
    async fn a_request_too_large_for_the_runtime_host_is_resent_one_event_at_a_time() {
        let (addr, requests, server) = spawn_frame_limited_runtime_server(256 * 1024).await;
        let dir = tempfile::tempdir().unwrap();
        let posts = padded_progress_posts(dir.path(), 8, 100 * 1024);

        let outcome =
            post_pending_runtime_event_files_with_outcome(&runtime_test_client(addr), posts).await;
        server.abort();

        assert_eq!((outcome.sent, outcome.kept), (8, 0));
        assert!(outcome.permanent_rejections.is_empty());
        let requests: Vec<_> = requests.try_iter().collect();
        assert_eq!(requests[0].0, 413, "the 800 KB request is refused whole");
        assert!(requests[1..]
            .iter()
            .all(|request| request.0 == 204 && request.2.len() == 1));
        let delivered: Vec<String> = requests[1..]
            .iter()
            .flat_map(|request| request.2.clone())
            .collect();
        let expected: Vec<String> = (0..8)
            .map(|seq| format!("omp-print:s1:r1:stdout:{seq}"))
            .collect();
        assert_eq!(delivered, expected, "each event once, in order");
        assert!(!dir.path().join(RUNTIME_EVENT_DEAD_LETTER_DIR).exists());
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            0,
            "every file removed"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_drain_outbox_success_deletes_file() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        let (addr, paths, server) = spawn_http_server(204).await;
        let dir = tempfile::tempdir().unwrap();

        // Write one file using the exact hook rename pattern
        let f = write_hook_style(dir.path(), "OK1234", "sess-ok", "thinking");

        let url = format!("http://{}", addr);
        let cfg = ShipperConfig::default().with_overrides(Some(&url), None, None, None, None, None);
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let (sent, kept) = drain_outbox(dir.path(), &client).await;

        assert_eq!(sent, 1, "one event should be sent");
        assert_eq!(kept, 0);
        assert!(!f.exists(), "file must be deleted after successful POST");

        // Verify the server received exactly 1 POST to the presence endpoint
        server.abort();
        let logged = paths.lock().unwrap().clone();
        assert_eq!(logged.len(), 1);
        assert_eq!(logged[0], "/api/agents/presence");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_and_claim_commit_even_with_a_broken_file_inbox() {
        let temp = tempfile::tempdir().unwrap();
        let claims_dir = temp.path().join("claims");
        let registry = crate::turn_claims::TurnClaimRegistry::new(claims_dir.clone());
        let session_id = uuid::Uuid::new_v4().to_string();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let run_id = uuid::Uuid::new_v4().to_string();
        registry
            .claim(&run_id, &session_id, &thread_id, None, None, "claude")
            .unwrap();

        let outbox = temp.path().join("runtime-events");
        fs::write(&outbox, b"outbox path is a file").unwrap();
        let event = json!({
            "runtime_key": format!("claude:{session_id}"),
            "session_id": session_id.clone(),
            "thread_id": thread_id.clone(),
            "run_id": run_id.clone(),
            "provider": "claude",
            "source": "claude_print",
            "kind": "terminal_signal",
            "occurred_at": "2026-10-06T12:00:00Z",
            "dedupe_key": format!("claude-print:{session_id}:{run_id}:terminal"),
            "payload": {
                "terminal_state": "run_completed",
                "invocation": {"state": "closed", "pending_count": 2}
            }
        });

        let (retained, safe_to_retire) = retain_and_enqueue_terminal_event(
            &registry,
            &outbox,
            &run_id,
            "run_completed",
            None,
            event.clone(),
        )
        .unwrap();
        assert_eq!(retained, Some(event.clone()));
        assert!(safe_to_retire);
        let reopened = crate::turn_claims::TurnClaimRegistry::new(claims_dir.clone());
        let recovered = reopened.read(&run_id).unwrap();
        assert_eq!(recovered.state, "terminal");
        assert!(recovered.terminal_event_handed_off);
        assert_eq!(recovered.terminal_event, Some(event.clone()));
        assert_eq!(crate::execution_journal::all(&claims_dir), vec![event]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_drain_runtime_event_outbox_success_deletes_file() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        let (addr, paths, server) = spawn_http_server(204).await;
        let dir = tempfile::tempdir().unwrap();
        let f = write_runtime_event(dir.path(), "rte.ok.json", "sess-runtime-ok");

        let url = format!("http://{}", addr);
        let cfg = ShipperConfig::default().with_overrides(Some(&url), None, None, None, None, None);
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let (sent, kept) = drain_runtime_event_outbox(dir.path(), &client).await;

        assert_eq!(sent, 1);
        assert_eq!(kept, 0);
        assert!(
            !f.exists(),
            "runtime event file must be deleted after successful POST"
        );

        server.abort();
        let logged = paths.lock().unwrap().clone();
        assert_eq!(logged.len(), 1);
        assert_eq!(logged[0], "/api/agents/runtime/events/batch");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_drain_runtime_event_outbox_failure_keeps_file() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        let (addr, _paths, server) = spawn_http_server(503).await;
        let dir = tempfile::tempdir().unwrap();
        let f = write_runtime_event(dir.path(), "rte.retry.json", "sess-runtime-retry");

        let url = format!("http://{}", addr);
        let cfg = ShipperConfig::default().with_overrides(Some(&url), None, None, None, None, None);
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let (sent, kept) = drain_runtime_event_outbox(dir.path(), &client).await;

        assert_eq!(sent, 0);
        assert_eq!(kept, 1);
        assert!(f.exists(), "runtime event file must remain for retry");

        server.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wrong_machine_preserves_foreign_event_and_retries_local_auth_failure() {
        let (addr, _, server) = spawn_runtime_validation_server().await;
        let dir = tempfile::tempdir().unwrap();
        let mut client = runtime_test_client(addr);
        client.machine_name = "local".into();
        let (_, event) = write_runtime_event_with_tool_name(
            dir.path(),
            "bad.json",
            "same",
            Some("wrong-machine"),
        );
        let (local, mut own) = write_runtime_event_with_tool_name(
            dir.path(),
            "local.json",
            "other",
            Some("wrong-machine"),
        );
        own["device_id"] = serde_json::json!("local");
        fs::write(&local, serde_json::to_vec(&own).unwrap()).unwrap();
        write_runtime_event_with_tool_name(dir.path(), "good.json", "same", None);
        assert_eq!(
            drain_runtime_event_outbox(dir.path(), &client).await,
            (1, 1)
        );
        assert!(local.exists());
        let evidence = fs::read_dir(dir.path().join(RUNTIME_EVENT_DEAD_LETTER_DIR))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(evidence.path()).unwrap()).unwrap();
        assert_eq!(saved["event"], event);
        assert_eq!(saved["status_code"], 403);
        server.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn journal_isolates_foreign_403_and_keeps_local_403_and_missing_receipt() {
        use crate::execution_journal as journal;
        let (addr, requests, server) = spawn_runtime_validation_server().await;
        let dir = tempfile::tempdir().unwrap();
        let mut client = runtime_test_client(addr);
        client.machine_name = "local".into();
        let events = [
            serde_json::json!({"kind":"terminal_signal","session_id":"a","device_id":"other","tool_name":"wrong-machine"}),
            serde_json::json!({"kind":"binding_signal","session_id":"a"}),
            serde_json::json!({"kind":"terminal_signal","session_id":"b","device_id":"local","tool_name":"wrong-machine"}),
        ];
        journal::append(dir.path(), &events).unwrap();
        let batch = journal::pending(dir.path(), None).unwrap();
        assert_eq!(journal::send(&client, batch.records).await, 1);
        let batch = journal::pending(dir.path(), Some("a")).unwrap();
        assert_eq!(batch.rejected, 1);
        assert_eq!(batch.count, 2);
        assert_eq!(batch.records[0].event, events[1]);
        assert_eq!(journal::send(&client, batch.records).await, 0);
        assert_eq!(journal::pending(dir.path(), None).unwrap().count, 2);
        assert_eq!(journal::all(dir.path()), events);
        assert!(requests
            .lock()
            .unwrap()
            .iter()
            .any(|(code, body)| *code == 204 && body["events"][0]["device_id"] == "local"));
        server.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_runtime_event_poison_pill_does_not_wedge_valid_terminal() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        let (addr, requests, server) = spawn_runtime_validation_server().await;
        let dir = tempfile::tempdir().unwrap();
        let (poison, poison_event) = write_runtime_event_with_tool_name(
            dir.path(),
            "rte.poison.json",
            "sess-poison",
            Some(&"x".repeat(129)),
        );
        let (terminal, terminal_event) = write_runtime_event_with_tool_name(
            dir.path(),
            "rte.terminal.json",
            "sess-terminal",
            None,
        );

        let url = format!("http://{addr}");
        let cfg = ShipperConfig::default().with_overrides(Some(&url), None, None, None, None, None);
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let (sent, kept) = drain_runtime_event_outbox(dir.path(), &client).await;
        server.abort();
        let requests = requests.lock().unwrap().clone();

        assert_eq!(
            sent,
            1,
            "reproduction: permanently rejected event wedged valid event (sent={sent}, kept={kept}, requests={requests:?})"
        );
        assert_eq!(kept, 0);
        assert!(
            !terminal.exists(),
            "valid terminal must be removed after delivery"
        );
        assert!(!poison.exists(), "poison event must leave the ready queue");
        let dead_letters = fs::read_dir(dir.path().join(RUNTIME_EVENT_DEAD_LETTER_DIR))
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
            .collect::<Vec<_>>();
        assert_eq!(dead_letters.len(), 1, "poison event must be dead-lettered");
        let evidence: Value = serde_json::from_slice(&fs::read(&dead_letters[0]).unwrap()).unwrap();
        assert_eq!(evidence["event"], poison_event);
        assert_eq!(evidence["status_code"], 422);
        assert_eq!(
            evidence["response_body"],
            r#"{"detail":[{"loc":["body","events",0,"tool_name"],"msg":"String should have at most 128 characters","type":"string_too_long"}]}"#
        );
        assert!(
            requests.iter().any(|(status, body)| {
                *status == 204
                    && body
                        .get("events")
                        .and_then(Value::as_array)
                        .is_some_and(|events| events == std::slice::from_ref(&terminal_event))
            }),
            "the valid terminal must reach the server in its own accepted request"
        );
        assert!(
            requests.iter().any(|(status, body)| {
                *status == 422
                    && body
                        .get("events")
                        .and_then(Value::as_array)
                        .is_some_and(|events| events.contains(&poison_event))
            }),
            "the server must observe the actual validation rejection"
        );
    }
    #[tokio::test(flavor = "current_thread")]
    async fn transient_during_rejection_isolation_keeps_later_events() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        let (addr, requests, server) = spawn_runtime_validation_server().await;
        let dir = tempfile::tempdir().unwrap();
        let session_id = "sess-rejection";
        let (poison, mut poison_event) = write_runtime_event_with_tool_name(
            dir.path(),
            "rte.a-poison.json",
            session_id,
            Some(&"x".repeat(129)),
        );
        let (transient, mut transient_event) = write_runtime_event_with_tool_name(
            dir.path(),
            "rte.b-transient.json",
            session_id,
            Some("transient"),
        );
        let (later, mut later_event) = write_runtime_event_with_tool_name(
            dir.path(),
            "rte.c-later.json",
            session_id,
            Some("later"),
        );
        poison_event["occurred_at"] = json!("2026-05-20T21:06:20Z");
        poison_event["dedupe_key"] = json!("rejection-poison");
        transient_event["occurred_at"] = json!("2026-05-20T21:06:21Z");
        transient_event["dedupe_key"] = json!("rejection-transient");
        later_event["occurred_at"] = json!("2026-05-20T21:06:22Z");
        later_event["dedupe_key"] = json!("rejection-later");
        fs::write(&poison, serde_json::to_vec(&poison_event).unwrap()).unwrap();
        fs::write(&transient, serde_json::to_vec(&transient_event).unwrap()).unwrap();
        fs::write(&later, serde_json::to_vec(&later_event).unwrap()).unwrap();

        let url = format!("http://{addr}");
        let cfg = ShipperConfig::default().with_overrides(Some(&url), None, None, None, None, None);
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let (sent, kept) = drain_runtime_event_outbox(dir.path(), &client).await;
        server.abort();
        let requests = requests.lock().unwrap().clone();

        assert_eq!(sent, 0);
        assert_eq!(kept, 2);
        assert!(!poison.exists());
        assert!(transient.exists());
        assert!(later.exists());
        assert!(requests.iter().any(|(status, body)| {
            *status == 503
                && body
                    .get("events")
                    .and_then(Value::as_array)
                    .is_some_and(|events| events == std::slice::from_ref(&transient_event))
        }));
        assert!(!requests.iter().any(|(status, body)| {
            *status == 204
                && body
                    .get("events")
                    .and_then(Value::as_array)
                    .is_some_and(|events| events.contains(&later_event))
        }));
    }

    #[test]
    fn a_phase_signal_outside_the_contract_never_reaches_the_outbox() {
        // `tool` is the phase codex_exec actually shipped. Ingest now rejects it,
        // which dead-letters the event, so the producer must fail here first.
        let dir = tempfile::tempdir().unwrap();
        let event = json!({"kind": "phase_signal", "phase": "tool", "session_id": "sess"});
        let outcome = enqueue_runtime_event(dir.path(), &event);
        assert!(
            outcome.is_err(),
            "a phase outside the contract must be refused at the producer"
        );
        let queued = fs::read_dir(dir.path()).unwrap().flatten().count();
        assert_eq!(queued, 0, "a refused event must not reach the queue");
    }

    #[test]
    fn contract_phases_and_state_bearing_kinds_still_enqueue() {
        let dir = tempfile::tempdir().unwrap();
        for phase in crate::managed_phase_contract::WIRE_PHASES {
            let event = json!({"kind": "phase_signal", "phase": phase, "session_id": "sess"});
            enqueue_runtime_event(dir.path(), &event).unwrap();
        }
        // A terminal legitimately ships `finished`, which is local-health-only.
        let terminal =
            json!({"kind": "terminal_signal", "phase": "finished", "session_id": "sess"});
        enqueue_runtime_event(dir.path(), &terminal).unwrap();
        // And a terminal is never gated on vocabulary at all.
        let odd = json!({"kind": "terminal_signal", "phase": "tool", "session_id": "sess"});
        enqueue_runtime_event(dir.path(), &odd).unwrap();
    }
    #[tokio::test(flavor = "current_thread")]
    async fn pathless_status_rejection_keeps_one_slot_and_newer_observation_recovers() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        let (addr, requests, server) = spawn_runtime_validation_server().await;
        let dir = tempfile::tempdir().unwrap();
        let rejected = json!({
            "session_id": "sess-slot",
            "kind": "progress_signal",
            "tool_name": "x".repeat(129),
        });
        let first = PendingRuntimeEventPost::from_event(rejected);

        let url = format!("http://{addr}");
        let cfg = ShipperConfig::default().with_overrides(Some(&url), None, None, None, None, None);
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let outcome = post_pending_runtime_event_files_with_outcome(&client, vec![first]).await;
        assert_eq!(outcome.sent, 0);
        assert_eq!(outcome.kept, 1);
        assert_eq!(outcome.permanent_rejections.len(), 1);
        assert_eq!(outcome.permanent_rejections[0].status, 422);
        assert!(
            !dir.path().join(RUNTIME_EVENT_DEAD_LETTER_DIR).exists(),
            "a rejected status slot has no filesystem dead-letter"
        );
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            0,
            "pathless status rejection cannot grow the outbox"
        );

        let recovered = json!({
            "session_id": "sess-slot",
            "kind": "progress_signal",
            "tool_name": "bash",
        });
        let outcome = post_pending_runtime_event_files_with_outcome(
            &client,
            vec![PendingRuntimeEventPost::from_event(recovered)],
        )
        .await;
        server.abort();

        assert_eq!(
            outcome.sent, 1,
            "a newer observation can recover after upgrade"
        );
        assert_eq!(outcome.kept, 0);
        assert!(outcome.permanent_rejections.is_empty());
        let requests = requests.lock().unwrap().clone();
        assert!(requests.iter().any(|(status, _)| *status == 422));
        assert!(requests.iter().any(|(status, _)| *status == 204));
    }

    #[test]
    fn status_rejection_diagnostics_are_bounded_and_single_line() {
        let body = format!(
            "detail:\n{}",
            "x".repeat(RUNTIME_EVENT_RESPONSE_LOG_CHARS + 10)
        );
        let safe = safe_response_body(&body);
        assert!(!safe.contains('\n'));
        assert!(safe.ends_with('…'));
        assert!(safe.chars().count() <= RUNTIME_EVENT_RESPONSE_LOG_CHARS + 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn observation_cooldown_does_not_delay_a_durable_terminal() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for response in [
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 30\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0_u8; 4096];
                let header_end = loop {
                    let read = socket.read(&mut buffer).await.unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let length = String::from_utf8_lossy(&request[..header_end])
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    }).unwrap();
                while request.len() < header_end + length {
                    let read = socket.read(&mut buffer).await.unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                }
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = runtime_test_client(address);
        let observed = PendingRuntimeEventPost::from_event(json!({
            "session_id": "session", "kind": "phase_signal", "dedupe_key": "observed",
        }));
        assert_eq!(
            post_pending_runtime_event_files(&client, vec![observed]).await,
            (0, 1)
        );
        let terminal = PendingRuntimeEventPost::from_event(json!({
            "session_id": "session", "kind": "terminal_signal", "dedupe_key": "terminal",
        }));
        let delivered = tokio::time::timeout(
            Duration::from_secs(5),
            post_pending_runtime_event_files(&client, vec![terminal]),
        )
        .await;
        server.abort();
        let _ = server.await;
        assert_eq!(
            delivered.expect("terminal must not wait on the 30s observation cooldown"),
            (1, 0)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn throttled_observation_pass_does_not_sleep_and_hold_back_a_later_terminal() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // engine-compat 2026-12-07 (Release run 47880390448): a pass that held
        // only a throttled observation slept out its 30 s Retry-After, and the
        // session's terminal, written a moment later, waited behind that pass.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = requests.clone();
        let server = tokio::spawn(async move {
            for response in [
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 30\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0_u8; 4096];
                loop {
                    let read = socket.read(&mut buffer).await.unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                        let length = String::from_utf8_lossy(&request[..end])
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                counted.fetch_add(1, Ordering::SeqCst);
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = runtime_test_client(address);
        let observed = || {
            PendingRuntimeEventPost::from_event(json!({
                "session_id": "session", "kind": "phase_signal", "dedupe_key": "observed",
            }))
        };
        assert_eq!(
            post_pending_runtime_event_files(&client, vec![observed()]).await,
            (0, 1)
        );
        let waited = tokio::time::timeout(
            Duration::from_secs(1),
            post_pending_runtime_event_files(&client, vec![observed()]),
        )
        .await
        .expect("a throttled observation pass must return, not sleep out its Retry-After");
        assert_eq!(waited, (0, 1));
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "nothing is sent on a throttled lane"
        );

        let terminal = PendingRuntimeEventPost::from_event(json!({
            "session_id": "session", "kind": "terminal_signal", "dedupe_key": "terminal",
        }));
        let delivered = tokio::time::timeout(
            Duration::from_secs(5),
            post_pending_runtime_event_files(&client, vec![observed(), terminal]),
        )
        .await
        .expect("the observation and its terminal go together on the lifecycle lane");
        server.abort();
        let _ = server.await;
        assert_eq!(delivered, (2, 0));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rate_limited_runtime_events_are_retried_not_dead_lettered() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        // 429 is a 4xx, but a later attempt succeeds. Dead-lettering it would
        // lose terminal signals exactly when the outbox is busiest -- the same
        // class of loss that poison isolation exists to prevent.
        let (addr, _paths, server) = spawn_http_server(429).await;
        let dir = tempfile::tempdir().unwrap();
        let event = write_runtime_event(dir.path(), "rte.rate-limited.json", "sess-throttled");

        let url = format!("http://{addr}");
        let cfg = ShipperConfig::default().with_overrides(Some(&url), None, None, None, None, None);
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let (sent, kept) = drain_runtime_event_outbox(dir.path(), &client).await;
        server.abort();

        assert_eq!(sent, 0);
        assert_eq!(kept, 1, "a rate-limited event must stay queued for retry");
        assert!(event.exists(), "rate-limited event must remain on disk");

        let dead_letter_dir = dir.path().join(RUNTIME_EVENT_DEAD_LETTER_DIR);
        let dead_letters = fs::read_dir(&dead_letter_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.extension().and_then(|value| value.to_str()) == Some("json")
                    })
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(
            dead_letters, 0,
            "a rate limit must never dead-letter an event"
        );
    }

    #[test]
    fn test_collect_runtime_event_outbox_deletes_malformed_files() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("rte.bad.json");
        let scalar = dir.path().join("rte.scalar.json");
        fs::write(&bad, b"not valid json").unwrap();
        fs::write(&scalar, b"[]").unwrap();

        let posts = collect_runtime_event_outbox(dir.path());

        assert!(posts.is_empty());
        assert!(
            !bad.exists(),
            "malformed runtime event file must be deleted"
        );
        assert!(
            !scalar.exists(),
            "non-object runtime event file must be deleted"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_drain_outbox_result_returns_sent_phase_signal() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        let (addr, _paths, server) = spawn_http_server(204).await;
        let dir = tempfile::tempdir().unwrap();
        let db = tempfile::NamedTempFile::new().unwrap();

        write_hook_style(dir.path(), "SIG123", "sess-signal", "needs_user");

        let url = format!("http://{}", addr);
        let cfg = ShipperConfig::default().with_overrides(
            Some(&url),
            None,
            Some(db.path()),
            None,
            None,
            None,
        );
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let result =
            drain_outbox_with_local_state_result(dir.path(), &client, Some(db.path())).await;

        assert_eq!(result.sent, 1);
        assert_eq!(result.kept, 0);
        assert_eq!(result.signals.len(), 1);
        assert_eq!(result.signals[0].session_id, "sess-signal");
        assert_eq!(result.signals[0].provider, "claude");
        assert_eq!(result.signals[0].phase, "needs_user");
        assert_eq!(
            result.signals[0].transcript_path,
            Some(PathBuf::from("/tmp/transcript.jsonl"))
        );

        server.abort();
    }

    #[test]
    fn test_collect_outbox_result_returns_signal_before_post() {
        let dir = tempfile::tempdir().unwrap();
        let db = tempfile::NamedTempFile::new().unwrap();

        let f = write_hook_style(dir.path(), "FAST123", "sess-fast", "thinking");

        let result = collect_outbox_with_local_state_result(dir.path(), Some(db.path()));

        assert_eq!(result.signals.len(), 1);
        assert_eq!(result.signals[0].session_id, "sess-fast");
        assert_eq!(result.signals[0].phase, "thinking");
        assert_eq!(result.posts.len(), 1);
        assert!(
            f.exists(),
            "presence file should remain until the POST/delete phase completes"
        );
    }

    #[test]
    fn test_collect_outbox_persists_managed_transcript_binding_before_post() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let dir = tempfile::tempdir().unwrap();
        let db = tempfile::NamedTempFile::new().unwrap();
        drop(crate::state::db::open_db(Some(db.path())).unwrap());
        let transcript = tempfile::NamedTempFile::new().unwrap();
        let path = dir.path().join("prs.MANAGED.json");
        let payload = serde_json::json!({
            "session_id": "managed-session",
            "state": "thinking",
            "provider": "claude",
            "control_path": "managed",
            "provider_session_id":"native",
            "transcript_path": transcript.path(),
        });
        fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();
        std::process::Command::new("touch")
            .args(["-t", "197001020000", path.to_str().unwrap()])
            .status()
            .expect("touch failed");

        let result = collect_outbox_with_local_state_result(dir.path(), Some(db.path()));

        assert_eq!(result.posts.len(), 1);
        let conn = crate::state::db::open_db(Some(db.path())).unwrap();
        let row: (String, String, String) = conn
            .query_row(
                "SELECT path, session_id, provider FROM session_binding",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            PathBuf::from(&row.0),
            fs::canonicalize(transcript.path()).unwrap()
        );
        assert_eq!(row.1, "managed-session");
        assert_eq!(row.2, "claude");
        let bindings = crate::state::session_binding::SessionBinding::new(&conn);
        assert!(!bindings
            .bind_from_hook(&row.0, "other", "claude", Some("native"))
            .unwrap());
        assert!(!bindings
            .bind_from_hook(&row.0, "managed-session", "claude", Some("other"))
            .unwrap());
        assert_eq!(
            bindings
                .get_with_thread_for_provider(&row.0, "claude")
                .unwrap(),
            Some(("managed-session".into(), Some("native".into())))
        );
    }

    #[test]
    fn test_collect_outbox_persists_antigravity_managed_binding_intent() {
        let dir = tempfile::tempdir().unwrap();
        let db = tempfile::NamedTempFile::new().unwrap();
        drop(crate::state::db::open_db(Some(db.path())).unwrap());
        let transcript = dir
            .path()
            .join("brain/conversation/.system_generated/logs/transcript_full.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, b"canonical snapshot\n").unwrap();
        let mirror = transcript.with_file_name("transcript.jsonl");
        fs::write(&mirror, b"truncated summary\n").unwrap();
        let path = dir.path().join("prs.ANTIGRAVITY.json");
        let payload = serde_json::json!({
            "session_id": "antigravity-session",
            "state": "idle",
            "provider": "antigravity",
            "control_path": "managed",
            "transcript_path": mirror,
        });
        fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();

        let result = collect_outbox_with_local_state_result(dir.path(), Some(db.path()));

        assert_eq!(result.posts.len(), 1);
        let conn = crate::state::db::open_db(Some(db.path())).unwrap();
        let row: (String, String, String) = conn
            .query_row(
                "SELECT path, session_id, provider FROM session_binding",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(PathBuf::from(row.0), fs::canonicalize(&transcript).unwrap());
        assert_eq!(row.1, "antigravity-session");
        assert_eq!(row.2, "antigravity");
    }

    #[test]
    fn failing_binding_writes_are_one_bind_per_transcript_and_heal_when_the_database_does() {
        // The 2026-12-01 storm: a broken local database, a growing pile of
        // retained managed-binding intents, and a warning per intent per pass.
        let dir = tempfile::tempdir().unwrap();
        let db = tempfile::NamedTempFile::new().unwrap();
        let conn = crate::state::db::open_db(Some(db.path())).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER injected_binding_failure BEFORE INSERT ON session_binding
             BEGIN SELECT RAISE(ABORT, 'injected disk I/O error'); END;",
        )
        .unwrap();
        let busy = tempfile::NamedTempFile::new().unwrap();
        let quiet = tempfile::NamedTempFile::new().unwrap();
        let write_event = |name: String, session_id: &str, transcript: &Path| {
            let payload = serde_json::json!({
                "session_id": session_id,
                "state": "running",
                "provider": "claude",
                "control_path": "managed",
                "transcript_path": transcript,
            });
            fs::write(dir.path().join(name), serde_json::to_vec(&payload).unwrap()).unwrap();
        };
        for n in 0..40 {
            write_event(format!("prs.busy-{n:03}.json"), "busy-session", busy.path());
        }
        write_event("prs.quiet.json".to_string(), "quiet-session", quiet.path());

        let payloads: Vec<(PathBuf, PresenceOutboxPayload)> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let payload = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                (path, payload)
            })
            .collect();
        let mut pass = LocalStatePass::default();
        let persisted = persist_managed_bindings(&payloads, &conn, &mut pass);
        assert!(persisted.is_empty());
        assert_eq!(
            pass.failures, 2,
            "41 retained intents for two transcripts are two binds, not 41"
        );

        // A full pass keeps every intent on disk and posts none of them.
        for _ in 0..3 {
            let result = collect_outbox_with_local_state_result(dir.path(), Some(db.path()));
            assert!(result.posts.is_empty());
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 41);

        // The database heals; the next pass persists both bindings with no
        // operator step and releases the intents.
        conn.execute_batch("DROP TRIGGER injected_binding_failure;")
            .unwrap();
        let result = collect_outbox_with_local_state_result(dir.path(), Some(db.path()));
        assert!(!result.posts.is_empty());
        let mut bound: Vec<String> = conn
            .prepare("SELECT session_id FROM session_binding ORDER BY session_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        bound.sort();
        assert_eq!(bound, ["busy-session", "quiet-session"]);
        let mut pass = LocalStatePass::default();
        assert_eq!(
            persist_managed_bindings(&payloads, &conn, &mut pass).len(),
            payloads.len()
        );
        assert_eq!(pass.failures, 0);
    }

    #[test]
    fn test_collect_outbox_attributes_an_inherited_antigravity_worker_event_to_the_worker() {
        // A worker runs inside its parent's process with the parent's managed
        // session id. A hook that trusts that id must not bind the worker's
        // transcript to the parent or post the worker's tools as its phase.
        let parent = "0b7e6a3c-1d2f-4e5a-9b8c-7d6e5f4a3b2c";
        let child = "1c8f7b4d-2e3a-4f6b-8c9d-0e1f2a3b4c5d";
        let dir = tempfile::tempdir().unwrap();
        let db = tempfile::NamedTempFile::new().unwrap();
        drop(crate::state::db::open_db(Some(db.path())).unwrap());
        let brain = dir.path().join("brain");
        let sidecars = brain.join(parent).join(".system_generated/subagents");
        fs::create_dir_all(&sidecars).unwrap();
        fs::write(
            sidecars.join(format!("{child}.json")),
            format!(r#"{{"conversationId":"{child}","subagentDescriptor":{{"typeName":"self"}},"state":"SUBAGENT_STATE_ALIVE"}}"#),
        )
        .unwrap();
        let transcript = brain
            .join(child)
            .join(".system_generated/logs/transcript_full.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, b"{}\n").unwrap();
        let outbox = dir.path().join("outbox");
        fs::create_dir_all(&outbox).unwrap();
        fs::write(
            outbox.join("prs.WORKER.json"),
            serde_json::to_vec(&serde_json::json!({
                "session_id": "managed-parent-session",
                "state": "running",
                "tool_name": "run_command",
                "provider": "antigravity",
                "control_path": "managed",
                "transcript_path": transcript,
            }))
            .unwrap(),
        )
        .unwrap();

        let result = collect_outbox_with_local_state_result(&outbox, Some(db.path()));

        assert_eq!(result.posts.len(), 1);
        let posted: Value = serde_json::from_slice(&result.posts[0].bytes).unwrap();
        assert_eq!(posted["session_id"], child);
        assert_eq!(posted["control_path"], "unmanaged");
        let conn = crate::state::db::open_db(Some(db.path())).unwrap();
        let bindings: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_binding", [], |row| row.get(0))
            .unwrap();
        assert_eq!(bindings, 0);
    }

    #[test]
    fn test_empty_outbox_does_not_open_local_phase_db() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("engine.db");

        let result = collect_outbox_with_local_state_result(dir.path(), Some(&db_path));

        assert!(result.signals.is_empty());
        assert!(result.posts.is_empty());
        assert!(
            !db_path.exists(),
            "empty outbox ticks should not touch SQLite on the daemon hot loop"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_drain_outbox_network_error_keeps_file() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        use tokio::net::TcpListener;

        // Server that accepts then immediately drops the socket — reqwest gets
        // a connection-closed error without a response, which makes post_json return Err.
        // This is faster and more reliable than pointing at a closed port (avoids timeout).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                drop(socket); // close immediately, no response written
            }
        });

        let url = format!("http://{}", addr);
        let cfg = ShipperConfig::default().with_overrides(Some(&url), None, None, None, None, None);
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let f = write_hook_style(dir.path(), "ERR123", "sess-err", "running");

        let (sent, kept) = drain_outbox(dir.path(), &client).await;

        assert_eq!(sent, 0);
        assert_eq!(kept, 1, "file must be kept when POST fails");
        assert!(f.exists(), "file must not be deleted on network error");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_presence_post_timeout_keeps_file() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = socket.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                });
            }
        });

        let url = format!("http://{}", addr);
        let cfg = ShipperConfig::default().with_overrides(Some(&url), None, None, None, None, None);
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let files = (0..8)
            .map(|index| {
                write_hook_style(
                    dir.path(),
                    &format!("SLOW{index}"),
                    &format!("sess-slow-{index}"),
                    "thinking",
                )
            })
            .collect::<Vec<_>>();
        let db_path = dir.path().join("state.db");
        let posts = collect_outbox_with_local_state_result(dir.path(), Some(&db_path)).posts;

        let started = std::time::Instant::now();
        let (sent, kept) =
            post_pending_presence_files_with_timeout(&client, posts, Duration::from_millis(50))
                .await;

        assert_eq!(sent, 0);
        assert_eq!(kept, 8, "slow presence POSTs should be retried later");
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "timeouts must be concurrent rather than queued file by file"
        );
        assert!(
            files.iter().all(|file| file.exists()),
            "files must remain after a presence POST timeout"
        );

        server.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_drain_outbox_result_returns_phase_signal_when_post_fails() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        let (addr, _paths, server) = spawn_http_server(503).await;
        let dir = tempfile::tempdir().unwrap();
        let db = tempfile::NamedTempFile::new().unwrap();

        let f = write_hook_style(dir.path(), "LOCAL123", "sess-local", "thinking");

        let url = format!("http://{}", addr);
        let cfg = ShipperConfig::default().with_overrides(
            Some(&url),
            None,
            Some(db.path()),
            None,
            None,
            None,
        );
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let result =
            drain_outbox_with_local_state_result(dir.path(), &client, Some(db.path())).await;

        assert_eq!(result.sent, 0);
        assert_eq!(result.kept, 1);
        assert_eq!(result.signals.len(), 1);
        assert_eq!(result.signals[0].session_id, "sess-local");
        assert_eq!(result.signals[0].phase, "thinking");
        assert!(
            f.exists(),
            "file must still be retried for presence delivery"
        );

        server.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_drain_outbox_dot_files_never_posted() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        // Server that accepts exactly 1 request (the real prs.* file)
        let (addr, paths, server) = spawn_http_server(204).await;
        let dir = tempfile::tempdir().unwrap();

        // Dot-prefixed files — must be skipped by drain
        let tmp_in_progress = dir.path().join(".tmp.ABC123");
        let old_bad_pattern = dir.path().join(".tmp.ABC123.json"); // the bug we fixed
        fs::write(&tmp_in_progress, b"{}").unwrap();
        fs::write(
            &old_bad_pattern,
            serde_json::to_vec(&serde_json::json!({
                "session_id": "sess-dot", "state": "thinking"
            }))
            .unwrap(),
        )
        .unwrap();

        // One real file using correct hook pattern
        let real = write_hook_style(dir.path(), "REAL01", "sess-real", "idle");

        let url = format!("http://{}", addr);
        let cfg = ShipperConfig::default().with_overrides(Some(&url), None, None, None, None, None);
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let (sent, kept) = drain_outbox(dir.path(), &client).await;

        assert_eq!(sent, 1, "only the real file should be sent");
        assert_eq!(kept, 0);
        assert!(!real.exists(), "real file deleted");
        assert!(tmp_in_progress.exists(), ".tmp file must not be touched");
        assert!(
            old_bad_pattern.exists(),
            "old .tmp.*.json pattern must be skipped (the bug we fixed)"
        );

        server.abort();
        let logged = paths.lock().unwrap().clone();
        assert_eq!(
            logged.len(),
            1,
            "only 1 POST — dot files must not be POSTed"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_drain_outbox_coalesces_same_session() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        let (addr, paths, server) = spawn_http_server(204).await;
        let dir = tempfile::tempdir().unwrap();

        // Three files for the same session — only latest should be POSTed
        write_hook_style(dir.path(), "S1A", "sess-multi", "thinking");
        std::thread::sleep(Duration::from_millis(10));
        write_hook_style(dir.path(), "S1B", "sess-multi", "running");
        std::thread::sleep(Duration::from_millis(10));
        let latest = write_hook_style(dir.path(), "S1C", "sess-multi", "idle");

        let url = format!("http://{}", addr);
        let cfg = ShipperConfig::default().with_overrides(Some(&url), None, None, None, None, None);
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let (sent, kept) = drain_outbox(dir.path(), &client).await;

        let older_a = dir.path().join("prs.S1A.json");
        let older_b = dir.path().join("prs.S1B.json");

        assert_eq!(sent, 1, "3 files for same session → 1 POST");
        assert_eq!(kept, 0);
        assert!(!latest.exists(), "latest file deleted after send");
        assert!(
            !older_a.exists(),
            "older file S1A deleted during coalescing"
        );
        assert!(
            !older_b.exists(),
            "older file S1B deleted during coalescing"
        );

        server.abort();
        let logged = paths.lock().unwrap().clone();
        assert_eq!(logged.len(), 1, "only 1 POST despite 3 files");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_drain_outbox_deletes_invalid_json() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        // Server that should NOT be called — malformed files get deleted, not POSTed.
        let (addr, paths, server) = spawn_http_server(204).await;
        let dir = tempfile::tempdir().unwrap();

        // Write a malformed JSON file using the prs.* naming (would be picked up)
        let bad = dir.path().join("prs.bad.json");
        fs::write(&bad, b"not valid json!!!").unwrap();

        let url = format!("http://{}", addr);
        let cfg = ShipperConfig::default().with_overrides(Some(&url), None, None, None, None, None);
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let (sent, kept) = drain_outbox(dir.path(), &client).await;

        assert_eq!(sent, 0, "malformed file must not be POSTed");
        assert_eq!(kept, 0, "malformed file must not be kept for retry");
        assert!(!bad.exists(), "malformed file must be deleted");

        server.abort();
        let logged = paths.lock().unwrap().clone();
        assert_eq!(logged.len(), 0, "no POSTs for malformed file");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_drain_outbox_deletes_stale_tmp_files() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        // Server that must NOT be called — stale dot-files get deleted, never POSTed.
        let (addr, paths, server) = spawn_http_server(204).await;
        let dir = tempfile::tempdir().unwrap();

        // Two stale dot-file variants the hook can produce:
        //   1. .tmp.XXXXXX          — orphaned before mv (killed mid-write)
        //   2. .tmp.XXXXXX.json     — old buggy hook pattern
        let stale_no_ext = dir.path().join(".tmp.STALE1");
        let stale_with_ext = dir.path().join(".tmp.STALE2.json");
        fs::write(&stale_no_ext, b"{}").unwrap();
        fs::write(&stale_with_ext, b"{}").unwrap();

        // Backdate both past STALE_SECS (600s) using touch(1).
        // Using a timestamp clearly in the past (1970-01-02 = +86400s epoch).
        for path in [&stale_no_ext, &stale_with_ext] {
            std::process::Command::new("touch")
                .args(["-t", "197001020000", path.to_str().unwrap()])
                .status()
                .expect("touch failed");
        }

        // One fresh in-progress temp — must NOT be touched (age ~0).
        let fresh_tmp = dir.path().join(".tmp.FRESH1");
        fs::write(&fresh_tmp, b"{}").unwrap();

        let url = format!("http://{}", addr);
        let cfg = ShipperConfig::default().with_overrides(Some(&url), None, None, None, None, None);
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let (sent, kept) = drain_outbox(dir.path(), &client).await;

        assert_eq!(sent, 0, "stale dot-files must not be POSTed");
        assert_eq!(kept, 0, "stale dot-files must not be kept for retry");
        assert!(!stale_no_ext.exists(), ".tmp.STALE1 must be deleted");
        assert!(!stale_with_ext.exists(), ".tmp.STALE2.json must be deleted");
        assert!(
            fresh_tmp.exists(),
            "fresh in-progress .tmp must be left alone"
        );

        server.abort();
        let logged = paths.lock().unwrap().clone();
        assert_eq!(logged.len(), 0, "no POSTs — stale dot-files never sent");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_drain_outbox_with_local_state_persists_latest_phase() {
        use crate::config::ShipperConfig;
        use crate::pipeline::compressor::CompressionAlgo;
        use crate::shipping::client::ShipperClient;

        let (addr, _paths, server) = spawn_http_server(204).await;
        let dir = tempfile::tempdir().unwrap();
        let db = tempfile::NamedTempFile::new().unwrap();
        // The daemon bootstraps the schema before maintenance connections are opened.
        drop(crate::state::db::open_db(Some(db.path())).unwrap());

        write_hook_style(dir.path(), "PHASE1", "sess-phase", "thinking");
        std::thread::sleep(Duration::from_millis(10));
        write_hook_style(dir.path(), "PHASE2", "sess-phase", "running");

        let url = format!("http://{}", addr);
        let cfg = ShipperConfig::default().with_overrides(
            Some(&url),
            None,
            Some(db.path()),
            None,
            None,
            None,
        );
        let client = ShipperClient::with_compression(&cfg, CompressionAlgo::Gzip).unwrap();

        let (sent, kept) =
            drain_outbox_with_local_state(dir.path(), &client, Some(db.path())).await;

        assert_eq!(sent, 1);
        assert_eq!(kept, 0);

        let conn = crate::state::db::open_db(Some(db.path())).unwrap();
        let row: (String, Option<String>, String) = conn
            .query_row(
                "SELECT phase, tool_name, source
                 FROM session_phase_state
                 WHERE session_id = 'sess-phase'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(row.0, "running");
        assert!(row.1.is_none());
        assert_eq!(row.2, "claude_hook");

        assert!(conn.prepare("SELECT 1 FROM managed_session_state").is_err());

        server.abort();
    }
    #[test]
    fn local_only_phase_is_persisted_without_presence_post() {
        let home = tempfile::tempdir().unwrap();
        let agent_dir = home.path().join("agent");
        let db_path = agent_dir.join("longhouse-shipper.db");
        drop(crate::state::db::open_db(Some(&db_path)).unwrap());

        crate::hook_outbox::enqueue_local_phase(
            &db_path,
            "sess-local-only",
            "codex",
            "finished",
            None,
            "codex_exec",
            "2026-04-19T00:00:00+00:00",
            None,
        )
        .unwrap();

        let result =
            collect_outbox_with_local_state_result(&agent_dir.join("outbox"), Some(&db_path));
        assert!(result.posts.is_empty());
        assert!(result.signals.is_empty());

        let conn = crate::state::db::open_db(Some(&db_path)).unwrap();
        let row: (String, String, String) = conn
            .query_row(
                "SELECT phase, provider, source
                 FROM session_phase_state
                 WHERE session_id = 'sess-local-only'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            ("finished".into(), "codex".into(), "codex_exec".into())
        );
        assert!(std::fs::read_dir(agent_dir.join("outbox"))
            .unwrap()
            .next()
            .is_none());
    }
}

#[cfg(test)]
mod runtime_status_collection_tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn phase_event(session: &str, run: &str, phase: &str, occurred_at: &str) -> Value {
        json!({
            "runtime_key": format!("omp:{session}"),
            "session_id": session,
            "provider": "omp",
            "run_id": run,
            "source": "omp_helm_channel",
            "kind": "phase_signal",
            "phase": phase,
            "occurred_at": occurred_at,
            "dedupe_key": format!("omp-phase:{session}:{run}:{phase}:{occurred_at}"),
            "payload": {"managed_transport": "omp_helm_channel"},
        })
    }

    fn progress_event(session: &str, run: &str, turn: &str, seq: u64, occurred_at: &str) -> Value {
        json!({
            "runtime_key": format!("omp:{session}"),
            "session_id": session,
            "provider": "omp",
            "run_id": run,
            "source": "omp_helm_channel",
            "kind": "progress_signal",
            "occurred_at": occurred_at,
            "dedupe_key": format!("omp-progress:{session}:{run}:{turn}:{seq}"),
            "payload": {
                "progress_kind": "omp_helm_stream",
                "turn_id": turn,
                "seq": seq,
                "live_text": "hello",
            },
        })
    }

    fn terminal_event(session: &str, run: &str, occurred_at: &str) -> Value {
        json!({
            "runtime_key": format!("omp:{session}"),
            "session_id": session,
            "provider": "omp",
            "run_id": run,
            "kind": "terminal_signal",
            "occurred_at": occurred_at,
            "dedupe_key": format!("omp-helm-terminal:{session}:{run}"),
            "payload": {"terminal_state": "finished"},
        })
    }

    fn write(dir: &Path, event: &Value) {
        enqueue_runtime_event(dir, event).expect("enqueue");
    }

    fn write_plain(dir: &Path, event: &Value) {
        let path = dir.join(format!("{}.json", uuid::Uuid::new_v4()));
        std::fs::write(path, serde_json::to_vec(event).expect("serialize")).expect("write");
    }

    fn ready_files(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .expect("read_dir")
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.ends_with(".json") && !name.starts_with('.'))
            })
            .count()
    }

    #[test]
    fn keeps_only_the_newest_copy_of_a_repeated_statement() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        for tick in 0..50 {
            write(
                dir,
                &phase_event(
                    "s1",
                    "r1",
                    "thinking",
                    &format!("2026-09-17T15:00:{tick:02}Z"),
                ),
            );
        }
        write(
            dir,
            &phase_event("s2", "r2", "running", "2026-09-17T15:00:10Z"),
        );

        let posts = collect_runtime_event_outbox(dir);

        assert_eq!(posts.len(), 2, "one current statement per session");
        let s1 = posts
            .iter()
            .find(|post| post.event["session_id"] == "s1")
            .expect("s1 phase");
        assert_eq!(s1.event["occurred_at"], "2026-09-17T15:00:49Z");
        assert_eq!(ready_files(dir), 2, "superseded copies are deleted");
    }

    /// Anything the Runtime Host could read differently is a different
    /// statement. The client does not model those branches; it only collapses
    /// events that are identical apart from when they were observed.
    #[test]
    fn any_difference_at_all_defeats_collapse() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        let base = phase_event("s1", "r1", "running", "2026-09-17T15:00:01Z");
        let mut other_source = phase_event("s1", "r1", "running", "2026-09-17T15:00:02Z");
        other_source["source"] = json!("claude_hook");
        let mut other_phase = phase_event("s1", "r1", "idle", "2026-09-17T15:00:03Z");
        other_phase["payload"] = json!({"managed_transport": "omp_helm_channel"});
        let mut still_pending = phase_event("s1", "r1", "running", "2026-09-17T15:00:04Z");
        still_pending["payload"] = json!({"pause_request_still_pending": true});
        let mut other_tool = phase_event("s1", "r1", "running", "2026-09-17T15:00:05Z");
        other_tool["tool_name"] = json!("bash");
        for event in [
            &base,
            &other_source,
            &other_phase,
            &still_pending,
            &other_tool,
        ] {
            write(dir, event);
        }

        let posts = collect_runtime_event_outbox(dir);

        assert_eq!(posts.len(), 5, "only identical statements collapse");
    }

    /// Two tool previews inside one turn are different statements, and an
    /// earlier review round lost exactly this by keying on the turn.
    #[test]
    fn keeps_distinct_previews_inside_one_turn() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        let mut first_tool = progress_event("s1", "r1", "turn-1", 1, "2026-09-17T15:00:01Z");
        first_tool["payload"]["item_id"] = json!("tool-a");
        let mut second_tool = progress_event("s1", "r1", "turn-1", 2, "2026-09-17T15:00:02Z");
        second_tool["payload"]["item_id"] = json!("tool-b");
        write(dir, &first_tool);
        write(dir, &second_tool);

        let posts = collect_runtime_event_outbox(dir);

        assert_eq!(posts.len(), 2, "distinct preview items both survive");
    }

    #[test]
    fn newest_copy_is_decided_by_observation_time() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        write(
            dir,
            &phase_event("s1", "r1", "thinking", "2026-09-17T15:00:30Z"),
        );
        write(
            dir,
            &phase_event("s1", "r1", "thinking", "2026-09-17T15:00:10Z"),
        );

        let pass = collect_runtime_event_outbox_pass(dir);

        assert_eq!(pass.posts.len(), 1);
        assert_eq!(pass.posts[0].event["occurred_at"], "2026-09-17T15:00:30Z");
        assert_eq!(pass.inspected_count, 2);
        assert_eq!(pass.pending_count, 1);
        assert!(!pass.pending_count_is_lower_bound);
        // These events were observed in September but queued just now: what
        // the pass reports is how long they have waited, which is moments.
        let waited = Utc::now() - pass.oldest_pending_at.expect("measured");
        assert!(waited < chrono::Duration::seconds(60), "waited {waited}");
        assert!(pass.observed_at.is_some());
    }

    /// Queue age is how long the oldest file still waiting has waited: a file
    /// enqueued two hours ago reads as two hours, and a stale copy the pass
    /// supersedes and removes does not count.
    #[test]
    fn queue_age_is_the_oldest_file_still_waiting() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        let two_hours_ago = SystemTime::now() - Duration::from_secs(2 * 3600);
        let age_files = |dir: &Path| {
            for entry in std::fs::read_dir(dir).expect("dir").flatten() {
                std::fs::File::options()
                    .write(true)
                    .open(entry.path())
                    .and_then(|file| file.set_modified(two_hours_ago))
                    .expect("age file");
            }
        };

        write(dir, &terminal_event("s1", "r1", "2026-10-05T04:30:00Z"));
        age_files(dir);
        let waited = Utc::now()
            - collect_runtime_event_outbox_pass(dir)
                .oldest_pending_at
                .expect("measured");
        assert!(waited > chrono::Duration::minutes(119), "waited {waited}");

        let stale = TempDir::new().expect("tempdir");
        write(
            stale.path(),
            &phase_event("s1", "r1", "thinking", "2026-10-05T04:30:00Z"),
        );
        age_files(stale.path());
        write(
            stale.path(),
            &phase_event("s1", "r1", "thinking", "2026-10-05T04:30:01Z"),
        );
        let pass = collect_runtime_event_outbox_pass(stale.path());
        assert_eq!(pass.pending_count, 1, "the stale copy was superseded");
        let waited = Utc::now() - pass.oldest_pending_at.expect("measured");
        assert!(waited < chrono::Duration::seconds(60), "waited {waited}");
    }

    #[test]
    fn never_collapses_durable_records() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        write(
            dir,
            &phase_event("s1", "r1", "running", "2026-09-17T15:00:01Z"),
        );
        write(dir, &terminal_event("s1", "r1", "2026-09-17T15:00:02Z"));
        write(dir, &terminal_event("s1", "r1", "2026-09-17T15:00:03Z"));

        let posts = collect_runtime_event_outbox(dir);

        assert_eq!(
            posts.len(),
            3,
            "a repeated terminal record is still two records"
        );
        let order: Vec<&str> = posts
            .iter()
            .map(|post| post.event["occurred_at"].as_str().expect("occurred_at"))
            .collect();
        assert_eq!(
            order,
            vec![
                "2026-09-17T15:00:02Z",
                "2026-09-17T15:00:03Z",
                "2026-09-17T15:00:01Z"
            ],
            "critical records lead, and stay in order among themselves"
        );
    }

    #[test]
    fn ordinary_events_keep_their_own_chronology() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        write(
            dir,
            &phase_event("s1", "r1", "idle", "2026-09-17T15:00:03Z"),
        );
        write(
            dir,
            &phase_event("s1", "r1", "running", "2026-09-17T15:00:01Z"),
        );
        write(
            dir,
            &progress_event("s1", "r1", "turn-1", 1, "2026-09-17T15:00:02Z"),
        );

        let posts = collect_runtime_event_outbox(dir);

        let order: Vec<&str> = posts
            .iter()
            .map(|post| post.event["occurred_at"].as_str().expect("occurred_at"))
            .collect();
        assert_eq!(
            order,
            vec![
                "2026-09-17T15:00:01Z",
                "2026-09-17T15:00:02Z",
                "2026-09-17T15:00:03Z"
            ],
            "a session's own order must hold across the batch boundary"
        );
    }

    /// Mixed offsets are still chronological: the sort parses, it does not
    /// compare strings.
    #[test]
    fn orders_mixed_timestamp_offsets_chronologically() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        write(dir, &terminal_event("s1", "r1", "2026-09-17T15:00:05Z"));
        write(
            dir,
            &terminal_event("s2", "r2", "2026-09-17T11:00:04-04:00"),
        );

        let posts = collect_runtime_event_outbox(dir);

        let order: Vec<&str> = posts
            .iter()
            .map(|post| post.event["session_id"].as_str().expect("session"))
            .collect();
        assert_eq!(order, vec!["s2", "s1"]);
    }

    #[test]
    fn collection_is_bounded_per_pass_and_per_batch() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        for index in 0..40 {
            write(
                dir,
                &progress_event(
                    &format!("s{index}"),
                    "r1",
                    "turn-1",
                    1,
                    "2026-09-17T15:00:00Z",
                ),
            );
        }

        let pass = collect_runtime_event_outbox_bounded(dir, 10, usize::MAX, 256);
        assert!(pass.saturated, "a full pass reports more work waiting");
        assert_eq!(pass.posts.len(), 10, "inspection stops at the entry cap");
        assert_eq!(pass.inspected_count, 10);
        assert_eq!(pass.pending_count, 10);
        assert!(pass.pending_count_is_lower_bound);
        assert!(pass.oldest_pending_at.is_some());
        assert!(pass.observed_at.is_some());

        let batched = collect_runtime_event_outbox_bounded(dir, 40, usize::MAX, 4);
        assert_eq!(
            batched.posts.len(),
            4,
            "one pass hands over one bounded batch"
        );
        assert_eq!(ready_files(dir), 40, "nothing is dropped by a cap");
    }

    /// A terminal record is the one thing no later event can restate, so it is
    /// never queued behind ordinary traffic — not behind status, and not
    /// behind a pile of older non-critical durable records.
    #[test]
    fn critical_records_take_the_batch_first() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        for index in 0..200 {
            let mut pause = terminal_event(&format!("s{index}"), "r1", "2026-09-17T15:00:00Z");
            pause["kind"] = json!("pause_resolution");
            pause["dedupe_key"] = json!(format!("pause:{index}"));
            write_plain(dir, &pause);
        }
        for index in 0..50 {
            write_plain(
                dir,
                &progress_event(
                    "s1",
                    "r1",
                    &format!("turn-{index}"),
                    1,
                    "2026-09-17T15:00:10Z",
                ),
            );
        }
        write_plain(dir, &terminal_event("s9", "r9", "2026-09-17T15:59:59Z"));

        let pass = collect_runtime_event_outbox_bounded(dir, 1_000, usize::MAX, 256);

        assert!(
            pass.posts
                .iter()
                .any(|post| post.event["kind"] == "terminal_signal"),
            "the terminal record is in the first batch"
        );
    }

    #[test]
    fn an_oversized_status_payload_is_dead_lettered_not_carried() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        let mut huge = progress_event("s1", "r1", "turn-1", 1, "2026-09-17T15:00:02Z");
        huge["payload"]["live_text"] = json!("x".repeat(RUNTIME_EVENT_MAX_FILE_BYTES + 1));
        write_plain(dir, &huge);
        write_plain(dir, &terminal_event("s2", "r2", "2026-09-17T15:00:03Z"));

        let posts = collect_runtime_event_outbox(dir);

        assert_eq!(posts.len(), 1, "only the deliverable record is posted");
        assert_eq!(posts[0].event["kind"], "terminal_signal");
        assert_eq!(ready_files(dir), 1, "the oversized status left the lane");
        assert!(
            dir.join(RUNTIME_EVENT_DEAD_LETTER_DIR).exists(),
            "its evidence is retained"
        );
    }

    /// A record no later event can restate is never dropped for being large.
    /// The size limit here is the Machine Agent's own, not a Runtime Host
    /// contract, so it may not decide that a terminal never happened.
    /// The sweep and the live pass race by design, so a file can vanish
    /// between enumeration and inspection. That is ordinary, not a poison
    /// payload: treating it as oversized dead-lettered live status on
    /// `cinder` within a minute of deploying it.
    #[test]
    fn a_vanished_entry_is_not_treated_as_oversized() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        write_plain(
            dir,
            &phase_event("s1", "r1", "thinking", "2026-09-17T15:00:01Z"),
        );
        let ghost = dir.join("gone.json");

        handle_oversized_runtime_event(&ghost, usize::MAX);

        assert!(
            !dir.join(RUNTIME_EVENT_DEAD_LETTER_DIR).exists(),
            "a file that is not there is not dead-lettered"
        );
        assert_eq!(collect_runtime_event_outbox(dir).len(), 1);
    }

    #[test]
    fn an_oversized_critical_record_is_retained_where_it_is() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        let mut huge = terminal_event("s1", "r1", "2026-09-17T15:00:02Z");
        huge["payload"]["detail"] = json!("x".repeat(RUNTIME_EVENT_MAX_FILE_BYTES + 1));
        write_plain(dir, &huge);

        let posts = collect_runtime_event_outbox(dir);

        assert!(posts.is_empty(), "it cannot be delivered");
        assert_eq!(ready_files(dir), 1, "and it is still there");
        assert!(
            !dir.join(RUNTIME_EVENT_DEAD_LETTER_DIR).exists(),
            "a critical record is not dead-lettered for its size"
        );
    }

    #[test]
    fn critical_records_lead_the_batch_the_post_worker_chunks() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        for index in 0..20 {
            write_plain(
                dir,
                &progress_event(
                    "s1",
                    "r1",
                    &format!("turn-{index}"),
                    1,
                    "2026-09-17T15:00:00Z",
                ),
            );
        }
        write_plain(dir, &terminal_event("s9", "r9", "2026-09-17T15:59:59Z"));

        let posts = collect_runtime_event_outbox(dir);

        assert_eq!(
            posts[0].event["kind"], "terminal_signal",
            "the terminal record leads the batch even though it is the newest"
        );
    }

    #[test]
    fn a_pass_stops_before_exceeding_its_byte_budget() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        for index in 0..5 {
            let mut chunky = progress_event(
                &format!("s{index}"),
                "r1",
                "turn-1",
                1,
                &format!("2026-09-17T15:00:0{index}Z"),
            );
            chunky["payload"]["live_text"] = json!("x".repeat(16 * 1024));
            write_plain(dir, &chunky);
        }

        let pass = collect_runtime_event_outbox_bounded(dir, 100, 20 * 1024, 256);

        assert!(pass.saturated, "the budget stops the pass");
        assert!(
            pass.posts.len() < 5,
            "a pass does not hold every payload at once"
        );
        assert_eq!(ready_files(dir), 5, "nothing is dropped by a budget");
    }

    /// Incident scale, scaled down: the 2026-09-17 flood left 250k files, five
    /// live sessions and one terminal record that still had to arrive.
    #[test]
    fn sweep_reduces_an_incident_shaped_flood_in_place() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path().join("runtime-events-outbox");
        std::fs::create_dir_all(&dir).expect("create outbox");
        // Written without the producer's fsync: this measures the sweep, and
        // 20k durable enqueues cost minutes on their own — which is its own
        // evidence about publishing status per token.
        for tick in 0..2_000 {
            for session in 0..5 {
                write_plain(
                    &dir,
                    &phase_event(
                        &format!("s{session}"),
                        "r1",
                        "thinking",
                        &format!("2026-09-17T15:00:{:02}.{:03}Z", tick % 60, tick % 1000),
                    ),
                );
            }
        }
        write_plain(&dir, &terminal_event("s3", "r1", "2026-09-17T15:59:59Z"));

        let sweep = sweep_runtime_event_outbox(&dir, RUNTIME_EVENT_SWEEP_LIMIT);

        assert_eq!(sweep.inspected, 10_001);
        assert_eq!(
            ready_files(&dir),
            6,
            "five current statements plus the terminal record"
        );
        // The pass covered everything, so the next one finds nothing to do.
        assert!(!sweep_runtime_event_outbox(&dir, RUNTIME_EVENT_SWEEP_LIMIT).more);
        let posts = collect_runtime_event_outbox(&dir);
        assert!(
            posts
                .iter()
                .any(|post| post.event["kind"] == "terminal_signal"),
            "a terminal record is never swept away"
        );
        assert!(
            dir.parent()
                .expect("parent")
                .read_dir()
                .expect("read_dir")
                .flatten()
                .all(|entry| entry.file_name() == "runtime-events-outbox"),
            "the sweep moves and renames nothing"
        );
    }

    #[test]
    fn sweep_reports_more_work_while_it_is_still_reducing() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        for tick in 0..30 {
            write_plain(
                dir,
                &phase_event(
                    "s1",
                    "r1",
                    "thinking",
                    &format!("2026-09-17T15:00:{tick:02}Z"),
                ),
            );
        }

        let sweep = sweep_runtime_event_outbox(dir, RUNTIME_EVENT_SWEEP_LIMIT);

        assert!(
            sweep.more,
            "a producer that keeps writing earns another pass"
        );
        assert_eq!(sweep.discarded, 29);
        assert_eq!(ready_files(dir), 1);
    }

    /// A directory of records that cannot be reduced is not a flood. Asking
    /// for another pass on "there is more to look at" alone would rescan it
    /// forever.
    /// The sweep exists to outrun a producer, so it covers the directory in
    /// one pass across workers rather than stopping at a tick budget.
    #[test]
    fn sweep_covers_the_whole_directory_in_one_pass() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        for tick in 0..4_000 {
            write_plain(
                dir,
                &phase_event(
                    "s1",
                    "r1",
                    "thinking",
                    &format!("2026-09-17T15:00:{:02}Z", tick % 60),
                ),
            );
        }
        write_plain(dir, &terminal_event("s2", "r2", "2026-09-17T15:59:59Z"));

        let sweep = sweep_runtime_event_outbox_with_workers(dir, 8);

        assert_eq!(sweep.inspected, 4_001);
        assert_eq!(ready_files(dir), 2, "one current statement plus the record");
    }

    #[test]
    fn sweep_stops_asking_when_it_cannot_make_progress() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        for index in 0..30 {
            write_plain(
                dir,
                &terminal_event(&format!("s{index}"), "r1", "2026-09-17T15:00:00Z"),
            );
        }

        let sweep = sweep_runtime_event_outbox(dir, 10);

        assert_eq!(sweep.discarded, 0);
        assert!(!sweep.more, "no progress means no rescheduled pass");
        assert_eq!(ready_files(dir), 30);
    }

    /// The sweep, a live collection pass, and a producer all run on the same
    /// directory at the same time by design. Nothing may panic, and the
    /// durable record must survive all three.
    #[test]
    fn sweep_collection_and_a_live_producer_race_without_losing_a_record() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path().to_path_buf();
        for tick in 0..400 {
            write_plain(
                &dir,
                &phase_event(
                    "s1",
                    "r1",
                    "thinking",
                    &format!("2026-09-17T15:00:{:02}Z", tick % 60),
                ),
            );
        }
        write_plain(&dir, &terminal_event("s2", "r2", "2026-09-17T15:59:59Z"));

        let producer_dir = dir.clone();
        let producer = std::thread::spawn(move || {
            for tick in 0..200 {
                write(
                    &producer_dir,
                    &phase_event(
                        "s3",
                        "r3",
                        "running",
                        &format!("2026-09-17T16:00:{:02}Z", tick % 60),
                    ),
                );
            }
            write(
                &producer_dir,
                &terminal_event("s3", "r3", "2026-09-17T16:59:59Z"),
            );
        });
        let sweep_dir = dir.clone();
        let sweeper = std::thread::spawn(move || {
            for _ in 0..5 {
                sweep_runtime_event_outbox(&sweep_dir, 10_000);
            }
        });
        let collect_dir = dir.clone();
        let collector = std::thread::spawn(move || {
            let mut seen = 0usize;
            for _ in 0..25 {
                seen += collect_runtime_event_outbox_bounded(&collect_dir, 10_000, usize::MAX, 256)
                    .posts
                    .iter()
                    .filter(|post| post.event["kind"] == "terminal_signal")
                    .count();
            }
            seen
        });
        producer.join().expect("producer thread");
        sweeper.join().expect("sweep thread");
        let seen = collector.join().expect("collect thread");

        assert!(seen > 0, "terminal records stayed collectable throughout");
        let posts = collect_runtime_event_outbox(&dir);
        let terminals = posts
            .iter()
            .filter(|post| post.event["kind"] == "terminal_signal")
            .count();
        assert_eq!(terminals, 2, "both terminal records survive the race");
    }

    /// Concurrency runs across sessions, never inside one: a session's later
    /// events must not overtake the ones they follow, or the Runtime Host
    /// drops a pause resolution whose request has not arrived.
    #[test]
    fn delivery_groups_keep_one_session_whole_and_in_order() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        let mut posts = Vec::new();
        for index in 0..2 * (RUNTIME_EVENT_BATCH_LIMIT + 50) {
            let session = if index % 2 == 0 { "s1" } else { "s2" };
            let event = phase_event(
                session,
                "r1",
                "running",
                &format!("2026-09-17T15:{:02}:{:02}Z", index / 60, index % 60),
            );
            posts.push(PendingRuntimeEventPost {
                path: Some(dir.join(format!("{index}.json"))),
                event,
            });
        }

        let groups = group_posts_by_session(posts);

        assert_eq!(groups.len(), 2, "one group per session");
        for group in &groups {
            assert!(
                group.len() > RUNTIME_EVENT_BATCH_LIMIT,
                "the interesting case is a session larger than one request"
            );
            let sessions: std::collections::HashSet<String> = group
                .iter()
                .map(|post| text_field(post.event.get("session_id")))
                .collect();
            assert_eq!(sessions.len(), 1, "a group never mixes sessions");
            let times: Vec<String> = group
                .iter()
                .map(|post| text_field(post.event.get("occurred_at")))
                .collect();
            let mut sorted = times.clone();
            sorted.sort();
            assert_eq!(times, sorted, "a session stays in observation order");
        }
    }

    /// The collector's size policy applies to the sweep too: eight workers
    /// reading unbounded files is eight unbounded allocations.
    #[test]
    fn sweep_leaves_an_oversized_file_for_the_collector() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        let mut huge = phase_event("s1", "r1", "thinking", "2026-09-17T15:00:01Z");
        huge["payload"]["pad"] = json!("x".repeat(RUNTIME_EVENT_MAX_FILE_BYTES + 1));
        write_plain(dir, &huge);
        write_plain(
            dir,
            &phase_event("s1", "r1", "thinking", "2026-09-17T15:00:02Z"),
        );
        write_plain(
            dir,
            &phase_event("s1", "r1", "thinking", "2026-09-17T15:00:03Z"),
        );

        let sweep = sweep_runtime_event_outbox_with_workers(dir, 4);

        assert_eq!(sweep.inspected, 2, "the oversized file is never read");
        assert_eq!(sweep.discarded, 1);
        assert_eq!(
            ready_files(dir),
            2,
            "it is left where the collector will decide"
        );
    }

    /// A producer writing through a sweep keeps its event: the sweep only
    /// deletes files it has read and found superseded, and never touches a
    /// temp file mid-rename.
    #[test]
    fn sweep_leaves_a_concurrent_producers_temp_file_alone() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();
        for tick in 0..20 {
            write_plain(
                dir,
                &phase_event(
                    "s1",
                    "r1",
                    "thinking",
                    &format!("2026-09-17T15:00:{tick:02}Z"),
                ),
            );
        }
        let temp = dir.join(".in-flight.tmp");
        std::fs::write(&temp, br#"{"kind":"terminal_signal"}"#).expect("temp write");

        sweep_runtime_event_outbox(dir, RUNTIME_EVENT_SWEEP_LIMIT);

        assert!(temp.exists(), "an in-flight enqueue survives the sweep");
        std::fs::rename(&temp, dir.join("in-flight.json")).expect("producer rename still resolves");
        assert_eq!(ready_files(dir), 2);
    }

    #[cfg(unix)]
    #[test]
    fn unmanaged_binding_signal_skips_pids_owned_by_live_console_invocation() {
        use crate::console_lifecycle::{
            register, unregister, ConsoleInput, ConsoleInvocation, InputFuture, TurnBinding,
            TurnOrigin,
        };

        struct NoInput;
        impl ConsoleInput for NoInput {
            fn send_input<'a>(&'a self, _: &'a str, _: &'a [PathBuf]) -> InputFuture<'a> {
                Box::pin(async { Ok(()) })
            }
            fn close_input(&self) -> InputFuture<'_> {
                Box::pin(async { Ok(()) })
            }
        }
        let tmp = TempDir::new().expect("tempdir");
        let transcript = tmp.path().join("native-sess.jsonl");
        std::fs::write(&transcript, "{}\n").unwrap();
        let (_claude, fact) = crate::process_identity::fixture::process_named("claude");
        let pid = fact.pid;
        let payload: PresenceOutboxPayload = serde_json::from_value(serde_json::json!({
            "session_id": "native-sess",
            "provider": "claude",
            "state": "idle",
            "transcript_path": transcript.to_string_lossy(),
            "control_path": "unmanaged",
            "provider_pid": pid,
            "provider_process_start_time": fact.lstart,
        }))
        .unwrap();

        let mut facts = None;
        assert!(
            unmanaged_binding_signal_for_payload(
                &payload,
                "claude",
                "native-sess",
                Utc::now(),
                &mut facts
            )
            .is_some(),
            "genuinely unmanaged process must produce a binding signal"
        );

        let launch_id = format!("launch-outbox-{pid}");
        let invocation = std::sync::Arc::new(ConsoleInvocation::new(
            "claude",
            format!("native-{pid}"),
            launch_id.clone(),
            pid,
            1,
            TurnBinding {
                run_id: "run".into(),
                turn_id: None,
                client_request_id: None,
                origin: TurnOrigin::User,
            },
            std::sync::Arc::new(NoInput),
        ));
        register(invocation).unwrap();
        let owned = unmanaged_binding_signal_for_payload(
            &payload,
            "claude",
            "native-sess",
            Utc::now(),
            &mut facts,
        );
        unregister(&launch_id);
        assert!(
            owned.is_none(),
            "live Console invocation PID must never be recorded as an unmanaged terminal"
        );
    }
}

#[cfg(test)]
#[path = "outbox_proptest.rs"]
mod outbox_proptest;
