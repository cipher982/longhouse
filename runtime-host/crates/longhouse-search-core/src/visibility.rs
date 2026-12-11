//! Single source of truth for event & session visibility across lexical (SQL) and semantic (dense) lanes.

pub const NON_CONTENT_INTERACTION_KINDS: &[&str] =
    &["provider_notification", "compaction_boundary"];

pub const NON_USER_INTERACTION_KINDS: &[&str] = &[
    "local_control",
    "local_control_output",
    "conversation_boundary",
    "compaction_boundary",
    "provider_system",
    "provider_reasoning",
    "provider_notification",
];

/// Whether an event should be indexed into `events_fts` and considered searchable.
pub fn is_fts_indexable_event(
    role: &str,
    interaction_kind: Option<&str>,
    title_eligible: bool,
) -> bool {
    if let Some(kind) = interaction_kind {
        if NON_CONTENT_INTERACTION_KINDS.contains(&kind) {
            return false;
        }
        if matches!(kind, "provider_system" | "provider_reasoning")
            && matches!(role, "user" | "system")
        {
            return false;
        }
    }
    if role == "user" {
        if !title_eligible {
            return false;
        }
        if let Some(kind) = interaction_kind {
            if NON_USER_INTERACTION_KINDS.contains(&kind) {
                return false;
            }
        }
    }
    true
}

/// Session scope filter evaluated identically by dense in-memory search and SQL queries.
#[derive(Debug, Clone, Default)]
pub struct SessionScopeFilter<'a> {
    pub owner_id: &'a str,
    pub device_id: Option<&'a str>,
    pub project: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub environment: Option<&'a str>,
    pub exclude_environments: Option<&'a [String]>,
    pub since_iso: Option<&'a str>,
    pub include_origin_hidden: bool,
    pub include_test: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct SessionScopeFacts<'a> {
    pub owner_id: &'a str,
    pub device_id: Option<&'a str>,
    pub project: Option<&'a str>,
    pub provider: &'a str,
    pub environment: &'a str,
    pub started_at: &'a str,
    pub hidden_from_default_timeline: bool,
    pub test_scope_visible: bool,
    pub user_hidden_from_timeline: bool,
    pub tombstoned: bool,
}

/// Pure session visibility check matching SQLite's `sessions` WHERE predicate.
pub fn session_matches_scope(
    facts: &SessionScopeFacts<'_>,
    filter: &SessionScopeFilter<'_>,
) -> bool {
    if facts.owner_id != filter.owner_id {
        return false;
    }
    if facts.user_hidden_from_timeline || facts.tombstoned {
        return false;
    }
    if !filter.include_origin_hidden
        && facts.hidden_from_default_timeline
        && !(filter.include_test && facts.test_scope_visible)
    {
        return false;
    }
    if let Some(req_device) = filter.device_id {
        if facts.device_id != Some(req_device) {
            return false;
        }
    }
    if let Some(req_proj) = filter.project {
        if facts.project != Some(req_proj) {
            return false;
        }
    }
    if let Some(req_prov) = filter.provider {
        if facts.provider != req_prov {
            return false;
        }
    }
    if let Some(req_env) = filter.environment {
        if facts.environment != req_env {
            return false;
        }
    }
    if let Some(excluded) = filter.exclude_environments {
        if excluded.iter().any(|e| e == facts.environment) {
            return false;
        }
    }
    if let Some(since) = filter.since_iso {
        if facts.started_at < since {
            return false;
        }
    }
    true
}

/// SQL snippet for eligible user events (alias `e`).
pub const ELIGIBLE_USER_EVENT_SQL: &str = "e.title_eligible = 1 AND (e.interaction_kind IS NULL OR e.interaction_kind NOT IN ('local_control', 'local_control_output', 'conversation_boundary', 'compaction_boundary', 'provider_system', 'provider_reasoning', 'provider_notification'))";

/// SQL snippet for searchable events (alias `e`), derived from the same rules as `is_fts_indexable_event`.
pub const SEARCHABLE_INTERACTION_SQL: &str = "(e.interaction_kind IS NULL OR e.interaction_kind NOT IN ('provider_notification', 'compaction_boundary')) AND (e.interaction_kind IS NULL OR e.interaction_kind NOT IN ('provider_system', 'provider_reasoning') OR e.role NOT IN ('user', 'system')) AND (e.role != 'user' OR (e.title_eligible = 1 AND (e.interaction_kind IS NULL OR e.interaction_kind NOT IN ('local_control', 'local_control_output', 'conversation_boundary', 'compaction_boundary', 'provider_system', 'provider_reasoning', 'provider_notification'))))";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_indexable_matches_python_rules() {
        assert!(is_fts_indexable_event("assistant", None, false));
        assert!(is_fts_indexable_event("user", None, true));
        assert!(!is_fts_indexable_event("user", None, false));
        assert!(!is_fts_indexable_event("user", Some("local_control"), true));
        assert!(!is_fts_indexable_event(
            "assistant",
            Some("compaction_boundary"),
            true
        ));
        assert!(!is_fts_indexable_event(
            "system",
            Some("provider_system"),
            true
        ));
        assert!(is_fts_indexable_event(
            "assistant",
            Some("provider_reasoning"),
            false
        ));
    }

    #[test]
    fn session_scope_hides_tombstoned_and_user_hidden() {
        let base = SessionScopeFacts {
            owner_id: "1",
            device_id: Some("cube-ws"),
            project: Some("zerg"),
            provider: "claude",
            environment: "dev",
            started_at: "2026-12-11T12:00:00Z",
            hidden_from_default_timeline: false,
            test_scope_visible: false,
            user_hidden_from_timeline: false,
            tombstoned: false,
        };
        let filter = SessionScopeFilter {
            owner_id: "1",
            ..Default::default()
        };
        assert!(session_matches_scope(&base, &filter));

        let mut tomb = base;
        tomb.tombstoned = true;
        assert!(!session_matches_scope(&tomb, &filter));

        let mut hidden_test = base;
        hidden_test.hidden_from_default_timeline = true;
        hidden_test.test_scope_visible = true;
        assert!(!session_matches_scope(&hidden_test, &filter));
        let mut with_test = filter.clone();
        with_test.include_test = true;
        assert!(session_matches_scope(&hidden_test, &with_test));
    }
}
