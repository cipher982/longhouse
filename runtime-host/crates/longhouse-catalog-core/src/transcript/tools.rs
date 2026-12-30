//! Tool presentation (`tool_presentation.py`), bounded shell command summarizer
//! (`shell_command_summary.py`), Codex JS exec wrapper scanner, and tool intent
//! & target extraction.
//!
//! Design rules for translating tool activity (why this layer is conservative):
//! - Three layers. Archive truth is write-once provider evidence and nothing
//!   here rewrites it. Canonical events are deterministic structural recovery
//!   (pairing, reviewed wrapper unwrapping) linked back to the enclosing
//!   evidence; provider-native tool names survive and synthesized children are
//!   marked extracted. That layer may recover structure but never guesses
//!   intent, concurrency, child ordering or result attribution. Presentation
//!   (labels, salience, grouping) is read-time and freely re-versioned
//!   (PRESENTATION_VERSION); clients never treat it as archive authority.
//! - A wrapper (a Codex `exec` with forwarded children) may recede behind its
//!   children only when every child has deterministic identity and provenance,
//!   every attributed result has evidence-backed pairing, all children and
//!   results stay reachable one disclosure level down, and nothing claims more
//!   concurrency or ordering than the wire. Otherwise the wrapper stays
//!   prominent. Raw transport can distort: one audited Codex session had 23
//!   stored `exec` wrappers hiding 37 meaningful operations.
//! - Never omit by default: failures, nonzero exits, unattributed results,
//!   pending, dropped, orphaned or partially parsed calls, approvals and
//!   user-input requests, consequential actions, or evidence that a transcript
//!   or its translation is incomplete.
//! - A parsed (non-exact) label needs positive and adversarial fixtures; an
//!   unknown call renders the provider tool name with raw input, never a
//!   cleaner invented label. Rejected: raw-only display, imitating a provider's
//!   terminal chrome, persisting universal semantics, LLM intent inference.
//!   When unsure, show more raw, never prettier lies.
//! - What ran beats what was asked for. Where a provider records the commands
//!   it executed (Codex, `executed.rs`), rows use that record. JavaScript is
//!   never read for a command it does not spell out: that row says "Ran a
//!   script" and keeps the code one level down.

use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use uuid::Uuid;

use super::executed::{ExecutedCommand, ScriptEvidence};
use super::shell_headline::shell_headline;
use super::{sha256_hex_bytes, PRESENTATION_VERSION};

const MAX_WRAPPER_CHARS: usize = 200_000;
const MAX_WRAPPER_CALLS: usize = 32;
const MAX_LITERAL_DEPTH: usize = 8;
const INTENT_CHARS: usize = 160;
const TARGET_CHARS: usize = 2_000;

const TOOL_TIERS_JSON: &str = include_str!("../../../../../config/tool-tiers.json");

pub(super) fn is_final_answer_tool(name: &str) -> bool {
    tool_rules()
        .final_answer_lower
        .contains(&name.to_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// Tool presentation (`tool_presentation.py` + `shell_command_summary.py`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct ToolMeta {
    tier: String,
    aggregate: Option<String>,
    icon: String,
    label: String,
    color: String,
    #[allow(dead_code)]
    #[serde(default)]
    status: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct McpNamespaceMeta {
    icon: String,
    color: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ShellClassifierCfg {
    #[serde(default)]
    shell_tools: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ToolTiersFile {
    #[allow(dead_code)]
    #[serde(default)]
    labels: HashMap<String, String>,
    #[serde(default = "default_tier_str")]
    default_tier: String,
    #[serde(default)]
    default_aggregate: Option<String>,
    #[serde(default)]
    mcp_default_aggregate: Option<String>,
    #[serde(default = "default_mcp_tier")]
    mcp_default_tier: String,
    #[serde(default)]
    tools: HashMap<String, ToolMeta>,
    #[serde(default)]
    final_answer_tools: Vec<String>,
    #[serde(default)]
    mcp_namespaces: HashMap<String, McpNamespaceMeta>,
    #[serde(default)]
    shell_classifier: Option<ShellClassifierCfg>,
}

fn default_tier_str() -> String {
    "action".to_string()
}

fn default_mcp_tier() -> String {
    "noise".to_string()
}

struct ToolTierRules {
    file: ToolTiersFile,
    tools_by_lower: HashMap<String, ToolMeta>,
    shell_tools_lower: HashSet<String>,
    final_answer_lower: HashSet<String>,
}

fn tool_rules() -> &'static ToolTierRules {
    static RULES: OnceLock<ToolTierRules> = OnceLock::new();
    RULES.get_or_init(|| {
        let file: ToolTiersFile =
            serde_json::from_str(TOOL_TIERS_JSON).expect("embedded config/tool-tiers.json valid");
        let tools_by_lower = file
            .tools
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        let shell_tools_lower = file
            .shell_classifier
            .as_ref()
            .map(|sc| {
                sc.shell_tools
                    .iter()
                    .map(|s| s.to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        let final_answer_lower = file
            .final_answer_tools
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        ToolTierRules {
            file,
            tools_by_lower,
            shell_tools_lower,
            final_answer_lower,
        }
    })
}

fn lookup_tool_meta<'a>(rules: &'a ToolTierRules, name: &str) -> Option<&'a ToolMeta> {
    rules
        .file
        .tools
        .get(name)
        .or_else(|| rules.tools_by_lower.get(&name.to_ascii_lowercase()))
}

fn mcp_parts(tool_name: &str) -> Option<(&str, &str)> {
    let mut parts = tool_name.split("__");
    let first = parts.next()?;
    let ns = parts.next()?;
    let method = parts.next()?;
    if first == "mcp" && parts.next().is_none() {
        Some((ns, method))
    } else {
        None
    }
}

fn compact_str(val: Option<&str>, max_chars: usize) -> Option<String> {
    let s = val?;
    let compact: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        None
    } else {
        Some(compact.chars().take(max_chars).collect())
    }
}

fn unquoted_text(val: Option<&Value>) -> Option<String> {
    let raw = val?.as_str()?.trim();
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        if let Ok(Value::String(decoded)) = serde_json::from_str::<Value>(raw) {
            let trimmed = decoded.trim();
            return if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
    }
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_string())
    }
}

fn input_object(val: Option<&Value>) -> Option<Map<String, Value>> {
    match val? {
        Value::Object(m) => Some(m.clone()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            match serde_json::from_str::<Value>(trimmed).ok()? {
                Value::Object(m) => Some(m),
                _ => None,
            }
        }
        _ => None,
    }
}

pub fn manage_task_call(
    tool_name: Option<&str>,
    tool_input_json: Option<&Value>,
) -> Option<(String, Option<String>)> {
    if !tool_name?.trim().eq_ignore_ascii_case("manage_task") {
        return None;
    }
    let map = input_object(tool_input_json)?;
    let action = unquoted_text(map.get("Action"))?.to_ascii_lowercase();
    if action.is_empty() {
        return None;
    }
    let task_id = unquoted_text(map.get("TaskId"));
    let task = task_id
        .as_deref()
        .and_then(|t| t.rsplit('/').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    Some((action, task))
}

fn shell_command_from_input(map: &Map<String, Value>) -> Option<String> {
    for key in ["command", "cmd", "CommandLine"] {
        match map.get(key) {
            Some(Value::String(s)) => return Some(s.clone()),
            Some(Value::Array(arr)) if !arr.is_empty() => {
                let parts: Option<Vec<&str>> = arr.iter().map(Value::as_str).collect();
                if let Some(parts) = parts {
                    if parts.len() >= 3 && matches!(parts[parts.len() - 2], "-c" | "-lc") {
                        return Some(parts[parts.len() - 1].to_string());
                    }
                    return Some(parts.join(" "));
                }
            }
            _ => {}
        }
    }
    None
}

// --- Bounded shell command summarizer (`shell_command_summary.py`) ---

fn is_shell_assignment(word: &str) -> bool {
    let Some(eq) = word.find('=') else {
        return false;
    };
    if eq == 0 {
        return false;
    }
    let name = &word[..eq];
    let bytes = name.as_bytes();
    (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_safe_shape_token(word: &str) -> bool {
    if word.is_empty() || word.len() > 40 {
        return false;
    }
    let bytes = word.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    {
        return false;
    }
    let lower = word.to_ascii_lowercase();
    for secret_word in [
        "token",
        "secret",
        "password",
        "passwd",
        "authorization",
        "credential",
        "api_key",
        "api-key",
        "apikey",
    ] {
        if lower.contains(secret_word) {
            return false;
        }
    }
    true
}

fn shell_basename(word: &str) -> Option<String> {
    if word.is_empty()
        || word
            .bytes()
            .any(|b| matches!(b, b'$' | b'`' | b'*' | b'?' | b'{' | b'}' | b'[' | b']'))
    {
        return None;
    }
    let trimmed = word.trim_end_matches('/');
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if is_safe_shape_token(base) {
        Some(base.to_string())
    } else {
        None
    }
}

fn tokenize_shell(source: &str) -> Result<Vec<String>, &'static str> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;

    let flush = |tokens: &mut Vec<String>, current: &mut String| {
        if !current.is_empty() {
            tokens.push(std::mem::take(current));
        }
    };

    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            } else {
                let ch = source[i..].chars().next().unwrap();
                current.push(ch);
                i += ch.len_utf8();
                continue;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                let ch = source[i..].chars().next().unwrap();
                current.push(ch);
                i += ch.len_utf8();
                continue;
            }
            if b == b'"' {
                in_double = false;
            } else {
                let ch = source[i..].chars().next().unwrap();
                current.push(ch);
                i += ch.len_utf8();
                continue;
            }
            i += 1;
            continue;
        }
        match b {
            b'#' if current.is_empty() => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'\\' if i + 1 < bytes.len() => {
                i += 1;
                let ch = source[i..].chars().next().unwrap();
                if ch != '\n' {
                    current.push(ch);
                }
                i += ch.len_utf8();
            }
            b'\'' => {
                in_single = true;
                i += 1;
            }
            b'"' => {
                in_double = true;
                i += 1;
            }
            b'\r' | b'\n' => {
                flush(&mut tokens, &mut current);
                tokens.push(";".to_string());
                i += 1;
            }
            b' ' | b'\t' => {
                flush(&mut tokens, &mut current);
                i += 1;
            }
            b';' | b'(' | b')' => {
                flush(&mut tokens, &mut current);
                tokens.push((b as char).to_string());
                i += 1;
            }
            b'&' | b'|' | b'<' | b'>' => {
                flush(&mut tokens, &mut current);
                if i + 2 < bytes.len() && b == b'<' && &bytes[i..i + 3] == b"<<<" {
                    tokens.push("<<<".to_string());
                    i += 3;
                } else if i + 1 < bytes.len()
                    && (bytes[i + 1] == b
                        || (b == b'|' && bytes[i + 1] == b'&')
                        || (b == b'>' && bytes[i + 1] == b'&')
                        || (b == b'<' && matches!(bytes[i + 1], b'&' | b'>')))
                {
                    tokens.push(source[i..i + 2].to_string());
                    i += 2;
                } else {
                    tokens.push((b as char).to_string());
                    i += 1;
                }
            }
            _ => {
                let ch = source[i..].chars().next().unwrap();
                current.push(ch);
                i += ch.len_utf8();
            }
        }
        if tokens.len() > 512 {
            return Ok(tokens[..512].to_vec());
        }
    }
    if in_single || in_double {
        return Err("unbalanced_quotes");
    }
    flush(&mut tokens, &mut current);
    Ok(tokens)
}

