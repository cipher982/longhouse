//! Tell the Runtime Host when this machine slept.
//!
//! The wake-gap detector already sees every sleep (wall clock moved, the
//! monotonic clock did not). Until 2026-12-09 that stayed in the engine log, so
//! a session cut off by sleep looked, from anywhere else, like a provider
//! outage. Each sleep of at least `MIN_SLEEP` is kept in
//! `~/.longhouse/agent/machine-sleeps.json` and posted to
//! `/api/agents/machine-sleeps` until the server accepts it. The network is
//! often still down for a few seconds after a wake, so posting retries every
//! `RETRY_AFTER`; the server upserts on `slept_at`, so a repeat is harmless.
//!
//! The wake is detected on the first status tick after it (every few
//! seconds), so `slept_at = now - gap` and `woke_at = now` are accurate to
//! about one tick.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::shipping::client::ShipperClient;

pub(super) const MIN_SLEEP: Duration = Duration::from_secs(30);
const RETRY_AFTER: Duration = Duration::from_secs(60);
const KEEP: usize = 100;
const POST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SleepRecord {
    pub slept_at: String,
    pub woke_at: String,
    #[serde(default)]
    pub posted: bool,
}

#[derive(Serialize)]
struct SleepPost<'a> {
    slept_at: &'a str,
    woke_at: &'a str,
}

#[derive(Serialize)]
struct SleepBatch<'a> {
    sleeps: Vec<SleepPost<'a>>,
}

pub(super) struct MachineSleeps {
    path: PathBuf,
    /// The file's contents, read once; the file is written on every change.
    records: Vec<SleepRecord>,
    in_flight: Option<tokio::task::JoinHandle<()>>,
    last_attempt: Option<Instant>,
    /// `slept_at` values the server accepted, drained into the file on the loop.
    acked: Arc<Mutex<Vec<String>>>,
}

impl MachineSleeps {
    pub(super) fn new(agent_dir: &Path) -> Self {
        let path = agent_dir.join("machine-sleeps.json");
        Self {
            records: load(&path),
            path,
            in_flight: None,
            last_attempt: None,
            acked: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Record one detected sleep that ended `now`.
    pub(super) fn record(&mut self, gap: Duration, now: chrono::DateTime<chrono::Utc>) {
        if gap < MIN_SLEEP {
            return;
        }
        let Ok(gap) = chrono::Duration::from_std(gap) else {
            return;
        };
        self.records.push(SleepRecord {
            slept_at: (now - gap).to_rfc3339(),
            woke_at: now.to_rfc3339(),
            posted: false,
        });
        if self.records.len() > KEEP {
            let excess = self.records.len() - KEEP;
            self.records.drain(..excess);
        }
        save(&self.path, &self.records);
        // Post at once rather than waiting out a retry window from before the sleep.
        self.last_attempt = None;
    }

    /// Mark what the server accepted, then post anything still unposted.
    pub(super) fn tick(&mut self, client: &ShipperClient, offline: bool) {
        let acked: Vec<String> =
            std::mem::take(&mut *self.acked.lock().unwrap_or_else(|error| error.into_inner()));
        if !acked.is_empty() {
            for record in self.records.iter_mut() {
                if acked.contains(&record.slept_at) {
                    record.posted = true;
                }
            }
            save(&self.path, &self.records);
        }
        if offline
            || self
                .in_flight
                .as_ref()
                .is_some_and(|task| !task.is_finished())
            || self
                .last_attempt
                .is_some_and(|at| at.elapsed() < RETRY_AFTER)
        {
            return;
        }
        let pending: Vec<SleepRecord> =
            self.records.iter().filter(|r| !r.posted).cloned().collect();
        if pending.is_empty() {
            return;
        }
        self.last_attempt = Some(Instant::now());
        let client = client.clone();
        let acked = self.acked.clone();
        self.in_flight = Some(tokio::task::spawn_local(async move {
            let batch = SleepBatch {
                sleeps: pending
                    .iter()
                    .map(|r| SleepPost {
                        slept_at: &r.slept_at,
                        woke_at: &r.woke_at,
                    })
                    .collect(),
            };
            let body = match serde_json::to_vec(&batch) {
                Ok(body) => body,
                Err(_) => return,
            };
            match client
                .post_json_with_timeout("/api/agents/machine-sleeps", body, Some(POST_TIMEOUT))
                .await
            {
                Ok(()) => {
                    tracing::info!(
                        count = pending.len(),
                        "Reported machine sleep to the Runtime Host"
                    );
                    acked
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .extend(pending.into_iter().map(|r| r.slept_at));
                }
                Err(error) => {
                    tracing::info!(%error, "Machine sleep report kept for retry");
                }
            }
        }));
    }
}

fn load(path: &Path) -> Vec<SleepRecord> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save(path: &Path, records: &[SleepRecord]) {
    let Ok(bytes) = serde_json::to_vec_pretty(records) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    #[test]
    fn a_sleep_is_kept_from_its_start_to_the_wake_and_short_gaps_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut sleeps = MachineSleeps::new(dir.path());
        // 2026-12-09 on cinder: the engine logged wake_gap_ms=424788 at 00:31:44.776.
        sleeps.record(
            Duration::from_millis(424_788),
            at("2026-12-10T00:31:44.776Z"),
        );
        sleeps.record(Duration::from_secs(8), at("2026-12-10T00:40:00Z"));
        let records = load(&dir.path().join("machine-sleeps.json"));
        assert_eq!(records.len(), 1);
        assert_eq!(at(&records[0].slept_at), at("2026-12-10T00:24:39.988Z"));
        assert_eq!(at(&records[0].woke_at), at("2026-12-10T00:31:44.776Z"));
        assert!(!records[0].posted);
    }

    #[test]
    fn only_the_newest_hundred_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let mut sleeps = MachineSleeps::new(dir.path());
        let start = at("2026-12-01T00:00:00Z");
        for i in 0..120 {
            sleeps.record(Duration::from_secs(60), start + chrono::Duration::hours(i));
        }
        let records = load(&dir.path().join("machine-sleeps.json"));
        assert_eq!(records.len(), KEEP);
        assert_eq!(at(&records[0].woke_at), start + chrono::Duration::hours(20));
    }
}
