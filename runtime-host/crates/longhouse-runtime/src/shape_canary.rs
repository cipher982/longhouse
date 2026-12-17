//! Live canary for transcript record shapes the catalog does not classify.
//!
//! Provider updates add record types without telling anyone. The census
//! (`scripts/qa/transcript_census.py`) names each JSONL record by its shape
//! (`system/turn_duration`, `event_msg/item_completed/CommandExecution`) and
//! checks it against `schemas/transcript_shapes/`, but only over fixtures and
//! nightly pins. This module runs the same check on every byte-offset envelope
//! the host ingests, and `GET /api/agents/ingest-health` lists what it could
//! not place under `unrecognized_shapes`, so a shape that real usage writes
//! and the catalog does not know is seen within the hour.
//!
//! The shapers are the census's `claude_shape`, `codex_shape`, `pi_shape` and
//! `omp_shape`, and the verdict is its `classified` (a shape's own row, else
//! the family that holds it). `schemas/transcript-shape-vectors.json`, written
//! by the census from the repo's transcript fixtures, holds the census's answer
//! for each line; a test here asserts every one.
//!
//! Only provider, CLI version and shape name are kept, bounded, in memory: the
//! table is empty after a restart until the next record of the shape arrives.
//! Record bodies never leave this module.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{LazyLock, Mutex};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::object_store::EnvelopeRecord;

const MAX_SHAPES: usize = 200;
const MAX_SHAPE_CHARS: usize = 160;
const MAX_TRACKED_SESSIONS: usize = 2048;
const UNPARSEABLE: &str = "<unparseable>";

type Shaper = for<'a> fn(&Fields<'a>) -> (String, Option<Cow<'a, str>>);

/// The providers whose byte-offset envelopes carry one JSON object per record,
/// with their shaper and catalog.
static PROVIDERS: LazyLock<HashMap<&'static str, (Shaper, Catalog)>> = LazyLock::new(|| {
    let catalogs: [(&str, Shaper, &str); 4] = [
        (
            "claude",
            claude_shape,
            include_str!("../../../../schemas/transcript_shapes/claude.json"),
        ),
        (
            "codex",
            codex_shape,
            include_str!("../../../../schemas/transcript_shapes/codex.json"),
        ),
        (
            "pi",
            pi_shape,
            include_str!("../../../../schemas/transcript_shapes/pi.json"),
        ),
        (
            "omp",
            omp_shape,
            include_str!("../../../../schemas/transcript_shapes/omp.json"),
        ),
    ];
    catalogs
        .into_iter()
        .map(|(provider, shaper, raw)| {
            let catalog = serde_json::from_str(raw).unwrap_or_else(|err| {
                panic!("embedded schemas/transcript_shapes/{provider}.json is invalid: {err}")
            });
            (provider, (shaper, catalog))
        })
        .collect()
});

// ---------------------------------------------------------------------------
// Catalog verdict (`classified` and `catalog_row` in the census)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct Catalog {
    shapes: HashMap<String, Classification>,
    #[serde(default)]
    families: Vec<Family>,
}

#[derive(Debug, Deserialize)]
struct Classification {
    classification: Option<String>,
}

/// One entry per segment of the shape path: a literal, or the names the
/// segment may hold (`+`-joined in the shape).
#[derive(Debug, Deserialize)]
struct Family {
    classification: Option<String>,
    segments: Vec<Segment>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Segment {
    Literal(String),
    Names(HashMap<String, Classification>),
}

impl Catalog {
    /// A shape's own row decides; without one, the family that holds it.
    fn classifies(&self, shape: &str) -> bool {
        let status = match self.shapes.get(shape) {
            Some(row) => Cow::Borrowed(row.classification.as_deref().unwrap_or_default()),
            None => match self.family_classification(shape) {
                Some(joined) => Cow::Owned(joined),
                None => return false,
            },
        };
        let status = py_strip(&status);
        !status.is_empty() && status != "unclassified"
    }

