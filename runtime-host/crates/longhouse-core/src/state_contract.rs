//! Canonical session-state contract types, matching
//! `schemas/session_state_contract.yml` (the contract's vocabulary, field lists
//! and semantics; `scripts/generate/generate_session_state_contract.py` checks
//! the two agree). Bump `STATE_CONTRACT_VERSION` when a fact's shape changes and
//! `PRESENTATION_POLICY_VERSION` when a label or the primary ladder changes.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const STATE_CONTRACT_VERSION: u32 = 4;
pub const PRESENTATION_POLICY_VERSION: u32 = 10;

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
    pub done_at: Option<String>,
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
