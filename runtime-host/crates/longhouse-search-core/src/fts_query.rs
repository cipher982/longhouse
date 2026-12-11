//! Pure FTS5 query compiler matching Python's `_fts_query` / `_compile_fts_query`.

/// Extract Unicode `\w+` word tokens (alphanumeric or `_`, matching Python `re.findall(r"\w+", ..., re.UNICODE)`).
pub fn extract_word_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        let is_word = ch.is_alphanumeric() || ch == '_';
        match (start, is_word) {
            (None, true) => start = Some(idx),
            (Some(s), false) => {
                spans.push((s, idx));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        spans.push((s, text.len()));
    }
    spans
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledFtsQuery {
    pub fts_expr: String,
    pub query_token_count: usize,
    pub compiled_token_count: usize,
}

/// Compile raw user search text into an FTS5 MATCH expression.
///
/// Every token is quoted so FTS5 never interprets user words (`AND`, `OR`, `NOT`, `NEAR`)
/// as operators. Multi-token explicitly quoted strings or compact identifiers (no whitespace,
/// e.g. `foo-bar`, `path/to/file.rs`) collapse into a single phrase match.
pub fn compile_fts_query(raw: &str) -> CompiledFtsQuery {
    let spans = extract_word_spans(raw);
    let tokens: Vec<&str> = spans.iter().map(|&(s, e)| &raw[s..e]).collect();
    if tokens.is_empty() {
        return CompiledFtsQuery {
            fts_expr: String::new(),
            query_token_count: 0,
            compiled_token_count: 0,
        };
    }
    let stripped = raw.trim();
    let explicitly_quoted = stripped.len() >= 2
        && ((stripped.starts_with('"') && stripped.ends_with('"'))
            || (stripped.starts_with('\'') && stripped.ends_with('\'')));
    let compact_identifier = !stripped.chars().any(char::is_whitespace);

    let fts_expr = if tokens.len() > 1 && (explicitly_quoted || compact_identifier) {
        format!("\"{}\"", tokens.join(" "))
    } else {
        tokens
            .iter()
            .map(|t| format!("\"{t}\""))
            .collect::<Vec<_>>()
            .join(" ")
    };

    CompiledFtsQuery {
        fts_expr,
        query_token_count: tokens.len(),
        compiled_token_count: tokens.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_every_token_and_neutralizes_operators() {
        let c = compile_fts_query("NOT NULL OR rust");
        assert_eq!(c.fts_expr, "\"NOT\" \"NULL\" \"OR\" \"rust\"");
        assert_eq!(c.query_token_count, 4);
    }

    #[test]
    fn collapses_compact_identifier_and_quoted_phrases() {
        assert_eq!(
            compile_fts_query("longhouse-searchd").fts_expr,
            "\"longhouse searchd\""
        );
        assert_eq!(
            compile_fts_query("\"exact phrase match\"").fts_expr,
            "\"exact phrase match\""
        );
        assert_eq!(
            compile_fts_query("'single quoted'").fts_expr,
            "\"single quoted\""
        );
    }

    #[test]
    fn empty_or_punctuation_only_returns_empty() {
        let c = compile_fts_query("   --- !!! ");
        assert_eq!(c.fts_expr, "");
        assert_eq!(c.query_token_count, 0);
    }
}