    /// The distinct classifications of the first family that holds the shape and
    /// of each name it uses, joined as the census joins them.
    fn family_classification(&self, shape: &str) -> Option<String> {
        let segments: Vec<&str> = shape.split('/').collect();
        let parts = self.families.iter().find_map(|family| {
            if family.segments.len() != segments.len() {
                return None;
            }
            let mut parts = vec![family.classification.as_deref()];
            for (allowed, segment) in family.segments.iter().zip(&segments) {
                match allowed {
                    Segment::Literal(literal) if literal == segment => {}
                    Segment::Literal(_) => return None,
                    Segment::Names(names) => {
                        for name in segment.split('+') {
                            parts.push(names.get(name)?.classification.as_deref());
                        }
                    }
                }
            }
            Some(parts)
        })?;
        let mut distinct: Vec<&str> = Vec::new();
        for part in parts.into_iter().flatten() {
            if !py_strip(part).is_empty() && !distinct.contains(&part) {
                distinct.push(part);
            }
        }
        Some(distinct.join(" + "))
    }
}

// ---------------------------------------------------------------------------
// Records, read lazily
// ---------------------------------------------------------------------------

/// One member of a JSON object, left unparsed until a shaper reads it; `None`
/// only when the object lacks the member (a JSON `null` is present).
#[derive(Clone, Copy, Default)]
struct Raw<'a>(Option<&'a RawValue>);

impl<'de: 'a, 'a> Deserialize<'de> for Raw<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        <&'de RawValue>::deserialize(deserializer).map(|raw| Raw(Some(raw)))
    }
}

/// The members of a JSON object that some shaper reads. Every other member, and
/// every member no shaper reaches (a tool result's text), is skipped unbuilt:
/// a record costs a scan, not a parse.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Fields<'a> {
    #[serde(borrow)]
    r#type: Raw<'a>,
    #[serde(borrow)]
    subtype: Raw<'a>,
    #[serde(borrow)]
    version: Raw<'a>,
    #[serde(borrow)]
    attachment: Raw<'a>,
    #[serde(borrow)]
    message: Raw<'a>,
    #[serde(borrow)]
    content: Raw<'a>,
    #[serde(borrow)]
    role: Raw<'a>,
    #[serde(borrow)]
    origin: Raw<'a>,
    #[serde(borrow)]
    kind: Raw<'a>,
    #[serde(borrow, rename = "isCompactSummary")]
    is_compact_summary: Raw<'a>,
    #[serde(borrow, rename = "isMeta")]
    is_meta: Raw<'a>,
    #[serde(borrow)]
    payload: Raw<'a>,
    #[serde(borrow)]
    cli_version: Raw<'a>,
    #[serde(borrow)]
    item: Raw<'a>,
    #[serde(borrow)]
    info: Raw<'a>,
    #[serde(borrow)]
    text: Raw<'a>,
    #[serde(borrow)]
    runtime: Raw<'a>,
    #[serde(borrow, rename = "customType")]
    custom_type: Raw<'a>,
}

impl<'a> Raw<'a> {
    fn first(self) -> Option<u8> {
        self.0.map(|raw| raw.get().as_bytes()[0])
    }

    /// Python's `str()` of the member, as the census spells a discriminator;
    /// `missing` when it is absent. Integers print as Python prints them; a
    /// float, list or object never names a catalogued shape, so its JSON text
    /// only has to keep it apart from the rest.
    fn py_str(self, missing: &'a str) -> Cow<'a, str> {
        let Some(raw) = self.0 else {
            return Cow::Borrowed(missing);
        };
        match self.first() {
            Some(b'"') => self.as_str().unwrap_or(Cow::Borrowed(raw.get())),
            Some(b'n') => Cow::Borrowed("None"),
            Some(b't') => Cow::Borrowed("True"),
            Some(b'f') => Cow::Borrowed("False"),
            _ => Cow::Borrowed(raw.get()),
        }
    }

    /// The member when it is a string.
    fn as_str(self) -> Option<Cow<'a, str>> {
        let raw = self.0.filter(|_| self.first() == Some(b'"'))?.get();
        serde_json::from_str::<&str>(raw)
            .map(Cow::Borrowed)
            .or_else(|_| serde_json::from_str::<String>(raw).map(Cow::Owned))
            .ok()
    }

