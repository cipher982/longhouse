//! Canonical session-state contract types, matching
//! `schemas/session_state_contract.yml` (the contract's vocabulary, field lists
//! and semantics; `scripts/generate/generate_session_state_contract.py` checks
//! the two agree). Bump `STATE_CONTRACT_VERSION` when a fact's shape changes and
//! `PRESENTATION_POLICY_VERSION` when a label or the primary ladder changes.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const STATE_CONTRACT_VERSION: u32 = 4;
pub const PRESENTATION_POLICY_VERSION: u32 = 11;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStateFacts {
    pub state_contract_version: u32,
    pub presentation_policy_version: u32,
    pub commit_seq: i64,
    pub mode: String,
    pub disposition: SessionDispositionFacts,
    pub launch: Option<SessionLaunchFacts>,
    pub run: Option<SessionRunFacts>,
    pub activity: SessionActivityFacts,
    pub delegation: SessionDelegationFacts,
    pub control: Option<SessionControlFacts>,
    pub pending_interaction: Option<SessionPendingInteractionFacts>,
    pub transcript: SessionTranscriptFacts,
    pub host: SessionHostFacts,
    pub turn: Option<SessionTurnFacts>,
    pub last_user_input_at: Option<String>,
    pub last_result_at: Option<String>,
    pub last_result_outcome: Option<String>,
    /// When the owner marked the session Done. History sorts by it.
    pub done_at: Option<String>,
    /// When the session last entered Open; absent outside Open. Open sorts by
    /// it, so a reopened session comes first and no row moves while it works.
    #[serde(default)]
    pub opened_at: Option<String>,
    pub unread: bool,
    pub working_set: String,
    pub presentation: SessionPresentation,
}

