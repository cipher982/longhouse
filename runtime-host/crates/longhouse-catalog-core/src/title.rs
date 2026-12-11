//! Pure session-title candidate filtering rules.

use crate::RESUME_SEED_TOKEN;
use serde_json::{json, Value};

pub fn is_resume_seed_marker(text: Option<&str>) -> bool {
    match text {
        Some(t) if !t.is_empty() => t.contains(RESUME_SEED_TOKEN),
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub struct TitleCandidateRow {
    pub session_id: String,
    pub title_source_text: Option<String>,
    pub first_user_message_preview: Option<String>,
    pub provider: String,
    pub project: Option<String>,
    pub git_branch: Option<String>,
    pub machine_id: Option<String>,
    pub title_attempt_count: i64,
}

/// Post-LIMIT filter and projection matching `StorageMixin.list_storage_title_candidates`.
pub fn project_title_candidates(rows: Vec<TitleCandidateRow>) -> Vec<Value> {
    rows.into_iter()
        .filter(|row| {
            let preview = row.first_user_message_preview.as_deref().unwrap_or("");
            !preview.trim().is_empty() && !is_resume_seed_marker(Some(preview))
        })
        .map(|row| {
            let first_user_message = match row.title_source_text {
                Some(ref s) if !s.is_empty() => Value::String(s.clone()),
                _ => match row.first_user_message_preview {
                    Some(ref p) => Value::String(p.clone()),
                    None => Value::Null,
                },
            };
            json!({
                "session_id": row.session_id,
                "first_user_message": first_user_message,
                "provider": row.provider,
                "project": row.project,
                "git_branch": row.git_branch,
                "machine_id": row.machine_id,
                "attempt_count": row.title_attempt_count,
                "canonical_title_eligible": true,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_resume_seed_and_blank_previews() {
        let rows = vec![
            TitleCandidateRow {
                session_id: "s1".into(),
                title_source_text: None,
                first_user_message_preview: Some("   ".into()),
                provider: "claude".into(),
                project: None,
                git_branch: None,
                machine_id: None,
                title_attempt_count: 0,
            },
            TitleCandidateRow {
                session_id: "s2".into(),
                title_source_text: Some("full prompt".into()),
                first_user_message_preview: Some("hello".into()),
                provider: "claude".into(),
                project: Some("zerg".into()),
                git_branch: Some("main".into()),
                machine_id: Some("cinder".into()),
                title_attempt_count: 1,
            },
        ];
        let out = project_title_candidates(rows);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["session_id"], "s2");
        assert_eq!(out[0]["first_user_message"], "full prompt");
    }
}