    /// Python's truthiness of the member.
    fn truthy(self) -> bool {
        let Some(raw) = self.0 else {
            return false;
        };
        let text = raw.get();
        match text.as_bytes()[0] {
            b'n' | b'f' => false,
            b't' => true,
            b'"' => text != "\"\"",
            b'{' | b'[' => !text[1..].trim_start().starts_with(['}', ']']),
            _ => text.parse::<f64>().is_ok_and(|number| number != 0.0),
        }
    }

    fn is_object(self) -> bool {
        self.first() == Some(b'{')
    }

    /// The member's own members when it is an object, else none (the census's
    /// `entry.get(key) or {}`, which it never reads as anything else).
    fn object(self) -> Fields<'a> {
        self.0
            .filter(|_| self.is_object())
            .and_then(|raw| serde_json::from_str(raw.get()).ok())
            .unwrap_or_default()
    }

    /// The member's items when it is a list.
    fn items(self) -> Vec<Raw<'a>> {
        self.0
            .filter(|_| self.first() == Some(b'['))
            .and_then(|raw| serde_json::from_str::<Vec<&RawValue>>(raw.get()).ok())
            .map(|items| items.into_iter().map(|item| Raw(Some(item))).collect())
            .unwrap_or_default()
    }
}

/// One record as Python's `json.loads` reads it, when it is a JSON object (a
/// derived struct would also take a JSON list, field by field).
fn record_fields(data: &[u8]) -> Option<Fields<'_>> {
    let text = std::str::from_utf8(data).ok()?;
    let object = text
        .trim_start_matches([' ', '\t', '\n', '\r'])
        .starts_with('{');
    object.then(|| serde_json::from_str(text).ok()).flatten()
}

/// The shape and CLI version of one record.
fn record_shape<'a>(shaper: Shaper, data: &'a [u8]) -> (String, Option<Cow<'a, str>>) {
    match record_fields(data) {
        Some(fields) => shaper(&fields),
        None => (UNPARSEABLE.to_string(), None),
    }
}

// ---------------------------------------------------------------------------
// Shapers (`claude_shape`, `codex_shape`, `pi_shape`, `omp_shape` in the census)
// ---------------------------------------------------------------------------

/// Python's `str.strip()`: Unicode whitespace and the four ASCII separators.
fn py_strip(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
}

