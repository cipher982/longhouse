//! Thin re-export of [`longhouse_core::text`].

pub use longhouse_core::text::*;

#[cfg(test)]
mod tests {
    use super::wrap_continuation_prompt;
    use crate::pipeline::parser::strip_longhouse_continuation_wrapper;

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
