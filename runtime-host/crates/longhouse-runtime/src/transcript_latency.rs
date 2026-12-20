//! Transcript latency from the provider's row timestamp to browser paint.
//!
//! Every hop is a difference of two stamps from one clock. Three clocks are
//! involved (the user's machine, this host, the browser) and none is trusted
//! against another:
//!
//! - Machine: the engine sends `X-Longhouse-Ship-Trace` on each live envelope
//!   POST (`engine/src/ship_trace.rs`): when it saw the bytes, took them,
//!   queued the job, started it and sent the POST. The provider's row time is
//!   the same machine's clock, so `provider_to_seen` is the newest row's
//!   `order_time_us` subtracted from the engine's newest observation.
//!   A provider may timestamp a step before it writes the row to disk.
//! - Machine to host: the engine measures each live POST's round trip minus
//!   the server's own time (`X-Longhouse-Server-Ms`); the next POST carries it
//!   as `n=`, and `upload` is half of it.
//! - Host: `server_commit` is receive to catalog commit; `server_to_frame` is
//!   receive to the workspace SSE frame that announces the rows.
//! - Host to browser: the browser measures its recent beacons' round trip
//!   minus the server's time; `frame_to_client` is half of it.
//! - Browser: wake frame arrival, pushed rows, the React commit that holds
//!   them, and the paint after it (`web/.../transcriptLatencyBeacon.ts`).
//!
//! Halving a round trip assumes a symmetric path; that is the one estimate.
//! Machine and server hops cover every traced live envelope; the rest cover
//! only rows a browser painted. Samples live in memory (this process, newest
//! `MAX_SAMPLES`) and feed `/api/speed` `transcript_path`. Nothing is written
//! to a database on the ingest path.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

pub const SHIP_TRACE_HEADER: &str = "x-longhouse-ship-trace";

/// A newest row older than this when the engine saw it is catch-up, not live.
const MAX_PROVIDER_LAG_MS: f64 = 300_000.0;
/// A hop above this is a stalled or replayed sample, not latency.
const MAX_HOP_MS: f64 = 600_000.0;
/// Millisecond rounding on both sides; anything more negative is a bad stamp.
const NEGATIVE_SLACK_MS: f64 = 1_000.0;
const MAX_SAMPLES: usize = 8_192;
/// A frame later than this after its envelope arrived is not that envelope's.
const TRACE_MAX_AGE: Duration = Duration::from_secs(60);
const MAX_TRACED_SESSIONS: usize = 512;

/// The report, in trip order. `(hop, title, clock, note)`.
const HOPS: &[(&str, &str, &str, &str)] = &[
    (
        "provider_to_seen",
        "Provider timestamp to detection",
        "machine",
        "The provider can timestamp a step before writing it to disk.",
    ),
    (
        "engine_flush",
        "Engine flush and file wait",
        "machine",
        "first file event to job queued",
    ),
    (
        "engine_wait",
        "Engine scheduler wait",
        "machine",
        "job queued to a worker starting it",
    ),
    (
        "engine_prepare",
        "Engine prepare and send",
        "machine",
        "worker start to POST sent",
    ),
    (
        "engine_total",
        "Engine total",
        "machine",
        "newest file event to POST sent",
    ),
    (
        "upload",
        "Upload",
        "estimate",
        "half the previous live POST's network round trip",
    ),
    (
        "server_commit",
        "Server receive to commit",
        "host",
        "auth, parse, render, seal and catalog commit",
    ),
    (
        "server_to_frame",
        "Server receive to SSE frame",
        "host",
        "commit, publish and the frame's pushed rows",
    ),
    (
        "frame_to_client",
        "SSE frame to browser",
        "estimate",
        "half the browser's recent beacon round trip",
    ),
    (
        "client_wake_to_delta",
        "Wake to pushed rows arrive",
        "browser",
        "wake frame to its projection_delta frame",
    ),
    (
        "client_wake_to_rows",
        "Wake to rows held",
        "browser",
        "wake frame to the React commit holding its rows",
    ),
    (
        "client_commit_to_paint",
        "Commit to paint",
        "browser",
        "React commit to the paint after it",
    ),
    (
        "seen_to_paint",
        "Engine saw it to paint",
        "linked",
        "sum of the hops from the engine's newest file event",
    ),
    (
        "provider_to_paint",
        "Provider timestamp to paint",
        "linked",
        "Includes time before the provider wrote the row.",
    ),
];

