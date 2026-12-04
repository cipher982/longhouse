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
//! The parse reads it through the witness, so the label ships beside the raw
//! bytes and a host rebuild applies the same answer. Unknown origin kinds, a
//! file that names a different session, or an oversized file are ignored: a
//! label can hide a session, so only an exact, well-formed one counts.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::pipeline::parser::SessionMetadata;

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
    let mut label: LaunchLabel = serde_json::from_str(&text).ok()?;
    label.origin_kind = label
        .origin_kind
        .trim()
        .replace('-', "_")
        .to_ascii_lowercase();
    let matches = label.provider.trim().eq_ignore_ascii_case(&provider)
        && label.provider_session_id.trim() == provider_session_id
        && LABEL_ORIGIN_KINDS.contains(&label.origin_kind.as_str());
    matches.then_some(label)
}

/// Apply a label to parsed metadata. Origin evidence the transcript already
/// carries wins; a label only fills what is missing.
pub fn apply_label(metadata: &mut SessionMetadata, label: &LaunchLabel) {
    if metadata.origin_kind.is_some() {
        return;
    }
    metadata.origin_kind = Some(label.origin_kind.clone());
    let hatch = label.origin_kind == "hatch_automation";
    metadata.launch_actor = label
        .launch_actor
        .clone()
        .or_else(|| Some("automation".to_string()));
    metadata.launch_surface = label
        .launch_surface
        .clone()
        .or_else(|| hatch.then(|| "hatch".to_string()));
    metadata.hatch_run_id = label.hatch_run_id.clone();
    metadata.parent_longhouse_session_id = label.parent_longhouse_session_id.clone();
    metadata.parent_thread_id = label.parent_thread_id.clone();
}

/// Apply a label to the session facts a non-file source builds itself (the
/// Cursor store). Such a source has no transcript origin to defer to, so the
/// label decides the origin, launch actor, surface and calling session.
pub fn apply_label_to_facts(
    facts: &mut crate::shipping::storage_v2::StorageV2SessionFacts,
    label: &LaunchLabel,
) {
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
    fn applies_hatch_defaults_and_keeps_existing_origin() {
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
        let mut metadata = SessionMetadata::default();
        apply_label(&mut metadata, &label);
        assert_eq!(metadata.origin_kind.as_deref(), Some("hatch_automation"));
        assert_eq!(metadata.launch_actor.as_deref(), Some("automation"));
        assert_eq!(metadata.launch_surface.as_deref(), Some("hatch"));
        assert_eq!(metadata.parent_longhouse_session_id.as_deref(), Some("p"));

        let mut console = SessionMetadata {
            origin_kind: Some("console".into()),
            ..SessionMetadata::default()
        };
        apply_label(&mut console, &label);
        assert_eq!(console.origin_kind.as_deref(), Some("console"));
        assert!(console.launch_surface.is_none());
    }
}
