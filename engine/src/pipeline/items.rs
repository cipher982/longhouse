//! Canonical item facts a parser asserts about one transcript row.
//!
//! A row's role and tool fields already say whether it is user input,
//! assistant text, a tool call or a tool result. These facts carry what the
//! role cannot: which phase of the turn an assistant text belongs to and how
//! that is known, how much of a model's reasoning the provider exposed, the
//! agent's stated purpose for a tool call, and why a turn ended. Unknown is a
//! value, never a guess: a field is set only on evidence in the raw source.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    /// Model reasoning; `visibility` says how much of it is present.
    Reasoning,
    /// The end of a turn; `end_reason` says why.
    TurnEnd,
    /// A tool call the provider announced as it started, before the message
    /// that holds the call is written (OMP records `tool_execution_start`
    /// while a Cursor-backed turn runs). Readers drop it once a call row with
    /// the same `tool_call_id` exists, since that row is the complete call.
    ToolStart,
    /// The provider compacted the conversation: its boundary marker, the
    /// summary it resumed from, or both in one row. Every provider's
    /// compaction row carries it, with `compaction` saying which.
    Compaction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Narration inside a turn that continues with tool calls.
    Commentary,
    /// The turn's answer.
    Final,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhaseSource {
    /// The provider labels the phase itself (Codex `phase`).
    Native,
    /// Read from the provider's own stop reason or call structure.
    Derived,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Full,
    Summary,
    /// The provider recorded that reasoning happened but kept its text
    /// (a signature or encrypted content only).
    Withheld,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    Completed,
    Interrupted,
    Aborted,
    Error,
    /// The turn hit the model's output limit.
    Length,
    /// A stop hook made the agent continue instead of ending.
    HookContinued,
    Unknown,
}

impl EndReason {
    /// The `outcome` of the `turn.end` fact a host serves the turn's end from.
    /// An answer cut at the output limit is still the turn's answer.
    pub fn turn_end_payload(self, source: &str) -> Option<serde_json::Value> {
        let outcome = match self {
            Self::Completed | Self::Length => "completed",
            Self::Interrupted => "interrupted",
            Self::Aborted => "aborted",
            Self::Error => "error",
            Self::HookContinued | Self::Unknown => return None,
        };
        Some(serde_json::json!({"outcome": outcome, "source": source}))
    }
}

/// How a tool call ended, when the provider records something other than a
/// plain result on the result row itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    /// The provider marked the call's result as an error.
    Failed,
    /// The call returned a handle to work that keeps running in the
    /// background; its result arrives later as a task notice.
    Background,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<Phase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_source: Option<PhaseSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<Visibility>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<EndReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ToolOutcome>,
    /// The Longhouse send a user row is (its client_request_id), where the
    /// provider recorded it with the text: a steer a hook delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_id: Option<String>,
    /// The time the provider stamped on this row (RFC 3339), set only when it
    /// is earlier than the time the row sorts at. Antigravity stamps a message
    /// the user sends mid-turn when it was sent but appends it after steps
    /// stamped later; the row sorts at its step and shows this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_time: Option<String>,
    /// This row is (part of) a context compaction; `kind` is `Compaction`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionFacts>,
    /// The provider ran this user row as one of its own slash commands, by
    /// its own record (Antigravity lists a command it recognized beside the
    /// text). Absent when the provider recorded no such thing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandFacts>,
    /// This reply ended the goal the provider was working toward (an
    /// Antigravity `/goal` ends when the model writes its end marker).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_end: Option<GoalEnd>,
}

/// A slash command on a user row, as the provider's transcript recorded it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandFacts {
    /// The command's name without the slash (`goal`).
    pub name: String,
    /// What the command does, in the provider's own words, when it said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// False when the provider's transcript proves it passed a leading `/name`
    /// to the model as plain text rather than running it as a command (for
    /// example, a typo like `/gaol` in Antigravity). Omitted/true when confirmed.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub recognized: bool,
}

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

/// How a goal ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalEnd {
    Complete,
    Cancelled,
}