/// The engine's `X-Longhouse-Ship-Trace` (`v1 o= l= a= q= s= t= [n=]`), all
/// machine wall-clock ms except `n`, a network-only round trip in ms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShipTrace {
    pub observed_at_ms: i64,
    pub latest_observed_at_ms: i64,
    pub admitted_at_ms: i64,
    pub enqueued_at_ms: i64,
    pub started_at_ms: i64,
    pub sent_at_ms: i64,
    pub network_rtt_ms: Option<i64>,
}

impl ShipTrace {
    pub fn parse(value: &str) -> Option<Self> {
        let mut parts = value.split_ascii_whitespace();
        if parts.next()? != "v1" {
            return None;
        }
        let mut fields: HashMap<&str, i64> = HashMap::new();
        for part in parts {
            let (key, raw) = part.split_once('=')?;
            fields.insert(key, raw.parse().ok()?);
        }
        Some(Self {
            observed_at_ms: *fields.get("o")?,
            latest_observed_at_ms: *fields.get("l")?,
            admitted_at_ms: fields.get("a").copied().unwrap_or(*fields.get("o")?),
            enqueued_at_ms: *fields.get("q")?,
            started_at_ms: *fields.get("s")?,
            sent_at_ms: *fields.get("t")?,
            network_rtt_ms: fields.get("n").copied().filter(|n| *n >= 0),
        })
    }
}

fn plausible(ms: f64, ceiling: f64) -> Option<f64> {
    (ms.is_finite() && ms >= -NEGATIVE_SLACK_MS && ms <= ceiling).then(|| ms.max(0.0))
}

fn hop(ms: f64) -> Option<f64> {
    plausible(ms, MAX_HOP_MS)
}

/// The machine half of one envelope's trip, waiting for its SSE frame.
#[derive(Clone, Copy, Debug)]
struct Pending {
    received: Instant,
    /// The catalog commit that published it; unknown until it commits.
    commit_seq: Option<i64>,
    provider_to_seen: Option<f64>,
    engine_total: Option<f64>,
    upload: Option<f64>,
}

/// Envelopes one session can have in flight at once (one per source file).
const MAX_PENDING_PER_SESSION: usize = 8;

#[derive(Default)]
struct Inner {
    pending: HashMap<String, VecDeque<Pending>>,
    samples: VecDeque<(Instant, &'static str, f64)>,
}

impl Inner {
    fn observe(&mut self, at: Instant, name: &'static str, ms: Option<f64>) {
        let Some(ms) = ms else { return };
        if self.samples.len() >= MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((at, name, ms));
    }
}

/// One tenant's transcript latency: traced envelopes waiting for their frame,
/// and the hop samples `/api/speed` reports.
#[derive(Default)]
pub struct TranscriptLatency {
    inner: Mutex<Inner>,
}

/// What a browser echoes back for one painted row (`TranscriptPaintSample`).
#[derive(Debug, Clone, Default)]
pub struct PaintSample<'a> {
    pub trace: Option<&'a HashMap<String, Option<f64>>>,
    pub browser_rtt_ms: Option<f64>,
    pub wake_to_delta_ms: Option<f64>,
    pub wake_to_rows_ms: f64,
    pub commit_to_paint_ms: f64,
    pub via: &'a str,
}