impl SessionStateFacts {
    /// Why input that no human sent (an agent, a machine token, a wake) must
    /// not enter this session, as `(code, message)`. Only the owner reopens a
    /// closed or Done session. The catalog applies this in the transaction that
    /// admits the input; routes may apply it earlier to answer sooner.
    pub fn automated_input_block(&self) -> Option<(&'static str, &'static str)> {
        if self.disposition.state == "closed" {
            return Some((
                "session_closed",
                "This session is closed. Automated input cannot reopen a closed session.",
            ));
        }
        if self.done_at.is_some() && self.working_set != "open" {
            return Some((
                "session_done",
                "This session is marked Done. Automated input cannot reopen a finished session.",
            ));
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDispositionFacts {
    pub state: String,
    pub closed_at: Option<String>,
    pub close_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLaunchFacts {
    pub state: String,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRunFacts {
    pub id: Option<String>,
    pub lifecycle: String,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub end_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionActivityFacts {
    pub state: String,
    pub raw_kind: Option<String>,
    pub tool: Option<String>,
    pub source: Option<String>,
    pub observed_at: Option<String>,
    pub valid_until: Option<String>,
    /// Absent for a provider whose adapter does not report it, and once the
    /// observation expired.
    #[serde(default)]
    pub live_work: Option<SessionLiveWork>,
}

/// What the Machine Agent says is open in the running turn, as of the activity
/// observation. It beats transcript rows up to that time: a provider that writes
/// its transcript only when a reply ends shows finished calls as running (or
/// running ones as absent) until then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SessionLiveWork {
    /// Tool call ids running now. None: the engine does not know them all.
    pub open_calls: Option<Vec<String>>,
    /// The provider is retrying a failed model request.
    pub retry: Option<SessionLiveRetry>,
    /// Messages the provider holds that the model has not read.
    pub unread_inputs: i64,
    /// When the model reads a message sent now: `step` (after the current tool
    /// call) or `reply_end` (the provider runs tools inside one long reply).
    pub steer_point: Option<String>,
    /// The engine can cut the reply and hand the held messages over now.
    pub can_deliver_now: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SessionLiveRetry {
    pub attempt: Option<i64>,
    pub max_attempts: Option<i64>,
}

impl SessionLiveWork {
    /// As many ids as the engine sends before it says "too many to list".
    const MAX_OPEN_CALLS: usize = 64;
    const MAX_CALL_ID_CHARS: usize = 256;

    /// Read an engine's or a stored snapshot. A list that breaks the bounds
    /// becomes unknown, never shorter: a missing id would read as finished.
    pub fn from_value(value: &serde_json::Value) -> Option<Self> {
        use serde_json::Value;
        let value = value.as_object()?;
        let open_calls = value
            .get("open_calls")
            .and_then(Value::as_array)
            .filter(|ids| ids.len() <= Self::MAX_OPEN_CALLS)
            .and_then(|ids| {
                ids.iter()
                    .map(|id| {
                        id.as_str()
                            .filter(|id| id.chars().count() <= Self::MAX_CALL_ID_CHARS)
                            .map(str::to_string)
                    })
                    .collect::<Option<Vec<_>>>()
            });
        let retry = value
            .get("retry")
            .and_then(Value::as_object)
            .map(|retry| SessionLiveRetry {
                attempt: retry.get("attempt").and_then(Value::as_i64),
                max_attempts: retry.get("max_attempts").and_then(Value::as_i64),
            });
        Some(Self {
            open_calls,
            retry,
            unread_inputs: value
                .get("unread_inputs")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0),
            steer_point: value
                .get("steer_point")
                .and_then(Value::as_str)
                .filter(|point| matches!(*point, "reply_end" | "step"))
                .map(str::to_string),
            can_deliver_now: value.get("can_deliver_now") == Some(&Value::Bool(true)),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SessionDelegationProgress {
    pub observed_at: Option<String>,
    pub status: Option<String>,
    pub current_tool: Option<String>,
    pub last_intent: Option<String>,
    pub tool_count: Option<i64>,
    pub requests: Option<i64>,
    pub tokens: Option<i64>,
    pub context_tokens: Option<i64>,
    pub context_window: Option<i64>,
    pub duration_ms: Option<i64>,
    pub step_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDelegationTask {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub description: Option<String>,
    pub agent_type: Option<String>,
    pub model: Option<String>,
    pub is_fork: Option<bool>,
    pub parent_agent_id: Option<String>,
    pub spawn_depth: Option<i64>,
    pub first_observed_at: Option<String>,
    pub started_at: Option<String>,
    pub last_activity_at: Option<String>,
    pub session_id: Option<String>,
    pub user_messages: Option<i64>,
    pub assistant_messages: Option<i64>,
    pub tool_calls: Option<i64>,
    pub registered_at: Option<String>,
    pub native_progress: Option<SessionDelegationProgress>,
    pub ended_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDelegationFacts {
    pub state: String,
    pub count: usize,
    pub kinds: BTreeMap<String, usize>,
    pub items: Option<Vec<SessionDelegationTask>>,
    pub recent_items: Option<Vec<SessionDelegationTask>>,
    pub blocks_parent: bool,
    pub source: Option<String>,
    pub observed_at: Option<String>,
    pub valid_until: Option<String>,
}

impl Default for SessionDelegationFacts {
    fn default() -> Self {
        Self {
            state: "unknown".to_string(),
            count: 0,
            kinds: BTreeMap::new(),
            items: None,
            recent_items: None,
            blocks_parent: false,
            source: None,
            observed_at: None,
            valid_until: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionActionAvailability {
    pub state: String,
    pub reason: Option<String>,
}

impl SessionActionAvailability {
    pub fn available() -> Self {
        Self {
            state: "available".to_string(),
            reason: None,
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            state: "unavailable".to_string(),
            reason: Some(reason.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionControlActions {
    pub start_turn: SessionActionAvailability,
    pub send_input: SessionActionAvailability,
    pub interrupt: SessionActionAvailability,
    pub terminate: SessionActionAvailability,
    pub reattach: SessionActionAvailability,
    pub resume: SessionActionAvailability,
    pub branch: SessionActionAvailability,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionControlFacts {
    pub ownership: String,
    pub connection: String,
    pub control_plane: Option<String>,
    pub connection_id: Option<String>,
    pub lease_generation: Option<String>,
    pub terminal_attached: Option<bool>,
    pub actions: SessionControlActions,
    pub observed_at: Option<String>,
    pub valid_until: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPendingInteractionFacts {
    pub id: String,
    pub kind: String,
    pub opened_at: Option<String>,
    pub resolved_at: Option<String>,
    pub provider_request_id: Option<String>,
    pub can_respond: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTranscriptFacts {
    pub convergence: String,
    pub source_revision: Option<i64>,
    pub durable_revision: Option<i64>,
    pub render_revision: Option<i64>,
    pub transcript_revision: i64,
    pub last_append_at: Option<String>,
    pub searchable: bool,
    pub live_observation: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHostFacts {
    pub state: String,
    pub observed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionToolCall {
    pub tool_call_id: String,
    pub tool: String,
    pub status: String,
    pub headline: Option<String>,
    pub started_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTurnFacts {
    pub started_at: Option<String>,
    pub active_call_count: Option<usize>,
    pub lead_call: Option<SessionToolCall>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPresentationBadge {
    pub key: String,
    pub label: String,
    /// What the main loop is doing, for the line above the composer: one of a few
    /// short words, never which tool or how many. Set on `primary` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_label: Option<String>,
    pub tone: String,
    pub observed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPresentationSignal {
    pub state: String,
    pub valid_until: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPresentation {
    pub primary: Option<SessionPresentationBadge>,
    pub access: Option<SessionPresentationBadge>,
    pub transcript: Option<SessionPresentationBadge>,
    pub signal: SessionPresentationSignal,
}
