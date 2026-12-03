//! Results a command reports after its first one.
//!
//! A Claude Helm send through the mod returns once Claude Code has taken it.
//! If its turn opened at once, the result already names the transcript row it
//! became (`transcript_event_id`). If Claude Code queued it behind a running
//! turn, or its turn opened slowly, the row does not exist yet: the Machine
//! Agent keeps reading for it and, once it is written, sends the same result
//! again with the row named. The Runtime Host takes it as any late reply
//! (`control.command_result.apply.v2`, which finds the send's receipt from the
//! command id) and links the receipt to that row by identity. A follow-up
//! waits here while the control channel is down, so a reconnect does not lose
//! it; an engine restart does, and the send then links by text and time.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::{LazyLock, Mutex};

use serde_json::Value;
use tokio::sync::Notify;

use super::{COMMAND_SEND_TEXT, DEFAULT_COMMAND_PROVIDER, TRANSCRIPT_EVENT_ID_FIELD};

/// Follow-ups held while the channel is down. A send waits at most a few
/// hours for its row, so few are ever pending; the oldest goes first if more.
const MAX_PENDING: usize = 256;

struct FollowUps {
    frames: Mutex<VecDeque<Value>>,
    ready: Notify,
}

static FOLLOW_UPS: LazyLock<FollowUps> = LazyLock::new(|| FollowUps {
    frames: Mutex::new(VecDeque::new()),
    ready: Notify::new(),
});

/// Queue `frame` for the control channel, now or after it reconnects.
pub(super) fn push(frame: Value) {
    let mut frames = FOLLOW_UPS
        .frames
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if frames.len() >= MAX_PENDING {
        frames.pop_front();
    }
    frames.push_back(frame);
    drop(frames);
    FOLLOW_UPS.ready.notify_one();
}

/// Put back frames the channel could not send, ahead of newer ones.
pub(super) fn requeue(unsent: Vec<Value>) {
    if unsent.is_empty() {
        return;
    }
    let mut frames = FOLLOW_UPS
        .frames
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    for frame in unsent.into_iter().rev() {
        frames.push_front(frame);
    }
    frames.truncate(MAX_PENDING);
    drop(frames);
    FOLLOW_UPS.ready.notify_one();
}

/// Every queued follow-up, oldest first.
pub(super) fn take() -> Vec<Value> {
    FOLLOW_UPS
        .frames
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .drain(..)
        .collect()
}

/// Resolves when a follow-up may be waiting.
pub(super) async fn ready() {
    FOLLOW_UPS.ready.notified().await;
}

/// For a Claude send through the mod whose result names no row yet: read for
/// the row and queue the result again with it named. `None` for every other
/// command or result.
pub(super) fn late_transcript_event(
    frame: &Value,
    response: &Value,
) -> Option<impl Future<Output = ()> + Send + 'static> {
    let (session_id, command_id) = awaits_transcript_event(frame, response)?;
    let response = response.clone();
    Some(async move {
        let Some(event_id) = crate::claude_channel_control::await_late_echo(
            &session_id,
            &command_id,
            None,
            crate::claude_channel_control::LATE_ECHO_GIVE_UP,
        )
        .await
        else {
            return;
        };
        push(with_transcript_event(response, &event_id));
    })
}

/// The session and command of a Claude mod send that returned before its
/// row was written; `None` when the result already names it, or the send
/// opens no row (a slash command, an answer to an open question, a send that
/// did not go through the mod).
fn awaits_transcript_event(frame: &Value, response: &Value) -> Option<(String, String)> {
    if frame.get("command_type").and_then(Value::as_str) != Some(COMMAND_SEND_TEXT) {
        return None;
    }
    let provider = frame
        .pointer("/payload/provider")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_COMMAND_PROVIDER);
    if provider != "claude"
        || response.get("type").and_then(Value::as_str) != Some("command_result")
        || response.get("ok").and_then(Value::as_bool) != Some(true)
    {
        return None;
    }
    let result = response.get("result")?;
    if result.get("owner_input_path").and_then(Value::as_str)
        != Some(crate::claude_owner_input::PATH_MOD)
        || !result.get("owner_input_reason").is_none_or(Value::is_null)
        || result.get("command").is_some()
        || result.get(TRANSCRIPT_EVENT_ID_FIELD).is_some()
    {
        return None;
    }
    Some((
        frame.get("session_id")?.as_str()?.to_string(),
        frame.get("command_id")?.as_str()?.to_string(),
    ))
}

fn with_transcript_event(mut response: Value, event_id: &str) -> Value {
    response["result"][TRANSCRIPT_EVENT_ID_FIELD] = Value::String(event_id.to_string());
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn send(provider: &str) -> Value {
        json!({
            "type": "command",
            "command_id": "managed-control:s:session.send_text:abc",
            "command_type": COMMAND_SEND_TEXT,
            "session_id": "11111111-1111-4111-8111-111111111111",
            "payload": {"provider": provider, "text": "same words"},
        })
    }

    fn sent(result: Value) -> Value {
        json!({"type": "command_result", "command_id": "managed-control:s:session.send_text:abc",
               "ok": true, "result": result})
    }

    #[test]
    fn only_a_claude_mod_send_with_no_row_yet_waits_for_one() {
        let queued = sent(
            json!({"owner_input_path": "claude_mod", "owner_input_reason": null,
                                 "owner_input_turn_started": false}),
        );
        assert_eq!(
            awaits_transcript_event(&send("claude"), &queued),
            Some((
                "11111111-1111-4111-8111-111111111111".to_string(),
                "managed-control:s:session.send_text:abc".to_string()
            ))
        );
        // Named already, or never a row of the owner's words.
        for result in [
            json!({"owner_input_path": "claude_mod", "transcript_event_id": "row-1"}),
            json!({"owner_input_path": "claude_mod", "owner_input_reason": "command_ran"}),
            json!({"owner_input_path": "claude_mod", "owner_input_reason": "answered_open_question"}),
            json!({"owner_input_path": "claude_mod", "command": "model"}),
            json!({"owner_input_path": "channel", "owner_input_reason": "mod_not_attached"}),
        ] {
            assert_eq!(
                awaits_transcript_event(&send("claude"), &sent(result)),
                None
            );
        }
        assert_eq!(awaits_transcript_event(&send("codex"), &queued), None);
        let failed = json!({"type": "command_result", "ok": false,
                            "error": {"code": "command_failed", "message": "x"}});
        assert_eq!(awaits_transcript_event(&send("claude"), &failed), None);
        let mut steer = send("claude");
        steer["command_type"] = json!("session.steer_text");
        assert_eq!(awaits_transcript_event(&steer, &queued), None);
    }

    #[test]
    fn the_follow_up_is_the_same_result_with_the_row_named() {
        let first =
            sent(json!({"owner_input_path": "claude_mod", "owner_input_turn_started": false}));
        let follow_up = with_transcript_event(first.clone(), "row-late");
        assert_eq!(follow_up["command_id"], first["command_id"]);
        assert_eq!(follow_up["result"]["owner_input_path"], "claude_mod");
        assert_eq!(follow_up["result"][TRANSCRIPT_EVENT_ID_FIELD], "row-late");
    }
}
