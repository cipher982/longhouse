//! OpenCode SQLite transcript reader.
//!
//! OpenCode stores durable history in `~/.local/share/opencode/opencode.db`
//! rather than append-only JSONL. This module projects that local SQLite shape
//! into the same normalized parser events used by the rest of the shipper.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::config::get_longhouse_home;
use crate::media_redaction::{
    redact_inline_image_data_url, redact_source_line_with_media, InlineImageRedaction,
};
use crate::pipeline::items::{
    description_intent, phase_from_stop_reason, CompactionFacts, CompactionPart, CompactionSummary,
    EndReason, ItemFacts, Visibility,
};
use crate::pipeline::parser::{
    ParseResult, ParsedEvent, ParsedMediaObject, ParsedSourceLine, Role, SessionMetadata,
};

const SOURCE_OFFSET_SCALE: u64 = 1_000_000;
const MAX_SOURCE_FILE_URL_CHARS: usize = 512;

#[derive(Debug, Clone)]
pub struct OpenCodeSessionCandidate {
    pub provider_session_id: String,
    pub source_key: String,
    pub version: u64,
    /// Newest activity timestamp (Unix ms) across the session and its rows,
    /// used to classify imported history vs recent/live OpenCode sessions.
    pub updated_ms: i64,
    /// The session's row and its message and part counts, read with the
    /// listing: a cheap witness for changes `version` misses (a row written
    /// with an older timestamp, a title set without touching `time_updated`).
    pub shape: String,
    pub fingerprint: String,
    /// When OpenCode created the session, for the machine's import scope.
    pub created_ms: Option<i64>,
    /// The folder the session ran in, for the machine's import scope.
    pub directory: Option<String>,
}

impl OpenCodeSessionCandidate {
    /// Whether the machine's import scope lets this session be shipped.
    pub fn in_import_scope(&self, scope: &crate::import_scope::ImportScope) -> bool {
        // Launching a session through Longhouse is consent for that session
        // (`discovery::launched_source`); OpenCode's launches are bound by id.
        if scope.selected.is_some()
            && managed_longhouse_session_id_for_opencode(&self.provider_session_id).is_some()
        {
            return true;
        }
        // A row with no creation time is not known to be new, so it is old.
        scope.admits(
            Some(
                self.created_ms
                    .and_then(chrono::DateTime::from_timestamp_millis)
                    .unwrap_or(chrono::DateTime::UNIX_EPOCH),
            ),
            || self.directory.clone(),
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenCodeSessionRow {
    project_id: Option<String>,
    parent_id: Option<String>,
    agent: Option<String>,
    project_worktree: Option<String>,
    project_name: Option<String>,
    directory: Option<String>,
    path: Option<String>,
    title: Option<String>,
    version: Option<String>,
    time_created: i64,
    time_updated: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenCodeMessageRow {
    id: String,
    time_created: i64,
    time_updated: i64,
    data: String,
}

#[derive(Debug)]
struct OpenCodePartRow {
    id: String,
    message_id: String,
    time_created: i64,
    time_updated: i64,
    data: String,
    /// Position among every part of the session as loaded (time created, then
    /// id), settled or not. It breaks ties between parts created in the same
    /// millisecond, so it is part of each part's source offset.
    index: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenCodeSessionClassificationSidecar {
    provider: Option<String>,
    provider_session_id: Option<String>,
    environment: Option<String>,
    origin_kind: Option<String>,
    launch_actor: Option<String>,
    launch_surface: Option<String>,
    hatch_run_id: Option<String>,
    parent_longhouse_session_id: Option<String>,
    parent_thread_id: Option<String>,
    parent_provider_session_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenCodeTaskChildEvidence {
    agent: Option<String>,
    tool_call_id: Option<String>,
    metadata: Value,
}

/// OpenCode's data folder: `$XDG_DATA_HOME/opencode`, else
/// `~/.local/share/opencode`.
pub fn opencode_data_dir(home: &Path) -> std::path::PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("share"))
        .join("opencode")
}

/// `OPENCODE_DB`, which points OpenCode at another database: absolute, or
/// relative to the data folder.
pub fn opencode_db_override(home: &Path) -> Option<std::path::PathBuf> {
    let value = std::env::var_os("OPENCODE_DB").filter(|value| !value.is_empty())?;
    let path = std::path::PathBuf::from(value);
    Some(if path.is_absolute() {
        path
    } else {
        opencode_data_dir(home).join(path)
    })
}

/// Whether a file name is one of OpenCode's databases: `opencode.db`, or a
/// release channel's `opencode-<channel>.db`.
fn is_opencode_database_name(name: &str) -> bool {
    name == "opencode.db"
        || name
            .strip_prefix("opencode-")
            .and_then(|rest| rest.strip_suffix(".db"))
            .is_some_and(|channel| !channel.is_empty())
}

pub fn is_opencode_database_path(path: &Path) -> bool {
    if path
        .file_name()
        .and_then(|value| value.to_str())
        .is_some_and(is_opencode_database_name)
    {
        return true;
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    home.and_then(|home| opencode_db_override(&home))
        .is_some_and(|database| database == path)
}

pub fn opencode_source_key(db_path: &Path, provider_session_id: &str) -> String {
    format!("{}#opencode:{}", db_path.display(), provider_session_id)
}

pub fn longhouse_session_id_for_opencode(provider_session_id: &str) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("opencode:{provider_session_id}").as_bytes(),
    )
    .to_string()
}

pub fn managed_longhouse_session_id_for_opencode(provider_session_id: &str) -> Option<String> {
    managed_longhouse_session_id_for_opencode_from_roots(
        provider_session_id,
        &opencode_state_roots(),
    )
}

/// A newly created top-level session can become visible in OpenCode's SQLite
/// store a few milliseconds before the private server event monitor updates its
/// managed bridge state. Hold that source briefly instead of permanently
/// archiving its first batch as an unrelated shadow session.
pub fn managed_binding_may_be_pending(metadata: &SessionMetadata) -> bool {
    managed_binding_may_be_pending_from_roots(metadata, &opencode_state_roots(), Utc::now())
}

fn managed_binding_may_be_pending_from_roots(
    metadata: &SessionMetadata,
    roots: &[PathBuf],
    now: DateTime<Utc>,
) -> bool {
    if metadata.is_sidechain
        || metadata.forked_from_session_id.is_some()
        || metadata.subagent_id.is_some()
    {
        return false;
    }
    let Some(provider_session_id) = metadata.provider_session_id.as_deref() else {
        return false;
    };
    let Some(cwd) = metadata.cwd.as_deref() else {
        return false;
    };
    let Some(started_at) = metadata.started_at else {
        return false;
    };
    let age = now.signed_duration_since(started_at);
    if age < chrono::Duration::seconds(-2) || age > chrono::Duration::seconds(5) {
        return false;
    }
    for root in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Some(value) = fs::read(&path)
                .ok()
                .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
            else {
                continue;
            };
            let same_workspace = value
                .get("cwd")
                .and_then(Value::as_str)
                .is_some_and(|state_cwd| paths_resolve_equal(state_cwd, cwd));
            let different_active_session = value
                .get("provider_session_id")
                .and_then(Value::as_str)
                .is_some_and(|active| active != provider_session_id);
            let server_alive = value
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|pid| i32::try_from(pid).ok())
                .is_some_and(|pid| pid > 0 && unsafe { libc::kill(pid, 0) == 0 });
            if same_workspace && different_active_session && server_alive {
                return true;
            }
        }
    }
    false
}

fn paths_resolve_equal(left: &str, right: &str) -> bool {
    let left = PathBuf::from(left);
    let right = PathBuf::from(right);
    match (fs::canonicalize(&left), fs::canonicalize(&right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

#[cfg(test)]
pub fn list_opencode_sessions(db_path: &Path) -> Result<Vec<OpenCodeSessionCandidate>> {
    list_opencode_sessions_inner(db_path, None, true)
}

/// List cheap change watermarks without hashing every message and part.
///
/// The daemon calls this on every provider DB wake. Fingerprints are computed
/// only for candidates whose watermark moved (or an explicit reconciliation
/// pass), keeping an idle tick proportional to the changed sessions rather
/// than the provider's lifetime corpus.
#[cfg(test)]
pub fn list_opencode_session_watermarks(db_path: &Path) -> Result<Vec<OpenCodeSessionCandidate>> {
    list_opencode_sessions_inner(db_path, None, false)
}

/// Every session, newest first. One query: ordering by the newest write has to
/// compute it for every session whatever the page size, so a paged walk paid
/// for the whole sort once per page (about 32 ms a page on cinder's 1,837
/// sessions, 2026-11-11).
pub fn list_all_opencode_sessions(db_path: &Path) -> Result<Vec<OpenCodeSessionCandidate>> {
    list_opencode_sessions_inner(db_path, None, false)
}

pub fn list_opencode_sessions_page(
    db_path: &Path,
    limit: usize,
    offset: usize,
) -> Result<Vec<OpenCodeSessionCandidate>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    // No fingerprints: the one caller walks the DB session by session and
    // reads each session's records itself, so hashing every message and part
    // of the whole page here first was a second read of the corpus whose
    // result nothing looks at.
    list_opencode_sessions_inner(db_path, Some((limit, offset)), false)
}

fn list_opencode_sessions_inner(
    db_path: &Path,
    page: Option<(usize, usize)>,
    include_fingerprints: bool,
) -> Result<Vec<OpenCodeSessionCandidate>> {
    let conn = open_readonly(db_path)?;
    let has_agent_column = sqlite_column_exists(&conn, "session", "agent")?;
    // These MAX lookups use OpenCode's session indexes and read timestamps,
    // not content. The hot path therefore detects a normal message/part write
    // without hashing every historical payload. The periodic durability pass
    // remains the repair path for a provider bug or hand-edited row that
    // changes content without advancing any timestamp.
    let version_expression = "MAX(\
        s.time_updated, \
        COALESCE((SELECT MAX(m.time_updated) FROM message m WHERE m.session_id = s.id), 0), \
        COALESCE((SELECT MAX(p.time_updated) FROM part p WHERE p.session_id = s.id), 0)\
    )";
    let sql = format!(
        r#"
        SELECT s.id, {version_expression} AS version_ms, s.time_created, s.directory,
               (SELECT COUNT(*) FROM message m WHERE m.session_id = s.id),
               (SELECT COUNT(*) FROM part p WHERE p.session_id = s.id),
               COALESCE(s.parent_id, ''), COALESCE(s.path, ''), COALESCE(s.title, ''),
               COALESCE(s.version, ''), s.time_updated
        FROM session s
        ORDER BY version_ms DESC, s.id ASC
        {}
        "#,
        if page.is_some() {
            "LIMIT ?1 OFFSET ?2"
        } else {
            ""
        }
    );
    let mut stmt = conn.prepare(&sql)?;
    let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<OpenCodeSessionCandidate> {
        let provider_session_id: String = row.get(0)?;
        let version_ms: i64 = row.get(1)?;
        let mut shape = Fnv1a64::default();
        for index in 6..10 {
            shape.update_field(&row.get::<_, String>(index)?);
        }
        shape.update_field(&row.get::<_, Option<String>>(3)?.unwrap_or_default());
        let shape = format!(
            "{}|{}|{}|{:016x}",
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(10)?,
            shape.finish()
        );
        Ok(OpenCodeSessionCandidate {
            source_key: opencode_source_key(db_path, &provider_session_id),
            provider_session_id,
            version: version_from_ms(version_ms),
            updated_ms: version_ms,
            shape,
            fingerprint: String::new(),
            created_ms: row.get(2)?,
            directory: row.get(3)?,
        })
    };
    let mut rows = match page {
        Some((limit, offset)) => stmt.query(params![
            i64::try_from(limit).unwrap_or(i64::MAX),
            i64::try_from(offset).unwrap_or(i64::MAX)
        ])?,
        None => stmt.query([])?,
    };

    let mut sessions = Vec::new();
    while let Some(row) = rows.next()? {
        let mut candidate = map_row(row)?;
        if include_fingerprints {
            candidate.fingerprint =
                session_fingerprint(&conn, &candidate.provider_session_id, has_agent_column)?;
        }
        sessions.push(candidate);
    }
    Ok(sessions)
}

#[cfg(test)]
pub fn opencode_session_fingerprints(
    db_path: &Path,
    provider_session_ids: &[String],
) -> Result<Vec<String>> {
    let conn = open_readonly(db_path)?;
    let has_agent_column = sqlite_column_exists(&conn, "session", "agent")?;
    provider_session_ids
        .iter()
        .map(|provider_session_id| {
            session_fingerprint(&conn, provider_session_id, has_agent_column)
        })
        .collect()
}

/// A signature of every managed-state file an OpenCode source can be bound
/// through, or `None` when one was written too recently to vouch for. The same
/// signature later means no binding evidence appeared, changed or went away.
pub fn managed_state_signature() -> Option<String> {
    opencode_state_roots()
        .iter()
        .map(|root| crate::dir_cache::rested_signature(root))
        .collect::<Option<Vec<_>>>()
        .map(|signatures| signatures.join(","))
}

fn opencode_state_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(longhouse_home) = get_longhouse_home() {
        roots.push(longhouse_home.join("managed-local/opencode/bridge/sessions"));
    }
    if let Some(root) = std::env::var_os("LONGHOUSE_OPENCODE_STATE_ROOT") {
        roots.push(PathBuf::from(root));
    }
    if let Some(provider_home) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        roots.push(
            PathBuf::from(provider_home)
                .join("managed-local")
                .join("opencode-server"),
        );
    }
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(
            PathBuf::from(&home)
                .join(".claude")
                .join("managed-local")
                .join("opencode-server"),
        );
        roots.push(
            PathBuf::from(&home)
                .join(".longhouse")
                .join("managed-local")
                .join("opencode")
                .join("bridge")
                .join("sessions"),
        );
        roots.push(
            PathBuf::from(home)
                .join(".claude")
                .join("managed-local")
                .join("opencode"),
        );
    }
    roots.dedup();
    roots
}

