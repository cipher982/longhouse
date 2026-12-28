//! One current status per managed session.
//!
//! A phase or a live preview is a statement about *now*: the next one replaces
//! it. Publishing each as a durable queue entry made queue length a function of
//! how chatty a provider is rather than how many sessions exist, and on
//! 2026-09-17 that reached 551,920 files and froze every session's served
//! status for 1h45m.
//!
//! Replaceable status (phase, tool, attachment, live preview tail) lives in a
//! slot: one per session, overwritten, no fsync, bounded by the number of
//! sessions. Semantic records (a run's terminal, an identity binding, an
//! interaction open or resolve, a launch failure) stay in the durable outbox:
//! append-only, ordered, deduped by key, fsynced, never merged or dropped.
//!
//! Wrappers write the slot under an exclusive per-session lock that refuses an
//! observation older than the one held. A daemon-owned socket was rejected: a
//! daemon restart would blank every session, and a terminal must never block on
//! the daemon. Three lanes deliberately stay outside the slot: the Claude hook
//! outbox (a hook record carries durable identity claims, so a lossy slot is
//! wrong and splitting phase out would double writes per hook event), Shadow
//! heartbeat activity (no launcher and so no slot), and the Codex bridge's ordered
//! stream (its phases must stay ordered with its other events). Previews are
//! ephemeral: after a Runtime Host restart the display is rebuilt from the
//! durable transcript.
//!
//! A slot is one file per session, overwritten in place. It is written with a
//! temp file and a rename so a reader never sees half a value, but it is not
//! fsynced: losing the newest status to a crash costs nothing, because the
//! session will restate it within a keepalive. Durable records — a run ending,
//! an identity binding, an interaction — keep their own queue, where losing one
//! would be a real loss.
//!
//! The slot is also what makes delivery need no queue of its own. The daemon
//! sends from the slot and advances only on success, so a failed send simply
//! sends the newer value next tick. A daemon restart re-reads the slots and is
//! immediately current.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

pub const STATUS_SLOT_SCHEMA: u32 = 1;
/// Retention for an observation whose execution owner cannot be established.
/// Expiry discards only this reconstructable status, never lifecycle evidence.
const UNKNOWN_OBSERVATION_RETENTION: chrono::Duration = chrono::Duration::hours(24);

/// What a preview's cumulative text is. `None` on the preview means reply text,
/// which is what every producer sent before kinds existed; a producer that
/// carries thinking, a running tool or a subagent says so with one of these, and
/// the host never shows labelled text as the reply.
pub const PREVIEW_KINDS: [&str; 4] = ["reply", "thinking", "tool", "subagent"];

/// The live preview carried alongside a phase.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct StatusPreview {
    pub turn_id: String,
    pub seq: u64,
    pub live_text: String,
    pub turn_completed: bool,
    #[serde(default)]
    pub progress_kind: String,
    #[serde(default)]
    pub provider_session_id: Option<String>,
    /// `thinking`, `tool` or `subagent` (see `PREVIEW_KINDS`); absent for reply
    /// text. Sent on the wire as `preview_kind`.
    #[serde(default)]
    pub kind: Option<String>,
    /// The real tool name for a `tool` or `subagent` preview.
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    /// The tool's arguments, when the producer has them.
    #[serde(default)]
    pub tool_input: Option<Value>,
    /// The tail of the running tool's output, at most `MAX_TOOL_TAIL_LINES`
    /// lines and `MAX_TOOL_TAIL_BYTES` bytes (`bounded_tool_tail`).
    #[serde(default)]
    pub tool_output: Option<String>,
    /// `running`, `completed` or `failed`.
    #[serde(default)]
    pub tool_state: Option<String>,
}

/// The kind a tool's name gives its preview: the provider's subagent-spawning
/// tools are `subagent`, every other tool is `tool`. The Runtime Host derives it
/// from the same names (`SUBAGENT_TOOL_NAMES`).
pub fn tool_preview_kind(tool_name: &str) -> &'static str {
    match tool_name.trim().to_ascii_lowercase().as_str() {
        "agent" | "task" | "spawn_agent" | "invoke_subagent" | "swarm" => "subagent",
        _ => "tool",
    }
}

/// What a tool call's arguments say in one line, for a preview's text: the
/// command, a subagent's description, a path, pattern or query, else the JSON.
pub fn tool_arguments_summary(name: &str, input: &Value) -> String {
    if name.eq_ignore_ascii_case("manage_task") {
        if let Some(line) = manage_task_summary(input) {
            return line;
        }
    }
    let keys: &[&str] = if tool_preview_kind(name) == "subagent" {
        &[
            "description",
            "name",
            "brief",
            "prompt",
            "subagent_type",
            "action",
        ]
    } else {
        &[
            "command",
            "CommandLine",
            "description",
            "file_path",
            "path",
            "Path",
            "AbsolutePath",
            "TargetFile",
            "pattern",
            "url",
            "Url",
            "query",
            "Query",
            "prompt",
        ]
    };
    keys.iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| input.to_string())
}

/// Antigravity's `manage_task` controls one background task: `kill`,
/// `status` or `send_input` on `<conversation>/task-N`, or `list`. Its id is
/// the conversation id plus the task, so the summary keeps only `task-N`.
fn manage_task_summary(input: &Value) -> Option<String> {
    let text = |key: &str| {
        input.get(key).and_then(Value::as_str).map(|raw| {
            serde_json::from_str::<String>(raw.trim()).unwrap_or_else(|_| raw.trim().to_string())
        })
    };
    let action = text("Action")?.to_ascii_lowercase();
    let task = text("TaskId").map(|id| id.rsplit('/').next().unwrap_or(&id).to_string());
    let verb = match action.as_str() {
        "kill" => "stop",
        "status" => "check",
        "send_input" => "send input to",
        "list" => return Some("list background tasks".to_string()),
        _ => return None,
    };
    Some(match task {
        Some(task) if !task.is_empty() => format!("{verb} {task}"),
        _ => format!("{verb} a background task"),
    })
}

/// What a Helm launcher's thinking deltas and tool frames add up to: the
/// current message's cumulative thinking text, and the counter that orders
/// tool previews.
#[derive(Default)]
pub struct DiscreteLive {
    pub thinking: String,
    pub thinking_seq: u64,
    tool_seq: u64,
    last_tool_update: Option<std::time::Instant>,
}

/// A tool's running output is posted at most this often, the status slot's own
/// coalescing interval, so tool output never posts faster than reply text.
const TOOL_UPDATE_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

impl DiscreteLive {
    pub fn reset_thinking(&mut self) {
        self.thinking.clear();
        self.thinking_seq = 0;
    }

    /// The order number for the next tool preview, or None for an update that
    /// follows the last one too closely. Starts and ends are never skipped.
    pub fn next_tool_seq(&mut self, is_update: bool) -> Option<u64> {
        if is_update {
            let now = std::time::Instant::now();
            if self
                .last_tool_update
                .is_some_and(|last| now.duration_since(last) < TOOL_UPDATE_MIN_INTERVAL)
            {
                return None;
            }
            self.last_tool_update = Some(now);
        }
        self.tool_seq = self.tool_seq.saturating_add(1);
        Some(self.tool_seq)
    }
}