fn skip_shell_options<'a>(args: &'a [String], with_values: &[&str]) -> &'a [String] {
    let mut idx = 0usize;
    while idx < args.len() {
        let w = &args[idx];
        if w == "--" {
            return &args[idx + 1..];
        }
        if !w.starts_with('-') || w == "-" {
            return &args[idx..];
        }
        let opt = w.split('=').next().unwrap_or(w);
        if !w.contains('=') && with_values.contains(&opt) {
            idx += 2;
        } else {
            idx += 1;
        }
    }
    &[]
}

fn is_control_word(w: &str) -> bool {
    matches!(
        w,
        "if" | "then"
            | "else"
            | "elif"
            | "fi"
            | "for"
            | "while"
            | "until"
            | "do"
            | "done"
            | "in"
            | "case"
            | "esac"
            | "function"
            | "select"
    )
}

pub fn summarize_shell_source(source: Option<&str>) -> Option<Value> {
    let raw = source?.trim();
    if raw.is_empty() {
        return None;
    }
    let truncated_source = raw.len() > 12_000;
    let slice = if truncated_source {
        &raw[..raw.floor_char_boundary(12_000)]
    } else {
        raw
    };
    let tokens = match tokenize_shell(slice) {
        Ok(t) if !t.is_empty() => t,
        Ok(_) => {
            return Some(json!({
                "version": 1,
                "confidence": "opaque",
                "operations": [],
                "candidate_count": 0,
                "truncated": truncated_source,
                "dynamic": false,
                "parse_error": "empty",
                "parser_id": "bounded-shell-v1",
                "shape_registry_version": 1,
            }));
        }
        Err(err) => {
            return Some(json!({
                "version": 1,
                "confidence": "opaque",
                "operations": [],
                "candidate_count": 0,
                "truncated": truncated_source,
                "dynamic": false,
                "parse_error": err,
                "parser_id": "bounded-shell-v1",
                "shape_registry_version": 1,
            }));
        }
    };

    if tokens.iter().any(|t| t.contains('(') || t.contains(')')) || tokens[0] == "function" {
        return Some(json!({
            "version": 1,
            "confidence": "opaque",
            "operations": [],
            "candidate_count": 0,
            "truncated": truncated_source,
            "dynamic": true,
            "parse_error": "unsupported_group",
            "parser_id": "bounded-shell-v1",
            "shape_registry_version": 1,
        }));
    }

    let mut segments: Vec<Vec<String>> = vec![Vec::new()];
    let mut partial = truncated_source;
    let mut dynamic = false;
    let mut parse_error: Option<&str> = if truncated_source {
        Some("source_limit")
    } else {
        None
    };

    for tok in &tokens {
        if matches!(tok.as_str(), ";" | "&&" | "||" | "&") {
            segments.push(Vec::new());
        } else {
            segments.last_mut().unwrap().push(tok.clone());
        }
    }

    let mut ops: Vec<(String, String, Vec<String>)> = Vec::new();
    for seg in segments {
        if seg.is_empty() {
            continue;
        }
        let mut primary = seg.as_slice();
        if let Some(pidx) = seg.iter().position(|t| t == "|" || t == "|&") {
            primary = &seg[..pidx];
            partial = true;
        }
        // Strip redirections
        let mut clean = Vec::new();
        let mut idx = 0usize;
        while idx < primary.len() {
            let t = primary[idx].as_str();
            if matches!(t, "<" | ">" | ">>" | "<<" | "<<<" | ">&" | "<&" | "<>") {
                partial = true;
                if matches!(t, "<<" | "<<<") {
                    dynamic = true;
                }
                idx += 2;
                continue;
            }
            clean.push(primary[idx].clone());
            idx += 1;
        }
        let mut slice_clean = clean.as_slice();
        while !slice_clean.is_empty() && is_shell_assignment(&slice_clean[0]) {
            slice_clean = &slice_clean[1..];
        }
        if slice_clean.is_empty() {
            continue;
        }
        // Unwrap env/sudo/nohup/nice
        for _ in 0..4 {
            let Some(head) = shell_basename(&slice_clean[0]) else {
                break;
            };
            match head.as_str() {
                "env" => {
                    let mut rest = skip_shell_options(
                        &slice_clean[1..],
                        &["-u", "--unset", "-C", "--chdir", "-S", "--split-string"],
                    );
                    while !rest.is_empty() && is_shell_assignment(&rest[0]) {
                        rest = &rest[1..];
                    }
                    slice_clean = rest;
                }
                "sudo" | "doas" => {
                    slice_clean =
                        skip_shell_options(&slice_clean[1..], &["-u", "--user", "-g", "--group"]);
                }
                "nohup" => {
                    slice_clean = &slice_clean[1..];
                }
                _ => break,
            }
            if slice_clean.is_empty() {
                break;
            }
        }
        if slice_clean.is_empty() {
            continue;
        }
        let Some(executable) = shell_basename(&slice_clean[0]) else {
            partial = true;
            dynamic = true;
            continue;
        };
        if is_control_word(&executable) {
            return Some(json!({
                "version": 1,
                "confidence": "opaque",
                "operations": [],
                "candidate_count": 0,
                "truncated": truncated_source,
                "dynamic": true,
                "parse_error": "unsupported_control",
                "parser_id": "bounded-shell-v1",
                "shape_registry_version": 1,
            }));
        }
        if matches!(executable.as_str(), "alias" | "unalias") {
            return Some(json!({
                "version": 1,
                "confidence": "opaque",
                "operations": [],
                "candidate_count": 0,
                "truncated": truncated_source,
                "dynamic": true,
                "parse_error": "unsupported_alias",
                "parser_id": "bounded-shell-v1",
                "shape_registry_version": 1,
            }));
        }
        if matches!(executable.as_str(), "eval" | "source" | ".") {
            partial = true;
            dynamic = true;
            continue;
        }
        if matches!(executable.as_str(), "cd" | "pushd" | "popd") {
            continue;
        }
        let mut subcommands = Vec::new();
        let args = &slice_clean[1..];
        match executable.as_str() {
            "git" => {
                let a = skip_shell_options(
                    args,
                    &["-C", "-c", "--git-dir", "--work-tree", "--namespace"],
                );
                if let Some(sub) = a.first().filter(|s| is_safe_shape_token(s)) {
                    subcommands.push(sub.clone());
                }
            }
            "gh" => {
                let a = skip_shell_options(args, &["-R", "--repo", "--hostname"]);
                if let Some(first) = a.first().filter(|s| is_safe_shape_token(s)) {
                    subcommands.push(first.clone());
                    if matches!(
                        first.as_str(),
                        "run" | "pr" | "workflow" | "issue" | "release" | "repo"
                    ) {
                        if let Some(sec) = a
                            .get(1)
                            .filter(|s| is_safe_shape_token(s) && !s.starts_with('-'))
                        {
                            subcommands.push(sec.clone());
                        }
                    }
                }
            }
            "docker" => {
                let a = skip_shell_options(
                    args,
                    &["-H", "--host", "--context", "--config", "--log-level"],
                );
                if let Some(first) = a.first().filter(|s| is_safe_shape_token(s)) {
                    subcommands.push(first.clone());
                    if first == "compose" {
                        if let Some(sec) = a.get(1).filter(|s| is_safe_shape_token(s)) {
                            subcommands.push(sec.clone());
                        }
                    }
                }
            }
            "cargo" | "go" => {
                let a = skip_shell_options(args, &[]);
                if let Some(first) = a.first().filter(|s| is_safe_shape_token(s)) {
                    subcommands.push(first.clone());
                }
            }
            "npm" | "pnpm" | "yarn" | "bun" => {
                let a = skip_shell_options(args, &["--cwd", "-C", "--dir"]);
                if let Some(first) = a.first().filter(|s| is_safe_shape_token(s)) {
                    subcommands.push(first.clone());
                    if first == "run" {
                        if let Some(script) = a.get(1).filter(|s| is_safe_shape_token(s)) {
                            subcommands.push(script.clone());
                        }
                    }
                }
            }
            "uv" => {
                let a = skip_shell_options(args, &["--directory", "--project", "--python"]);
                if let Some(first) = a.first().filter(|s| is_safe_shape_token(s)) {
                    subcommands.push(first.clone());
                    if first == "run" {
                        if let Some(cmd) = a.get(1).and_then(|s| shell_basename(s)) {
                            subcommands.push(cmd);
                        }
                    }
                }
            }
            "make" => {
                let a =
                    skip_shell_options(args, &["-C", "--directory", "-f", "--file", "--makefile"]);
                if let Some(target) = a.first().filter(|s| is_safe_shape_token(s)) {
                    subcommands.push(target.clone());
                }
            }
            _ => {}
        }
        let mut label_parts = vec![executable.clone()];
        label_parts.extend(subcommands.iter().cloned());
        let label = label_parts.join(" ");
        if ops.len() < 8 {
            ops.push((label, executable, subcommands));
        } else {
            partial = true;
            parse_error = parse_error.or(Some("candidate_limit"));
        }
    }

    let mut ordered: Vec<(String, String, Vec<String>)> = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for op in ops {
        let c = counts.entry(op.0.clone()).or_insert(0);
        *c += 1;
        if *c == 1 {
            ordered.push(op);
        }
    }

    let confidence = if ordered.is_empty() {
        "opaque"
    } else if partial || dynamic || truncated_source || parse_error.is_some() {
        "partial"
    } else {
        "syntactic"
    };

    let op_values: Vec<Value> = ordered
        .iter()
        .map(|(label, exe, subs)| {
            json!({
                "key": label,
                "label": label,
                "executable": exe,
                "subcommands": subs,
                "count": counts[label],
            })
        })
        .collect();

    Some(json!({
        "version": 1,
        "confidence": confidence,
        "operations": op_values,
        "candidate_count": ordered.len(),
        "truncated": truncated_source,
        "dynamic": dynamic,
        "parse_error": parse_error,
        "parser_id": "bounded-shell-v1",
        "shape_registry_version": 1,
    }))
}

