//! Pure SQLite UTC datetime parsing and Python-compatible ISO 8601 formatting.

use chrono::{DateTime, NaiveDateTime, Utc};

/// Parse a timestamp string stored by SQLAlchemy/SQLite into a UTC `DateTime`.
///
/// Handles both naive SQLite strings (`"2026-11-14 17:56:42.158704"` or
/// `"2026-11-14 17:56:42"`) and RFC 3339 strings with offsets (`+00:00`, `Z`).
pub fn parse_sqlite_utc(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%:z",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
        }
    }
    None
}

/// Format a UTC `DateTime` identically to Python's `datetime.isoformat()` on a UTC-aware datetime:
/// - `YYYY-MM-DDTHH:MM:SS.ffffff+00:00` when subsecond microseconds != 0
/// - `YYYY-MM-DDTHH:MM:SS+00:00` when subsecond microseconds == 0
pub fn format_python_utc_iso(dt: DateTime<Utc>) -> String {
    let micros = dt.timestamp_subsec_micros();
    if micros == 0 {
        format!("{}+00:00", dt.format("%Y-%m-%dT%H:%M:%S"))
    } else {
        format!("{}.{:06}+00:00", dt.format("%Y-%m-%dT%H:%M:%S"), micros)
    }
}

/// Format an optional raw SQLite timestamp string as Python UTC ISO 8601.
pub fn encode_sqlite_datetime(raw: Option<&str>) -> Option<String> {
    let text = raw?;
    match parse_sqlite_utc(text) {
        Some(dt) => Some(format_python_utc_iso(dt)),
        None => Some(text.to_string()),
    }
}

/// Format a UTC `DateTime` as SQLAlchemy's SQLite naive `DateTime` bind string
/// (`"YYYY-MM-DD HH:MM:SS.ffffff"`), so SQL comparisons against existing
/// SQLAlchemy-written `DateTime` columns use the exact same lexicographical format.
pub fn format_sqlite_naive_utc(dt: DateTime<Utc>) -> String {
    let micros = dt.timestamp_subsec_micros();
    format!("{}.{:06}", dt.format("%Y-%m-%d %H:%M:%S"), micros)
}

/// A machine token dies after 90 days without use (idle, renewed on use; `last_used_at` is
/// stamped at most hourly on any authenticated request). Idle rather than absolute because a hard
/// expiry would stop every healthy machine on day 90; a machine that was off for a quarter runs
/// `longhouse auth` again. Tokens created before the policy shipped count from the epoch
/// (2026-12-06T00:00:00Z) at the earliest.
pub fn device_token_expired(
    created_at: Option<DateTime<Utc>>,
    last_used_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    let max_idle = std::env::var("LONGHOUSE_DEVICE_TOKEN_MAX_IDLE_SECONDS")
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .map(chrono::Duration::seconds)
        .unwrap_or_else(|| chrono::Duration::days(90));
    let epoch = DateTime::<Utc>::from_timestamp(1_796_515_200, 0).expect("2026-12-06 UTC");
    let mut idle_since = epoch;
    if let Some(c) = created_at {
        if c > idle_since {
            idle_since = c;
        }
    }
    if let Some(u) = last_used_at {
        if u > idle_since {
            idle_since = u;
        }
    }
    (now - idle_since) > max_idle
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_sqlite_naive_and_zero_micros_like_python() {
        assert_eq!(
            encode_sqlite_datetime(Some("2026-11-14 17:56:42.158704")).as_deref(),
            Some("2026-11-14T17:56:42.158704+00:00")
        );
        assert_eq!(
            encode_sqlite_datetime(Some("2026-11-14 17:56:42")).as_deref(),
            Some("2026-11-14T17:56:42+00:00")
        );
        assert_eq!(
            encode_sqlite_datetime(Some("2026-11-14T17:56:42Z")).as_deref(),
            Some("2026-11-14T17:56:42+00:00")
        );
    }
}
