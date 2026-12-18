//! Centralized byte caps and UTF-8-safe truncation helpers.

use serde_json::Value;

pub const TOOL_INPUT_TEXT_MAX_BYTES: usize = 16_384;
/// Tool output indexed per event. About 92% of indexed tokens are
/// tool output, and tool output stays fully indexed up to this cap because
/// lower caps change what can be found. Raising it to 64 KB bought one more
/// recall@10 hit (24 to 25) but grew the index 22% and put cold p95 at the
/// eval gate's 2.5 s. Search stores references into render objects, never the
/// text, so this only bounds postings.
pub const FTS_TOOL_OUTPUT_MAX_BYTES: usize = 8 * 1024;
pub const WORKLOG_PAGE_BYTES: usize = 700_000;
pub const WORKLOG_EVENT_CONTENT_BYTES: usize = 128 * 1024;
pub const WORKLOG_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;
pub const WORKLOG_SNAPSHOT_MAX_PAGES: usize = 200;
pub const WORKLOG_SNAPSHOT_TTL_SECONDS: f64 = 120.0;
pub const WORKLOG_SNAPSHOT_LIMIT: usize = 8;
pub const EMBEDDING_SOURCE_PAGE_BYTES: usize = 6 * 1024 * 1024;

pub const WORKLOG_TRUNCATION_MARKER: &str =
    "\n\n[Longhouse worklog export truncated oversized message]";
pub const RECALL_TRUNCATION_MARKER: &str = " …[truncated]";

/// Clip a UTF-8 string to at most `max_bytes` without splitting a multi-byte character.
pub fn clip_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Truncate `value` to `max_bytes` with `RECALL_TRUNCATION_MARKER`, returning `(result, truncated, full_bytes)`.
pub fn truncate_utf8_with_recall_marker(value: &str, max_bytes: usize) -> (String, bool, usize) {
    let full_bytes = value.len();
    if full_bytes <= max_bytes {
        return (value.to_string(), false, full_bytes);
    }
    let marker_len = RECALL_TRUNCATION_MARKER.len();
    if max_bytes <= marker_len {
        return (clip_utf8(value, max_bytes).to_string(), true, full_bytes);
    }
    let prefix = clip_utf8(value, max_bytes - marker_len);
    (
        format!("{prefix}{RECALL_TRUNCATION_MARKER}"),
        true,
        full_bytes,
    )
}

/// Bound a worklog event's `content_text` to `WORKLOG_EVENT_CONTENT_BYTES`.
pub fn bounded_worklog_content(value: &str) -> String {
    if value.len() <= WORKLOG_EVENT_CONTENT_BYTES {
        return value.to_string();
    }
    let prefix = clip_utf8(
        value,
        WORKLOG_EVENT_CONTENT_BYTES - WORKLOG_TRUNCATION_MARKER.len(),
    );
    format!("{prefix}{WORKLOG_TRUNCATION_MARKER}")
}

/// Build the FTS `tool_output_text` column value from optional `tool_input_text` and `tool_output_text`.
///
/// Indexing fails open: no tool name is skipped, whatever the provider calls it
/// (Codex reads files through `exec_command` with `cat`/`sed`), so a
/// misclassification could cost bytes but never a silent miss. Dropping long
/// tokens was rejected too: it removes long paths and URLs and does not reliably
/// stop base64.
pub fn fts_tool_text(
    tool_input_text: Option<&str>,
    tool_output_text: Option<&str>,
) -> Option<String> {
    let inp = tool_input_text.map(str::trim).filter(|s| !s.is_empty());
    let out = tool_output_text
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| clip_utf8(s, FTS_TOOL_OUTPUT_MAX_BYTES));
    match (inp, out) {
        (Some(i), Some(o)) => Some(format!("{i}\n{o}")),
        (Some(i), None) => Some(i.to_string()),
        (None, Some(o)) => Some(o.to_string()),
        (None, None) => None,
    }
}

/// Format structured `tool_input_json` into searchable text (mirrors `hydration.py::format_tool_input_text`).
pub fn format_tool_input_text(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if value.is_null() {
        return None;
    }
    if let Some(s) = value.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty())
            .then(|| clip_utf8(trimmed, TOOL_INPUT_TEXT_MAX_BYTES).to_string());
    }
    if let Some(map) = value.as_object() {
        let mut parts = Vec::new();
        for key in ["command", "cmd", "query", "path", "url", "urls", "pattern"] {
            if let Some(item) = map.get(key) {
                if let Some(s) = item.as_str() {
                    let t = s.trim();
                    if !t.is_empty() {
                        parts.push(t.to_string());
                    }
                } else if let Some(arr) = item.as_array() {
                    let joined: Vec<String> = arr
                        .iter()
                        .filter_map(|x| match x {
                            Value::String(s) => Some(s.trim().to_string()),
                            other => Some(other.to_string()),
                        })
                        .filter(|s| !s.is_empty())
                        .collect();
                    if !joined.is_empty() {
                        parts.push(joined.join(" "));
                    }
                }
            }
        }
        if !parts.is_empty() {
            let joined = parts.join("\n");
            return Some(clip_utf8(&joined, TOOL_INPUT_TEXT_MAX_BYTES).to_string());
        }
    }
    let dumped = crate::publish::canonical_json(value);
    (!dumped.is_empty()).then(|| clip_utf8(&dumped, TOOL_INPUT_TEXT_MAX_BYTES).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clip_utf8_never_splits_multibyte() {
        let s = "hello 🚀 world";
        // 🚀 is 4 bytes starting at index 6
        assert_eq!(clip_utf8(s, 8), "hello ");
        assert_eq!(clip_utf8(s, 10), "hello 🚀");
    }

    #[test]
    fn format_tool_input_extracts_priority_keys() {
        let v = json!({"command": "cargo test", "extra": 123});
        assert_eq!(
            format_tool_input_text(Some(&v)).as_deref(),
            Some("cargo test")
        );
    }
}
