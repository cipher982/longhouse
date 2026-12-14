//! A file import may have only a storage row. Resolve its native identity from
//! that row, never from client input or the Longhouse UUID. Reads stay read-only.
//! The first Console write repeats the same check inside the writer transaction.
use std::collections::HashMap;

use chrono::{DateTime, Utc};
use longhouse_catalog_core::launch::primary_thread_id_for_session;
use longhouse_catalog_core::time::format_sqlite_naive_utc;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::store::StoreError;
use crate::store_launch_facts::upsert_live_thread_alias;

pub(crate) struct ShadowTarget {
    owner: String,
    provider: String,
    native: Option<String>,
    thread: Option<String>,
    blocker: Option<&'static str>,
}

impl ShadowTarget {
    pub(crate) fn facts(&self) -> Value {
        json!({
            "shadow_import": true,
            "provider_session_id": self.native,
            "blocked_by": self.blocker,
            "ever_managed": false,
        })
    }
}

pub(crate) fn shadow_targets(
    conn: &Connection,
    ids: &[&str],
    now: DateTime<Utc>,
) -> Result<HashMap<String, ShadowTarget>, StoreError> {
    let mut targets = HashMap::new();
    let ts = format_sqlite_naive_utc(now);
    for chunk in ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT s.session_id, s.owner_id, s.provider, s.provider_session_id, c.primary_thread_id,
                    s.machine_id, s.cwd,
                    EXISTS (SELECT 1 FROM live_session_state st WHERE st.session_id=s.session_id
                      AND st.activity_valid_until > ?1 AND st.activity_kind NOT IN ('unknown','ended','quiescent'))
                    OR EXISTS (SELECT 1 FROM live_runtime_state rt WHERE rt.session_id=s.session_id
                      AND rt.freshness_expires_at > ?1 AND rt.terminal_state IS NULL
                      AND rt.phase NOT IN ('idle','finished','unknown'))
                    , EXISTS (SELECT 1 FROM sessions other WHERE other.provider=s.provider
                      AND other.provider_session_id=s.provider_session_id AND other.owner_id=s.owner_id
                      AND other.machine_id=s.machine_id AND other.session_id<>s.session_id)
                    OR EXISTS (SELECT 1 FROM live_session_thread_aliases a
                      JOIN live_session_threads t ON t.id=a.thread_id
                      WHERE a.provider=s.provider AND a.alias_kind='provider_session_id'
                        AND a.alias_value=s.provider_session_id AND t.session_id<>s.session_id)
             FROM sessions s LEFT JOIN live_session_catalog c ON c.session_id=s.session_id
             WHERE s.session_id IN ({placeholders}) AND s.owner_id IS NOT NULL
               AND s.is_subagent=0 AND c.closed_at IS NULL
               AND (c.primary_thread_id IS NULL OR EXISTS (SELECT 1 FROM live_session_threads t
                    WHERE t.id=c.primary_thread_id AND t.session_id=s.session_id AND t.is_primary=1))
               AND COALESCE(s.origin_kind,'') NOT IN ('console','hatch_automation')
               AND COALESCE(c.origin_kind,'') NOT IN ('console','hatch_automation')
               AND (c.provider IS NULL OR (c.provider=s.provider AND c.device_id=s.machine_id AND c.cwd=s.cwd))
               AND NOT EXISTS (SELECT 1 FROM session_tombstones x WHERE x.session_id=s.session_id)
               AND NOT EXISTS (SELECT 1 FROM live_session_launch_attempts l WHERE l.session_id=s.session_id)
               AND NOT EXISTS (SELECT 1 FROM live_session_threads t WHERE t.session_id=s.session_id
                   AND (t.id IS NOT c.primary_thread_id OR t.provider<>s.provider OR t.branch_kind<>'root'
                     OR t.device_id IS NOT s.machine_id OR t.cwd IS NOT s.cwd
                     OR EXISTS (SELECT 1 FROM live_session_runs r WHERE r.thread_id=t.id)
                     OR EXISTS (SELECT 1 FROM live_session_thread_aliases a WHERE a.thread_id=t.id
                         AND a.alias_kind='provider_session_id' AND a.alias_value<>s.provider_session_id)))"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params_from_iter(std::iter::once(ts.as_str()).chain(chunk.iter().copied())),
            |r| {
                let provider: String = r.get(2)?;
                let native: Option<String> = r.get(3)?;
                let machine: String = r.get(5)?;
                let cwd: Option<String> = r.get(6)?;
                let active = r.get::<_, bool>(7)?;
                let duplicate = r.get::<_, bool>(8)?;
                let blocker = if machine.trim().is_empty()
                    || !cwd.as_deref().is_some_and(|s| s.starts_with('/'))
                {
                    Some("execution_target_missing")
                } else if !native.as_deref().is_some_and(|id| !id.trim().is_empty()) {
                    Some("native_thread_missing")
                } else if duplicate {
                    Some("native_thread_ambiguous")
                } else if active {
                    Some("execution_owner_conflict")
                } else {
                    None
                };
                Ok((
                    r.get(0)?,
                    ShadowTarget {
                        owner: r.get(1)?,
                        provider,
                        native,
                        thread: r.get(4)?,
                        blocker,
                    },
                ))
            },
        )?;
        for row in rows {
            let (sid, target) = row?;
            targets.insert(sid, target);
        }
    }
    Ok(targets)
}

