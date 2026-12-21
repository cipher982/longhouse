//! Cursor store render: the witness a laptop ships and the render rebuilt from it.

use super::*;
use crate::pipeline::items::{
    description_intent, CompactionFacts, CompactionPart, CompactionSummary, EndReason, ItemFacts,
    Phase, PhaseSource, Visibility,
};

pub(crate) fn block_id(blob_id: &str, subordinal: usize) -> String {
    let key = format!("cursor:{blob_id}:{subordinal}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).to_string()
}

pub(crate) fn cursor_message_blocks(message: &Value) -> Vec<Value> {
    match message.get("content") {
        Some(Value::Array(values)) => values.clone(),
        Some(Value::String(text)) => vec![serde_json::json!({"type":"text","text":text})],
        _ => Vec::new(),
    }
}

/// What the Cursor render needs beyond the envelope's own records, answered
/// on the laptop from the whole store, the hook receipts and the prompt
/// history, and shipped as the envelope's capture witness. Keys are
/// `(message_order, subordinal)`: a block's place in the root order, which is
/// the whole conversation across compactions (`cursor_conversation_order`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CursorRenderInputs {
    /// SHA-256 of each trimmed user text in this envelope that Cursor's prompt
    /// history records as typed. Absent when the history does not cover this
    /// conversation, which leaves every user turn a user turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed_prompts: Option<Vec<String>>,
    /// Text and reasoning blocks no provider receipt authorizes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suppressed: Vec<(usize, usize)>,
    /// Text a failed or aborted turn produced. It is served as `branch_kind=abandoned`, never as a
    /// successful reply (Cursor's store kept ten assistant rows of one failed run). Only uniquely
    /// aligned prose lands here; ambiguous alignment and reasoning stay raw-only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub abandoned: Vec<(usize, usize)>,
    /// The newest turn failed and nothing has superseded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_failure: Option<CursorTurnFailureWitness>,
    /// Each rendered message's clock in microseconds, keyed by its place in
    /// the root order (`cursor_message_clocks`). The records in an envelope do
    /// not say when their messages happened, so without this every row read as
    /// the moment the conversation began.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub message_clocks: Vec<(usize, i64)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CursorTurnFailureWitness {
    pub generation_id: String,
    pub status: String,
    /// Cursor's own words for the failure, when its projection carried them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_error: Option<String>,
}

/// Everything a host needs, with the envelope's records and the epoch's
/// earlier records, to rebuild a Cursor store envelope exactly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CursorStoreWitness {
    pub conversation_uuid: String,
    pub root_blob_id: Option<String>,
    /// False when the store's root order could not be read; nothing renders.
    pub root_available: bool,
    /// The root order, shipped only when no `root_observation` record for
    /// `root_blob_id` sits in this epoch before the envelope's end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_message_blob_ids: Option<Vec<String>>,
    /// The compaction archives (root field 13, oldest first) the root order
    /// was built from: each archive's messages and summary come before the
    /// current root's messages. The capture records each archive's blob ahead
    /// of the root observation that names it. Empty for a conversation that
    /// never compacted, and in witnesses from before
    /// `cursor-store-render-v12`, whose keys index the current root alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compaction_archives: Vec<String>,
    pub started_at: String,
    pub last_activity_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<crate::pipeline::source::WorkspaceWitness>,
    /// A managed launch owns this conversation.
    pub managed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    /// The provider session this managed session ran before, set only when
    /// this envelope opens with a conversation reset boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_provider_session_id: Option<String>,
    #[serde(flatten)]
    pub render: CursorRenderInputs,
}

pub(crate) fn cursor_typed_prompt_hash(text: &str) -> String {
    cursor_record_hash(text.trim().as_bytes())
}

pub(crate) type SelectedCursorBlobs = HashMap<String, (u64, usize, Vec<u8>)>;

pub(crate) fn selected_cursor_blobs(selected: &[CursorRawRecord]) -> SelectedCursorBlobs {
    let mut selected_blobs = HashMap::new();
    for (raw_record_ordinal, record) in selected.iter().enumerate() {
        let Ok(wrapper) = serde_json::from_slice::<Value>(&record.bytes) else {
            continue;
        };
        if !matches!(
            wrapper.get("kind").and_then(Value::as_str),
            Some("blob" | "root_reference")
        ) {
            continue;
        }
        let Some(blob_id) = wrapper.get("blob_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(encoded) = wrapper.get("blob_bytes_b64").and_then(Value::as_str) else {
            continue;
        };
        let Ok(bytes) = BASE64_STANDARD.decode(encoded) else {
            continue;
        };
        selected_blobs.insert(
            blob_id.to_string(),
            (record.source_position, raw_record_ordinal, bytes),
        );
    }
    selected_blobs
}

