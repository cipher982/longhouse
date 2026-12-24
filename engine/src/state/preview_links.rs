//! Only local assistant links grant a preview. The host supplies a lookup key,
//! never the working directory. Keep path digests, not another transcript.
use crate::pipeline::parser::{self, ParseResult, Role};
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag};
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::path::Path;

fn destination(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let raw = raw
        .strip_prefix("file://localhost/")
        .map(|p| format!("/{p}"))
        .unwrap_or_else(|| {
            raw.strip_prefix("file://")
                .or_else(|| raw.strip_prefix("file:"))
                .unwrap_or(raw)
                .to_owned()
        });
    let mut path = raw.split('#').next()?;
    if path.starts_with("//") || path.contains("://") {
        return None;
    }
    // Codex :line, :line:column and :first-last.
    for _ in 0..2 {
        let Some((prefix, tail)) = path.rsplit_once(':') else {
            break;
        };
        if !tail.split('-').all(|n| n.parse::<u32>().is_ok()) {
            break;
        }
        path = prefix;
    }
    let path = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    let trimmed = normalize_trailing_slash(&path);
    (!trimmed.is_empty() && trimmed.len() <= 4096).then(|| trimmed.to_owned())
}

/// Collapse trailing slashes (except root `/`) so directory links hash the same
/// whether written with or without a final slash.
fn normalize_trailing_slash(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && path.starts_with('/') {
        "/"
    } else {
        trimmed
    }
}

fn expand_for_key(home: &Path, path: &str) -> std::path::PathBuf {
    let normalized = normalize_trailing_slash(path);
    if let Some(rest) = normalized.strip_prefix("~/") {
        home.join(rest)
    } else if normalized == "~" {
        home.to_path_buf()
    } else {
        Path::new(normalized).to_path_buf()
    }
}

/// Immediate parent path for one-level directory child authorization.
/// Rejects `.` / `..` final segments so a child request cannot walk sideways
/// out of a linked directory via lexical parent stripping.
fn immediate_parent(home: &Path, path: &str) -> Option<String> {
    let normalized = normalize_trailing_slash(path);
    let expanded = expand_for_key(home, normalized);
    let last = expanded.components().next_back()?;
    if !matches!(last, std::path::Component::Normal(_)) {
        return None;
    }
    let parent = expanded.parent()?;
    if parent.as_os_str().is_empty() || parent == Path::new("/") {
        return None;
    }
    parent
        .to_str()
        .map(normalize_trailing_slash)
        .map(str::to_owned)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkAuthorization {
    Direct { cwd: String },
    ParentDir { cwd: String },
}

impl LinkAuthorization {
    pub fn cwd(&self) -> &str {
        match self {
            Self::Direct { cwd } | Self::ParentDir { cwd } => cwd,
        }
    }

    pub fn is_direct(&self) -> bool {
        matches!(self, Self::Direct { .. })
    }
}

fn links(parsed: &ParseResult) -> impl Iterator<Item = String> + '_ {
    parsed
        .events
        .iter()
        .filter(|e| e.role == Role::Assistant && e.tool_name.is_none() && e.tool_call_id.is_none())
        .filter_map(|e| e.content_text.as_deref())
        .filter(|text| {
            text.contains('[')
                || text.contains("```")
                || text.contains("~~~")
                || text.contains("file:")
        })
        .flat_map(|text| {
            Parser::new(text).filter_map(|event| match event {
                Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                    destination(&dest_url)
                }
                Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                    let mut fields = info.split_whitespace().next()?.splitn(3, ':');
                    fields.next()?.parse::<u32>().ok()?;
                    fields.next()?.parse::<u32>().ok()?;
                    destination(fields.next()?)
                }
                _ => None,
            })
        })
}

// The phone shortens the current user's absolute home prefix to ~/.
fn key(home: &Path, path: &str) -> [u8; 32] {
    let expanded = expand_for_key(home, path);
    Sha256::digest(expanded.as_os_str().as_encoded_bytes()).into()
}

pub fn observe(conn: &Connection, session: &str, parsed: &ParseResult) {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    observe_with_home(conn, Path::new(&home), session, parsed);
}

