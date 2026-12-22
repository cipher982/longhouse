//! Pure session-title candidate filtering rules.

use crate::transcript::content::strip_noise;
use crate::RESUME_SEED_TOKEN;
use serde_json::{json, Value};

const MAX_TITLE_CHARS: usize = 64;

// Keep automation attribution on the message. The opening tag by itself
// used to become the title of every session a machine started. A preview
// can be truncated before the closing tag or contain only the opening tag.
fn title_content(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.starts_with("<automated source=\"") {
        let Some((_, body)) = trimmed.split_once("\">") else {
            return "";
        };
        let body = body.trim();
        return body.strip_suffix("</automated>").unwrap_or(body).trim();
    }
    raw
}

/// Both the first workspace read and streamed updates serve the same title.
pub fn resolve_timeline_title(
    anchor_title: Option<&str>,
    summary_title: Option<&str>,
    first_user_message: Option<&str>,
    project: Option<&str>,
) -> (String, &'static str, &'static str) {
    for candidate in [anchor_title, summary_title].into_iter().flatten() {
        let t = title_content(candidate);
        if !t.is_empty() {
            return (t.to_string(), "ai", "ready");
        }
    }
    if let Some(msg) = first_user_message {
        let cleaned = strip_noise(title_content(msg));
        let first_line = cleaned.lines().next().unwrap_or("").trim();
        let trimmed = if first_line.chars().count() > 100 {
            let cut: String = first_line.chars().take(97).collect();
            format!("{}...", cut.trim_end())
        } else {
            first_line.to_string()
        };
        if !trimmed.is_empty() {
            return (trimmed, "prompt", "pending");
        }
    }
    (
        project
            .map(|p| format!("{p} session"))
            .unwrap_or_else(|| "Untitled session".to_string()),
        "project",
        "awaiting_input",
    )
}

