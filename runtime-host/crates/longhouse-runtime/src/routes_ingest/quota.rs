//! Per-tenant admission. Count in-flight writes as well as writes committed
//! since the last disk sample. Sampling must never lose concurrent commits.
use super::{json, storage_error_with, Response, StatusCode};
use parking_lot::Mutex;
use std::time::{Duration, Instant};

#[derive(Default, Debug)]
pub(crate) struct Budget(Mutex<Usage>);

#[derive(Default, Debug)]
struct Usage {
    sampled: Option<(Instant, Duration)>,
    stored: u64,
    source: u64,
    pending: u64,
    pending_source: u64,
    committed: u64,
    committed_source: u64,
}

pub(crate) struct Reservation<'a> {
    budget: &'a Budget,
    bytes: u64,
    source: u64,
}

impl Reservation<'_> {
    pub(crate) fn commit(self, stored: u64, source: u64) {
        let mut u = self.budget.0.lock();
        u.committed = u.committed.saturating_add(stored);
        u.committed_source = u.committed_source.saturating_add(source);
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut u = self.budget.0.lock();
        u.pending -= self.bytes;
        u.pending_source -= self.source;
    }
}

impl Budget {
    pub(crate) fn checkpoint(&self) -> (u64, u64) {
        let u = self.0.lock();
        (u.committed, u.committed_source)
    }
    pub(crate) fn refresh(&self, before: (u64, u64), stored: u64, source: u64, ttl: Duration) {
        let mut u = self.0.lock();
        // A commit racing the walk can be counted twice for one sample only.
        u.committed = u.committed.saturating_sub(before.0);
        u.committed_source = u.committed_source.saturating_sub(before.1);
        u.stored = stored;
        u.source = source;
        u.sampled = Some((Instant::now(), ttl));
    }

    pub(crate) fn pause_derived(&self, limit: u64) -> bool {
        if limit == 0 {
            return false;
        }
        let u = self.0.lock();
        !u.sampled.is_some_and(|(at, ttl)| at.elapsed() <= ttl)
            || u.stored.saturating_add(u.committed) >= limit - limit / 10
    }

    pub(crate) fn reserve(
        &self,
        limit: u64,
        bytes: u64,
        source: u64,
        import: bool,
    ) -> Result<Option<Reservation<'_>>, Response> {
        if limit == 0 {
            return Ok(None);
        }
        let mut u = self.0.lock();
        let pause = |reason: &str, seconds: u32| {
            storage_error_with(
                StatusCode::SERVICE_UNAVAILABLE,
                "historical_admission_paused",
                "Storage admission paused. Retain this upload for retry.",
                json!({"reason":reason}),
                &[
                    ("X-Longhouse-Storage-Admission-State", reason.to_owned()),
                    ("Retry-After", seconds.to_string()),
                ],
            )
        };
        if !u.sampled.is_some_and(|(at, ttl)| at.elapsed() <= ttl) {
            return Err(pause("stored_usage_unavailable", 5));
        }
        // Import gets 40% of the ceiling in original source bytes. The rest
        // covers indexes, derived data, and continued live work.
        if import
            && u.source
                .saturating_add(u.committed_source)
                .saturating_add(u.pending_source)
                .saturating_add(source)
                > limit.saturating_mul(2) / 5
        {
            return Err(pause("import_budget_reached", 900));
        }
        if u.stored
            .saturating_add(u.committed)
            .saturating_add(u.pending)
            .saturating_add(bytes)
            > limit
        {
            return Err(pause("stored_byte_ceiling", 300));
        }
        u.pending += bytes;
        u.pending_source += source;
        Ok(Some(Reservation {
            budget: self,
            bytes,
            source,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_writes_cannot_spend_the_same_budget_or_escape_a_refresh() {
        let b = Budget::default();
        assert!(b.reserve(100, 1, 1, false).is_err());
        assert!(b.reserve(0, 100, 100, true).unwrap().is_none());
        b.refresh((0, 0), 50, 0, Duration::from_secs(30));
        let p = b.reserve(100, 30, 30, true).unwrap().unwrap();
        assert!(b.reserve(100, 25, 25, false).is_err());
        let start = b.checkpoint();
        p.commit(30, 30);
        b.refresh(start, 50, 0, Duration::from_secs(30));
        assert!(b.reserve(100, 15, 15, true).is_err());
        let live = b.reserve(100, 15, 15, false).unwrap().unwrap();
        drop(live);
        let live = b.reserve(100, 15, 15, false).unwrap().unwrap();
        live.commit(15, 15);
        assert!(b.pause_derived(100));
        assert!(!b.pause_derived(0));
    }
}