pub fn observe_with_home(conn: &Connection, home: &Path, session: &str, parsed: &ParseResult) {
    // Incremental batches need not repeat the initial working directory.
    if let Some(cwd) = parsed
        .metadata
        .cwd
        .as_deref()
        .filter(|cwd| Path::new(cwd).is_absolute())
    {
        if conn
            .execute(
                "INSERT OR IGNORE INTO preview_workspace (session_id, cwd) VALUES (?1, ?2)",
                [session, cwd],
            )
            .is_err()
        {
            tracing::warn!(session, "Unable to record local preview workspace");
            return;
        }
    }
    for path in links(parsed) {
        let hash = key(home, &path);
        if conn
            .execute(
                "INSERT OR IGNORE INTO preview_link (session_id, digest) VALUES (?1,?2)",
                rusqlite::params![session, hash.as_slice()],
            )
            .is_err()
        {
            tracing::warn!(session, "Unable to index local preview links");
            break;
        }
    }
}

pub fn authorize_path(
    conn: &Connection,
    home: &Path,
    session: &str,
    path: &str,
) -> Option<LinkAuthorization> {
    let hash = key(home, path);
    let parent_hash = immediate_parent(home, path).map(|p| key(home, &p));
    let deleted: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM session_tombstone WHERE session_id=?1)",
            [session],
            |r| r.get(0),
        )
        .ok()?;
    if deleted {
        return None;
    }
    let direct: Option<String> = conn
        .query_row(
            "SELECT COALESCE(cwd, '') FROM preview_link LEFT JOIN preview_workspace USING (session_id)
             WHERE session_id=?1 AND digest=?2",
            rusqlite::params![session, hash.as_slice()],
            |r| r.get(0),
        )
        .optional()
        .ok()?;
    if let Some(cwd) = direct {
        return Some(LinkAuthorization::Direct { cwd });
    }
    if let Some(ph) = parent_hash {
        let via_parent: Option<String> = conn
            .query_row(
                "SELECT COALESCE(cwd, '') FROM preview_link LEFT JOIN preview_workspace USING (session_id)
                 WHERE session_id=?1 AND digest=?2",
                rusqlite::params![session, ph.as_slice()],
                |r| r.get(0),
            )
            .optional()
            .ok()?;
        if let Some(cwd) = via_parent {
            return Some(LinkAuthorization::ParentDir { cwd });
        }
    }
    // Older managed sessions have a local binding but no link index. Never
    // accept a transcript location from a control frame.
    let mut stmt = conn
        .prepare(
            "SELECT path, provider FROM session_binding
         WHERE session_id=?1 ORDER BY updated_at DESC LIMIT 4",
        )
        .ok()?;
    let rows = stmt
        .query_map([session], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .ok()?;
    let mut budget = 32 * 1024 * 1024;
    for (source, provider) in rows.flatten() {
        let source = Path::new(&source);
        let Ok(meta) = source.symlink_metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > budget {
            continue;
        }
        budget -= meta.len();
        let Ok(parsed) =
            parser::parse_session_file_bounded(source, 0, Some(meta.len()), Some(&provider))
        else {
            continue;
        };
        let cwd = parsed.metadata.cwd.clone().unwrap_or_default();
        let mut matched_parent = false;
        for link in links(&parsed) {
            let link_hash = key(home, &link);
            if link_hash == hash {
                return Some(LinkAuthorization::Direct { cwd });
            }
            if parent_hash.is_some_and(|ph| ph == link_hash) {
                matched_parent = true;
            }
        }
        if matched_parent {
            return Some(LinkAuthorization::ParentDir { cwd });
        }
    }
    None
}