impl TranscriptLatency {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A traced live envelope for `session_id` was received at `received`.
    /// Call before its commit, so its wake frame always finds it.
    pub fn note_envelope(
        &self,
        session_id: &str,
        trace: &ShipTrace,
        newest_row_ms: Option<i64>,
        received: Instant,
    ) {
        let provider_to_seen = newest_row_ms.and_then(|row| {
            plausible(
                (trace.latest_observed_at_ms - row) as f64,
                MAX_PROVIDER_LAG_MS,
            )
        });
        let engine_total = hop((trace.sent_at_ms - trace.latest_observed_at_ms) as f64);
        let upload = trace.network_rtt_ms.and_then(|n| hop(n as f64 / 2.0));
        let mut inner = self.lock();
        inner.observe(received, "provider_to_seen", provider_to_seen);
        inner.observe(
            received,
            "engine_flush",
            hop((trace.enqueued_at_ms - trace.observed_at_ms) as f64),
        );
        inner.observe(
            received,
            "engine_wait",
            hop((trace.started_at_ms - trace.enqueued_at_ms) as f64),
        );
        inner.observe(
            received,
            "engine_prepare",
            hop((trace.sent_at_ms - trace.started_at_ms) as f64),
        );
        inner.observe(received, "engine_total", engine_total);
        inner.observe(received, "upload", upload);
        if inner.pending.len() >= MAX_TRACED_SESSIONS && !inner.pending.contains_key(session_id) {
            inner.pending.retain(|_, queue| {
                queue.retain(|p| received.duration_since(p.received) < TRACE_MAX_AGE);
                !queue.is_empty()
            });
            if inner.pending.len() >= MAX_TRACED_SESSIONS {
                inner.pending.clear();
            }
        }
        let queue = inner.pending.entry(session_id.to_string()).or_default();
        queue.retain(|p| received.duration_since(p.received) < TRACE_MAX_AGE);
        if queue.len() >= MAX_PENDING_PER_SESSION {
            queue.pop_front();
        }
        queue.push_back(Pending {
            received,
            commit_seq: None,
            provider_to_seen,
            engine_total,
            upload,
        });
    }

    /// The envelope received at `received` was not committed: its frame
    /// never comes.
    pub fn forget(&self, session_id: &str, received: Instant) {
        let mut inner = self.lock();
        if let Some(queue) = inner.pending.get_mut(session_id) {
            queue.retain(|p| p.received != received);
        }
    }

    /// The envelope received at `received` is committed as `commit_seq`
    /// (`None`: an exact replay, which publishes nothing).
    pub fn note_committed(&self, session_id: &str, received: Instant, commit_seq: Option<i64>) {
        let ms = received.elapsed().as_secs_f64() * 1000.0;
        let mut inner = self.lock();
        inner.observe(Instant::now(), "server_commit", hop(ms));
        if let Some(queue) = inner.pending.get_mut(session_id) {
            match commit_seq {
                Some(seq) => {
                    if let Some(p) = queue.iter_mut().find(|p| p.received == received) {
                        p.commit_seq = Some(seq);
                    }
                }
                None => queue.retain(|p| p.received != received),
            }
        }
    }

    /// The trace an ingest wake frame for `session_id` carries: the newest
    /// traced envelope among the commits the frame announces (after
    /// `after_seq`, up to `woke_seq`), with `s`, receive to this frame. `{}`
    /// when there is none, so the browser still times its own hops. An
    /// envelope whose commit the handler recorded only after its own frame
    /// went out is never credited to a later frame's rows.
    pub fn frame_trace(&self, session_id: &str, after_seq: i64, woke_seq: i64) -> Value {
        let inner = self.lock();
        let Some(p) = inner.pending.get(session_id).and_then(|queue| {
            queue
                .iter()
                .filter(|p| {
                    p.commit_seq
                        .is_some_and(|seq| seq > after_seq && seq <= woke_seq)
                })
                .max_by_key(|p| p.commit_seq)
        }) else {
            return json!({});
        };
        let age = p.received.elapsed();
        if age > TRACE_MAX_AGE {
            return json!({});
        }
        json!({
            "p": p.provider_to_seen.map(round1),
            "e": p.engine_total.map(round1),
            "u": p.upload.map(round1),
            "s": round1(age.as_secs_f64() * 1000.0),
        })
    }

    /// A browser painted a traced row.
    pub fn note_paint(&self, sample: PaintSample<'_>) {
        let number = |key: &str| {
            sample
                .trace
                .and_then(|t| t.get(key).copied().flatten())
                .and_then(hop)
        };
        let provider_to_seen = sample
            .trace
            .and_then(|t| t.get("p").copied().flatten())
            .and_then(|ms| plausible(ms, MAX_PROVIDER_LAG_MS));
        let (engine_total, upload, server_to_frame) = (number("e"), number("u"), number("s"));
        let frame_to_client = sample.browser_rtt_ms.and_then(|rtt| hop(rtt / 2.0));
        let wake_to_delta = if sample.via == "delta" {
            sample.wake_to_delta_ms.and_then(hop)
        } else {
            None
        };
        let wake_to_rows = hop(sample.wake_to_rows_ms);
        let commit_to_paint = hop(sample.commit_to_paint_ms);
        let chain = [
            engine_total,
            upload,
            server_to_frame,
            frame_to_client,
            wake_to_rows,
            commit_to_paint,
        ];
        let seen_to_paint = chain
            .iter()
            .try_fold(0.0, |sum, part| part.map(|ms| sum + ms));
        let provider_to_paint = seen_to_paint.zip(provider_to_seen).map(|(a, b)| a + b);
        let now = Instant::now();
        let mut inner = self.lock();
        inner.observe(now, "server_to_frame", server_to_frame);
        inner.observe(now, "frame_to_client", frame_to_client);
        inner.observe(now, "client_wake_to_delta", wake_to_delta);
        inner.observe(now, "client_wake_to_rows", wake_to_rows);
        inner.observe(now, "client_commit_to_paint", commit_to_paint);
        inner.observe(now, "seen_to_paint", seen_to_paint);
        inner.observe(now, "provider_to_paint", provider_to_paint);
    }