fn managed_longhouse_session_id_for_opencode_from_roots(
    provider_session_id: &str,
    roots: &[PathBuf],
) -> Option<String> {
    let provider_session_id = provider_session_id.trim();
    if provider_session_id.is_empty() {
        return None;
    }
    for root in roots {
        // Read once per change to the directory, not once per session asked
        // about: a scan asks about every session in the database.
        let states = crate::dir_cache::parsed_json_dir(root, parse_state_file, |left, right| {
            left.0.cmp(&right.0)
        })
        .unwrap_or_default();
        for item in states.iter() {
            let (_path, value) = &**item;
            let provider = value
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("opencode");
            if provider != "opencode" {
                continue;
            }
            let state_provider_session_id = value
                .get("provider_session_id")
                .or_else(|| value.get("opencode_session_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let prior_provider_session_id = value
                .get("previous_provider_session_ids")
                .and_then(Value::as_array)
                .is_some_and(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .any(|value| value == provider_session_id)
                });
            if state_provider_session_id != Some(provider_session_id) && !prior_provider_session_id
            {
                continue;
            }
            let Some(longhouse_session_id) = value
                .get("longhouse_session_id")
                .or_else(|| value.get("session_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                continue;
            };
            if Uuid::parse_str(longhouse_session_id).is_ok() {
                return Some(longhouse_session_id.to_string());
            }
        }
    }
    None
}

fn parse_state_file(path: &Path, bytes: std::io::Result<Vec<u8>>) -> Option<(PathBuf, Value)> {
    let value = serde_json::from_str::<Value>(&String::from_utf8(bytes.ok()?).ok()?).ok()?;
    Some((path.to_path_buf(), value))
}

const MAX_PROVIDER_FACT_PAYLOAD_CHARS: usize = 8_192;

fn push_opencode_fact(
    facts: &mut Vec<crate::pipeline::parser::ParsedProviderFact>,
    kind: &str,
    at: DateTime<Utc>,
    source_offset: u64,
    payload: Value,
) {
    if facts
        .iter()
        .any(|fact| fact.source_offset == source_offset && fact.kind == kind)
    {
        return;
    }
    let Ok(encoded) = serde_json::to_string(&payload) else {
        return;
    };
    if encoded.chars().count() > MAX_PROVIDER_FACT_PAYLOAD_CHARS {
        return;
    }
    facts.push(crate::pipeline::parser::ParsedProviderFact {
        kind: kind.to_string(),
        at,
        source_offset,
        payload,
    });
}

pub fn parse_opencode_session(db_path: &Path, provider_session_id: &str) -> Result<ParseResult> {
    let conn = open_readonly(db_path)?;
    let rows = load_session_rows(&conn, provider_session_id)?;
    Ok(parse_rows(&conn, provider_session_id, &rows, None)?.result)
}

/// What a parse reads from the database beyond the session's own rows: the
/// newest write anywhere in the session, the parent's spawn evidence for a
/// task child, and Longhouse's classification sidecar. A host has none of
/// these, so the shipper sends them beside the records.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenCodeContext {
    pub session_version: Option<u64>,
    pub task_child: Option<OpenCodeTaskChildEvidence>,
    pub classification: Option<OpenCodeSessionClassificationSidecar>,
}

fn opencode_context(
    conn: &Connection,
    provider_session_id: &str,
    session: &OpenCodeSessionRow,
) -> Result<OpenCodeContext> {
    Ok(OpenCodeContext {
        session_version: opencode_session_version(conn, provider_session_id)?,
        task_child: match session.parent_id.as_deref() {
            Some(parent_id) => opencode_task_child_evidence(conn, parent_id, provider_session_id)?,
            None => None,
        },
        classification: opencode_session_classification_sidecar(provider_session_id),
    })
}

fn parse_rows(
    conn: &Connection,
    provider_session_id: &str,
    rows: &OpenCodeSessionRows,
    shipped: Option<(&HashMap<String, u64>, &HashMap<String, u64>)>,
) -> Result<OpenCodeParse> {
    let context = opencode_context(conn, provider_session_id, &rows.session)?;
    parse_rows_with_context(provider_session_id, rows, shipped, context, &HashSet::new())
}

/// Whether a part is the marker OpenCode writes on a message it compacted on
/// its own (`type: "compaction"`, `auto: true`).
fn is_automatic_compaction_part(data: &str) -> bool {
    data.contains("\"compaction\"")
        && serde_json::from_str::<Value>(data).is_ok_and(|data| {
            data.get("type").and_then(Value::as_str) == Some("compaction")
                && data.get("auto").and_then(Value::as_bool) == Some(true)
        })
}

/// Project rows into events. With `shipped` (the record ordinals of the
/// shipped parts, then of the shipped messages), only those parts are
/// projected and each source line is paired with its part's record ordinal;
/// without, every part is. `auto_compacted_before` names messages compacted
/// automatically by a part `rows` does not hold (a host rebuilding a later
/// envelope holds only that envelope's parts). A pure function of its inputs.
fn parse_rows_with_context(
    provider_session_id: &str,
    rows: &OpenCodeSessionRows,
    shipped: Option<(&HashMap<String, u64>, &HashMap<String, u64>)>,
    context: OpenCodeContext,
    auto_compacted_before: &HashSet<String>,
) -> Result<OpenCodeParse> {
    let shipped_parts = shipped.map(|(parts, _)| parts);
    let shipped_messages = shipped.map(|(_, messages)| messages);
    let OpenCodeSessionRows {
        session,
        messages,
        parts,
    } = rows;
    let messages_by_id: HashMap<&str, &OpenCodeMessageRow> = messages
        .iter()
        .map(|message| (message.id.as_str(), message))
        .collect();
    let mut provider_facts = Vec::new();

    let longhouse_session_id = longhouse_session_id_for_opencode(provider_session_id);
    let mut events = Vec::new();
    let mut source_lines = Vec::new();
    let mut media_objects = Vec::new();
    let mut candidate_records = 0usize;
    let mut last_source_offset = 0u64;
    let mut line_ordinals = Vec::new();
    // The messages OpenCode compacted on its own (`auto: true` on their
    // compaction part). It keeps working after such a summary, so the
    // summary's finished step does not end the turn.
    let auto_compacted: HashSet<&str> = parts
        .iter()
        .filter(|part| is_automatic_compaction_part(&part.data))
        .map(|part| part.message_id.as_str())
        .chain(auto_compacted_before.iter().map(String::as_str))
        .collect();

    for part in parts.iter() {
        let ordinal = match shipped_parts {
            Some(shipped) => match shipped.get(&part.id) {
                Some(ordinal) => Some(*ordinal),
                None => continue,
            },
            None => None,
        };
        let Some(message) = messages_by_id.get(part.message_id.as_str()).copied() else {
            continue;
        };
        candidate_records += 1;
        // A row that is not JSON parses to nothing, like a malformed JSONL
        // line; its bytes still ship as a raw record. Failing the parse here
        // held every later part of the session back for good.
        let (Ok(message_data), Ok(part_data)) = (
            serde_json::from_str::<Value>(&message.data),
            serde_json::from_str::<Value>(&part.data),
        ) else {
            tracing::debug!(
                message_id = %message.id,
                part_id = %part.id,
                "Skipping an OpenCode part whose message or part data is not JSON"
            );
            continue;
        };
        let (source_part_data, mut part_media) = source_line_part_data(&part_data);
        let source_offset = source_offset_for_part(part, part.index);
        last_source_offset = last_source_offset.max(source_offset);
        let original_source_raw = serde_json::to_string(&json!({
            "provider": "opencode",
            "session_id": provider_session_id,
            "message_id": message.id,
            "part_id": part.id,
            "message": message_data.clone(),
            "part": part_data.clone(),
        }))?;
        let original_line_sha256 = format!("{:x}", Sha256::digest(original_source_raw.as_bytes()));
        let source_raw = serde_json::to_string(&json!({
            "provider": "opencode",
            "session_id": provider_session_id,
            "message_id": message.id,
            "part_id": part.id,
            "message": message_data.clone(),
            "part": source_part_data,
        }))?;
        let redacted_source_raw = redact_source_line_with_media(&source_raw, None);
        part_media.extend(redacted_source_raw.media);
        media_objects.extend(parsed_media_objects_from_redactions(
            source_offset,
            &original_line_sha256,
            part_media,
        ));
        source_lines.push(ParsedSourceLine {
            source_offset,
            raw_line: redacted_source_raw.raw_line,
        });
        line_ordinals.extend(ordinal);

        let role = message_data
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("assistant");
        extract_events_from_part(
            provider_session_id,
            &longhouse_session_id,
            message,
            &message_data,
            part,
            &part_data,
            role,
            source_offset,
            &mut events,
        )?;
        // An automatic compaction's summary ends no turn: OpenCode keeps working
        // after it. `/compact`'s summary does, because OpenCode stops there.
        let continues_after_summary = opencode_is_compaction_summary(&message_data, role)
            && message_data
                .get("parentID")
                .and_then(Value::as_str)
                .is_some_and(|parent| auto_compacted.contains(parent));
        if let Some(reason) =
            opencode_turn_end(&message_data, &part_data).filter(|_| !continues_after_summary)
        {
            if let Some(payload) = reason.turn_end_payload("opencode_step_finish") {
                push_opencode_fact(
                    &mut provider_facts,
                    "turn.end",
                    timestamp_from_ms(part.time_updated.max(message.time_created)),
                    source_offset,
                    payload,
                );
            }
            events.push(ParsedEvent {
                item: ItemFacts::turn_end(reason),
                uuid: stable_event_uuid(provider_session_id, &part.id, "turn_end"),
                parent_uuid: None,
                session_id: longhouse_session_id.to_string(),
                timestamp: timestamp_from_ms(part.time_updated.max(message.time_created)),
                role: Role::System,
                content_text: None,
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset,
                raw_type: "opencode_turn_end".to_string(),
                raw_line: None,
            });
        }
        if part_data.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(payload) = opencode_compaction_fact(message, &message_data, role) {
                push_opencode_fact(
                    &mut provider_facts,
                    "context.compaction",
                    timestamp_from_ms(part.time_created.max(message.time_created)),
                    source_offset,
                    payload,
                );
            }
        }
        // Each finished model step reports its tokens: the step's usage, and
        // proof that a request succeeded after any earlier failure.
        if let Some(payload) = opencode_step_usage(&message_data, &part_data) {
            push_opencode_fact(
                &mut provider_facts,
                "step.usage",
                timestamp_from_ms(part.time_updated.max(message.time_created)),
                source_offset,
                payload,
            );
        }
        if let Some(spawn) = opencode_task_spawn_evidence(&part_data) {
            let parent_claim = spawn
                .metadata
                .get("parentSessionId")
                .or_else(|| spawn.metadata.get("parent_session_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if !parent_claim.is_some_and(|value| value != provider_session_id) {
                let mut child = serde_json::Map::new();
                child.insert(
                    "provider_session_id".to_string(),
                    Value::from(spawn.child_provider_session_id),
                );
                if let Some(call_id) = spawn.tool_call_id {
                    child.insert("parent_tool_call_id".to_string(), Value::from(call_id));
                }
                child.insert("metadata".to_string(), spawn.metadata);
                push_opencode_fact(
                    &mut provider_facts,
                    "delegation.spawn",
                    timestamp_from_ms(part.time_created.max(message.time_created)),
                    source_offset,
                    json!({ "children": [Value::Object(child)] }),
                );
            }
        }
        if part_data.get("type").and_then(Value::as_str) == Some("tool")
            && part_data
                .get("tool")
                .and_then(Value::as_str)
                .is_some_and(|name| name.eq_ignore_ascii_case("todowrite"))
        {
            if let Some(todos) = part_data.pointer("/state/input/todos") {
                let drafts = crate::pipeline::parser::extract_checklist_from_array(
                    todos,
                    &["content", "title", "subject"],
                );
                let call_id = part_data.get("callID").and_then(Value::as_str);
                if let Some(payload) = crate::pipeline::parser::build_checklist_fact_payload(
                    "replace",
                    "todowrite",
                    drafts,
                    None,
                    call_id,
                ) {
                    push_opencode_fact(
                        &mut provider_facts,
                        "session.checklist",
                        timestamp_from_ms(part.time_updated.max(message.time_created)),
                        source_offset,
                        payload,
                    );
                }
            }
        }
        if let Some(activity) = opencode_task_activity_evidence(&part_data) {
            let parent_claim = activity
                .metadata
                .get("parentSessionId")
                .or_else(|| activity.metadata.get("parent_session_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if !parent_claim.is_some_and(|value| value != provider_session_id) {
                let mut activity_payload = serde_json::Map::new();
                activity_payload.insert(
                    "provider_session_id".to_string(),
                    Value::from(activity.child_provider_session_id),
                );
                activity_payload.insert("kind".to_string(), Value::from(activity.kind));
                activity_payload.insert("event_id".to_string(), Value::from(part.id.clone()));
                if let Some(tool_call_id) = activity.tool_call_id {
                    activity_payload
                        .insert("parent_tool_call_id".to_string(), Value::from(tool_call_id));
                }
                if let Some(occurred_at_ms) = activity.occurred_at_ms {
                    activity_payload
                        .insert("occurred_at_ms".to_string(), Value::from(occurred_at_ms));
                }
                activity_payload.insert("metadata".to_string(), activity.metadata);
                push_opencode_fact(
                    &mut provider_facts,
                    "delegation.activity",
                    timestamp_from_ms(part.time_updated.max(message.time_updated)),
                    source_offset,
                    Value::Object(activity_payload),
                );
            }
        }
    }

    // A model request OpenCode gave up on (out of credits, rate limited, ...)
    // and a stop the user asked for both set `error` on the assistant message,
    // often with no part at all, so both ride the message record. The turn's
    // end does too: OpenCode writes the error after the message's last part,
    // which may have shipped by then in an earlier envelope.
    let mut fact_ordinals = Vec::new();
    for message in messages.iter() {
        let ordinal = match shipped_messages {
            Some(shipped) => match shipped.get(&message.id) {
                Some(ordinal) => Some(*ordinal),
                None => continue,
            },
            None => None,
        };
        if let Some((at, reason)) = opencode_errored_turn_end(message) {
            let source_offset = opencode_message_end_offset(at);
            if let Some(payload) = reason.turn_end_payload("opencode_message_error") {
                push_opencode_fact(
                    &mut provider_facts,
                    "turn.end",
                    timestamp_from_ms(at),
                    source_offset,
                    payload,
                );
            }
            events.push(ParsedEvent {
                item: ItemFacts::turn_end(reason),
                uuid: stable_event_uuid(provider_session_id, &message.id, "turn_end"),
                parent_uuid: None,
                session_id: longhouse_session_id.to_string(),
                timestamp: timestamp_from_ms(at),
                role: Role::System,
                content_text: None,
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset,
                raw_type: "opencode_turn_end".to_string(),
                raw_line: None,
            });
            fact_ordinals.extend(ordinal.map(|ordinal| (source_offset, ordinal)));
        }
        if let Some((at, payload)) = opencode_message_api_error(message) {
            let source_offset = opencode_message_fact_offset(message);
            push_opencode_fact(
                &mut provider_facts,
                "step.api_error",
                at,
                source_offset,
                payload,
            );
            fact_ordinals.extend(ordinal.map(|ordinal| (source_offset, ordinal)));
        }
    }

    events.sort_by(|left, right| {
        left.source_offset
            .cmp(&right.source_offset)
            .then(left.uuid.cmp(&right.uuid))
    });

    let session_version = context
        .session_version
        .unwrap_or_else(|| last_source_offset.saturating_add(1));

    let task_child = context.task_child.clone();
    let task_child_agent = task_child
        .as_ref()
        .and_then(|evidence| evidence.agent.as_deref())
        .or(session.agent.as_deref())
        .map(str::to_string);
    let lineage_kind = opencode_lineage_kind(session, task_child.is_some());
    let classification = context.classification.clone();
    if let (Some(parent_provider_session_id), Some(evidence)) =
        (session.parent_id.as_deref(), task_child.as_ref())
    {
        if parent_provider_session_id != provider_session_id {
            push_opencode_fact(
                &mut provider_facts,
                "delegation.metadata",
                timestamp_from_ms(session.time_created),
                0,
                json!({
                    "provider_session_id": provider_session_id,
                    "parent_provider_session_id": parent_provider_session_id,
                    "metadata": evidence.metadata.clone(),
                }),
            );
        }
    }

    let result = ParseResult {
        events,
        source_lines,
        provider_facts,
        media_objects,
        last_good_offset: session_version.max(last_source_offset.saturating_add(1)),
        metadata: SessionMetadata {
            session_id: longhouse_session_id,
            provider_session_id: Some(provider_session_id.to_string()),
            forked_from_session_id: session.parent_id.clone(),
            lineage_kind,
            subagent_id: if task_child.is_some() {
                task_child_agent.clone()
            } else {
                None
            },
            subagent_tool_use_id: task_child
                .as_ref()
                .and_then(|evidence| evidence.tool_call_id.clone()),
            attribution_agent: if task_child.is_some() {
                task_child_agent
            } else {
                None
            },
            cwd: session.directory.clone(),
            project: project_label(session),
            environment: classification
                .as_ref()
                .and_then(opencode_session_environment_override_from_sidecar),
            origin_kind: classification
                .as_ref()
                .and_then(|sidecar| sidecar.origin_kind.clone()),
            launch_actor: classification
                .as_ref()
                .and_then(|sidecar| sidecar.launch_actor.clone()),
            launch_surface: classification
                .as_ref()
                .and_then(|sidecar| sidecar.launch_surface.clone()),
            hatch_run_id: classification
                .as_ref()
                .and_then(|sidecar| sidecar.hatch_run_id.clone()),
            parent_longhouse_session_id: classification
                .as_ref()
                .and_then(|sidecar| sidecar.parent_longhouse_session_id.clone()),
            parent_thread_id: classification
                .as_ref()
                .and_then(|sidecar| sidecar.parent_thread_id.clone()),
            parent_provider_session_id: classification
                .as_ref()
                .and_then(|sidecar| sidecar.parent_provider_session_id.clone()),
            version: session.version.clone(),
            started_at: Some(timestamp_from_ms(session.time_created)),
            is_sidechain: task_child.is_some(),
            ..Default::default()
        },
        candidate_records,
        last_clock: None,
    };
    Ok(OpenCodeParse {
        result,
        line_ordinals,
        fact_ordinals,
        context,
    })
}

/// `step.usage` of a `step-finish` part: `tokens: {input, output, reasoning,
/// cache: {read, write}}` and the message's `modelID` (OpenCode 1.19).
fn opencode_step_usage(message_data: &Value, part_data: &Value) -> Option<Value> {
    if part_data.get("type").and_then(Value::as_str) != Some("step-finish") {
        return None;
    }
    let tokens = part_data.get("tokens")?;
    let count = |pointer: &str| tokens.pointer(pointer).and_then(Value::as_u64);
    let output = count("/output")?;
    let mut payload = serde_json::Map::new();
    payload.insert("output_tokens".to_string(), Value::from(output));
    for (pointer, canonical) in [
        ("/input", "input_tokens"),
        ("/cache/read", "cache_read_input_tokens"),
        ("/cache/write", "cache_creation_input_tokens"),
        ("/reasoning", "thinking_tokens"),
    ] {
        if let Some(value) = count(pointer) {
            payload.insert(canonical.to_string(), Value::from(value));
        }
    }
    let context_tokens: u64 = ["/input", "/cache/read", "/cache/write"]
        .iter()
        .filter_map(|pointer| count(pointer))
        .sum();
    payload.insert("context_tokens".to_string(), Value::from(context_tokens));
    if let Some(model) = message_data.get("modelID").and_then(Value::as_str) {
        payload.insert("model".to_string(), Value::from(model));
    }
    if let Some(provider) = message_data
        .get("providerID")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        payload.insert("native_provider".to_string(), Value::from(provider));
    }
    if let Some(variant) = message_data
        .get("variant")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        payload.insert("effort".to_string(), Value::from(variant));
    }
    Some(Value::Object(payload))
}

/// Where a message's own fact sits: odd, so it never meets a part's offset
/// (`source_offset_for_part` is even) in the same millisecond.
fn opencode_message_fact_offset(message: &OpenCodeMessageRow) -> u64 {
    (message.time_created.max(0) as u64)
        .saturating_mul(SOURCE_OFFSET_SCALE)
        .saturating_add(1)
}

/// Where an errored message's turn end sits: after its parts, and odd like
/// `opencode_message_fact_offset`, so it never meets a part's offset.
fn opencode_message_end_offset(ended_at_ms: i64) -> u64 {
    (ended_at_ms.max(0) as u64)
        .saturating_mul(SOURCE_OFFSET_SCALE)
        .saturating_add(1)
}

/// The `step.api_error` of an assistant message whose request failed:
/// `error: {name: "APIError", data: {message, statusCode, ...}}` (OpenCode
/// 1.19). A stop the user asked for (`MessageAbortedError`) is not one.
fn opencode_message_api_error(message: &OpenCodeMessageRow) -> Option<(DateTime<Utc>, Value)> {
    let data: Value = serde_json::from_str(&message.data).ok()?;
    if data.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let error = data.get("error").filter(|error| !error.is_null())?;
    let name = error.get("name").and_then(Value::as_str);
    if name == Some("MessageAbortedError") {
        return None;
    }
    let detail = error.get("data");
    let text = detail
        .and_then(|detail| detail.get("message"))
        .and_then(Value::as_str)
        .or_else(|| error.get("message").and_then(Value::as_str))
        .or(name)
        .map(str::trim)
        .filter(|text| !text.is_empty())?;
    let mut payload = serde_json::Map::new();
    payload.insert(
        "error".to_string(),
        Value::from(crate::pipeline::parser::bounded_text(text, 500)),
    );
    if let Some(name) = name {
        payload.insert("error_type".to_string(), Value::from(name));
    }
    if let Some(status) = detail
        .and_then(|detail| detail.get("statusCode"))
        .and_then(Value::as_u64)
    {
        payload.insert("status_code".to_string(), Value::from(status));
    }
    payload.insert("terminal".to_string(), Value::from(true));
    let at = data
        .pointer("/time/completed")
        .and_then(Value::as_i64)
        .unwrap_or(message.time_updated);
    Some((timestamp_from_ms(at), Value::Object(payload)))
}

/// A row OpenCode has not written for this long is treated as finished even if
/// its content says it is still in flight: a crashed run leaves a `running`
/// tool call behind for good, and waiting longer for it costs nothing (the rest
/// of the session ships around it). The other side is a real tool call still
/// running after this long, which ships as it stands and replaces the epoch when
/// it completes: one replay, so the bound is long.
const IN_FLIGHT_STALE_MS: i64 = 2 * 60 * 60 * 1000;

/// OpenCode's placeholder project for a directory that is not a git checkout.
/// Its `worktree` is overwritten with the working directory of whichever
/// OpenCode process last ran outside a repository, so it is a fact about that
/// process and not about any session that points at the project.
const SHARED_PROJECT_ID: &str = "global";

/// Why the stream is append-shaped: a day on one dogfood host shipped 173.9 MB
/// across 2,037 OpenCode epochs for sessions that were 96.6 MB, because 99.6%
/// of rotations were only the shared `global` project's `worktree` changing
/// (bytes actually new: 1.3 MB of 191.7 MB) and because hashing the whole
/// session made a growing one cost quadratic bytes (100 turns: 200 epochs,
/// 161 MB). Keying rows by a `time_updated` watermark does not work either:
/// OpenCode rewrites most rows as work finishes (85% of tool parts, 99.6% of
/// reasoning parts, 52% of text parts are written twice), `time_updated` moves
/// on identical rewrites, and the host cannot take a second version of a render
/// record (rotation is the only supersede and it replays the session). Accepted
/// cost: a running tool call appears when it ends, not when it starts.
const STREAM_REVISION_PREFIX: &str = "opencode-stream-v2:";

/// Parts at most this large are parsed to tell whether they are in flight.
const SMALL_PART_BYTES: usize = 16 * 1024;

fn hex32(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Everything one session has in the database, read in one transaction.
struct OpenCodeSessionRows {
    session: OpenCodeSessionRow,
    messages: Vec<OpenCodeMessageRow>,
    parts: Vec<OpenCodePartRow>,
}

fn load_session_rows(conn: &Connection, provider_session_id: &str) -> Result<OpenCodeSessionRows> {
    let mut session = load_session(conn, provider_session_id)?;
    session.agent = load_session_agent(conn, provider_session_id)?;
    Ok(OpenCodeSessionRows {
        session,
        messages: load_messages(conn, provider_session_id)?,
        parts: load_parts(conn, provider_session_id)?,
    })
}

/// The raw records one OpenCode session contributes to storage-v2, in the
/// order they are shipped, and what that order is checked against.
///
/// OpenCode keeps a session as mutable SQLite rows: a tool call is written
/// `running` and rewritten `completed`, an assistant message is rewritten with
/// its tokens when the turn ends, and a user message gets its diff summary once
/// the turn is done. A stream that hashed every row therefore changed on every
/// write, and every change replayed the whole session under a new epoch.
///
/// This stream is append-shaped instead:
///
/// * a row joins it once it has stopped changing (a tool call that is no longer
///   `pending` or `running`, a text or reasoning part that has an end time, an
///   assistant message that has a completion time; a user message always);
/// * rows are ordered by when they settled, so a row that settles later is
///   always at the tail;
/// * the session record leads the stream and only its title is checked: OpenCode
///   names a session after its first exchange, once, while it is small, and a
///   later rename is a person's edit. Its other fields (`agent`, which flips
///   with the mode, `version`, `time_updated`) are archived as of the first
///   envelope: the host reads none of them (its session facts are recomputed from
///   the rows for every envelope), and checking `agent` would replace the epoch
///   every time someone switches mode;
/// * a message is checked without its `summary`, which OpenCode recomputes after
///   the turn and which is derived from the parts.
///
/// The epoch's revision is a chain over the rows shipped so far. New rows extend
/// the chain and change nothing before them, so the epoch stands. A row that
/// changes after it settled, one that appears before the tail, or one that
/// vanishes breaks the chain, and only that rotates the epoch.
pub struct OpenCodeStream {
    session_id: String,
    /// The bytes shipped: record 0 is the session, the rest are settled rows.
    pub records: Vec<Vec<u8>>,
    /// What each record contributes to the revision chain.
    digests: Vec<[u8; 32]>,
    /// Record ordinal of each shipped part, by part id.
    part_ordinals: HashMap<String, u64>,
    /// Record ordinal of each shipped message, by message id.
    message_ordinals: HashMap<String, u64>,
    /// When the earliest row still in flight will be treated as finished.
    next_wake_ms: Option<i64>,
    rows: OpenCodeSessionRows,
}

/// Events, facts and media of the shipped parts, and where each part's raw
/// record sits in the stream.
pub struct OpenCodeParse {
    pub result: ParseResult,
    /// The record ordinal of each entry of `result.source_lines`.
    pub line_ordinals: Vec<u64>,
    /// `(source offset, record ordinal)` of facts and turn ends that ride a
    /// message record rather than a part (a failed request, a stopped turn).
    pub fact_ordinals: Vec<(u64, u64)>,
    /// The database context the parse read, for the capture witness.
    pub context: OpenCodeContext,
}

enum Settling {
    /// Finished; the row sorts by this timestamp.
    Settled(i64),
    /// Still being written, and not yet old enough to give up on.
    InFlight { wake_ms: i64 },
}

fn settle_or_wait(in_flight: bool, time_updated: i64, now_ms: i64) -> Settling {
    if !in_flight {
        return Settling::Settled(time_updated);
    }
    let wake_ms = time_updated.saturating_add(IN_FLIGHT_STALE_MS);
    if now_ms >= wake_ms {
        Settling::Settled(time_updated)
    } else {
        Settling::InFlight { wake_ms }
    }
}

/// Whether a part is still being written. Unrecognised shapes are finished:
/// a part type or status this code has not heard of ships as it always has.
fn part_is_in_flight(data: &str) -> bool {
    // Nearly every byte is a long-finished tool output, and this runs on every
    // walk, so a large part is parsed only if it says it is running or pending.
    // A small one is always parsed: text and reasoning parts are small, and a
    // substring test for an end time is fooled by any other field of that name
    // and by any spacing in the JSON.
    if data.len() > SMALL_PART_BYTES
        && !data.contains("\"running\"")
        && !data.contains("\"pending\"")
        && !data.contains("\"type\":\"text\"")
        && !data.contains("\"type\":\"reasoning\"")
    {
        return false;
    }
    let Ok(part) = serde_json::from_str::<Value>(data) else {
        return false;
    };
    match part.get("type").and_then(Value::as_str) {
        Some("tool") => matches!(
            part.pointer("/state/status").and_then(Value::as_str),
            Some("pending" | "running")
        ),
        Some("text" | "reasoning") => {
            part.pointer("/time/start").is_some() && part.pointer("/time/end").is_none()
        }
        _ => false,
    }
}

fn message_settling(message: &OpenCodeMessageRow, now_ms: i64) -> Settling {
    let data: Option<Value> = serde_json::from_str(&message.data).ok();
    let role = data
        .as_ref()
        .and_then(|data| data.get("role"))
        .and_then(Value::as_str);
    if role == Some("user") {
        return Settling::Settled(message.time_created);
    }
    let time = data.as_ref().and_then(|data| data.get("time"));
    if let Some(completed) = time
        .and_then(|time| time.get("completed"))
        .and_then(Value::as_i64)
    {
        return Settling::Settled(completed);
    }
    let mid_turn = role == Some("assistant")
        && time
            .and_then(|time| time.get("created"))
            .is_some_and(|created| !created.is_null());
    settle_or_wait(mid_turn, message.time_updated, now_ms)
}

/// What a message contributes to the revision chain. `summary` is OpenCode's
/// per-turn diff, computed after the turn from the parts and rewritten in
/// place; a later `time_updated` with nothing else changed is not a change.
fn message_chain_digest(message: &OpenCodeMessageRow) -> [u8; 32] {
    let stable = match serde_json::from_str::<Value>(&message.data) {
        Ok(Value::Object(mut fields)) => {
            fields.remove("summary");
            Value::Object(fields).to_string()
        }
        _ => message.data.clone(),
    };
    let mut hasher = Sha256::new();
    hasher.update(message.id.as_bytes());
    hasher.update([0]);
    hasher.update(message.time_created.to_be_bytes());
    hasher.update(stable.as_bytes());
    hasher.finalize().into()
}

/// What the session record contributes to the revision chain: its title.
fn session_chain_digest(session: &OpenCodeSessionRow) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"title\0");
    hasher.update(session.title.as_deref().unwrap_or("").as_bytes());
    hasher.finalize().into()
}

