//! Canonical environment-variable parsing helpers for `longhouse-runtime`.
//!
//! Architectural invariant:
//! - Startup constructors (`HostContextConfig::from_env`, `TenantConfig::from_cli_and_env`,
//!   `AuthRuntimeConfig::from_env`, `cli.rs`, etc.) call these helpers ONCE at boot.
//! - HTTP request handlers and background loops NEVER call `env_*` functions; they read
//!   typed startup configuration stored on `HostContext` / `AppState`.
//! - Pure string predicates (`str_is_truthy`, `str_is_falsey`, `lookup_*`) allow unit tests
//!   to pass `FnMut(&str) -> Option<String>` closures without mutating process environment.

#![allow(dead_code)]

use std::str::FromStr;

/// Returns `true` for standard truthy env literals (`"1"`, `"true"`, `"yes"`, `"on"`),
/// ignoring leading/trailing whitespace and ASCII case.
pub fn str_is_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Returns `true` for standard falsey env literals (`"0"`, `"false"`, `"no"`, `"off"`),
/// ignoring leading/trailing whitespace and ASCII case.
pub fn str_is_falsey(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Read an environment variable via `std::env::var` and return `true` if truthy.
pub fn env_is_truthy(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| str_is_truthy(&v))
}

/// Read an environment variable via `std::env::var`, returning `default` when unset.
pub fn env_is_truthy_or(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(v) => str_is_truthy(&v),
        Err(_) => default,
    }
}

/// Read an environment variable via `std::env::var` and return `true` if explicitly falsey.
pub fn env_is_falsey(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| str_is_falsey(&v))
}

/// Return trimmed non-empty value for `name`, or `None` when unset or blank.
pub fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Return trimmed value for `name`, or empty string when unset.
pub fn env_trimmed(name: &str) -> String {
    std::env::var(name)
        .map(|v| v.trim().to_string())
        .unwrap_or_default()
}

/// Return raw untrimmed value for `name`, or empty string when unset (useful for secrets/passwords).
pub fn env_raw(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

/// Parse trimmed environment variable into `T`, returning `None` if unset or unparseable.
pub fn env_parse<T: FromStr>(name: &str) -> Option<T> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<T>().ok())
}

/// Parse trimmed environment variable into `T`, falling back to `default`.
pub fn env_parse_or<T: FromStr>(name: &str, default: T) -> T {
    env_parse(name).unwrap_or(default)
}

/// Pure lookup variant of `env_nonempty` for testable `FnMut(&str) -> Option<String>` loaders.
pub fn lookup_nonempty<F>(lookup: &mut F, name: &str) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    lookup(name)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Pure lookup variant of `env_is_truthy`.
pub fn lookup_is_truthy<F>(lookup: &mut F, name: &str) -> bool
where
    F: FnMut(&str) -> Option<String>,
{
    lookup(name).as_deref().is_some_and(str_is_truthy)
}

/// Pure lookup variant of `env_is_falsey`.
pub fn lookup_is_falsey<F>(lookup: &mut F, name: &str) -> bool
where
    F: FnMut(&str) -> Option<String>,
{
    lookup(name).as_deref().is_some_and(str_is_falsey)
}

/// Pure lookup variant of `env_parse`.
pub fn lookup_parse<F, T>(lookup: &mut F, name: &str) -> Option<T>
where
    F: FnMut(&str) -> Option<String>,
    T: FromStr,
{
    lookup(name).and_then(|v| v.trim().parse::<T>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn truthy_and_falsey_parsing() {
        for s in ["1", "true", "TRUE", " yes ", "On"] {
            assert!(str_is_truthy(s), "expected truthy: {s}");
            assert!(!str_is_falsey(s), "expected not falsey: {s}");
        }
        for s in ["0", "false", "FALSE", " no ", "Off"] {
            assert!(str_is_falsey(s), "expected falsey: {s}");
            assert!(!str_is_truthy(s), "expected not truthy: {s}");
        }
        for s in ["", "   ", "maybe", "2"] {
            assert!(!str_is_truthy(s));
            assert!(!str_is_falsey(s));
        }
    }

    #[test]
    fn lookup_helpers_work_without_mutating_env() {
        let mut map = HashMap::new();
        map.insert("FLAG_ON", "  YES ");
        map.insert("FLAG_OFF", "false");
        map.insert("NUM", " 42 ");
        map.insert("BLANK", "   ");
        map.insert("TEXT", " hello ");

        let mut get = |k: &str| map.get(k).map(|s| (*s).to_string());
        assert!(lookup_is_truthy(&mut get, "FLAG_ON"));
        assert!(!lookup_is_truthy(&mut get, "FLAG_OFF"));
        assert!(lookup_is_falsey(&mut get, "FLAG_OFF"));
        assert_eq!(lookup_parse::<_, usize>(&mut get, "NUM"), Some(42));
        assert_eq!(lookup_parse::<_, usize>(&mut get, "MISSING"), None);
        assert_eq!(lookup_nonempty(&mut get, "BLANK"), None);
        assert_eq!(lookup_nonempty(&mut get, "TEXT").as_deref(), Some("hello"));
    }
}
