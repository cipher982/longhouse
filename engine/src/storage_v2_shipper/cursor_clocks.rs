//! When each message of a Cursor-harness conversation happened.

use std::collections::HashSet;

use super::*;
use crate::cursor_store::{CursorClockInputs, CursorStep};

/// The time Cursor stamps on a prompt it sends the model:
/// `<timestamp>Tuesday, Dec 1, 2026, 9:22 PM (UTC-5)</timestamp>` at the start
/// of the user text. Minute precision, in the user's local offset.
pub(super) fn cursor_prompt_clock(text: &str) -> Option<DateTime<Utc>> {
    let rest = text.trim_start().strip_prefix("<timestamp>")?;
    let (stamp, _) = rest.split_once("</timestamp>")?;
    // Drop the weekday; it is implied by the date.
    let (_, stamp) = stamp.split_once(", ")?;
    let (local, offset) = stamp.split_once(" (UTC")?;
    let offset = offset.strip_suffix(')')?;
    let offset_seconds = if offset.is_empty() {
        0
    } else {
        let (sign, digits) = match offset.as_bytes().first()? {
            b'+' => (1, &offset[1..]),
            b'-' => (-1, &offset[1..]),
            _ => return None,
        };
        let (hours, minutes) = digits.split_once(':').unwrap_or((digits, "0"));
        sign * (hours.parse::<i32>().ok()? * 3600 + minutes.parse::<i32>().ok()? * 60)
    };
    let naive = chrono::NaiveDateTime::parse_from_str(local.trim(), "%b %d, %Y, %I:%M %p").ok()?;
    chrono::TimeZone::from_local_datetime(&chrono::FixedOffset::east_opt(offset_seconds)?, &naive)
        .single()
        .map(|time| time.with_timezone(&Utc))
}

/// A user prompt's clock: its turn's, or without one its `<timestamp>` stamp,
/// sharpened to the second by the `beforeSubmitPrompt` receipt for the same
/// words within that minute. The stamp may sit in any text block (an
/// attachment block can come first), and it overrules a turn clock outside its
/// minute, which belongs to another turn with the same words.
/// A receipt in `used` already timed an earlier prompt: the same words sent
/// twice in one minute take one receipt each.
fn cursor_prompt_message_clock(
    message: &Value,
    turn_clock: Option<DateTime<Utc>>,
    prompt_times: &[(String, DateTime<Utc>)],
    used: &mut HashSet<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let blocks = cursor_message_blocks(message);
    let Some((text, stamp)) = blocks.iter().find_map(|block| {
        let text = block.get("text").and_then(Value::as_str)?;
        Some((text, cursor_prompt_clock(text)?))
    }) else {
        return turn_clock;
    };
    let window = stamp - chrono::Duration::seconds(60)..stamp + chrono::Duration::seconds(120);
    if let Some(turn_clock) = turn_clock.filter(|at| window.contains(at)) {
        return Some(turn_clock);
    }
    let (_, prompt) = classify_cursor_text("user", text);
    let prompt = prompt.trim();
    let sharpened = prompt_times
        .iter()
        .filter(|(text, at)| text.trim() == prompt && window.contains(at) && !used.contains(at))
        .min_by_key(|(_, at)| (*at - stamp).num_milliseconds().abs())
        .map(|(_, at)| *at);
    if let Some(at) = sharpened {
        used.insert(at);
    }
    Some(sharpened.unwrap_or(stamp))
}

