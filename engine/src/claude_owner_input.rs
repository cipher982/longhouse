//! Owner input for Claude Helm through Longhouse's Claude Code mod.
//!
//! Claude Code labels every channel message "NOT from your user", so a message
//! the owner sent from the Longhouse app reached Claude as untrusted outside
//! input. Since Claude Code 2.1.287 a mod (a plugin whose JavaScript runs inside
//! Claude Code) can submit a prompt as the user's own words with
//! `$.prompt.submit({ text, asUser: true })`. `longhouse claude` loads
//! Longhouse's mod (`engine/assets/claude-mod`) with `--plugin-dir`; the mod
//! runs `longhouse-engine claude-owner-input watch`, which streams this
//! session's owner inputs, and reports each step with `... ack`.
//!
//! Why a mod: Claude Code wraps every channel message in "This is NOT from your
//! user ... untrusted external data" by the message's origin kind (`peer`,
//! `channel`, `plugin` and others are wrapped; `human` is not), and a channel
//! message is always `channel`. Telling the model in the channel instructions
//! that the owner sent it was not enough: Haiku 4.5 refused owner sends as
//! prompt injection (2026-10-10). Settings hooks cannot do it (a Stop block
//! reads as hook feedback, `additionalContext` as a system reminder), and no
//! Claude Code setting maps a channel to `human`. Console input is already a
//! genuine user message. Typing into a PTY Longhouse owns (`pty_relay`) is the
//! fallback if the mod route breaks. Spike on 2.1.296: a mod's `asUser`
//! submit reaches the model as bare user text, and submitting over a local
//! draft leaves the draft untouched, so no draft arbitration is needed.
//!
//! Limits of the mod route, all Claude Code behaviour:
//! - `$.prompt.submit` always queues at priority `later`, so it is a turn
//!   start, never mid-turn; steers stay on the lifecycle hook path.
//! - It refuses text starting with `/` and takes no attachments; slash
//!   commands go through `$.command.run` (`slash_input.rs` decides what is one).
//! - A queued prompt Claude Code later discards (session end, `/clear`) is
//!   recorded `failed` in the ledger after the send was reported accepted.
//!   Waiting for the turn start instead would hold a busy session's send for
//!   the whole running turn.
//! - The engine, not the mod, owns delivery acknowledgement: module state
//!   resets when a mod reloads, and an in-memory dedupe resubmitted a message.
//!   The mod claims an input by atomic rename before submitting, so an input
//!   the engine withdrew is never submitted.
//!
//! The engine owns delivery, in one directory per session,
//! `<state_root>/sessions/<session>.owner-input/`:
//!
//! - `route.json`: the launch's decision, mod or channel, and why.
//! - `watch.lock`: held by the live watcher, so a free lock means no mod is
//!   attached.
//! - `pending/<seq>-<id>.json`: enqueued and not yet taken by the mod. Only
//!   pending inputs are offered as new, so a mod reload never submits twice.
//! - `claimed/<seq>-<id>.json`: the mod took it and submits it.
//! - `ledger.jsonl`: every step, appended: `claimed`, `submitted` (Claude Code
//!   queued the prompt, or is running a slash command that has not finished),
//!   `delivered` (its turn started), `command_ran` (a command finished without
//!   opening a turn), `failed`, `aborted`, `no_turn`.
//!
//! Only owner input takes this path. Peer messages carry the Runtime Host's
//! `[Longhouse directed input]` envelope and stay on the labelled channel; the
//! channel control is the one place that decides, and it never enqueues an
//! envelope here.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::json;

/// The owner's input goes through the mod as the user's own words.
pub const PATH_MOD: &str = "claude_mod";
/// The owner's input goes through the channel, labelled as outside input.
pub const PATH_CHANNEL: &str = "channel";

/// The first Claude Code with `$.prompt.submit({ asUser: true })`. Below it, or
/// with managed settings that turn mods off, the launch falls back to the
/// channel, says so in the terminal, and every send result names the route and
/// reason (`owner_input_path`, `owner_input_reason`).
pub const MIN_CLAUDE_CODE_VERSION: (u64, u64, u64) = (2, 1, 287);

/// The mod's name. Claude Code shows "Prompt from the longhouse plugin" above
/// each message it submits, so the person at the terminal sees where it came
/// from; the model reads the owner's text alone.
pub const MOD_NAME: &str = "longhouse";

/// Environment the launcher sets for the mod: the engine it runs.
pub const ENGINE_ENV: &str = "LONGHOUSE_OWNER_INPUT_ENGINE";

const ROUTE_FILE: &str = "route.json";
const QUESTION_FILE: &str = "question.json";
const WATCHER_FILE: &str = "watcher.json";
const LOCK_FILE: &str = "watch.lock";
const LEDGER_FILE: &str = "ledger.jsonl";
const PENDING_DIR: &str = "pending";
const CLAIMED_DIR: &str = "claimed";

/// Ledger states that end an input. A claimed file is removed once one lands.
const TERMINAL_STATES: &[&str] = &[
    "delivered",
    "command_ran",
    "failed",
    "aborted",
    "no_turn",
    "answered",
    "withdrawn",
];
/// States the mod may record with `ack`. `claimed` goes through [`claim`].
pub const ACK_STATES: &[&str] = &[
    "submitted",
    "delivered",
    "command_ran",
    "failed",
    "aborted",
    "no_turn",
    "answered",
];

const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// After the mod claimed an input it submits it at once; this bounds how long
/// the engine waits for that report before calling the outcome unknown.
const CLAIMED_GRACE: Duration = Duration::from_secs(5);

// --- The launch decision ----------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerInputRoute {
    /// [`PATH_MOD`] or [`PATH_CHANNEL`].
    pub path: String,
    /// Why the channel, when it is the channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_code_version: Option<String>,
    pub decided_at: String,
}

impl OwnerInputRoute {
    pub fn uses_mod(&self) -> bool {
        self.path == PATH_MOD
    }
}

/// `claude --version` prints `2.1.296 (Claude Code)`.
pub fn parse_claude_code_version(output: &str) -> Option<(u64, u64, u64)> {
    let token = output.split_whitespace().next()?;
    let mut parts = token.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts
        .next()?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    Some((major, minor, patch))
}

/// The route a launch takes: the mod when this Claude Code can submit as the
/// user and nothing turns mods off, otherwise the channel with the reason.
pub fn decide_route(version_output: Option<&str>, blocked_by: Option<&str>) -> OwnerInputRoute {
    let version = version_output
        .and_then(|output| output.split_whitespace().next())
        .map(str::to_owned);
    let parsed = version_output.and_then(parse_claude_code_version);
    let reason = match (parsed, blocked_by) {
        (None, _) => Some("claude_code_version_unknown".to_string()),
        (Some(found), _) if found < MIN_CLAUDE_CODE_VERSION => {
            Some("claude_code_predates_mods".to_string())
        }
        (Some(_), Some(setting)) => Some(format!("mods_disabled_by_settings:{setting}")),
        (Some(_), None) => None,
    };
    OwnerInputRoute {
        path: if reason.is_none() {
            PATH_MOD
        } else {
            PATH_CHANNEL
        }
        .to_string(),
        reason,
        claude_code_version: version,
        decided_at: chrono::Utc::now().to_rfc3339(),
    }
}

/// The settings that stop a `--plugin-dir` mod from running. Managed settings
/// can reject the flag outright (`disableSideloadFlags`), and then Claude does
/// not start at all, so they are read before the flag is passed. The user's own
/// `disableAllHooks` also turns installed mods off.
const MOD_BLOCKING_MANAGED_KEYS: &[&str] = &[
    "disableSideloadFlags",
    "allowManagedModsOnly",
    "allowManagedHooksOnly",
    "disableAllHooks",
];

pub fn managed_settings_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if cfg!(target_os = "macos") {
        paths.push(PathBuf::from(
            "/Library/Application Support/ClaudeCode/managed-settings.json",
        ));
    } else {
        paths.push(PathBuf::from("/etc/claude-code/managed-settings.json"));
    }
    paths
}

