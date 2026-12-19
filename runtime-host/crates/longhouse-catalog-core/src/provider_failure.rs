//! Single canonical provider failure classifier and description layer.
//!
//! Every surface that tells a user why a turn or request stopped (session
//! status badge, timeline notice, failed Console turn receipt, crashed run
//! notice) classifies the provider's own words here so all surfaces agree and
//! always keep the provider's words alongside the headline and advice.

use serde_json::Value;

/// Failure classes a machine sleep may re-explain as `machine_slept`. Only a
/// vague failure (server, network, crash, other) is explained by a sleep: a
/// usage limit, rejected sign-in or missing model keeps its own class even when
/// it lands during a sleep, because sleeping did not cause it.
///
/// Incident, 2026-12-09: a laptop idle-slept mid-reply and Claude Code wrote
/// "API Error: Your computer went to sleep mid-response". That line matched the
/// server class, so it showed as "Provider unavailable" although the provider
/// was fine. The server describes a failure once (`describe_failure`) and every
/// surface shows what it serves, so there is no second classification table.
pub const SLEEP_EXPLAINABLE_CLASSES: &[&str] = &["server", "network", "crash", "other"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescribedFailure {
    pub failure_class: &'static str,
    pub code: &'static str,
    pub headline: String,
    pub sentence: String,
    pub words: String,
}

pub fn failure_code(cls: &str) -> &'static str {
    match cls {
        "machine_slept" => "machine_slept",
        "auth" => "provider_auth_invalid",
        "quota" => "provider_quota_exceeded",
        "rate_limit" => "provider_rate_limited",
        "model" => "provider_model_unavailable",
        "client_update" => "provider_update_required",
        "server" => "provider_unavailable",
        "network" => "provider_unreachable",
        "crash" => "provider_crashed",
        _ => "provider_error",
    }
}

pub fn failure_class_of_code(code: Option<&str>) -> Option<&'static str> {
    match code.unwrap_or("") {
        "machine_slept" => Some("machine_slept"),
        "provider_auth_invalid"
        | "provider_auth_required"
        | "provider_auth_missing"
        | "provider_auth_helper_failed" => Some("auth"),
        "provider_quota_exceeded" => Some("quota"),
        "provider_rate_limited" => Some("rate_limit"),
        "provider_model_unavailable" => Some("model"),
        "provider_update_required" => Some("client_update"),
        "provider_unavailable" => Some("server"),
        "provider_unreachable" => Some("network"),
        "provider_crashed" => Some("crash"),
        "provider_error" => Some("other"),
        _ => None,
    }
}

pub fn known_failure_class(cls: Option<&str>) -> Option<&'static str> {
    match cls.unwrap_or("").trim() {
        "machine_slept" => Some("machine_slept"),
        "auth" => Some("auth"),
        "quota" => Some("quota"),
        "rate_limit" => Some("rate_limit"),
        "model" => Some("model"),
        "client_update" => Some("client_update"),
        "server" => Some("server"),
        "network" => Some("network"),
        "crash" => Some("crash"),
        "other" => Some("other"),
        _ => None,
    }
}