#[test]
fn preview_links_require_local_assistant_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir
        .path()
        .join("rollout-2026-02-15T17-06-10-019c638d-ea04-7983-a845-d0b68a77fa62.jsonl");
    let home = Path::new("/home/demo");
    let cwd = "/home/demo/git/app";
    let header = serde_json::json!({
        "timestamp":"2026-02-15T17:06:10Z",
        "type":"session_meta",
        "payload":{"id":"019c638d-ea04-7983-a845-d0b68a77fa62","cwd":cwd,"originator":"codex_exec"}
    });
    let mut rows = vec![header.to_string()];
    let reply = concat!(
        "[layout](/home/demo/Drop/image.png) [plan](docs/plan.md:99) ",
        "`[sample](example.md)` ![x](shot%201.png)"
    );
    for (role, kind, text) in [
        ("user", "input_text", "[read](other.md)"),
        ("assistant", "output_text", reply),
    ] {
        let row = serde_json::json!({
            "timestamp":"2026-02-15T17:06:11Z",
            "type":"response_item",
            "payload":{"type":"message","role":role,"content":[{"type":kind,"text":text}]}
        });
        rows.push(row.to_string());
    }
    std::fs::write(&source, rows.join("\n") + "\n").unwrap();
    let db = crate::state::db::open_db(Some(Path::new(":memory:"))).unwrap();
    db.execute(
        "INSERT INTO session_binding (path,session_id,provider,updated_at)
         VALUES (?1,'original','codex','now')",
        [source.to_str().unwrap()],
    )
    .unwrap();
    let check = |session, path| {
        authorize_path(&db, home, session, path).map(|a| (a.is_direct(), a.cwd().to_owned()))
    };
    assert_eq!(
        check("original", "~/Drop/image.png"),
        Some((true, cwd.to_owned()))
    );
    let mut parsed = parser::parse_session_file_with_provider(&source, 0, Some("codex")).unwrap();
    observe(&db, "indexed", &parsed);
    parsed.metadata.cwd = None;
    parsed.events.last_mut().unwrap().content_text = Some("[later](next.md)".to_string());
    observe(&db, "indexed", &parsed);
    assert_eq!(check("indexed", "next.md"), Some((true, cwd.to_owned())));
    for session in ["original", "indexed"] {
        assert_eq!(check(session, "docs/plan.md"), Some((true, cwd.to_owned())));
        assert_eq!(check(session, "shot 1.png"), Some((true, cwd.to_owned())));
        for path in [
            "docs/other.md",
            "other.md",
            "example.md",
            "~/Drop/other.png",
        ] {
            assert_eq!(check(session, path), None);
        }
    }
    assert_eq!(check("different", "docs/plan.md"), None);
    crate::state::deleted_session::record(&db, "indexed", "host", "deleted").unwrap();
    assert_eq!(check("indexed", "docs/plan.md"), None);

    // Trailing slash normalization and one-level parent-directory authorization.
    let dir_source = dir
        .path()
        .join("rollout-2026-02-15T17-08-10-019c638d-ea04-7983-a845-d0b68a77fa64.jsonl");
    let dir_rows = [
        serde_json::json!({
            "timestamp": "2026-02-15T17:08:10Z",
            "type": "session_meta",
            "payload": {"id": "019c638d-ea04-7983-a845-d0b68a77fa64", "cwd": "/home/demo", "originator": "codex_exec"}
        })
        .to_string(),
        serde_json::json!({
            "timestamp": "2026-02-15T17:08:11Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "[post](file:///home/demo/git/blog/my-post/)" }]
            }
        })
        .to_string(),
    ];
    std::fs::write(&dir_source, dir_rows.join("\n") + "\n").unwrap();
    let parsed_dir =
        parser::parse_session_file_with_provider(&dir_source, 0, Some("codex")).unwrap();
    observe_with_home(&db, home, "blog", &parsed_dir);
    assert_eq!(
        check("blog", "/home/demo/git/blog/my-post"),
        Some((true, "/home/demo".to_owned()))
    );
    assert_eq!(
        check("blog", "/home/demo/git/blog/my-post/"),
        Some((true, "/home/demo".to_owned()))
    );
    assert_eq!(
        check("blog", "/home/demo/git/blog/my-post/index.html"),
        Some((false, "/home/demo".to_owned()))
    );
    assert_eq!(
        check("blog", "/home/demo/git/blog/my-post/sub/nested.html"),
        None
    );
    assert_eq!(check("blog", "/home/demo/git/blog/my-post/.."), None);

    // Autolinks and tilde fences are indexed alongside markdown links.
    let alt_source = dir
        .path()
        .join("rollout-2026-02-15T17-07-10-019c638d-ea04-7983-a845-d0b68a77fa63.jsonl");
    let alt_rows = [
        serde_json::json!({
            "timestamp": "2026-02-15T17:07:10Z",
            "type": "session_meta",
            "payload": {"id": "019c638d-ea04-7983-a845-d0b68a77fa63", "cwd": cwd, "originator": "codex_exec"}
        })
        .to_string(),
        serde_json::json!({
            "timestamp": "2026-02-15T17:07:11Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{
                    "type": "output_text",
                    "text": "<file:///home/demo/Drop/auto.txt>\n~~~1:3:src/tilde.rs\nfn x() {}\n~~~\n"
                }]
            }
        })
        .to_string(),
    ];
    std::fs::write(&alt_source, alt_rows.join("\n") + "\n").unwrap();
    let parsed_alt =
        parser::parse_session_file_with_provider(&alt_source, 0, Some("codex")).unwrap();
    observe_with_home(&db, home, "alt", &parsed_alt);
    assert_eq!(
        check("alt", "~/Drop/auto.txt"),
        Some((true, cwd.to_owned()))
    );
    assert_eq!(check("alt", "src/tilde.rs"), Some((true, cwd.to_owned())));
}