/// The first setting, in managed settings or the user's own, that keeps the
/// mod from running; `None` when nothing does.
pub fn mod_blocking_setting(managed: &[PathBuf], user_settings: Option<&Path>) -> Option<String> {
    for path in managed {
        let Some(value) = read_json(path) else {
            continue;
        };
        for key in MOD_BLOCKING_MANAGED_KEYS {
            if json_flag_set(&value, key) {
                return Some((*key).to_string());
            }
        }
    }
    let user = user_settings.and_then(read_json)?;
    (user.get("disableAllHooks") == Some(&json!(true))).then(|| "disableAllHooks".to_string())
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// `allowManagedModsOnly` is an option on the built-in guard, so it can sit
/// below the top level; any `true` under that name counts.
fn json_flag_set(value: &serde_json::Value, key: &str) -> bool {
    match value {
        serde_json::Value::Object(map) => map.iter().any(|(name, inner)| {
            (name == key && inner == &json!(true)) || json_flag_set(inner, key)
        }),
        serde_json::Value::Array(items) => items.iter().any(|inner| json_flag_set(inner, key)),
        _ => false,
    }
}

// --- The spool --------------------------------------------------------------

/// `<state_root>/sessions/<session>.owner-input`, beside the channel state file.
pub fn spool_dir(state_root: &Path, session_id: &str) -> PathBuf {
    state_root
        .join("sessions")
        .join(format!("{session_id}.owner-input"))
}

pub fn write_route(dir: &Path, route: &OwnerInputRoute) -> io::Result<()> {
    create_private_dir(dir)?;
    write_atomic(&dir.join(ROUTE_FILE), &serde_json::to_vec_pretty(route)?)
}

pub fn read_route(dir: &Path) -> Option<OwnerInputRoute> {
    serde_json::from_slice(&fs::read(dir.join(ROUTE_FILE)).ok()?).ok()
}

/// Whether a watcher holds the lock, which is whether the mod is attached.
#[cfg(unix)]
pub fn watcher_attached(dir: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(file) = File::open(dir.join(LOCK_FILE)) else {
        return false;
    };
    // Taking the lock means nobody holds it; drop releases it again. Only a
    // lock someone holds counts: a filesystem that cannot lock is no mod.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return false;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
}

#[cfg(not(unix))]
pub fn watcher_attached(_dir: &Path) -> bool {
    false
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerInputItem {
    pub id: String,
    /// `send`, `abort` or `answer`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// For `answer`: the question it answers and how.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<QuestionAnswer>,
    pub enqueued_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub id: String,
    pub state: String,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

/// File names sort in arrival order and carry the id, so the id alone finds an
/// input in either directory.
fn item_file_name(id: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("{nanos:020}-{id}.json")
}

/// The queue id for a Runtime Host command id: the id itself when it is a
/// plain token, otherwise a digest of it, so the same command always maps to the
/// same input and a replay is recognised.
pub fn input_id_for_command(command_id: &str) -> String {
    if valid_id(command_id) {
        return command_id.to_string();
    }
    use sha2::{Digest, Sha256};
    format!("cmd-{:x}", Sha256::digest(command_id.as_bytes()))[..36].to_string()
}

/// Ids name files, so only a plain token is accepted.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn enqueue(dir: &Path, item: &OwnerInputItem) -> io::Result<PathBuf> {
    if !valid_id(&item.id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("owner input id {:?} is not a plain token", item.id),
        ));
    }
    let pending = dir.join(PENDING_DIR);
    create_private_dir(&pending)?;
    create_private_dir(&dir.join(CLAIMED_DIR))?;
    let path = pending.join(item_file_name(&item.id));
    write_atomic(&path, &serde_json::to_vec(item)?)?;
    Ok(path)
}

fn find_item(dir: &Path, sub: &str, id: &str) -> Option<PathBuf> {
    fs::read_dir(dir.join(sub))
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .and_then(item_file_id)
                == Some(id)
        })
}

/// The id in `<20-digit seq>-<id>.json`, exactly.
fn item_file_id(name: &str) -> Option<&str> {
    let rest = name.strip_suffix(".json")?;
    let (seq, id) = rest.split_once('-')?;
    (seq.len() == 20 && seq.bytes().all(|byte| byte.is_ascii_digit())).then_some(id)
}

/// The mod takes an input before submitting it. Exactly one claim of a pending
/// input succeeds, and an input the engine withdrew can no longer be claimed,
/// so an input is never submitted after the engine gave up on it.
pub fn claim(dir: &Path, id: &str) -> io::Result<bool> {
    let Some(pending) = find_item(dir, PENDING_DIR, id) else {
        return Ok(false);
    };
    let Some(name) = pending.file_name() else {
        return Ok(false);
    };
    let claimed = dir.join(CLAIMED_DIR).join(name);
    match fs::rename(&pending, &claimed) {
        Ok(()) => {
            append_ledger(dir, id, "claimed", None, None)?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Take back an input the mod has not claimed; false once it was claimed. The
/// ledger records it, so a replay of the same command id is not offered again.
pub fn withdraw(dir: &Path, id: &str, pending: &Path) -> io::Result<bool> {
    match fs::remove_file(pending) {
        Ok(()) => {
            append_ledger(dir, id, "withdrawn", None, None)?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Record a step. A terminal state retires the claimed file.
pub fn append_ledger(
    dir: &Path,
    id: &str,
    state: &str,
    detail: Option<&str>,
    turn_id: Option<&str>,
) -> io::Result<()> {
    let entry = LedgerEntry {
        id: id.to_string(),
        state: state.to_string(),
        at: chrono::Utc::now().to_rfc3339(),
        detail: detail.map(str::to_owned),
        turn_id: turn_id.map(str::to_owned),
    };
    let mut line = serde_json::to_vec(&entry)?;
    line.push(b'\n');
    // One write of a short line under O_APPEND lands whole.
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(LEDGER_FILE))?
        .write_all(&line)?;
    if TERMINAL_STATES.contains(&state) {
        if let Some(claimed) = find_item(dir, CLAIMED_DIR, id) {
            let _ = fs::remove_file(claimed);
        }
    }
    Ok(())
}

pub fn ledger(dir: &Path) -> Vec<LedgerEntry> {
    let Ok(file) = File::open(dir.join(LEDGER_FILE)) else {
        return Vec::new();
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str(&line).ok())
        .collect()
}

fn states_for(dir: &Path, id: &str) -> Vec<LedgerEntry> {
    ledger(dir)
        .into_iter()
        .filter(|entry| entry.id == id)
        .collect()
}

// --- The watcher the mod runs -----------------------------------------------

/// One line the watcher writes for the mod.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchLine {
    pub id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<QuestionAnswer>,
    /// `pending`: claim and submit it. `claimed`: an earlier copy of the mod
    /// took it; do not submit it again, only record when its turn starts.
    pub state: String,
}

/// Stream this session's owner inputs to `out` until `out` closes or `keep`
/// says stop. Holds the lock for its whole life: one watcher per session, and a
/// free lock tells the engine no mod is attached.
#[cfg(unix)]
pub fn watch(
    dir: &Path,
    instance: &str,
    out: &mut impl Write,
    keep: impl Fn() -> bool,
) -> io::Result<()> {
    use std::collections::HashSet;
    use std::os::fd::AsRawFd;

    create_private_dir(&dir.join(PENDING_DIR))?;
    create_private_dir(&dir.join(CLAIMED_DIR))?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE))?;
    // A reloaded mod starts a new watcher while the old one may still be
    // exiting: wait for it rather than run two.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }
    claim_watcher_instance(dir, instance)?;

    let mut offered = HashSet::new();
    // Inputs an earlier copy of the mod claimed and has not finished: this copy
    // only watches for their turn.
    let finished: HashSet<String> = ledger(dir)
        .into_iter()
        .filter(|entry| TERMINAL_STATES.contains(&entry.state.as_str()))
        .map(|entry| entry.id)
        .collect();
    for item in items_in(dir, CLAIMED_DIR) {
        // A claimed answer is re-offered so the copy that holds the question
        // now can say it never answered it; otherwise its sender would wait
        // for an outcome nobody will report.
        if (item.kind == "send" || item.kind == "answer") && !finished.contains(&item.id) {
            emit(out, &item, "claimed")?;
        }
        offered.insert(item.id);
    }
    // Say hello so the mod knows the stream is up even with nothing queued.
    writeln!(out, "{}", json!({"kind": "ready"}))?;
    out.flush()?;
    while keep() {
        for item in items_in(dir, PENDING_DIR) {
            if offered.insert(item.id.clone()) {
                emit(out, &item, "pending")?;
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    drop(lock);
    Ok(())
}

fn emit(out: &mut impl Write, item: &OwnerInputItem, state: &str) -> io::Result<()> {
    let line = WatchLine {
        id: item.id.clone(),
        kind: item.kind.clone(),
        text: item.text.clone(),
        answer: item.answer.clone(),
        state: state.to_string(),
    };
    writeln!(out, "{}", serde_json::to_string(&line)?)?;
    out.flush()
}

fn items_in(dir: &Path, sub: &str) -> Vec<OwnerInputItem> {
    let Ok(entries) = fs::read_dir(dir.join(sub)) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|path| serde_json::from_slice(&fs::read(path).ok()?).ok())
        .collect()
}

// --- What the engine's control asks for -------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub enum DeliveryError {
    /// Nothing took the input, and it was withdrawn: it will never be
    /// submitted, so another path may carry it.
    NotPickedUp(&'static str),
    /// The mod reported a failure, with its reason.
    Failed(String),
    /// The mod claimed the input and never said what happened.
    Unknown(String),
    Io(String),
}

impl std::fmt::Display for DeliveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPickedUp(reason) => {
                write!(f, "the Longhouse mod did not take the input ({reason})")
            }
            Self::Failed(detail) => {
                write!(f, "the Longhouse mod could not deliver the input: {detail}")
            }
            Self::Unknown(detail) => write!(f, "{detail}"),
            Self::Io(detail) => write!(f, "owner input spool: {detail}"),
        }
    }
}

impl From<io::Error> for DeliveryError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct SendReceipt {
    /// The turn it opened had already started when the engine answered.
    pub delivered: bool,
    /// A slash command ran and started no model turn.
    pub command_ran: bool,
}

/// Hand an owner message to the mod and wait until Claude Code has queued it
/// as the user's prompt: at once when idle, after the running turn otherwise.
/// A slash command returns once Claude Code has taken it: when it finished,
/// opened its turn, or (a long one such as /compact) is still running after
/// the mod's refusal window, which the mod reports as `submitted`.
pub fn deliver_send(
    dir: &Path,
    id: &str,
    text: &str,
    budget: Duration,
) -> Result<SendReceipt, DeliveryError> {
    // Before the mod can see it, so its row is never looked for without it.
    create_private_dir(dir)?;
    record_send(dir, id, text)?;
    let pending = enqueue_once(
        dir,
        &OwnerInputItem {
            id: id.to_string(),
            kind: "send".to_string(),
            text: Some(text.to_string()),
            answer: None,
            enqueued_at: chrono::Utc::now().to_rfc3339(),
        },
    )?;
    let entries = await_states(
        dir,
        id,
        &pending,
        budget,
        &["submitted", "delivered", "command_ran", "failed"],
    )?;
    if let Some(failed) = entries.iter().find(|entry| entry.state == "failed") {
        return Err(DeliveryError::Failed(
            failed
                .detail
                .clone()
                .unwrap_or_else(|| "no reason given".to_string()),
        ));
    }
    Ok(SendReceipt {
        delivered: entries.iter().any(|entry| entry.state == "delivered"),
        command_ran: entries.iter().any(|entry| entry.state == "command_ran"),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum AbortReceipt {
    Aborted {
        turn_id: Option<String>,
    },
    /// The mod knew of no running turn.
    NoTurn,
}

/// Ask the mod to end the running turn with `$.turn.abort`.
pub fn deliver_abort(
    dir: &Path,
    id: &str,
    budget: Duration,
) -> Result<AbortReceipt, DeliveryError> {
    let pending = enqueue_once(
        dir,
        &OwnerInputItem {
            id: id.to_string(),
            kind: "abort".to_string(),
            text: None,
            answer: None,
            enqueued_at: chrono::Utc::now().to_rfc3339(),
        },
    )?;
    let entries = await_states(dir, id, &pending, budget, &["aborted", "no_turn", "failed"])?;
    if let Some(entry) = entries.iter().find(|entry| entry.state == "aborted") {
        return Ok(AbortReceipt::Aborted {
            turn_id: entry.turn_id.clone(),
        });
    }
    if entries.iter().any(|entry| entry.state == "no_turn") {
        return Ok(AbortReceipt::NoTurn);
    }
    let detail = entries
        .iter()
        .find(|entry| entry.state == "failed")
        .and_then(|entry| entry.detail.clone())
        .unwrap_or_else(|| "no reason given".to_string());
    Err(DeliveryError::Failed(detail))
}

// --- A question Claude is asking --------------------------------------------
//
// While Claude's AskUserQuestion dialog is open the mod races it against an
// answer from Longhouse: the terminal and the app can both answer, and the
// first one wins. The mod records the open question here so the lifecycle hook
// can mark it answerable and the engine can route an answer, or an owner
// message sent meanwhile, to it. Claude asks one question at a time.

/// The question the mod has open, as the model asked it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenQuestion {
    pub tool_use_id: String,
    /// The copy of the mod that holds the dialog. Only that copy can answer
    /// it: a reloaded mod starts with no open dialogs.
    #[serde(default)]
    pub instance: String,
    /// AskUserQuestion's `questions` input.
    pub questions: serde_json::Value,
    pub opened_at: String,
}

/// How a question is answered: `answers` maps each question's text to the
/// chosen label (labels comma-joined for multi-select), `response` is free
/// text in place of the structured answers, and `declined` turns the question
/// down.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    pub tool_use_id: String,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub answers: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub declined: bool,
}

pub fn open_question(dir: &Path, question: &OpenQuestion) -> io::Result<()> {
    if !valid_id(&question.tool_use_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "tool_use_id {:?} is not a plain token",
                question.tool_use_id
            ),
        ));
    }
    create_private_dir(dir)?;
    write_atomic(&dir.join(QUESTION_FILE), &serde_json::to_vec(question)?)
}