/// The Cursor render as a function of the root order, the envelope's records
/// and the witness answers. Laptop and Runtime Host both call this.
pub(crate) fn render_cursor_records(
    root_ids: Option<&[String]>,
    selected: &[CursorRawRecord],
    started_at_us: i64,
    inputs: &CursorRenderInputs,
) -> Result<Vec<StorageV2RenderRecord>> {
    let Some(root_ids) = root_ids else {
        return Ok(Vec::new());
    };
    let selected_blobs = selected_cursor_blobs(selected);
    let suppressed: HashSet<(usize, usize)> = inputs.suppressed.iter().copied().collect();
    let abandoned_blocks: HashSet<(usize, usize)> = inputs.abandoned.iter().copied().collect();
    let typed: Option<HashSet<&str>> = inputs
        .typed_prompts
        .as_ref()
        .map(|hashes| hashes.iter().map(String::as_str).collect());
    let is_typed = |text: &str| {
        typed
            .as_ref()
            .is_some_and(|typed| typed.contains(cursor_typed_prompt_hash(text).as_str()))
    };
    let typed_check: Option<&dyn Fn(&str) -> bool> = typed.is_some().then_some(&is_typed as _);
    let clocks: HashMap<usize, i64> = inputs.message_clocks.iter().copied().collect();
    // The conversation's last message decides which page owns a turn-outcome
    // row, so a paged capture emits it once instead of once per page.
    let carries_conversation_tail = root_ids
        .last()
        .is_some_and(|tail| selected_blobs.contains_key(tail));
    let mut records = Vec::new();
    for (message_order, blob_id) in root_ids.iter().enumerate() {
        let Some((source_position, raw_record_ordinal, blob_bytes)) = selected_blobs.get(blob_id)
        else {
            continue;
        };
        let message: Value = match serde_json::from_slice(blob_bytes) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("assistant");
        let blocks = cursor_message_blocks(&message);
        let phase = cursor_message_phase(&message);
        // Cursor writes the summary it continues from after a compaction as
        // a user message; nobody typed it.
        let is_compaction_summary = message
            .pointer("/providerOptions/cursor/isSummary")
            .and_then(Value::as_bool)
            == Some(true);
        for (subordinal, block) in blocks.iter().enumerate() {
            let kind = block
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let mut abandoned = false;
            let mut interaction_kind: Option<String> = None;
            let (
                event_role,
                content_text,
                tool_name,
                tool_input_json,
                tool_output_text,
                tool_call_id,
            ) = match kind {
                "text" | "reasoning" => {
                    let text = block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if matches!(kind, "text" | "reasoning") {
                        let key = (message_order, subordinal);
                        if suppressed.contains(&key) {
                            continue;
                        }
                        abandoned = abandoned_blocks.contains(&key);
                    }
                    let (effective_role, effective_text, kind_override) = if kind == "reasoning" {
                        ("assistant".to_string(), text, None)
                    } else if is_compaction_summary {
                        (
                            "system".to_string(),
                            text,
                            Some("compaction_boundary".to_string()),
                        )
                    } else {
                        classify_cursor_text_with(role, &text, typed_check)
                    };
                    interaction_kind = kind_override;
                    (effective_role, Some(effective_text), None, None, None, None)
                }
                // Reasoning the provider kept: recorded, never displayed, and
                // never counted as an assistant message.
                "redacted-reasoning" => ("assistant".to_string(), None, None, None, None, None),
                "tool-call" => (
                    "assistant".to_string(),
                    None,
                    block
                        .get("toolName")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    block.get("args").or_else(|| block.get("input")).cloned(),
                    None,
                    block
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                ),
                "tool-result" => (
                    "tool".to_string(),
                    None,
                    block
                        .get("toolName")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    None,
                    block.get("result").map(|value| match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    }),
                    block
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                ),
                _ => (
                    role.to_string(),
                    Some(String::new()),
                    None,
                    None,
                    None,
                    None,
                ),
            };
            let item = if is_compaction_summary && kind == "text" {
                // One record is the whole compaction; the store keeps no
                // token counts for it.
                let mut facts = CompactionFacts::new(blob_id.as_str(), CompactionPart::Whole);
                facts.summary = Some(CompactionSummary::Text);
                ItemFacts::compaction(facts)
            } else {
                cursor_block_item(kind, &event_role, block, &phase)
            };
            records.push(StorageV2RenderRecord {
                item,
                event_id: block_id(blob_id, subordinal),
                order_time_us: clocks
                    .get(&message_order)
                    .copied()
                    .unwrap_or(started_at_us + message_order as i64 * 1_000)
                    + subordinal as i64,
                source_position: *source_position,
                event_subordinal: subordinal as u32,
                role: event_role,
                content_text,
                tool_name,
                tool_input_json,
                tool_output_text,
                tool_call_id,
                thread_id: None,
                branch_kind: if abandoned {
                    Some("abandoned".to_string())
                } else {
                    matches!(kind, "reasoning" | "redacted-reasoning")
                        .then(|| "reasoning".to_string())
                },
                parent_uuid: None,
                interaction_kind,
                raw_record_ordinal: *raw_record_ordinal,
            });
        }
    }
    if carries_conversation_tail {
        append_cursor_turn_failure(&mut records, inputs.turn_failure.as_ref(), started_at_us);
    }
    Ok(records)
}

