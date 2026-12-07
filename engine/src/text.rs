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
    let context_block = if trimmed_prefix.starts_with(CONTINUATION_CTX_OPEN)
        && trimmed_prefix.ends_with(CONTINUATION_CTX_CLOSE)
    {
        trimmed_prefix.to_string()
    } else {
        format!("{CONTINUATION_CTX_OPEN}\n{trimmed_prefix}\n{CONTINUATION_CTX_CLOSE}")
    };
    format!("{context_block}\n{CONTINUATION_MSG_OPEN}\n{user_message}\n{CONTINUATION_MSG_CLOSE}")
}

/// Strip a Longhouse continuation context wrapper from a user message,
/// returning only what the user actually typed.
pub fn strip_longhouse_continuation_wrapper(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    if !trimmed.starts_with(CONTINUATION_CTX_OPEN) {
        return None;
    }
    let close_ctx = trimmed.find(CONTINUATION_CTX_CLOSE)?;
    let after_ctx = trimmed[close_ctx + CONTINUATION_CTX_CLOSE.len()..].trim_start();
    let after_open = after_ctx.strip_prefix(CONTINUATION_MSG_OPEN)?;
    let body = after_open.strip_prefix('\n').unwrap_or(after_open);
    let body = body.trim_end().strip_suffix(CONTINUATION_MSG_CLOSE)?;
    let body = body.strip_suffix('\n').unwrap_or(body);
    Some(body)
}

#[cfg(test)]
mod tests {
    use super::{
        strip_longhouse_continuation_wrapper, truncate_tail_chars, wrap_continuation_prompt,
    };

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
    fn continuation_wrapper_leaves_ordinary_user_text_alone() {
        assert_eq!(
            strip_longhouse_continuation_wrapper("Discuss <longhouse_continuation_context> tags"),
            None
        );
    }
}