/// Post one preview as its own durable event, in order, instead of through the
/// single-valued status slot. A tool call is a discrete event: the slot keeps
/// only the newest preview and coalesces updates, so a call that began and
/// moved on within one beat was never posted. `source` is the transport the
/// producer's slot would have carried.
pub fn enqueue_preview_event(
    outbox_dir: &std::path::Path,
    provider: &str,
    session_id: &str,
    run_id: &str,
    source: &str,
    preview: StatusPreview,
) -> anyhow::Result<()> {
    let slot = StatusSlot {
        schema: STATUS_SLOT_SCHEMA,
        session_id: session_id.to_string(),
        provider: provider.to_string(),
        runtime_key: format!("{provider}:{session_id}"),
        run_id: run_id.to_string(),
        source: source.to_string(),
        phase: String::new(),
        tool_name: None,
        observed_at: chrono::Utc::now().to_rfc3339(),
        payload: serde_json::json!({}),
        preview: Some(preview),
        producer_epoch: String::new(),
        seq: 0,
    };
    let events = runtime_events_since(&slot, None);
    let event = events
        .iter()
        .find(|event| event["kind"] == "progress_signal")
        .ok_or_else(|| anyhow::anyhow!("a preview produced no progress event"))?;
    crate::outbox::enqueue_runtime_event(outbox_dir, event)
}

/// The bound on a running tool's output tail, the same as the Runtime Host's.
pub const MAX_TOOL_TAIL_LINES: usize = 40;
pub const MAX_TOOL_TAIL_BYTES: usize = 4 * 1024;

/// The last lines of a running tool's output: at most 40 lines and 4 KiB, cut on
/// a character boundary. Text already within both bounds is returned unchanged.
pub fn bounded_tool_tail(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let lines = text.lines().count();
    if text.len() <= MAX_TOOL_TAIL_BYTES && lines <= MAX_TOOL_TAIL_LINES {
        return Some(text.to_string());
    }
    let skip = lines.saturating_sub(MAX_TOOL_TAIL_LINES);
    let mut tail = text.lines().skip(skip).collect::<Vec<_>>().join("\n");
    if tail.len() > MAX_TOOL_TAIL_BYTES {
        let mut start = tail.len() - MAX_TOOL_TAIL_BYTES;
        while !tail.is_char_boundary(start) {
            start += 1;
        }
        tail = tail[start..].to_string();
    }
    (!tail.is_empty()).then_some(tail)
}

/// Cap on the cumulative reply text a Helm launcher carries in a preview.
pub const MAX_LIVE_TEXT_BYTES: usize = 16 * 1024;

/// Append `delta` to a cumulative live preview, stopping at the byte cap on a
/// character boundary. Shared by the OMP and Pi Helm launchers.
pub fn append_live_text(target: &mut String, delta: &str) {
    for character in delta.chars() {
        if target.len() + character.len_utf8() > MAX_LIVE_TEXT_BYTES {
            break;
        }
        target.push(character);
    }
}

/// Everything the Machine Agent needs to state a session's current status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusSlot {
    pub schema: u32,
    pub session_id: String,
    pub provider: String,
    pub runtime_key: String,
    pub run_id: String,
    pub source: String,
    pub phase: String,
    #[serde(default)]
    pub tool_name: Option<String>,
    pub observed_at: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default)]
    pub preview: Option<StatusPreview>,
    /// Identifies the writing process. A relaunch starts a new epoch, so the
    /// daemon never treats a fresh session's first status as old.
    pub producer_epoch: String,
    /// Increments on every write within an epoch.
    pub seq: u64,
}

impl StatusSlot {
    /// What the daemon compares to decide whether it has already sent this.
    pub fn version(&self) -> (String, u64) {
        (self.producer_epoch.clone(), self.seq)
    }
}

/// Which live preview a slot carries, named the way the Runtime Host names it.
///
/// The host keys a preview by the run, the turn and the sequence within it (the
/// `progress_signal` dedupe key), so this is the whole statement: a slot
/// rewritten with the same identity says nothing new about the preview, however
/// many times its phase or observation time moved. It is exactly the host's key
/// and no finer: a field the host does not key on would make the daemon send what
/// the host drops as a duplicate, and then record it as held. A producer that
/// completes a turn therefore advances `seq` with it (the OMP Helm launcher does,
/// `record_activity`), since the host cannot tell a completion at the same `seq`
/// from what it already holds.
///
/// Why the daemon omits a preview the host already accepted: OMP restates its
/// phase every 20 s, and keying delivery on the slot version re-sent the
/// identical preview about three times a minute for as long as a session sat
/// idle. The phase still ships. The host's own replay gate stays, for resends
/// caused by a lost response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewIdentity {
    run_id: String,
    turn_id: String,
    seq: u64,
}

impl StatusSlot {
    /// The preview this slot carries, if it carries one.
    pub fn preview_identity(&self) -> Option<PreviewIdentity> {
        self.preview.as_ref().map(|preview| PreviewIdentity {
            run_id: self.run_id.clone(),
            turn_id: preview.turn_id.clone(),
            seq: preview.seq,
        })
    }
}

/// The runtime events a slot states: the phase always, and the live preview
/// when the session has one.
///
/// Status is delivered straight from the slot, with no queue of its own: the
/// slot is the durable copy, so a failed send simply sends the newer value on
/// the next tick, and a daemon restart is current as soon as it reads them.
#[cfg(test)]
pub fn runtime_events(slot: &StatusSlot) -> Vec<Value> {
    runtime_events_since(slot, None)
}