/// The clock of the step each message records, or `None` where no step
/// matches. Tool calls match by id; prompts and replies by their text, walking
/// both lists from the end. Backwards, because the newest turns are the ones a
/// provider keeps: a repeated "yes" then finds its own turn or none, and never
/// takes a later one's time.
fn step_clocks(messages: &[Option<Value>], steps: &[CursorStep]) -> Vec<Option<i64>> {
    let tools: HashMap<&str, usize> = steps
        .iter()
        .enumerate()
        .filter_map(|(index, step)| match step {
            CursorStep::Tool { call_id, .. } => Some((call_id.as_str(), index)),
            _ => None,
        })
        .collect();
    let mut clocks = vec![None; messages.len()];
    // Steps from here on belong to messages already walked.
    let mut end = steps.len();
    for (message, clock) in messages.iter().zip(clocks.iter_mut()).rev() {
        let Some(message) = message else { continue };
        let role = message.get("role").and_then(Value::as_str);
        let blocks = cursor_message_blocks(message);
        let block_text = |block: &Value| {
            block
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_default()
        };
        let tool = |block: &Value, end: &mut usize| {
            let index = *tools.get(block.get("toolCallId").and_then(Value::as_str)?)?;
            *end = index;
            match &steps[index] {
                CursorStep::Tool {
                    started_at_ms,
                    completed_at_ms,
                    ..
                } => Some((*started_at_ms, *completed_at_ms)),
                _ => None,
            }
        };
        *clock = match role {
            Some("user") => {
                blocks.iter().find_map(|block| {
                    let (role, prompt) = classify_cursor_text("user", &block_text(block));
                    let prompt = prompt.trim();
                    if role != "user" || prompt.is_empty() {
                        return None;
                    }
                    let (index, at) = steps[..end].iter().enumerate().rev().find_map(
                        |(index, step)| match step {
                            CursorStep::Prompt { text, at_ms } if text.trim() == prompt => {
                                Some((index, *at_ms))
                            }
                            _ => None,
                        },
                    )?;
                    end = index;
                    Some(at)
                })
            }
            Some("tool") => blocks
                .iter()
                .find_map(|block| tool(block, &mut end))
                .map(|(started, completed)| completed.unwrap_or(started)),
            Some("assistant") => {
                // A message is as old as the reply in it; a tool call starts
                // right after, and a thought ends before.
                let (mut reply, mut call, mut thought) = (None, None, None);
                for block in blocks.iter().rev() {
                    match block.get("type").and_then(Value::as_str) {
                        Some("tool-call") => {
                            call = tool(block, &mut end).map(|(started, _)| started).or(call);
                        }
                        Some(kind @ ("text" | "reasoning")) => {
                            let wanted = block_text(block);
                            // Only this turn's: stop at the prompt before it.
                            let found = steps[..end]
                                .iter()
                                .enumerate()
                                .rev()
                                .take_while(|(_, step)| !matches!(step, CursorStep::Prompt { .. }))
                                .find_map(|(index, step)| match step {
                                    CursorStep::Text { text, at_ms }
                                        if text.trim() == wanted.trim() =>
                                    {
                                        Some((index, *at_ms))
                                    }
                                    _ => None,
                                });
                            if let Some((index, at)) = found {
                                end = index;
                                let slot = if kind == "text" {
                                    &mut reply
                                } else {
                                    &mut thought
                                };
                                slot.get_or_insert(at);
                            }
                        }
                        _ => {}
                    }
                }
                reply.or(call).or(thought)
            }
            _ => None,
        };
    }
    clocks
}

/// One clock per message in root order. A message takes its step's time, a
/// user prompt without one its own stamp; any other message follows the one
/// before it by a millisecond. The running maximum keeps root order even when
/// two prompts share a minute, and because it is computed over the whole root,
/// every envelope agrees.
pub(super) fn cursor_message_clocks(
    root_ids: &[String],
    inputs: &CursorClockInputs,
    started_at_us: i64,
    prompt_times: &[(String, DateTime<Utc>)],
) -> Vec<i64> {
    let messages: Vec<Option<Value>> = root_ids
        .iter()
        .map(|id| serde_json::from_slice(inputs.messages.get(id)?).ok())
        .collect();
    let mut clocks = Vec::with_capacity(root_ids.len());
    let mut previous = started_at_us - 1_000;
    let mut used = HashSet::new();
    for (message, step) in messages.iter().zip(step_clocks(&messages, &inputs.steps)) {
        let next = previous + 1_000;
        let step = step.and_then(DateTime::from_timestamp_millis);
        let clock = message
            .as_ref()
            .and_then(|message| cursor_prompt_message_clock(message, step, prompt_times, &mut used))
            .or(step)
            .map_or(next, |at| at.timestamp_micros().max(next));
        clocks.push(clock);
        previous = clock;
    }
    clocks
}

#[cfg(test)]
mod tests {
    use super::*;

    const START_MS: i64 = 1_797_867_261_426;

    fn prompt(text: &str, at: i64) -> CursorStep {
        CursorStep::Prompt {
            text: text.into(),
            at_ms: START_MS + at,
        }
    }

    fn text(text: &str, at: i64) -> CursorStep {
        CursorStep::Text {
            text: text.into(),
            at_ms: START_MS + at,
        }
    }