/// Which records of one compaction a row is. A provider writes a compaction
/// as one record (`Whole`) or as a marker plus the summary it resumed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionPart {
    Marker,
    Summary,
    Whole,
}

/// What became of the conversation: replaced by a summary (`Full`), or only
/// old tool output cleared with the conversation kept (Claude's microcompact).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionKind {
    Full,
    Micro,
}

/// The summary the agent continued from, as the provider recorded it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionSummary {
    /// The row's `content_text` is the summary.
    Text,
    /// The provider stored it encrypted (Codex); nobody can show it.
    Encrypted,
}

/// One compaction as the provider recorded it. Every number is the
/// provider's, or computed from several of its fields (named in `derived`);
/// a number the provider did not record is absent, never estimated. Rows
/// sharing `key` are one compaction. Clients fold by `key` (a marker's
/// `covers` resolves aliases), so never pair a marker with a summary by
/// adjacency, text length or a label string: v1 did and mispaired them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionFacts {
    /// The provider's own id for the compaction (Claude's marker uuid,
    /// OpenCode's requesting message, Codex's compaction response).
    pub key: String,
    pub part: CompactionPart,
    pub kind: CompactionKind,
    /// `auto` or `manual`, as the provider named it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    /// Context size before the compaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_tokens: Option<u64>,
    /// Context size after it, where the provider measured it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_tokens: Option<u64>,
    /// Size of the summary the compaction wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_tokens: Option<u64>,
    /// Tokens a microcompact cleared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_saved: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<CompactionSummary>,
    /// Numbers computed from several provider fields (for example input plus
    /// cached tokens), by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derived: Vec<String>,
    /// A marker's own descendants in this parse (Claude attachment rows).
    /// A summary parsed in a later chunk names the first ancestor it could
    /// not see; the host pairs it through this list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub covers: Vec<String>,
}

impl CompactionFacts {
    pub fn new(key: impl Into<String>, part: CompactionPart) -> Self {
        Self {
            key: key.into(),
            part,
            kind: CompactionKind::Full,
            trigger: None,
            pre_tokens: None,
            post_tokens: None,
            summary_tokens: None,
            tokens_saved: None,
            duration_ms: None,
            summary: None,
            derived: Vec::new(),
            covers: Vec::new(),
        }
    }
}

impl ItemFacts {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn compaction(facts: CompactionFacts) -> Self {
        Self {
            kind: Some(ItemKind::Compaction),
            compaction: Some(facts),
            ..Self::default()
        }
    }

    pub fn reasoning(visibility: Visibility) -> Self {
        Self {
            kind: Some(ItemKind::Reasoning),
            visibility: Some(visibility),
            ..Self::default()
        }
    }

    pub fn phase(phase: Phase, source: PhaseSource) -> Self {
        Self {
            phase: Some(phase),
            phase_source: Some(source),
            ..Self::default()
        }
    }

    pub fn turn_end(reason: EndReason) -> Self {
        Self {
            kind: Some(ItemKind::TurnEnd),
            end_reason: Some(reason),
            ..Self::default()
        }
    }

    pub fn tool_outcome(outcome: ToolOutcome) -> Self {
        Self {
            outcome: Some(outcome),
            ..Self::default()
        }
    }

    /// A tool call's stated purpose, trimmed and bounded; blank is absent.
    pub fn intent(text: Option<&str>) -> Self {
        Self {
            intent: text.and_then(bounded_intent),
            ..Self::default()
        }
    }
}

const MAX_INTENT_CHARS: usize = 500;

/// Tools whose `description` argument states the call's purpose: shell calls
/// and subagent launches. On other tools (an issue tracker, an MCP server)
/// `description` is payload the call carries, not why it was made.
const DESCRIPTION_IS_INTENT: &[&str] = &[
    "bash",
    "shell",
    "shell_command",
    "exec_command",
    "run_shell_command",
    "run_terminal_cmd",
    "task",
    "agent",
];