/// The runtime events a slot states that the host does not already hold.
///
/// A provider that restates its phase on a timer (the OMP extension does every
/// 20 seconds) rewrites the slot each time: a new version, a new observation
/// time, and the same preview it last showed. The phase is a fresh observation;
/// the preview is not, and shipping it again made the host suppress an
/// identical batch every keepalive. `stated` is the preview the host last
/// accepted for this session, and a slot still carrying that one leaves it out.
pub fn runtime_events_since(slot: &StatusSlot, stated: Option<&PreviewIdentity>) -> Vec<Value> {
    let mut events = Vec::new();
    // A producer without a run identity says so by omission rather than by
    // sending an empty string. The Codex bridge has none: its activity has
    // never bound to a run, and inventing one here to satisfy the shape would
    // bind it to a run that does not exist.
    let run_id: Value = if slot.run_id.trim().is_empty() {
        Value::Null
    } else {
        Value::String(slot.run_id.clone())
    };
    // Some phases are local-health vocabulary the Runtime Host does not accept
    // — `finished` is the one a Console turn ends on. The durable enqueue path
    // refused those at the producer; the slot path has to refuse them here, or
    // the daemon posts a 422 every tick until the slot is retired.
    if crate::managed_phase_contract::is_wire_phase(&slot.phase) {
        events.push(serde_json::json!({
        "runtime_key": slot.runtime_key,
        "session_id": slot.session_id,
        "provider": slot.provider,
        "run_id": run_id,
        "source": slot.source,
        "kind": "phase_signal",
        "phase": slot.phase,
        "tool_name": slot.tool_name,
        "occurred_at": slot.observed_at,
        "dedupe_key": format!(
            "{}-phase:{}:{}:{}:{}",
            slot.provider, slot.session_id, slot.run_id, slot.phase, slot.observed_at
        ),
        "payload": slot.payload,
        }));
    }
    let preview_already_stated = stated.is_some_and(|stated| {
        slot.preview_identity()
            .is_some_and(|carried| &carried == stated)
    });
    if let Some(preview) = slot.preview.as_ref().filter(|_| !preview_already_stated) {
        let mut payload = serde_json::json!({
                "progress_kind": preview.progress_kind,
                "turn_id": preview.turn_id,
                "seq": preview.seq,
                "run_id": slot.run_id,
                "live_text": preview.live_text,
                "turn_completed": preview.turn_completed,
                "managed_transport": slot.source,
                "execution_lifetime": "interactive",
                "provider_session_id": preview.provider_session_id,
        });
        // Reply text carries none of these, so its payload is what it was.
        if let Some(fields) = payload.as_object_mut() {
            let labelled = [
                (
                    "preview_kind",
                    preview
                        .kind
                        .as_deref()
                        .filter(|kind| *kind != "reply" && PREVIEW_KINDS.contains(kind))
                        .map(Value::from),
                ),
                ("tool_name", preview.tool_name.clone().map(Value::from)),
                (
                    "tool_call_id",
                    preview.tool_call_id.clone().map(Value::from),
                ),
                ("tool_input", preview.tool_input.clone()),
                (
                    "tool_output",
                    preview
                        .tool_output
                        .as_deref()
                        .and_then(bounded_tool_tail)
                        .map(Value::from),
                ),
                ("tool_state", preview.tool_state.clone().map(Value::from)),
            ];
            for (key, value) in labelled {
                if let Some(value) = value {
                    fields.insert(key.into(), value);
                }
            }
        }
        events.push(serde_json::json!({
            "runtime_key": slot.runtime_key,
            "session_id": slot.session_id,
            "provider": slot.provider,
            "run_id": run_id,
            "source": slot.source,
            "kind": "progress_signal",
            "occurred_at": slot.observed_at,
            "dedupe_key": format!(
                "{}-progress:{}:{}:{}:{}",
                slot.provider, slot.session_id, slot.run_id, preview.turn_id, preview.seq
            ),
            "payload": payload,
        }));
    }
    events
}

/// How often a live slot restates that the session is still running.
///
/// The lease is short by design — freshness is about whether the machine is
/// reporting, not about how long a phase ought to last — and a hook provider
/// says nothing between its own events. This is the Machine Agent saying so
/// anyway, which is what keeps a ten-minute tool call current without inventing
/// a phase: the assertion carries the phase and its observation time unchanged.
///
/// Why renewal exists: with hook events as the only renewal, a 15 s lease would
/// have served `unknown` for 34% of in-turn time across 58,533 Claude turns
/// (hook gaps: median 7 s, p90 30 s, 23% over 15 s). The badge keeps the last
/// observed phase with its age instead. Re-sending the `phase_signal` was
/// rejected: it advances `runtime_version`, which the projector debounce
/// watches, so an unchanged phase would schedule rebuilds forever.
pub const STATUS_ASSERTION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// The assertion a live slot states: the same status, restated, with no phase.
///
/// Deliberately not a `phase_signal`. Shipping the same phase again is a change
/// the host would apply — bumping the runtime revision and replacing the
/// provider observation clock — without a new provider sample. This says
/// only what the phase cannot: the machine is still here and still willing to
/// report. Its identity is the assertion time, so a replay restates one the host
/// has already accepted rather than renewing anything.
pub fn assertion_runtime_event(
    slot: &StatusSlot,
    asserted_at: chrono::DateTime<chrono::Utc>,
) -> Value {
    let run_id: Value = if slot.run_id.trim().is_empty() {
        Value::Null
    } else {
        Value::String(slot.run_id.clone())
    };
    let asserted = asserted_at.to_rfc3339();
    serde_json::json!({
        "runtime_key": slot.runtime_key,
        "session_id": slot.session_id,
        "provider": slot.provider,
        "run_id": run_id,
        "source": slot.source,
        "kind": "status_assertion",
        "phase": Value::Null,
        "tool_name": slot.tool_name,
        "occurred_at": asserted,
        "dedupe_key": format!("{}-assert:{}:{}:{}", slot.provider, slot.session_id, slot.run_id, asserted),
        "payload": {
            // What the assertion is about, so a reader can tell the machine's
            // freshness from the provider's without reading the phase back out.
            "asserted_at": asserted,
            "observed_at": slot.observed_at,
        },
    })
}

pub fn status_slot_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("status")
}

pub fn slot_path(dir: &Path, session_id: &str) -> PathBuf {
    dir.join(format!("{session_id}.json"))
}

/// Overwrite this session's slot. Atomic for readers, not fsynced.
pub fn publish(dir: &Path, slot: &StatusSlot) -> std::io::Result<()> {
    prepare_status_dir(dir)?;
    let _guard = lock_session(dir, &slot.session_id)?;
    publish_locked(dir, slot)
}

fn prepare_status_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn publish_locked(dir: &Path, slot: &StatusSlot) -> std::io::Result<()> {
    let ready = slot_path(dir, &slot.session_id);
    // A unique temp name per write, created exclusively: two writers sharing
    // one temp path can interleave their bytes and publish the mixture.
    let temporary = dir.join(format!(
        ".{}.{}.{}.tmp",
        slot.session_id,
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    let bytes = serde_json::to_vec(slot).map_err(std::io::Error::other)?;
    file.write_all(&bytes)?;
    drop(file);
    if let Err(error) = std::fs::rename(&temporary, &ready) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

fn parse_observed_at(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|value| value.with_timezone(&chrono::Utc))
}

fn read_slot(path: &Path) -> Option<StatusSlot> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice::<StatusSlot>(&bytes)
        .ok()
        .filter(|slot| slot.schema == STATUS_SLOT_SCHEMA)
}

/// Hold an exclusive lock for one session's slot. The lock file is separate
/// from the slot so the atomic rename that publishes it stays untouched.
///
/// Re-verifies `(dev, ino)` after acquiring `flock` so concurrent lock-file
/// pruning cannot let two writers lock different inodes for the same session.
fn lock_session(dir: &Path, session_id: &str) -> std::io::Result<std::fs::File> {
    const MAX_LOCK_ATTEMPTS: usize = 16;
    let lock_path = dir.join(format!(".{session_id}.lock"));
    for _ in 0..MAX_LOCK_ATTEMPTS {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&lock_path)?;
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::MetadataExt;
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let fd_meta = file.metadata()?;
            match std::fs::metadata(&lock_path) {
                Ok(path_meta)
                    if path_meta.dev() == fd_meta.dev() && path_meta.ino() == fd_meta.ino() =>
                {
                    return Ok(file);
                }
                _ => continue,
            }
        }
        #[cfg(not(unix))]
        return Ok(file);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::WouldBlock,
        format!(
            "status slot lock {} raced past {} attempts",
            lock_path.display(),
            MAX_LOCK_ATTEMPTS
        ),
    ))
}

/// Read every current slot. Bounded by the number of live sessions.
pub fn read_all(dir: &Path) -> Vec<StatusSlot> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut slots = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_slot = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".json") && !name.starts_with('.'));
        if !is_slot {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        match serde_json::from_slice::<StatusSlot>(&bytes) {
            Ok(slot) if slot.schema == STATUS_SLOT_SCHEMA => slots.push(slot),
            // A slot from a newer or malformed writer is left alone rather than
            // guessed at: it is current truth for someone.
            _ => continue,
        }
    }
    slots
}