    fn tool(id: &str, started: i64, completed: Option<i64>) -> CursorStep {
        CursorStep::Tool {
            call_id: id.into(),
            started_at_ms: START_MS + started,
            completed_at_ms: completed.map(|at| START_MS + at),
        }
    }

    fn user(text: &str) -> Value {
        serde_json::json!({"role": "user", "content": [{"type": "text",
            "text": format!("<user_query>\n{text}\n</user_query>")}]})
    }

    fn reply(text: &str) -> Value {
        serde_json::json!({"role": "assistant", "content": [{"type": "text", "text": text}]})
    }

    fn call(thought: &str, id: &str) -> Value {
        serde_json::json!({"role": "assistant", "content": [
            {"type": "reasoning", "text": thought},
            {"type": "tool-call", "toolCallId": id, "toolName": "Shell", "args": {}}]})
    }

    fn result(id: &str) -> Value {
        serde_json::json!({"role": "tool", "id": id, "content": [
            {"type": "tool-result", "toolCallId": id, "toolName": "Shell", "result": "ok"}]})
    }

    /// Each message's clock as milliseconds after the session began.
    fn offsets(messages: &[Value], steps: Vec<CursorStep>) -> Vec<f64> {
        let ids: Vec<String> = (0..messages.len()).map(|index| index.to_string()).collect();
        let inputs = CursorClockInputs {
            messages: ids
                .iter()
                .zip(messages)
                .map(|(id, message)| (id.clone(), serde_json::to_vec(message).unwrap()))
                .collect(),
            steps,
        };
        cursor_message_clocks(&ids, &inputs, START_MS * 1_000, &[])
            .into_iter()
            .map(|clock| (clock - START_MS * 1_000) as f64 / 1_000.0)
            .collect()
    }

    #[test]
    fn every_message_takes_the_time_of_its_own_step() {
        let messages = [
            serde_json::json!({"role": "system", "content": "You are an agent"}),
            user("count lines"),
            call("think first", "call_1"),
            result("call_1"),
            reply("3 lines"),
            user("again"),
            reply("3 lines"),
        ];
        let steps = vec![
            prompt("count lines", 850),
            text("think first", 1_200),
            tool("call_1", 1_300, Some(7_400)),
            text("3 lines", 7_500),
            prompt("again", 17_600),
            text("3 lines", 18_000),
        ];
        assert_eq!(
            offsets(&messages, steps),
            vec![0.0, 850.0, 1_300.0, 7_400.0, 7_500.0, 17_600.0, 18_000.0]
        );
    }

    #[test]
    fn a_message_with_no_step_follows_the_one_before_it() {
        // The turn list lost the first turn, as if the provider had trimmed
        // it: its "yes" must not take the last turn's time.
        let messages = [
            user("yes"),
            reply("Done."),
            user("next"),
            call("hm", "call_1"),
            result("call_1"),
            user("yes"),
            reply("Done."),
        ];
        let steps = vec![
            prompt("next", 60_000),
            tool("call_1", 61_000, None),
            prompt("yes", 90_000),
            text("Done.", 91_000),
        ];
        assert_eq!(
            offsets(&messages, steps),
            vec![0.0, 1.0, 60_000.0, 61_000.0, 61_001.0, 90_000.0, 91_000.0]
        );
        assert_eq!(offsets(&messages[..3], Vec::new()), vec![0.0, 1.0, 2.0]);
    }

    #[test]
    fn a_turn_clock_outside_the_prompts_own_minute_is_another_turns() {
        let message = serde_json::json!({"role": "user", "content": [{"type": "text",
            "text": "<timestamp>Monday, Dec 21, 2026, 3:34 PM (UTC)</timestamp>\n<user_query>\nyes\n</user_query>"}]});
        let at = |rfc: &str| {
            DateTime::parse_from_rfc3339(rfc)
                .unwrap()
                .with_timezone(&Utc)
        };
        let clock = |turn: &str| {
            cursor_prompt_message_clock(&message, Some(at(turn)), &[], &mut HashSet::new()).unwrap()
        };
        assert_eq!(
            clock("2026-12-21T15:34:21.5Z"),
            at("2026-12-21T15:34:21.5Z")
        );
        assert_eq!(clock("2026-12-21T16:10:00Z"), at("2026-12-21T15:34:00Z"));
    }
}
