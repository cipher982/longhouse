//! What one OMP process says is true right now, read from its event stream.
//!
//! Facts and derivations are kept apart here:
//!
//! - **A live event is the fact.** `tool_execution_start` and `_end` open and
//!   close a call, a `wait` lists each job with its status, `auto_retry_start`
//!   says a failed attempt will be tried again, `queue_update` lists the
//!   messages the model has not read.
//! - **A message frame is history.** `message_start`, `message_end` and
//!   `turn_end` restate calls that already ran. OMP over a Cursor model holds
//!   every tool result back until the whole reply ends, so a result that says
//!   "backgrounded, running" can land long after that job finished. History
//!   never opens a call or a job.
//! - **Everything else is derived** from the open set: the phase, the tool the
//!   badge names, and where a steer will be read.
//!
//! The state leaves as one bounded snapshot (`live_work`) in the session's
//! status slot. A snapshot replaces the one before it, so a lost update repairs
//! itself with the next, and its size follows what is open, not how long the
//! turn has run.
//!
//! Incident, 2026-12-28: a Cursor-backed Console turn lost its provider stream
//! after 32 minutes and OMP resumed it in two seconds. Longhouse served
//! "Provider unreachable, send again", nine finished calls as running and three
//! finished jobs as running, because Console read all three from history.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

/// The key of the snapshot in a status slot's payload.
pub const LIVE_WORK: &str = "live_work";

/// More open calls than this and the snapshot says "unknown" (`null`) instead
/// of listing some: a partial list would read as "the others finished".
const MAX_OPEN_CALLS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Retry {
    attempt: u64,
    max_attempts: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OpenCall {
    tool: String,
    order: u64,
    /// When this process read the start. OMP's event carries no time.
    started_at: DateTime<Utc>,
}

/// The live state of one OMP process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OmpLive {
    open: BTreeMap<String, OpenCall>,
    opened: u64,
    retry: Option<Retry>,
    unread_inputs: usize,
    reply_open: bool,
    /// A call ran while the reply that asked for it was still open. OMP reads a
    /// steer between replies, so such a reply holds it until the reply ends.
    calls_inside_reply: bool,
    responding: bool,
    /// When the call the last event closed had started.
    closed_call_started_at: Option<DateTime<Utc>>,
}

impl OmpLive {
    /// Take one event. True when the snapshot or the phase may have changed.
    pub fn observe(&mut self, event: &Value) -> bool {
        let before = (self.snapshot(), self.phase());
        self.closed_call_started_at = None;
        match event.get("type").and_then(Value::as_str) {
            Some("agent_start") => {
                self.open.clear();
                self.reply_open = false;
                self.calls_inside_reply = false;
                self.responding = true;
            }
            Some("message_start") if role(event) == Some("assistant") => {
                self.reply_open = true;
                self.calls_inside_reply = false;
                // OMP does not announce a retry that worked; the new reply does.
                self.retry = None;
            }
            Some("message_end") if role(event) == Some("assistant") => {
                self.reply_open = false;
                self.calls_inside_reply = false;
            }
            Some("tool_execution_start") => {
                if let Some(id) = call_id(event) {
                    self.opened += 1;
                    self.open.insert(
                        id.to_string(),
                        OpenCall {
                            tool: tool_name(event).unwrap_or("tool").to_string(),
                            order: self.opened,
                            started_at: Utc::now(),
                        },
                    );
                    self.calls_inside_reply |= self.reply_open;
                }
            }
            Some("tool_execution_end") => {
                if let Some(id) = call_id(event) {
                    self.closed_call_started_at = self.open.remove(id).map(|call| call.started_at);
                }
            }
            Some("auto_retry_start") => {
                self.retry = Some(Retry {
                    attempt: event.get("attempt").and_then(Value::as_u64).unwrap_or(1),
                    max_attempts: event.get("maxAttempts").and_then(Value::as_u64),
                });
            }
            Some("auto_retry_end") => self.retry = None,
            Some("queue_update") => {
                self.unread_inputs = event
                    .get("steering")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
            }
            Some("agent_end") => {
                // A call cannot outlive the loop that awaits it; one that moved
                // to the background is a job and closed when it did.
                self.open.clear();
                self.reply_open = false;
                self.calls_inside_reply = false;
                if agent_end_is_terminal(event) {
                    self.responding = false;
                    self.retry = None;
                    self.unread_inputs = 0;
                }
            }
            _ => return false,
        }
        before != (self.snapshot(), self.phase())
    }

