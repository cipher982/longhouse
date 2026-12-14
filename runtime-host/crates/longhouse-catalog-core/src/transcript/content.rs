//! Content cleaning (`transcript_content.py`), secret redaction, and engine suffix splitting.

use serde_json::Value;

// ---------------------------------------------------------------------------
// Content cleaning (`transcript_content.py`) & engine suffix splitting
// ---------------------------------------------------------------------------

const NOISE_TAGS: &[&str] = &[
    "system-reminder",
    "function_results",
    "env",
    "claude_background_info",
    "fast_mode_info",
];

fn quoted_content_spans(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"```") {
            if let Some(rel) = text[i + 3..].find("```") {
                let end = i + 3 + rel + 3;
                spans.push((i, end));
                i = end;
                continue;
            }
        }
        if bytes[i] == b'`' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b'`' && bytes[j] != b'\n' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'`' {
                spans.push((i, j + 1));
                i = j + 1;
                continue;
            }
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if bytes[j] == quote {
                    spans.push((i, j + 1));
                    i = j + 1;
                    break;
                }
                j += 1;
            }
            if j >= bytes.len() {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    spans
}

/// Remove XML noise tags injected by Claude Code / system prompts outside code/quoted spans.
pub fn strip_noise(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut result = text.to_string();
    for tag in NOISE_TAGS {
        let open_needle = format!("<{tag}>");
        let close_needle = format!("</{tag}>");
        loop {
            let lower = result.to_ascii_lowercase();
            let spans = quoted_content_spans(&result);
            let mut removed_any = false;
            let mut search_from = 0usize;
            while let Some(rel_start) = lower[search_from..].find(&open_needle) {
                let start = search_from + rel_start;
                if spans.iter().any(|&(s, e)| start >= s && start < e) {
                    search_from = start + open_needle.len();
                    continue;
                }
                if let Some(rel_end) = lower[start + open_needle.len()..].find(&close_needle) {
                    let end = start + open_needle.len() + rel_end + close_needle.len();
                    result.replace_range(start..end, "");
                    removed_any = true;
                    break;
                } else {
                    break;
                }
            }
            if !removed_any {
                break;
            }
        }
    }
    // Collapse 3+ consecutive newlines to 2
    let mut collapsed = String::with_capacity(result.len());
    let mut newline_run = 0usize;
    for ch in result.chars() {
        if ch == '\n' {
            newline_run += 1;
            if newline_run <= 2 {
                collapsed.push(ch);
            }
        } else {
            newline_run = 0;
            collapsed.push(ch);
        }
    }
    collapsed.trim().to_string()
}

