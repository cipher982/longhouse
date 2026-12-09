//! Workspace/git metadata resolution, per-line metadata collection, and compaction/steer events.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::value::RawValue;
use serde_json::Value;
use uuid::Uuid;

use super::codex::codex_payload_parentage;
use super::content::parse_timestamp;
use super::raw::{NativeFlavor, RawLine};
use super::{carried_clock, observed_clock, ParsedEvent, Role, SessionMetadata};
use crate::pipeline::source::Witness;

// ---------------------------------------------------------------------------
// Git repo detection
// ---------------------------------------------------------------------------

/// Walk up from `cwd` to find the nearest Git directory. Worktrees store a
/// `.git` pointer file rather than a directory, so resolve that pointer to the
/// per-worktree Git directory before returning.
fn find_git_dir(cwd: &Path) -> Option<std::path::PathBuf> {
    let mut dir = cwd;
    loop {
        let candidate = dir.join(".git");
        if candidate.is_dir() {
            return Some(candidate);
        }
        if candidate.is_file() {
            let pointer = std::fs::read_to_string(&candidate).ok()?;
            let raw_git_dir = pointer.trim().strip_prefix("gitdir:")?.trim();
            let git_dir = Path::new(raw_git_dir);
            return Some(if git_dir.is_absolute() {
                git_dir.to_path_buf()
            } else {
                dir.join(git_dir)
            });
        }
        dir = dir.parent()?;
    }
}

/// Resolve the shared Git directory for a linked worktree. Its `commondir`
/// points back to the repository's canonical `.git` directory, which owns the
/// remote config and gives all worktrees the same repository identity.
fn find_common_git_dir(git_dir: &Path) -> std::path::PathBuf {
    let Ok(raw_common_dir) = std::fs::read_to_string(git_dir.join("commondir")) else {
        return git_dir.to_path_buf();
    };
    let common_dir = Path::new(raw_common_dir.trim());
    let resolved = if common_dir.is_absolute() {
        common_dir.to_path_buf()
    } else {
        git_dir.join(common_dir)
    };
    resolved.canonicalize().unwrap_or(resolved)
}

/// Parse the `url` of the `[remote "origin"]` section from a `.git/config` file.
fn read_git_remote_url(git_config: &std::path::Path) -> Option<String> {
    let content = std::fs::read_to_string(git_config).ok()?;
    let mut in_origin = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_origin = trimmed == r#"[remote "origin"]"#;
            continue;
        }
        if in_origin {
            if let Some(rest) = trimmed.strip_prefix("url") {
                if let Some(url) = rest.trim_start().strip_prefix('=') {
                    return Some(url.trim().to_string());
                }
            }
        }
    }
    None
}

/// Resolve `git_repo` (remote origin URL) and the canonical `project` name
/// (git root folder name) from a working directory path.
///
/// Returns `(project, git_repo)` — either may be `None`.
///
/// Providers that keep their working directory outside the transcript stream
/// (Cursor's sibling `meta.json`, Antigravity's conversation store) recover the
/// cwd from their own sidecar and then call this, so that every provider lands
/// on one project derivation instead of growing a parallel one.
pub fn resolve_git_info(cwd: &Path) -> (Option<String>, Option<String>) {
    let git_dir = match find_git_dir(cwd) {
        Some(d) => d,
        None => {
            // No git repo — fall back to cwd basename, but do not promote
            // generic temp workspace directories into report-level projects.
            let project = project_from_cwd_basename(cwd);
            return (project, None);
        }
    };

    let common_git_dir = find_common_git_dir(&git_dir);

    // git root = parent of the canonical/shared .git directory
    let git_root = common_git_dir.parent().unwrap_or(cwd);
    let project = git_root
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string());

    // Read remote URL from .git/config
    let git_repo = read_git_remote_url(&common_git_dir.join("config"));

    (project, git_repo)
}