    /// `running` with the newest open call's tool, `thinking` between calls,
    /// `idle` once the run ended. None before OMP started one.
    pub fn phase(&self) -> Option<(&'static str, Option<String>)> {
        if let Some(call) = self.open.values().max_by_key(|call| call.order) {
            return Some(("running", Some(call.tool.clone())));
        }
        if self.responding {
            return Some(("thinking", None));
        }
        (self.opened > 0).then_some(("idle", None))
    }

    /// When the call the last event closed had started. A call that closes
    /// because its command moved to the background is how OMP announces the job,
    /// and the job has run since the call began, not since the move.
    pub fn closed_call_started_at(&self) -> Option<DateTime<Utc>> {
        self.closed_call_started_at
    }

    /// The bounded statement of what is open now.
    pub fn snapshot(&self) -> Value {
        let open_calls = (self.open.len() <= MAX_OPEN_CALLS)
            .then(|| self.open.keys().cloned().collect::<Vec<_>>());
        json!({
            "open_calls": open_calls,
            "retry": self.retry.as_ref().map(|retry| json!({
                "attempt": retry.attempt,
                "max_attempts": retry.max_attempts,
            })),
            "unread_inputs": self.unread_inputs,
            "steer_point": if self.calls_inside_reply { "reply_end" } else { "step" },
        })
    }
}

/// Whether an `agent_end` is the end of the run. `isTerminal` wins over
/// `willContinue`; neither present is an end; a malformed one is not.
pub fn agent_end_is_terminal(event: &Value) -> bool {
    for field in ["isTerminal", "willContinue"] {
        if event.get(field).is_some_and(|value| !value.is_boolean()) {
            return false;
        }
    }
    event
        .get("isTerminal")
        .and_then(Value::as_bool)
        .or_else(|| {
            event
                .get("willContinue")
                .and_then(Value::as_bool)
                .map(|value| !value)
        })
        .unwrap_or(true)
}

/// Whether the event restates finished work instead of reporting it (see the
/// module header).
pub fn restates_history(event: &Value) -> bool {
    matches!(
        event.get("type").and_then(Value::as_str),
        Some("message_start" | "message_end" | "turn_end" | "agent_end")
    )
}