fn session_record(session: &OpenCodeSessionRow, provider_session_id: &str) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&json!({
        "kind": "session",
        "provider": "opencode",
        "provider_session_id": provider_session_id,
        "project_id": session.project_id,
        "parent_id": session.parent_id,
        "agent": session.agent,
        "project_worktree": session.project_worktree,
        "project_name": session.project_name,
        "directory": session.directory,
        "path": session.path,
        "title": session.title,
        "version": session.version,
        "time_created": session.time_created,
        "time_updated": session.time_updated,
    }))?)
}

/// The raw records of one session, as of `now_ms`.
pub fn opencode_session_stream(
    db_path: &Path,
    provider_session_id: &str,
    now_ms: i64,
) -> Result<OpenCodeStream> {
    let conn = open_readonly(db_path)?;
    // One read transaction, so a message and the parts written with it are
    // seen together or not at all.
    let rows = {
        let tx = conn.unchecked_transaction()?;
        load_session_rows(&tx, provider_session_id)?
    };
    build_stream(provider_session_id, rows, now_ms)
}

fn build_stream(
    provider_session_id: &str,
    rows: OpenCodeSessionRows,
    now_ms: i64,
) -> Result<OpenCodeStream> {
    // (settled at, messages before parts, id, index): a total order that never
    // reaches back once a row is in it.
    let mut settled: Vec<(i64, u8, &str, usize)> =
        Vec::with_capacity(rows.messages.len() + rows.parts.len());
    let mut next_wake_ms: Option<i64> = None;
    let mut wait_until = |wake_ms: i64| {
        next_wake_ms = Some(next_wake_ms.map_or(wake_ms, |known| known.min(wake_ms)));
    };
    for (index, message) in rows.messages.iter().enumerate() {
        match message_settling(message, now_ms) {
            Settling::Settled(at) => settled.push((at, 0, message.id.as_str(), index)),
            Settling::InFlight { wake_ms } => wait_until(wake_ms),
        }
    }
    for (index, part) in rows.parts.iter().enumerate() {
        match settle_or_wait(part_is_in_flight(&part.data), part.time_updated, now_ms) {
            Settling::Settled(at) => settled.push((at, 1, part.id.as_str(), index)),
            Settling::InFlight { wake_ms } => wait_until(wake_ms),
        }
    }
    settled.sort_unstable();

    let mut records = Vec::with_capacity(settled.len() + 1);
    let mut digests = Vec::with_capacity(settled.len() + 1);
    let mut part_ordinals = HashMap::new();
    let mut message_ordinals = HashMap::new();
    records.push(session_record(&rows.session, provider_session_id)?);
    digests.push(session_chain_digest(&rows.session));
    for (_, kind, _, index) in settled {
        if kind == 0 {
            let message = &rows.messages[index];
            message_ordinals.insert(message.id.clone(), records.len() as u64);
            records.push(serde_json::to_vec(&json!({
                "kind": "message",
                "provider": "opencode",
                "provider_session_id": provider_session_id,
                "message_id": message.id,
                "message_time_created": message.time_created,
                "message_time_updated": message.time_updated,
                "message_data": message.data,
            }))?);
            digests.push(message_chain_digest(message));
        } else {
            let part = &rows.parts[index];
            let bytes = serde_json::to_vec(&json!({
                "kind": "part",
                "provider": "opencode",
                "provider_session_id": provider_session_id,
                "message_id": part.message_id,
                "part_id": part.id,
                "part_time_created": part.time_created,
                "part_time_updated": part.time_updated,
                "part_data": part.data,
            }))?;
            part_ordinals.insert(part.id.clone(), records.len() as u64);
            digests.push(Sha256::digest(&bytes).into());
            records.push(bytes);
        }
    }
    Ok(OpenCodeStream {
        session_id: provider_session_id.to_string(),
        records,
        digests,
        part_ordinals,
        message_ordinals,
        next_wake_ms,
        rows,
    })
}

/// What a host needs beside the stored records to parse one OpenCode envelope
/// exactly as the laptop did.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenCodeWitness {
    pub provider_session_id: String,
    /// The session row as of this capture; the stream's own session record is
    /// frozen at the first envelope.
    pub session: OpenCodeSessionRow,
    pub context: OpenCodeContext,
    /// Load index of each part in range, as `[first ordinal, first index,
    /// count]` runs over consecutive ordinals with consecutive indexes.
    pub part_indexes: Vec<[u64; 3]>,
    /// Messages of parts in range that no record up to the range end carries
    /// (an assistant message still being written when its parts settled).
    pub messages: Vec<OpenCodeMessageRow>,
    /// The provider session the managed session ran before this one, when this
    /// envelope opens with a reset boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_provider_session_id: Option<String>,
}

impl OpenCodeStream {
    pub fn capture_witness(
        &self,
        context: &OpenCodeContext,
        range_start: u64,
        range_end: u64,
    ) -> OpenCodeWitness {
        let index_by_id: HashMap<&str, usize> = self
            .rows
            .parts
            .iter()
            .map(|part| (part.id.as_str(), part.index))
            .collect();
        let mut in_range: Vec<(u64, u64, &str)> = self
            .part_ordinals
            .iter()
            .filter(|(_, ordinal)| (range_start..range_end).contains(*ordinal))
            .filter_map(|(id, ordinal)| {
                index_by_id
                    .get(id.as_str())
                    .map(|index| (*ordinal, *index as u64, id.as_str()))
            })
            .collect();
        in_range.sort_unstable();
        let mut part_indexes: Vec<[u64; 3]> = Vec::new();
        for (ordinal, index, _) in &in_range {
            match part_indexes.last_mut() {
                Some([first_ordinal, first_index, count])
                    if *first_ordinal + *count == *ordinal && *first_index + *count == *index =>
                {
                    *count += 1;
                }
                _ => part_indexes.push([*ordinal, *index, 1]),
            }
        }
        let parts_by_id: HashMap<&str, &OpenCodePartRow> = self
            .rows
            .parts
            .iter()
            .map(|part| (part.id.as_str(), part))
            .collect();
        let mut messages: Vec<OpenCodeMessageRow> = Vec::new();
        for (_, _, part_id) in &in_range {
            let Some(part) = parts_by_id.get(part_id) else {
                continue;
            };
            let shipped = self
                .message_ordinals
                .get(&part.message_id)
                .is_some_and(|ordinal| *ordinal < range_end);
            if shipped || messages.iter().any(|message| message.id == part.message_id) {
                continue;
            }
            if let Some(message) = self
                .rows
                .messages
                .iter()
                .find(|message| message.id == part.message_id)
            {
                messages.push(message.clone());
            }
        }
        OpenCodeWitness {
            provider_session_id: self.session_id.clone(),
            session: self.rows.session.clone(),
            context: context.clone(),
            part_indexes,
            messages,
            previous_provider_session_id: None,
        }
    }

    /// When rows still in flight will be treated as finished, if any are.
    pub fn next_wake_ms(&self) -> Option<i64> {
        self.next_wake_ms
    }

    /// The revision of the whole stream as it stands.
    pub fn revision(&self) -> String {
        self.revision_through(self.records.len())
    }

    fn revision_through(&self, records: usize) -> String {
        format!(
            "{STREAM_REVISION_PREFIX}{records}:{}",
            hex32(&self.chain_through(records))
        )
    }

    /// A chain over the settled rows among the first `records` records.
    fn chain_through(&self, records: usize) -> [u8; 32] {
        let mut chain: [u8; 32] = Sha256::digest(STREAM_REVISION_PREFIX.as_bytes()).into();
        for digest in self.digests.iter().take(records) {
            let mut hasher = Sha256::new();
            hasher.update(chain);
            hasher.update(digest);
            chain = hasher.finalize().into();
        }
        chain
    }

    /// The revision to observe for an epoch that last vouched for `stored`.
    ///
    /// While every record `stored` vouches for is still what the stream holds
    /// at that place, the epoch stands, so `stored` comes back unchanged. When
    /// one was rewritten, moved or removed (or `stored` is not a stream
    /// revision at all, as with epochs from before this one), the answer is
    /// the current revision, which differs and so rotates the epoch.
    pub fn continuing_revision(&self, stored: Option<&str>) -> String {
        let vouched = stored
            .and_then(|stored| stored.strip_prefix(STREAM_REVISION_PREFIX))
            .and_then(|stored| stored.split_once(':'))
            .and_then(|(records, chain)| Some((records.parse::<usize>().ok()?, chain)))
            .is_some_and(|(records, chain)| {
                records <= self.records.len() && hex32(&self.chain_through(records)) == chain
            });
        match stored {
            Some(stored) if vouched => stored.to_string(),
            _ => self.revision(),
        }
    }
}

/// Parse one OpenCode envelope on a host: `records` are the stored records of
/// the epoch through `range_end`, by ordinal; `witness` is what the shipper
/// captured beside them. Equal to the laptop's parse for the parts in range.
#[allow(dead_code)] // `longhouse-normalizer` uses it.
pub fn parse_opencode_records(
    records: &[(u64, Vec<u8>)],
    range_start: u64,
    range_end: u64,
    witness: OpenCodeWitness,
) -> Result<OpenCodeParse> {
    let mut index_by_ordinal: HashMap<u64, usize> = HashMap::new();
    for [first_ordinal, first_index, count] in &witness.part_indexes {
        for step in 0..*count {
            index_by_ordinal.insert(first_ordinal + step, (first_index + step) as usize);
        }
    }
    let mut messages: Vec<OpenCodeMessageRow> = Vec::new();
    let mut parts: Vec<OpenCodePartRow> = Vec::new();
    let mut shipped_parts: HashMap<String, u64> = HashMap::new();
    let mut shipped_messages: HashMap<String, u64> = HashMap::new();
    // OpenCode writes an automatic compaction's marker before the summary it
    // asks for, so the marker can sit in an earlier envelope than the
    // summary's finished step; the laptop read it all the same.
    let mut auto_compacted_before: HashSet<String> = HashSet::new();
    let text = |record: &Value, field: &str| -> Result<String> {
        record
            .get(field)
            .and_then(Value::as_str)
            .map(str::to_string)
            .with_context(|| format!("OpenCode record has no {field}"))
    };
    let millis = |record: &Value, field: &str| -> Result<i64> {
        record
            .get(field)
            .and_then(Value::as_i64)
            .with_context(|| format!("OpenCode record has no {field}"))
    };
    for (ordinal, bytes) in records {
        if *ordinal >= range_end {
            continue;
        }
        let record: Value = serde_json::from_slice(bytes).context("OpenCode record is not JSON")?;
        match record.get("kind").and_then(Value::as_str) {
            Some("message") => {
                let id = text(&record, "message_id")?;
                if *ordinal >= range_start {
                    shipped_messages.insert(id.clone(), *ordinal);
                }
                messages.push(OpenCodeMessageRow {
                    id,
                    time_created: millis(&record, "message_time_created")?,
                    time_updated: millis(&record, "message_time_updated")?,
                    data: text(&record, "message_data")?,
                });
            }
            Some("part") if *ordinal < range_start => {
                if is_automatic_compaction_part(&text(&record, "part_data")?) {
                    auto_compacted_before.insert(text(&record, "message_id")?);
                }
            }
            Some("part") => {
                let id = text(&record, "part_id")?;
                let index = *index_by_ordinal
                    .get(ordinal)
                    .with_context(|| format!("OpenCode witness has no index for part {id}"))?;
                shipped_parts.insert(id.clone(), *ordinal);
                parts.push(OpenCodePartRow {
                    id,
                    message_id: text(&record, "message_id")?,
                    time_created: millis(&record, "part_time_created")?,
                    time_updated: millis(&record, "part_time_updated")?,
                    data: text(&record, "part_data")?,
                    index,
                });
            }
            _ => {}
        }
    }
    // The laptop read the current row; for a settled message that is the
    // record, and an unsettled one rides the witness.
    for message in witness.messages {
        messages.retain(|existing| existing.id != message.id);
        messages.push(message);
    }
    parts.sort_by_key(|part| part.index);
    let rows = OpenCodeSessionRows {
        session: witness.session,
        messages,
        parts,
    };
    parse_rows_with_context(
        &witness.provider_session_id,
        &rows,
        Some((&shipped_parts, &shipped_messages)),
        witness.context,
        &auto_compacted_before,
    )
}

pub fn parse_opencode_stream(db_path: &Path, stream: &OpenCodeStream) -> Result<OpenCodeParse> {
    let conn = open_readonly(db_path)?;
    parse_rows(
        &conn,
        &stream.session_id,
        &stream.rows,
        Some((&stream.part_ordinals, &stream.message_ordinals)),
    )
}

