//! The machine's periodic report, carried by the control channel.
//!
//! The link is the only way a report travels, so a report can never say a
//! machine is there while its link is down, or the other way round. One report
//! is in flight at a time and the host answers each one, so a slow uplink gets
//! fewer reports, never a queue of them.

use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot, Notify};

/// A lost link ends the wait by itself. This bounds a host that keeps the link
/// open and never answers.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Report {
    /// The report's JSON, compressed. Nothing else gets through while a message
    /// is on the wire, and a full report is 225 KB before compression.
    body: Vec<u8>,
    pub(super) answer: oneshot::Sender<Value>,
}

impl Report {
    /// `16 zero bytes + 8-byte big-endian report id + zstd JSON`. The zeros are
    /// where a file preview puts the command it answers. The host reads it in
    /// `machine_report_frame`.
    pub(super) fn frame(&self, report_id: u64) -> Vec<u8> {
        [&[0; 16], &report_id.to_be_bytes()[..], &self.body].concat()
    }
}

static LINK: Mutex<Option<mpsc::Sender<Report>>> = Mutex::new(None);
static LINKED: LazyLock<Notify> = LazyLock::new(Notify::new);

pub(super) struct LinkGuard;

impl Drop for LinkGuard {
    fn drop(&mut self) {
        *LINK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// The host accepted this connection: reports may go out on it until the guard
/// drops.
pub(super) fn linked_through(sender: mpsc::Sender<Report>) -> LinkGuard {
    *LINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
    LINKED.notify_one();
    LinkGuard
}

/// Resolves once per new link. The host may have restarted, and it has heard
/// nothing since the last link, so the daemon reports at once.
pub(crate) async fn linked() {
    LINKED.notified().await;
}

pub(crate) fn is_linked() -> bool {
    LINK.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// Sends one report and returns the host's answer.
pub(crate) async fn send(body: Vec<u8>) -> Result<Value, String> {
    let link = LINK.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let (answer, answered) = oneshot::channel();
    let lost = || "the connection to the Runtime Host closed before it answered".to_string();
    link.ok_or_else(|| "not connected to the Runtime Host".to_string())?
        .send(Report { body, answer })
        .await
        .map_err(|_| lost())?;
    match tokio::time::timeout(ANSWER_TIMEOUT, answered).await {
        Ok(answer) => answer.map_err(|_| lost()),
        Err(_) => Err(format!(
            "the Runtime Host did not answer a report within {} s",
            ANSWER_TIMEOUT.as_secs()
        )),
    }
}