/// Close the record only if it is still this question's.
pub fn close_question(dir: &Path, tool_use_id: &str) -> io::Result<()> {
    let path = dir.join(QUESTION_FILE);
    match read_question_file(&path) {
        Some(open) if open.tool_use_id == tool_use_id => match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        },
        _ => Ok(()),
    }
}

/// The question the session's current mod copy has open. A record another
/// copy left behind (the mod reloaded, or Claude restarted) is not open:
/// nothing could answer it. The current copy is the one whose watcher started
/// last; a watcher restarting inside the same copy keeps its questions.
pub fn open_question_record(dir: &Path) -> Option<OpenQuestion> {
    let open = read_question_file(&dir.join(QUESTION_FILE))?;
    let current = current_instance(dir)?;
    (!open.instance.is_empty() && open.instance == current).then_some(open)
}

fn current_instance(dir: &Path) -> Option<String> {
    let watcher: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join(WATCHER_FILE)).ok()?).ok()?;
    watcher
        .get("instance")
        .and_then(serde_json::Value::as_str)
        .filter(|instance| !instance.is_empty())
        .map(str::to_owned)
}

/// Record which mod copy owns the watcher, and drop a question another copy
/// left open: that copy is gone and its dialog with it.
fn claim_watcher_instance(dir: &Path, instance: &str) -> io::Result<()> {
    if instance.is_empty() {
        return Ok(());
    }
    write_atomic(
        &dir.join(WATCHER_FILE),
        &serde_json::to_vec(&json!({"instance": instance}))?,
    )?;
    if let Some(open) = read_question_file(&dir.join(QUESTION_FILE)) {
        if open.instance != instance {
            match fs::remove_file(dir.join(QUESTION_FILE)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
    }
    Ok(())
}

fn read_question_file(path: &Path) -> Option<OpenQuestion> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Hand an answer to the mod and wait until it answered the open question.
pub fn deliver_answer(
    dir: &Path,
    id: &str,
    answer: &QuestionAnswer,
    budget: Duration,
) -> Result<(), DeliveryError> {
    let pending = enqueue_once(
        dir,
        &OwnerInputItem {
            id: id.to_string(),
            kind: "answer".to_string(),
            text: None,
            answer: Some(answer.clone()),
            enqueued_at: chrono::Utc::now().to_rfc3339(),
        },
    )?;
    let entries = await_states(dir, id, &pending, budget, &["answered", "failed"])?;
    if entries.iter().any(|entry| entry.state == "answered") {
        return Ok(());
    }
    let detail = entries
        .iter()
        .find(|entry| entry.state == "failed")
        .and_then(|entry| entry.detail.clone())
        .unwrap_or_else(|| "no reason given".to_string());
    Err(DeliveryError::Failed(detail))
}

/// Enqueue an input once per id. The id is the Runtime Host's command id, so a
/// replayed command finds its earlier input (pending, claimed or recorded in
/// the ledger) and waits on that instead of offering the message again.
fn enqueue_once(dir: &Path, item: &OwnerInputItem) -> Result<PathBuf, DeliveryError> {
    if let Some(pending) = find_item(dir, PENDING_DIR, &item.id) {
        return Ok(pending);
    }
    let earlier = states_for(dir, &item.id);
    if earlier.iter().any(|entry| entry.state == "withdrawn") {
        return Err(DeliveryError::NotPickedUp("withdrawn_earlier"));
    }
    if !earlier.is_empty() || find_item(dir, CLAIMED_DIR, &item.id).is_some() {
        // Taken already: the path no longer exists, which await_states reads as claimed.
        return Ok(dir
            .join(PENDING_DIR)
            .join(format!("replayed-{}.json", item.id)));
    }
    Ok(enqueue(dir, item)?)
}

/// Wait for one of `wanted` in the ledger. Until the mod takes the input it
/// can be withdrawn, and is: when the watcher detaches or `budget` runs out.
/// Once taken (its pending file is gone, or the ledger says claimed) it is the
/// mod's, and the engine waits [`CLAIMED_GRACE`] more before calling the
/// outcome unknown. Nothing waits past `budget` plus that grace.
fn await_states(
    dir: &Path,
    id: &str,
    pending: &Path,
    budget: Duration,
    wanted: &[&str],
) -> Result<Vec<LedgerEntry>, DeliveryError> {
    let started = Instant::now();
    let hard_deadline = started + budget + CLAIMED_GRACE;
    let mut taken_deadline: Option<Instant> = None;
    let unknown = || {
        DeliveryError::Unknown(format!(
            "the Longhouse mod took owner input {id} and did not report the outcome; it may still reach Claude"
        ))
    };
    loop {
        let entries = states_for(dir, id);
        if entries
            .iter()
            .any(|entry| wanted.contains(&entry.state.as_str()))
        {
            return Ok(entries);
        }
        if Instant::now() >= hard_deadline {
            return Err(if withdraw(dir, id, pending)? {
                DeliveryError::NotPickedUp("mod_did_not_take_it")
            } else {
                unknown()
            });
        }
        let taken = entries.iter().any(|entry| entry.state == "claimed") || !pending.exists();
        if taken {
            let deadline = *taken_deadline.get_or_insert_with(|| Instant::now() + CLAIMED_GRACE);
            if Instant::now() >= deadline {
                return Err(unknown());
            }
        } else if !watcher_attached(dir) {
            if withdraw(dir, id, pending)? {
                return Err(DeliveryError::NotPickedUp("mod_not_attached"));
            }
        } else if started.elapsed() >= budget && withdraw(dir, id, pending)? {
            return Err(DeliveryError::NotPickedUp("mod_did_not_take_it"));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// `~/.claude` may be readable by other local users; what the owner typed is not for them.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&temporary, bytes)?;
    fs::rename(&temporary, path)
}

// --- Which transcript row each send became ------------------------------------
//
// Longhouse links a send to the transcript event it became by that event's id,
// never by matching text and time (a repeated message has two identical
// candidates). Claude Code gives the row its `uuid` inside `$.prompt.submit`
// and hands the mod back only `{ text }` (2.1.332), so the engine reads the row
// from the transcript instead: the mod is the only writer of user rows whose
// origin is `{kind: "plugin", name: "longhouse", asUser: true}`, and Claude Code
// runs the prompts it queued in the order they were submitted. So the delivered
// sends, in the order the mod submitted them, are those rows in transcript
// order, each with the text its send carried. Claude's parser makes a user
// row's event id its `uuid`, so the uuid is the durable event the send became.

const TRANSCRIPT_FILE: &str = "transcript.json";
const SENDS_FILE: &str = "sends.jsonl";
const ECHOES_FILE: &str = "echoes.jsonl";
/// The most of a transcript one match reads, from its end.
const ECHO_SCAN_BYTES: u64 = 8 * 1024 * 1024;
/// Claude Code writes a send's row after the mod reported it submitted; both
/// clocks are this machine's, so this only absorbs timestamp rounding.
const ECHO_CLOCK_SKEW_MS: i64 = 2_000;
/// Ledger states after which a send opens no turn and writes no row.
const NO_ROW_STATES: &[&str] = &["failed", "aborted", "no_turn", "withdrawn"];

#[derive(Serialize, Deserialize)]
struct TranscriptRecord {
    path: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct SendDigest {
    id: String,
    text_sha256: String,
}

/// One delivered send and the transcript row Claude Code wrote for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Echo {
    pub id: String,
    /// The row's `uuid`: the event id Longhouse's Claude parser gives it.
    pub event_id: String,
    pub transcript: PathBuf,
    /// Where the row ends: the next match reads on from here.
    pub offset: u64,
}

/// Remember the session's transcript, which Claude's hooks name, so a send can
/// find its row. Only a session launched with the mod has a spool to write to.
pub fn record_transcript(dir: &Path, transcript: &Path) -> io::Result<()> {
    if !dir.is_dir() || current_transcript(dir).as_deref() == Some(transcript) {
        return Ok(());
    }
    write_atomic(
        &dir.join(TRANSCRIPT_FILE),
        &serde_json::to_vec(&TranscriptRecord {
            path: transcript.to_path_buf(),
        })?,
    )
}

fn current_transcript(dir: &Path) -> Option<PathBuf> {
    let record: TranscriptRecord =
        serde_json::from_slice(&fs::read(dir.join(TRANSCRIPT_FILE)).ok()?).ok()?;
    Some(record.path)
}

/// What a send's row must say, whitespace aside.
fn text_digest(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{:x}", Sha256::digest(normalized.as_bytes()))
}

/// Note what send `id` says, so its row can be told from another send's.
fn record_send(dir: &Path, id: &str, text: &str) -> io::Result<()> {
    append_jsonl(
        &dir.join(SENDS_FILE),
        &[SendDigest {
            id: id.to_string(),
            text_sha256: text_digest(text),
        }],
    )
}

fn append_jsonl<T: Serialize>(path: &Path, items: &[T]) -> io::Result<()> {
    let mut bytes = Vec::new();
    for item in items {
        serde_json::to_writer(&mut bytes, item)?;
        bytes.push(b'\n');
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(&bytes)
}

fn read_jsonl<T: serde::de::DeserializeOwned>(path: &Path) -> Vec<T> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str(&line).ok())
        .collect()
}

/// The event id of the row send `id` became, once Claude Code has written it.
pub fn echo_for(dir: &Path, id: &str) -> Option<String> {
    match_echoes(dir)
        .into_iter()
        .find(|echo| echo.id == id)
        .map(|echo| echo.event_id)
}

/// Match every delivered send not matched yet to its row, record the new
/// matches, and return them all. A send whose row is not written yet stays
/// unmatched; one that a later match passed over never had a row.
pub fn match_echoes(dir: &Path) -> Vec<Echo> {
    use std::collections::{HashMap, HashSet};

    let mut echoes: Vec<Echo> = read_jsonl(&dir.join(ECHOES_FILE));
    let Some(transcript) = current_transcript(dir) else {
        return echoes;
    };
    let mut digests: HashMap<String, String> = HashMap::new();
    for send in read_jsonl::<SendDigest>(&dir.join(SENDS_FILE)) {
        digests.entry(send.id).or_insert(send.text_sha256);
    }
    let mut submitted: Vec<(String, Option<chrono::DateTime<chrono::Utc>>)> = Vec::new();
    let mut seen = HashSet::new();
    let mut delivered = HashSet::new();
    let mut no_row = HashSet::new();
    for entry in ledger(dir) {
        match entry.state.as_str() {
            "submitted" => {
                if seen.insert(entry.id.clone()) {
                    let at = chrono::DateTime::parse_from_rfc3339(&entry.at)
                        .ok()
                        .map(|at| at.with_timezone(&chrono::Utc));
                    submitted.push((entry.id, at));
                }
            }
            "delivered" => {
                delivered.insert(entry.id);
            }
            state if NO_ROW_STATES.contains(&state) => {
                no_row.insert(entry.id);
            }
            _ => {}
        }
    }
    let matched_ids: HashSet<&str> = echoes.iter().map(|echo| echo.id.as_str()).collect();
    let matched_rows: HashSet<&str> = echoes.iter().map(|echo| echo.event_id.as_str()).collect();
    // Only sends after the last match: Claude Code runs prompts in order, so
    // an earlier send with no row by then never wrote one.
    let last = echoes.last();
    let first = last
        .and_then(|echo| submitted.iter().position(|(id, _)| *id == echo.id))
        .map_or(0, |position| position + 1);
    let wanted: Vec<_> = submitted[first.min(submitted.len())..]
        .iter()
        .filter(|(id, _)| {
            delivered.contains(id) && !no_row.contains(id) && !matched_ids.contains(id.as_str())
        })
        .filter_map(|(id, at)| Some((id.clone(), *at, digests.get(id)?.clone())))
        .collect();
    if wanted.is_empty() {
        return echoes;
    }
    let start = match last {
        Some(echo) if echo.transcript == transcript => echo.offset,
        _ => 0,
    };
    let rows: Vec<ModRow> = mod_rows(&transcript, start)
        .into_iter()
        .filter(|row| !matched_rows.contains(row.uuid.as_str()))
        .collect();
    let mut next = 0;
    let mut found = Vec::new();
    for (id, at, digest) in wanted {
        let earliest = at.map(|at| at - chrono::Duration::milliseconds(ECHO_CLOCK_SKEW_MS));
        let Some(skip) = rows[next..].iter().position(|row| {
            row.digest == digest
                && match (row.at, earliest) {
                    (Some(row_at), Some(earliest)) => row_at >= earliest,
                    _ => true,
                }
        }) else {
            continue;
        };
        let row = &rows[next + skip];
        found.push(Echo {
            id,
            event_id: row.uuid.clone(),
            transcript: transcript.clone(),
            offset: row.end,
        });
        next += skip + 1;
    }
    if !found.is_empty() && append_jsonl(&dir.join(ECHOES_FILE), &found).is_ok() {
        echoes.extend(found);
    }
    echoes
}

struct ModRow {
    uuid: String,
    digest: String,
    at: Option<chrono::DateTime<chrono::Utc>>,
    end: u64,
}

/// The user rows the Longhouse mod submitted, in transcript order, from `start`
/// (or the last [`ECHO_SCAN_BYTES`]). Only whole lines count: Claude Code may
/// be writing the next one.
fn mod_rows(transcript: &Path, start: u64) -> Vec<ModRow> {
    use std::io::{Read, Seek, SeekFrom};

    let Ok(mut file) = File::open(transcript) else {
        return Vec::new();
    };
    let Ok(len) = file.metadata().map(|meta| meta.len()) else {
        return Vec::new();
    };
    let mut at = start.max(len.saturating_sub(ECHO_SCAN_BYTES));
    if at > len || file.seek(SeekFrom::Start(at)).is_err() {
        return Vec::new();
    }
    let mut reader = BufReader::new(file.take(len - at));
    let mut line = Vec::new();
    if at > start {
        // Started inside a line: skip to the next whole one.
        match reader.read_until(b'\n', &mut line) {
            Ok(read) => at += read as u64,
            Err(_) => return Vec::new(),
        }
    }
    let marker = format!("\"{MOD_NAME}\"");
    let mut rows = Vec::new();
    loop {
        line.clear();
        let Ok(read) = reader.read_until(b'\n', &mut line) else {
            break;
        };
        if read == 0 || line.last() != Some(&b'\n') {
            break;
        }
        at += read as u64;
        if !line
            .windows(marker.len())
            .any(|window| window == marker.as_bytes())
        {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&line) else {
            continue;
        };
        if let Some(row) = mod_row(&value, at) {
            rows.push(row);
        }
    }
    rows
}

fn mod_row(value: &serde_json::Value, end: u64) -> Option<ModRow> {
    let origin = value.get("origin")?;
    if value.get("type")?.as_str()? != "user"
        || origin.get("kind")?.as_str()? != "plugin"
        || origin.get("name")?.as_str()? != MOD_NAME
        || !origin.get("asUser")?.as_bool()?
    {
        return None;
    }
    let text = match value.pointer("/message/content")? {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    Some(ModRow {
        uuid: value.get("uuid")?.as_str()?.to_string(),
        digest: text_digest(&text),
        at: value
            .get("timestamp")
            .and_then(serde_json::Value::as_str)
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.with_timezone(&chrono::Utc)),
        end,
    })
}

/// Wait briefly for send `id` to open its turn and for its row to be written,
/// and return the row's event id. A send queued behind a running turn has no
/// row yet: `None`, and Longhouse links it by text and time instead.
pub fn await_echo(dir: &Path, id: &str, turn_wait: Duration, row_wait: Duration) -> Option<String> {
    // No hook has named the transcript (a launch that predates this): there
    // is nowhere to look.
    current_transcript(dir)?;
    let started = Instant::now();
    let mut delivered_at: Option<Instant> = None;
    loop {
        let states = states_for(dir, id);
        if states
            .iter()
            .any(|entry| NO_ROW_STATES.contains(&entry.state.as_str()))
        {
            return None;
        }
        if delivered_at.is_none() && states.iter().any(|entry| entry.state == "delivered") {
            delivered_at = Some(Instant::now());
        }
        match delivered_at {
            Some(at) => {
                if let Some(event_id) = echo_for(dir, id) {
                    return Some(event_id);
                }
                if at.elapsed() >= row_wait {
                    return None;
                }
            }
            None if started.elapsed() >= turn_wait => return None,
            None => {}
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Where send `id` stands on its way to a transcript row, read once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EchoProgress {
    /// Its row is written: the row's event id.
    Row(String),
    /// It will never have one: Claude Code dropped or refused it, or no hook
    /// has named a transcript to find it in.
    NoRow,
    /// Its turn has not opened, or its row is not written yet.
    Waiting,
}

/// [`await_echo`]'s check, once. A send queued behind a running turn opens
/// its turn when that turn ends, which can be long after its send returned;
/// the Machine Agent reads this until the row is there and reports it then.
pub fn echo_progress(dir: &Path, id: &str) -> EchoProgress {
    if current_transcript(dir).is_none() {
        return EchoProgress::NoRow;
    }
    let states = states_for(dir, id);
    if states.is_empty()
        || states
            .iter()
            .any(|entry| NO_ROW_STATES.contains(&entry.state.as_str()))
    {
        return EchoProgress::NoRow;
    }
    if !states.iter().any(|entry| entry.state == "delivered") {
        return EchoProgress::Waiting;
    }
    match echo_for(dir, id) {
        Some(event_id) => EchoProgress::Row(event_id),
        None => EchoProgress::Waiting,
    }
}

/// A stand-in for the mod in tests: runs the real watcher and answers every
/// pending input it streams with `outcome` (`submitted` for a send,
/// `aborted`/`no_turn` for an abort), until the returned guard drops.
/// The mod copy a [`spawn_fake_mod`] watcher stands for.
#[cfg(all(test, unix))]
pub(crate) const FAKE_MOD_INSTANCE: &str = "fake-mod";

#[cfg(all(test, unix))]
pub(crate) fn spawn_fake_mod(dir: PathBuf, outcome: &'static str) -> FakeMod {
    spawn_fake_mod_answering(dir, outcome, outcome)
}

/// A [`spawn_fake_mod`] that reports `answer_outcome` for question answers and
/// `outcome` for everything else.
#[cfg(all(test, unix))]
pub(crate) fn spawn_fake_mod_answering(
    dir: PathBuf,
    outcome: &'static str,
    answer_outcome: &'static str,
) -> FakeMod {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct Lines(std::sync::mpsc::Sender<String>, Vec<u8>);
    impl Write for Lines {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.1.extend_from_slice(bytes);
            while let Some(end) = self.1.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.1.drain(..=end).collect();
                let _ = self
                    .0
                    .send(String::from_utf8_lossy(&line).trim().to_string());
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let running = Arc::new(AtomicBool::new(true));
    let (lines_tx, lines_rx) = std::sync::mpsc::channel::<String>();
    let watch_running = Arc::clone(&running);
    let watch_dir = dir.clone();
    let watcher = std::thread::spawn(move || {
        let mut out = Lines(lines_tx, Vec::new());
        let _ = watch(&watch_dir, FAKE_MOD_INSTANCE, &mut out, || {
            watch_running.load(Ordering::SeqCst)
        });
    });
    let answer_running = Arc::clone(&running);
    let answerer = std::thread::spawn(move || {
        while answer_running.load(Ordering::SeqCst) {
            let Ok(line) = lines_rx.recv_timeout(Duration::from_millis(20)) else {
                continue;
            };
            let Ok(input) = serde_json::from_str::<WatchLine>(&line) else {
                continue;
            };
            if input.state == "pending" && claim(&dir, &input.id).unwrap_or(false) {
                let outcome = if input.kind == "answer" {
                    answer_outcome
                } else {
                    outcome
                };
                let turn = (outcome == "aborted").then_some("turn-1");
                // `submitted+delivered`: each step in order, as the mod
                // reports a message that opened its turn at once.
                for step in outcome.split('+') {
                    let _ = append_ledger(&dir, &input.id, step, None, turn);
                }
            }
        }
    });
    FakeMod {
        running,
        threads: vec![watcher, answerer],
    }
}

#[cfg(all(test, unix))]
pub(crate) struct FakeMod {
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

#[cfg(all(test, unix))]
impl FakeMod {
    /// Wait until the watcher holds its lock and has claimed the session for
    /// its mod copy. `watch` takes the lock first and writes the instance
    /// record just after, so the lock alone leaves a window in which no copy
    /// is current yet.
    pub(crate) fn attached(self, dir: &Path) -> Self {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(watcher_attached(dir)
            && current_instance(dir).as_deref() == Some(FAKE_MOD_INSTANCE))
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        self
    }
}

#[cfg(all(test, unix))]
impl Drop for FakeMod {
    fn drop(&mut self) {
        self.running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    fn hold_watch_lock(dir: &Path) -> File {
        fs::create_dir_all(dir).unwrap();
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(LOCK_FILE))
            .unwrap();
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
        file
    }

    #[test]
    fn version_parse_reads_claude_code_output() {
        assert_eq!(
            parse_claude_code_version("2.1.296 (Claude Code)\n"),
            Some((2, 1, 296))
        );
        assert_eq!(
            parse_claude_code_version("2.1.287-beta.1"),
            Some((2, 1, 287))
        );
        assert_eq!(parse_claude_code_version("Claude Code"), None);
        assert_eq!(parse_claude_code_version(""), None);
    }

    #[test]
    fn route_uses_the_mod_only_when_claude_code_can_submit_as_the_user() {
        let current = decide_route(Some("2.1.296 (Claude Code)"), None);
        assert!(current.uses_mod());
        assert_eq!(current.reason, None);
        assert_eq!(current.claude_code_version.as_deref(), Some("2.1.296"));

        let first = decide_route(Some("2.1.287 (Claude Code)"), None);
        assert!(first.uses_mod());

        let old = decide_route(Some("2.1.286 (Claude Code)"), None);
        assert_eq!(old.path, PATH_CHANNEL);
        assert_eq!(old.reason.as_deref(), Some("claude_code_predates_mods"));

        let unknown = decide_route(None, None);
        assert_eq!(unknown.path, PATH_CHANNEL);
        assert_eq!(
            unknown.reason.as_deref(),
            Some("claude_code_version_unknown")
        );

        let blocked = decide_route(Some("2.1.296 (Claude Code)"), Some("disableSideloadFlags"));
        assert_eq!(blocked.path, PATH_CHANNEL);
        assert_eq!(
            blocked.reason.as_deref(),
            Some("mods_disabled_by_settings:disableSideloadFlags")
        );
    }

    #[test]
    fn settings_that_turn_mods_off_are_named() {
        let root = tempfile::tempdir().unwrap();
        let managed = root.path().join("managed-settings.json");
        let user = root.path().join("settings.json");

        assert_eq!(
            mod_blocking_setting(std::slice::from_ref(&managed), Some(&user)),
            None
        );

        fs::write(
            &managed,
            r#"{"permissions": {}, "disableSideloadFlags": false}"#,
        )
        .unwrap();
        assert_eq!(
            mod_blocking_setting(std::slice::from_ref(&managed), Some(&user)),
            None
        );

        fs::write(
            &managed,
            r#"{"pluginConfigs": {"sec-default@builtin": {"options": {"allowManagedModsOnly": true}}}}"#,
        )
        .unwrap();
        assert_eq!(
            mod_blocking_setting(std::slice::from_ref(&managed), Some(&user)).as_deref(),
            Some("allowManagedModsOnly")
        );

        fs::write(&managed, "{}").unwrap();
        fs::write(&user, r#"{"disableAllHooks": true}"#).unwrap();
        assert_eq!(
            mod_blocking_setting(&[managed], Some(&user)).as_deref(),
            Some("disableAllHooks")
        );
    }

    #[test]
    fn watcher_attachment_is_the_lock() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        assert!(!watcher_attached(&dir));
        let lock = hold_watch_lock(&dir);
        assert!(watcher_attached(&dir));
        drop(lock);
        // A process another test forks inherits the locked descriptor until it
        // execs, so allow the lock a moment to come free.
        assert!(detaches(&dir));
    }

    fn detaches(dir: &Path) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while watcher_attached(dir) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        !watcher_attached(dir)
    }

    #[test]
    fn one_claim_wins_and_a_withdrawn_input_cannot_be_claimed() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        let item = OwnerInputItem {
            id: "cmd-1".into(),
            kind: "send".into(),
            text: Some("hello".into()),
            answer: None,
            enqueued_at: "t".into(),
        };
        enqueue(&dir, &item).unwrap();
        assert!(claim(&dir, "cmd-1").unwrap());
        assert!(!claim(&dir, "cmd-1").unwrap());
        assert_eq!(states_for(&dir, "cmd-1")[0].state, "claimed");

        let second = enqueue(
            &dir,
            &OwnerInputItem {
                id: "cmd-2".into(),
                ..item
            },
        )
        .unwrap();
        assert!(withdraw(&dir, "cmd-2", &second).unwrap());
        assert!(!claim(&dir, "cmd-2").unwrap());
        assert!(!withdraw(&dir, "cmd-2", &second).unwrap());
    }

    #[test]
    fn a_command_id_maps_to_one_stable_input_id() {
        let command = "managed-control:3f0e:session.send_text:req-1";
        let id = input_id_for_command(command);
        assert!(valid_id(&id));
        assert_eq!(id, input_id_for_command(command));
        assert_ne!(
            id,
            input_id_for_command("managed-control:3f0e:session.send_text:req-2")
        );
        assert_eq!(input_id_for_command("cmd-plain_1"), "cmd-plain_1");
    }

    /// An id that ends another id's name is a different input.
    #[test]
    fn inputs_are_found_by_their_exact_id() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        enqueue(
            &dir,
            &OwnerInputItem {
                id: "a-x".into(),
                kind: "send".into(),
                text: Some("one".into()),
                answer: None,
                enqueued_at: "t".into(),
            },
        )
        .unwrap();
        assert!(!claim(&dir, "x").unwrap());
        assert!(claim(&dir, "a-x").unwrap());
    }

    #[test]
    fn ids_that_could_name_another_path_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        for id in ["", "../escape", "a/b", "with space"] {
            let item = OwnerInputItem {
                id: id.into(),
                kind: "send".into(),
                text: Some("x".into()),
                answer: None,
                enqueued_at: "t".into(),
            };
            assert!(enqueue(&dir, &item).is_err(), "{id:?} was accepted");
        }
    }

    #[test]
    fn a_terminal_state_retires_the_claimed_input() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        enqueue(
            &dir,
            &OwnerInputItem {
                id: "cmd-1".into(),
                kind: "send".into(),
                text: Some("hello".into()),
                answer: None,
                enqueued_at: "t".into(),
            },
        )
        .unwrap();
        claim(&dir, "cmd-1").unwrap();
        append_ledger(&dir, "cmd-1", "submitted", None, None).unwrap();
        assert!(find_item(&dir, CLAIMED_DIR, "cmd-1").is_some());
        append_ledger(&dir, "cmd-1", "delivered", None, Some("turn-9")).unwrap();
        assert!(find_item(&dir, CLAIMED_DIR, "cmd-1").is_none());
        let states: Vec<String> = states_for(&dir, "cmd-1")
            .into_iter()
            .map(|e| e.state)
            .collect();
        assert_eq!(states, ["claimed", "submitted", "delivered"]);
    }

    /// A fake mod: claims each pending input and reports `outcome` for it.
    fn fake_mod(dir: PathBuf, outcome: &'static str) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let lock = hold_watch_lock(&dir);
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                for item in items_in(&dir, PENDING_DIR) {
                    if claim(&dir, &item.id).unwrap() {
                        let (state, turn) = match outcome {
                            "aborted" => ("aborted", Some("turn-1")),
                            other => (other, None),
                        };
                        append_ledger(&dir, &item.id, state, Some("because"), turn).unwrap();
                        drop(lock);
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })
    }

    #[test]
    fn send_returns_once_the_mod_submitted_it() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        fs::create_dir_all(&dir).unwrap();
        let mod_thread = fake_mod(dir.clone(), "submitted");
        // Give the fake mod its lock before the send looks for it.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !watcher_attached(&dir) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let receipt = deliver_send(&dir, "cmd-1", "hello", Duration::from_secs(5)).unwrap();
        assert_eq!(
            receipt,
            SendReceipt {
                delivered: false,
                command_ran: false
            }
        );
        mod_thread.join().unwrap();
    }

    #[test]
    fn send_reports_the_mods_failure() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        fs::create_dir_all(&dir).unwrap();
        let mod_thread = fake_mod(dir.clone(), "failed");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !watcher_attached(&dir) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let error = deliver_send(&dir, "cmd-1", "hello", Duration::from_secs(5)).unwrap_err();
        assert_eq!(error, DeliveryError::Failed("because".into()));
        mod_thread.join().unwrap();
    }

    fn question(tool_use_id: &str) -> OpenQuestion {
        OpenQuestion {
            tool_use_id: tool_use_id.to_string(),
            instance: FAKE_MOD_INSTANCE.to_string(),
            questions: json!([{"question": "Which?", "options": []}]),
            opened_at: "2026-11-23T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn a_question_is_open_only_while_a_mod_can_answer_it() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        // No mod copy has started a watcher: nothing could answer it.
        open_question(&dir, &question("toolu_1")).unwrap();
        assert_eq!(open_question_record(&dir), None);
        let _mod = spawn_fake_mod(dir.clone(), "answered").attached(&dir);
        assert_eq!(open_question_record(&dir), Some(question("toolu_1")));
        // Its watcher restarting inside the same copy keeps the question.
        claim_watcher_instance(&dir, FAKE_MOD_INSTANCE).unwrap();
        assert!(open_question_record(&dir).is_some());
        // Another call's close leaves this question open; its own closes it.
        close_question(&dir, "toolu_other").unwrap();
        assert!(open_question_record(&dir).is_some());
        close_question(&dir, "toolu_1").unwrap();
        assert_eq!(open_question_record(&dir), None);
        assert!(open_question(&dir, &question("../escape")).is_err());
    }

    #[test]
    fn a_reloaded_mod_drops_the_question_its_previous_copy_held() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        fs::create_dir_all(&dir).unwrap();
        claim_watcher_instance(&dir, "copy-1").unwrap();
        let held = OpenQuestion {
            instance: "copy-1".to_string(),
            ..question("toolu_1")
        };
        open_question(&dir, &held).unwrap();
        assert_eq!(open_question_record(&dir), Some(held));
        // The mod reloads: the new copy's watcher starts. The old dialog went
        // with the old copy, so owner messages are messages again.
        claim_watcher_instance(&dir, "copy-2").unwrap();
        assert_eq!(open_question_record(&dir), None);
        assert!(!dir.join(QUESTION_FILE).exists());
    }

    #[test]
    fn an_answer_reaches_the_mod_with_the_question_it_answers() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        let _mod = spawn_fake_mod(dir.clone(), "answered").attached(&dir);
        let answer = QuestionAnswer {
            tool_use_id: "toolu_1".to_string(),
            answers: [("Which?".to_string(), "A, B".to_string())].into(),
            ..QuestionAnswer::default()
        };
        deliver_answer(&dir, "cmd-a", &answer, Duration::from_secs(5)).unwrap();
        let states: Vec<String> = states_for(&dir, "cmd-a")
            .into_iter()
            .map(|e| e.state)
            .collect();
        assert_eq!(states, ["claimed", "answered"]);
        // An answered input is finished, so its claimed file is gone.
        assert!(items_in(&dir, CLAIMED_DIR).is_empty());

        // The watcher hands the mod the answer with the question it answers.
        let mut out = Vec::new();
        let item = OwnerInputItem {
            id: "cmd-b".to_string(),
            kind: "answer".to_string(),
            text: None,
            answer: Some(answer.clone()),
            enqueued_at: "2026-11-23T00:00:00Z".to_string(),
        };
        emit(&mut out, &item, "pending").unwrap();
        let line: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            line,
            json!({
                "id": "cmd-b",
                "kind": "answer",
                "state": "pending",
                "answer": {"tool_use_id": "toolu_1", "answers": {"Which?": "A, B"}},
            })
        );
    }

    #[test]
    fn an_answer_the_mod_could_not_use_is_reported() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        let mod_thread = fake_mod(dir.clone(), "failed");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !watcher_attached(&dir) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let answer = QuestionAnswer {
            tool_use_id: "toolu_1".to_string(),
            response: Some("go".to_string()),
            ..QuestionAnswer::default()
        };
        let error = deliver_answer(&dir, "cmd-a", &answer, Duration::from_secs(5)).unwrap_err();
        assert_eq!(error, DeliveryError::Failed("because".into()));
        mod_thread.join().unwrap();
    }

    #[test]
    fn send_without_a_mod_is_withdrawn_and_never_offered() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        let error = deliver_send(&dir, "cmd-1", "hello", Duration::from_secs(5)).unwrap_err();
        assert_eq!(error, DeliveryError::NotPickedUp("mod_not_attached"));
        assert!(items_in(&dir, PENDING_DIR).is_empty());
    }

    #[test]
    fn send_to_a_mod_that_never_claims_is_withdrawn_after_the_budget() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        let _lock = hold_watch_lock(&dir);
        let error = deliver_send(&dir, "cmd-1", "hello", Duration::from_millis(200)).unwrap_err();
        assert_eq!(error, DeliveryError::NotPickedUp("mod_did_not_take_it"));
        assert!(!claim(&dir, "cmd-1").unwrap());
    }

    /// The id is the Runtime Host's command id: a replayed command must not
    /// offer the message to the mod a second time.
    #[test]
    fn a_replayed_command_waits_on_its_earlier_input_instead_of_enqueueing_again() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        let _lock = hold_watch_lock(&dir);
        let item = OwnerInputItem {
            id: "cmd-1".into(),
            kind: "send".into(),
            text: Some("hello".into()),
            answer: None,
            enqueued_at: "t".into(),
        };
        enqueue(&dir, &item).unwrap();
        claim(&dir, "cmd-1").unwrap();
        append_ledger(&dir, "cmd-1", "submitted", None, None).unwrap();

        let receipt = deliver_send(&dir, "cmd-1", "hello", Duration::from_secs(1)).unwrap();
        assert_eq!(
            receipt,
            SendReceipt {
                delivered: false,
                command_ran: false
            }
        );
        assert!(items_in(&dir, PENDING_DIR).is_empty());

        // Withdrawn once: the replay is not offered to the mod either.
        let pending = enqueue(
            &dir,
            &OwnerInputItem {
                id: "cmd-2".into(),
                ..item
            },
        )
        .unwrap();
        withdraw(&dir, "cmd-2", &pending).unwrap();
        assert_eq!(
            deliver_send(&dir, "cmd-2", "hello", Duration::from_secs(1)).unwrap_err(),
            DeliveryError::NotPickedUp("withdrawn_earlier")
        );
        assert!(items_in(&dir, PENDING_DIR).is_empty());
    }

    /// An input whose pending file vanished without a `claimed` record (a mod
    /// that died between the rename and the ledger write) ends as unknown, not
    /// a wait that never returns.
    #[test]
    fn a_taken_input_with_no_record_ends_as_unknown() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        let _lock = hold_watch_lock(&dir);
        let taker = {
            let dir = dir.clone();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline {
                    if let Some(pending) = find_item(&dir, PENDING_DIR, "cmd-1") {
                        fs::remove_file(pending).unwrap();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        };
        let started = Instant::now();
        let error = deliver_send(&dir, "cmd-1", "hello", Duration::from_millis(200)).unwrap_err();
        taker.join().unwrap();
        assert!(matches!(error, DeliveryError::Unknown(_)), "{error:?}");
        assert!(started.elapsed() < CLAIMED_GRACE + Duration::from_secs(2));
    }

    #[test]
    fn abort_reports_the_turn_it_ended_or_that_there_was_none() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        fs::create_dir_all(&dir).unwrap();
        for (outcome, expected) in [
            (
                "aborted",
                AbortReceipt::Aborted {
                    turn_id: Some("turn-1".into()),
                },
            ),
            ("no_turn", AbortReceipt::NoTurn),
        ] {
            let mod_thread = fake_mod(dir.clone(), outcome);
            let deadline = Instant::now() + Duration::from_secs(2);
            while !watcher_attached(&dir) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let id = format!("abort-{outcome}");
            assert_eq!(
                deliver_abort(&dir, &id, Duration::from_secs(5)).unwrap(),
                expected
            );
            mod_thread.join().unwrap();
        }
    }

    #[test]
    fn watch_offers_each_pending_input_once_and_never_resubmits_a_claimed_one() {
        let root = tempfile::tempdir().unwrap();
        let dir = spool_dir(root.path(), "s1");
        let base = OwnerInputItem {
            id: "old".into(),
            kind: "send".into(),
            text: Some("claimed earlier".into()),
            answer: None,
            enqueued_at: "t".into(),
        };
        enqueue(&dir, &base).unwrap();
        claim(&dir, "old").unwrap();
        enqueue(
            &dir,
            &OwnerInputItem {
                id: "new".into(),
                text: Some("fresh".into()),
                answer: None,
                ..base.clone()
            },
        )
        .unwrap();
        enqueue(
            &dir,
            &OwnerInputItem {
                id: "done".into(),
                text: Some("finished".into()),
                answer: None,
                ..base
            },
        )
        .unwrap();
        claim(&dir, "done").unwrap();
        append_ledger(&dir, "done", "delivered", None, None).unwrap();

        let passes = std::sync::atomic::AtomicUsize::new(0);
        let mut out = Vec::new();
        watch(&dir, "test-copy", &mut out, || {
            passes.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3
        })
        .unwrap();
        let lines: Vec<serde_json::Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            lines,
            vec![
                json!({"id": "old", "kind": "send", "text": "claimed earlier", "state": "claimed"}),
                json!({"kind": "ready"}),
                json!({"id": "new", "kind": "send", "text": "fresh", "state": "pending"}),
            ]
        );
        assert!(detaches(&dir));
    }

    // --- Which transcript row each send became ------------------------------

    /// A spool whose hooks named `transcript.jsonl` in it.
    fn echo_spool(root: &Path) -> (PathBuf, PathBuf) {
        let dir = spool_dir(root, "s1");
        fs::create_dir_all(&dir).unwrap();
        let transcript = root.join("transcript.jsonl");
        fs::write(&transcript, b"").unwrap();
        record_transcript(&dir, &transcript).unwrap();
        (dir, transcript)
    }

    /// What the mod and Claude Code record for one send, up to `last` state.
    fn sent(dir: &Path, id: &str, text: &str, steps: &[&str]) {
        record_send(dir, id, text).unwrap();
        for step in steps {
            append_ledger(dir, id, step, None, None).unwrap();
        }
    }

    fn row(transcript: &Path, uuid: &str, text: &str, origin: serde_json::Value, at: &str) {
        let line = json!({
            "type": "user",
            "uuid": uuid,
            "timestamp": at,
            "origin": origin,
            "message": {"role": "user", "content": text},
        });
        let mut file = OpenOptions::new().append(true).open(transcript).unwrap();
        writeln!(file, "{line}").unwrap();
    }

    fn by_mod() -> serde_json::Value {
        json!({"kind": "plugin", "name": MOD_NAME, "asUser": true})
    }

    fn soon() -> String {
        (chrono::Utc::now() + chrono::Duration::seconds(1)).to_rfc3339()
    }

    #[test]
    fn the_same_words_sent_twice_are_two_rows_each_its_own_send() {
        let root = tempfile::tempdir().unwrap();
        let (dir, transcript) = echo_spool(root.path());
        // History that is not either send's: an earlier launch's row, and the
        // person typing the same words in the terminal.
        row(
            &transcript,
            "row-old",
            "yes",
            by_mod(),
            "2026-01-01T00:00:00Z",
        );
        sent(&dir, "a", "yes", &["claimed", "submitted", "delivered"]);
        sent(&dir, "b", "yes", &["claimed", "submitted", "delivered"]);
        row(
            &transcript,
            "row-typed",
            "yes",
            json!({"kind": "human"}),
            &soon(),
        );
        row(&transcript, "row-a", "yes", by_mod(), &soon());
        row(&transcript, "row-b", "yes", by_mod(), &soon());

        assert_eq!(echo_for(&dir, "b").as_deref(), Some("row-b"));
        assert_eq!(echo_for(&dir, "a").as_deref(), Some("row-a"));
        // Recorded once: asking again matches nothing new.
        assert_eq!(match_echoes(&dir).len(), 2);
        assert_eq!(read_jsonl::<Echo>(&dir.join(ECHOES_FILE)).len(), 2);
    }

    #[test]
    fn a_send_claude_code_dropped_never_takes_the_next_ones_row() {
        let root = tempfile::tempdir().unwrap();
        let (dir, transcript) = echo_spool(root.path());
        sent(&dir, "dropped", "yes", &["claimed", "submitted", "failed"]);
        sent(&dir, "kept", "yes", &["claimed", "submitted", "delivered"]);
        row(&transcript, "row-kept", "yes", by_mod(), &soon());

        assert_eq!(echo_for(&dir, "dropped"), None);
        assert_eq!(echo_for(&dir, "kept").as_deref(), Some("row-kept"));
    }

    #[test]
    fn a_send_still_queued_or_not_written_yet_waits_for_its_row() {
        let root = tempfile::tempdir().unwrap();
        let (dir, transcript) = echo_spool(root.path());
        sent(&dir, "a", "first", &["claimed", "submitted", "delivered"]);
        // Queued behind the running turn: no turn, so no row to look for.
        sent(&dir, "b", "second", &["claimed", "submitted"]);
        assert_eq!(echo_for(&dir, "a"), None);

        row(&transcript, "row-a", "first", by_mod(), &soon());
        assert_eq!(echo_for(&dir, "a").as_deref(), Some("row-a"));
        assert_eq!(echo_for(&dir, "b"), None);

        append_ledger(&dir, "b", "delivered", None, None).unwrap();
        row(&transcript, "row-b", "second", by_mod(), &soon());
        assert_eq!(echo_for(&dir, "b").as_deref(), Some("row-b"));
        // The second match read on from where the first one ended.
        let echoes = read_jsonl::<Echo>(&dir.join(ECHOES_FILE));
        assert!(echoes[0].offset < echoes[1].offset);
    }

    #[test]
    fn a_row_with_other_words_is_never_a_sends_row() {
        let root = tempfile::tempdir().unwrap();
        let (dir, transcript) = echo_spool(root.path());
        sent(
            &dir,
            "a",
            "run the   tests",
            &["claimed", "submitted", "delivered"],
        );
        // Something else the mod put in front of the model (a command it ran).
        row(
            &transcript,
            "row-command",
            "expanded command",
            by_mod(),
            &soon(),
        );
        // Claude Code's own rows: not the mod's, or not as the user's words.
        row(
            &transcript,
            "row-plugin",
            "run the tests",
            json!({"kind": "plugin", "name": MOD_NAME}),
            &soon(),
        );
        row(&transcript, "row-a", "run the tests\n", by_mod(), &soon());

        assert_eq!(echo_for(&dir, "a").as_deref(), Some("row-a"));
    }

    #[test]
    fn after_clear_rows_are_read_from_the_new_transcript() {
        let root = tempfile::tempdir().unwrap();
        let (dir, transcript) = echo_spool(root.path());
        sent(&dir, "a", "hello", &["claimed", "submitted", "delivered"]);
        row(&transcript, "row-a", "hello", by_mod(), &soon());
        assert_eq!(echo_for(&dir, "a").as_deref(), Some("row-a"));

        let cleared = root.path().join("cleared.jsonl");
        fs::write(&cleared, b"").unwrap();
        record_transcript(&dir, &cleared).unwrap();
        sent(&dir, "b", "hello", &["claimed", "submitted", "delivered"]);
        row(&cleared, "row-b", "hello", by_mod(), &soon());
        assert_eq!(echo_for(&dir, "b").as_deref(), Some("row-b"));
    }

    #[test]
    fn a_half_written_row_is_not_read() {
        let root = tempfile::tempdir().unwrap();
        let (dir, transcript) = echo_spool(root.path());
        sent(&dir, "a", "hello", &["claimed", "submitted", "delivered"]);
        let line = json!({"type": "user", "uuid": "row-a", "origin": by_mod(),
                          "message": {"role": "user", "content": "hello"}})
        .to_string();
        fs::write(&transcript, &line.as_bytes()[..line.len() / 2]).unwrap();
        assert_eq!(echo_for(&dir, "a"), None);
        fs::write(&transcript, format!("{line}\n")).unwrap();
        assert_eq!(echo_for(&dir, "a").as_deref(), Some("row-a"));
    }

    #[test]
    fn await_echo_names_the_row_once_the_turn_opened_and_gives_up_otherwise() {
        let root = tempfile::tempdir().unwrap();
        // No hook named a transcript: nothing to wait for.
        let bare = spool_dir(root.path(), "s0");
        fs::create_dir_all(&bare).unwrap();
        sent(&bare, "a", "hello", &["claimed", "submitted", "delivered"]);
        let started = Instant::now();
        assert_eq!(
            await_echo(&bare, "a", Duration::from_secs(5), Duration::from_secs(5)),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(1));

        let (dir, transcript) = echo_spool(root.path());
        sent(&dir, "a", "hello", &["claimed", "submitted"]);
        let writer = {
            let (dir, transcript) = (dir.clone(), transcript.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                append_ledger(&dir, "a", "delivered", None, None).unwrap();
                std::thread::sleep(Duration::from_millis(100));
                row(&transcript, "row-a", "hello", by_mod(), &soon());
            })
        };
        assert_eq!(
            await_echo(&dir, "a", Duration::from_secs(5), Duration::from_secs(5)).as_deref(),
            Some("row-a")
        );
        writer.join().unwrap();

        // Queued behind a running turn: no turn within the wait.
        sent(&dir, "b", "later", &["claimed", "submitted"]);
        assert_eq!(
            await_echo(
                &dir,
                "b",
                Duration::from_millis(200),
                Duration::from_secs(5)
            ),
            None
        );
    }

    #[test]
    fn a_late_send_is_waiting_until_its_turn_opens_and_its_row_is_written() {
        let root = tempfile::tempdir().unwrap();
        let (dir, transcript) = echo_spool(root.path());
        // Never sent through the mod: nothing will ever name it.
        assert_eq!(echo_progress(&dir, "unknown"), EchoProgress::NoRow);

        sent(&dir, "late", "same words", &["claimed", "submitted"]);
        assert_eq!(echo_progress(&dir, "late"), EchoProgress::Waiting);
        // The running turn ended: its turn opens, its row follows.
        append_ledger(&dir, "late", "delivered", None, None).unwrap();
        assert_eq!(echo_progress(&dir, "late"), EchoProgress::Waiting);
        row(&transcript, "row-late", "same words", by_mod(), &soon());
        assert_eq!(
            echo_progress(&dir, "late"),
            EchoProgress::Row("row-late".to_string())
        );

        // Dropped from Claude Code's queue (the session ended first).
        sent(
            &dir,
            "dropped",
            "same words",
            &["claimed", "submitted", "failed"],
        );
        assert_eq!(echo_progress(&dir, "dropped"), EchoProgress::NoRow);

        // A launch whose hooks never named a transcript.
        let bare = spool_dir(root.path(), "s0");
        fs::create_dir_all(&bare).unwrap();
        sent(&bare, "a", "hello", &["claimed", "submitted", "delivered"]);
        assert_eq!(echo_progress(&bare, "a"), EchoProgress::NoRow);
    }
}