#[cfg(test)]
thread_local! {
    /// Times an OpenCode database was opened for reading on this thread, for any
    /// reason: a scan pass over a database that did not move must not open it.
    pub(crate) static DATABASE_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn open_readonly(path: &Path) -> Result<Connection> {
    #[cfg(test)]
    DATABASE_OPENS.with(|opens| opens.set(opens.get() + 1));
    let uri = sqlite_readonly_uri(path);
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("opening OpenCode database {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(2))?;
    Ok(conn)
}

fn sqlite_readonly_uri(path: &Path) -> String {
    let path = path.to_string_lossy();
    let mut uri = String::from("file:");
    for byte in path.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'-' | b'_' => {
                uri.push(char::from(*byte));
            }
            _ => {
                uri.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    uri.push_str("?mode=ro");
    uri
}

fn load_session(conn: &Connection, provider_session_id: &str) -> Result<OpenCodeSessionRow> {
    if sqlite_table_exists(conn, "project")? && sqlite_column_exists(conn, "session", "project_id")?
    {
        let mut session = conn
            .query_row(
                // Modern OpenCode DBs attach sessions to project.worktree through
                // project_id. The join tolerates missing project rows; older
                // schemas fall back to directory/path below.
                r#"
                SELECT s.project_id, s.parent_id, p.worktree, p.name, s.directory, s.path,
                       s.title, s.version, s.time_created, s.time_updated
                FROM session s
                LEFT JOIN project p ON p.id = s.project_id
                WHERE s.id = ?1
                "#,
                params![provider_session_id],
                |row| {
                    Ok(OpenCodeSessionRow {
                        project_id: row.get(0)?,
                        parent_id: row.get(1)?,
                        agent: None,
                        project_worktree: row.get(2)?,
                        project_name: row.get(3)?,
                        directory: row.get(4)?,
                        path: row.get(5)?,
                        title: row.get(6)?,
                        version: row.get(7)?,
                        time_created: row.get(8)?,
                        time_updated: row.get(9)?,
                    })
                },
            )
            .with_context(|| format!("loading OpenCode session {provider_session_id}"))?;
        if session.project_id.as_deref() == Some(SHARED_PROJECT_ID) {
            // Not this session's: see `SHARED_PROJECT_ID`.
            session.project_worktree = None;
            session.project_name = None;
        }
        return Ok(session);
    }

    conn.query_row(
        r#"
        SELECT parent_id, directory, path, title, version, time_created, time_updated
        FROM session
        WHERE id = ?1
        "#,
        params![provider_session_id],
        |row| {
            Ok(OpenCodeSessionRow {
                project_id: None,
                parent_id: row.get(0)?,
                agent: None,
                project_worktree: None,
                project_name: None,
                directory: row.get(1)?,
                path: row.get(2)?,
                title: row.get(3)?,
                version: row.get(4)?,
                time_created: row.get(5)?,
                time_updated: row.get(6)?,
            })
        },
    )
    .with_context(|| format!("loading legacy OpenCode session {provider_session_id}"))
}

fn load_session_agent(conn: &Connection, provider_session_id: &str) -> Result<Option<String>> {
    if !sqlite_column_exists(conn, "session", "agent")? {
        return Ok(None);
    }
    let agent = conn
        .query_row(
            "SELECT agent FROM session WHERE id = ?1",
            params![provider_session_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .with_context(|| format!("loading OpenCode session agent {provider_session_id}"))?;
    Ok(agent
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string))
}

fn sqlite_table_exists(conn: &Connection, table: &str) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![table],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

fn sqlite_column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let escaped_table = table.replace('"', "\"\"");
    let mut stmt = conn.prepare(&format!("PRAGMA table_info(\"{escaped_table}\")"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn load_messages(conn: &Connection, provider_session_id: &str) -> Result<Vec<OpenCodeMessageRow>> {
    let mut stmt = conn.prepare(
        r#"
        SELECT id, time_created, time_updated, data
        FROM message
        WHERE session_id = ?1
        ORDER BY time_created ASC, id ASC
        "#,
    )?;
    let rows = stmt.query_map(params![provider_session_id], |row| {
        Ok(OpenCodeMessageRow {
            id: row.get(0)?,
            time_created: row.get(1)?,
            time_updated: row.get(2)?,
            data: row.get(3)?,
        })
    })?;
    let mut messages = Vec::new();
    for row in rows {
        messages.push(row?);
    }
    Ok(messages)
}

fn load_parts(conn: &Connection, provider_session_id: &str) -> Result<Vec<OpenCodePartRow>> {
    let mut stmt = conn.prepare(
        r#"
        SELECT id, message_id, time_created, time_updated, data
        FROM part
        WHERE session_id = ?1
        ORDER BY time_created ASC, id ASC
        "#,
    )?;
    let rows = stmt.query_map(params![provider_session_id], |row| {
        Ok(OpenCodePartRow {
            id: row.get(0)?,
            message_id: row.get(1)?,
            time_created: row.get(2)?,
            time_updated: row.get(3)?,
            data: row.get(4)?,
            index: 0,
        })
    })?;
    let mut parts = Vec::new();
    for (index, row) in rows.enumerate() {
        let mut part = row?;
        part.index = index;
        parts.push(part);
    }
    Ok(parts)
}

/// Why a turn ended, read at the part that ends it: the step that finished
/// with `stop` (or the output limit). An errored message's turn ends at the
/// message (`opencode_errored_turn_end`).
fn opencode_turn_end(message_data: &Value, part_data: &Value) -> Option<EndReason> {
    if message_data
        .get("error")
        .is_some_and(|error| !error.is_null())
        || part_data.get("type").and_then(Value::as_str) != Some("step-finish")
    {
        return None;
    }
    match part_data.get("reason").and_then(Value::as_str) {
        Some("stop") => Some(EndReason::Completed),
        Some("length") => Some(EndReason::Length),
        _ => None,
    }
}

/// When and why an errored assistant message ended its turn: the user stopped
/// it (`MessageAbortedError`) or the request failed.
fn opencode_errored_turn_end(message: &OpenCodeMessageRow) -> Option<(i64, EndReason)> {
    let data: Value = serde_json::from_str(&message.data).ok()?;
    if data.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let error = data.get("error").filter(|error| !error.is_null())?;
    let reason = if error.get("name").and_then(Value::as_str) == Some("MessageAbortedError") {
        EndReason::Interrupted
    } else {
        EndReason::Error
    };
    // The row write follows the last part's, so the end sorts after it.
    let completed = data
        .pointer("/time/completed")
        .and_then(Value::as_i64)
        .unwrap_or(message.time_updated);
    Some((completed.max(message.time_updated), reason))
}

/// OpenCode marks the summary its compaction agent writes with `summary: true`
/// (and `mode: "compaction"` on builds that name the agent).
fn opencode_is_compaction_summary(message_data: &Value, role: &str) -> bool {
    role == "assistant"
        && (message_data.get("summary").and_then(Value::as_bool) == Some(true)
            || message_data.get("mode").and_then(Value::as_str) == Some("compaction"))
}

/// The summary message's compaction: paired with the message that asked for
/// it through OpenCode's `parentID`. Its tokens are the compaction call's:
/// the whole prompt it read (input plus cache reads and writes) and the
/// summary it wrote.
fn opencode_summary_compaction(
    message: &OpenCodeMessageRow,
    message_data: &Value,
) -> CompactionFacts {
    let key = message_data
        .get("parentID")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .unwrap_or(message.id.as_str());
    let mut facts = CompactionFacts::new(key, CompactionPart::Summary);
    facts.summary = Some(CompactionSummary::Text);
    if let Some(tokens) = message_data.get("tokens") {
        let count = |pointer: &str| tokens.pointer(pointer).and_then(Value::as_u64);
        if let Some(input) = count("/input") {
            facts.pre_tokens = Some(
                input + count("/cache/read").unwrap_or(0) + count("/cache/write").unwrap_or(0),
            );
            facts.derived.push("pre_tokens".to_string());
        }
        facts.summary_tokens = count("/output").filter(|output| *output > 0);
    }
    facts
}

/// The same numbers as a `context.compaction` provider fact.
fn opencode_compaction_fact(
    message: &OpenCodeMessageRow,
    message_data: &Value,
    role: &str,
) -> Option<Value> {
    if !opencode_is_compaction_summary(message_data, role) {
        return None;
    }
    let facts = opencode_summary_compaction(message, message_data);
    let mut payload = serde_json::Map::new();
    if let Some(pre) = facts.pre_tokens {
        payload.insert("pre_tokens".to_string(), Value::from(pre));
    }
    if let Some(summary) = facts.summary_tokens {
        payload.insert("summary_tokens".to_string(), Value::from(summary));
    }
    payload
        .contains_key("pre_tokens")
        .then_some(Value::Object(payload))
}

#[allow(clippy::too_many_arguments)]
fn extract_events_from_part(
    provider_session_id: &str,
    longhouse_session_id: &str,
    message: &OpenCodeMessageRow,
    message_data: &Value,
    part: &OpenCodePartRow,
    part_data: &Value,
    role: &str,
    source_offset: u64,
    events: &mut Vec<ParsedEvent>,
) -> Result<()> {
    let part_type = part_data.get("type").and_then(Value::as_str).unwrap_or("");
    match part_type {
        "text" => {
            let text = part_data.get("text").and_then(Value::as_str).unwrap_or("");
            if text.trim().is_empty() {
                return Ok(());
            }
            if opencode_is_compaction_summary(message_data, role) {
                // The summary OpenCode's compaction agent wrote; the session
                // continues from it. Not an answer to anyone.
                events.push(ParsedEvent {
                    item: ItemFacts::compaction(opencode_summary_compaction(message, message_data)),
                    uuid: stable_event_uuid(provider_session_id, &part.id, "text"),
                    parent_uuid: None,
                    session_id: longhouse_session_id.to_string(),
                    timestamp: timestamp_from_ms(part.time_created.max(message.time_created)),
                    role: Role::System,
                    content_text: Some(text.to_string()),
                    tool_name: None,
                    tool_input_json: None,
                    tool_output_text: None,
                    tool_call_id: None,
                    source_offset,
                    raw_type: "opencode_compaction_summary".to_string(),
                    raw_line: Some(part.data.clone()),
                });
                return Ok(());
            }
            // OpenCode's `finish` on the message: `tool-calls` while the turn
            // goes on, `stop` on the answer.
            let item = if role == "assistant" {
                phase_from_stop_reason(message_data.get("finish").and_then(Value::as_str))
                    .unwrap_or_default()
            } else {
                ItemFacts::default()
            };
            // OpenCode's own text on a user message (`synthetic`: the
            // continuation after an automatic compaction, attached file
            // reads): its terminal never shows it as the person's words.
            let synthetic =
                role == "user" && part_data.get("synthetic").and_then(Value::as_bool) == Some(true);
            let role_enum = if synthetic {
                Role::System
            } else {
                event_role(role)
            };
            let content_text = if role_enum == Role::User {
                crate::pipeline::parser::strip_longhouse_continuation_wrapper(text)
                    .unwrap_or(text)
                    .to_string()
            } else {
                text.to_string()
            };
            events.push(ParsedEvent {
                item,
                uuid: stable_event_uuid(provider_session_id, &part.id, "text"),
                parent_uuid: None,
                session_id: longhouse_session_id.to_string(),
                timestamp: timestamp_from_ms(part.time_created.max(message.time_created)),
                role: role_enum,
                content_text: Some(content_text),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset,
                raw_type: format!("opencode_{part_type}"),
                raw_line: Some(part.data.clone()),
            });
        }
        "tool" => {
            let tool_name = part_data
                .get("tool")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let call_id = part_data
                .get("callID")
                .and_then(Value::as_str)
                .map(str::to_string);
            let state = part_data.get("state").unwrap_or(&Value::Null);
            let input = state.get("input").and_then(raw_value_from_json);
            events.push(ParsedEvent {
                item: description_intent(Some(&tool_name), state.get("input")),
                uuid: stable_event_uuid(provider_session_id, &part.id, "tool_call"),
                parent_uuid: None,
                session_id: longhouse_session_id.to_string(),
                timestamp: timestamp_from_ms(part.time_created.max(message.time_created)),
                role: Role::Assistant,
                content_text: None,
                tool_name: Some(tool_name),
                tool_input_json: input,
                tool_output_text: None,
                tool_call_id: call_id.clone(),
                source_offset,
                raw_type: "opencode_tool_call".to_string(),
                raw_line: Some(part.data.clone()),
            });
            if let Some(output) = tool_output_text(state) {
                events.push(ParsedEvent {
                    item: Default::default(),
                    uuid: stable_event_uuid(provider_session_id, &part.id, "tool_result"),
                    parent_uuid: None,
                    session_id: longhouse_session_id.to_string(),
                    timestamp: timestamp_from_ms(part.time_updated.max(part.time_created)),
                    role: Role::Tool,
                    content_text: None,
                    tool_name: None,
                    tool_input_json: None,
                    tool_output_text: Some(output),
                    tool_call_id: call_id,
                    source_offset: source_offset.saturating_add(1),
                    raw_type: "opencode_tool_result".to_string(),
                    raw_line: None,
                });
            }
        }
        "file" => {
            if let Some(text) = file_part_text(part_data) {
                events.push(ParsedEvent {
                    item: Default::default(),
                    uuid: stable_event_uuid(provider_session_id, &part.id, "file"),
                    parent_uuid: None,
                    session_id: longhouse_session_id.to_string(),
                    timestamp: timestamp_from_ms(part.time_created.max(message.time_created)),
                    role: event_role(role),
                    content_text: Some(text),
                    tool_name: None,
                    tool_input_json: None,
                    tool_output_text: None,
                    tool_call_id: None,
                    source_offset,
                    raw_type: "opencode_file".to_string(),
                    raw_line: None,
                });
            }
        }
        "patch" => {
            if let Some(text) = patch_part_text(part_data) {
                events.push(ParsedEvent {
                    item: Default::default(),
                    uuid: stable_event_uuid(provider_session_id, &part.id, "patch"),
                    parent_uuid: None,
                    session_id: longhouse_session_id.to_string(),
                    timestamp: timestamp_from_ms(part.time_created.max(message.time_created)),
                    role: event_role(role),
                    content_text: Some(text),
                    tool_name: None,
                    tool_input_json: None,
                    tool_output_text: None,
                    tool_call_id: None,
                    source_offset,
                    raw_type: "opencode_patch".to_string(),
                    raw_line: None,
                });
            }
        }
        "reasoning" => {
            let text = part_data
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                return Ok(());
            }
            events.push(ParsedEvent {
                item: ItemFacts::reasoning(Visibility::Full),
                uuid: stable_event_uuid(provider_session_id, &part.id, "reasoning"),
                parent_uuid: None,
                session_id: longhouse_session_id.to_string(),
                timestamp: timestamp_from_ms(part.time_created.max(message.time_created)),
                role: Role::System,
                content_text: Some(text.to_string()),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset,
                raw_type: "opencode_reasoning".to_string(),
                raw_line: Some(part.data.clone()),
            });
        }
        "step-start" | "step-finish" => {}
        "compaction" => {
            // The marker on the message that asked for a compaction (`auto`
            // when OpenCode hit its context limit, else `/compact`). It has
            // no text; the summary follows as its own message.
            let mut facts = CompactionFacts::new(message.id.as_str(), CompactionPart::Marker);
            facts.trigger = part_data
                .get("auto")
                .and_then(Value::as_bool)
                .map(|auto| if auto { "auto" } else { "manual" }.to_string());
            events.push(ParsedEvent {
                item: ItemFacts::compaction(facts),
                uuid: stable_event_uuid(provider_session_id, &part.id, "compaction"),
                parent_uuid: None,
                session_id: longhouse_session_id.to_string(),
                timestamp: timestamp_from_ms(part.time_created.max(message.time_created)),
                role: Role::System,
                content_text: Some("Conversation compacted".to_string()),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset,
                raw_type: "opencode_compaction".to_string(),
                raw_line: Some(part.data.clone()),
            });
        }
        _ => {
            // OpenCode adds part types independently of the message schema.
            // Preserve a future textual part as conservative system context;
            // silently dropping it makes provider drift look like a clean
            // transcript, while guessing assistant/user would invent role.
            let text = part_data
                .get("text")
                .and_then(Value::as_str)
                .or_else(|| part_data.get("content").and_then(Value::as_str))
                .unwrap_or("");
            if text.trim().is_empty() {
                return Ok(());
            }
            events.push(ParsedEvent {
                item: Default::default(),
                uuid: stable_event_uuid(provider_session_id, &part.id, "unknown_text"),
                parent_uuid: None,
                session_id: longhouse_session_id.to_string(),
                timestamp: timestamp_from_ms(part.time_created.max(message.time_created)),
                role: Role::System,
                content_text: Some(text.to_string()),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset,
                raw_type: format!("opencode_unknown_{part_type}"),
                raw_line: Some(part.data.clone()),
            });
        }
    }
    Ok(())
}

fn event_role(role: &str) -> Role {
    match role {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "system" | "developer" => Role::System,
        "tool" => Role::Tool,
        _ => Role::System,
    }
}

fn file_part_text(part_data: &Value) -> Option<String> {
    let label = part_data
        .pointer("/source/text/value")
        .and_then(Value::as_str)
        .or_else(|| part_data.get("filename").and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("file");
    let filename = part_data
        .get("filename")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let mime = part_data
        .get("mime")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let mut details = Vec::new();
    if let Some(filename) = filename {
        if filename != label {
            details.push(filename.to_string());
        }
    }
    if let Some(mime) = mime {
        details.push(mime.to_string());
    }

    if details.is_empty() {
        Some(format!("Attached file: {label}"))
    } else {
        Some(format!("Attached file: {label} ({})", details.join(", ")))
    }
}

fn patch_part_text(part_data: &Value) -> Option<String> {
    let files: Vec<String> = part_data
        .get("files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect();
    if files.is_empty() {
        return None;
    }
    let shown: Vec<String> = files.iter().take(8).cloned().collect();
    let suffix = files
        .len()
        .checked_sub(shown.len())
        .filter(|remaining| *remaining > 0)
        .map(|remaining| format!(", and {remaining} more"))
        .unwrap_or_default();
    Some(format!("Patch: {}{}", shown.join(", "), suffix))
}

fn parsed_media_objects_from_redactions(
    source_offset: u64,
    original_line_sha256: &str,
    media: Vec<InlineImageRedaction>,
) -> Vec<ParsedMediaObject> {
    media
        .into_iter()
        .map(|item| ParsedMediaObject {
            source_offset,
            sha256: item.sha256,
            mime_type: item.mime_type,
            byte_size: item.byte_size,
            original_chars: item.original_chars,
            original_line_sha256: original_line_sha256.to_string(),
            bytes: item.bytes,
        })
        .collect()
}

fn source_line_part_data(part_data: &Value) -> (Value, Vec<InlineImageRedaction>) {
    let mut value = part_data.clone();
    if value.get("type").and_then(Value::as_str) != Some("file") {
        return (value, Vec::new());
    }
    let Some(object) = value.as_object_mut() else {
        return (value, Vec::new());
    };
    let Some(url) = object
        .get("url")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return (value, Vec::new());
    };
    if let Some(redaction) = redact_inline_image_data_url(&url) {
        object.insert(
            "url".to_string(),
            Value::String(redaction.placeholder.clone()),
        );
        object.insert("url_truncated".to_string(), Value::Bool(true));
        object.insert(
            "url_original_chars".to_string(),
            Value::Number(serde_json::Number::from(redaction.original_chars as u64)),
        );
        object.insert(
            "url_media_sha256".to_string(),
            Value::String(redaction.sha256.clone()),
        );
        object.insert(
            "url_media_bytes".to_string(),
            Value::Number(serde_json::Number::from(redaction.byte_size as u64)),
        );
        object.insert(
            "url_media_mime_type".to_string(),
            Value::String(redaction.mime_type.clone()),
        );
        return (value, vec![redaction]);
    }

    if url.len() <= MAX_SOURCE_FILE_URL_CHARS && !url.starts_with("data:") {
        return (value, Vec::new());
    }

    let mut preview = url
        .chars()
        .take(MAX_SOURCE_FILE_URL_CHARS)
        .collect::<String>();
    preview.push_str("...[truncated]");
    object.insert("url".to_string(), Value::String(preview));
    object.insert("url_truncated".to_string(), Value::Bool(true));
    object.insert(
        "url_original_chars".to_string(),
        Value::Number(serde_json::Number::from(url.len() as u64)),
    );
    (value, Vec::new())
}

fn project_label(session: &OpenCodeSessionRow) -> Option<String> {
    // Basename-derived candidates go through the same generic-container refusal
    // the transcript parser uses. `project_name` is OpenCode's own explicit
    // name and is trusted as-is. Without this, an OpenCode session run in
    // `.../provider-live-evidence/workspace` files itself under a project
    // literally called `workspace`, which the parser path already refuses.
    use crate::pipeline::parser::is_generic_workspace_label;
    fn project_basename(value: &str) -> Option<String> {
        let label = path_basename(value)?;
        if is_generic_workspace_label(label) {
            return None;
        }
        Some(label.to_string())
    }

    session
        .project_worktree
        .as_deref()
        .filter(|value| value.trim() != "/")
        .and_then(project_basename)
        .or_else(|| {
            session
                .project_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
        .or_else(|| session.directory.as_deref().and_then(project_basename))
        .or_else(|| session.path.as_deref().and_then(project_basename))
        .or_else(|| session.title.clone())
}

fn path_basename(path: &str) -> Option<&str> {
    Path::new(path.trim())
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn opencode_session_classification_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(root) = std::env::var_os("LONGHOUSE_OPENCODE_SESSION_METADATA_ROOT") {
        roots.push(PathBuf::from(root));
    }
    if let Ok(home) = get_longhouse_home() {
        roots.push(home.join("provider-session-metadata").join("opencode"));
        roots.push(
            home.join("provider-live-proof")
                .join("sessions")
                .join("opencode"),
        );
    }
    roots
}

#[cfg(test)]
fn opencode_session_environment_override_from_roots(
    provider_session_id: &str,
    roots: &[PathBuf],
) -> Option<String> {
    opencode_session_classification_sidecar_from_roots(provider_session_id, roots)
        .as_ref()
        .and_then(opencode_session_environment_override_from_sidecar)
}

fn opencode_session_environment_override_from_sidecar(
    sidecar: &OpenCodeSessionClassificationSidecar,
) -> Option<String> {
    let environment = sidecar.environment.as_deref()?.trim();
    if matches!(environment, "test" | "e2e") {
        return Some(environment.to_string());
    }
    None
}

fn opencode_session_classification_sidecar(
    provider_session_id: &str,
) -> Option<OpenCodeSessionClassificationSidecar> {
    opencode_session_classification_sidecar_from_roots(
        provider_session_id,
        &opencode_session_classification_roots(),
    )
}

fn opencode_session_classification_sidecar_from_roots(
    provider_session_id: &str,
    roots: &[PathBuf],
) -> Option<OpenCodeSessionClassificationSidecar> {
    for root in roots {
        let path = root.join(format!("{provider_session_id}.json"));
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(sidecar) = serde_json::from_str::<OpenCodeSessionClassificationSidecar>(&text)
        else {
            continue;
        };
        if sidecar.provider.as_deref() != Some("opencode") {
            continue;
        }
        if sidecar.provider_session_id.as_deref() != Some(provider_session_id) {
            continue;
        }
        return Some(sidecar);
    }
    None
}

fn tool_output_text(state: &Value) -> Option<String> {
    for key in ["output", "error"] {
        if let Some(value) = state.get(key) {
            if let Some(text) = value.as_str() {
                if !text.trim().is_empty() {
                    return Some(text.to_string());
                }
            } else if !value.is_null() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn raw_value_from_json(value: &Value) -> Option<Box<RawValue>> {
    if value.is_null() {
        return None;
    }
    RawValue::from_string(serde_json::to_string(value).ok()?).ok()
}

#[derive(Debug, Clone)]
struct OpenCodeTaskSpawnEvidence {
    child_provider_session_id: String,
    tool_call_id: Option<String>,
    metadata: Value,
}
#[derive(Debug, Clone)]
struct OpenCodeTaskActivityEvidence {
    child_provider_session_id: String,
    tool_call_id: Option<String>,
    kind: String,
    metadata: Value,
    occurred_at_ms: Option<i64>,
}

fn opencode_task_output_child_id(output: &str) -> Option<&str> {
    // Only a native task envelope identifies a child. The result can
    // itself quote other tasks, and bg_N job handles are reusable.
    let rest = output.trim_start().strip_prefix("<task id=\"")?;
    let (id, _) = rest.split_once('"')?;
    id.strip_prefix("ses_")
        .filter(|suffix| !suffix.is_empty() && !suffix.contains(char::is_whitespace))
        .map(|_| id)
}

fn opencode_task_spawn_evidence(part_data: &Value) -> Option<OpenCodeTaskSpawnEvidence> {
    if part_data.get("type").and_then(Value::as_str) != Some("tool")
        || part_data.get("tool").and_then(Value::as_str) != Some("task")
    {
        return None;
    }
    let state = part_data.get("state").unwrap_or(&Value::Null);
    let metadata_value = state
        .get("metadata")
        .or_else(|| part_data.get("metadata"))
        .unwrap_or(&Value::Null);
    let input = state.get("input").unwrap_or(&Value::Null);
    let child_provider_session_id =
        string_field(metadata_value, &["sessionId", "sessionID", "session_id"])
            .or_else(|| {
                state
                    .get("output")
                    .and_then(Value::as_str)
                    .and_then(opencode_task_output_child_id)
            })?
            .to_string();
    let tool_call_id = part_data
        .get("callID")
        .and_then(Value::as_str)
        .or_else(|| part_data.get("callId").and_then(Value::as_str))
        .filter(|call_id| !call_id.trim().is_empty())
        .map(str::to_string);
    let mut metadata = metadata_value.as_object().cloned().unwrap_or_default();
    if let Some(description) = string_field(input, &["description"]) {
        metadata
            .entry("description")
            .or_insert_with(|| Value::String(description.chars().take(255).collect()));
    }
    // The agent selector is native input when OpenCode does not repeat it in
    // state.metadata. Preserve the provider spelling rather than normalizing it.
    if !metadata.contains_key("agent") {
        for key in ["subagent_type", "subagentType", "agent"] {
            if let Some(value) = input.get(key) {
                metadata.insert(key.to_string(), value.clone());
                break;
            }
        }
    }
    if let Some(call_id) = tool_call_id.as_deref() {
        metadata
            .entry("callID".to_string())
            .or_insert_with(|| Value::from(call_id.to_string()));
    }
    Some(OpenCodeTaskSpawnEvidence {
        child_provider_session_id,
        tool_call_id,
        metadata: Value::Object(metadata),
    })
}
fn opencode_task_activity_evidence(part_data: &Value) -> Option<OpenCodeTaskActivityEvidence> {
    let spawn = opencode_task_spawn_evidence(part_data)?;
    let state = part_data.get("state").unwrap_or(&Value::Null);
    let kind = string_field(state, &["status"])?;
    let mut metadata = spawn.metadata.as_object().cloned().unwrap_or_default();
    metadata.insert("status".to_string(), Value::from(kind.to_string()));
    if let Some(time) = state.get("time") {
        metadata.insert("time".to_string(), time.clone());
    }
    for key in [
        "progress",
        "tokens",
        "requests",
        "toolCount",
        "currentTool",
        "error",
        "failure",
    ] {
        if let Some(value) = state.get(key) {
            metadata.insert(key.to_string(), value.clone());
        }
    }
    let terminal = matches!(
        kind,
        "completed" | "failed" | "error" | "cancelled" | "canceled"
    );
    let time_key = if terminal { "end" } else { "start" };
    let occurred_at_ms = state
        .get("time")
        .and_then(Value::as_object)
        .and_then(|time| time.get(time_key))
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
        });
    Some(OpenCodeTaskActivityEvidence {
        child_provider_session_id: spawn.child_provider_session_id,
        tool_call_id: spawn.tool_call_id,
        kind: kind.to_string(),
        metadata: Value::Object(metadata),
        occurred_at_ms,
    })
}

fn opencode_task_child_evidence(
    conn: &Connection,
    parent_provider_session_id: &str,
    child_provider_session_id: &str,
) -> Result<Option<OpenCodeTaskChildEvidence>> {
    if parent_provider_session_id.trim().is_empty()
        || child_provider_session_id.trim().is_empty()
        || parent_provider_session_id == child_provider_session_id
    {
        return Ok(None);
    }
    let parts = load_parts(conn, parent_provider_session_id)?;
    for part in parts {
        let Ok(part_data) = serde_json::from_str::<Value>(&part.data) else {
            continue;
        };
        let Some(evidence) = opencode_task_spawn_evidence(&part_data) else {
            continue;
        };
        let state = part_data.get("state").unwrap_or(&Value::Null);
        let metadata_parent = evidence
            .metadata
            .get("parentSessionId")
            .or_else(|| evidence.metadata.get("parent_session_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if metadata_parent.is_some_and(|value| value != parent_provider_session_id) {
            continue;
        }
        // Use the same identity as the parent's spawn and activity facts.
        // A different id in the output cannot bind a second child.
        if evidence.child_provider_session_id != child_provider_session_id {
            continue;
        }
        let agent = string_field(
            &evidence.metadata,
            &["agent", "subagent_type", "subagentType"],
        )
        .or_else(|| {
            state
                .get("input")
                .and_then(|input| string_field(input, &["subagent_type", "subagentType", "agent"]))
        })
        .map(str::to_string);
        return Ok(Some(OpenCodeTaskChildEvidence {
            agent,
            tool_call_id: evidence.tool_call_id,
            metadata: evidence.metadata,
        }));
    }
    Ok(None)
}

fn opencode_lineage_kind(session: &OpenCodeSessionRow, is_task_child: bool) -> Option<String> {
    if is_task_child {
        return Some("task_child".to_string());
    }
    session.parent_id.as_ref()?;
    if session
        .title
        .as_deref()
        .map(str::to_lowercase)
        .is_some_and(|title| title.contains("fork #"))
    {
        return Some("fork".to_string());
    }
    Some("unknown".to_string())
}

fn string_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(found) = value
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|found| !found.is_empty())
        {
            return Some(found);
        }
    }
    None
}

/// The event id Longhouse gives an OpenCode part's event: the send path
/// derives a user text part's (`opencode_control`), which it names itself.
pub(crate) fn stable_event_uuid(provider_session_id: &str, part_id: &str, suffix: &str) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("opencode:{provider_session_id}:{part_id}:{suffix}").as_bytes(),
    )
    .to_string()
}

fn session_fingerprint(
    conn: &Connection,
    provider_session_id: &str,
    has_agent_column: bool,
) -> Result<String> {
    let mut hash = Fnv1a64::default();
    hash.update(provider_session_id.as_bytes());

    let mut session_stmt = conn.prepare(
        r#"
        SELECT id, COALESCE(parent_id, ''), COALESCE(directory, ''), COALESCE(path, ''),
               COALESCE(title, ''), COALESCE(version, ''), time_created, time_updated
        FROM session
        WHERE id = ?1
        "#,
    )?;
    session_stmt.query_row(params![provider_session_id], |row| {
        for index in 0..6 {
            let value: String = row.get(index)?;
            hash.update_field(&value);
        }
        let time_created: i64 = row.get(6)?;
        let time_updated: i64 = row.get(7)?;
        hash.update_i64(time_created);
        hash.update_i64(time_updated);
        Ok::<(), rusqlite::Error>(())
    })?;
    if has_agent_column {
        let agent: Option<String> = conn.query_row(
            "SELECT agent FROM session WHERE id = ?1",
            params![provider_session_id],
            |row| row.get(0),
        )?;
        hash.update_field(agent.as_deref().unwrap_or(""));
    }

    let mut message_stmt = conn.prepare(
        r#"
        SELECT id, time_created, time_updated, data
        FROM message
        WHERE session_id = ?1
        ORDER BY id ASC
        "#,
    )?;
    let messages = message_stmt.query_map(params![provider_session_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    for row in messages {
        let (id, time_created, time_updated, data) = row?;
        hash.update_field(&id);
        hash.update_i64(time_created);
        hash.update_i64(time_updated);
        hash.update_field(&data);
    }

    let mut part_stmt = conn.prepare(
        r#"
        SELECT id, message_id, time_created, time_updated, data
        FROM part
        WHERE session_id = ?1
        ORDER BY id ASC
        "#,
    )?;
    let parts = part_stmt.query_map(params![provider_session_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    for row in parts {
        let (id, message_id, time_created, time_updated, data) = row?;
        hash.update_field(&id);
        hash.update_field(&message_id);
        hash.update_i64(time_created);
        hash.update_i64(time_updated);
        hash.update_field(&data);
    }

    Ok(format!("{:016x}", hash.finish()))
}

fn opencode_session_version(conn: &Connection, provider_session_id: &str) -> Result<Option<u64>> {
    let version_ms = conn.query_row(
        r#"
            SELECT MAX(
                s.time_updated,
                COALESCE((SELECT MAX(m.time_updated) FROM message m WHERE m.session_id = s.id), 0),
                COALESCE((SELECT MAX(p.time_updated) FROM part p WHERE p.session_id = s.id), 0)
            )
            FROM session s
            WHERE s.id = ?1
            "#,
        params![provider_session_id],
        |row| row.get::<_, Option<i64>>(0),
    )?;
    Ok(version_ms.map(version_from_ms))
}

#[derive(Debug)]
struct Fnv1a64(u64);

impl Default for Fnv1a64 {
    fn default() -> Self {
        Self(0xcbf29ce484222325)
    }
}

impl Fnv1a64 {
    fn update(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }

    fn update_field(&mut self, value: &str) {
        self.update(&(value.len() as u64).to_le_bytes());
        self.update(value.as_bytes());
    }

    fn update_i64(&mut self, value: i64) {
        self.update(&value.to_le_bytes());
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

fn source_offset_for_part(part: &OpenCodePartRow, part_index: usize) -> u64 {
    let base = part.time_created.max(0) as u64;
    base.saturating_mul(SOURCE_OFFSET_SCALE).saturating_add(
        (part_index as u64)
            .min((SOURCE_OFFSET_SCALE - 2) / 2)
            .saturating_mul(2),
    )
}

fn version_from_ms(ms: i64) -> u64 {
    (ms.max(0) as u64)
        .saturating_mul(SOURCE_OFFSET_SCALE)
        .saturating_add(SOURCE_OFFSET_SCALE - 1)
}

fn timestamp_from_ms(ms: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms)
        .single()
        .unwrap_or(DateTime::UNIX_EPOCH)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;
    use base64::{engine::general_purpose, Engine as _};

    // Poison-tolerant on purpose: every mutation under this lock is made through an
    // RAII guard whose Drop restores the previous value, and Drop runs while unwinding.
    // So a panicking test leaves the environment clean, and the poison flag carries no
    // information -- it only converts one real failure into a wall of PoisonError noise
    // from every other test that shares the lock.

    struct EnvGuard {
        key: &'static str,
        previous: Option<OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            if let Some(previous) = self.previous.as_ref() {
                std::env::set_var(self.key, previous);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }

    fn create_fixture_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE session (
                id text PRIMARY KEY,
                project_id text NOT NULL,
                parent_id text,
                directory text,
                path text,
                title text,
                version text,
                time_created integer NOT NULL,
                time_updated integer NOT NULL
            );
            CREATE TABLE project (
                id text PRIMARY KEY,
                worktree text NOT NULL,
                name text
            );
            CREATE TABLE message (
                id text PRIMARY KEY,
                session_id text NOT NULL,
                time_created integer NOT NULL,
                time_updated integer NOT NULL,
                data text NOT NULL
            );
            CREATE TABLE part (
                id text PRIMARY KEY,
                message_id text NOT NULL,
                session_id text NOT NULL,
                time_created integer NOT NULL,
                time_updated integer NOT NULL,
                data text NOT NULL
            );
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project (id, worktree, name) VALUES (?1, ?2, NULL)",
            params!["proj_longhouse", "/Users/davidrose/git/zerg/longhouse"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session (id, project_id, parent_id, directory, path, title, version, time_created, time_updated)
             VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                "ses_test",
                "proj_longhouse",
                "/Users/davidrose/git/zerg/longhouse",
                "Users/davidrose/git/zerg/longhouse",
                "Longhouse work",
                "1.15.7",
                1_779_000_000_000_i64,
                1_779_000_001_000_i64,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "msg_user",
                "ses_test",
                1_779_000_000_010_i64,
                1_779_000_000_020_i64,
                r#"{"role":"user"}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "prt_user",
                "msg_user",
                "ses_test",
                1_779_000_000_011_i64,
                1_779_000_000_011_i64,
                r#"{"type":"text","text":"hello OpenCode"}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "msg_assistant",
                "ses_test",
                1_779_000_000_100_i64,
                1_779_000_001_000_i64,
                r#"{"role":"assistant"}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "prt_tool",
                "msg_assistant",
                "ses_test",
                1_779_000_000_110_i64,
                1_779_000_000_190_i64,
                r#"{"type":"tool","tool":"bash","callID":"call_1","state":{"status":"completed","input":{"command":"pwd"},"output":"/tmp\n"}}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "prt_text",
                "msg_assistant",
                "ses_test",
                1_779_000_000_200_i64,
                1_779_000_000_300_i64,
                r#"{"type":"text","text":"done"}"#,
            ],
        )
        .unwrap();
    }

    fn stream_now_ms() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    fn record_kinds_and_ids(stream: &OpenCodeStream) -> Vec<(String, String)> {
        stream
            .records
            .iter()
            .map(|record| {
                let value: Value = serde_json::from_slice(record).unwrap();
                let id = value
                    .get("part_id")
                    .or_else(|| value.get("message_id"))
                    .or_else(|| value.get("provider_session_id"))
                    .and_then(Value::as_str)
                    .unwrap()
                    .to_string();
                (value["kind"].as_str().unwrap().to_string(), id)
            })
            .collect()
    }

    #[test]
    fn stream_preserves_exact_database_strings_in_stable_record_order() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("opencode.db");
        create_fixture_db(&db_path);
        let first = opencode_session_stream(&db_path, "ses_test", stream_now_ms()).unwrap();
        let second = opencode_session_stream(&db_path, "ses_test", stream_now_ms()).unwrap();
        assert_eq!(first.revision(), second.revision());
        assert_eq!(first.records, second.records);
        assert!(String::from_utf8(first.records[0].clone())
            .unwrap()
            .contains("\"kind\":\"session\""));
        assert!(first.records.iter().skip(1).any(|record| {
            String::from_utf8_lossy(record)
                .contains("{\\\"type\\\":\\\"text\\\",\\\"text\\\":\\\"hello OpenCode\\\"}")
        }));
    }

    #[test]
    fn stream_leads_with_the_session_and_orders_rows_by_when_they_settled() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("opencode.db");
        create_fixture_db(&db_path);
        let stream = opencode_session_stream(&db_path, "ses_test", stream_now_ms()).unwrap();
        // A user message settles when it is written; a tool call or answer when
        // its last write lands; an assistant message with no completion time to
        // read is taken at its last write.
        let order: Vec<String> = record_kinds_and_ids(&stream)
            .into_iter()
            .map(|(kind, id)| format!("{kind}:{id}"))
            .collect();
        assert_eq!(
            order,
            [
                "session:ses_test",
                "message:msg_user",
                "part:prt_user",
                "part:prt_tool",
                "part:prt_text",
                "message:msg_assistant",
            ]
        );
    }

    #[test]
    fn the_revision_chain_survives_appends_and_notices_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("opencode.db");
        create_fixture_db(&db_path);
        let now = stream_now_ms();
        let before = opencode_session_stream(&db_path, "ses_test", now).unwrap();
        let stored = before.revision();
        assert_eq!(before.continuing_revision(Some(&stored)), stored);
        assert_eq!(before.continuing_revision(None), stored);

        let provider = Connection::open(&db_path).unwrap();
        // Nobody owns these: the session row's write time and OpenCode version,
        // the project row, and a message's diff summary or write time.
        provider
            .execute(
                "UPDATE session SET version = '9.9', time_updated = time_updated + 5",
                [],
            )
            .unwrap();
        provider
            .execute("UPDATE project SET worktree = '/elsewhere'", [])
            .unwrap();
        provider
            .execute(
                "UPDATE message SET time_updated = time_updated + 5, data = '{\"role\":\"user\",\"summary\":{\"diffs\":[]}}' WHERE id = 'msg_user'",
                [],
            )
            .unwrap();
        let touched = opencode_session_stream(&db_path, "ses_test", now).unwrap();
        assert_eq!(touched.revision(), stored);

        // A row that settles after the others is an append: the old chain still
        // holds, and the epoch may now vouch for one record more.
        provider
            .execute(
                "INSERT INTO part VALUES ('prt_late', 'msg_assistant', 'ses_test', 1779000002000, 1779000002000, '{\"type\":\"text\",\"text\":\"later\"}')",
                [],
            )
            .unwrap();
        let appended = opencode_session_stream(&db_path, "ses_test", now).unwrap();
        assert_eq!(appended.records.len(), before.records.len() + 1);
        assert_eq!(appended.continuing_revision(Some(&stored)), stored);
        assert_ne!(appended.revision(), stored);
        let extended = appended.revision();
        assert_eq!(appended.continuing_revision(Some(&extended)), extended);

        // A settled row that changes ends it, and so does one that vanishes or
        // one that turns up before the end of the stream.
        provider
            .execute(
                "UPDATE part SET data = '{\"type\":\"text\",\"text\":\"done!\"}', time_updated = 1779000000301 WHERE id = 'prt_text'",
                [],
            )
            .unwrap();
        let rewritten = opencode_session_stream(&db_path, "ses_test", now).unwrap();
        assert_eq!(
            rewritten.continuing_revision(Some(&extended)),
            rewritten.revision()
        );
        assert_ne!(rewritten.revision(), extended);

        provider
            .execute("DELETE FROM part WHERE id = 'prt_late'", [])
            .unwrap();
        let shrunk = opencode_session_stream(&db_path, "ses_test", now).unwrap();
        assert_eq!(
            shrunk.continuing_revision(Some(&extended)),
            shrunk.revision()
        );

        // An epoch from before stream revisions vouches for nothing.
        assert_eq!(
            before.continuing_revision(Some(&"a".repeat(64))),
            before.revision()
        );
    }

    #[test]
    fn a_renamed_session_ends_its_epoch() {
        // OpenCode names a session after its first exchange, and the session
        // record is the only place the archive keeps the name.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("opencode.db");
        create_fixture_db(&db_path);
        let now = stream_now_ms();
        let before = opencode_session_stream(&db_path, "ses_test", now).unwrap();
        let stored = before.revision();
        Connection::open(&db_path)
            .unwrap()
            .execute("UPDATE session SET title = 'Fix the shipper'", [])
            .unwrap();
        let after = opencode_session_stream(&db_path, "ses_test", now).unwrap();
        assert_eq!(after.records.len(), before.records.len());
        assert_ne!(after.continuing_revision(Some(&stored)), stored);
        assert_eq!(after.continuing_revision(Some(&stored)), after.revision());
    }

    #[test]
    fn a_shared_project_is_not_a_fact_about_its_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("opencode.db");
        create_fixture_db(&db_path);
        let provider = Connection::open(&db_path).unwrap();
        provider
            .execute("INSERT INTO project (id, worktree, name) VALUES ('global', '/private/tmp/agents/oc-research/ws', NULL)", [])
            .unwrap();
        provider
            .execute("UPDATE session SET project_id = 'global'", [])
            .unwrap();

        let stream = opencode_session_stream(&db_path, "ses_test", stream_now_ms()).unwrap();
        let session: Value = serde_json::from_slice(&stream.records[0]).unwrap();
        assert_eq!(session["project_id"], "global");
        assert!(session["project_worktree"].is_null());
        assert!(session["project_name"].is_null());
        // The label comes from where the session ran, not from whichever
        // process last touched the shared project.
        let parsed = parse_opencode_session(&db_path, "ses_test").unwrap();
        assert_eq!(parsed.metadata.project.as_deref(), Some("longhouse"));

        // A real repository's project is the session's own.
        provider
            .execute("UPDATE session SET project_id = 'proj_longhouse'", [])
            .unwrap();
        let stream = opencode_session_stream(&db_path, "ses_test", stream_now_ms()).unwrap();
        let session: Value = serde_json::from_slice(&stream.records[0]).unwrap();
        assert_eq!(
            session["project_worktree"],
            "/Users/davidrose/git/zerg/longhouse"
        );
    }

    #[test]
    fn rows_still_being_written_are_recognised_and_given_up_on_late() {
        let now = 1_800_000_000_000_i64;
        let in_flight = [
            r#"{"type":"tool","tool":"bash","state":{"status":"running","input":{}}}"#,
            r#"{"type":"tool","tool":"bash","state":{"status":"pending","input":{}}}"#,
            r#"{"type":"text","text":"","time":{"start":5}}"#,
            r#"{"type":"reasoning","text":"","time":{"start":5}}"#,
            // Spacing in the JSON does not change what it says.
            r#"{"type": "text", "text": "", "time": {"start": 5}}"#,
            // Another field named "end" is not the part's end time.
            r#"{"type":"text","text":"x","time":{"start":5},"other":{"end":1}}"#,
        ];
        let finished = [
            r#"{"type":"tool","tool":"bash","state":{"status":"completed","output":"still running"}}"#,
            r#"{"type":"tool","tool":"bash","state":{"status":"error"}}"#,
            r#"{"type":"text","text":"x","time":{"start":5,"end":6}}"#,
            r#"{"type":"text","text":"typed by a person"}"#,
            r#"{"type":"step-start"}"#,
            r#"{"type":"something-new","state":{"status":"running"}}"#,
            r#"not json but says "running""#,
        ];
        for data in in_flight {
            assert!(part_is_in_flight(data), "{data}");
        }
        for data in finished {
            assert!(!part_is_in_flight(data), "{data}");
        }

        let message = |data: &str, updated: i64| OpenCodeMessageRow {
            id: "msg".to_string(),
            time_created: 100,
            time_updated: updated,
            data: data.to_string(),
        };
        let settled = |settling: Settling| match settling {
            Settling::Settled(at) => Some(at),
            Settling::InFlight { .. } => None,
        };
        // A user message is finished when it is written; its diff summary comes
        // later and is not a reason to wait.
        assert_eq!(
            settled(message_settling(&message(r#"{"role":"user"}"#, now), now)),
            Some(100)
        );
        // An assistant message settles when the turn completes.
        let completed = r#"{"role":"assistant","time":{"created":110,"completed":190}}"#;
        assert_eq!(
            settled(message_settling(&message(completed, now), now)),
            Some(190)
        );
        // Mid-turn it waits, until the row is old enough to be given up on.
        let mid_turn = r#"{"role":"assistant","time":{"created":110}}"#;
        assert_eq!(
            settled(message_settling(&message(mid_turn, now - 1_000), now)),
            None
        );
        assert_eq!(
            settled(message_settling(
                &message(mid_turn, now - IN_FLIGHT_STALE_MS),
                now
            )),
            Some(now - IN_FLIGHT_STALE_MS)
        );
        // A shape this code has not seen ships as it always has.
        assert_eq!(
            settled(message_settling(
                &message(r#"{"role":"assistant"}"#, 777),
                now
            )),
            Some(777)
        );
    }

    #[test]
    fn parse_opencode_session_projects_sqlite_rows_into_events() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);

        let result = parse_opencode_session(&db_path, "ses_test").unwrap();

        assert_eq!(
            result.metadata.provider_session_id.as_deref(),
            Some("ses_test")
        );
        assert_eq!(
            result.metadata.cwd.as_deref(),
            Some("/Users/davidrose/git/zerg/longhouse")
        );
        assert_eq!(result.metadata.project.as_deref(), Some("longhouse"));
        assert_eq!(result.events.len(), 4);
        assert_eq!(result.events[0].role, Role::User);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("hello OpenCode")
        );
        assert_eq!(result.events[1].tool_name.as_deref(), Some("bash"));
        assert_eq!(result.events[1].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(
            result.events[1]
                .tool_input_json
                .as_ref()
                .map(|raw| raw.get()),
            Some(r#"{"command":"pwd"}"#)
        );
        assert_eq!(result.events[2].role, Role::Tool);
        assert_eq!(result.events[2].tool_output_text.as_deref(), Some("/tmp\n"));
        assert_eq!(result.events[3].content_text.as_deref(), Some("done"));
        assert_eq!(result.source_lines.len(), 3);
        assert!(result.last_good_offset > result.events[3].source_offset);
    }

    #[test]
    fn parse_opencode_unwraps_longhouse_continuation_context() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);

        let wrapped = "<longhouse_continuation_context>\nHandoff brief from laptop\n</longhouse_continuation_context>\n<longhouse_user_message>\nContinue debugging the queue\n</longhouse_user_message>";
        let conn = Connection::open(&db_path).unwrap();
        let wrapped_json = serde_json::json!({"type": "text", "text": wrapped}).to_string();
        let updated = conn
            .execute(
                "UPDATE part SET data = ?1 WHERE data LIKE '%hello OpenCode%'",
                params![wrapped_json],
            )
            .unwrap();
        assert_eq!(updated, 1);

        let result = parse_opencode_session(&db_path, "ses_test").unwrap();
        assert_eq!(result.events[0].role, Role::User);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("Continue debugging the queue")
        );
    }

    #[test]
    fn parse_opencode_preserves_system_and_unknown_textual_parts() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);

        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "msg_system",
                "ses_test",
                1_779_000_000_050_i64,
                1_779_000_000_050_i64,
                r#"{"role":"system"}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "prt_system",
                "msg_system",
                "ses_test",
                1_779_000_000_051_i64,
                1_779_000_000_051_i64,
                r#"{"type":"text","text":"provider system context"}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "msg_future",
                "ses_test",
                1_779_000_000_350_i64,
                1_779_000_000_350_i64,
                r#"{"role":"future-role"}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "prt_future",
                "msg_future",
                "ses_test",
                1_779_000_000_351_i64,
                1_779_000_000_351_i64,
                r#"{"type":"future_text","text":"future provider context"}"#,
            ],
        )
        .unwrap();
        drop(conn);

        let result = parse_opencode_session(&db_path, "ses_test").unwrap();
        assert!(result.events.iter().any(|event| {
            event.role == Role::System
                && event.content_text.as_deref() == Some("provider system context")
        }));
        assert!(result.events.iter().any(|event| {
            event.role == Role::System
                && event.content_text.as_deref() == Some("future provider context")
                && event.raw_type == "opencode_unknown_future_text"
        }));
    }

    /// The fixture is what opencode 1.19.6 wrote for a `/compact` and an
    /// automatic compaction mid-turn (`make prove opencode/helm:compaction`).
    #[test]
    fn parse_opencode_renders_compaction_as_marker_and_summary_rows() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);

        let conn = Connection::open(&db_path).unwrap();
        let fixture: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/golden/opencode/compaction.json"
        ))
        .unwrap();
        for message in fixture["messages"].as_array().unwrap() {
            let time = message["time"].as_i64().unwrap();
            conn.execute(
                "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?1, 'ses_test', ?2, ?2, ?3)",
                params![message["id"].as_str().unwrap(), time, message["data"].to_string()],
            )
            .unwrap();
        }
        for part in fixture["parts"].as_array().unwrap() {
            let time = part["time"].as_i64().unwrap();
            conn.execute(
                "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) VALUES (?1, ?2, 'ses_test', ?3, ?3, ?4)",
                params![
                    part["id"].as_str().unwrap(),
                    part["message"].as_str().unwrap(),
                    time,
                    part["data"].to_string()
                ],
            )
            .unwrap();
        }
        drop(conn);

        let result = parse_opencode_session(&db_path, "ses_test").unwrap();
        let markers: Vec<&ParsedEvent> = result
            .events
            .iter()
            .filter(|event| event.raw_type == "opencode_compaction")
            .collect();
        let summaries: Vec<&ParsedEvent> = result
            .events
            .iter()
            .filter(|event| event.raw_type == "opencode_compaction_summary")
            .collect();
        assert_eq!(
            (markers.len(), summaries.len()),
            (2, 2),
            "one marker and one summary per compaction"
        );

        // (key, trigger, before, summary size, summary words): input plus
        // cache reads and writes of the summarising call, and its output.
        let expected = [
            ("msg_03", "manual", 151_200, 900, "about to ship"),
            ("msg_07", "auto", 61_000, 700, "ran the check command"),
        ];
        for ((marker, summary), (key, trigger, pre, size, words)) in
            markers.iter().zip(&summaries).zip(expected)
        {
            assert_eq!(marker.role, Role::System);
            let mut expected_marker = CompactionFacts::new(key, CompactionPart::Marker);
            expected_marker.trigger = Some(trigger.to_string());
            assert_eq!(marker.item, ItemFacts::compaction(expected_marker));

            assert_eq!(summary.role, Role::System);
            let mut expected_summary = CompactionFacts::new(key, CompactionPart::Summary);
            expected_summary.summary = Some(CompactionSummary::Text);
            expected_summary.pre_tokens = Some(pre);
            expected_summary.derived = vec!["pre_tokens".to_string()];
            expected_summary.summary_tokens = Some(size);
            assert_eq!(summary.item, ItemFacts::compaction(expected_summary));
            assert!(summary
                .content_text
                .as_deref()
                .is_some_and(|text| text.contains(words)));
            let fact = result
                .provider_facts
                .iter()
                .find(|fact| {
                    fact.kind == "context.compaction" && fact.source_offset == summary.source_offset
                })
                .expect("compaction fact at the summary");
            assert_eq!(
                fact.payload,
                serde_json::json!({"pre_tokens": pre, "summary_tokens": size})
            );
        }
        assert!(
            !result
                .events
                .iter()
                .any(|event| event.role == Role::Assistant
                    && event
                        .content_text
                        .as_deref()
                        .is_some_and(|text| text.contains("## Objective"))),
            "a summary is not an assistant reply"
        );

        // OpenCode's continuation after the automatic compaction is its own
        // text, which its terminal never shows as the person's.
        let continuation = result
            .events
            .iter()
            .find(|event| {
                event
                    .content_text
                    .as_deref()
                    .is_some_and(|text| text.starts_with("Continue if you have next steps"))
            })
            .expect("continuation row");
        assert_eq!(continuation.role, Role::System);
        // The fixture database already holds one earlier exchange.
        let typed: Vec<&str> = result
            .events
            .iter()
            .filter(|event| event.role == Role::User)
            .filter_map(|event| event.content_text.as_deref())
            .collect();
        assert_eq!(
            typed[typed.len() - 3..],
            ["check the queue", "run the check command", "thanks"]
        );
        assert!(!typed.iter().any(|text| text.starts_with("Continue if")));

        // Turns end after the warm-up, after /compact (OpenCode stops there),
        // after the answer that follows the automatic compaction, and at the
        // end; never at the automatic compaction's summary (OpenCode goes on).
        let part_time = |id: &str| {
            let part = fixture["parts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|part| part["id"] == id)
                .unwrap();
            timestamp_from_ms(part["time"].as_i64().unwrap())
        };
        let ends: Vec<_> = result
            .events
            .iter()
            .filter(|event| event.item.kind == Some(crate::pipeline::items::ItemKind::TurnEnd))
            .map(|event| event.timestamp)
            .filter(|at| *at >= part_time("prt_01"))
            .collect();
        assert_eq!(
            ends,
            ["prt_04", "prt_08", "prt_20", "prt_24"].map(part_time),
            "the automatic compaction's summary (prt_16) ends no turn"
        );
    }

    #[test]
    fn project_label_prefers_worktree_over_generic_opencode_path() {
        let session = OpenCodeSessionRow {
            project_id: None,
            parent_id: None,
            agent: None,
            project_worktree: Some("/Users/davidrose/git/zerg/longhouse".to_string()),
            project_name: None,
            directory: Some("/Users/davidrose/git/zerg/longhouse".to_string()),
            path: Some("/private/tmp/opencode/workspace".to_string()),
            title: Some("OpenCode work".to_string()),
            version: None,
            time_created: 1_779_000_000_000_i64,
            time_updated: 1_779_000_000_000_i64,
        };

        assert_eq!(project_label(&session).as_deref(), Some("longhouse"));
    }

    #[test]
    fn project_label_refuses_generic_container_basenames() {
        // The real corpus shape: a provider-live canary run whose every path
        // ends in `workspace`. Filing 921 of these under a project literally
        // called "workspace" is what this refusal prevents.
        let canary = OpenCodeSessionRow {
            project_id: None,
            parent_id: None,
            agent: None,
            project_worktree: Some(
                "/Users/davidrose/.longhouse/canaries/provider-live/opencode/workspace".to_string(),
            ),
            project_name: None,
            directory: Some(
                "/Users/davidrose/.longhouse/canaries/provider-live/opencode/workspace".to_string(),
            ),
            path: Some("/private/tmp/provider-live-evidence/workspace".to_string()),
            title: None,
            version: None,
            time_created: 1_779_000_000_000_i64,
            time_updated: 1_779_000_000_000_i64,
        };
        assert_eq!(project_label(&canary), None);

        // An explicit OpenCode project name is authoritative and survives even
        // when every basename around it is generic.
        let named = OpenCodeSessionRow {
            project_name: Some("g55".to_string()),
            ..canary.clone()
        };
        assert_eq!(project_label(&named).as_deref(), Some("g55"));
    }

    #[test]
    fn project_label_prefers_worktree_over_project_name() {
        let session = OpenCodeSessionRow {
            project_id: None,
            parent_id: None,
            agent: None,
            project_worktree: Some("/Users/davidrose/git/sauron/jobs".to_string()),
            project_name: Some("sauron".to_string()),
            directory: Some("/Users/davidrose/git/sauron/jobs".to_string()),
            path: Some("/private/tmp/opencode/workspace".to_string()),
            title: Some("OpenCode work".to_string()),
            version: None,
            time_created: 1_779_000_000_000_i64,
            time_updated: 1_779_000_000_000_i64,
        };

        assert_eq!(project_label(&session).as_deref(), Some("jobs"));
    }

    #[test]
    fn load_session_supports_legacy_schema_without_project_table() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE session (
                id text PRIMARY KEY,
                parent_id text,
                directory text,
                path text,
                title text,
                version text,
                time_created integer NOT NULL,
                time_updated integer NOT NULL
            );
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session (id, parent_id, directory, path, title, version, time_created, time_updated)
             VALUES (?1, NULL, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                "ses_legacy",
                "/tmp/opencode-work",
                "tmp/opencode-work",
                "Legacy OpenCode",
                "1.15.7",
                1_779_000_000_000_i64,
                1_779_000_001_000_i64,
            ],
        )
        .unwrap();

        let session = load_session(&conn, "ses_legacy").unwrap();

        assert_eq!(session.project_worktree, None);
        assert_eq!(session.directory.as_deref(), Some("/tmp/opencode-work"));
        assert_eq!(project_label(&session).as_deref(), Some("opencode-work"));
    }

    #[test]
    fn opencode_session_environment_override_uses_provider_live_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let sidecar_root = temp.path().join("sidecars");
        fs::create_dir_all(&sidecar_root).unwrap();
        fs::write(
            sidecar_root.join("ses_test.json"),
            json!({
                "artifact_kind": "provider_live_session_classification",
                "provider": "opencode",
                "provider_session_id": "ses_test",
                "environment": "test"
            })
            .to_string(),
        )
        .unwrap();

        let environment =
            opencode_session_environment_override_from_roots("ses_test", &[sidecar_root]);

        assert_eq!(environment.as_deref(), Some("test"));
    }

    #[test]
    fn opencode_session_classification_sidecar_carries_hatch_origin() {
        let temp = tempfile::tempdir().unwrap();
        let sidecar_root = temp.path().join("sidecars");
        fs::create_dir_all(&sidecar_root).unwrap();
        fs::write(
            sidecar_root.join("ses_test.json"),
            json!({
                "provider": "opencode",
                "provider_session_id": "ses_test",
                "origin_kind": "hatch_automation",
                "launch_actor": "automation",
                "launch_surface": "hatch",
                "hatch_run_id": "hatch-run-1",
                "parent_longhouse_session_id": "11111111-1111-4111-8111-111111111111",
                "parent_thread_id": "22222222-2222-4222-8222-222222222222",
                "parent_provider_session_id": "ses_parent"
            })
            .to_string(),
        )
        .unwrap();

        let sidecar =
            opencode_session_classification_sidecar_from_roots("ses_test", &[sidecar_root])
                .unwrap();

        assert_eq!(sidecar.origin_kind.as_deref(), Some("hatch_automation"));
        assert_eq!(sidecar.launch_actor.as_deref(), Some("automation"));
        assert_eq!(sidecar.launch_surface.as_deref(), Some("hatch"));
        assert_eq!(sidecar.hatch_run_id.as_deref(), Some("hatch-run-1"));
        assert_eq!(
            sidecar.parent_longhouse_session_id.as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );
        assert_eq!(
            sidecar.parent_thread_id.as_deref(),
            Some("22222222-2222-4222-8222-222222222222")
        );
        assert_eq!(
            sidecar.parent_provider_session_id.as_deref(),
            Some("ses_parent")
        );
    }

    #[test]
    fn parse_opencode_session_reads_hatch_origin_sidecar_from_metadata_root() {
        let _lock = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);
        let sidecar_root = temp.path().join("sidecars");
        fs::create_dir_all(&sidecar_root).unwrap();
        let _root = EnvGuard::set(
            "LONGHOUSE_OPENCODE_SESSION_METADATA_ROOT",
            sidecar_root.to_str().unwrap(),
        );
        fs::write(
            sidecar_root.join("ses_test.json"),
            json!({
                "provider": "opencode",
                "provider_session_id": "ses_test",
                "origin_kind": "hatch_automation",
                "launch_actor": "automation",
                "launch_surface": "hatch",
                "hatch_run_id": "hatch-run-1",
                "parent_longhouse_session_id": "11111111-1111-4111-8111-111111111111",
                "parent_thread_id": "22222222-2222-4222-8222-222222222222",
                "parent_provider_session_id": "ses_parent"
            })
            .to_string(),
        )
        .unwrap();

        let result = parse_opencode_session(&db_path, "ses_test").unwrap();

        assert_eq!(
            result.metadata.origin_kind.as_deref(),
            Some("hatch_automation")
        );
        assert_eq!(result.metadata.hatch_run_id.as_deref(), Some("hatch-run-1"));
        assert_eq!(result.metadata.launch_actor.as_deref(), Some("automation"));
        assert_eq!(result.metadata.launch_surface.as_deref(), Some("hatch"));
        assert_eq!(
            result.metadata.parent_longhouse_session_id.as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );
        assert_eq!(
            result.metadata.parent_thread_id.as_deref(),
            Some("22222222-2222-4222-8222-222222222222")
        );
        assert_eq!(
            result.metadata.parent_provider_session_id.as_deref(),
            Some("ses_parent")
        );
    }

    #[test]
    fn opencode_session_environment_override_rejects_mismatched_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let sidecar_root = temp.path().join("sidecars");
        fs::create_dir_all(&sidecar_root).unwrap();
        fs::write(
            sidecar_root.join("ses_test.json"),
            json!({
                "provider": "opencode",
                "provider_session_id": "other_session",
                "environment": "test"
            })
            .to_string(),
        )
        .unwrap();

        let environment =
            opencode_session_environment_override_from_roots("ses_test", &[sidecar_root]);

        assert_eq!(environment, None);
    }

    #[test]
    fn parse_opencode_session_projects_file_and_patch_parts() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "msg_file",
                "ses_test",
                1_779_000_000_400_i64,
                1_779_000_000_400_i64,
                r#"{"role":"user"}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "prt_file",
                "msg_file",
                "ses_test",
                1_779_000_000_401_i64,
                1_779_000_000_401_i64,
                json!({
                    "type": "file",
                    "mime": "image/png",
                    "filename": "clipboard",
                    "url": format!("data:image/png;base64,{}", "A".repeat(900)),
                    "source": {
                        "type": "file",
                        "path": "clipboard",
                        "text": {"value": "[Image 1]", "start": 0, "end": 9}
                    }
                })
                .to_string(),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "prt_patch",
                "msg_assistant",
                "ses_test",
                1_779_000_000_500_i64,
                1_779_000_000_500_i64,
                json!({
                    "type": "patch",
                    "hash": "abc123",
                    "files": ["/tmp/a.txt", "/tmp/b.txt"]
                })
                .to_string(),
            ],
        )
        .unwrap();

        let result = parse_opencode_session(&db_path, "ses_test").unwrap();
        let visible_text: Vec<&str> = result
            .events
            .iter()
            .filter_map(|event| event.content_text.as_deref())
            .collect();

        assert!(visible_text.contains(&"Attached file: [Image 1] (clipboard, image/png)"));
        assert!(visible_text.contains(&"Patch: /tmp/a.txt, /tmp/b.txt"));
        let file_source_line = result
            .source_lines
            .iter()
            .find(|line| line.raw_line.contains("\"part_id\":\"prt_file\""))
            .unwrap();
        assert!(file_source_line.raw_line.contains("\"url_truncated\":true"));
        assert!(file_source_line
            .raw_line
            .contains("\"url_original_chars\":922"));
        assert!(!file_source_line.raw_line.contains(&"A".repeat(900)));
        assert_eq!(result.media_objects.len(), 1);
        assert_eq!(
            result.media_objects[0].source_offset,
            file_source_line.source_offset
        );
        assert_eq!(result.media_objects[0].mime_type, "image/png");
        assert_eq!(result.media_objects[0].byte_size, 675);
        assert_eq!(result.media_objects[0].original_chars, 922);
        assert_eq!(result.media_objects[0].bytes, vec![0u8; 675]);
    }

    #[test]
    fn parse_opencode_large_inline_image_source_line_is_redacted() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);
        let image_bytes = vec![42u8; 1024 * 1024];
        let image_data = general_purpose::STANDARD.encode(&image_bytes);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "prt_large_file",
                "msg_user",
                "ses_test",
                1_779_000_000_401_i64,
                1_779_000_000_401_i64,
                json!({
                    "type": "file",
                    "mime": "image/png",
                    "filename": "large-screenshot",
                    "url": format!("data:image/png;base64,{image_data}"),
                    "source": {
                        "type": "file",
                        "path": "large-screenshot",
                        "text": {"value": "[Image 2]", "start": 0, "end": 9}
                    }
                })
                .to_string(),
            ],
        )
        .unwrap();

        let result = parse_opencode_session(&db_path, "ses_test").unwrap();
        let file_source_line = result
            .source_lines
            .iter()
            .find(|line| line.raw_line.contains("\"part_id\":\"prt_large_file\""))
            .unwrap();

        assert!(file_source_line
            .raw_line
            .contains("longhouse_media_ref:sha256="));
        assert!(file_source_line.raw_line.contains("\"url_truncated\":true"));
        assert!(!file_source_line.raw_line.contains(&image_data));
        assert!(
            file_source_line.raw_line.len() < 2_000,
            "redacted OpenCode source line should stay small, got {} bytes",
            file_source_line.raw_line.len()
        );
        let media = result
            .media_objects
            .iter()
            .find(|media| media.source_offset == file_source_line.source_offset)
            .unwrap();
        assert_eq!(media.mime_type, "image/png");
        assert_eq!(media.byte_size, image_bytes.len());
        assert_eq!(media.bytes, image_bytes);
    }

    #[test]
    fn open_readonly_reads_wal_database_with_writer_present() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("open code.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(
            "CREATE TABLE sample (id INTEGER PRIMARY KEY, value TEXT);
             INSERT INTO sample (value) VALUES ('committed');",
        )
        .unwrap();

        let writer = Connection::open(&db_path).unwrap();
        writer
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO sample (value) VALUES ('pending');")
            .unwrap();

        let readonly = open_readonly(&db_path).unwrap();
        let count: i64 = readonly
            .query_row("SELECT COUNT(*) FROM sample", [], |row| row.get(0))
            .unwrap();

        assert_eq!(count, 1);
    }

    #[test]
    fn list_opencode_sessions_returns_synthetic_source_keys() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);

        let sessions = list_opencode_sessions(&db_path).unwrap();

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].provider_session_id, "ses_test");
        assert!(sessions[0].source_key.ends_with("#opencode:ses_test"));
        assert!(sessions[0].version > 0);
    }

    /// The scan walks the DB session by session and reads each session's records
    /// itself; hashing every message and part of the whole page first was a second
    /// read of the corpus that nothing looked at.
    #[test]
    fn the_session_page_a_scan_walks_does_not_hash_lifetime_content() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);

        let page = list_opencode_sessions_page(&db_path, 64, 0).unwrap();

        assert_eq!(page.len(), 1);
        assert_eq!(page[0].provider_session_id, "ses_test");
        assert!(page[0].fingerprint.is_empty());
    }

    /// One database holds every session the machine ever ran, so the scope is
    /// applied per session, by the session's own creation time and folder.
    #[test]
    fn opencode_sessions_are_gated_one_by_one() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        // The fixture's session was created in May 2026 in the Longhouse folder.
        create_fixture_db(&db_path);
        let now_ms = chrono::Utc::now().timestamp_millis();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO session (id, project_id, parent_id, directory, path, title, version, time_created, time_updated)
             VALUES ('ses_new', 'proj_longhouse', NULL, '/work/new', NULL, 'new', '1', ?1, ?1)",
            params![now_ms + 60_000],
        )
        .unwrap();
        drop(conn);
        let sessions = list_opencode_sessions_page(&db_path, 64, 0).unwrap();
        let since = chrono::Utc::now();
        let scope = crate::import_scope::ImportScope::starting(since, "cli");
        let admitted: Vec<&str> = sessions
            .iter()
            .filter(|session| session.in_import_scope(&scope))
            .map(|session| session.provider_session_id.as_str())
            .collect();
        assert_eq!(admitted, vec!["ses_new"]);

        // A project opts the old session back in by the folder it ran in.
        let with_project = crate::import_scope::ImportScope {
            projects: vec![std::path::PathBuf::from("/Users/davidrose/git/zerg")],
            ..scope.clone()
        };
        let mut admitted: Vec<&str> = sessions
            .iter()
            .filter(|session| session.in_import_scope(&with_project))
            .map(|session| session.provider_session_id.as_str())
            .collect();
        admitted.sort();
        assert_eq!(admitted, vec!["ses_new", "ses_test"]);

        // Nothing restricted: both.
        let all = crate::import_scope::ImportScope::all("cli");
        assert!(sessions.iter().all(|session| session.in_import_scope(&all)));

        // A row with no creation time is not known to be new.
        let undated = OpenCodeSessionCandidate {
            created_ms: None,
            directory: None,
            ..sessions[0].clone()
        };
        assert!(!undated.in_import_scope(&scope));
    }

    #[test]
    fn session_watermarks_do_not_hash_lifetime_content() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);
        let fingerprints =
            opencode_session_fingerprints(&db_path, &["ses_test".to_string()]).unwrap();
        assert!(!fingerprints[0].is_empty());

        let before = list_opencode_session_watermarks(&db_path).unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE part
             SET time_updated = (SELECT MAX(time_updated) FROM session) + 1
             WHERE id = 'prt_text'",
            [],
        )
        .unwrap();
        drop(conn);

        let sessions = list_opencode_session_watermarks(&db_path).unwrap();

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].provider_session_id, "ses_test");
        assert!(sessions[0].version > before[0].version);
        assert!(sessions[0].fingerprint.is_empty());
    }

    #[test]
    fn opencode_session_fingerprint_includes_agent_column_when_present() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute("ALTER TABLE session ADD COLUMN agent text", [])
            .unwrap();
        conn.execute(
            "UPDATE session SET agent = ?1 WHERE id = 'ses_test'",
            ["build"],
        )
        .unwrap();

        let before = session_fingerprint(&conn, "ses_test", true).unwrap();
        conn.execute(
            "UPDATE session SET agent = ?1 WHERE id = 'ses_test'",
            ["explore"],
        )
        .unwrap();
        let after = session_fingerprint(&conn, "ses_test", true).unwrap();

        assert_ne!(before, after);
    }

    /// OpenCode's `finish` splits commentary (`tool-calls`) from the answer
    /// (`stop`); a step that finishes with `stop` ends the turn, and an aborted
    /// message ends it interrupted; bash calls state their `description`.
    #[test]
    fn opencode_items_carry_phase_reasoning_intent_and_turn_end() {
        use crate::pipeline::items::{EndReason, Phase, PhaseSource};

        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);
        let conn = Connection::open(&db_path).unwrap();
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/golden/opencode/items.json"))
                .unwrap();
        for message in fixture["messages"].as_array().unwrap() {
            let time = message["time"].as_i64().unwrap();
            conn.execute(
                "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?1, 'ses_test', ?2, ?2, ?3)",
                params![message["id"].as_str().unwrap(), time, message["data"].to_string()],
            )
            .unwrap();
        }
        for part in fixture["parts"].as_array().unwrap() {
            let time = part["time"].as_i64().unwrap();
            conn.execute(
                "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) VALUES (?1, ?2, 'ses_test', ?3, ?3, ?4)",
                params![
                    part["id"].as_str().unwrap(),
                    part["message"].as_str().unwrap(),
                    time,
                    part["data"].to_string()
                ],
            )
            .unwrap();
        }

        let result = parse_opencode_session(&db_path, "ses_test").unwrap();
        let item_of = |text: &str| {
            result
                .events
                .iter()
                .find(|event| event.content_text.as_deref() == Some(text))
                .map(|event| event.item.clone())
                .unwrap_or_else(|| panic!("no row {text}"))
        };
        assert_eq!(
            item_of("Running the suite."),
            ItemFacts::phase(Phase::Commentary, PhaseSource::Derived)
        );
        assert_eq!(
            item_of("All 42 tests pass."),
            ItemFacts::phase(Phase::Final, PhaseSource::Derived)
        );
        assert_eq!(
            item_of("The suite is the check."),
            ItemFacts::reasoning(Visibility::Full)
        );
        let items: Vec<&ItemFacts> = result.events.iter().map(|event| &event.item).collect();
        for expected in [
            ItemFacts::intent(Some("Run the test suite")),
            ItemFacts::turn_end(EndReason::Completed),
            ItemFacts::turn_end(EndReason::Interrupted),
        ] {
            assert!(items.contains(&&expected), "missing {expected:?}");
        }
        crate::pipeline::items::assert_item_snapshot(
            "tests/fixtures/golden/opencode/items.json",
            result
                .events
                .iter()
                .map(|event| {
                    serde_json::json!({
                        "role": event.role,
                        "content_text": event.content_text,
                        "tool_name": event.tool_name,
                        "item": event.item,
                    })
                })
                .collect(),
        );
        // A step that stops to call tools does not end the turn.
        assert_eq!(
            items
                .iter()
                .filter(|item| item.kind == Some(crate::pipeline::items::ItemKind::TurnEnd))
                .count(),
            2
        );
    }

    #[test]
    fn parse_opencode_session_keeps_native_parent_provider_id() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE session SET parent_id = ?1 WHERE id = 'ses_test'",
            ["ses_parent"],
        )
        .unwrap();

        let result = parse_opencode_session(&db_path, "ses_test").unwrap();

        assert_eq!(
            result.metadata.forked_from_session_id.as_deref(),
            Some("ses_parent")
        );
        assert_eq!(result.metadata.lineage_kind.as_deref(), Some("unknown"));
        assert!(!result.metadata.is_sidechain);
        assert_eq!(result.metadata.subagent_id, None);
    }

    #[test]
    fn parse_opencode_session_marks_title_fork_lineage() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE session SET parent_id = ?1, title = ?2 WHERE id = 'ses_test'",
            ["ses_parent", "Parent OpenCode work (fork #1)"],
        )
        .unwrap();

        let result = parse_opencode_session(&db_path, "ses_test").unwrap();

        assert_eq!(result.metadata.lineage_kind.as_deref(), Some("fork"));
        assert!(!result.metadata.is_sidechain);
    }

    /// OpenCode 1.19 answers an exhausted quota by setting `error` on the
    /// assistant message and writing no part. The failure still reaches the
    /// host, as a fact on that message's record.
    #[test]
    fn a_request_opencode_gave_up_on_is_an_api_error_on_its_message_record() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "msg_failed",
                "ses_test",
                1_779_000_100_000_i64,
                1_779_000_170_000_i64,
                r#"{"role":"assistant","time":{"created":1779000100000,"completed":1779000170000},"error":{"name":"APIError","data":{"message":"You exceeded your current quota, please check your plan and billing details.","statusCode":429,"isRetryable":true}}}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "msg_stopped",
                "ses_test",
                1_779_000_200_000_i64,
                1_779_000_210_000_i64,
                r#"{"role":"assistant","time":{"created":1779000200000,"completed":1779000210000},"error":{"name":"MessageAbortedError","data":{"message":"Aborted"}}}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "msg_answered",
                "ses_test",
                1_779_000_300_000_i64,
                1_779_000_301_000_i64,
                r#"{"role":"assistant","modelID":"mock-model","time":{"created":1779000300000,"completed":1779000301000},"finish":"stop"}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "prt_finish",
                "msg_answered",
                "ses_test",
                1_779_000_300_900_i64,
                1_779_000_301_000_i64,
                r#"{"reason":"stop","type":"step-finish","tokens":{"total":40,"input":32,"output":8,"reasoning":0,"cache":{"write":0,"read":0}},"cost":0}"#,
            ],
        )
        .unwrap();
        drop(conn);

        let result = parse_opencode_session(&db_path, "ses_test").unwrap();
        let errors: Vec<_> = result
            .provider_facts
            .iter()
            .filter(|fact| fact.kind == "step.api_error")
            .collect();
        assert_eq!(
            errors.len(),
            1,
            "a stop the user asked for is not a failure"
        );
        assert_eq!(
            errors[0].payload,
            json!({
                "error": "You exceeded your current quota, please check your plan and billing details.",
                "error_type": "APIError",
                "status_code": 429,
                "terminal": true,
            })
        );
        assert_eq!(errors[0].at, timestamp_from_ms(1_779_000_170_000));
        let usage: Vec<_> = result
            .provider_facts
            .iter()
            .filter(|fact| fact.kind == "step.usage")
            .map(|fact| fact.payload.clone())
            .collect();
        assert_eq!(
            usage,
            vec![json!({
                "output_tokens": 8,
                "input_tokens": 32,
                "cache_read_input_tokens": 0,
                "cache_creation_input_tokens": 0,
                "thinking_tokens": 0,
                "context_tokens": 32,
                "model": "mock-model",
            })],
            "the step that answered after the failure reports its tokens"
        );

        // Shipped, the fact rides the message's own record.
        let stream = opencode_session_stream(&db_path, "ses_test", stream_now_ms()).unwrap();
        let parse = parse_opencode_stream(&db_path, &stream).unwrap();
        let ordinal = stream.message_ordinals["msg_failed"];
        let source_ordinals: Vec<(u64, u64)> = parse
            .result
            .source_lines
            .iter()
            .zip(&parse.line_ordinals)
            .map(|(line, ordinal)| (line.source_offset, *ordinal))
            .chain(parse.fact_ordinals.iter().copied())
            .collect();
        let shipped = crate::normalize::opencode::opencode_provider_facts_for_range(
            &parse.result,
            &source_ordinals,
            0,
            stream.records.len() as u64,
        )
        .unwrap();
        let shipped_errors: Vec<_> = shipped
            .iter()
            .filter(|fact| fact.kind == "step.api_error")
            .map(|fact| fact.source_position)
            .collect();
        assert_eq!(shipped_errors, vec![ordinal]);
    }

    /// A stop kills the running tool, then OpenCode finishes the message with
    /// `MessageAbortedError`. The tool's row often ships before that write, so
    /// the turn's end must ride the message's own record: reading it off the
    /// last part lost it for every stopped tool call (OpenCode 1.19.6).
    #[test]
    fn a_stopped_turn_ends_interrupted_even_when_its_last_part_shipped_first() {
        use crate::pipeline::items::{EndReason, ItemKind};

        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);
        let conn = Connection::open(&db_path).unwrap();
        let created = 1_779_000_100_000_i64;
        let write_message = |updated: i64, data: &str| {
            conn.execute(
                "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES ('msg_stopped', 'ses_test', ?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET time_updated = excluded.time_updated, data = excluded.data",
                params![created, updated, data],
            )
            .unwrap();
        };
        write_message(
            created,
            r#"{"role":"assistant","time":{"created":1779000100000}}"#,
        );
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) VALUES ('prt_stopped_tool', 'msg_stopped', 'ses_test', ?1, ?2, ?3)",
            params![
                created + 400,
                created + 1_600,
                r#"{"type":"tool","tool":"bash","callID":"call_1","state":{"status":"completed","input":{"command":"sleep 60"},"output":"User aborted the command","time":{"start":1779000100400,"end":1779000101598}}}"#,
            ],
        )
        .unwrap();

        // The first envelope takes the tool while its message is in flight.
        let tool_shipped = opencode_session_stream(&db_path, "ses_test", created + 1_601).unwrap();
        assert!(tool_shipped.part_ordinals.contains_key("prt_stopped_tool"));
        assert!(!tool_shipped.message_ordinals.contains_key("msg_stopped"));
        let first_end = tool_shipped.records.len() as u64;

        write_message(
            created + 1_602,
            r#"{"role":"assistant","time":{"created":1779000100000,"completed":1779000101602},"error":{"name":"MessageAbortedError","data":{"message":"Aborted"}}}"#,
        );
        let stream = opencode_session_stream(&db_path, "ses_test", created + 1_700).unwrap();
        let end = stream.records.len() as u64;
        assert_eq!(stream.message_ordinals["msg_stopped"], first_end);

        let laptop = parse_opencode_stream(&db_path, &stream).unwrap();
        let witness = stream.capture_witness(&laptop.context, first_end, end);
        let records: Vec<(u64, Vec<u8>)> = stream
            .records
            .iter()
            .enumerate()
            .map(|(ordinal, bytes)| (ordinal as u64, bytes.clone()))
            .collect();
        let host = parse_opencode_records(&records, first_end, end, witness).unwrap();
        for (side, parse) in [("laptop", &laptop), ("host", &host)] {
            let lines: Vec<(u64, u64)> = parse
                .result
                .source_lines
                .iter()
                .zip(&parse.line_ordinals)
                .map(|(line, ordinal)| (line.source_offset, *ordinal))
                .collect();
            let rendered = crate::normalize::render::opencode_render_records_for_range(
                &parse.result,
                &lines,
                &parse.fact_ordinals,
                first_end,
                end,
            )
            .unwrap();
            let ends: Vec<_> = rendered
                .iter()
                .map(|record| (record.item.clone(), record.source_position))
                .collect();
            assert_eq!(
                ends,
                vec![(ItemFacts::turn_end(EndReason::Interrupted), first_end)],
                "{side} renders the stop in the message's envelope"
            );
        }
        // The host serves the turn's end from the fact, not the row.
        let ends: Vec<_> = laptop
            .result
            .provider_facts
            .iter()
            .filter(|fact| fact.kind == "turn.end" && fact.at >= timestamp_from_ms(created))
            .map(|fact| (fact.payload["outcome"].clone(), fact.source_offset))
            .collect();
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0].0, json!("interrupted"));
        assert!(laptop.fact_ordinals.contains(&(ends[0].1, first_end)));
        // Read whole, the end follows the tool's rows and comes once.
        let whole = parse_opencode_session(&db_path, "ses_test").unwrap();
        let last = whole.events.last().unwrap();
        assert_eq!(last.item, ItemFacts::turn_end(EndReason::Interrupted));
        assert_eq!(
            whole
                .events
                .iter()
                .filter(|event| event.item.kind == Some(ItemKind::TurnEnd)
                    && event.timestamp >= timestamp_from_ms(created))
                .count(),
            1
        );
    }

    /// After a failed request, the turns that follow ship and rebuild on a
    /// host like any other: the failure's fact never blocks a later envelope.
    #[test]
    fn rows_after_a_failed_request_ship_and_rebuild_in_later_envelopes() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);
        let conn = Connection::open(&db_path).unwrap();
        let insert_message = |id: &str, created: i64, data: &str| {
            conn.execute(
                "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?1, 'ses_test', ?2, ?2, ?3)",
                params![id, created, data],
            )
            .unwrap();
        };
        insert_message(
            "msg_failed",
            1_779_000_100_000,
            r#"{"role":"assistant","time":{"created":1779000100000,"completed":1779000170000},"error":{"name":"APIError","data":{"message":"quota","statusCode":429}}}"#,
        );
        let first = opencode_session_stream(&db_path, "ses_test", stream_now_ms()).unwrap();
        let first_end = first.records.len() as u64;
        insert_message(
            "msg_again",
            1_779_000_200_000,
            r#"{"role":"user","time":{"created":1779000200000}}"#,
        );
        insert_message(
            "msg_answer",
            1_779_000_201_000,
            r#"{"role":"assistant","modelID":"mock-model","time":{"created":1779000201000,"completed":1779000202000},"finish":"stop"}"#,
        );
        for (id, message, created, data) in [
            (
                "prt_after_again",
                "msg_again",
                1_779_000_200_001_i64,
                r#"{"type":"text","text":"are you back"}"#,
            ),
            (
                "prt_after_text",
                "msg_answer",
                1_779_000_201_500_i64,
                r#"{"type":"text","text":"yes"}"#,
            ),
            (
                "prt_after_finish",
                "msg_answer",
                1_779_000_201_900_i64,
                r#"{"reason":"stop","type":"step-finish","tokens":{"input":32,"output":8,"reasoning":0,"cache":{"write":0,"read":0}}}"#,
            ),
        ] {
            conn.execute(
                "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) VALUES (?1, ?2, 'ses_test', ?3, ?3, ?4)",
                params![id, message, created, data],
            )
            .unwrap();
        }
        drop(conn);

        let stream = opencode_session_stream(&db_path, "ses_test", stream_now_ms()).unwrap();
        let end = stream.records.len() as u64;
        for (start, end) in [(0, first_end), (first_end, end)] {
            let laptop = parse_opencode_stream(&db_path, &stream).unwrap();
            let laptop_lines: Vec<(u64, u64)> = laptop
                .result
                .source_lines
                .iter()
                .zip(&laptop.line_ordinals)
                .map(|(line, ordinal)| (line.source_offset, *ordinal))
                .collect();
            let ordinals: Vec<(u64, u64)> = laptop_lines
                .iter()
                .copied()
                .chain(laptop.fact_ordinals.iter().copied())
                .collect();
            // The laptop renders every envelope it ships; its parse holds the
            // failed message's fact in every later envelope too.
            let laptop_rendered = crate::normalize::render::opencode_render_records_for_range(
                &laptop.result,
                &laptop_lines,
                &laptop.fact_ordinals,
                start,
                end,
            )
            .unwrap();
            if start == first_end {
                let laptop_rendered = serde_json::to_string(&laptop_rendered).unwrap();
                assert!(
                    laptop_rendered.contains("are you back") && laptop_rendered.contains("\"yes\""),
                    "the laptop renders the turn after the failure: {laptop_rendered}"
                );
            }
            crate::normalize::opencode::opencode_provider_facts_for_range(
                &laptop.result,
                &ordinals,
                start,
                end,
            )
            .unwrap_or_else(|error| panic!("laptop facts for {start}..{end}: {error:#}"));

            let witness = stream.capture_witness(&laptop.context, start, end);
            let records: Vec<(u64, Vec<u8>)> = stream
                .records
                .iter()
                .enumerate()
                .take(end as usize)
                .map(|(ordinal, bytes)| (ordinal as u64, bytes.clone()))
                .collect();
            let host = parse_opencode_records(&records, start, end, witness)
                .unwrap_or_else(|error| panic!("host parse for {start}..{end}: {error:#}"));
            let host_lines: Vec<(u64, u64)> = host
                .result
                .source_lines
                .iter()
                .zip(&host.line_ordinals)
                .map(|(line, ordinal)| (line.source_offset, *ordinal))
                .collect();
            let host_ordinals: Vec<(u64, u64)> = host_lines
                .iter()
                .copied()
                .chain(host.fact_ordinals.iter().copied())
                .collect();
            crate::normalize::opencode::opencode_provider_facts_for_range(
                &host.result,
                &host_ordinals,
                start,
                end,
            )
            .unwrap_or_else(|error| panic!("host facts for {start}..{end}: {error:#}"));
            let rendered = crate::normalize::render::opencode_render_records_for_range(
                &host.result,
                &host_lines,
                &host.fact_ordinals,
                start,
                end,
            )
            .unwrap_or_else(|error| panic!("host render for {start}..{end}: {error:#}"));
            if start == first_end {
                // The turn after the failure renders in its own envelope.
                let rendered = serde_json::to_string(&rendered).unwrap();
                assert!(
                    rendered.contains("are you back") && rendered.contains("\"yes\""),
                    "the turn after the failure renders: {rendered}"
                );
            }
        }
    }

    /// OpenCode writes an automatic compaction's marker part before the
    /// compaction call finishes, so a live laptop can ship the marker in one
    /// envelope and the summary's finished step in the next. The host rebuild
    /// of the second envelope still knows the compaction was automatic and
    /// renders exactly what the laptop did: no turn end at the summary.
    #[test]
    fn host_rebuild_keeps_an_automatic_compaction_whose_marker_shipped_earlier() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);
        let fixture: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/golden/opencode/compaction.json"
        ))
        .unwrap();
        let insert = |messages: &[String], parts: &[String]| {
            let conn = Connection::open(&db_path).unwrap();
            for message in fixture["messages"].as_array().unwrap() {
                if !messages.iter().any(|id| message["id"] == id.as_str()) {
                    continue;
                }
                let time = message["time"].as_i64().unwrap();
                conn.execute(
                    "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?1, 'ses_test', ?2, ?2, ?3)",
                    params![message["id"].as_str().unwrap(), time, message["data"].to_string()],
                )
                .unwrap();
            }
            for part in fixture["parts"].as_array().unwrap() {
                if !parts.iter().any(|id| part["id"] == id.as_str()) {
                    continue;
                }
                let time = part["time"].as_i64().unwrap();
                conn.execute(
                    "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) VALUES (?1, ?2, 'ses_test', ?3, ?3, ?4)",
                    params![
                        part["id"].as_str().unwrap(),
                        part["message"].as_str().unwrap(),
                        time,
                        part["data"].to_string()
                    ],
                )
                .unwrap();
            }
        };
        let ids = |prefix: &str, range: std::ops::RangeInclusive<u32>| -> Vec<String> {
            range.map(|n| format!("{prefix}_{n:02}")).collect()
        };
        // The first envelope ends with the automatic compaction's marker.
        let (messages, parts) = (ids("msg", 1..=7), ids("prt", 1..=13));
        insert(&messages, &parts);
        let first = opencode_session_stream(&db_path, "ses_test", stream_now_ms()).unwrap();
        let first_end = first.records.len() as u64;
        let (messages, parts) = (ids("msg", 8..=12), ids("prt", 14..=24));
        insert(&messages, &parts);

        let stream = opencode_session_stream(&db_path, "ses_test", stream_now_ms()).unwrap();
        let end = stream.records.len() as u64;
        assert!(first_end > 0 && first_end < end);
        let laptop = parse_opencode_stream(&db_path, &stream).unwrap();
        let laptop_lines: Vec<(u64, u64)> = laptop
            .result
            .source_lines
            .iter()
            .zip(&laptop.line_ordinals)
            .map(|(line, ordinal)| (line.source_offset, *ordinal))
            .collect();
        let records: Vec<(u64, Vec<u8>)> = stream
            .records
            .iter()
            .enumerate()
            .take(end as usize)
            .map(|(ordinal, bytes)| (ordinal as u64, bytes.clone()))
            .collect();
        let witness = stream.capture_witness(&laptop.context, first_end, end);
        let host = parse_opencode_records(&records, first_end, end, witness).unwrap();
        let host_lines: Vec<(u64, u64)> = host
            .result
            .source_lines
            .iter()
            .zip(&host.line_ordinals)
            .map(|(line, ordinal)| (line.source_offset, *ordinal))
            .collect();
        let laptop_rendered = crate::normalize::render::opencode_render_records_for_range(
            &laptop.result,
            &laptop_lines,
            &laptop.fact_ordinals,
            first_end,
            end,
        )
        .unwrap();
        let host_rendered = crate::normalize::render::opencode_render_records_for_range(
            &host.result,
            &host_lines,
            &host.fact_ordinals,
            first_end,
            end,
        )
        .unwrap();
        let turn_ends = |result: &ParseResult| {
            result
                .events
                .iter()
                .filter(|event| event.raw_type == "opencode_turn_end")
                .count()
        };
        // prt_20 and prt_24 end turns in the second envelope; prt_16 (the
        // automatic compaction's summary) does not.
        assert_eq!(turn_ends(&host.result), 2, "host turn ends");
        assert_eq!(
            serde_json::to_value(&host_rendered).unwrap(),
            serde_json::to_value(&laptop_rendered).unwrap(),
            "the host rebuild renders what the laptop rendered"
        );
    }

    #[test]
    fn parse_opencode_session_marks_task_child_sidechain_from_parent_tool_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute("ALTER TABLE session ADD COLUMN agent text", [])
            .unwrap();
        conn.execute(
            "UPDATE session SET parent_id = ?1, agent = ?2 WHERE id = 'ses_test'",
            params!["ses_parent", "explore"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session (id, project_id, parent_id, directory, path, title, version, time_created, time_updated, agent)
             VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                "ses_parent",
                "proj_longhouse",
                "/Users/davidrose/git/zerg/longhouse",
                "Users/davidrose/git/zerg/longhouse",
                "Parent OpenCode work",
                "1.15.7",
                1_779_000_000_000_i64,
                1_779_000_001_000_i64,
                "build",
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "msg_parent_task",
                "ses_parent",
                1_779_000_000_050_i64,
                1_779_000_000_060_i64,
                r#"{"role":"assistant"}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "prt_parent_task",
                "msg_parent_task",
                "ses_parent",
                1_779_000_000_051_i64,
                1_779_000_000_061_i64,
                json!({
                    "type": "tool",
                    "callID": "call_task",
                    "tool": "task",
                    "state": {
                        "status": "completed",
                        "input": {
                            "prompt": "inspect parser",
                            "description": "Inspect parser",
                            "subagent_type": "explore"
                        },
                        "title": "Inspect parser",
                        "metadata": {
                            "parentSessionId": "ses_parent",
                            "sessionId": "ses_test",
                            "background": true,
                            "jobId": "ses_test"
                        },
                        "output": "<task id=\"ses_test\" state=\"completed\">done</task>",
                        "time": {"start": 1_779_000_000_051_i64, "end": 1_779_000_000_061_i64}
                    }
                })
                .to_string(),
            ],
        )
        .unwrap();

        let result = parse_opencode_session(&db_path, "ses_test").unwrap();

        assert!(result.metadata.is_sidechain);
        assert_eq!(result.metadata.lineage_kind.as_deref(), Some("task_child"));
        assert_eq!(
            result.metadata.forked_from_session_id.as_deref(),
            Some("ses_parent")
        );
        assert_eq!(result.metadata.subagent_id.as_deref(), Some("explore"));
        assert_eq!(
            result.metadata.attribution_agent.as_deref(),
            Some("explore")
        );
        assert_eq!(
            result.metadata.subagent_tool_use_id.as_deref(),
            Some("call_task")
        );
        let parent_result = parse_opencode_session(&db_path, "ses_parent").unwrap();
        let spawn_fact = parent_result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "delegation.spawn")
            .expect("parent task evidence emits a spawn fact");
        let metadata = &spawn_fact.payload["children"][0]["metadata"];
        assert_eq!(metadata["description"], "Inspect parser");
        assert!(metadata.get("prompt").is_none());
        assert_eq!(
            spawn_fact
                .payload
                .get("children")
                .and_then(Value::as_array)
                .and_then(|children| children.first())
                .and_then(|child| child.get("provider_session_id"))
                .and_then(Value::as_str),
            Some("ses_test")
        );
        assert_eq!(
            spawn_fact
                .payload
                .get("children")
                .and_then(Value::as_array)
                .and_then(|children| children.first())
                .and_then(|child| child.get("metadata"))
                .and_then(|metadata| metadata.get("background"))
                .and_then(Value::as_bool),
            Some(true)
        );
        let activity_fact = parent_result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "delegation.activity")
            .expect("parent task status emits an activity fact");
        assert_eq!(activity_fact.payload["provider_session_id"], "ses_test");
        assert_eq!(activity_fact.payload["kind"], "completed");
        assert_eq!(activity_fact.payload["event_id"], "prt_parent_task");
        assert_eq!(activity_fact.payload["parent_tool_call_id"], "call_task");
        assert_eq!(
            activity_fact.payload["occurred_at_ms"],
            1_779_000_000_061_i64
        );
        assert_eq!(activity_fact.payload["metadata"]["status"], "completed");
        assert_eq!(
            activity_fact.payload["metadata"]["time"]["end"],
            1_779_000_000_061_i64
        );
        assert_eq!(activity_fact.payload["metadata"]["background"], true);
        assert_eq!(activity_fact.payload["metadata"]["jobId"], "ses_test");
    }
    #[test]
    fn delegation_opencode_task_ids_and_activity_follow_provider_evidence() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/golden/opencode/task_orchestration_shape_fixture.json"
        ))
        .unwrap();
        for part in fixture["parent"]["parts"].as_array().unwrap() {
            let evidence = opencode_task_activity_evidence(&part["data"]).unwrap();
            assert_eq!(evidence.child_provider_session_id, "ses_child_native");
            assert_eq!(evidence.kind, part["data"]["state"]["status"]);
            assert_eq!(evidence.tool_call_id.as_deref(), Some("call_task_native"));
        }
        assert!(
            opencode_task_spawn_evidence(&fixture["no_link_negative"]["part"]["data"]).is_none()
        );
        for output in [
            r#"<task id="bg_7">Done</task>"#,
            r#"Example: <task id="ses_other">"#,
        ] {
            assert!(opencode_task_output_child_id(output).is_none());
        }
    }

    #[test]
    fn opencode_task_activity_preserves_failure_and_rejects_reusable_job_id() {
        let failed = json!({
            "type": "tool",
            "tool": "task",
            "callID": "call_failed",
            "state": {
                "status": "failed",
                "metadata": {
                    "parentSessionId": "ses_parent",
                    "sessionId": "ses_child",
                    "background": true,
                    "jobId": "bg_1"
                },
                "time": {
                    "start": 1_779_000_000_100_i64,
                    "end": 1_779_000_000_250_i64
                },
                "progress": {"completed": 3, "total": 9},
                "error": {"code": "provider_failed"}
            }
        });
        let evidence =
            opencode_task_activity_evidence(&failed).expect("native child status is linked");
        assert_eq!(evidence.child_provider_session_id, "ses_child");
        assert_eq!(evidence.kind, "failed");
        assert_eq!(evidence.tool_call_id.as_deref(), Some("call_failed"));
        assert_eq!(evidence.occurred_at_ms, Some(1_779_000_000_250_i64));
        assert_eq!(evidence.metadata["status"], "failed");
        assert_eq!(evidence.metadata["jobId"], "bg_1");
        assert_eq!(evidence.metadata["progress"]["completed"], 3);
        assert_eq!(evidence.metadata["error"]["code"], "provider_failed");

        // OpenCode reuses bg_N slots. A job handle without sessionId or a
        // provider task output id is not a child identity and emits nothing.
        let unlinked = json!({
            "type": "tool",
            "tool": "task",
            "callID": "call_unlinked",
            "state": {
                "status": "running",
                "metadata": {
                    "parentSessionId": "ses_parent",
                    "background": true,
                    "jobId": "bg_1"
                },
                "time": {"start": 1_779_000_000_300_i64}
            }
        });
        assert!(opencode_task_activity_evidence(&unlinked).is_none());
        assert!(opencode_task_spawn_evidence(&unlinked).is_none());
    }

    #[test]
    fn blank_native_call_id_does_not_create_a_tool_edge() {
        let part = json!({
            "type": "tool",
            "tool": "task",
            "callID": "  ",
            "state": {
                "status": "completed",
                "metadata": {"sessionId": "ses_child"},
                "output": "<task id=\"ses_child\" state=\"completed\">done</task>"
            }
        });
        let evidence = opencode_task_spawn_evidence(&part).expect("child session evidence");
        assert_eq!(evidence.tool_call_id, None);
        assert!(!evidence
            .metadata
            .as_object()
            .unwrap()
            .contains_key("callID"));
    }

    #[test]
    fn self_parent_provider_id_is_not_task_lineage() {
        let parent = "ses_test";
        let child = "ses_test";
        assert!(opencode_task_child_evidence(
            &Connection::open_in_memory().unwrap(),
            parent,
            child
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn mismatched_parent_claim_cannot_cross_opencode_scope() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE part (
                id text PRIMARY KEY,
                message_id text NOT NULL,
                session_id text NOT NULL,
                time_created integer NOT NULL,
                time_updated integer NOT NULL,
                data text NOT NULL
            );",
        )
        .unwrap();
        let task = json!({
            "type": "tool",
            "tool": "task",
            "callID": "call-cross-scope",
            "state": {
                "status": "completed",
                "metadata": {
                    "parentSessionId": "ses_other_parent",
                    "sessionId": "ses_child"
                },
                "output": "<task id=\"ses_child\" state=\"completed\">done</task>"
            }
        });
        conn.execute(
            "INSERT INTO part
             (id, message_id, session_id, time_created, time_updated, data)
             VALUES ('part-cross-scope', 'message-cross-scope', 'ses_parent',
                     1, 2, ?1)",
            [task.to_string()],
        )
        .unwrap();

        assert!(
            opencode_task_child_evidence(&conn, "ses_parent", "ses_child")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn output_only_child_id_survives_late_metadata_arrival() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE part (
                id text PRIMARY KEY,
                message_id text NOT NULL,
                session_id text NOT NULL,
                time_created integer NOT NULL,
                time_updated integer NOT NULL,
                data text NOT NULL
            );",
        )
        .unwrap();
        let task = json!({
            "type": "tool",
            "tool": "task",
            "callID": "call-late-child",
            "state": {
                "status": "completed",
                "metadata": {},
                "output": "<task id=\"ses_late_child\" state=\"completed\">done</task>"
            }
        });
        conn.execute(
            "INSERT INTO part
             (id, message_id, session_id, time_created, time_updated, data)
             VALUES ('part-late-child', 'message-late-child', 'ses_parent',
                     1, 2, ?1)",
            [task.to_string()],
        )
        .unwrap();

        let evidence = opencode_task_child_evidence(&conn, "ses_parent", "ses_late_child")
            .unwrap()
            .expect("completed output identifies the child");
        assert_eq!(evidence.tool_call_id.as_deref(), Some("call-late-child"));

        // Once metadata arrives it wins over a conflicting id in the output.
        let mut updated = task;
        updated["state"]["metadata"]["sessionId"] = json!("ses_other");
        conn.execute("UPDATE part SET data = ?1", [updated.to_string()])
            .unwrap();
        assert!(
            opencode_task_child_evidence(&conn, "ses_parent", "ses_late_child")
                .unwrap()
                .is_none()
        );
        assert!(
            opencode_task_child_evidence(&conn, "ses_parent", "ses_other")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn source_offsets_leave_room_for_tool_result_events() {
        let first = OpenCodePartRow {
            id: "prt_1".to_string(),
            message_id: "msg_1".to_string(),
            time_created: 1_779_000_000_110_i64,
            time_updated: 1_779_000_000_190_i64,
            data: "{}".to_string(),
            index: 0,
        };
        let second = OpenCodePartRow {
            id: "prt_2".to_string(),
            message_id: "msg_1".to_string(),
            time_created: 1_779_000_000_110_i64,
            time_updated: 1_779_000_000_191_i64,
            data: "{}".to_string(),
            index: 1,
        };

        let first_offset = source_offset_for_part(&first, 0);
        let first_result_offset = first_offset + 1;
        let second_offset = source_offset_for_part(&second, 1);

        assert!(first_result_offset < second_offset);
    }

    /// A scan asks about every session in the database, and each ask used to
    /// read and parse every managed-state file on the machine.
    #[test]
    fn asking_about_many_sessions_reads_the_managed_state_once() {
        let temp = tempfile::tempdir().unwrap();
        let state_root = temp.path().join("managed-local").join("opencode");
        std::fs::create_dir_all(&state_root).unwrap();
        let state_file = state_root.join("state.json");
        let write_state = |native_id: &str| {
            std::fs::write(
                &state_file,
                serde_json::json!({
                    "schema_version": 1,
                    "provider": "opencode",
                    "longhouse_session_id": "11111111-1111-4111-8111-111111111111",
                    "opencode_session_id": native_id,
                })
                .to_string(),
            )
            .unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&state_file)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
                .unwrap();
        };
        write_state("ses_native");

        let before = crate::dir_cache::FILES_PARSED.with(|parsed| parsed.get());
        for index in 0..5 {
            assert_eq!(
                managed_longhouse_session_id_for_opencode_from_roots(
                    &format!("ses_other_{index}"),
                    std::slice::from_ref(&state_root)
                ),
                None
            );
        }
        assert!(managed_longhouse_session_id_for_opencode_from_roots(
            "ses_native",
            std::slice::from_ref(&state_root)
        )
        .is_some());
        assert_eq!(
            crate::dir_cache::FILES_PARSED.with(|parsed| parsed.get()) - before,
            1,
            "the managed state was re-read"
        );

        // A state file that now names a different session is read again.
        write_state("ses_renamed");
        assert!(managed_longhouse_session_id_for_opencode_from_roots(
            "ses_native",
            std::slice::from_ref(&state_root)
        )
        .is_none());
        assert!(
            managed_longhouse_session_id_for_opencode_from_roots("ses_renamed", &[state_root])
                .is_some()
        );
    }

    #[test]
    fn managed_state_maps_native_opencode_id_to_longhouse_session_id() {
        let temp = tempfile::tempdir().unwrap();
        let state_root = temp.path().join("managed-local").join("opencode");
        std::fs::create_dir_all(&state_root).unwrap();
        let longhouse_session_id = "11111111-1111-4111-8111-111111111111";
        std::fs::write(
            state_root.join("11111111-1111-4111-8111-111111111111.state.json"),
            serde_json::json!({
                "schema_version": 1,
                "provider": "opencode",
                "longhouse_session_id": longhouse_session_id,
                "opencode_session_id": "ses_native",
                "phase": "idle"
            })
            .to_string(),
        )
        .unwrap();

        assert_eq!(
            managed_longhouse_session_id_for_opencode_from_roots("ses_native", &[state_root])
                .as_deref(),
            Some(longhouse_session_id)
        );
    }

    #[test]
    fn managed_server_state_maps_provider_session_id_to_longhouse_session_id() {
        let temp = tempfile::tempdir().unwrap();
        let state_root = temp.path().join("managed-local").join("opencode-server");
        std::fs::create_dir_all(&state_root).unwrap();
        let longhouse_session_id = "22222222-2222-4222-8222-222222222222";
        std::fs::write(
            state_root.join("22222222-2222-4222-8222-222222222222.json"),
            serde_json::json!({
                "schema_version": 1,
                "session_id": longhouse_session_id,
                "provider_session_id": "ses_native_server",
                "previous_provider_session_ids": ["ses_before_reset"],
                "server_url": "http://127.0.0.1:12345",
                "pid": 12345,
                "cwd": "/tmp/project",
                "started_at": "2026-06-23T12:00:00Z",
                "updated_at": "2026-06-23T12:00:01Z"
            })
            .to_string(),
        )
        .unwrap();

        assert_eq!(
            managed_longhouse_session_id_for_opencode_from_roots(
                "ses_native_server",
                std::slice::from_ref(&state_root),
            )
            .as_deref(),
            Some(longhouse_session_id)
        );
        assert_eq!(
            managed_longhouse_session_id_for_opencode_from_roots(
                "ses_before_reset",
                std::slice::from_ref(&state_root),
            )
            .as_deref(),
            Some(longhouse_session_id)
        );
    }

    #[test]
    fn fresh_top_level_session_waits_for_matching_managed_server_event() {
        let temp = tempfile::tempdir().unwrap();
        let state_root = temp.path().join("states");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            state_root.join("managed.json"),
            serde_json::json!({
                "session_id": "22222222-2222-4222-8222-222222222222",
                "provider_session_id": "ses_before_reset",
                "pid": std::process::id(),
                "cwd": workspace,
            })
            .to_string(),
        )
        .unwrap();
        let now = Utc::now();
        let metadata = SessionMetadata {
            provider_session_id: Some("ses_after_reset".to_string()),
            cwd: Some(workspace.to_string_lossy().into_owned()),
            started_at: Some(now),
            ..Default::default()
        };

        assert!(managed_binding_may_be_pending_from_roots(
            &metadata,
            std::slice::from_ref(&state_root),
            now
        ));
        let old = SessionMetadata {
            started_at: Some(now - chrono::Duration::seconds(6)),
            ..metadata
        };
        assert!(!managed_binding_may_be_pending_from_roots(
            &old,
            std::slice::from_ref(&state_root),
            now
        ));
    }

    #[test]
    fn parse_opencode_todowrite_emits_session_checklist_fact() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT, vcs TEXT, name TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, slug TEXT, directory TEXT, path TEXT, title TEXT, version TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project VALUES ('p1', '/tmp/proj', 'git', 'proj', 1779200000000, 1779200000000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session VALUES ('ses_chk_1', 'p1', NULL, 'chk', '/tmp/proj', '/tmp/proj', 'Checklist', '1.0', 1779200000000, 1779200002000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES ('msg_c1', 'ses_chk_1', 1779200000000, 1779200002000, ?)",
            [serde_json::json!({"role": "assistant"}).to_string()],
        )
        .unwrap();
        let part_json = serde_json::json!({
            "type": "tool",
            "tool": "todowrite",
            "callID": "tooluse_todo_1",
            "state": {
                "status": "completed",
                "input": {
                    "todos": [
                        { "content": "Inspect schema", "status": "completed", "priority": "high" },
                        { "content": "Ship UI", "status": "in_progress", "priority": "high" }
                    ]
                }
            }
        })
        .to_string();
        conn.execute(
            "INSERT INTO part VALUES ('prt_c1', 'msg_c1', 'ses_chk_1', 1779200001000, 1779200001000, ?)",
            [part_json],
        )
        .unwrap();
        drop(conn);

        let parsed = parse_opencode_session(&db_path, "ses_chk_1").unwrap();
        let checklist_facts: Vec<_> = parsed
            .provider_facts
            .iter()
            .filter(|f| f.kind == "session.checklist")
            .collect();
        assert_eq!(checklist_facts.len(), 1);
        assert_eq!(checklist_facts[0].payload["op"], "replace");
        assert_eq!(checklist_facts[0].payload["provider_tool"], "todowrite");
        assert_eq!(
            checklist_facts[0].payload["items"][0]["title"],
            "Inspect schema"
        );
        assert_eq!(
            checklist_facts[0].payload["items"][0]["status"],
            "completed"
        );
        assert_eq!(checklist_facts[0].payload["items"][1]["title"], "Ship UI");
        assert_eq!(
            checklist_facts[0].payload["items"][1]["status"],
            "in_progress"
        );
    }

    #[test]
    fn a_malformed_opencode_part_is_passed_over_and_the_session_still_parses() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("opencode.db");
        create_fixture_db(&db_path);
        let before = parse_opencode_session(&db_path, "ses_test").unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
             VALUES ('prt_broken', 'msg_user', 'ses_test', 1779000000012, 1779000000012, '{\"type\":\"text\",\"text\":')",
            [],
        )
        .unwrap();
        drop(conn);

        let after = parse_opencode_session(&db_path, "ses_test").unwrap();
        assert_eq!(
            after
                .events
                .iter()
                .map(|event| event.content_text.clone())
                .collect::<Vec<_>>(),
            before
                .events
                .iter()
                .map(|event| event.content_text.clone())
                .collect::<Vec<_>>()
        );
    }
}