    /// `/api/speed` `transcript_path`: one entry per hop with samples in the
    /// last `window`, in trip order. Empty when nothing was observed.
    pub fn transcript_path(&self, window: Duration) -> Vec<Value> {
        let now = Instant::now();
        let mut by_hop: HashMap<&'static str, Vec<f64>> = HashMap::new();
        let mut oldest: Option<Instant> = None;
        {
            let inner = self.lock();
            for (at, name, ms) in &inner.samples {
                if now.duration_since(*at) <= window {
                    by_hop.entry(name).or_default().push(*ms);
                    oldest = Some(oldest.map_or(*at, |o: Instant| o.min(*at)));
                }
            }
        }
        if by_hop.is_empty() {
            return Vec::new();
        }
        let since = oldest.map(|o| now.duration_since(o).as_secs() / 60);
        HOPS.iter()
            .map(|(name, title, clock, note)| {
                let mut vals = by_hop.remove(name).unwrap_or_default();
                vals.sort_by(f64::total_cmp);
                let pct = |p: f64, min: usize| {
                    (vals.len() >= min).then(|| {
                        let idx = ((p / 100.0) * (vals.len() - 1) as f64).round() as usize;
                        round1(vals[idx.min(vals.len() - 1)])
                    })
                };
                let mut hop = Map::new();
                hop.insert("hop".into(), json!(name));
                hop.insert("title".into(), json!(title));
                hop.insert(
                    "source".into(),
                    json!(format!("transcript_latency{{hop={name}}}, {clock} clock")),
                );
                hop.insert("n".into(), json!(vals.len()));
                hop.insert("p50_ms".into(), json!(pct(50.0, 2)));
                hop.insert("p95_ms".into(), json!(pct(95.0, 20)));
                hop.insert("p99_ms".into(), json!(pct(99.0, 100)));
                hop.insert("diagnostic".into(), json!(false));
                hop.insert(
                    "note".into(),
                    json!(match since {
                        Some(m) => format!("{note}; in memory, last {m} min"),
                        None => note.to_string(),
                    }),
                );
                Value::Object(hop)
            })
            .collect()
    }
}