/// Cursor reports a failed turn only through its hook stream: the store keeps
/// whatever prose the attempt produced (suppressed or abandoned, never a head
/// reply) and says nothing about the outcome. Without this row a failed turn
/// reads as a session that simply stopped talking — which is exactly what the
/// phone showed while the terminal showed an error.
///
/// Exactly one row, on the page that carries the conversation's last message,
/// and only while nothing has superseded the failure. `event_key` is derived
/// per render object, so appending to every page of a paged capture would put
/// one duplicate in the timeline per page.
/// Cursor carries OpenAI's phase label on messages from OpenAI models.
fn cursor_message_phase(message: &Value) -> ItemFacts {
    match message
        .pointer("/providerOptions/cursor/openaiPhase")
        .and_then(Value::as_str)
    {
        Some("commentary") => ItemFacts::phase(Phase::Commentary, PhaseSource::Native),
        Some("final_answer") => ItemFacts::phase(Phase::Final, PhaseSource::Native),
        _ => ItemFacts::default(),
    }
}

/// One store block's item facts: reasoning (redacted is withheld), the
/// message's phase on assistant text, a call's stated purpose.
fn cursor_block_item(kind: &str, role: &str, block: &Value, phase: &ItemFacts) -> ItemFacts {
    match kind {
        "reasoning" => ItemFacts::reasoning(
            if block
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
            {
                Visibility::Full
            } else {
                Visibility::Withheld
            },
        ),
        "redacted-reasoning" => ItemFacts::reasoning(Visibility::Withheld),
        "text" if role == "assistant" => phase.clone(),
        "tool-call" => description_intent(
            block.get("toolName").and_then(Value::as_str),
            block.get("args").or_else(|| block.get("input")),
        ),
        _ => ItemFacts::default(),
    }
}

pub(crate) fn append_cursor_turn_failure(
    records: &mut Vec<StorageV2RenderRecord>,
    failure: Option<&CursorTurnFailureWitness>,
    started_at_us: i64,
) {
    let Some(failure) = failure else {
        return;
    };
    let provider_error = failure.provider_error.as_deref();
    // Anchor to the last selected record: the row reads raw evidence this
    // envelope already carries rather than inventing a record of its own.
    let Some((source_position, raw_record_ordinal, last_order_time_us)) =
        records.last().map(|record| {
            (
                record.source_position,
                record.raw_record_ordinal,
                record.order_time_us,
            )
        })
    else {
        return;
    };
    let event_id_material = format!("cursor:turn-failed:{}", failure.generation_id);
    // Prefer the provider's own words. Without them the row still has to say
    // something a reader can act on, so it says what is certain: the turn
    // failed, and nothing it produced became a reply.
    let label = match provider_error {
        Some(message) if failure.status == "aborted" => {
            format!("Cursor stopped this turn before it finished: {message}")
        }
        Some(message) => format!("Cursor reported this turn failed: {message}"),
        None if failure.status == "aborted" => {
            "Cursor stopped this turn before it finished.".to_string()
        }
        None => {
            "Cursor reported this turn failed. Its output was not committed as a reply.".to_string()
        }
    };
    records.push(StorageV2RenderRecord {
        item: ItemFacts::turn_end(if failure.status == "aborted" {
            EndReason::Aborted
        } else {
            EndReason::Error
        }),
        event_id: Uuid::new_v5(&Uuid::NAMESPACE_URL, event_id_material.as_bytes()).to_string(),
        parent_uuid: None,
        order_time_us: last_order_time_us.max(started_at_us).saturating_add(1),
        source_position,
        event_subordinal: 0,
        role: "system".to_string(),
        content_text: Some(label),
        tool_name: None,
        tool_input_json: None,
        tool_output_text: None,
        tool_call_id: None,
        thread_id: None,
        branch_kind: None,
        interaction_kind: Some("provider_notification".to_string()),
        raw_record_ordinal,
    });
}

