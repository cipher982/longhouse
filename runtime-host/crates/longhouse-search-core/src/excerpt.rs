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

/// Find the most query terms that fit on a recall card. Work on the original
/// render text before clipping. Only matching offsets in one card need tracking,
/// even for a multi-megabyte turn.
pub fn recall_excerpt(fields: &[&str], query: &str) -> Option<String> {
    use crate::recall::RECALL_SEARCH_SNIPPET_BYTES;
    use std::collections::HashMap;

    // Reserve room for both ellipses and rounding a UTF-8 boundary.
    let budget = RECALL_SEARCH_SNIPPET_BYTES - "…  …".len();
    let query = query.trim().trim_matches(['"', '\'']);
    if query.is_empty() {
        return None;
    }
    // A substring inside a longer token (e.g. "port" in "report") need
    // not be the FTS hit. Prefer a literal at token boundaries in either field.
    if query.len() <= budget {
        for &text in fields {
            for (start, _) in text.match_indices(query) {
                let end = start + query.len();
                if !text[..start].ends_with(char::is_alphanumeric)
                    && !text[end..].starts_with(char::is_alphanumeric)
                {
                    return Some(card_window(text, start, end, budget));
                }
            }
        }
    }
    let terms: HashSet<_> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(fold_token)
        .collect();
    let mut best = None;
    let mut best_count = 0;
    let mut ascii = String::new();
    for &text in fields {
        let mut latest = HashMap::new();
        let mut start = 0;
        for (end, ch) in text.char_indices().chain([(text.len(), ' ')]) {
            if ch.is_alphanumeric() {
                continue;
            }
            let word = &text[start..end];
            let pos = start;
            start = end + ch.len_utf8();
            if word.is_empty() || word.len() > budget {
                continue;
            }
            let folded;
            let key = if word.is_ascii() {
                ascii.clear();
                ascii.push_str(word);
                ascii.make_ascii_lowercase();
                ascii.as_str()
            } else {
                folded = fold_token(word);
                folded.as_str()
            };
            let Some(term) = terms.get(key) else {
                continue;
            };
            latest.insert(term, pos);
            latest.retain(|_, at| end - *at <= budget);
            if latest.len() > best_count {
                best_count = latest.len();
                let first = *latest.values().min().unwrap();
                if best_count == terms.len() {
                    return Some(card_window(text, first, end, budget));
                }
                best = Some((text, first, end));
            }
        }
    }
    best.map(|(text, start, end)| card_window(text, start, end, budget))
}

fn card_window(text: &str, start: usize, end: usize, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_owned();
    }
    let padding = (budget - (end - start)) / 2;
    let mut left = start.saturating_sub(padding).min(text.len() - budget);
    while !text.is_char_boundary(left) {
        left += 1;
    }
    let mut right = (left + budget).min(text.len());
    while !text.is_char_boundary(right) {
        right -= 1;
    }
    let prefix = if left > 0 { "… " } else { "" };
    let suffix = if right < text.len() { " …" } else { "" };
    format!("{prefix}{}{suffix}", &text[left..right])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recall_cards_keep_the_hit_and_utf8_boundaries_in_long_fields() {
        let text = format!("{}FEATURE_FLAG{}", "🧭".repeat(5000), "好".repeat(500));
        let snippet = recall_excerpt(&["unrelated", &text], "FEATURE_FLAG").unwrap();
        assert!(snippet.contains("FEATURE_FLAG"));
        assert!(snippet.starts_with('…') && snippet.ends_with('…'));
        assert!(snippet.len() <= crate::recall::RECALL_SEARCH_SNIPPET_BYTES);
        let snippet = recall_excerpt(&["flag", "Café: flag"], "cafe FLAG").unwrap();
        assert_eq!(snippet, "Café: flag");
        assert_eq!(
            recall_excerpt(&["report", "PORT 8443"], "port").unwrap(),
            "PORT 8443"
        );
        assert_eq!(recall_excerpt(&["no evidence"], "missing"), None);
    }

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
