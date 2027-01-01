//! Launch labels: what a launcher says about a provider session it started.
//!
//! A launcher such as Hatch starts a provider CLI as a child of another agent.
//! The provider writes its transcript to its normal store, the Machine Agent
//! imports it like any other session, and nothing in the transcript says who
//! started it. The launcher knows, so it writes one small JSON file per run,
//! keyed by the provider's own session id:
//!
//! `<LONGHOUSE_HOME>/provider-session-metadata/<provider>/<provider_session_id>.json`
//!
//! Every source's envelope passes through `persist_prepared`, which calls
//! [`attach`]: one place reads the label, whatever the provider or store. The
//! label rides in the envelope's capture witness under [`WITNESS_KEY`], so a
//! host rebuild applies the same answer through [`apply_from_witness`] without
//! the file. Unknown origin kinds, a file that names a different session, or
//! an oversized file are ignored: a label can hide a session, so only an
//! exact, well-formed one counts.
//!
//! Why a label and not a guess: a native transcript in a monitored provider
//! root is a human session by default, and Longhouse never classifies a session
//! as automation from its prompt text, path, timing or process ancestry. The
//! initiator is the only party that knows, so it declares it. Hatch writes the
//! file on the first stream line that names the provider session and again at
//! exit; a label that lands after the first batch is applied by the next batch.
//! Hatch suppresses its transcript for Codex and Pi/OMP and keeps it for
//! Claude, Antigravity and Cursor, so the label matters for the latter.
//! The server then hides the session and binds it under the calling session as
//! a worker (`subagent_parent_session_id`, `is_subagent`), for every provider.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::pipeline::source::CAPTURE_WITNESS_FACT_KIND;
use crate::storage_v2_wire::{StorageV2Envelope, StorageV2SessionFacts};

/// The capture witness key that carries the label, for every provider.
pub const WITNESS_KEY: &str = "launch_label";