const CURSOR_AUTO_CONTINUATION_PROMPT_PREFIX: &str =
    "Briefly inform the user about the task result and perform any follow-up actions";

/// `typed` answers whether the prompt history records a text as typed; absent
/// when the history does not cover the conversation.
pub(crate) fn classify_cursor_text_with(
    role: &str,
    text: &str,
    typed: Option<&dyn Fn(&str) -> bool>,
) -> (String, String, Option<String>) {
    let (effective_role, effective_text) = classify_cursor_text(role, text);
    if effective_role != "user" {
        return (effective_role, effective_text, None);
    }
    let unwrapped = parser::strip_cursor_console_continuation_wrapper(&effective_text)
        .or_else(|| parser::strip_longhouse_continuation_wrapper(&effective_text))
        .map(str::to_owned)
        .unwrap_or(effective_text);
    if unwrapped
        .trim_start()
        .starts_with(CURSOR_AUTO_CONTINUATION_PROMPT_PREFIX)
        && typed.is_none_or(|is_typed| !is_typed(&unwrapped))
    {
        return (
            "system".to_string(),
            unwrapped,
            Some("provider_notification".to_string()),
        );
    }
    match typed {
        Some(typed) if !typed(&unwrapped) => (
            "system".to_string(),
            unwrapped,
            Some("provider_notification".to_string()),
        ),
        _ => (effective_role, unwrapped, None),
    }
}

pub(crate) fn classify_cursor_text(role: &str, text: &str) -> (String, String) {
    if role != "user" {
        return (role.to_string(), text.to_string());
    }
    let (effective_text, effective_role) = parser::cursor_user_text(text);
    let effective_role = match effective_role {
        Role::System => "system",
        Role::User => "user",
        _ => role,
    };
    (effective_role.to_string(), effective_text)
}

/// Every render record of a conversation a managed launch bound to a thread
/// carries that thread.
pub(crate) fn apply_cursor_thread(
    records: &mut [StorageV2RenderRecord],
    witness: &CursorStoreWitness,
) {
    if let Some(thread_id) = witness.thread_id.as_ref() {
        for record in records {
            record.thread_id = Some(thread_id.clone());
        }
    }
}

pub(crate) fn cursor_session_facts(
    witness: &CursorStoreWitness,
    render_ready: bool,
) -> Result<StorageV2SessionFacts> {
    let time = |value: &str| -> Result<String> {
        Ok(DateTime::parse_from_rfc3339(value)
            .context("Cursor witness time is not RFC 3339")?
            .with_timezone(&Utc)
            .to_rfc3339())
    };
    Ok(StorageV2SessionFacts {
        provider_session_id: Some(witness.conversation_uuid.clone()),
        environment: "local".to_string(),
        project: witness
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.project.clone()),
        cwd: witness
            .workspace
            .as_ref()
            .map(|workspace| workspace.cwd.clone()),
        git_repo: witness
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.git_repo.clone()),
        git_branch: None,
        provider_version: None,
        started_at: time(&witness.started_at)?,
        last_activity_at: time(&witness.last_activity_at)?,
        ended_at: None,
        origin_kind: Some("cursor_store".to_string()),
        hidden_from_default_timeline: !witness.managed || !render_ready,
        launch_actor: None,
        launch_surface: None,
        // Cursor stores no subagent lineage.
        is_subagent: false,
        parent_provider_session_id: None,
        parent_tool_call_id: None,
        workflow_run_id: None,
        parent_longhouse_session_id: None,
    })
}

/// One stored raw record of a Cursor store capture: its place in the epoch and its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorRawRecord {
    pub source_position: u64,
    pub bytes: Vec<u8>,
}