/// The census's block set of a message: each object block's `type`, or
/// `string` for text content.
fn block_types(content: Raw<'_>) -> BTreeSet<Cow<'_, str>> {
    if content.first() == Some(b'"') {
        return BTreeSet::from([Cow::Borrowed("string")]);
    }
    content
        .items()
        .into_iter()
        .filter(|block| block.is_object())
        .map(|block| block.object().r#type.py_str("?"))
        .collect()
}

fn with_blocks(prefix: &str, blocks: &BTreeSet<Cow<'_, str>>) -> String {
    if blocks.is_empty() {
        return format!("{prefix}/?");
    }
    let names: Vec<&str> = blocks.iter().map(|name| name.as_ref()).collect();
    format!("{prefix}/{}", names.join("+"))
}

fn claude_shape<'a>(entry: &Fields<'a>) -> (String, Option<Cow<'a, str>>) {
    let kind = entry.r#type.py_str("?");
    let shape = match kind.as_ref() {
        "system" => format!("system/{}", entry.subtype.py_str("?")),
        "attachment" => format!(
            "attachment/{}",
            entry.attachment.object().r#type.py_str("?")
        ),
        "assistant" | "user" => {
            let mut blocks = block_types(entry.message.object().content);
            if kind == "user" {
                if entry.is_compact_summary.truthy() {
                    blocks.insert(Cow::Borrowed("compact_summary"));
                }
                if entry.is_meta.truthy() {
                    blocks.insert(Cow::Borrowed("meta"));
                }
                if let Some(origin_kind) = entry.origin.object().kind.as_str() {
                    blocks.insert(Cow::Owned(format!(
                        "origin_{}",
                        origin_kind.replace('-', "_")
                    )));
                }
            }
            with_blocks(&kind, &blocks)
        }
        _ => kind.into_owned(),
    };
    (shape, entry.version.as_str())
}

fn full_envelope(text: &str, opening: &str, closing: &str) -> bool {
    let value = py_strip(text);
    value.len() > opening.len() + closing.len()
        && value.starts_with(opening)
        && value.ends_with(closing)
        && !py_strip(&value[opening.len()..value.len() - closing.len()]).is_empty()
}

/// Text Codex injects as a user message (`codex_provider_system_text`).
fn codex_provider_system_text(text: &str) -> bool {
    let value = py_strip(text);
    if let Some(suffix) = value.strip_prefix("<codex_internal_context") {
        if suffix.starts_with([' ', '\t', '\r', '\n', '>']) {
            if let Some(end) = value.find('>') {
                if full_envelope(value, &value[..=end], "</codex_internal_context>") {
                    return true;
                }
            }
        }
    }
    if value.starts_with("# AGENTS.md instructions")
        && value.contains("<INSTRUCTIONS>")
        && value.ends_with("</INSTRUCTIONS>")
    {
        return true;
    }
    [
        ("<environment_context>", "</environment_context>"),
        ("<permissions instructions>", "</permissions instructions>"),
        ("<collaboration_mode>", "</collaboration_mode>"),
        ("<turn_aborted>", "</turn_aborted>"),
    ]
    .iter()
    .any(|(opening, closing)| full_envelope(value, opening, closing))
}

fn codex_shape<'a>(entry: &Fields<'a>) -> (String, Option<Cow<'a, str>>) {
    let kind = entry.r#type.py_str("?");
    // `entry.get("payload") or {}`: a missing or empty payload is an empty
    // object, and any other non-object names the line by its type alone.
    if entry.payload.truthy() && !entry.payload.is_object() {
        return (kind.into_owned(), None);
    }
    let payload = entry.payload.object();
    let version = if kind == "session_meta" {
        payload.cli_version.as_str()
    } else {
        None
    };
    let shape = match kind.as_ref() {
        "event_msg" => match payload.r#type.py_str("?").as_ref() {
            "item_completed" => format!(
                "event_msg/item_completed/{}",
                payload.item.object().r#type.py_str("?")
            ),
            "token_count" if !payload.info.truthy() => {
                "event_msg/token_count/rate_limits_only".to_string()
            }
            ptype => format!("event_msg/{ptype}"),
        },
        "response_item" => {
            let mut shape = format!("response_item/{}", payload.r#type.py_str("?"));
            if payload.role.truthy() {
                shape.push('/');
                shape.push_str(&payload.role.py_str(""));
            }
            let injected = payload.role.as_str().as_deref() == Some("user")
                && payload.r#type.as_str().as_deref() == Some("message")
                && payload.content.items().into_iter().any(|item| {
                    let item = item.object();
                    item.r#type.as_str().as_deref() == Some("input_text")
                        && item
                            .text
                            .as_str()
                            .is_some_and(|text| codex_provider_system_text(&text))
                });
            if injected {
                shape.push_str("/provider_system");
            }
            shape
        }
        _ => kind.into_owned(),
    };
    (shape, version)
}

fn pi_shape<'a>(entry: &Fields<'a>) -> (String, Option<Cow<'a, str>>) {
    let version = entry.version.as_str();
    if entry.r#type.as_str().as_deref() != Some("message") {
        return (entry.r#type.py_str("?").into_owned(), version);
    }
    let message = entry.message.object();
    let role = if message.role.truthy() {
        message.role.py_str("?")
    } else {
        Cow::Borrowed("?")
    };
    let shape = with_blocks(&format!("message/{role}"), &block_types(message.content));
    (shape, version)
}

