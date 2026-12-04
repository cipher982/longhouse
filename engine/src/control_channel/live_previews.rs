//! Preview-only live runtime-event fast path over the open control WebSocket.
//!
//! Only ephemeral `progress_signal` preview events may ride this lane. All
//! lifecycle, terminal, pause, delegation, and binding events remain on the
//! durable outbox/HTTP path so a WebSocket disconnect mid-turn can never strand
//! a turn or queue.

use serde_json::{json, Value};
use std::sync::Mutex;
use tokio::sync::mpsc;

/// Maximum queued preview frames waiting for the control WebSocket writer.
/// On overflow, previews drop silently (never block, never starve heartbeats).
pub(super) const LIVE_PREVIEW_QUEUE_CAPACITY: usize = 256;

/// Hard byte cap for a single WS live-preview frame so a large payload cannot
/// head-of-line block steer commands or heartbeats on the control socket.
const MAX_LIVE_PREVIEW_FRAME_BYTES: usize = 64 * 1024;

static LIVE_PREVIEW_SENDER: Mutex<Option<mpsc::Sender<String>>> = Mutex::new(None);

pub(super) struct LivePreviewSenderGuard;

impl Drop for LivePreviewSenderGuard {
    fn drop(&mut self) {
        let mut guard = LIVE_PREVIEW_SENDER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }
}

pub(super) fn register_sender(tx: mpsc::Sender<String>) -> LivePreviewSenderGuard {
    let mut guard = LIVE_PREVIEW_SENDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(tx);
    LivePreviewSenderGuard
}

/// Returns true only when every event in the batch is a non-critical live
/// preview (`progress_signal`) safe for fire-and-forget WS delivery.
pub(crate) fn is_preview_only_batch(events: &[Value]) -> bool {
    !events.is_empty()
        && events
            .iter()
            .all(|event| event.get("kind").and_then(Value::as_str) == Some("progress_signal"))
}

/// Attempt to send a preview-only runtime-event batch over the active control
/// WebSocket without blocking. Returns `true` if queued on the WS, or `false`
/// if the caller should fall back to HTTP/outbox.
pub(crate) fn try_send_preview_events(events: &[Value]) -> bool {
    if !is_preview_only_batch(events) {
        return false;
    }
    let sender = {
        let guard = LIVE_PREVIEW_SENDER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clone()
    };
    let Some(sender) = sender else {
        return false;
    };
    let frame = json!({
        "type": "runtime_events",
        "events": events,
    })
    .to_string();
    if frame.len() > MAX_LIVE_PREVIEW_FRAME_BYTES {
        return false;
    }
    sender.try_send(frame).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_filter_rejects_critical_and_mixed_batches() {
        let preview = json!({"kind": "progress_signal", "payload": {"text": "hi"}});
        let terminal =
            json!({"kind": "terminal_signal", "payload": {"terminal_state": "run_completed"}});
        let phase = json!({"kind": "phase_signal", "payload": {"phase": "thinking"}});

        assert!(is_preview_only_batch(std::slice::from_ref(&preview)));
        assert!(!is_preview_only_batch(&[]));
        assert!(!is_preview_only_batch(&[preview.clone(), terminal]));
        assert!(!is_preview_only_batch(&[preview, phase]));
    }

    #[test]
    fn try_send_respects_guard_and_frame_size_cap() {
        let preview = json!({"kind": "progress_signal", "payload": {"text": "hi"}});
        let (tx, mut rx) = mpsc::channel(4);
        {
            let _guard = register_sender(tx);
            assert!(try_send_preview_events(std::slice::from_ref(&preview)));
            let sent = rx.try_recv().expect("frame queued");
            assert!(sent.contains("\"runtime_events\""));

            let huge = json!({
                "kind": "progress_signal",
                "payload": {"text": "x".repeat(MAX_LIVE_PREVIEW_FRAME_BYTES + 128)}
            });
            assert!(!try_send_preview_events(&[huge]));
        }
        assert!(!try_send_preview_events(&[preview]));
    }
}