fn contains_word(haystack: &str, word: &str) -> bool {
    let bytes = haystack.as_bytes();
    let wbytes = word.as_bytes();
    if wbytes.is_empty() || wbytes.len() > bytes.len() {
        return false;
    }
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while i + wbytes.len() <= bytes.len() {
        if &bytes[i..i + wbytes.len()] == wbytes {
            let left_ok = i == 0 || !is_word(bytes[i - 1]);
            let right_ok = i + wbytes.len() == bytes.len() || !is_word(bytes[i + wbytes.len()]);
            if left_ok && right_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn contains_5xx_word(haystack: &str) -> bool {
    let bytes = haystack.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    if bytes.len() < 3 {
        return false;
    }
    for i in 0..=bytes.len() - 3 {
        if bytes[i] == b'5' && bytes[i + 1].is_ascii_digit() && bytes[i + 2].is_ascii_digit() {
            let left_ok = i == 0 || !is_word(bytes[i - 1]);
            let right_ok = i + 3 == bytes.len() || !is_word(bytes[i + 3]);
            if left_ok && right_ok {
                return true;
            }
        }
    }
    false
}

pub fn classify_provider_failure(text: Option<&str>) -> &'static str {
    classify_provider_failure_with_status(text, None)
}

pub fn classify_provider_failure_with_status(
    text: Option<&str>,
    status_code: Option<i64>,
) -> &'static str {
    let raw = text.unwrap_or("");
    let mut collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(code) = status_code {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(&code.to_string());
    }
    let h = collapsed.to_ascii_lowercase();

    // 1. machine_slept
    if h.contains("went to sleep")
        || h.contains("sleep mid-response")
        || ["computer", "machine", "laptop", "system"]
            .iter()
            .any(|noun| {
                ["asleep", "sleeping", "suspended"].iter().any(|st| {
                    h.contains(&format!("{noun} {st}"))
                        || h.contains(&format!("{noun} was {st}"))
                        || h.contains(&format!("{noun} is {st}"))
                })
            })
        || ["system", "machine", "laptop"].iter().any(|noun| {
            contains_word(&h, &format!("{noun} sleep"))
                || contains_word(&h, &format!("{noun} went to sleep"))
        })
    {
        return "machine_slept";
    }

    // 2. quota
    if h.contains("insufficient_quota")
        || h.contains("insufficient quota")
        || h.contains("exceeded your current quota")
        || h.contains("credit balance")
        || h.contains("out of credits")
        || h.contains("billing")
        || h.contains("usage_limit")
        || h.contains("usage limit")
        || h.contains("quota_exceeded")
        || h.contains("quota exceeded")
        || h.contains("quota_exhausted")
        || h.contains("quota exhausted")
        || (h.contains("resource_exhausted") && h.contains("quota"))
        || (h.contains("resource exhausted") && h.contains("quota"))
        || h.contains("payment required")
        || contains_word(&h, "402")
        || h.contains("hit your limit")
        || h.contains("hit your usage limit")
        || h.contains("session limit")
        || h.contains("weekly limit")
        || h.contains("daily limit")
        || h.contains("monthly limit")
        || h.contains("-hour limit")
        || h.contains("upgrade to plus")
        || h.contains("upgrade to pro")
        || h.contains("upgrade to max")
        || h.contains("upgrade to team")
        || h.contains("billing_error")
        || h.contains("account_on_hold")
        || h.contains("account is on hold")
    {
        return "quota";
    }

    // 3. auth
    if h.contains("invalid_api_key")
        || h.contains("invalid api key")
        || h.contains("incorrect api key")
        || h.contains("api key not valid")
        || h.contains("api_key_invalid")
        || h.contains("authentication")
        || h.contains("unauthorized")
        || h.contains("unauthorised")
        || h.contains("not logged in")
        || h.contains("please run /login")
        || h.contains("login again")
        || h.contains("log in again")
        || h.contains("permission_denied")
        || h.contains("permission denied")
        || contains_word(&h, "401")
        || contains_word(&h, "403")
        || h.contains("token expired")
        || h.contains("token has expired")
        || h.contains("refresh_token")
        || h.contains("refresh token")
        || h.contains("invalid_grant")
        || h.contains("invalid grant")
        || h.contains("sign in again")
        || h.contains("signin again")
        || h.contains("signed in again")
        || h.contains("signed out")
        || h.contains("logged out")
        || h.contains("re-authenticate")
        || h.contains("reauthenticate")
        || h.contains("session expired")
        || h.contains("authentication_failed")
        || h.contains("oauth_org_not_allowed")
        || h.contains("cloud_credential_error")
    {
        return "auth";
    }

    // 4. rate_limit
    if h.contains("rate_limit")
        || h.contains("rate limit")
        || h.contains("too many requests")
        || contains_word(&h, "429")
        || h.contains("resource_exhausted")
        || h.contains("resource exhausted")
    {
        return "rate_limit";
    }

    // 4b. client_update (before model so "model requires CLI version X+" names the update)
    if h.contains("please update")
        || h.contains("update required")
        || h.contains("upgrade required")
        || h.contains("update your cli")
        || h.contains("minimum version")
        || h.contains("requires version")
        || h.contains("requires claude code")
        || h.contains("outdated client")
        || h.contains("unsupported client version")
    {
        return "client_update";
    }

    // 5. model
    if h.contains("model_not_found")
        || h.contains("model not found")
        || h.contains("unknown model")
        || h.contains("no such model")
        || h.contains("invalid model")
        || h.contains("not_found_error")
        || contains_word(&h, "404")
        || h.find("model ").is_some_and(|idx| {
            let window = &h[idx + 6..(idx + 120).min(h.len())];
            window.contains("does not exist")
                || window.contains("not found")
                || window.contains("not available")
                || window.contains("unavailable")
        })
    {
        return "model";
    }

    // 6. server
    if h.contains("overloaded")
        || h.contains("server_error")
        || h.contains("server error")
        || h.contains("internal error")
        || h.contains("internal server error")
        || h.contains("service unavailable")
        || h.contains("bad gateway")
        || h.contains("gateway timeout")
        || contains_5xx_word(&h)
        || h.contains("unavailable")
    {
        return "server";
    }

    // 7. network
    if h.contains("connection refused")
        || h.contains("connection reset")
        || h.contains("connection closed")
        || h.contains("connection dropped")
        || h.contains("connection error")
        || h.contains("connection failed")
        || h.contains("network")
        || h.contains("timeout")
        || h.contains("timed out")
        || h.contains("time out")
        || h.contains("dns")
        || h.contains("could not resolve")
        || h.contains("stream disconnected")
        || h.contains("stream closed")
        || h.contains("stream ended before")
        || h.contains("stream stalled")
        || h.contains("socket")
        || h.contains("econn")
        || h.contains("unreachable")
        || h.contains("eof")
    {
        return "network";
    }

    // 8. crash
    if h.contains("panic")
        || h.contains("segmentation fault")
        || h.contains("sigsegv")
        || h.contains("sigkill")
        || h.contains("killed")
        || h.contains("core dumped")
        || h.contains("exited unexpectedly")
        || h.contains("crash")
        || h.contains("exited unsuccessfully")
        || h.contains("exited before the turn ended")
        || h.contains("exited during the turn")
    {
        return "crash";
    }

    "other"
}

pub fn provider_display_name(provider_id: Option<&str>, fallback: &str) -> String {
    match provider_id
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "claude" => "Claude Code".to_string(),
        "codex" => "Codex".to_string(),
        "cursor" => "Cursor".to_string(),
        "opencode" => "OpenCode".to_string(),
        "pi" => "Pi".to_string(),
        "omp" => "OMP".to_string(),
        "antigravity" => "Antigravity".to_string(),
        "gemini" => "Gemini".to_string(),
        "" => fallback.to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                None => fallback.to_string(),
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
            }
        }
    }
}