/// Pi's session format with more line types: extension records are named by
/// their `customType`, and OMP's version is its `runtime.version`.
fn omp_shape<'a>(entry: &Fields<'a>) -> (String, Option<Cow<'a, str>>) {
    let (mut shape, mut version) = pi_shape(entry);
    if version.is_none() {
        version = entry.runtime.object().version.as_str();
    }
    let kind = entry.r#type.as_str();
    if let (Some(kind @ ("custom" | "custom_message")), Some(custom_type)) =
        (kind.as_deref(), entry.custom_type.as_str())
    {
        let custom_type = py_strip(&custom_type);
        if !custom_type.is_empty() {
            shape = format!("{kind}/{}", custom_type.replace('/', "_"));
        }
    }
    (shape, version)
}

/// What one envelope adds to the canary: the last CLI version its records
/// state, and how many records of each unclassified shape it carries.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Observation {
    version: Option<String>,
    unclassified: BTreeMap<String, u64>,
}

/// Classify one envelope's records from its (not yet validated) wire header.
/// `None` unless it is a byte-offset range of a provider the catalog covers.
pub fn observe_envelope(header: &Value, records: &[EnvelopeRecord]) -> Option<Observation> {
    if header.get("range_kind").and_then(Value::as_str) != Some("byte_offset") {
        return None;
    }
    let (shaper, catalog) = PROVIDERS.get(header.get("provider")?.as_str()?)?;
    let mut observation = Observation::default();
    for record in records {
        let (shape, version) = record_shape(*shaper, &record.data);
        if let Some(version) = version.filter(|version| !version.is_empty()) {
            if observation.version.as_deref() != Some(&*version) {
                observation.version = Some(version.into_owned());
            }
        }
        if let Some(lines) = observation.unclassified.get_mut(&shape) {
            *lines += 1;
        } else if !catalog.classifies(&shape) {
            observation.unclassified.insert(shape, 1);
        }
    }
    Some(observation)
}

// ---------------------------------------------------------------------------
// The per-tenant table served by ingest-health
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Seen {
    count: u64,
    first_seen_at: DateTime<Utc>,
    last_seen_at: DateTime<Utc>,
}

#[derive(Debug, Default)]
struct Table {
    /// (provider, CLI version, shape) of unclassified records.
    rows: BTreeMap<(String, String, String), Seen>,
    /// The last CLI version each session stated, and when (a recency stamp):
    /// Codex states it once, in the first line of a rollout.
    versions: HashMap<Uuid, (String, u64)>,
    stamp: u64,
}

impl Table {
    fn remember_version(&mut self, session_id: Uuid, version: &str) {
        self.stamp += 1;
        if let Some(known) = self.versions.get_mut(&session_id) {
            if known.0 != version {
                known.0 = version.to_string();
            }
            known.1 = self.stamp;
            return;
        }
        if self.versions.len() >= MAX_TRACKED_SESSIONS {
            let oldest = self
                .versions
                .iter()
                .min_by_key(|(_, (_, stamp))| *stamp)
                .map(|(session, _)| *session);
            if let Some(oldest) = oldest {
                self.versions.remove(&oldest);
            }
        }
        self.versions
            .insert(session_id, (version.to_string(), self.stamp));
    }
}

/// Unclassified record counts per (provider, CLI version, shape), with first and
/// last seen. Names only, never content.
#[derive(Debug, Default)]
pub struct ShapeCanary {
    table: Mutex<Table>,
}

