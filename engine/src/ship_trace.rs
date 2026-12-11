//! Per-envelope timing for the transcript latency trace.
//!
//! A live path job knows when the engine first saw the bytes it ships (the
//! watcher or wake observation), when the scheduler took that observation,
//! when the job was queued and when it started. The scheduler runs one job per
//! file, so bytes written while the file's previous envelope is still on the
//! wire are taken at once but queued only when that envelope is acknowledged.
//! `run_path_job` scopes those stamps over the ship; the storage-v2 POST sends
//! them, plus its own send time, as `X-Longhouse-Ship-Trace`. All of them are
//! this machine's wall clock, so the server only ever subtracts one of them
//! from another.
//!
//! Crossing to the server's clock: each live POST measures its round trip and
//! subtracts the time the server says it spent (`X-Longhouse-Server-Ms`). That
//! network-only round trip rides on the next live POST as `n=`, and the server
//! takes half of it as the upload hop. It never subtracts a server time from
//! an engine time to get a duration.
//!
//! The header is a few dozen bytes and costs no I/O: a task-local read and one
//! uncontended lock per POST.

use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const SHIP_TRACE_HEADER: &str = "X-Longhouse-Ship-Trace";
pub const SERVER_MS_HEADER: &str = "X-Longhouse-Server-Ms";

/// A network round trip older than this says little about the next POST.
const NETWORK_SAMPLE_MAX_AGE: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShipTrace {
    /// First observation behind the job (fs event or wake), engine wall ms.
    pub observed_at_ms: i64,
    /// Newest observation coalesced into the job; the write of its newest line.
    pub latest_observed_at_ms: i64,
    /// When the job was (last) queued.
    pub enqueued_at_ms: i64,
    /// When the scheduler first took the observation. Before `enqueued_at_ms`
    /// when the bytes waited on this file's previous job or a local retry.
    pub admitted_at_ms: i64,
    /// When a worker started the job.
    pub started_at_ms: i64,
}

tokio::task_local! {
    static SHIP_TRACE: ShipTrace;
}

/// Run `future` with `trace` visible to the storage-v2 POSTs it makes.
pub async fn scope<F: std::future::Future>(trace: ShipTrace, future: F) -> F::Output {
    SHIP_TRACE.scope(trace, future).await
}

pub fn current() -> Option<ShipTrace> {
    SHIP_TRACE.try_with(|trace| *trace).ok()
}

static LAST_NETWORK: Mutex<Option<(i64, Instant)>> = Mutex::new(None);

/// Header value for a POST sent now. `None` outside a scoped live job.
pub fn header_value(sent_at_ms: i64) -> Option<String> {
    let trace = current()?;
    let mut value = format!(
        "v1 o={} l={} a={} q={} s={} t={}",
        trace.observed_at_ms,
        trace.latest_observed_at_ms,
        trace.admitted_at_ms,
        trace.enqueued_at_ms,
        trace.started_at_ms,
        sent_at_ms
    );
    if let Some(network_ms) = recent_network_ms() {
        value.push_str(&format!(" n={network_ms}"));
    }
    Some(value)
}

fn recent_network_ms() -> Option<i64> {
    let guard = LAST_NETWORK.lock().ok()?;
    let (ms, at) = (*guard)?;
    (at.elapsed() <= NETWORK_SAMPLE_MAX_AGE).then_some(ms)
}

/// Record one live POST: its round trip on this clock and the server's own
/// time from the response header. Ignored when the server sent no time.
pub fn record_round_trip(round_trip: Duration, server_ms_header: Option<&str>) {
    let Some(server_ms) = server_ms_header.and_then(|value| value.trim().parse::<f64>().ok())
    else {
        return;
    };
    if !server_ms.is_finite() || server_ms < 0.0 {
        return;
    }
    let network_ms = (round_trip.as_secs_f64() * 1000.0 - server_ms)
        .round()
        .max(0.0) as i64;
    if let Ok(mut guard) = LAST_NETWORK.lock() {
        *guard = Some((network_ms, Instant::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn header_only_inside_a_scope_and_carries_the_network_sample() {
        assert_eq!(header_value(5), None);
        let trace = ShipTrace {
            observed_at_ms: 1,
            latest_observed_at_ms: 2,
            admitted_at_ms: 2,
            enqueued_at_ms: 3,
            started_at_ms: 4,
        };
        let value = scope(trace, async { header_value(5) }).await.unwrap();
        assert!(value.starts_with("v1 o=1 l=2 a=2 q=3 s=4 t=5"), "{value}");

        record_round_trip(Duration::from_millis(120), Some("20.4"));
        let value = scope(trace, async { header_value(5) }).await.unwrap();
        assert!(value.ends_with(" n=100"), "{value}");

        // A response without the server's time leaves the last sample alone.
        record_round_trip(Duration::from_millis(900), None);
        let value = scope(trace, async { header_value(5) }).await.unwrap();
        assert!(value.ends_with(" n=100"), "{value}");
    }
}
