//! Small Unicode-safe text truncation and continuation wrapper helpers.

const CONTINUATION_CTX_OPEN: &str = "<longhouse_continuation_context>";
const CONTINUATION_CTX_CLOSE: &str = "</longhouse_continuation_context>";
const CONTINUATION_MSG_OPEN: &str = "<longhouse_user_message>";
const CONTINUATION_MSG_CLOSE: &str = "</longhouse_user_message>";

/// Return the last `max_chars` Unicode scalar values from `text`.
pub fn truncate_tail_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }
    text.chars().skip(char_count - max_chars).collect()
}

/// Wrap a user message with a server-authored continuation context block so the
/// provider sees the context on turn 1 while Longhouse's parser can unwrap back
/// to the exact user message across all providers.
pub fn wrap_continuation_prompt(prefix: &str, user_message: &str) -> String {
    let trimmed_prefix = prefix.trim();
    if trimmed_prefix.is_empty() {
        return user_message.to_string();
    }
    let inner = trimmed_prefix
        .strip_prefix(CONTINUATION_CTX_OPEN)
        .and_then(|rest| rest.strip_suffix(CONTINUATION_CTX_CLOSE))
        .unwrap_or(trimmed_prefix);
    let safe_inner = inner
        .replace(
            CONTINUATION_CTX_CLOSE,
            "&lt;/longhouse_continuation_context&gt;",
        )
        .replace(CONTINUATION_MSG_OPEN, "&lt;longhouse_user_message&gt;")
        .replace(CONTINUATION_MSG_CLOSE, "&lt;/longhouse_user_message&gt;");
    format!(
        "{CONTINUATION_CTX_OPEN}\n{}\n{CONTINUATION_CTX_CLOSE}\n{CONTINUATION_MSG_OPEN}\n{user_message}\n{CONTINUATION_MSG_CLOSE}",
        safe_inner.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::{truncate_tail_chars, wrap_continuation_prompt};
    use crate::pipeline::parser::strip_longhouse_continuation_wrapper;

    #[test]
    fn tail_truncation_keeps_unicode_boundaries() {
        assert_eq!(truncate_tail_chars("before🙂after", 6), "🙂after");
    }

    #[test]
    fn zero_char_truncation_returns_empty() {
        assert_eq!(truncate_tail_chars("hello", 0), "");
    }

    #[test]
    fn continuation_wrapper_roundtrips_cleanly() {
        let wrapped = wrap_continuation_prompt(
            "<longhouse_continuation_context>\nMoved from laptop to workstation.\n</longhouse_continuation_context>",
            "Fix the bug\nwith two lines",
        );
        assert_eq!(
            strip_longhouse_continuation_wrapper(&wrapped),
            Some("Fix the bug\nwith two lines")
        );
    }

    #[test]
    fn continuation_wrapper_survives_quoted_close_tags_in_brief() {
        let hostile_brief = "<longhouse_continuation_context>\nEarlier turn mentioned </longhouse_continuation_context> and <longhouse_user_message>.\n</longhouse_continuation_context>";
        let wrapped = wrap_continuation_prompt(hostile_brief, "Actual user question");
        assert_eq!(
            strip_longhouse_continuation_wrapper(&wrapped),
            Some("Actual user question")
        );
    }

    #[test]
    fn continuation_wrapper_leaves_ordinary_user_text_alone() {
        assert_eq!(
            strip_longhouse_continuation_wrapper("Discuss <longhouse_continuation_context> tags"),
            None
        );
    }
}
