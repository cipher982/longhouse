//! Time-ordered 64-bit event key: `(order_time_us << 11) | tie`.
//!
//! Simultaneously serves as `events.key` (PRIMARY KEY), `events_fts.rowid`,
//! and the event's timestamp (`key >> 11`).

pub const FAST_KEY_TIE_BITS: u32 = 11;
pub const FAST_KEY_TIE_LIMIT: i64 = 1 << FAST_KEY_TIE_BITS; // 2048
pub const FAST_KEY_MAX_ORDER_TIME_US: i64 = 1 << 52;
pub const ROWID_CEILING: i64 = i64::MAX;
pub const ROWID_FLOOR: i64 = i64::MIN;

/// Pack `(order_time_us, tie)` into an immutable 64-bit event key.
#[inline]
pub fn pack_event_key(order_time_us: i64, tie: i64) -> i64 {
    debug_assert!((0..FAST_KEY_TIE_LIMIT).contains(&tie));
    (order_time_us << FAST_KEY_TIE_BITS) | (tie & (FAST_KEY_TIE_LIMIT - 1))
}

/// Extract `order_time_us` from a packed key (`key >> 11`).
#[cfg(test)]
#[inline]
pub fn unpack_order_time_us(key: i64) -> i64 {
    key >> FAST_KEY_TIE_BITS
}

/// Convert an optional `[window_start_us, window_end_us)` microsecond window
/// into `[low_key, high_key)` rowid bounds for FTS5 range scans.
pub fn window_key_bounds(window_start_us: Option<i64>, window_end_us: Option<i64>) -> (i64, i64) {
    let low = match window_start_us {
        Some(us) => us.saturating_mul(FAST_KEY_TIE_LIMIT),
        None => ROWID_FLOOR,
    };
    let high = match window_end_us {
        Some(us) => us.saturating_mul(FAST_KEY_TIE_LIMIT),
        None => ROWID_CEILING,
    };
    (low, high)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_key_pack_unpack() {
        let us = 1_760_000_123_456_789_i64;
        for tie in [0, 1, 42, 2047] {
            let k = pack_event_key(us, tie);
            assert_eq!(unpack_order_time_us(k), us);
            assert_eq!(k & (FAST_KEY_TIE_LIMIT - 1), tie);
        }
    }

    #[test]
    fn window_bounds_open_and_closed() {
        assert_eq!(window_key_bounds(None, None), (i64::MIN, i64::MAX));
        let (lo, hi) = window_key_bounds(Some(100), Some(200));
        assert_eq!(lo, 100 << 11);
        assert_eq!(hi, 200 << 11);
    }
}
