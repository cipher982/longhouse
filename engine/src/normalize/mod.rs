//! The render normalizer: turns stored raw records plus a capture witness into render records, session
//! facts and media refs. It runs on the Machine Agent (the shipper calls it) and on the Runtime Host
//! (`longhouse-normalizer`, engine/src/normalizer.rs). Nothing under here may reach the shipper, the
//! bridges, the control channel, the daemon or the CLI: the hosted image compiles only this tree plus
//! the leaf modules it names, and scripts/ops/normalizer_closure.py restarts the hosted server only
//! when one of those files changes.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::pipeline::parser::{
    self, ParseResult, ParsedEvent, ParsedMediaObject, Role, SessionMetadata,
};
use crate::raw_records::RawRecordBatch;
use crate::storage_v2_wire::{
    StorageV2Envelope, StorageV2MediaRef, StorageV2ProviderFact, StorageV2Record,
    StorageV2RenderRecord, StorageV2SessionFacts,
};

pub(crate) mod cursor;
pub(crate) mod opencode;
pub(crate) mod rebuild;
pub(crate) mod render;

// v5: reasoning rows carry `item.kind = reasoning` and no longer prefix their
// text with "Thinking:". Hosts rebuild every render from raw.
// v6: Antigravity hook injections are system rows, task notices are their own
// rows with background-task facts, and failed or backgrounded tool results
// carry `item.outcome`.
// v9: every compaction record carries `item.compaction` (key, part, the
// provider's numbers); Claude markers drop their `[trigger=…]` label text.
// v10: an Antigravity step is never timed before the step the provider put
// ahead of it, so a message sent mid-turn sorts at its step_index.
// v11: OpenCode's synthetic user text (the continuation after an automatic
// compaction) is a system row, and that compaction's summary ends no turn.
// v12: an Antigravity step timed later than its own stamp carries
// `item.provider_time`, the time Antigravity stamped, so the row shows when
// it was sent.
// v13: Codex's goal continuation (`<codex_internal_context>`) is a system row
// instead of nothing, `thread_goal_updated` is a `session.goal` fact, and a
// Cursor harness block spanning several lines is context, not a prompt.
// v14: Codex's goal continuation with whitespace after its closing tag is a
// system row too, and an Antigravity checkpoint keeps `item.provider_time`
// and reports no summary size when it wrote zero output tokens.
// v15: a step index Antigravity reuses for another record of one transcript
// (one conversation running twice at once) is kept, under an id from its byte
// offset, instead of dropped; a legacy `logs.json` message is named by its own
// CLI session, not the document's first.
// v16: an Antigravity user row carries `item.command` when Antigravity
// recorded the text as its own slash command, a `/goal` is a `session.goal`
// fact, and the reply that ends the goal carries `item.goal_end`.
// v17: an Antigravity slash command recorded in `<ADDITIONAL_METADATA>` is
// captured even when appended after a continuation block (`</longhouse_user_message>/goal`),
// and host rebuilds persist newly parsed provider facts.
// v18: Codex async `AgentMessage` records (`request_user_input_async`,
// `send_message_to_user_async`) emitted only under `event_msg/item_completed`
// with `delivery: "async"` are parsed as durable assistant messages.
// v19: Claude retains worker ids without a sidecar. Codex and OpenCode
// retain worker labels. OpenCode resolves a
// single child per task and OMP rejects a self-parent in its header.
// v20: Codex's record of each command it ran is a `tool.executed` fact.
// v21: same output as v20. Host rebuilds dropped every fact they parsed until
// now, so stored sessions need another pass to get v20's.
// v22: a stop ends the turn as interrupted where it was lost: an OpenCode
// message whose last part shipped before its error, and the plugin note Claude
// Code records for the Longhouse mod's marker. OpenCode, Pi and OMP turn ends
// are `turn.end` facts, which is what a host serves them from.
// v23: an Antigravity message of images alone is `[image attached: <mime>]`,
// not the provider's empty `<USER_REQUEST>` wrapper and its metadata.
pub(crate) const PARSER_REVISION: &str = "engine-parser-v23";
pub(crate) const ORDERING_REVISION: &str = "semantic-order-v2";
// v7: failed/aborted managed prose remains inspectable as abandoned output,
// without authorizing it as a committed head reply. Replay historical sources.
// v11: a store summary blob (`isSummary`) is a compaction row, not a user turn.
// v12: the root order is the whole conversation: each compaction archive's
// messages and summary (root field 13), then the current root. A compaction
// or a replay no longer drops what came before it.
// v13: a user text is harness when it is nothing but closed elements, one a
// Cursor root, over any number of lines (a multi-line `<system_reminder>` was
// read as the prompt and broke receipt alignment); a `<user_query>` behind a
// timestamp and a `<system_notification>` is unwrapped.
// v14: unwrap legacy `Longhouse Console continuation context:` wrappers on
// Cursor user messages, and classify Cursor's internal auto-continuation prompt
// as a provider notification even when `prompt_history.json` is absent.
// v15: a message is dated by its own step in the root's turn list, where the
// store keeps one. Replays sessions whose rows sat at the session's start.
// v16: a Task call's description is also intent in the input form.
pub(crate) const CURSOR_PARSER_REVISION: &str = "cursor-store-render-v16-input-intent";

/// What the host normalizer reports: every parser revision a rebuild can run.
/// A bump of either makes the host render shadow compare stored envelopes again.
#[allow(dead_code)] // `longhouse-normalizer` uses it.
pub(crate) fn normalizer_revision() -> String {
    format!("{PARSER_REVISION}+{CURSOR_PARSER_REVISION}")
}