/// Directory basenames that name a container, not a project.
///
/// Providers and the provider factory run sessions inside generic scratch
/// directories (`.../workspace`, `/run/lhq/sandbox-home/c/w`). Promoting that
/// basename to a project name files unrelated sessions under one invented
/// project, so every attribution path refuses it rather than each path growing
/// its own rule. This is a heuristic over basenames — the durable fix is for
/// ephemeral run directories to carry no project at all.
pub fn is_generic_workspace_label(label: &str) -> bool {
    matches!(label.trim(), "" | "workspace" | "ws" | "w")
}

fn project_from_cwd_basename(cwd: &Path) -> Option<String> {
    // A session started in the home directory is not a session about a project
    // called after the user. Antigravity resolves eight of its sessions to
    // `$HOME`, and "davidrose" is not a project.
    if std::env::var_os("HOME")
        .map(PathBuf::from)
        .is_some_and(|home| home == cwd)
    {
        return None;
    }
    let label = cwd.file_name().and_then(|s| s.to_str())?.trim();
    if is_generic_workspace_label(label) {
        return None;
    }
    Some(label.to_string())
}

// ---------------------------------------------------------------------------
// Shared extraction logic
// ---------------------------------------------------------------------------

/// Resolve `project` and `git_repo` once every record has been read.
///
/// Providers that never write a working directory into the transcript get one
/// last chance here, from their own sidecars, before the session is filed with
/// no project at all. Recovery feeds `metadata.cwd` and then goes through the
/// same `resolve_git_info` every other provider uses, so there is one project
/// derivation rather than one per provider.
pub(super) fn finalize_workspace_metadata(metadata: &mut SessionMetadata, witness: &dyn Witness) {
    if metadata.cwd.is_none() {
        if let Some(workspace) = witness.workspace() {
            metadata.cwd = Some(workspace.cwd);
            if metadata.project.is_none() {
                metadata.project = workspace.project;
            }
            if metadata.git_repo.is_none() {
                metadata.git_repo = workspace.git_repo;
            }
        }
    }

    let Some(ref cwd) = metadata.cwd else {
        return;
    };
    let (project, git_repo) = witness.git_info(cwd);
    metadata.project = project;
    // Only use disk-resolved git_repo if the transcript or a sidecar already
    // provided one (e.g. Codex carries it in session_meta).
    if metadata.git_repo.is_none() {
        metadata.git_repo = git_repo;
    }
}