// --- Codex JS exec wrapper scanner (`extract_codex_wrapper_calls`) ---

fn is_js_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_js_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn is_js_ident(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty() && is_js_ident_start(bytes[0]) && bytes.iter().all(|&b| is_js_ident_cont(b))
}

fn scan_quoted(source: &str, start: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let quote = bytes.get(start).copied()?;
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

fn scan_balanced(source: &str, start: usize, opener: u8, closer: u8) -> Option<usize> {
    let bytes = source.as_bytes();
    if bytes.get(start).copied() != Some(opener) {
        return None;
    }
    let mut depth = 1usize;
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            i = scan_quoted(source, i)?;
            continue;
        }
        if bytes[i..].starts_with(b"//") {
            if let Some(nl) = source[i + 2..].find('\n') {
                i = i + 2 + nl + 1;
            } else {
                i = bytes.len();
            }
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            let end = source[i + 2..].find("*/")?;
            i = i + 2 + end + 2;
            continue;
        }
        if b == opener {
            depth += 1;
        } else if b == closer {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

fn split_top_level(text: &str, delimiter: u8) -> Option<Vec<String>> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut stack: Vec<u8> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            i = scan_quoted(text, i)?;
            continue;
        }
        match b {
            b'(' => stack.push(b')'),
            b'[' => stack.push(b']'),
            b'{' => stack.push(b'}'),
            b')' | b']' | b'}' => {
                if stack.pop() != Some(b) {
                    return None;
                }
            }
            c if c == delimiter && stack.is_empty() => {
                parts.push(text[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if !stack.is_empty() {
        return None;
    }
    parts.push(text[start..].trim().to_string());
    Some(parts)
}

fn split_property(text: &str) -> Option<(String, String)> {
    let bytes = text.as_bytes();
    let mut stack: Vec<u8> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            i = scan_quoted(text, i)?;
            continue;
        }
        match b {
            b'(' => stack.push(b')'),
            b'[' => stack.push(b']'),
            b'{' => stack.push(b'}'),
            b')' | b']' | b'}' => {
                if stack.pop() != Some(b) {
                    return None;
                }
            }
            b':' if stack.is_empty() => {
                return Some((
                    text[..i].trim().to_string(),
                    text[i + 1..].trim().to_string(),
                ));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_js_string(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let q = bytes[0];
    if !matches!(q, b'"' | b'\'' | b'`') || bytes[bytes.len() - 1] != q {
        return None;
    }
    if q == b'`' {
        return (!raw.contains("${")).then(|| raw[1..raw.len() - 1].replace("\\`", "`"));
    }
    if q == b'"' {
        return serde_json::from_str::<String>(raw).ok();
    }
    // Single-quoted JS string
    let inner = &raw[1..raw.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next()? {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '\'' => out.push('\''),
                '"' => out.push('"'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

/// The literal a piece of JavaScript spells out, and whether it was all
/// literal. A variable, a call or a `${...}` has no value here: it is left out,
/// so code never reads as a command, a path or a name.
fn parse_js_literal(raw: &str, depth: usize) -> (Option<Value>, bool) {
    let value = raw.trim();
    if depth > MAX_LITERAL_DEPTH || value.is_empty() {
        return (None, false);
    }
    if let Some(s) = parse_js_string(value) {
        return (Some(Value::String(s)), true);
    }
    match value {
        "true" => return (Some(Value::Bool(true)), true),
        "false" => return (Some(Value::Bool(false)), true),
        "null" => return (Some(Value::Null), true),
        "undefined" => return (None, false),
        _ => {}
    }
    if let Ok(n) = value.parse::<i64>() {
        return (Some(Value::Number(n.into())), true);
    }
    if value.contains('.') || value.contains('e') || value.contains('E') {
        if let Ok(f) = value.parse::<f64>() {
            if let Some(num) = serde_json::Number::from_f64(f) {
                return (Some(Value::Number(num)), true);
            }
        }
    }
    if value.starts_with('{') && value.ends_with('}') {
        let Some(parts) = split_top_level(&value[1..value.len() - 1], b',') else {
            return (None, false);
        };
        let mut map = Map::new();
        let mut complete = true;
        for part in parts {
            if part.is_empty() {
                continue;
            }
            let Some((raw_k, raw_v)) = split_property(&part) else {
                complete = false;
                continue;
            };
            let key = parse_js_string(&raw_k).or_else(|| {
                if is_js_ident(&raw_k) {
                    Some(raw_k.clone())
                } else {
                    None
                }
            });
            let Some(key) = key else {
                complete = false;
                continue;
            };
            let (val, ok) = parse_js_literal(&raw_v, depth + 1);
            if let Some(val) = val {
                map.insert(key, val);
            }
            complete = complete && ok;
        }
        return (Some(Value::Object(map)), complete);
    }
    if value.starts_with('[') && value.ends_with(']') {
        let Some(parts) = split_top_level(&value[1..value.len() - 1], b',') else {
            return (None, false);
        };
        let mut arr = Vec::new();
        for part in parts {
            if part.is_empty() {
                continue;
            }
            match parse_js_literal(&part, depth + 1) {
                (Some(val), true) => arr.push(val),
                _ => return (None, false),
            }
        }
        return (Some(Value::Array(arr)), true);
    }
    (None, false)
}

fn wrapper_result_is_forwarded(source: &str, call_start: usize, call_end: usize) -> bool {
    let prefix_start = call_start.saturating_sub(96);
    let prefix = source[prefix_start..call_start].trim_end();
    if let Some(before_await) = prefix.strip_suffix("await") {
        let before_await = before_await.trim_end();
        if let Some(before_paren) = before_await.strip_suffix('(') {
            let emitter = before_paren.trim_end();
            if emitter.ends_with("text")
                || emitter.ends_with("image")
                || emitter.ends_with("generatedImage")
            {
                let suffix = source[call_end..].trim_start();
                return suffix.starts_with(')');
            }
        }
        if let Some(before_eq) = before_await.strip_suffix('=') {
            let lhs = before_eq.trim_end();
            let var_name = lhs.split_whitespace().last().unwrap_or("");
            if is_js_ident(var_name)
                && (lhs.contains("const ") || lhs.contains("let ") || lhs.contains("var "))
            {
                let suffix_end = (call_end + 512).min(source.len());
                let suffix = &source[call_end..suffix_end];
                for emit in ["text(", "image(", "generatedImage("] {
                    if let Some(pos) = suffix.find(emit) {
                        let body_start = pos + emit.len();
                        if let Some(close) = suffix[body_start..].find(')') {
                            if suffix[body_start..body_start + close].contains(var_name) {
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct WrapperCall {
    pub tool_name: String,
    pub tool_input_json: Value,
    pub input_complete: bool,
    /// Where the script spells the call out; none for one only a record names.
    pub source_span: Option<[usize; 2]>,
    pub result_forwarded: bool,
}

/// The calls a script spells out itself, as `tools.name({...})`. A script that
/// runs a saved helper (`eval(load("sh"))(...)`) names none: what it ran comes
/// from [`ScriptEvidence`], never from reading the JavaScript.
pub fn extract_codex_wrapper_calls(source: &str) -> (Vec<WrapperCall>, bool) {
    if source.is_empty() || source.len() > MAX_WRAPPER_CHARS {
        return (Vec::new(), false);
    }
    let bytes = source.as_bytes();
    let mut calls = Vec::new();
    let mut complete = true;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            match scan_quoted(source, i) {
                Some(end) => {
                    i = end;
                    continue;
                }
                None => return (calls, false),
            }
        }
        if bytes[i..].starts_with(b"//") {
            i = source[i + 2..]
                .find('\n')
                .map(|nl| i + 2 + nl + 1)
                .unwrap_or(bytes.len());
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            match source[i + 2..].find("*/") {
                Some(end) => {
                    i = i + 2 + end + 2;
                    continue;
                }
                None => return (calls, false),
            }
        }
        if !bytes[i..].starts_with(b"tools.") {
            i += 1;
            continue;
        }
        let name_start = i + "tools.".len();
        if name_start >= bytes.len() || !is_js_ident_start(bytes[name_start]) {
            complete = false;
            i = name_start;
            continue;
        }
        let mut name_end = name_start + 1;
        while name_end < bytes.len() && is_js_ident_cont(bytes[name_end]) {
            name_end += 1;
        }
        let method = source[name_start..name_end].to_string();
        let mut paren = name_end;
        while paren < bytes.len() && bytes[paren].is_ascii_whitespace() {
            paren += 1;
        }
        if paren >= bytes.len() || bytes[paren] != b'(' {
            complete = false;
            i = name_end;
            continue;
        }
        let Some(end) = scan_balanced(source, paren, b'(', b')') else {
            return (calls, false);
        };
        let arguments = &source[paren + 1..end - 1];
        let first_arg = split_top_level(arguments, b',')
            .and_then(|mut v| v.drain(..).next())
            .unwrap_or_else(|| arguments.to_string());
        let (literal, input_complete) = parse_js_literal(&first_arg, 0);
        let mut tool_input = literal.unwrap_or(Value::Null);
        if method.eq_ignore_ascii_case("apply_patch") && input_complete {
            if let Value::String(patch) = tool_input {
                tool_input = json!({"patch": patch});
            }
        }
        let forwarded = wrapper_result_is_forwarded(source, i, end);
        calls.push(WrapperCall {
            tool_name: method,
            tool_input_json: tool_input,
            input_complete,
            source_span: Some([i, end]),
            result_forwarded: forwarded,
        });
        if calls.len() >= MAX_WRAPPER_CALLS {
            return (calls, false);
        }
        complete = complete && input_complete;
        i = end;
    }
    let all_ok = complete && !calls.is_empty();
    (calls, all_ok)
}

fn base_projection(tool_name: &str, tool_input_json: Value) -> Map<String, Value> {
    let rules = tool_rules();
    let (disposition, label, icon, color, tier, aggregate, namespace) =
        if let Some(meta) = lookup_tool_meta(rules, tool_name) {
            (
                "exact",
                meta.label.clone(),
                meta.icon.clone(),
                meta.color.clone(),
                meta.tier.clone(),
                meta.aggregate
                    .clone()
                    .or_else(|| rules.file.default_aggregate.clone()),
                None,
            )
        } else if let Some((ns, method)) = mcp_parts(tool_name) {
            let ns_lower = ns.to_ascii_lowercase();
            let ns_parts: Vec<&str> = ns_lower.split(['-', '_']).collect();
            let mut found_meta: Option<&McpNamespaceMeta> = None;
            for (prefix, cand) in &rules.file.mcp_namespaces {
                if ns_lower == *prefix
                    || ns_parts.contains(&prefix.as_str())
                    || ns_lower.starts_with(&format!("{prefix}-"))
                    || ns_lower.starts_with(&format!("{prefix}_"))
                {
                    found_meta = Some(cand);
                    break;
                }
            }
            let icon = found_meta
                .map(|m| m.icon.clone())
                .unwrap_or_else(|| "M".to_string());
            let color = found_meta
                .map(|m| m.color.clone())
                .unwrap_or_else(|| "muted".to_string());
            (
                "generic",
                method.to_string(),
                icon,
                color,
                rules.file.mcp_default_tier.clone(),
                rules.file.mcp_default_aggregate.clone(),
                Some(ns.to_string()),
            )
        } else {
            let icon = tool_name
                .chars()
                .next()
                .map(|c| c.to_ascii_uppercase().to_string())
                .unwrap_or_else(|| " ".to_string());
            (
                "unknown",
                tool_name.to_string(),
                icon,
                "muted".to_string(),
                rules.file.default_tier.clone(),
                rules.file.default_aggregate.clone(),
                None,
            )
        };

    let mut map = Map::new();
    map.insert("version".into(), json!(PRESENTATION_VERSION));
    map.insert("disposition".into(), json!(disposition));
    map.insert("tool_name".into(), json!(tool_name));
    map.insert("label".into(), json!(label));
    map.insert("icon".into(), json!(icon));
    map.insert("color".into(), json!(color));
    map.insert("tier".into(), json!(tier));
    map.insert(
        "aggregate".into(),
        aggregate.map(Value::String).unwrap_or(Value::Null),
    );
    map.insert(
        "mcp_namespace".into(),
        namespace.map(Value::String).unwrap_or(Value::Null),
    );
    map.insert("tool_input_json".into(), tool_input_json);
    map.insert(
        "rule_id".into(),
        json!(format!("tool:{}", tool_name.to_ascii_lowercase())),
    );
    map
}

fn attach_shell_summary(mut map: Map<String, Value>) -> Value {
    let rules = tool_rules();
    let is_shell = map
        .get("tool_name")
        .and_then(Value::as_str)
        .is_some_and(|n| {
            rules
                .shell_tools_lower
                .contains(&n.trim().to_ascii_lowercase())
        });
    if is_shell {
        if let Some(Value::Object(inp)) = map.get("tool_input_json") {
            if let Some(cmd) = shell_command_from_input(inp) {
                if let Some(summary) = summarize_shell_source(Some(&cmd)) {
                    map.insert("shell_summary".into(), summary);
                }
            }
        }
    }
    Value::Object(map)
}

pub fn project_tool_presentation(
    tool_name: Option<&str>,
    tool_input_json: Option<&Value>,
    provider: Option<&str>,
) -> Option<Value> {
    project_recorded_tool_presentation(tool_name, tool_input_json, provider, None)
}

/// A Codex script whose commands nothing names: the text on its row. Its code
/// stays in the detail.
const CODEX_SCRIPT_RULE: &str = "codex:exec:script";
const RUNNING_SCRIPT: &str = "Running a script";
const RAN_SCRIPT: &str = "Ran a script";

/// Whether Codex records this call when it runs: a shell command.
fn is_recorded_command(call: &WrapperCall) -> bool {
    tool_rules()
        .shell_tools_lower
        .contains(&call.tool_name.to_ascii_lowercase())
}

fn requested_command(call: &WrapperCall) -> Option<String> {
    let command = shell_command_from_input(call.tool_input_json.as_object()?)?;
    Some(command.trim().chars().take(TARGET_CHARS).collect())
}

/// The calls a script made. Codex's record of what ran wins over the request
/// for shell commands; calls to other tools, and a command it has no record of
/// (still running, or refused), stand as requested. `None` when a command ran
/// or will run that neither names.
fn codex_script_calls(source: &str, evidence: &ScriptEvidence) -> Option<(Vec<WrapperCall>, bool)> {
    let (requested, complete) = extract_codex_wrapper_calls(source);
    if evidence.ran.is_empty() {
        let unnamed = requested
            .iter()
            .any(|call| is_recorded_command(call) && requested_command(call).is_none());
        if !requested.is_empty() && !unnamed {
            return Some((requested, complete));
        }
        // It started nothing: a script naming a process that was still going
        // is a wait on that process.
        let polled = source
            .split(|c: char| !is_js_ident_char(c))
            .filter_map(|word| word.parse::<i64>().ok())
            .find(|id| evidence.in_flight.contains(id))?;
        return Some((
            vec![WrapperCall {
                tool_name: "write_stdin".to_string(),
                tool_input_json: json!({"session_id": polled}),
                input_complete: true,
                source_span: None,
                result_forwarded: true,
            }],
            true,
        ));
    }

    let mut left: Vec<Option<&ExecutedCommand>> = evidence.ran.iter().map(Some).collect();
    // Same words first, then in order: escapes can make a request differ from
    // the text the shell got.
    let mut record_of: Vec<Option<&ExecutedCommand>> = requested
        .iter()
        .map(|call| {
            let command = is_recorded_command(call).then(|| requested_command(call))??;
            left.iter_mut()
                .find(|ran| ran.is_some_and(|ran| ran.command == command))?
                .take()
        })
        .collect();
    for (call, record) in requested.iter().zip(&mut record_of) {
        if record.is_none() && is_recorded_command(call) {
            *record = left.iter_mut().find_map(Option::take);
        }
    }
    let mut calls = Vec::new();
    let mut rest_at = None;
    for (call, record) in requested.into_iter().zip(record_of) {
        match record {
            Some(ran) => {
                calls.push(ran_call(ran, Some(call)));
                rest_at = Some(calls.len());
            }
            None if is_recorded_command(&call) && requested_command(&call).is_none() => {}
            None => calls.push(call),
        }
    }
    let at = rest_at.unwrap_or(calls.len());
    calls.splice(
        at..at,
        left.into_iter().flatten().map(|ran| ran_call(ran, None)),
    );
    calls.truncate(MAX_WRAPPER_CALLS);
    let complete = calls.iter().all(|call| call.input_complete);
    Some((calls, complete))
}

fn is_js_ident_char(c: char) -> bool {
    c.is_ascii() && is_js_ident_cont(c as u8)
}

fn ran_call(ran: &ExecutedCommand, requested: Option<WrapperCall>) -> WrapperCall {
    let mut call = requested.unwrap_or(WrapperCall {
        tool_name: "exec_command".to_string(),
        tool_input_json: Value::Null,
        input_complete: true,
        source_span: None,
        // A saved helper prints its own result.
        result_forwarded: true,
    });
    let mut input = match call.tool_input_json {
        Value::Object(input) => input,
        _ => Map::new(),
    };
    input.remove("command");
    input.insert("cmd".into(), json!(ran.command));
    if let Some(cwd) = &ran.cwd {
        input.entry("workdir").or_insert_with(|| json!(cwd));
    }
    call.tool_input_json = Value::Object(input);
    call.input_complete = !ran.truncated;
    call
}

/// [`project_tool_presentation`] with what Codex recorded while the call ran.
pub fn project_recorded_tool_presentation(
    tool_name: Option<&str>,
    tool_input_json: Option<&Value>,
    provider: Option<&str>,
    evidence: Option<&ScriptEvidence>,
) -> Option<Value> {
    let name = tool_name.filter(|s| !s.is_empty())?;
    let input_val = tool_input_json.cloned().unwrap_or(Value::Null);
    let mut base = base_projection(name, input_val.clone());
    base.insert("source_tool_name".into(), json!(name));
    base.insert("execution_method".into(), Value::Null);
    base.insert("wrapper_recedes".into(), json!(false));
    base.insert("children".into(), json!([]));

    let prov_lower = provider.unwrap_or("").trim().to_ascii_lowercase();
    // Grok Build 2.x runs Cursor's agent harness, so its Task tool is Cursor's.
    if matches!(prov_lower.as_str(), "cursor" | "grok") && name == "Task" {
        if let Some(agent_type) = input_val
            .as_object()
            .and_then(|m| m.get("subagent_type"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let _ = agent_type;
            base.insert("label".into(), json!("Agent"));
            base.insert("icon".into(), json!("A"));
            base.insert("color".into(), json!("tertiary"));
            base.insert("rule_id".into(), json!("cursor:task:delegation"));
        }
    }
    if prov_lower == "antigravity" {
        if let Some((action, _)) = manage_task_call(Some(name), Some(&input_val)) {
            if matches!(action.as_str(), "kill" | "send_input") {
                base.insert("label".into(), json!("Shell"));
                base.insert("icon".into(), json!("$"));
                base.insert("color".into(), json!("warning"));
                base.insert("tier".into(), json!("action"));
                base.insert("aggregate".into(), Value::Null);
                base.insert(
                    "rule_id".into(),
                    json!(format!("antigravity:manage_task:{action}")),
                );
            }
        }
    }
    if prov_lower == "codex" && name.eq_ignore_ascii_case("write_stdin") {
        if let Some(m) = input_val.as_object() {
            let empty_chars = match m.get("chars") {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => s.is_empty(),
                _ => false,
            };
            if empty_chars {
                base.insert("label".into(), json!("Wait"));
                base.insert("icon".into(), json!("…"));
                base.insert("color".into(), json!("tertiary"));
                base.insert("tier".into(), json!("noise"));
                base.insert("aggregate".into(), json!("wait"));
            }
        }
    }
    if prov_lower != "codex" || !name.eq_ignore_ascii_case("exec") {
        return Some(attach_shell_summary(base));
    }
    let Some(source_str) = input_val.as_str() else {
        return Some(attach_shell_summary(base));
    };

    let recorded = evidence.is_some_and(|evidence| !evidence.ran.is_empty());
    let unrecorded = ScriptEvidence::default();
    let Some((calls, complete)) = codex_script_calls(source_str, evidence.unwrap_or(&unrecorded))
    else {
        for (key, value) in [
            ("disposition", "unknown"),
            ("label", "Script"),
            ("icon", "S"),
            ("rule_id", CODEX_SCRIPT_RULE),
        ] {
            base.insert(key.into(), json!(value));
        }
        return Some(Value::Object(base));
    };
    let rule = |shape: &str| match recorded {
        true => format!("codex:exec:ran:{shape}:v1"),
        false => format!("codex:exec:{shape}:v1"),
    };

    let source_digest = &sha256_hex_bytes(source_str.as_bytes())[..16];
    let mut children = Vec::with_capacity(calls.len());
    for (index, call) in calls.iter().enumerate() {
        let mut child = base_projection(&call.tool_name, call.tool_input_json.clone());
        if call.tool_name.eq_ignore_ascii_case("write_stdin") {
            if let Some(m) = call.tool_input_json.as_object() {
                let empty_chars = matches!(m.get("chars"), None | Some(Value::Null))
                    || m.get("chars").and_then(Value::as_str) == Some("");
                if empty_chars {
                    child.insert("label".into(), json!("Wait"));
                    child.insert("icon".into(), json!("…"));
                    child.insert("color".into(), json!("tertiary"));
                    child.insert("tier".into(), json!("noise"));
                    child.insert("aggregate".into(), json!("wait"));
                }
            }
        }
        let child_id = match call.source_span {
            Some([start, end]) => {
                child.insert("source_span".into(), json!([start, end]));
                format!("{source_digest}:{start}:{end}")
            }
            None => format!("{source_digest}:ran:{index}"),
        };
        child.insert("child_id".into(), json!(child_id));
        child.insert("input_complete".into(), json!(call.input_complete));
        child.insert("result_forwarded".into(), json!(call.result_forwarded));
        children.push(Value::Object(child));
    }

    // A lone child names the row whether or not the wrapper can recede behind it.
    if let [Value::Object(child)] = children.as_slice() {
        let copy = |base: &mut Map<String, Value>, keys: &[&str]| {
            for &k in keys {
                if let Some(v) = child.get(k) {
                    base.insert(k.into(), v.clone());
                }
            }
        };
        copy(&mut base, &["label", "icon", "color", "tier", "aggregate"]);
        if complete && calls[0].result_forwarded {
            copy(
                &mut base,
                &["tool_name", "mcp_namespace", "tool_input_json"],
            );
            base.insert("disposition".into(), json!("parsed"));
            base.insert("source_tool_name".into(), json!(name));
            base.insert("execution_method".into(), json!("exec"));
            base.insert("wrapper_recedes".into(), json!(true));
            base.insert("children".into(), Value::Array(children));
            base.insert("rule_id".into(), json!(rule("single-child")));
            return Some(attach_shell_summary(base));
        }
    }

    base.insert("disposition".into(), json!("parsed"));
    if children.len() > 1 {
        base.insert(
            "label".into(),
            json!(format!("Called {} tools", children.len())),
        );
    }
    base.insert("execution_method".into(), json!("exec"));
    base.insert("wrapper_recedes".into(), json!(false));
    base.insert("children".into(), Value::Array(children));
    base.insert("rule_id".into(), json!(rule("multi-child")));
    Some(Value::Object(base))
}

// --- Tool intent & target extraction ---

pub fn is_description_intent_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "bash"
            | "shell"
            | "shell_command"
            | "exec_command"
            | "run_shell_command"
            | "run_terminal_cmd"
            | "task"
            | "agent"
            | "monitor"
    )
}

pub fn extract_authored_tool_intent(
    tool_name: Option<&str>,
    tool_input_json: Option<&Value>,
) -> Option<String> {
    let name = tool_name?.trim();
    if name.is_empty() || mcp_parts(name).is_some() {
        return None;
    }
    let parsed = input_object(tool_input_json)?;
    let lower = name.to_ascii_lowercase();
    let mut candidates: Vec<Option<&str>> = vec![
        parsed.get("i").and_then(Value::as_str),
        parsed.get("toolSummary").and_then(Value::as_str),
    ];
    if lower == "eval" {
        candidates.push(parsed.get("title").and_then(Value::as_str));
    }
    if is_description_intent_tool(&lower) {
        candidates.push(parsed.get("description").and_then(Value::as_str));
    }
    if matches!(
        lower.as_str(),
        "enter_plan_mode" | "enterplanmode" | "schedulewakeup"
    ) {
        candidates.push(parsed.get("reason").and_then(Value::as_str));
    }
    if lower == "sendmessage" {
        candidates.push(parsed.get("summary").and_then(Value::as_str));
    }
    for cand in candidates {
        if let Some(c) = compact_str(cand, INTENT_CHARS) {
            return Some(c);
        }
    }
    None
}

fn is_opaque_segment(seg: &str) -> bool {
    if seg.len() == 36 && Uuid::parse_str(seg).is_ok() {
        return true;
    }
    seg.len() >= 16 && seg.bytes().all(|b| b.is_ascii_hexdigit())
}

fn path_tail(path: &str) -> String {
    let raw = path.trim();
    let stripped = if raw.len() >= 7 && raw[..7].eq_ignore_ascii_case("file://") {
        &raw[7..]
    } else {
        raw
    };
    let parts: Vec<&str> = stripped
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return raw.chars().take(INTENT_CHARS).collect();
    }
    if parts.len() >= 2 && !is_opaque_segment(parts[parts.len() - 2]) {
        return format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]);
    }
    parts[parts.len() - 1].to_string()
}

fn first_text_key(parsed: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Some(s) = parsed.get(k).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn first_line(text: &str) -> Option<String> {
    for line in text.trim().lines() {
        let compact: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !compact.is_empty() {
            return Some(compact);
        }
    }
    None
}

fn extract_patch_files(patch: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in patch.lines() {
        for pref in ["*** Update File: ", "*** Add File: ", "*** Delete File: "] {
            if let Some(rest) = line.strip_prefix(pref) {
                let p = rest.trim().to_string();
                if !p.is_empty() && seen.insert(p.clone()) {
                    out.push(p);
                }
            }
        }
    }
    out
}

fn files_summary(paths: &[String]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let first = path_tail(&paths[0]);
    let extra = paths.len() - 1;
    if extra == 0 {
        Some(first)
    } else {
        Some(format!(
            "{first} + {extra} {}",
            if extra == 1 { "file" } else { "files" }
        ))
    }
}

const PATH_KEYS: &[&str] = &[
    "file_path",
    "path",
    "filePath",
    "Path",
    "AbsolutePath",
    "DirectoryPath",
    "target_file",
    "notebook_path",
];
const PATTERN_KEYS: &[&str] = &[
    "pattern",
    "query",
    "Query",
    "glob",
    "glob_pattern",
    "Pattern",
];
const WEB_KEYS: &[&str] = &["query", "url", "Url", "Query"];

fn patch_source(tool_input: Option<&Value>, parsed: Option<&Map<String, Value>>) -> Option<String> {
    if let Some(map) = parsed {
        for key in ["patch", "input"] {
            if let Some(s) = map.get(key).and_then(Value::as_str) {
                if s.contains("*** Begin Patch") {
                    return Some(s.to_string());
                }
            }
        }
        return None;
    }
    if let Some(Value::String(s)) = tool_input {
        if s.contains("*** Begin Patch") {
            return Some(s.clone());
        }
    }
    None
}

/// A Fernet token: version byte 0x80 and a 64-bit time, in URL-safe base64.
fn is_sealed_text(text: &str) -> bool {
    text.len() >= 100
        && text.starts_with("gAAAAA")
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'='))
}

pub fn extract_derived_tool_intent(
    tool_name: Option<&str>,
    tool_input_json: Option<&Value>,
    task_summaries: Option<&HashMap<String, String>>,
) -> Option<String> {
    let name = tool_name?.trim();
    if name.is_empty() {
        return None;
    }
    if let Some((action, task)) = manage_task_call(Some(name), tool_input_json) {
        if action == "list" {
            return Some("List background tasks".to_string());
        }
        let task_name = task?;
        let (v_sum, v_raw) = match action.as_str() {
            "kill" => ("Stop", "Stop"),
            "status" => ("Check", "Check"),
            "send_input" => ("Send input", "Send input to"),
            _ => return None,
        };
        if let Some(sum) = task_summaries
            .and_then(|m| m.get(&task_name))
            .and_then(|s| compact_str(Some(s), INTENT_CHARS))
        {
            return compact_str(Some(&format!("{v_sum}: {sum}")), INTENT_CHARS);
        }
        return Some(format!("{v_raw} {task_name}"));
    }

    let parsed = input_object(tool_input_json);
    if let Some(patch) = patch_source(tool_input_json, parsed.as_ref()) {
        let files = extract_patch_files(&patch);
        return Some(files_summary(&files).unwrap_or_else(|| "Applied patch".to_string()));
    }
    let label = lookup_tool_meta(tool_rules(), name).map(|m| m.label.as_str());
    let Some(map) = parsed else {
        // Bare string input (for example Codex `exec` / `js_repl` scripts that
        // did not match a single-child wrapper): summarize its first line rather
        // than leaving tool_intent empty and falling back to tool output text.
        if matches!(label, Some("Wait" | "Ask")) {
            return None;
        }
        let raw = tool_input_json.and_then(Value::as_str)?;
        return compact_str(first_line(raw).as_deref(), INTENT_CHARS);
    };
    let lower = name.to_ascii_lowercase();

    match label {
        Some("Read" | "Edit" | "Write" | "Notebook") => {
            if let Some(p) = first_text_key(&map, PATH_KEYS) {
                return Some(path_tail(&p));
            }
            for k in ["paths", "file_paths"] {
                if let Some(arr) = map.get(k).and_then(Value::as_array) {
                    let paths: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if let Some(sum) = files_summary(&paths) {
                        return Some(sum);
                    }
                }
            }
            return None;
        }
        Some("Search" | "List") => {
            if let Some(pat) = first_text_key(&map, PATTERN_KEYS) {
                return compact_str(Some(&pat), INTENT_CHARS);
            }
            return first_text_key(&map, PATH_KEYS).map(|p| path_tail(&p));
        }
        Some("Fetch" | "Web search") => {
            return first_text_key(&map, WEB_KEYS)
                .and_then(|s| compact_str(Some(&s), INTENT_CHARS));
        }
        Some("Shell") => {
            return shell_headline(&shell_command_from_input(&map)?);
        }
        Some("Agent") => {
            let prompt = first_text_key(&map, &["prompt", "Prompt", "message", "Message", "task"])?;
            // Codex encrypts what one agent tells another: name the agent.
            if is_sealed_text(&prompt) {
                return first_text_key(&map, &["task_name", "target"])
                    .and_then(|name| compact_str(Some(&name), INTENT_CHARS));
            }
            let line = first_line(&prompt)?;
            return Some(line.chars().take(INTENT_CHARS).collect());
        }
        Some("Wait" | "Ask") => return None,
        _ => {}
    }

    if lower == "subagent" {
        if let Some(prompt) = first_text_key(&map, &["prompt", "Prompt", "message", "task"]) {
            if let Some(line) = first_line(&prompt) {
                return Some(line.chars().take(INTENT_CHARS).collect());
            }
        }
    }

    if let Some(p) = first_text_key(&map, PATH_KEYS) {
        return Some(path_tail(&p));
    }
    // `summary` is the text a live frame carries when it has no arguments.
    for k in [
        "command", "cmd", "pattern", "query", "url", "prompt", "key", "summary",
    ] {
        if let Some(s) = map.get(k).and_then(Value::as_str) {
            if let Some(line) = first_line(s) {
                return Some(line.chars().take(INTENT_CHARS).collect());
            }
        }
    }
    None
}

pub fn extract_tool_target(
    tool_name: Option<&str>,
    tool_input_json: Option<&Value>,
) -> Option<String> {
    let name = tool_name?.trim();
    if name.is_empty() {
        return None;
    }
    if let Some((_, task)) = manage_task_call(Some(name), tool_input_json) {
        return task;
    }
    let parsed = input_object(tool_input_json);
    if let Some(patch) = patch_source(tool_input_json, parsed.as_ref()) {
        let files = extract_patch_files(&patch);
        let joined = files.join(", ");
        return if joined.is_empty() {
            None
        } else {
            Some(joined.chars().take(TARGET_CHARS).collect())
        };
    }
    let Some(map) = parsed else {
        let raw = tool_input_json.and_then(Value::as_str)?.trim();
        return if raw.is_empty() {
            None
        } else {
            Some(raw.chars().take(TARGET_CHARS).collect())
        };
    };
    let label = lookup_tool_meta(tool_rules(), name).map(|m| m.label.as_str());
    if label == Some("Shell") {
        let cmd = shell_command_from_input(&map)?;
        let trimmed = cmd.trim();
        return if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.chars().take(TARGET_CHARS).collect())
        };
    }
    let order: &[&str] = match label {
        Some("Search" | "List") => &[
            "pattern",
            "query",
            "Query",
            "glob",
            "glob_pattern",
            "Pattern",
            "file_path",
            "path",
            "filePath",
            "Path",
            "AbsolutePath",
            "DirectoryPath",
        ],
        Some("Fetch" | "Web search") => &["url", "Url", "query", "Query"],
        _ => &[
            "file_path",
            "path",
            "filePath",
            "Path",
            "AbsolutePath",
            "DirectoryPath",
            "target_file",
            "notebook_path",
            "command",
            "cmd",
            "CommandLine",
            "pattern",
            "url",
            "query",
        ],
    };
    first_text_key(&map, order).map(|s| s.chars().take(TARGET_CHARS).collect())
}

#[derive(Debug, Clone, Default)]
pub struct CallText {
    pub tool_intent: Option<String>,
    pub tool_intent_source: Option<String>,
    pub tool_target: Option<String>,
}

/// One-line text for a call. `authored` (the agent wrote the purpose: Claude's
/// description on shell and subagent tools, OMP `i`, Antigravity `toolSummary`,
/// Cursor and OpenCode shell descriptions) always wins over `derived` (built
/// from the arguments: path, pattern, URL or command line). Codex and Pi write
/// no purpose, so their rows are always derived. OpenCode's `state.title` is
/// deliberately not read: on real data it is the shell description when there
/// is one (already read) and otherwise the raw command, path or pattern.
/// The server owns all of a call's text; web and iOS render it and never
/// re-derive it from `tool_input_json`.
fn resolve_tool_intent(
    tool_name: Option<&str>,
    tool_input_json: Option<&Value>,
    provider_intents: &[Option<&str>],
    task_summaries: Option<&HashMap<String, String>>,
) -> (Option<String>, Option<String>) {
    if tool_name.is_none_or(|s| s.is_empty()) {
        return (None, None);
    }
    for &pi in provider_intents {
        if let Some(c) = compact_str(pi, INTENT_CHARS) {
            return (Some(c), Some("authored".to_string()));
        }
    }
    if let Some(authored) = extract_authored_tool_intent(tool_name, tool_input_json) {
        return (Some(authored), Some("authored".to_string()));
    }
    if let Some(derived) = extract_derived_tool_intent(tool_name, tool_input_json, task_summaries) {
        return (Some(derived), Some("derived".to_string()));
    }
    (None, None)
}

/// One call's text from its tool and input alone, for the callers that have no
/// presentation: a live frame and the open-call ledger. Same rules as a saved
/// row, so a call reads the same while it runs and after it lands.
pub fn call_text(
    tool_name: Option<&str>,
    tool_input_json: Option<&Value>,
    provider: Option<&str>,
    provider_intents: &[Option<&str>],
) -> CallText {
    let presentation = project_tool_presentation(tool_name, tool_input_json, provider);
    resolve_call_text(presentation.as_ref(), provider_intents, None)
}

impl CallText {
    /// The same text once the call is over.
    pub fn finished(mut self) -> Self {
        if self.tool_intent.as_deref() == Some(RUNNING_SCRIPT) {
            self.tool_intent = Some(RAN_SCRIPT.to_string());
        }
        self
    }
}

pub fn resolve_call_text(
    presentation: Option<&Value>,
    provider_intents: &[Option<&str>],
    task_summaries: Option<&HashMap<String, String>>,
) -> CallText {
    let Some(pres) = presentation.and_then(Value::as_object) else {
        return CallText::default();
    };
    if pres.get("rule_id").and_then(Value::as_str) == Some(CODEX_SCRIPT_RULE) {
        return CallText {
            tool_intent: Some(RUNNING_SCRIPT.to_string()),
            tool_intent_source: Some("derived".to_string()),
            tool_target: None,
        };
    }
    let name = pres.get("tool_name").and_then(Value::as_str).unwrap_or("");
    let tool_input = pres.get("tool_input_json");
    let children = pres.get("children").and_then(Value::as_array);
    let recedes = pres
        .get("wrapper_recedes")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(ch_arr) = children {
        if !ch_arr.is_empty() && !recedes {
            let mut parts = Vec::new();
            let mut targets = Vec::new();
            for ch in ch_arr {
                let cn = ch.get("tool_name").and_then(Value::as_str).unwrap_or("");
                let ci = ch.get("tool_input_json");
                let (intent, _) = resolve_tool_intent(Some(cn), ci, &[], None);
                let label = ch.get("label").and_then(Value::as_str).unwrap_or(cn);
                // Codex polls its running commands between real calls; a poll is
                // the label only when there is nothing else to say.
                if intent.is_none() && label == "Wait" {
                    continue;
                }
                parts.push(intent.unwrap_or_else(|| label.to_string()));
                if let Some(t) = extract_tool_target(Some(cn), ci) {
                    targets.push(t);
                }
            }
            if parts.is_empty() {
                parts.push("Wait".to_string());
            }
            let (intent, source) = resolve_tool_intent(Some(name), None, provider_intents, None);
            let joined_targets = targets.join("\n");
            return CallText {
                tool_intent: intent.or_else(|| compact_str(Some(&parts.join(" · ")), INTENT_CHARS)),
                tool_intent_source: source.or_else(|| Some("derived".to_string())),
                tool_target: if joined_targets.is_empty() {
                    None
                } else {
                    Some(joined_targets.chars().take(TARGET_CHARS).collect())
                },
            };
        }
    }
    let (intent, source) =
        resolve_tool_intent(Some(name), tool_input, provider_intents, task_summaries);
    CallText {
        tool_intent: intent,
        tool_intent_source: source,
        tool_target: extract_tool_target(Some(name), tool_input),
    }
}