fn round1(ms: f64) -> f64 {
    (ms * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trace() -> ShipTrace {
        ShipTrace::parse("v1 o=1000 l=1010 a=1012 q=1020 s=1025 t=1040 n=30").unwrap()
    }

    #[test]
    fn the_engine_header_parses_and_rejects_other_versions() {
        let t = trace();
        assert_eq!(t.latest_observed_at_ms, 1010);
        assert_eq!(t.sent_at_ms, 1040);
        assert_eq!(t.network_rtt_ms, Some(30));
        assert!(ShipTrace::parse("v1 o=1 l=2 a=3 q=4 s=5 t=6").is_some());
        assert!(ShipTrace::parse("v2 o=1 l=2 a=3 q=4 s=5 t=6").is_none());
        assert!(ShipTrace::parse("v1 o=x l=2").is_none());
    }

    #[test]
    fn a_painted_row_links_every_hop_from_the_provider_timestamp() {
        let lat = TranscriptLatency::default();
        let received = Instant::now();
        lat.note_envelope("s1", &trace(), Some(1000), received);
        // Not committed yet: no frame claims it.
        assert_eq!(lat.frame_trace("s1", 6, 7), json!({}));
        lat.note_committed("s1", received, Some(7));
        // A frame for an earlier commit does not take it either.
        assert_eq!(lat.frame_trace("s1", 5, 6), json!({}));
        let frame = lat.frame_trace("s1", 6, 7);
        assert_eq!(frame["p"], json!(10.0));
        assert_eq!(frame["e"], json!(30.0));
        assert_eq!(frame["u"], json!(15.0));
        assert!(frame["s"].as_f64().is_some());
        // The next frame announces later commits only.
        assert_eq!(lat.frame_trace("s1", 7, 8), json!({}));
        assert_eq!(lat.frame_trace("other", 6, 8), json!({}));

        let echoed: HashMap<String, Option<f64>> = [
            ("p".to_string(), Some(10.0)),
            ("e".to_string(), Some(30.0)),
            ("u".to_string(), Some(15.0)),
            ("s".to_string(), Some(5.0)),
        ]
        .into();
        for _ in 0..2 {
            lat.note_paint(PaintSample {
                trace: Some(&echoed),
                browser_rtt_ms: Some(20.0),
                wake_to_delta_ms: Some(4.0),
                wake_to_rows_ms: 8.0,
                commit_to_paint_ms: 2.0,
                via: "delta",
            });
        }
        let path = lat.transcript_path(Duration::from_secs(3600));
        let get = |name: &str| {
            path.iter()
                .find(|h| h["hop"] == name)
                .cloned()
                .unwrap_or_else(|| panic!("{name} missing"))
        };
        assert_eq!(path.len(), HOPS.len());
        // 30 + 15 + 5 + 10 + 8 + 2
        assert_eq!(get("seen_to_paint")["p50_ms"], json!(70.0));
        assert_eq!(get("provider_to_paint")["p50_ms"], json!(80.0));
        assert_eq!(get("client_wake_to_delta")["n"], json!(2));
        assert_eq!(get("engine_total")["n"], json!(1));
    }

    #[test]
    fn overlapping_envelopes_keep_their_own_traces() {
        let lat = TranscriptLatency::default();
        let first = Instant::now();
        let second = first + Duration::from_millis(1);
        let slow = ShipTrace::parse("v1 o=1000 l=1000 a=1000 q=1000 s=1000 t=1100").unwrap();
        let fast = ShipTrace::parse("v1 o=2000 l=2000 a=2000 q=2000 s=2000 t=2005").unwrap();
        lat.note_envelope("s1", &slow, None, first);
        lat.note_envelope("s1", &fast, None, second);
        lat.note_committed("s1", first, Some(10));
        lat.note_committed("s1", second, Some(11));
        assert_eq!(lat.frame_trace("s1", 9, 10)["e"], json!(100.0));
        assert_eq!(lat.frame_trace("s1", 10, 11)["e"], json!(5.0));
        // A frame announcing both carries the newest.
        assert_eq!(lat.frame_trace("s1", 9, 11)["e"], json!(5.0));
    }

    #[test]
    fn a_commit_recorded_after_its_frame_is_not_credited_to_the_next() {
        let lat = TranscriptLatency::default();
        let first = Instant::now();
        let second = first + Duration::from_millis(1);
        let slow = ShipTrace::parse("v1 o=1000 l=1000 a=1000 q=1000 s=1000 t=1100").unwrap();
        lat.note_envelope("s1", &slow, None, first);
        lat.note_envelope("s1", &trace(), None, second);
        // Commit 10's wake frame goes out before its handler records it.
        assert_eq!(lat.frame_trace("s1", 9, 10), json!({}));
        lat.note_committed("s1", first, Some(10));
        // Commit 11 wakes before its handler records it: commit 10's timing
        // is not this frame's.
        assert_eq!(lat.frame_trace("s1", 10, 11), json!({}));
    }

    #[test]
    fn an_untraced_row_still_times_the_browser_hops() {
        let lat = TranscriptLatency::default();
        assert!(lat.transcript_path(Duration::from_secs(60)).is_empty());
        lat.note_paint(PaintSample {
            trace: None,
            browser_rtt_ms: None,
            wake_to_delta_ms: Some(4.0),
            wake_to_rows_ms: 8.0,
            commit_to_paint_ms: 2.0,
            via: "wake",
        });
        let path = lat.transcript_path(Duration::from_secs(60));
        let n = |name: &str| path.iter().find(|h| h["hop"] == name).unwrap()["n"].clone();
        assert_eq!(n("client_wake_to_rows"), json!(1));
        assert_eq!(n("client_wake_to_delta"), json!(0));
        assert_eq!(n("seen_to_paint"), json!(0));
    }
}