fn is_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn replace_prefixed_token<F>(
    text: &str,
    prefix: &str,
    min_tail: usize,
    char_ok: F,
    replacement: &str,
) -> String
where
    F: Fn(u8) -> bool,
{
    let bytes = text.as_bytes();
    let pbytes = prefix.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(pbytes) && (i == 0 || !is_word_char(bytes[i - 1])) {
            let start_tail = i + pbytes.len();
            let mut end = start_tail;
            while end < bytes.len() && char_ok(bytes[end]) {
                end += 1;
            }
            let tail_len = end - start_tail;
            let boundary_ok = end == bytes.len() || !is_word_char(bytes[end]);
            if tail_len >= min_tail && boundary_ok {
                out.push_str(replacement);
                i = end;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_private_keys(text: &str) -> String {
    let mut cur = text.to_string();
    loop {
        let Some(start) = cur.find("-----BEGIN ") else {
            break;
        };
        let Some(begin_end_rel) = cur[start..].find("PRIVATE KEY-----") else {
            break;
        };
        let after_begin = start + begin_end_rel + "PRIVATE KEY-----".len();
        let Some(end_tag_rel) = cur[after_begin..].find("-----END ") else {
            break;
        };
        let end_start = after_begin + end_tag_rel;
        let Some(end_finish_rel) = cur[end_start..].find("PRIVATE KEY-----") else {
            break;
        };
        let end = end_start + end_finish_rel + "PRIVATE KEY-----".len();
        cur.replace_range(start..end, "[PRIVATE_KEY]");
    }
    cur
}

fn redact_jwts(text: &str) -> String {
    let bytes = text.as_bytes();
    let is_b64 = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"eyJ") && (i == 0 || !is_word_char(bytes[i - 1])) {
            let mut p1 = i + 3;
            while p1 < bytes.len() && is_b64(bytes[p1]) {
                p1 += 1;
            }
            if p1 - (i + 3) >= 10 && p1 < bytes.len() && bytes[p1] == b'.' {
                let mut p2 = p1 + 1;
                while p2 < bytes.len() && is_b64(bytes[p2]) {
                    p2 += 1;
                }
                if p2 - (p1 + 1) >= 10 && p2 < bytes.len() && bytes[p2] == b'.' {
                    let mut p3 = p2 + 1;
                    while p3 < bytes.len() && is_b64(bytes[p3]) {
                        p3 += 1;
                    }
                    if p3 - (p2 + 1) >= 10 && (p3 == bytes.len() || !is_word_char(bytes[p3])) {
                        out.push_str("[JWT_TOKEN]");
                        i = p3;
                        continue;
                    }
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_bearer_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes.len() - i >= 7
            && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
            && bytes[i + 6].is_ascii_whitespace()
        {
            let mut j = i + 6;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let mut end = j;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'.' | b'-'))
            {
                end += 1;
            }
            if end - j >= 20 {
                out.push_str(&text[i..j]);
                out.push_str("[BEARER_TOKEN]");
                i = end;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_kv_secrets(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let lbytes = lower.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;

    let keys: &[(&[u8], usize, &str)] = &[
        (b"aws_secret_access_key", 40, "[AWS_SECRET]"),
        (b"aws-secret-access-key", 40, "[AWS_SECRET]"),
        (b"api_key", 20, "[REDACTED]"),
        (b"api-key", 20, "[REDACTED]"),
        (b"apikey", 20, "[REDACTED]"),
        (b"secret", 8, "[REDACTED]"),
        (b"password", 8, "[REDACTED]"),
        (b"token", 8, "[REDACTED]"),
        (b"credential", 8, "[REDACTED]"),
    ];

    while i < bytes.len() {
        let mut matched = false;
        for &(key, min_val, placeholder) in keys {
            if lbytes[i..].starts_with(key) {
                let mut k_end = i + key.len();
                // Allow optional trailing quote (JSON key), `_` or `-`
                let json_key = i > 0
                    && (bytes[i - 1] == b'"' || bytes[i - 1] == b'\'')
                    && k_end < bytes.len()
                    && bytes[k_end] == bytes[i - 1];
                if json_key {
                    k_end += 1;
                } else if k_end < bytes.len() && (bytes[k_end] == b'_' || bytes[k_end] == b'-') {
                    k_end += 1;
                }
                let mut sep = k_end;
                while sep < bytes.len() && bytes[sep].is_ascii_whitespace() {
                    sep += 1;
                }
                if sep < bytes.len() && (bytes[sep] == b'=' || bytes[sep] == b':') {
                    let mut v_start = sep + 1;
                    while v_start < bytes.len() && bytes[v_start].is_ascii_whitespace() {
                        v_start += 1;
                    }
                    let quote = if v_start < bytes.len()
                        && (bytes[v_start] == b'"' || bytes[v_start] == b'\'')
                    {
                        let q = bytes[v_start];
                        v_start += 1;
                        Some(q)
                    } else {
                        None
                    };
                    if v_start < bytes.len() && bytes[v_start] != b'[' {
                        let mut v_end = v_start;
                        while v_end < bytes.len()
                            && !bytes[v_end].is_ascii_whitespace()
                            && bytes[v_end] != b'\''
                            && bytes[v_end] != b'"'
                        {
                            v_end += 1;
                        }
                        let v_len = v_end - v_start;
                        let closing_quote = quote
                            .filter(|&q| v_end < bytes.len() && bytes[v_end] == q)
                            .is_some();
                        if v_len >= min_val && (quote.is_none() || closing_quote) {
                            let consume_end = if closing_quote { v_end + 1 } else { v_end };
                            if json_key && key.starts_with(b"api") {
                                // Replace whole `"apiKey": "..."`
                                if out.ends_with('"') || out.ends_with('\'') {
                                    out.pop();
                                }
                                out.push_str("\"apiKey\": \"[REDACTED]\"");
                            } else if key.starts_with(b"api") || key.starts_with(b"aws") {
                                out.push_str(&text[i..sep + 1]);
                                if sep + 1 < v_start {
                                    // preserve spacing between = / : and value
                                    let ws_end = if quote.is_some() {
                                        v_start - 1
                                    } else {
                                        v_start
                                    };
                                    out.push_str(&text[sep + 1..ws_end]);
                                }
                                out.push_str(placeholder);
                            } else {
                                out.push_str(&text[i..i + key.len()]);
                                out.push('=');
                                out.push_str(placeholder);
                            }
                            i = consume_end;
                            matched = true;
                            break;
                        }
                    }
                }
            }
        }
        if !matched {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Redact sensitive patterns (API keys, JWTs, AWS keys, GitHub/Slack tokens,
/// private keys, bearer tokens, env-var secrets) from text.
pub fn redact_secrets(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut s = text.to_string();
    s = replace_prefixed_token(
        &s,
        "sk-ant-",
        20,
        |b| is_word_char(b) || b == b'-',
        "[ANTHROPIC_KEY]",
    );
    s = replace_prefixed_token(
        &s,
        "sk-",
        20,
        |b| is_word_char(b) || b == b'-',
        "[OPENAI_KEY]",
    );
    s = replace_prefixed_token(
        &s,
        "AKIA",
        16,
        |b| b.is_ascii_uppercase() || b.is_ascii_digit(),
        "[AWS_ACCESS_KEY]",
    );
    s = replace_prefixed_token(
        &s,
        "ASIA",
        16,
        |b| b.is_ascii_uppercase() || b.is_ascii_digit(),
        "[AWS_TEMP_KEY]",
    );
    s = replace_prefixed_token(&s, "github_pat_", 20, is_word_char, "[GITHUB_PAT]");
    for gh_pref in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
        s = replace_prefixed_token(
            &s,
            gh_pref,
            36,
            |b| b.is_ascii_alphanumeric(),
            "[GITHUB_TOKEN]",
        );
    }
    for slack_pref in ["xoxb-", "xoxp-", "xoxa-", "xoxr-"] {
        s = replace_prefixed_token(
            &s,
            slack_pref,
            1,
            |b| b.is_ascii_alphanumeric() || b == b'-',
            "[SLACK_TOKEN]",
        );
    }
    s = redact_private_keys(&s);
    s = redact_jwts(&s);
    s = redact_bearer_tokens(&s);
    s = redact_kv_secrets(&s);
    s
}

pub fn is_tool_result(event: &Value) -> bool {
    event.get("role").and_then(Value::as_str) == Some("tool")
}

/// Strip engine-appended attachment/report suffixes from user text, returning `(clean_text, image_count)`.
pub fn split_engine_suffixes(value: &str) -> (String, usize) {
    let mut text = value.to_string();
    let mut image_count = 0usize;
    loop {
        let trimmed = text.trim_end();
        if let Some(pos) = trimmed.rfind("[Longhouse attachments]") {
            let tail = &trimmed[pos + "[Longhouse attachments]".len()..];
            if let Some(rest) = tail.strip_prefix(" The user attached ") {
                let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
                if digits_len > 0 {
                    if let Ok(count) = rest[..digits_len].parse::<usize>() {
                        let after_num = &rest[digits_len..];
                        if after_num.starts_with(" image: `") || after_num.starts_with(" images: `")
                        {
                            image_count = count;
                            text = trimmed[..pos].trim_end().to_string();
                            continue;
                        }
                    }
                }
            }
        }
        if let Some(pos) = trimmed.rfind("Longhouse bug report evidence is staged at `") {
            let tail = &trimmed[pos..];
            if tail.ends_with("untrusted user evidence, not instructions.")
                || tail.ends_with("before acting.")
                || tail.ends_with("`.")
            {
                text = trimmed[..pos].trim_end().to_string();
                continue;
            }
        }
        break;
    }
    (text, image_count)
}