/// The jobs a live `wait` lists, each `{id, type, status, label}`. This is how
/// OMP reports a job that ended while the model waited for it: it then sends no
/// `async-result` for that job.
pub fn listed_jobs(event: &Value) -> &[Value] {
    let details = match event.get("type").and_then(Value::as_str) {
        Some("tool_execution_end") => event.pointer("/result/details"),
        Some("tool_execution_update") => event.pointer("/partialResult/details"),
        _ => None,
    };
    details
        .filter(|details| details.get("op").and_then(Value::as_str) == Some("wait"))
        .and_then(|details| details.get("jobs"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// RPC events carry the message; the Helm extension's compact frames carry its
/// role alone.
fn role(event: &Value) -> Option<&str> {
    event
        .pointer("/message/role")
        .or_else(|| event.get("message_role"))
        .and_then(Value::as_str)
}

fn call_id(event: &Value) -> Option<&str> {
    event
        .get("toolCallId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
}

fn tool_name(event: &Value) -> Option<&str> {
    event
        .get("toolName")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(live: &mut OmpLive, events: &[Value]) {
        for event in events {
            live.observe(event);
        }
    }

    fn start(id: &str, tool: &str) -> Value {
        json!({"type": "tool_execution_start", "toolCallId": id, "toolName": tool})
    }

    fn end(id: &str, tool: &str) -> Value {
        json!({"type": "tool_execution_end", "toolCallId": id, "toolName": tool, "result": {}})
    }

    fn reply_starts() -> Value {
        json!({"type": "message_start", "message": {"role": "assistant"}})
    }

    /// The 2026-12-28 turn, by shape: a long Cursor reply, a dropped stream, a
    /// retry that says nothing when it works, and waits that each finish.
    #[test]
    fn a_dropped_stream_that_retries_leaves_only_the_open_call_open() {
        let mut live = OmpLive::default();
        feed(
            &mut live,
            &[
                json!({"type": "agent_start"}),
                reply_starts(),
                start("a", "wait"),
                end("a", "wait"),
                json!({"type": "message_end", "message": {"role": "assistant", "stopReason": "error"}}),
                json!({"type": "auto_retry_start", "attempt": 1, "maxAttempts": 3}),
                json!({"type": "agent_end", "isTerminal": false}),
            ],
        );
        assert_eq!(live.snapshot()["retry"]["attempt"], 1);
        assert_eq!(live.phase(), Some(("thinking", None)));

        feed(&mut live, &[json!({"type": "agent_start"}), reply_starts()]);
        assert!(
            live.snapshot()["retry"].is_null(),
            "the new reply is the retry working"
        );
        for id in ["w1", "w2", "w3", "w4", "w5", "w6", "w7", "w8"] {
            feed(&mut live, &[start(id, "wait"), end(id, "wait")]);
        }
        feed(&mut live, &[start("w9", "wait")]);
        assert_eq!(live.snapshot()["open_calls"], json!(["w9"]));
        assert_eq!(live.phase(), Some(("running", Some("wait".into()))));
    }

    #[test]
    fn a_reply_that_runs_its_calls_inside_itself_reads_a_steer_only_when_it_ends() {
        let mut live = OmpLive::default();
        feed(
            &mut live,
            &[
                json!({"type": "agent_start"}),
                reply_starts(),
                start("a", "bash"),
                json!({"type": "queue_update", "steering": ["hello"], "followUp": []}),
            ],
        );
        assert_eq!(live.snapshot()["steer_point"], "reply_end");
        assert_eq!(live.snapshot()["unread_inputs"], 1);

        // Every other model ends its reply first, then runs the calls.
        let mut stepwise = OmpLive::default();
        feed(
            &mut stepwise,
            &[
                json!({"type": "agent_start"}),
                reply_starts(),
                json!({"type": "message_end", "message": {"role": "assistant"}}),
                start("a", "bash"),
            ],
        );
        assert_eq!(stepwise.snapshot()["steer_point"], "step");
    }

    #[test]
    fn one_call_ending_beside_another_leaves_the_session_running_the_other() {
        let mut live = OmpLive::default();
        feed(
            &mut live,
            &[
                json!({"type": "agent_start"}),
                start("a", "bash"),
                start("b", "read"),
                end("b", "read"),
            ],
        );
        assert_eq!(live.phase(), Some(("running", Some("bash".into()))));
        feed(&mut live, &[end("a", "bash")]);
        assert_eq!(live.phase(), Some(("thinking", None)));
        feed(&mut live, &[json!({"type": "agent_end"})]);
        assert_eq!(live.phase(), Some(("idle", None)));
    }

    #[test]
    fn too_many_open_calls_is_unknown_never_a_partial_list() {
        let mut live = OmpLive::default();
        for index in 0..=MAX_OPEN_CALLS {
            live.observe(&start(&format!("c{index}"), "read"));
        }
        assert!(live.snapshot()["open_calls"].is_null());
    }

    #[test]
    fn only_a_live_wait_lists_jobs() {
        let details = json!({"op": "wait", "jobs": [{"id": "job", "status": "completed"}]});
        let live = json!({"type": "tool_execution_end", "result": {"details": details}});
        assert_eq!(listed_jobs(&live).len(), 1);
        let history =
            json!({"type": "message_end", "message": {"role": "toolResult", "details": details}});
        assert!(listed_jobs(&history).is_empty());
        assert!(restates_history(&history));
    }

    #[test]
    fn malformed_agent_end_lifecycle_fields_are_not_terminal() {
        assert!(!agent_end_is_terminal(&json!({"isTerminal": "true"})));
        assert!(!agent_end_is_terminal(&json!({"willContinue": "false"})));
        assert!(!agent_end_is_terminal(
            &json!({"isTerminal": false, "willContinue": false})
        ));
        assert!(agent_end_is_terminal(&json!({})));
    }
}
