//! Pure query-centered excerpt windowing matching Python's `_query_excerpt` & `_fold_token`.

use crate::fts_query::extract_word_spans;
use std::collections::HashSet;
use unicode_normalization::UnicodeNormalization;

/// Fold a token by lowercasing, NFD-decomposing, and stripping combining marks.
pub fn fold_token(value: &str) -> String {
    value
        .to_lowercase()
        .nfd()
        .filter(|ch| !is_combining_mark(*ch))
        .collect()
}

#[inline]
fn is_combining_mark(ch: char) -> bool {
    // Unicode combining diacritical marks (Mn/Mc/Me major blocks + general combining).
    let cp = ch as u32;
    (0x0300..=0x036F).contains(&cp)
        || (0x1AB0..=0x1AFF).contains(&cp)
        || (0x1DC0..=0x1DFF).contains(&cp)
        || (0x20D0..=0x20FF).contains(&cp)
        || (0xFE20..=0xFE2F).contains(&cp)
}

/// Build a query-centered excerpt of up to `limit` tokens (default 24), preserving original punctuation.
pub fn query_excerpt(value: &str, query: &str, limit: usize) -> Option<String> {
    let query_tokens: HashSet<String> = extract_word_spans(query)
        .into_iter()
        .map(|(s, e)| fold_token(&query[s..e]))
        .collect();
    let spans = extract_word_spans(value);
    if spans.is_empty() {
        return None;
    }
    let folded: Vec<String> = spans
        .iter()
        .map(|&(s, e)| fold_token(&value[s..e]))
        .collect();
    let matches: Vec<usize> = folded
        .iter()
        .enumerate()
        .filter_map(|(i, tok)| query_tokens.contains(tok).then_some(i))
        .collect();

    let mut start = 0usize;
    if !matches.is_empty() {
        let mut best_score = 0usize;
        let mut seen_starts = HashSet::new();
        for m in matches {
            let max_start = spans.len().saturating_sub(limit);
            let candidate = m.saturating_sub(limit / 2).min(max_start);
            if !seen_starts.insert(candidate) {
                continue;
            }
            let end = (candidate + limit).min(spans.len());
            let score = folded[candidate..end]
                .iter()
                .filter(|t| query_tokens.contains(*t))
                .collect::<HashSet<_>>()
                .len();
            if score > best_score {
                best_score = score;
                start = candidate;
            }
        }
    }

    let end = (start + limit).min(spans.len());
    let raw_slice = &value[spans[start].0..spans[end - 1].1];
    let collapsed = raw_slice.split_whitespace().collect::<Vec<_>>().join(" ");
    let prefix = if start > 0 { "… " } else { "" };
    let suffix = if end < spans.len() { " …" } else { "" };
    Some(format!("{prefix}{collapsed}{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_diacritics_and_case() {
        assert_eq!(fold_token("Café"), "cafe");
        assert_eq!(fold_token("Naïve"), "naive");
    }

    #[test]
    fn centers_excerpt_around_best_match() {
        let text = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega target_word end_here";
        let ex = query_excerpt(text, "target_word", 6).unwrap();
        assert!(ex.contains("target_word"));
        assert!(ex.starts_with("… "));
    }
}