pub fn failure_headline(cls: &str, machine: Option<&str>) -> String {
    if cls == "machine_slept" {
        let name: String = machine
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        return if name.is_empty() {
            "Cut off: the machine went to sleep".to_string()
        } else {
            format!("Cut off: {name} went to sleep")
        };
    }
    match cls {
        "auth" => "Sign-in needed",
        "quota" => "Usage limit reached",
        "rate_limit" => "Rate limited",
        "model" => "Model unavailable",
        "client_update" => "CLI update needed",
        "server" => "Provider unavailable",
        "network" => "Provider unreachable",
        "crash" => "Provider crashed",
        _ => "Provider error",
    }
    .to_string()
}

pub fn failure_advice(cls: &str, provider: Option<&str>, machine: Option<&str>) -> String {
    let agent = provider_display_name(provider, "The agent");
    if cls == "machine_slept" {
        let name: String = machine
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let target = if name.is_empty() {
            "the machine running this session".to_string()
        } else {
            name
        };
        return format!(
            "{agent}'s reply was cut off because {target} went to sleep. Send continue to pick up where it left off."
        );
    }
    match cls {
        "auth" => format!(
            "{agent} could not sign in to its model provider. Sign in again on the machine running this session, then send again."
        ),
        "quota" => format!(
            "{agent}'s account is out of credits or has hit its usage limit. Add credits, wait for the limit to reset, or raise it with the provider, then send again."
        ),
        "rate_limit" => format!(
            "{agent} was rate limited by its model provider. Wait a little, then send again."
        ),
        "model" => format!(
            "{agent} could not use the model this session asked for. Pick a model your account can use, then send again."
        ),
        "client_update" => {
            let target = machine
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("the machine running this session");
            format!(
                "{agent} on {target} needs an update before it can run this model. Update the {agent} CLI on {target}, then send again."
            )
        }
        "server" => format!(
            "{agent}'s model provider is having problems. Try again in a few minutes."
        ),
        "network" => format!(
            "{agent} could not reach its model provider. Check the network on the machine running this session, then send again."
        ),
        "crash" => format!("{agent} stopped unexpectedly. Send again to start it again."),
        _ => format!(
            "{agent} stopped with an error before it replied. Send again; if it keeps failing, check the session on its machine."
        ),
    }
}

fn unwrap_json_error_message(text: &str) -> String {
    if !text.starts_with('{') {
        return text.to_string();
    }
    let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(text) else {
        return text.to_string();
    };
    if let Some(inner) = parsed.get("error") {
        if let Some(msg) = inner
            .as_object()
            .and_then(|o| o.get("message"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return msg.split_whitespace().collect::<Vec<_>>().join(" ");
        }
        if let Some(msg) = inner.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return msg.split_whitespace().collect::<Vec<_>>().join(" ");
        }
    }
    if let Some(msg) = parsed
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return msg.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    text.to_string()
}