const MAX_LABEL_BYTES: u64 = 16 * 1024;
const LABEL_ORIGIN_KINDS: &[&str] = &["hatch_automation", "test_or_canary"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchLabel {
    pub provider: String,
    pub provider_session_id: String,
    pub origin_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_surface: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hatch_run_id: Option<String>,
    /// The calling Longhouse session, when the launcher ran inside one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_longhouse_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_thread_id: Option<String>,
    /// The calling session as its own provider names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_provider_session_id: Option<String>,
}

pub fn label_root(longhouse_home: &Path) -> PathBuf {
    longhouse_home.join("provider-session-metadata")
}

/// The label for one provider session under the configured Longhouse home.
pub fn read_label(provider: &str, provider_session_id: &str) -> Option<LaunchLabel> {
    let home = crate::config::get_longhouse_home().ok()?;
    read_label_from(&label_root(&home), provider, provider_session_id)
}

pub fn read_label_from(
    root: &Path,
    provider: &str,
    provider_session_id: &str,
) -> Option<LaunchLabel> {
    let provider = provider.trim().to_ascii_lowercase();
    let provider_session_id = provider_session_id.trim();
    if !is_safe_component(&provider) || !is_safe_component(provider_session_id) {
        return None;
    }
    let path = root
        .join(&provider)
        .join(format!("{provider_session_id}.json"));
    let metadata = std::fs::metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_LABEL_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    validated(
        serde_json::from_str(&text).ok()?,
        &provider,
        provider_session_id,
    )
}

/// The label, normalized, if it names exactly this provider session with an
/// origin a label may set.
fn validated(
    mut label: LaunchLabel,
    provider: &str,
    provider_session_id: &str,
) -> Option<LaunchLabel> {
    label.origin_kind = label
        .origin_kind
        .trim()
        .replace('-', "_")
        .to_ascii_lowercase();
    let matches = label.provider.trim().eq_ignore_ascii_case(provider.trim())
        && label.provider_session_id.trim() == provider_session_id.trim()
        && LABEL_ORIGIN_KINDS.contains(&label.origin_kind.as_str());
    matches.then_some(label)
}

/// The provider session an envelope's label is keyed by.
fn envelope_key(envelope: &StorageV2Envelope) -> &str {
    envelope
        .session
        .provider_session_id
        .as_deref()
        .unwrap_or(&envelope.session_id)
}

/// Read the label for this envelope's provider session, record it in the
/// capture witness and apply it to the session facts. Called once, for every
/// source, from `persist_prepared`.
pub fn attach(envelope: &mut StorageV2Envelope) {
    let Some(label) = read_label(&envelope.provider, envelope_key(envelope)) else {
        return;
    };
    if let Some(witness) = envelope
        .facts
        .iter_mut()
        .find(|fact| fact.kind == CAPTURE_WITNESS_FACT_KIND)
    {
        if let (Some(payload), Ok(value)) = (
            witness.payload.as_object_mut(),
            serde_json::to_value(&label),
        ) {
            payload.insert(WITNESS_KEY.to_string(), value);
        }
    }
    apply(&mut envelope.session, &label);
}

/// Apply the label a shipped envelope's witness carries to session facts the
/// host rebuilt, exactly as [`attach`] applied it on the laptop.
#[allow(dead_code)] // `longhouse-normalizer` uses it.
pub fn apply_from_witness(envelope: &StorageV2Envelope, session: &mut StorageV2SessionFacts) {
    let label = envelope
        .facts
        .iter()
        .find(|fact| fact.kind == CAPTURE_WITNESS_FACT_KIND)
        .and_then(|fact| fact.payload.get(WITNESS_KEY))
        .and_then(|value| serde_json::from_value::<LaunchLabel>(value.clone()).ok())
        .and_then(|label| {
            // The host's envelopes carry only the Longhouse session id; the
            // rebuild recovers the provider's own id from the raw bytes.
            let key = session
                .provider_session_id
                .as_deref()
                .unwrap_or_else(|| envelope_key(envelope));
            validated(label, &envelope.provider, key)
        });
    if let Some(label) = label {
        apply(session, &label);
    }
}

/// A session a person launched through Longhouse is never relabelled; any
/// other session takes the launcher's origin, actor, surface and caller.
fn apply(facts: &mut StorageV2SessionFacts, label: &LaunchLabel) {
    if matches!(
        facts.launch_actor.as_deref(),
        Some("user" | "human_ui" | "human_shell")
    ) {
        return;
    }
    let hatch = label.origin_kind == "hatch_automation";
    facts.origin_kind = Some(label.origin_kind.clone());
    facts.launch_actor = Some(
        label
            .launch_actor
            .clone()
            .unwrap_or_else(|| "automation".to_string()),
    );
    facts.launch_surface = label
        .launch_surface
        .clone()
        .or_else(|| hatch.then(|| "hatch".to_string()));
    facts.hidden_from_default_timeline = true;
    facts.parent_longhouse_session_id = label.parent_longhouse_session_id.clone();
}

fn is_safe_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value != "."
        && value != ".."
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, provider: &str, id: &str, body: &str) {
        let dir = root.join(provider);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{id}.json")), body).unwrap();
    }

    #[test]
    fn reads_an_exact_label() {
        let temp = tempfile::tempdir().unwrap();
        write(
            temp.path(),
            "antigravity",
            "11111111-2222-4333-8444-555555555555",
            r#"{"provider":"antigravity","provider_session_id":"11111111-2222-4333-8444-555555555555",
                "origin_kind":"hatch_automation","hatch_run_id":"hatch_1",
                "parent_longhouse_session_id":"99999999-8888-4777-8666-555555555555"}"#,
        );
        let label = read_label_from(
            temp.path(),
            "Antigravity",
            "11111111-2222-4333-8444-555555555555",
        )
        .expect("label");
        assert_eq!(label.origin_kind, "hatch_automation");
        assert_eq!(label.hatch_run_id.as_deref(), Some("hatch_1"));
    }

    #[test]
    fn ignores_a_label_for_another_session_or_kind() {
        let temp = tempfile::tempdir().unwrap();
        write(
            temp.path(),
            "claude",
            "a",
            r#"{"provider":"claude","provider_session_id":"b","origin_kind":"hatch_automation"}"#,
        );
        write(
            temp.path(),
            "claude",
            "c",
            r#"{"provider":"claude","provider_session_id":"c","origin_kind":"console"}"#,
        );
        write(
            temp.path(),
            "claude",
            "d",
            r#"{"provider":"codex","provider_session_id":"d","origin_kind":"hatch_automation"}"#,
        );
        assert!(read_label_from(temp.path(), "claude", "a").is_none());
        assert!(read_label_from(temp.path(), "claude", "c").is_none());
        assert!(read_label_from(temp.path(), "claude", "d").is_none());
        assert!(read_label_from(temp.path(), "claude", "../claude/c").is_none());
        assert!(read_label_from(temp.path(), "claude", "missing").is_none());
    }

    #[test]
    fn ignores_an_oversized_label() {
        let temp = tempfile::tempdir().unwrap();
        let padding = "x".repeat(MAX_LABEL_BYTES as usize);
        write(
            temp.path(),
            "claude",
            "e",
            &format!(
                r#"{{"provider":"claude","provider_session_id":"e","origin_kind":"hatch_automation","pad":"{padding}"}}"#
            ),
        );
        assert!(read_label_from(temp.path(), "claude", "e").is_none());
    }

    #[test]
    fn applies_hatch_defaults_and_never_relabels_a_human_launch() {
        let label = LaunchLabel {
            provider: "antigravity".into(),
            provider_session_id: "x".into(),
            origin_kind: "hatch_automation".into(),
            launch_actor: None,
            launch_surface: None,
            hatch_run_id: Some("hatch_1".into()),
            parent_longhouse_session_id: Some("p".into()),
            parent_thread_id: None,
            parent_provider_session_id: None,
        };
        let facts = |actor: Option<&str>| -> StorageV2SessionFacts {
            serde_json::from_value(serde_json::json!({
                "environment": "local",
                "started_at": "2026-12-04T00:00:00Z",
                "last_activity_at": "2026-12-04T00:00:00Z",
                "hidden_from_default_timeline": false,
                "is_subagent": false,
                "launch_actor": actor,
            }))
            .unwrap()
        };
        let mut shadow = facts(None);
        apply(&mut shadow, &label);
        assert_eq!(shadow.origin_kind.as_deref(), Some("hatch_automation"));
        assert_eq!(shadow.launch_actor.as_deref(), Some("automation"));
        assert_eq!(shadow.launch_surface.as_deref(), Some("hatch"));
        assert!(shadow.hidden_from_default_timeline);
        assert_eq!(shadow.parent_longhouse_session_id.as_deref(), Some("p"));

        let mut console = facts(Some("human_ui"));
        apply(&mut console, &label);
        assert!(console.origin_kind.is_none());
        assert!(!console.hidden_from_default_timeline);
    }
}
