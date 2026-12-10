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
pub(crate) const PARSER_REVISION: &str = "engine-parser-v12";
pub(crate) const ORDERING_REVISION: &str = "semantic-order-v2";
// v7: failed/aborted managed prose remains inspectable as abandoned output,
// without authorizing it as a committed head reply. Replay historical sources.
// v11: a store summary blob (`isSummary`) is a compaction row, not a user turn.
// v12: the root order is the whole conversation: each compaction archive's
// messages and summary (root field 13), then the current root. A compaction
// or a replay no longer drops what came before it.
pub(crate) const CURSOR_PARSER_REVISION: &str = "cursor-store-render-v12-compaction-history";

/// What the host normalizer reports: every parser revision a rebuild can run.
/// A bump of either makes the host render shadow compare stored envelopes again.
pub(crate) fn normalizer_revision() -> String {
    format!("{PARSER_REVISION}+{CURSOR_PARSER_REVISION}")
}