impl ShapeCanary {
    pub fn record(&self, provider: &str, session_id: Uuid, observation: Observation) {
        if observation.version.is_none() && observation.unclassified.is_empty() {
            return;
        }
        let now = Utc::now();
        let mut table = self.table.lock().unwrap_or_else(|err| err.into_inner());
        let version = match observation.version {
            Some(version) => {
                table.remember_version(session_id, &version);
                version
            }
            None => table
                .versions
                .get(&session_id)
                .map_or_else(|| "unknown".to_string(), |(version, _)| version.clone()),
        };
        for (shape, lines) in observation.unclassified {
            let shape: String = shape.chars().take(MAX_SHAPE_CHARS).collect();
            let key = (provider.to_string(), version.clone(), shape);
            let full = table.rows.len() >= MAX_SHAPES;
            match table.rows.get_mut(&key) {
                Some(seen) => {
                    seen.count += lines;
                    seen.last_seen_at = now;
                }
                None if !full => {
                    table.rows.insert(
                        key,
                        Seen {
                            count: lines,
                            first_seen_at: now,
                            last_seen_at: now,
                        },
                    );
                }
                None => {}
            }
        }
    }

    /// `unrecognized_shapes` of `GET /api/agents/ingest-health`.
    pub fn snapshot(&self) -> Value {
        let table = self.table.lock().unwrap_or_else(|err| err.into_inner());
        let at = |when: &DateTime<Utc>| when.to_rfc3339_opts(SecondsFormat::Micros, true);
        Value::Array(
            table
                .rows
                .iter()
                .map(|((provider, version, shape), seen)| {
                    json!({
                        "provider": provider,
                        "cli_version": version,
                        "shape": shape,
                        "count": seen.count,
                        "first_seen_at": at(&seen.first_seen_at),
                        "last_seen_at": at(&seen.last_seen_at),
                    })
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixture file cut into byte-offset records, one per line.
    fn records(fixture: &str) -> Vec<EnvelopeRecord> {
        let mut position = 0;
        fixture
            .split_inclusive('\n')
            .enumerate()
            .map(|(ordinal, line)| {
                let record = EnvelopeRecord {
                    ordinal: ordinal as u64,
                    source_position: position,
                    data: line.as_bytes().to_vec(),
                };
                position += record.data.len() as u64;
                record
            })
            .collect()
    }

    fn header(provider: &str) -> Value {
        json!({"provider": provider, "range_kind": "byte_offset"})
    }

    #[test]
    fn every_embedded_catalog_parses() {
        let mut providers: Vec<&str> = PROVIDERS.keys().copied().collect();
        providers.sort_unstable();
        assert_eq!(providers, ["claude", "codex", "omp", "pi"]);
    }

    /// The census's answer for each fixture line (`transcript_census.py vectors`).
    #[test]
    fn shapes_and_verdicts_match_the_census_vectors() {
        let vectors: Value = serde_json::from_str(include_str!(
            "../../../../schemas/transcript-shape-vectors.json"
        ))
        .unwrap();
        let rows = vectors["rows"].as_array().unwrap();
        let covered: BTreeSet<(&str, bool)> = rows
            .iter()
            .map(|row| {
                let provider = row["provider"].as_str().unwrap();
                (provider, row["classified"].as_bool().unwrap())
            })
            .collect();
        for provider in ["claude", "codex", "omp", "pi"] {
            assert!(
                covered.contains(&(provider, true)),
                "{provider} has vectors"
            );
        }
        assert!(covered.contains(&("codex", false)) && covered.contains(&("claude", false)));
        let mut mismatches = Vec::new();
        for row in rows {
            let provider = row["provider"].as_str().unwrap();
            let line = row["line"].as_str().unwrap();
            let (shaper, catalog) = &PROVIDERS[provider];
            let (shape, version) = record_shape(*shaper, line.as_bytes());
            let got = json!({
                "shape": shape,
                "version": version,
                "classified": catalog.classifies(&shape),
            });
            let want = json!({
                "shape": row["shape"],
                "version": row["version"],
                "classified": row["classified"],
            });
            if got != want {
                mismatches.push(format!(
                    "{provider} {line}\n  census {want}\n  rust   {got}"
                ));
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }

    /// The fixtures reach families little, so the matcher is held to the census
    /// on a catalog of its own (`classified()` gives these same verdicts).
    #[test]
    fn a_family_classifies_a_shape_only_when_it_lists_every_name() {
        let catalog: Catalog = serde_json::from_value(json!({
            "shapes": {
                "assistant/text": {"classification": "transcript"},
                "assistant/thinking": {"classification": "unclassified"},
            },
            "families": [{"segments": ["assistant", {
                "text": {"classification": "transcript"},
                "thinking": {"classification": "signal:step.thinking"},
                "tool_use": {},
            }]}],
        }))
        .unwrap();
        for (shape, classified) in [
            ("assistant/text", true),
            ("assistant/thinking", false),
            ("assistant/text+thinking", true),
            ("assistant/tool_use", false),
            ("assistant/text+tool_use", true),
            ("assistant/image+text", false),
            ("user/text", false),
            ("assistant/text/extra", false),
        ] {
            assert_eq!(catalog.classifies(shape), classified, "{shape}");
        }
    }

    #[test]
    fn an_envelope_reports_only_unclassified_shapes_under_its_last_version() {
        let codex = observe_envelope(
            &header("codex"),
            &records(include_str!(
                "../../../../engine/tests/fixtures/adversarial/codex/unknown_payload_type.jsonl"
            )),
        )
        .unwrap();
        assert_eq!(codex.version.as_deref(), Some("0.53.0"));
        assert_eq!(
            codex.unclassified,
            BTreeMap::from([("response_item/unknown_future_type/system".to_string(), 1)])
        );

        let claude = observe_envelope(
            &header("claude"),
            &records(include_str!(
                "../../../../engine/tests/fixtures/adversarial/claude/malformed_middle.jsonl"
            )),
        )
        .unwrap();
        assert_eq!(claude.version.as_deref(), Some("2.0.76"));
        assert_eq!(
            claude.unclassified,
            BTreeMap::from([("<unparseable>".to_string(), 1)])
        );

        assert!(observe_envelope(&header("cursor"), &[]).is_none());
        let ordinal = json!({"provider": "codex", "range_kind": "record_ordinal"});
        assert!(observe_envelope(&ordinal, &[]).is_none());
    }

    #[test]
    fn records_read_as_python_json_reads_them() {
        // JavaScript writes a lone surrogate escape when it cuts a string inside an
        // emoji; serde_json refuses one in a string it builds, and the shapers
        // never build content.
        let line = br#"{"type":"user","message":{"role":"user","content":"cut \ud83d here"},"version":"2.1.300"}"#;
        assert!(serde_json::from_slice::<Value>(line).is_err());
        assert_eq!(
            record_shape(claude_shape, line),
            ("user/string".to_string(), Some(Cow::Borrowed("2.1.300")))
        );
        for not_an_object in [&b"[\"user\"]\n"[..], b"\"user\"", b"\n", b"{\"type\":"] {
            assert_eq!(record_shape(claude_shape, not_an_object).0, UNPARSEABLE);
        }
    }

    #[test]
    fn the_table_carries_a_sessions_version_and_stays_bounded() {
        let canary = ShapeCanary::default();
        let session = Uuid::new_v4();
        let observation = |version: Option<&str>, shape: &str| Observation {
            version: version.map(str::to_string),
            unclassified: BTreeMap::from([(shape.to_string(), 2)]),
        };
        canary.record("codex", session, observation(Some("0.53.0"), "zz/new"));
        canary.record("codex", session, observation(None, "zz/new"));
        canary.record("codex", Uuid::new_v4(), observation(None, &"y".repeat(400)));
        let rows = canary.snapshot();
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["cli_version"], "0.53.0");
        assert_eq!(rows[0]["shape"], "zz/new");
        assert_eq!(rows[0]["count"], 4);
        assert_eq!(rows[1]["cli_version"], "unknown");
        assert_eq!(
            rows[1]["shape"].as_str().unwrap().chars().count(),
            MAX_SHAPE_CHARS
        );
        assert!(rows[0]["first_seen_at"].as_str().unwrap().ends_with('Z'));

        for index in 0..MAX_SHAPES {
            canary.record("claude", session, observation(None, &format!("s{index}")));
        }
        assert_eq!(canary.snapshot().as_array().unwrap().len(), MAX_SHAPES);
    }
}