/// Return a typed refusal before creating any thread or receipt. Once a
/// managed run exists, the ordinary Console/Helm ownership checks take over.
pub(crate) fn prepare_console_target(
    conn: &Connection,
    sid: &str,
    owner: i64,
    now: DateTime<Utc>,
) -> Result<Option<Value>, StoreError> {
    if !crate::store_directed_prefs::session_explicitly_belongs_to_owner(conn, sid, owner)? {
        return Ok(Some(json!({"found":false})));
    }
    let current: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT c.origin_kind, c.closed_at, (SELECT launch_origin FROM live_session_runs
            WHERE thread_id=c.primary_thread_id ORDER BY started_at DESC, (ended_at IS NULL) DESC,
            ended_at DESC, id DESC LIMIT 1) FROM live_session_catalog c WHERE session_id=?1",
            [sid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((origin, closed, launch)) = current {
        if closed.is_some() {
            return Ok(Some(json!({"found":true,"unavailable":"session_closed"})));
        }
        if origin.as_deref() == Some("console")
            || matches!(
                launch.as_deref(),
                Some("longhouse_spawned" | "longhouse_continued" | "console_turn")
            )
        {
            return Ok(None);
        }
    }
    let Some(target) = shadow_targets(conn, &[sid], now)?.remove(sid) else {
        return Ok(Some(
            json!({"found":true,"unavailable":"not_console_session"}),
        ));
    };
    if target.owner != owner.to_string() {
        return Ok(Some(json!({"found":false})));
    }
    if let Some(reason) = target.blocker {
        return Ok(Some(json!({"found":true,"unavailable":reason})));
    }
    let tid = target
        .thread
        .clone()
        .unwrap_or_else(|| primary_thread_id_for_session(sid));
    let ts = format_sqlite_naive_utc(now);
    conn.execute(
        "INSERT INTO live_session_catalog
            (session_id, provider, environment, project, device_id, device_name, cwd, git_repo, git_branch,
             started_at, last_activity_at, user_messages, assistant_messages, tool_calls, summary_title,
             anchor_title, anchor_title_source, first_user_message_preview, transcript_revision,
             notification_muted, hidden_from_default_timeline, user_hidden_from_timeline, user_hidden_at,
             origin_kind, primary_thread_id, created_at, updated_at)
         SELECT session_id, provider, environment, project, machine_id, machine_id, cwd, git_repo, git_branch,
             started_at, last_activity_at, user_messages, assistant_messages, tool_calls, summary_title,
             anchor_title, anchor_title_source, first_user_message_preview, transcript_revision,
             notification_muted, hidden_from_default_timeline, user_hidden_from_timeline, user_hidden_at,
             COALESCE(origin_kind,'shadow'), ?2, created_at, ?3 FROM sessions WHERE session_id=?1
         ON CONFLICT(session_id) DO UPDATE SET primary_thread_id=excluded.primary_thread_id",
        params![sid, tid, ts],
    )?;
    if target.thread.is_none() {
        conn.execute(
            "INSERT INTO live_session_threads
                (id, session_id, provider, device_id, cwd, provider_config_json, branch_kind,
                 is_primary, origin_kind, created_at, updated_at)
             SELECT ?2, session_id, provider, machine_id, cwd, '{}', 'root', 1, 'shadow', started_at, ?3
             FROM sessions WHERE session_id=?1",
            params![sid, tid, ts],
        )?;
    } else {
        conn.execute(
            "UPDATE live_session_threads SET origin_kind='shadow' WHERE id=?1",
            [&tid],
        )?;
    }
    upsert_live_thread_alias(
        conn,
        &tid,
        &target.provider,
        "provider_session_id",
        target.native.as_deref(),
        now,
    )?;
    Ok(None)
}