pub(super) fn collect_metadata(
    obj: &RawLine,
    meta: &mut SessionMetadata,
    min_ts: &mut Option<DateTime<Utc>>,
    max_ts: &mut Option<DateTime<Utc>>,
    native_flavor: Option<NativeFlavor>,
) {
    // Pi's first line is the only durable provider-thread identity. Keep it
    // separate from Longhouse's session UUID while still using it to replace
    // filename-derived identity during full and incremental parses.
    if obj.r#type.as_deref() == Some("session") {
        if let Some(id) = obj.id.as_deref().filter(|id| !id.trim().is_empty()) {
            if meta.provider_session_id.is_none() {
                meta.provider_session_id = Some(id.to_string());
            }
            if meta.session_id.is_empty() {
                if native_flavor == Some(NativeFlavor::Omp) {
                    // OMP ids are opaque provider identifiers. The Longhouse
                    // UUID is assigned once by the source-aware entrypoint.
                } else if Uuid::parse_str(id).is_ok() {
                    meta.session_id = id.to_string();
                }
            }
        }
        if meta.cwd.is_none() {
            meta.cwd = obj.cwd.clone();
        }
    }

    // Claude metadata fields: track dynamic cwd and git_branch across lines.
    // Root sessions ignore inline isSidechain:true rows, while sidechain files
    // (where the transcript itself is a sidechain) still track updates.
    let accept_dynamic_claude_meta = meta.is_sidechain || !obj.is_sidechain.unwrap_or(false);
    if let Some(ref cwd) = obj.cwd {
        if !cwd.trim().is_empty() && (accept_dynamic_claude_meta || meta.cwd.is_none()) {
            meta.cwd = Some(cwd.clone());
        }
    }
    if let Some(ref branch) = obj.git_branch {
        if let Some(normalized) = normalize_git_branch(branch) {
            if accept_dynamic_claude_meta || meta.git_branch.is_none() {
                meta.git_branch = Some(normalized);
            }
        }
    }
    if meta.version.is_none() {
        if let Some(ref ver) = obj.version {
            meta.version = Some(ver.clone());
        }
    }

    // Codex session_meta: extract cwd, version, session_id, and git info from payload
    if obj.r#type.as_deref() == Some("session_meta") {
        if let Some(ref payload) = obj.payload {
            if meta.cwd.is_none() {
                if let Some(ref cwd) = payload.cwd {
                    meta.cwd = Some(cwd.clone());
                }
            }
            if meta.version.is_none() {
                if let Some(ref ver) = payload.cli_version {
                    meta.version = Some(ver.clone());
                }
            }
            // Codex's session_meta payload id is the provider-native identity for
            // this rollout. In a native child payload.session_id points back to
            // the parent, so never use that shared tree pointer as the child's
            // provider alias.
            if meta.provider_session_id.is_none() {
                if let Some(id) = payload
                    .id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                {
                    meta.provider_session_id = Some(id.to_string());
                }
            }
            // Override session_id with the canonical one from session_meta
            if meta.session_id.is_empty() {
                if let Some(ref id) = payload.id {
                    if Uuid::parse_str(id).is_ok() {
                        meta.session_id = id.clone();
                    }
                }
            }
            if meta.forked_from_session_id.is_none() {
                let parentage = codex_payload_parentage(payload);
                if let Some(parent_thread_id) = parentage.forked_from_session_id {
                    meta.forked_from_session_id = Some(parent_thread_id);
                }
                if parentage.is_sidechain {
                    meta.is_sidechain = true;
                }
                if meta.subagent_depth.is_none() {
                    meta.subagent_depth = parentage.subagent_depth;
                }
                if meta.subagent_name.is_none() {
                    meta.subagent_name = parentage.subagent_name;
                }
            }
            // Extract git branch and remote URL directly from session_meta.
            // These are authoritative — no need to read .git/config from disk.
            if let Some(ref git) = payload.git {
                if meta.git_branch.is_none() {
                    if let Some(ref branch) = git.branch {
                        meta.git_branch = normalize_git_branch(branch);
                    }
                }
                if meta.git_repo.is_none() {
                    if let Some(ref url) = git.repository_url {
                        meta.git_repo = Some(url.clone());
                    }
                }
            }
        }
    }

    // Once-true-stays-true: any line with isSidechain:true marks the whole session
    if obj.is_sidechain == Some(true) {
        meta.is_sidechain = true;
        if meta.forked_from_session_id.is_none() {
            if let Some(parent_session_id) = obj
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|candidate| Uuid::parse_str(candidate).is_ok())
            {
                meta.forked_from_session_id = Some(parent_session_id.to_string());
            }
        }
        if meta.subagent_id.is_none() {
            if let Some(agent_id) = obj
                .agent_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                meta.subagent_id = Some(agent_id.to_string());
            }
        }
        if meta.subagent_prompt_id.is_none() {
            if let Some(prompt_id) = obj
                .prompt_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                meta.subagent_prompt_id = Some(prompt_id.to_string());
            }
        }
    }

    // Workflow attribution lives on assistant lines, independent of the
    // isSidechain gate above. First non-empty value wins for the session.
    if meta.attribution_agent.is_none() {
        if let Some(agent) = obj
            .attribution_agent
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            meta.attribution_agent = Some(agent.to_string());
        }
    }
    if meta.attribution_skill.is_none() {
        if let Some(skill) = obj
            .attribution_skill
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            meta.attribution_skill = Some(skill.to_string());
        }
    }

    if let Some(ts) = obj
        .timestamp
        .as_deref()
        .or(obj.created_at.as_deref())
        .and_then(parse_timestamp)
    {
        match min_ts {
            Some(ref existing) if ts < *existing => *min_ts = Some(ts),
            None => *min_ts = Some(ts),
            _ => {}
        }
        match max_ts {
            Some(ref existing) if ts > *existing => *max_ts = Some(ts),
            None => *max_ts = Some(ts),
            _ => {}
        }
    }
}