pub fn provider_words(detail: Option<&str>, limit: usize) -> String {
    let mut text: String = detail
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for prefix in [
        "run_failed:",
        "provider_launch_failed:",
        "API error:",
        "agy acp handshake failed:",
        "session/set_model failed:",
    ] {
        if text.len() >= prefix.len()
            && text
                .get(..prefix.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
        {
            text = text[prefix.len()..].trim().to_string();
        }
    }
    // Strip `waiting for <Provider> to become ready: ` prefix
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("waiting for ") {
        if let Some(idx) = lower.find(" to become ready:") {
            let after = idx + " to become ready:".len();
            if after <= text.len() {
                text = text[after..].trim().to_string();
            }
        }
    }
    // Strip `Codex turn ended with status <word>: ` prefix
    if let Some(rest) = text.strip_prefix("Codex turn ended with status ") {
        if let Some(colon) = rest.find(':') {
            let status_word = &rest[..colon];
            if !status_word.is_empty()
                && status_word
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                text = rest[colon + 1..].trim().to_string();
            }
        }
    }
    text = unwrap_json_error_message(&text);
    if limit > 1 && text.chars().count() > limit {
        let truncated: String = text.chars().take(limit - 1).collect();
        return format!("{}…", truncated.trim_end());
    }
    text
}

pub fn describe_failure(
    detail: Option<&str>,
    status_code: Option<i64>,
    code: Option<&str>,
    explicit_class: Option<&str>,
    slept: bool,
    provider: Option<&str>,
    machine: Option<&str>,
) -> DescribedFailure {
    let words = provider_words(detail, 400);
    // An explicit non-"other" class (e.g. from OMP's UsageLimit errorId) or a
    // typed code wins over text classification; otherwise text + HTTP status decide.
    let mut cls = known_failure_class(explicit_class)
        .filter(|c| *c != "other")
        .or_else(|| failure_class_of_code(code).filter(|c| *c != "other"))
        .unwrap_or_else(|| classify_provider_failure_with_status(detail, status_code));
    if slept && SLEEP_EXPLAINABLE_CLASSES.contains(&cls) {
        cls = "machine_slept";
    }
    DescribedFailure {
        failure_class: cls,
        code: failure_code(cls),
        headline: failure_headline(cls, machine),
        sentence: failure_advice(cls, provider, machine),
        words,
    }
}

/// Primary badge key for a provider failure class. Reuses the existing
/// session-state contract keys so web, iOS, and menu bar render it cleanly.
pub fn failure_badge_key(cls: &str) -> &'static str {
    match cls {
        "auth" => "provider_auth_required",
        "model" => "provider_model_unavailable",
        _ => "provider_error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_failure_quota_and_sleep_precedence() {
        let quota = describe_failure(
            Some("Cursor account usage limit reached"),
            Some(429),
            None,
            None,
            true, // sleep never masks a quota failure
            Some("omp"),
            Some("cinder"),
        );
        assert_eq!(quota.failure_class, "quota");
        assert_eq!(quota.code, "provider_quota_exceeded");
        assert_eq!(quota.headline, "Usage limit reached");

        let slept = describe_failure(
            Some("Stream closed with error code NGHTTP2_INTERNAL_ERROR"),
            None,
            None,
            None,
            true,
            Some("omp"),
            Some("cinder"),
        );
        assert_eq!(slept.failure_class, "machine_slept");
        assert_eq!(slept.headline, "Cut off: cinder went to sleep");

        let explicit = describe_failure(
            Some("Cursor RESOURCE_EXHAUSTED: Unable to reach the model provider"),
            Some(429),
            None,
            Some("quota"),
            false,
            Some("omp"),
            Some("cinder"),
        );
        assert_eq!(explicit.failure_class, "quota");
        assert_eq!(explicit.headline, "Usage limit reached");
    }

    #[test]
    fn provider_words_unwraps_wrappers_and_json() {
        assert_eq!(
            provider_words(
                Some(r#"run_failed: {"error":{"message":"Credit balance is too low"}}"#),
                400
            ),
            "Credit balance is too low"
        );
        assert_eq!(
            provider_words(
                Some("Codex turn ended with status failed: Rate limit exceeded"),
                400
            ),
            "Rate limit exceeded"
        );
        assert_eq!(
            provider_words(
                Some("agy acp handshake failed: session/set_model failed: Unknown model ID: gemini-4-helium"),
                400
            ),
            "Unknown model ID: gemini-4-helium"
        );
        let model_fail = describe_failure(
            Some("agy acp handshake failed: session/set_model failed: Unknown model ID: gemini-4-helium"),
            None,
            None,
            None,
            false,
            Some("antigravity"),
            Some("cube-ws"),
        );
        assert_eq!(model_fail.failure_class, "model");
        assert_eq!(model_fail.code, "provider_model_unavailable");
        assert_eq!(model_fail.words, "Unknown model ID: gemini-4-helium");

        let update_fail = describe_failure(
            Some("claude-fable-5-2 requires Claude Code 2.1.290 or newer. Please update your CLI."),
            None,
            None,
            None,
            false,
            Some("claude"),
            Some("cube-ws"),
        );
        assert_eq!(update_fail.failure_class, "client_update");
        assert_eq!(update_fail.code, "provider_update_required");
        assert_eq!(update_fail.headline, "CLI update needed");
    }
}