/// Mirrors `zerg.provider_contract.session_title.sanitize_title` (simplified pure-Rust regex-free
/// sanitizer for fenced code, markdown links/images, URLs, tags, and word/char caps).
pub fn sanitize_title(text: Option<&str>, max_words: usize) -> Option<String> {
    let raw = title_content(text?);
    if raw.is_empty() {
        return None;
    }
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' {
                '\n'
            } else if c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    let mut line = String::new();
    let mut path_line: Option<String> = None;
    for raw_line in cleaned.lines() {
        let stripped = raw_line
            .trim()
            .trim_start_matches(|c: char| matches!(c, '#' | '>' | '-' | '*' | '`'))
            .trim();
        if stripped.is_empty() || !stripped.chars().any(|c| c.is_alphanumeric()) {
            continue;
        }
        if is_path_like_title(stripped) {
            if path_line.is_none() {
                path_line = Some(stripped.to_string());
            }
            continue;
        }
        line = stripped.to_string();
        break;
    }
    if line.is_empty() {
        line = path_line.unwrap_or_default();
    }
    if line.is_empty() {
        return None;
    }
    let words: Vec<&str> = line.split_whitespace().collect();
    if words.is_empty() {
        return None;
    }
    let mut out = if words.len() > max_words {
        let joined = words[..max_words].join(" ");
        let trimmed = joined.trim_end_matches(|c: char| matches!(c, ',' | '.' | ';' | ':' | '—' | '-'));
        format!("{trimmed}…")
    } else {
        words.join(" ")
    };
    if out.chars().count() > MAX_TITLE_CHARS {
        let trunc: String = out.chars().take(MAX_TITLE_CHARS - 1).collect();
        out = format!("{}…", trunc.trim_end());
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Mirrors `zerg.provider_contract.session_title.sanitize_timeline_title`.
pub fn sanitize_timeline_title(text: Option<&str>, max_words: usize) -> Option<String> {
    let title = sanitize_title(text, max_words)?;
    if is_path_like_title(&title) {
        None
    } else {
        Some(title)
    }
}

pub const MAX_TITLE_ATTEMPTS: i64 = 5;
pub const TITLE_ROW_TRANSIENT_RETRY_DELAY_SECS: i64 = 300;
pub const RETRYABLE_TITLE_ROW_ERRORS: &[&str] = &["empty_model_response"];
pub const TITLE_DEPENDENCY_USE_CASE: &str = "session_title";
pub const TITLE_DEPENDENCY_PROBE_DELAY_SECS: i64 = 60;
pub const TITLE_DEPENDENCY_AVAILABILITY_PROBE_DELAY_SECS: i64 = 5;
pub const TITLE_DEPENDENCY_LEGACY_REPAIR_VERSION: i64 = 2;
pub const TITLE_BACKLOG_DEGRADED_AFTER_SECS: i64 = 300;
/// A live-only Console session is titleable from its accepted first prompt for
/// this long before transcript ingest owns the obligation.
pub const LIVE_CONSOLE_TITLE_WINDOW_SECS: i64 = 15 * 60;
pub const LIVE_CONSOLE_TITLE_RETRY_DELAY_SECS: i64 = 300;
pub const LIVE_CONSOLE_TITLE_TERMINAL_RETRY_SECS: i64 = 24 * 3600;

pub fn is_resume_seed_marker(text: Option<&str>) -> bool {
    match text {
        Some(t) if !t.is_empty() => t.contains(RESUME_SEED_TOKEN),
        _ => false,
    }
}

/// Mirrors `zerg.provider_contract.session_title.is_path_like_title`:
/// `^(?:/(?:Users|home|private|tmp|var)/[^\s]+|[A-Za-z]:[\\/][^\s]+)$`
pub fn is_path_like_title(text: &str) -> bool {
    let stripped = text.trim();
    if stripped.is_empty() || stripped.chars().any(char::is_whitespace) {
        return false;
    }
    let unix_prefixes = ["/Users/", "/home/", "/private/", "/tmp/", "/var/"];
    if unix_prefixes
        .iter()
        .any(|p| stripped.starts_with(p) && stripped.len() > p.len())
    {
        return true;
    }
    let bytes = stripped.as_bytes();
    bytes.len() >= 4
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

/// Mirrors `_title_anchor_replaceable` in `store_mixins/_storage_render.py`.
pub fn is_title_anchor_replaceable(
    anchor_title: Option<&str>,
    anchor_title_source: Option<&str>,
) -> bool {
    let anchor = anchor_title.unwrap_or("");
    anchor.is_empty()
        || anchor_title_source == Some("provider")
        || anchor.starts_with("<｜")
        || anchor.starts_with("<|")
}

pub fn is_retryable_title_row_error(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    RETRYABLE_TITLE_ROW_ERRORS.contains(&lower.as_str())
}

/// Compute retry delay in seconds for a non-terminal title failure.
/// Returns `None` when `reason == "no_meaningful_user_text"` (no retry scheduled).
pub fn compute_title_retry_delay_secs(reason: &str, attempts: i64) -> Option<i64> {
    if reason == "no_meaningful_user_text" {
        return None;
    }
    if is_retryable_title_row_error(reason) {
        if attempts >= MAX_TITLE_ATTEMPTS {
            return Some(TITLE_ROW_TRANSIENT_RETRY_DELAY_SECS);
        }
        return Some(1_i64 << attempts.clamp(0, 10));
    }
    Some((1_i64 << attempts.clamp(0, 5)).min(30))
}

#[derive(Debug, Clone)]
pub struct TitleCandidateRow {
    pub session_id: String,
    pub title_source_text: Option<String>,
    pub first_user_message_preview: Option<String>,
    pub provider: String,
    pub project: Option<String>,
    pub git_branch: Option<String>,
    pub machine_id: Option<String>,
    pub title_attempt_count: i64,
}

/// Post-LIMIT filter and projection matching `StorageMixin.list_storage_title_candidates`.
pub fn project_title_candidates(rows: Vec<TitleCandidateRow>) -> Vec<Value> {
    rows.into_iter()
        .filter(|row| {
            let preview = row.first_user_message_preview.as_deref().unwrap_or("");
            !preview.trim().is_empty() && !is_resume_seed_marker(Some(preview))
        })
        .map(|row| {
            let first_user_message = match row.title_source_text {
                Some(ref s) if !s.is_empty() => Value::String(s.clone()),
                _ => match row.first_user_message_preview {
                    Some(ref p) => Value::String(p.clone()),
                    None => Value::Null,
                },
            };
            json!({
                "session_id": row.session_id,
                "first_user_message": first_user_message,
                "provider": row.provider,
                "project": row.project,
                "git_branch": row.git_branch,
                "machine_id": row.machine_id,
                "attempt_count": row.title_attempt_count,
                "canonical_title_eligible": true,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automated_message_titles_use_the_request_even_with_a_stale_tag_as_anchor() {
        let tag = r#"<automated source="test-runner">"#;
        let prompt = format!("{tag}\nCheck the latest run\n</automated>");
        assert_eq!(
            sanitize_title(Some(&prompt), 6).as_deref(),
            Some("Check the latest run")
        );
        assert_eq!(sanitize_title(Some(tag), 6), None);
        let (title, source, _) = resolve_timeline_title(Some(tag), Some(tag), Some(&prompt), None);
        assert_eq!(title, "Check the latest run");
        assert_eq!(source, "prompt");
        assert_eq!(
            resolve_timeline_title(Some("My title"), None, Some(&prompt), None).0,
            "My title"
        );
    }

    #[test]
    fn filters_resume_seed_and_blank_previews() {
        let rows = vec![
            TitleCandidateRow {
                session_id: "s1".into(),
                title_source_text: None,
                first_user_message_preview: Some("   ".into()),
                provider: "claude".into(),
                project: None,
                git_branch: None,
                machine_id: None,
                title_attempt_count: 0,
            },
            TitleCandidateRow {
                session_id: "s2".into(),
                title_source_text: Some("full prompt".into()),
                first_user_message_preview: Some("hello".into()),
                provider: "claude".into(),
                project: Some("zerg".into()),
                git_branch: Some("main".into()),
                machine_id: Some("cinder".into()),
                title_attempt_count: 1,
            },
        ];
        let out = project_title_candidates(rows);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["session_id"], "s2");
        assert_eq!(out[0]["first_user_message"], "full prompt");
    }

    #[test]
    fn path_like_title_and_replaceable_rules_match_python() {
        assert!(is_path_like_title("/Users/davidrose/git/zerg"));
        assert!(is_path_like_title("/tmp/run-123"));
        assert!(is_path_like_title(r"C:\Users\dev\app"));
        assert!(!is_path_like_title("Fix /Users/david/app bug"));
        assert!(!is_path_like_title("Refactor catalogd writer"));

        assert!(is_title_anchor_replaceable(None, None));
        assert!(is_title_anchor_replaceable(Some(""), None));
        assert!(is_title_anchor_replaceable(Some("Native"), Some("provider")));
        assert!(is_title_anchor_replaceable(Some("<|im_end|>"), Some("ai")));
        assert!(!is_title_anchor_replaceable(Some("Real AI Title"), Some("ai")));

        assert_eq!(compute_title_retry_delay_secs("no_meaningful_user_text", 1), None);
        assert_eq!(compute_title_retry_delay_secs("empty_model_response", 2), Some(4));
        assert_eq!(compute_title_retry_delay_secs("empty_model_response", 5), Some(300));
        assert_eq!(compute_title_retry_delay_secs("bad_json", 4), Some(16));
        assert_eq!(compute_title_retry_delay_secs("bad_json", 5), Some(30));
    }
}