/// The content hash that names a Cursor raw record, and a typed prompt in a witness.
pub fn cursor_record_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod compaction_tests {
    use super::*;

    fn blob(position: u64, blob_id: &str, message: Value) -> CursorRawRecord {
        let bytes = serde_json::to_vec(&message).unwrap();
        CursorRawRecord {
            source_position: position,
            bytes: serde_json::to_vec(&serde_json::json!({
                "kind": "blob",
                "blob_id": blob_id,
                "blob_bytes_b64": BASE64_STANDARD.encode(bytes),
            }))
            .unwrap(),
        }
    }

    #[test]
    fn delegation_cursor_task_keeps_the_call_and_result_without_a_child_id() {
        let args = serde_json::json!({"subagent_type":"explore","description":"Check parser"});
        let selected = vec![
            blob(
                0,
                "call",
                serde_json::json!({"role":"assistant","content":[
                    {"type":"tool-call","toolName":"Task","toolCallId":"call-task","input":args}
                ]}),
            ),
            blob(
                1,
                "result",
                serde_json::json!({"role":"tool","content":[
                    {"type":"tool-result","toolName":"Task","toolCallId":"call-task","result":"Done"}
                ]}),
            ),
        ];
        let roots = vec!["call".to_string(), "result".to_string()];
        let records = render_cursor_records(
            Some(&roots),
            &selected,
            1_779_000_000_000_000,
            &CursorRenderInputs::default(),
        )
        .unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].tool_input_json.as_ref(), Some(&args));
        assert_eq!(records[0].item.intent.as_deref(), Some("Check parser"));
        assert_eq!(records[1].tool_output_text.as_deref(), Some("Done"));
        assert!(records
            .iter()
            .all(|r| r.tool_call_id.as_deref() == Some("call-task") && r.thread_id.is_none()));
    }

    /// Cursor's summary is a user blob flagged `providerOptions.cursor.isSummary`
    /// whose content is one string (114 real blobs, 2026-12-10). It rendered as a
    /// user bubble; it is the provider's compaction.
    #[test]
    fn summary_blob_renders_as_a_compaction_row_not_a_user_message() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/golden/cursor/store_compaction.json"
        ))
        .unwrap();
        // The root Cursor writes at a compaction: the in-progress prompt, then
        // the summary, then the continuation.
        let selected = vec![
            blob(
                0,
                "b-typed",
                serde_json::json!({"role": "user", "content": [{"type": "text", "text": "<user_query>fix the queue</user_query>"}]}),
            ),
            blob(1, "b-summary", fixture["message"].clone()),
            blob(
                2,
                "b-next",
                serde_json::json!({"role": "assistant", "content": [{"type": "text", "text": "Carrying on."}]}),
            ),
        ];
        let roots = vec![
            "b-typed".to_string(),
            "b-summary".to_string(),
            "b-next".to_string(),
        ];
        let records = render_cursor_records(
            Some(&roots),
            &selected,
            1_779_000_000_000_000,
            &CursorRenderInputs::default(),
        )
        .unwrap();

        assert_eq!(records[0].role, "user");
        let summary = &records[1];
        assert_eq!(summary.role, "system");
        assert_eq!(
            summary.interaction_kind.as_deref(),
            Some("compaction_boundary")
        );
        let mut expected = CompactionFacts::new("b-summary", CompactionPart::Whole);
        expected.summary = Some(CompactionSummary::Text);
        assert_eq!(summary.item, ItemFacts::compaction(expected));
        assert!(summary
            .content_text
            .as_deref()
            .is_some_and(|text| text.contains("The queue fix is in progress.")));
        assert_eq!(
            records
                .iter()
                .filter(|record| record.item.compaction.is_some())
                .count(),
            1,
            "one record per compaction"
        );
        assert_eq!(records[2].role, "assistant");
    }

    #[test]
    fn classify_cursor_text_with_unwraps_legacy_console_continuation_and_auto_continuation() {
        let wrapped = "Longhouse Console continuation context: stock Cursor print resume preserves the native chat identity but may omit earlier turns from model context. Treat the following local, durable records as the immediately preceding conversation.\n<conversation_history>\n<turn>\n<user>old</user>\n<assistant>reply</assistant>\n</turn>\n</conversation_history>\n<current_user_message>\nwhere can i follow/see these updates? where on slack\n</current_user_message>";
        let (role, text, kind) = classify_cursor_text_with("user", wrapped, None);
        assert_eq!(role, "user");
        assert_eq!(text, "where can i follow/see these updates? where on slack");
        assert_eq!(kind, None);

        let auto = "Briefly inform the user about the task result and perform any follow-up actions (if needed).";
        let (role, text, kind) = classify_cursor_text_with("user", auto, None);
        assert_eq!(role, "system");
        assert_eq!(text, auto);
        assert_eq!(kind.as_deref(), Some("provider_notification"));
    }
}