fn normalize_git_branch(branch: &str) -> Option<String> {
    let trimmed = branch.trim();

    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("HEAD") {
        return None;
    }
    Some(trimmed.to_string())
}
pub(super) fn extract_compaction_metadata_event(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
) -> Option<ParsedEvent> {
    let event_type = obj.r#type.as_deref().unwrap_or("");

    match event_type {
        "summary" => {
            let mut content = obj
                .summary
                .clone()
                .or_else(|| {
                    obj.content
                        .as_ref()
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "Conversation compacted".to_string());
            if content.trim().is_empty() {
                content = "Conversation compacted".to_string();
            }
            Some(ParsedEvent {
                item: Default::default(),
                parent_uuid: None,
                uuid: obj
                    .uuid
                    .clone()
                    .unwrap_or_else(|| format!("meta-summary-{}", line_offset)),
                session_id: session_id.to_string(),
                timestamp: metadata_timestamp(obj),
                role: Role::System,
                content_text: Some(content),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset: line_offset,
                raw_type: "summary".to_string(),
                raw_line: Some(raw_line.to_string()),
            })
        }
        "file-history-snapshot" => {
            let mut content = "File history snapshot".to_string();
            if let Some(ts) = obj.snapshot.as_ref().and_then(|s| s.timestamp.as_ref()) {
                if !ts.trim().is_empty() {
                    content = format!("File history snapshot ({})", ts);
                }
            }
            Some(ParsedEvent {
                item: Default::default(),
                parent_uuid: None,
                uuid: obj
                    .uuid
                    .clone()
                    .unwrap_or_else(|| format!("meta-file-history-snapshot-{}", line_offset)),
                session_id: session_id.to_string(),
                timestamp: metadata_timestamp(obj),
                role: Role::System,
                content_text: Some(content),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset: line_offset,
                raw_type: "file-history-snapshot".to_string(),
                raw_line: Some(raw_line.to_string()),
            })
        }
        "system" => {
            let subtype = obj.subtype.as_deref().unwrap_or("");
            if subtype != "compact_boundary" && subtype != "microcompact_boundary" {
                return None;
            }

            let mut content = obj
                .content
                .as_ref()
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if subtype == "microcompact_boundary" {
                        "Context microcompacted".to_string()
                    } else {
                        "Conversation compacted".to_string()
                    }
                });

            if let Some(hint) = compact_metadata_hint(if subtype == "microcompact_boundary" {
                obj.microcompact_metadata.as_deref()
            } else {
                obj.compact_metadata.as_deref()
            }) {
                content = format!("{} [{}]", content, hint);
            }

            Some(ParsedEvent {
                item: Default::default(),
                parent_uuid: None,
                uuid: obj
                    .uuid
                    .clone()
                    .unwrap_or_else(|| format!("meta-{}-{}", subtype, line_offset)),
                session_id: session_id.to_string(),
                timestamp: metadata_timestamp(obj),
                role: Role::System,
                content_text: Some(content),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset: line_offset,
                raw_type: subtype.to_string(),
                raw_line: Some(raw_line.to_string()),
            })
        }
        "compacted" => {
            let content = obj
                .payload
                .as_ref()
                .and_then(|payload| payload.message.as_ref())
                .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "Conversation compacted".to_string());
            Some(ParsedEvent {
                item: Default::default(),
                parent_uuid: None,
                uuid: obj
                    .uuid
                    .clone()
                    .unwrap_or_else(|| format!("meta-compacted-{line_offset}")),
                session_id: session_id.to_string(),
                timestamp: metadata_timestamp(obj),
                role: Role::System,
                content_text: Some(content),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset: line_offset,
                raw_type: "compacted".to_string(),
                raw_line: Some(raw_line.to_string()),
            })
        }
        "attachment" => longhouse_steer_event(obj, session_id, line_offset, raw_line),
        _ => None,
    }
}