/// A tool call's intent from its `description` argument, read only on tools
/// where that argument is the purpose.
pub fn description_intent(tool_name: Option<&str>, input: Option<&serde_json::Value>) -> ItemFacts {
    let purposeful = tool_name.is_some_and(|name| {
        DESCRIPTION_IS_INTENT
            .iter()
            .any(|known| known.eq_ignore_ascii_case(name))
    });
    if !purposeful {
        return ItemFacts::default();
    }
    ItemFacts::intent(
        input
            .and_then(|input| input.get("description"))
            .and_then(serde_json::Value::as_str),
    )
}

pub fn bounded_intent(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(MAX_INTENT_CHARS).collect())
}

/// Phase from a provider stop reason on the message that carries the text:
/// a message that stopped to call tools is commentary, one that stopped on its
/// own is the answer. Anything else (length, error, absent) says nothing.
pub fn phase_from_stop_reason(stop_reason: Option<&str>) -> Option<ItemFacts> {
    let phase = match stop_reason? {
        "tool_use" | "toolUse" | "tool-calls" | "tool_calls" => Phase::Commentary,
        "end_turn" | "stop" | "stop_sequence" => Phase::Final,
        _ => return None,
    };
    Some(ItemFacts::phase(phase, PhaseSource::Derived))
}

/// Compare a fixture's item rows with its committed `<fixture>.expected.json`
/// snapshot, which the managed provider contract reads to prove each item
/// signal. `LONGHOUSE_UPDATE_GOLDEN=1` rewrites it.
#[cfg(test)]
pub(crate) fn assert_item_snapshot(fixture: &str, events: Vec<serde_json::Value>) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(fixture)
        .with_extension("expected.json");
    let actual =
        serde_json::to_string_pretty(&serde_json::json!({ "events": events })).unwrap() + "\n";
    if std::env::var_os("LONGHOUSE_UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "{} is missing; run with LONGHOUSE_UPDATE_GOLDEN=1",
            path.display()
        )
    });
    assert_eq!(actual, expected, "{} drifted", path.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_facts_serialize_to_an_empty_object() {
        assert_eq!(serde_json::to_string(&ItemFacts::default()).unwrap(), "{}");
        assert!(ItemFacts::default().is_empty());
    }

    #[test]
    fn facts_serialize_in_snake_case() {
        let facts = ItemFacts::phase(Phase::Commentary, PhaseSource::Derived);
        assert_eq!(
            serde_json::to_value(&facts).unwrap(),
            serde_json::json!({"phase": "commentary", "phase_source": "derived"})
        );
        assert_eq!(
            serde_json::to_value(ItemFacts::turn_end(EndReason::HookContinued)).unwrap(),
            serde_json::json!({"kind": "turn_end", "end_reason": "hook_continued"})
        );
    }

    #[test]
    fn only_a_known_stop_reason_names_a_phase() {
        assert_eq!(
            phase_from_stop_reason(Some("tool_use")).unwrap().phase,
            Some(Phase::Commentary)
        );
        assert_eq!(
            phase_from_stop_reason(Some("end_turn")).unwrap().phase,
            Some(Phase::Final)
        );
        assert!(phase_from_stop_reason(Some("max_tokens")).is_none());
        assert!(phase_from_stop_reason(None).is_none());
    }

    #[test]
    fn description_is_intent_only_on_shell_and_subagent_tools() {
        let input = serde_json::json!({"description": "Run the tests"});
        assert_eq!(
            description_intent(Some("Bash"), Some(&input))
                .intent
                .as_deref(),
            Some("Run the tests")
        );
        assert_eq!(
            description_intent(Some("Task"), Some(&input))
                .intent
                .as_deref(),
            Some("Run the tests")
        );
        assert!(description_intent(Some("mcp__jira__create_issue"), Some(&input)).is_empty());
        assert!(description_intent(None, Some(&input)).is_empty());
    }

    #[test]
    fn a_blank_intent_is_absent_and_a_long_one_is_bounded() {
        assert_eq!(ItemFacts::intent(Some("  ")).intent, None);
        let long = "x".repeat(2000);
        assert_eq!(
            ItemFacts::intent(Some(&long))
                .intent
                .unwrap()
                .chars()
                .count(),
            MAX_INTENT_CHARS
        );
    }
}