/// Remove orphaned `.<session_id>.lock` files that have no matching
/// `<session_id>.json` slot and have not been touched for at least `max_age`.
///
/// Acquires a non-blocking `LOCK_EX | LOCK_NB` before unlinking so an active
/// slot writer can never be raced. Prevents stale lock files from accumulating
/// in `~/.longhouse/agent/status/` and slowing every `read_all` directory scan.
pub fn prune_stale_lock_files(dir: &Path, max_age: std::time::Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        let Some(session_id) = name.strip_prefix('.').and_then(|s| s.strip_suffix(".lock")) else {
            continue;
        };
        if session_id.is_empty() || slot_path(dir, session_id).exists() {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= max_age);
        if !stale {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let Ok(file) = OpenOptions::new().write(true).open(&path) else {
                continue;
            };
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                continue;
            }
            if slot_path(dir, session_id).exists() {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        #[cfg(not(unix))]
        {
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Drop a slot only when it still belongs to the run that ended.
///
/// The per-session lock orders this with slot writers, so a delayed terminal
/// callback cannot remove a successor's status.
pub fn retire_if_run(dir: &Path, session_id: &str, run_id: &str) -> std::io::Result<bool> {
    prepare_status_dir(dir)?;
    let _guard = lock_session(dir, session_id)?;
    let path = slot_path(dir, session_id);
    if !read_slot(&path).is_some_and(|slot| slot.run_id == run_id) {
        return Ok(false);
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn discard_expired_observation(
    dir: &Path,
    observed: &StatusSlot,
    now: chrono::DateTime<chrono::Utc>,
) -> std::io::Result<bool> {
    let Some(observed_at) = parse_observed_at(&observed.observed_at) else {
        return Ok(false);
    };
    if now.signed_duration_since(observed_at) < UNKNOWN_OBSERVATION_RETENTION {
        return Ok(false);
    }
    let _guard = lock_session(dir, &observed.session_id)?;
    let path = slot_path(dir, &observed.session_id);
    if !read_slot(&path).is_some_and(|current| {
        current.run_id == observed.run_id
            && current.producer_epoch == observed.producer_epoch
            && current.seq == observed.seq
    }) {
        return Ok(false);
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Writes one session's status slot.
///
/// Every managed provider needs the same thing: state the current phase, carry
/// the newest preview, publish a transition immediately, and coalesce a stream
/// that restates itself every few milliseconds. Keeping one implementation is
/// the point — six copies of this would be six places to get the coalescing
/// window or the retirement rule subtly wrong.
/// One statement of a session's current status.
pub struct StatusUpdate<'a> {
    pub session_id: &'a str,
    pub run_id: &'a str,
    pub observed_at: &'a str,
    pub phase: &'a str,
    pub tool: Option<&'a str>,
    pub preview: Option<StatusPreview>,
    /// Merged into the published payload, for the fields only this provider
    /// knows about.
    pub extra_payload: Option<Value>,
}

impl<'a> StatusUpdate<'a> {
    pub fn phase(
        session_id: &'a str,
        run_id: &'a str,
        observed_at: &'a str,
        phase: &'a str,
    ) -> Self {
        Self {
            session_id,
            run_id,
            observed_at,
            phase,
            tool: None,
            preview: None,
            extra_payload: None,
        }
    }

    pub fn with_tool(mut self, tool: Option<&'a str>) -> Self {
        self.tool = tool;
        self
    }

    pub fn with_preview(mut self, preview: Option<StatusPreview>) -> Self {
        self.preview = preview;
        self
    }

    pub fn with_payload(mut self, extra: Value) -> Self {
        self.extra_payload = Some(extra);
        self
    }
}

/// State a Console turn's phase in the session's slot.
///
/// Console adapters are one-shot and headless, but their status is the same
/// kind of claim a Helm session makes: replaceable, restated often, and worth
/// exactly one file. What ends a Console turn is its terminal record, which
/// stays on the durable queue — so the slot carrying the last phase is not
/// load-bearing for knowing the run finished.
pub fn publish_console_phase(
    provider: &str,
    transport: &str,
    session_id: &str,
    run_id: &str,
    observed_at: &str,
    phase: &str,
    tool: Option<&str>,
    extra_payload: Value,
) {
    publisher_for(provider, transport, session_id).publish(
        StatusUpdate::phase(session_id, run_id, observed_at, phase)
            .with_tool(tool)
            .with_payload(extra_payload),
    );
}

/// Retire the current status for one Console turn.
///
/// Unlike a Helm session, a Console session can run another turn after its
/// invocation closes. Retirement is therefore scoped to the run, not latched
/// for the lifetime of the cached per-session publisher.
pub fn retire_console_run(provider: &str, transport: &str, session_id: &str, run_id: &str) {
    publisher_for(provider, transport, session_id).retire_run(session_id, run_id);
}

/// Publishers are per session and per process: the epoch and sequence they
/// carry are how the daemon tells a fresh statement from one it already sent,
/// so a provider that publishes from free functions shares one here rather
/// than minting a new epoch per call.
static PUBLISHERS: std::sync::OnceLock<Mutex<HashMap<(String, String), Arc<StatusPublisher>>>> =
    std::sync::OnceLock::new();

pub fn publisher_for(provider: &str, transport: &str, session_id: &str) -> Arc<StatusPublisher> {
    let registry = PUBLISHERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = registry.lock();
    guard
        .entry((provider.to_string(), session_id.to_string()))
        .or_insert_with(|| Arc::new(StatusPublisher::for_provider(provider, transport)))
        .clone()
}

pub struct StatusPublisher {
    dir: PathBuf,
    provider: String,
    transport: String,
    epoch: String,
    coalesce: Duration,
    state: Mutex<StatusPublisherState>,
}

#[derive(Default)]
struct StatusPublisherState {
    run_id: Option<String>,
    /// A delayed callback cannot reclaim a run superseded in this process.
    superseded_runs: HashSet<String>,
    preview: Option<StatusPreview>,
    /// The run's `live_work` snapshot (`omp_live`), restated with every phase
    /// and preview: the slot holds one value, so a statement without it would
    /// erase it.
    live_work: Option<Value>,
    last_written: Option<Instant>,
    last_phase: Option<(String, Option<String>, Option<String>)>,
    seq: u64,
    /// The current run is retired, including frames already in flight.
    retired: bool,
}

/// How long a preview-only update waits before the slot is rewritten. A token
/// stream restates the preview every few milliseconds; the reader only ever
/// wants the newest one.
pub const STATUS_SLOT_COALESCE: Duration = Duration::from_millis(100);

fn json_key(extra_payload: &Option<Value>, live_work: &Option<Value>) -> String {
    serde_json::json!([extra_payload, live_work]).to_string()
}

impl StatusPublisher {
    pub fn new(dir: PathBuf, provider: &str, transport: &str) -> Self {
        Self {
            dir,
            provider: provider.to_string(),
            transport: transport.to_string(),
            epoch: uuid::Uuid::new_v4().to_string(),
            coalesce: STATUS_SLOT_COALESCE,
            state: Mutex::new(StatusPublisherState::default()),
        }
    }

    /// Where this machine's status slots live. A launcher that cannot resolve
    /// the agent directory writes nowhere rather than guessing at a path.
    pub fn for_provider(provider: &str, transport: &str) -> Self {
        let dir = crate::config::get_agent_dir()
            .map(|agent| status_slot_dir(&agent))
            .unwrap_or_else(|_| PathBuf::from("/dev/null/longhouse-status"));
        Self::new(dir, provider, transport)
    }

    /// Publish the current phase, and the newest preview if there is one.
    ///
    /// A phase or tool change publishes immediately, and so does a completed
    /// turn: its final preview is what a reader keeps until the next turn
    /// starts, and coalescing it away leaves a truncated answer behind.
    pub fn publish(&self, update: StatusUpdate<'_>) {
        let StatusUpdate {
            session_id,
            run_id,
            observed_at,
            phase,
            tool,
            preview,
            extra_payload,
        } = update;
        let mut guard = self.state.lock();
        if guard.superseded_runs.contains(run_id) {
            return;
        }
        if guard.run_id.as_deref() != Some(run_id) {
            if let Some(previous) = guard.run_id.take() {
                guard.superseded_runs.insert(previous);
            }
            guard.run_id = Some(run_id.to_string());
            guard.preview = None;
            guard.live_work = None;
            guard.last_written = None;
            guard.last_phase = None;
            guard.retired = false;
        }
        if guard.retired {
            return;
        }
        let completes_turn = preview
            .as_ref()
            .is_some_and(|preview| preview.turn_completed);
        if let Some(preview) = preview {
            guard.preview = Some(preview);
        }
        // The payload is part of the statement, not decoration. Codex carries
        // `pause_request_still_pending` and stall evidence there, and the
        // Runtime Host takes a different branch on each — coalescing a payload
        // change away because the phase name held still would drop a
        // transition that resolves a pending question.
        let phase_key = (
            phase.to_string(),
            tool.map(str::to_string),
            Some(json_key(&extra_payload, &guard.live_work)),
        );
        let transition = guard.last_phase.as_ref() != Some(&phase_key);
        let due = guard
            .last_written
            .map(|written| written.elapsed() >= self.coalesce)
            .unwrap_or(true);
        if !transition && !due && !completes_turn {
            return;
        }
        guard.last_phase = Some(phase_key);
        guard.last_written = Some(Instant::now());
        guard.seq += 1;
        let slot = StatusSlot {
            schema: STATUS_SLOT_SCHEMA,
            session_id: session_id.to_string(),
            provider: self.provider.clone(),
            runtime_key: format!("{}:{session_id}", self.provider),
            run_id: run_id.to_string(),
            source: self.transport.clone(),
            phase: phase.to_string(),
            tool_name: tool.map(str::to_string),
            observed_at: observed_at.to_string(),
            payload: {
                let mut payload = serde_json::json!({
                    "managed_transport": self.transport,
                    "execution_lifetime": "interactive",
                    "structured_remote_approval": false,
                });
                // A provider may have to say something only it knows, such as
                // the native session id its own events are keyed by.
                if let (Some(Value::Object(extra)), Some(target)) =
                    (extra_payload, payload.as_object_mut())
                {
                    for (key, value) in extra {
                        target.insert(key, value);
                    }
                }
                if let Some(live_work) = &guard.live_work {
                    payload[crate::omp_live::LIVE_WORK] = live_work.clone();
                }
                payload
            },
            preview: guard.preview.clone(),
            producer_epoch: self.epoch.clone(),
            seq: guard.seq,
        };
        if let Err(error) = publish(&self.dir, &slot) {
            eprintln!(
                "[{}-helm] status slot publish failed for {}: {error}",
                self.provider, slot.session_id
            );
        }
    }

    /// State what `run_id` has open, from its next publish on. A run this
    /// publisher has not seen yet is taken up here, so the snapshot is not lost
    /// to the reset its first publish would do.
    pub fn set_live_work(&self, run_id: &str, live_work: Value) {
        let mut guard = self.state.lock();
        if guard.superseded_runs.contains(run_id) {
            return;
        }
        if guard.run_id.as_deref() != Some(run_id) {
            if let Some(previous) = guard.run_id.take() {
                guard.superseded_runs.insert(previous);
            }
            guard.run_id = Some(run_id.to_string());
            guard.preview = None;
            guard.last_written = None;
            guard.last_phase = None;
            guard.retired = false;
        }
        guard.live_work = Some(live_work);
    }

    /// A new turn starts with no preview. Without this the next phase snapshot
    /// carries the previous turn's text.
    pub fn clear_preview(&self) {
        let mut guard = self.state.lock();
        guard.preview = None;
    }

    /// Retire the current status only if it still belongs to `run_id`.
    ///
    /// A newer turn may already have replaced the slot while an older terminal
    /// callback is winding down. The publisher state and the locked file check
    /// both guard that transition.
    pub fn retire_run(&self, session_id: &str, run_id: &str) {
        let mut guard = self.state.lock();
        if guard
            .run_id
            .as_deref()
            .is_some_and(|current_run_id| current_run_id != run_id)
        {
            return;
        }
        guard.run_id = Some(run_id.to_string());
        guard.retired = true;
        guard.preview = None;
        guard.live_work = None;
        if let Err(error) = retire_if_run(&self.dir, session_id, run_id) {
            eprintln!(
                "[{}] status slot retirement failed for {} run {}: {error}",
                self.provider, session_id, run_id
            );
        }
    }
    /// Remove a slot left behind by an adopted session only if it still
    /// belongs to the run whose terminal record was enqueued.
    pub fn remove_slot_if_run(&self, session_id: &str, run_id: &str) -> std::io::Result<bool> {
        let mut guard = self.state.lock();
        if guard.run_id.as_deref() == Some(run_id) {
            guard.retired = true;
            guard.preview = None;
            guard.live_work = None;
        }
        retire_if_run(&self.dir, session_id, run_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn manage_task_summary_names_the_task_not_the_json() {
        let conv = "11111111-2222-4333-8444-555555555555";
        let kill = json!({"Action": "kill", "TaskId": format!("{conv}/task-22740")});
        assert_eq!(
            tool_arguments_summary("manage_task", &kill),
            "stop task-22740"
        );
        // Older transcripts store each argument JSON-quoted.
        let quoted = json!({"Action": "\"status\"", "TaskId": format!("\"{conv}/task-7\"")});
        assert_eq!(
            tool_arguments_summary("manage_task", &quoted),
            "check task-7"
        );
        assert_eq!(
            tool_arguments_summary("manage_task", &json!({"Action": "list"})),
            "list background tasks"
        );
    }

    fn slot(session: &str, phase: &str, seq: u64) -> StatusSlot {
        StatusSlot {
            schema: STATUS_SLOT_SCHEMA,
            session_id: session.into(),
            provider: "omp".into(),
            runtime_key: format!("omp:{session}"),
            run_id: "run-1".into(),
            source: "omp_helm_channel".into(),
            phase: phase.into(),
            tool_name: None,
            observed_at: "2026-09-17T15:00:00Z".into(),
            payload: json!({"managed_transport": "omp_helm_channel"}),
            preview: None,
            producer_epoch: "epoch-1".into(),
            seq,
        }
    }

    #[test]
    fn expired_unknown_observations_discard_only_the_exact_stale_version() {
        let tmp = TempDir::new().unwrap();
        let dir = status_slot_dir(tmp.path());
        let now = chrono::Utc::now();
        let mut old = slot("unknown", "thinking", 1);
        old.observed_at = (now - chrono::Duration::hours(25)).to_rfc3339();
        publish(&dir, &old).unwrap();
        assert!(discard_expired_observation(&dir, &old, now).unwrap());
        assert!(!slot_path(&dir, "unknown").exists());

        publish(&dir, &old).unwrap();
        let mut fresh = old.clone();
        fresh.seq += 1;
        fresh.observed_at = now.to_rfc3339();
        publish(&dir, &fresh).unwrap();
        assert!(!discard_expired_observation(&dir, &old, now).unwrap());
        let retained = read_all(&dir).pop().unwrap();
        assert_eq!(retained.seq, fresh.seq);
        assert_eq!(retained.observed_at, fresh.observed_at);
        assert!(!discard_expired_observation(&dir, &fresh, now).unwrap());
    }

    #[test]
    fn an_assertion_restates_the_status_without_stating_a_phase() {
        let live = slot("s1", "running", 3);
        let asserted = chrono::DateTime::from_timestamp(1_758_120_000, 0).expect("ts");
        let event = assertion_runtime_event(&live, asserted);

        // Phase-less on purpose: the host applies a phase, and applying this one
        // again would bump its runtime revision and re-anchor the phase for a
        // statement that says nothing new about the provider.
        assert_eq!(event["kind"], "status_assertion");
        assert_eq!(event["phase"], Value::Null);
        // What the assertion is about, kept separate from when it was made.
        assert_eq!(event["payload"]["observed_at"], live.observed_at);
        assert_eq!(event["payload"]["asserted_at"], asserted.to_rfc3339());
        assert_eq!(event["occurred_at"], asserted.to_rfc3339());
        // Identity is the assertion itself, so a replay restates one the host
        // has already accepted instead of renewing anything.
        assert_eq!(
            event["dedupe_key"],
            format!("omp-assert:s1:run-1:{}", asserted.to_rfc3339())
        );
        let later = assertion_runtime_event(&live, asserted + chrono::Duration::seconds(5));
        assert_ne!(later["dedupe_key"], event["dedupe_key"]);
    }

    #[test]
    fn one_file_per_session_no_matter_how_often_it_is_written() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = status_slot_dir(tmp.path());
        for seq in 0..500 {
            publish(&dir, &slot("s1", "thinking", seq)).expect("publish");
        }
        publish(&dir, &slot("s2", "running", 0)).expect("publish");

        let ready = std::fs::read_dir(&dir)
            .expect("read_dir")
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.ends_with(".json"))
            })
            .count();
        assert_eq!(ready, 2, "one slot per session, not one per write");

        let slots = read_all(&dir);
        assert_eq!(slots.len(), 2);
        let s1 = slots
            .iter()
            .find(|slot| slot.session_id == "s1")
            .expect("s1");
        assert_eq!(s1.seq, 499, "the slot holds the newest write");
    }

    #[test]
    fn a_slot_states_its_phase_and_its_preview() {
        let mut value = slot("s1", "running", 7);
        value.tool_name = Some("bash".into());
        value.preview = Some(StatusPreview {
            turn_id: "turn-9".into(),
            seq: 42,
            live_text: "partial answer".into(),
            turn_completed: false,
            progress_kind: "omp_helm_stream".into(),
            provider_session_id: Some("native-1".into()),
            ..Default::default()
        });

        let events = runtime_events(&value);

        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["kind"], "phase_signal");
        assert_eq!(events[0]["phase"], "running");
        assert_eq!(events[0]["tool_name"], "bash");
        assert_eq!(events[1]["kind"], "progress_signal");
        assert_eq!(events[1]["payload"]["live_text"], "partial answer");
        assert_eq!(events[1]["payload"]["seq"], 42);
        // Cumulative text carries everything the deltas said, so no delta is
        // transported at all.
        assert!(events[1]["payload"].get("delta").is_none());
    }

    fn labelled_slot(kind: Option<&str>) -> StatusSlot {
        let mut value = slot("s1", "running", 7);
        value.preview = Some(StatusPreview {
            turn_id: "turn-9".into(),
            seq: 3,
            live_text: "line one".into(),
            progress_kind: "claude_helm_stream".into(),
            kind: kind.map(str::to_string),
            tool_name: kind
                .filter(|k| *k != "thinking")
                .map(|_| "Bash".to_string()),
            tool_call_id: Some("call-1".into()),
            tool_output: Some("line one".into()),
            tool_state: Some("running".into()),
            ..Default::default()
        });
        value
    }

    /// Reply text has no label, and its payload is byte-for-byte what it was
    /// before kinds existed.
    #[test]
    fn reply_text_states_none_of_the_kind_fields() {
        let mut value = slot("s1", "running", 7);
        value.preview = Some(StatusPreview {
            turn_id: "turn-9".into(),
            seq: 3,
            live_text: "the answer".into(),
            progress_kind: "claude_helm_stream".into(),
            ..Default::default()
        });
        let payload = &runtime_events(&value)[1]["payload"];
        for key in [
            "preview_kind",
            "tool_name",
            "tool_call_id",
            "tool_input",
            "tool_output",
            "tool_state",
        ] {
            assert!(
                payload.get(key).is_none(),
                "{key} must be absent on a reply"
            );
        }
    }

    /// A thinking preview names itself. It must never reach the host looking
    /// like reply text, so the kind is on the wire and no reply-shaped payload
    /// is produced for it.
    #[test]
    fn a_thinking_preview_is_labelled_thinking_on_the_wire() {
        let events = runtime_events(&labelled_slot(Some("thinking")));
        let payload = &events[1]["payload"];
        assert_eq!(payload["preview_kind"], "thinking");
        assert_ne!(payload["preview_kind"], "reply");
        assert!(payload.get("tool_name").is_none(), "thinking is not a tool");
    }

    #[test]
    fn a_tool_preview_carries_its_name_id_state_and_output_tail() {
        let events = runtime_events(&labelled_slot(Some("tool")));
        let payload = &events[1]["payload"];
        assert_eq!(payload["preview_kind"], "tool");
        assert_eq!(payload["tool_name"], "Bash");
        assert_eq!(payload["tool_call_id"], "call-1");
        assert_eq!(payload["tool_state"], "running");
        assert_eq!(payload["tool_output"], "line one");
    }

    /// An old slot file (written before these fields) still reads, as reply
    /// text, and a new file read by an old reader is the reader's concern: the
    /// fields are additive.
    #[test]
    fn a_slot_written_before_kinds_reads_as_reply_text() {
        let old =
            r#"{"turn_id":"t","seq":1,"live_text":"x","turn_completed":false,"progress_kind":"k"}"#;
        let preview: StatusPreview = serde_json::from_str(old).expect("old preview reads");
        assert_eq!(preview.kind, None);
        assert_eq!(preview.tool_output, None);
    }

    #[test]
    fn a_tool_output_tail_is_bounded_in_lines_and_bytes() {
        assert_eq!(bounded_tool_tail(""), None);
        assert_eq!(bounded_tool_tail("a\nb").as_deref(), Some("a\nb"));
        let many = (0..500)
            .map(|n| format!("line{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = bounded_tool_tail(&many).unwrap();
        assert_eq!(tail.lines().count(), MAX_TOOL_TAIL_LINES);
        assert!(tail.ends_with("line499") && tail.starts_with("line460"));
        let wide = "é".repeat(10_000);
        let tail = bounded_tool_tail(&wide).unwrap();
        assert!(tail.len() <= MAX_TOOL_TAIL_BYTES);
        assert!(
            tail.chars().all(|c| c == 'é'),
            "cut on a character boundary"
        );
        // The payload bounds an oversized tail a producer handed over.
        let mut value = labelled_slot(Some("tool"));
        value.preview.as_mut().unwrap().tool_output = Some(many);
        let payload = &runtime_events(&value)[1]["payload"];
        assert_eq!(payload["tool_output"].as_str().unwrap().lines().count(), 40);
    }

    /// A rewrite of the slot is a new observation of the phase, not a new
    /// preview. What the host already holds is left out; anything else, a new
    /// sequence, a new turn, a new run, still goes, and a turn completing is a
    /// new sequence.
    #[test]
    fn a_preview_the_host_already_holds_is_not_stated_again() {
        let mut carrying = slot("s1", "idle", 9);
        carrying.preview = Some(StatusPreview {
            turn_id: "turn-9".into(),
            seq: 58,
            live_text: "the answer".into(),
            turn_completed: false,
            progress_kind: "omp_helm_stream".into(),
            provider_session_id: None,
            ..Default::default()
        });
        let held = carrying.preview_identity();
        assert!(held.is_some());
        let kinds = |slot: &StatusSlot, stated: Option<&PreviewIdentity>| {
            runtime_events_since(slot, stated)
                .iter()
                .map(|event| event["kind"].as_str().unwrap_or_default().to_string())
                .collect::<Vec<_>>()
        };

        assert_eq!(kinds(&carrying, None), ["phase_signal", "progress_signal"]);
        // Same preview, restated phase (a newer version and observation).
        let mut rewritten = carrying.clone();
        rewritten.seq += 1;
        rewritten.observed_at = "2026-09-17T15:00:20Z".into();
        assert_eq!(kinds(&rewritten, held.as_ref()), ["phase_signal"]);

        let differs = |change: &dyn Fn(&mut StatusSlot)| {
            let mut next = rewritten.clone();
            change(&mut next);
            kinds(&next, held.as_ref())
        };
        let both = ["phase_signal", "progress_signal"];
        assert_eq!(differs(&|s| s.preview.as_mut().unwrap().seq = 59), both);
        assert_eq!(
            differs(&|s| s.preview.as_mut().unwrap().turn_id = "turn-10".into()),
            both
        );
        assert_eq!(differs(&|s| s.run_id = "run-2".into()), both);
        assert_eq!(
            differs(&|s| {
                let preview = s.preview.as_mut().unwrap();
                preview.seq = 59;
                preview.turn_completed = true;
            }),
            both
        );
        // The host's dedupe key is (run, turn, seq): at the same one it drops the
        // event, so sending it would only be recorded as held without being so.
        assert_eq!(
            differs(&|s| s.preview.as_mut().unwrap().turn_completed = true),
            ["phase_signal"]
        );
    }

    /// `finished` is local-health vocabulary, not a wire phase. The durable
    /// enqueue path refused it at the producer; the slot path has to refuse it
    /// in the projection, or the daemon posts a rejected event every tick
    /// until the slot is retired.
    #[test]
    fn a_local_health_phase_is_never_projected_onto_the_wire() {
        let mut finished = slot("s1", "finished", 1);
        finished.preview = Some(StatusPreview {
            turn_id: "turn-1".into(),
            seq: 1,
            live_text: "the answer".into(),
            turn_completed: true,
            progress_kind: "cursor_print_stream".into(),
            provider_session_id: None,
            ..Default::default()
        });

        let events = runtime_events(&finished);

        assert!(
            events.iter().all(|event| event["kind"] != "phase_signal"),
            "a phase the host rejects is never sent"
        );
        assert_eq!(events.len(), 1, "the preview still ships");
        assert_eq!(events[0]["kind"], "progress_signal");
    }

    /// A producer with no run identity says so by omission. Shipping an empty
    /// string would bind activity to a run that does not exist; the Codex
    /// bridge is the live example, and its events carry no run id today.
    #[test]
    fn a_slot_without_a_run_omits_it_rather_than_sending_an_empty_one() {
        let mut runless = slot("s1", "running", 1);
        runless.run_id = String::new();

        let events = runtime_events(&runless);

        assert_eq!(events[0]["run_id"], Value::Null);
        assert_eq!(events[0]["session_id"], "s1");
    }

    #[test]
    fn a_slot_without_a_preview_states_only_its_phase() {
        let events = runtime_events(&slot("s1", "idle", 1));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["kind"], "phase_signal");
    }

    #[test]
    fn a_run_scoped_retirement_leaves_nothing_behind() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = status_slot_dir(tmp.path());
        publish(&dir, &slot("s1", "idle", 1)).expect("publish");
        assert!(retire_if_run(&dir, "s1", "run-1").expect("retire matching run"));
        assert!(read_all(&dir).is_empty());
    }

    #[test]
    fn a_slot_from_an_unknown_schema_is_left_alone() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = status_slot_dir(tmp.path());
        std::fs::create_dir_all(&dir).expect("create");
        let mut future = serde_json::to_value(slot("s1", "idle", 1)).expect("value");
        future["schema"] = json!(STATUS_SLOT_SCHEMA + 1);
        std::fs::write(
            slot_path(&dir, "s1"),
            serde_json::to_vec(&future).expect("bytes"),
        )
        .expect("write");

        assert!(read_all(&dir).is_empty());
        assert!(slot_path(&dir, "s1").exists(), "and it is not deleted");
    }

    /// Every provider shares one publisher, so the contract is proven once:
    /// a transition publishes immediately, a restatement inside the window
    /// does not, and the wire events carry that provider's own identity.
    #[test]
    fn the_publisher_is_provider_generic() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = status_slot_dir(tmp.path());
        let publisher = StatusPublisher::new(dir.clone(), "pi", "pi_helm_channel");

        publisher.publish(
            StatusUpdate::phase("s1", "run-1", "2026-09-17T15:00:01Z", "running")
                .with_tool(Some("bash")),
        );
        let first = read_all(&dir).pop().expect("slot");
        assert_eq!(first.provider, "pi");
        assert_eq!(first.runtime_key, "pi:s1");
        assert_eq!(first.source, "pi_helm_channel");
        assert_eq!(first.phase, "running");

        // The same statement again, inside the coalesce window.
        publisher.publish(
            StatusUpdate::phase("s1", "run-1", "2026-09-17T15:00:02Z", "running")
                .with_tool(Some("bash")),
        );
        assert_eq!(read_all(&dir).pop().expect("slot").seq, first.seq);

        // A transition is never coalesced.
        publisher.publish(StatusUpdate::phase(
            "s1",
            "run-1",
            "2026-09-17T15:00:03Z",
            "idle",
        ));
        let idle = read_all(&dir).pop().expect("slot");
        assert_eq!(idle.phase, "idle");
        assert!(idle.seq > first.seq);

        let events = runtime_events(&idle);
        assert_eq!(events[0]["provider"], "pi");
        assert!(
            events[0]["dedupe_key"]
                .as_str()
                .expect("key")
                .starts_with("pi-phase:"),
            "each provider's events carry its own identity"
        );

        publisher.retire_run("s1", "run-1");
        assert!(read_all(&dir).is_empty());
        publisher.publish(StatusUpdate::phase(
            "s1",
            "run-1",
            "2026-09-17T15:00:04Z",
            "running",
        ));
        assert!(
            read_all(&dir).is_empty(),
            "a retired run states nothing further"
        );
    }

    #[test]
    fn a_new_console_turn_republishes_and_an_old_run_cannot_retire_it() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = status_slot_dir(tmp.path());
        let publisher = StatusPublisher::new(dir.clone(), "codex", "codex_app_server");

        publisher.publish(StatusUpdate::phase(
            "session-1",
            "run-1",
            "2026-09-17T15:00:01Z",
            "thinking",
        ));
        publisher.retire_run("session-1", "run-1");
        assert!(
            read_all(&dir).is_empty(),
            "a settled Console turn has no current status"
        );

        publisher.publish(StatusUpdate::phase(
            "session-1",
            "run-2",
            "2026-09-17T15:00:02Z",
            "thinking",
        ));
        let successor = read_all(&dir).pop().expect("new turn status");
        assert_eq!(successor.run_id, "run-2");
        assert_eq!(successor.phase, "thinking");

        publisher.retire_run("session-1", "run-1");
        assert_eq!(
            read_all(&dir)
                .pop()
                .expect("successor remains current")
                .run_id,
            "run-2",
            "a late terminal for the earlier run must not remove the successor"
        );
        publisher.publish(StatusUpdate::phase(
            "session-1",
            "run-1",
            "2026-09-17T15:00:05Z",
            "running",
        ));
        let current = read_all(&dir).pop().expect("successor status");
        assert_eq!(current.run_id, "run-2");
        assert_eq!(current.phase, "thinking");

        let stale_owner = StatusPublisher::new(dir.clone(), "codex", "codex_app_server");
        stale_owner.publish(StatusUpdate::phase(
            "session-2",
            "run-old",
            "2026-09-17T15:00:03Z",
            "thinking",
        ));
        let successor_owner = StatusPublisher::new(dir.clone(), "codex", "codex_app_server");
        successor_owner.publish(StatusUpdate::phase(
            "session-2",
            "run-new",
            "2026-09-17T15:00:04Z",
            "running",
        ));
        stale_owner.retire_run("session-2", "run-old");
        let successor = read_all(&dir)
            .into_iter()
            .find(|slot| slot.session_id == "session-2")
            .expect("successor slot");
        assert_eq!(
            successor.run_id, "run-new",
            "an independent old publisher cannot remove a successor slot"
        );
    }

    /// Codex carries `pause_request_still_pending` and stall evidence in its
    /// payload, and the Runtime Host takes a different branch on each. A
    /// payload change is therefore a transition, even when the phase name
    /// holds still: coalescing it away would drop the statement that resolves
    /// a pending question.
    #[test]
    fn a_payload_change_publishes_even_inside_the_coalesce_window() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = status_slot_dir(tmp.path());
        let publisher = StatusPublisher::new(dir.clone(), "codex", "codex_app_server");

        publisher.publish(
            StatusUpdate::phase("s1", "run-1", "2026-09-17T15:00:01Z", "running")
                .with_payload(json!({"pause_request_still_pending": true})),
        );
        let pending = read_all(&dir).pop().expect("slot");
        assert_eq!(pending.payload["pause_request_still_pending"], true);

        // Same phase, same tool, immediately after — but it now says the
        // question is no longer pending.
        publisher.publish(
            StatusUpdate::phase("s1", "run-1", "2026-09-17T15:00:01Z", "running")
                .with_payload(json!({"pause_request_still_pending": false})),
        );
        let resolved = read_all(&dir).pop().expect("slot");
        assert_eq!(resolved.payload["pause_request_still_pending"], false);
        assert!(
            resolved.seq > pending.seq,
            "the change was published, not coalesced"
        );
    }

    /// Two threads publishing the same session raced through one shared temp
    /// path before this: each write now creates its own.
    #[test]
    fn concurrent_publishes_never_interleave_their_bytes() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = status_slot_dir(tmp.path());
        std::thread::scope(|scope| {
            for worker in 0..8 {
                let dir = dir.clone();
                scope.spawn(move || {
                    for seq in 0..200 {
                        let mut value = slot("s1", "thinking", worker * 1000 + seq);
                        value.preview = Some(StatusPreview {
                            turn_id: "turn-1".into(),
                            seq,
                            live_text: "y".repeat(2048),
                            turn_completed: false,
                            progress_kind: "omp_helm_stream".into(),
                            provider_session_id: None,
                            ..Default::default()
                        });
                        publish(&dir, &value).expect("publish");
                    }
                });
            }
        });

        let slots = read_all(&dir);
        assert_eq!(slots.len(), 1, "still one slot");
        assert_eq!(
            slots[0].preview.as_ref().expect("preview").live_text.len(),
            2048
        );
        let leftovers = std::fs::read_dir(&dir)
            .expect("read_dir")
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.ends_with(".tmp"))
            })
            .count();
        assert_eq!(leftovers, 0, "no temp file is left behind");
    }

    #[test]
    fn a_reader_never_sees_a_partial_value() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = status_slot_dir(tmp.path());
        let writer_dir = dir.clone();
        let writer = std::thread::spawn(move || {
            for seq in 0..2_000 {
                let mut value = slot("s1", "thinking", seq);
                value.preview = Some(StatusPreview {
                    turn_id: "turn-1".into(),
                    seq,
                    live_text: "x".repeat(4096),
                    turn_completed: false,
                    progress_kind: "omp_helm_stream".into(),
                    provider_session_id: None,
                    ..Default::default()
                });
                publish(&writer_dir, &value).expect("publish");
            }
        });
        for _ in 0..2_000 {
            for slot in read_all(&dir) {
                assert_eq!(slot.session_id, "s1");
                assert_eq!(slot.schema, STATUS_SLOT_SCHEMA);
            }
        }
        writer.join().expect("writer thread");
    }

    #[test]
    fn prune_stale_lock_files_removes_only_unlocked_orphans_past_max_age() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = status_slot_dir(tmp.path());

        // Active session keeps its lock file even when max_age is zero.
        publish(&dir, &slot("active", "running", 1)).expect("publish active");

        // Retired session leaves an orphaned lock file.
        publish(&dir, &slot("retired", "idle", 1)).expect("publish retired");
        assert!(retire_if_run(&dir, "retired", "run-1").expect("retire"));

        // Orphaned lock file currently held by a writer must not be pruned.
        publish(&dir, &slot("held", "idle", 1)).expect("publish held");
        assert!(retire_if_run(&dir, "held", "run-1").expect("retire held"));
        let _held_guard = lock_session(&dir, "held").expect("lock held");

        // Fresh orphan is spared when max_age is in the future.
        assert_eq!(prune_stale_lock_files(&dir, Duration::from_secs(3600)), 0);
        assert!(dir.join(".retired.lock").exists());

        // With max_age == 0, only the unlocked orphan is removed.
        assert_eq!(prune_stale_lock_files(&dir, Duration::ZERO), 1);
        assert!(!dir.join(".retired.lock").exists());
        assert!(dir.join(".active.lock").exists());
        assert!(dir.join(".held.lock").exists());

        // Publishing to the pruned session id recreates the lock cleanly.
        publish(&dir, &slot("retired", "thinking", 2)).expect("republish retired");
        assert_eq!(read_all(&dir).len(), 2);
    }
}