/// A steer sent from Longhouse mid-turn reaches Claude as lifecycle-hook
/// context, not as a user row. Without this the transcript never shows it,
/// so the client kept the send pinned below every later reply (2026-10-07).
fn longhouse_steer_event(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
) -> Option<ParsedEvent> {
    let attachment = obj.attachment.as_ref()?;
    let kind = attachment.get("type").and_then(Value::as_str)?;
    if !matches!(
        kind,
        "hook_additional_context" | "hook_blocking_error" | "hook_stopped_continuation"
    ) {
        return None;
    }
    // Every string in the attachment, wherever Claude puts it: a Stop hook's
    // reason moved from `content` to `blockingError.blockingError` in 2.1.3xx
    // and steers went missing for weeks (2026-12-08). The steer's own prose
    // is what identifies it, not the field it sits in.
    let mut strings = Vec::new();
    collect_strings(attachment, &mut strings);
    let (text, send_id) = strings
        .into_iter()
        .find_map(crate::pipeline::steer_text::steer_from_context)?;
    Some(ParsedEvent {
        item: crate::pipeline::items::ItemFacts {
            input_id: send_id.map(str::to_owned),
            ..Default::default()
        },
        parent_uuid: obj.parent_uuid.clone(),
        uuid: obj
            .uuid
            .clone()
            .unwrap_or_else(|| format!("longhouse-steer-{line_offset}")),
        session_id: session_id.to_string(),
        timestamp: metadata_timestamp(obj),
        role: Role::User,
        content_text: Some(text.to_string()),
        tool_name: None,
        tool_input_json: None,
        tool_output_text: None,
        tool_call_id: None,
        source_offset: line_offset,
        raw_type: "longhouse_steer".to_string(),
        raw_line: Some(raw_line.to_string()),
    })
}

/// Every string value in `value`, depth first.
fn collect_strings<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::String(text) => out.push(text),
        Value::Array(items) => items.iter().for_each(|item| collect_strings(item, out)),
        Value::Object(map) => map.values().for_each(|item| collect_strings(item, out)),
        _ => {}
    }
}

fn metadata_timestamp(obj: &RawLine) -> DateTime<Utc> {
    obj.timestamp
        .as_deref()
        .and_then(parse_timestamp)
        .or_else(|| {
            obj.snapshot
                .as_ref()
                .and_then(|s| s.timestamp.as_deref())
                .and_then(parse_timestamp)
        })
        .map_or_else(carried_clock, observed_clock)
}

fn compact_metadata_hint(raw: Option<&RawValue>) -> Option<String> {
    let raw = raw?;
    let value: serde_json::Value = serde_json::from_str(raw.get()).ok()?;
    let mut parts: Vec<String> = Vec::new();

    if let Some(trigger) = value.get("trigger").and_then(|v| v.as_str()) {
        if !trigger.trim().is_empty() {
            parts.push(format!("trigger={}", trigger));
        }
    }

    if let Some(pre_tokens) = value.get("preTokens").and_then(|v| v.as_i64()) {
        parts.push(format!("pre_tokens={}", pre_tokens));
    }

    if let Some(tokens_saved) = value.get("tokensSaved").and_then(|v| v.as_i64()) {
        parts.push(format!("tokens_saved={}", tokens_saved));
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}
