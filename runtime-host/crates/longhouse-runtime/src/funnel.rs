//! Tenant-local, consented activity. The bounded queue never receives paths,
//! identifiers, credentials, search terms or request bodies.
use axum::extract::{MatchedPath, Query, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use chrono::Utc;
use rusqlite::{params, Connection, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::time::Duration;
use tokio::sync::oneshot;

tokio::task_local! {static AUTHENTICATED: Cell<bool>;}
pub fn authenticated() {
    let _ = AUTHENTICATED.try_with(|accepted| accepted.set(true));
}

#[derive(Deserialize)]
struct Search {
    query: Option<String>,
}

pub fn is_browser(headers: &axum::http::HeaderMap) -> bool {
    headers.contains_key("cookie")
        && !headers.contains_key("authorization")
        && headers
            .get("user-agent")
            .and_then(|ua| ua.to_str().ok())
            .is_some_and(|ua| ua.to_ascii_lowercase().contains("mozilla"))
}

fn classify(req: &Request, extended: bool) -> Option<(&'static str, &'static str)> {
    let path = req.extensions().get::<MatchedPath>()?.as_str();
    let action = match (req.method().as_str(), path) {
        ("GET", "/api/timeline/sessions" | "/api/timeline/recall") => {
            let Query(search) = Query::<Search>::try_from_uri(req.uri()).ok()?;
            if search.query?.trim().is_empty() {
                return None;
            }
            "search"
        }
        (
            "GET",
            "/api/timeline/sessions/{session_id}"
            | "/api/timeline/sessions/{session_id}/mobile-tail"
            | "/api/timeline/sessions/{session_id}/workspace"
            | "/api/timeline/sessions/{session_id}/events"
            | "/api/timeline/sessions/{session_id}/projection"
            | "/api/timeline/sessions/{session_id}/thread",
        )
        | ("POST", "/api/timeline/sessions/{session_id}/transcript") => "detail",
        (
            "POST",
            "/api/sessions/{session_id}/input"
            | "/api/sessions/{session_id}/inputs-multipart"
            | "/api/sessions/{session_id}/send-live",
        ) => "steer",
        ("POST", p) if extended => match p {
            "/api/devices/tokens" => "create_token",
            "/api/devices/connect-codes" => "approve_device",
            "/api/sessions/console" => "start_console",
            "/api/sessions/{session_id}/continuations" => "continuation",
            "/api/timeline/sessions/{session_id}/resume-intent" => "resume_intent",
            _ => return None,
        },
        _ => return None,
    };
    let h = req.headers();
    let ua = h.get("user-agent")?.to_str().ok()?;
    if let Some(auth) = h.get("authorization") {
        let ios = ua == "Longhouse-iOS"
            || ua.starts_with("Longhouse-iOS/")
            || (ua.starts_with("Longhouse/")
                && ua.split_whitespace().nth(1)?.starts_with("CFNetwork/"));
        if !ios
            || !auth
                .to_str()
                .ok()?
                .to_ascii_lowercase()
                .starts_with("bearer ")
        {
            return None;
        }
        return Some((
            "ios",
            if action == "detail" {
                "phone_detail"
            } else {
                action
            },
        ));
    }
    // Web hover previews can read a workspace. Expanded consent uses visible-view beacons.
    if !is_browser(h) || (extended && action == "detail") {
        return None;
    }
    Some(("web", action))
}

pub async fn observe(State(funnel): State<Funnel>, req: Request, next: Next) -> Response {
    let Some((surface, action)) = classify(&req, funnel.extended) else {
        return next.run(req).await;
    };
    AUTHENTICATED
        .scope(Cell::new(false), async move {
            let response = next.run(req).await;
            if AUTHENTICATED.with(Cell::get) {
                let outcome = match response.status().as_u16() {
                    200..=299 => "ok",
                    400..=499 if funnel.extended => "4xx",
                    500..=599 if funnel.extended => "5xx",
                    _ => return response,
                };
                funnel.note(surface, action, outcome);
            }
            response
        })
        .await
}

struct Event {
    surface: &'static str,
    action: &'static str,
    outcome: &'static str,
    at: String,
}
enum Command {
    Note(Event),
    Read(oneshot::Sender<Result<Value>>),
    Reset,
}

#[derive(Clone)]
pub struct Funnel {
    tx: Option<SyncSender<Command>>,
    extended: bool,
}

// One connection per consenting tenant. Dropping the last sender drains and closes it.
fn writer(rx: Receiver<Command>, path: PathBuf, extended: bool) {
    let mut db = None;
    let mut connected = false;
    for command in rx {
        if db.is_none() {
            match open(&path, extended) {
                Ok(c) => db = Some(c),
                Err(e) => {
                    tracing::warn!("Cannot open tenant funnel: {e}");
                    continue;
                }
            }
        }
        let Some(conn) = db.as_mut() else {
            continue;
        };
        let result = match command {
            Command::Read(reply) => {
                let _ = reply.send(snapshot(conn, extended));
                continue;
            }
            Command::Reset => {
                connected = false;
                let clear = if extended {
                    "DELETE FROM daily_usage;"
                } else {
                    ""
                };
                conn.execute_batch(&format!(
                    "BEGIN; DELETE FROM milestones; DELETE FROM active_days; {clear} COMMIT;"
                ))
            }
            Command::Note(event) => {
                let heartbeat = event.action == "heartbeat";
                if heartbeat && connected {
                    continue;
                }
                let result = record(conn, extended, event);
                if heartbeat && result.is_ok() {
                    connected = true;
                }
                result
            }
        };
        if let Err(e) = result {
            db = None;
            tracing::warn!("Cannot write tenant funnel: {e}");
        }
    }
}

impl Funnel {
    pub fn new(path: Option<PathBuf>, extended: bool) -> Self {
        let tx = path.and_then(|path| {
            let (tx, rx) = sync_channel(256);
            std::thread::Builder::new()
                .name("tenant-funnel".into())
                .spawn(move || writer(rx, path, extended))
                .inspect_err(|e| tracing::warn!("Cannot start tenant funnel: {e}"))
                .ok()?;
            Some(tx)
        });
        Self { tx, extended }
    }

    fn note(&self, surface: &'static str, action: &'static str, outcome: &'static str) {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(Command::Note(Event {
                surface,
                action,
                outcome,
                at: Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            }));
        }
    }
    pub fn heartbeat(&self) {
        if self.extended {
            self.note("machine", "heartbeat", "ok");
        }
    }
    pub fn web(&self, action: &'static str) {
        if self.extended {
            self.note("web", action, "ok");
        }
    }
    pub fn reset(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(Command::Reset);
        }
    }
    pub async fn snapshot(&self) -> Option<Value> {
        let (tx, rx) = oneshot::channel();
        self.tx.as_ref()?.try_send(Command::Read(tx)).ok()?;
        tokio::time::timeout(Duration::from_secs(3), rx)
            .await
            .ok()?
            .ok()?
            .ok()
    }
}

fn open(path: &std::path::Path, extended: bool) -> Result<Connection> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(1))?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS milestones(name TEXT PRIMARY KEY, first_at TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS active_days(day TEXT NOT NULL, surface TEXT NOT NULL, PRIMARY KEY(day,surface));")?;
    if extended {
        db.execute_batch("CREATE TABLE IF NOT EXISTS daily_usage(day TEXT, surface TEXT, action TEXT, outcome TEXT,
            count INTEGER, first_at TEXT, last_at TEXT, PRIMARY KEY(day,surface,action,outcome));")?;
    }
    Ok(db)
}

fn record(conn: &mut Connection, extended: bool, event: Event) -> Result<()> {
    let Event {
        surface,
        action,
        outcome,
        at,
    } = event;
    let day = &at[..10];
    let tx = conn.transaction()?;
    if extended && action != "heartbeat" {
        tx.execute("INSERT INTO daily_usage(day,surface,action,outcome,count,first_at,last_at) VALUES(?1,?2,?3,?4,1,?5,?5)
        ON CONFLICT(day,surface,action,outcome) DO UPDATE SET count=count+1,
        first_at=min(first_at,excluded.first_at),last_at=max(last_at,excluded.last_at)",params![day,surface,action,outcome,at])?;
    }
    if outcome == "ok" {
        if action.starts_with("open_")
            || matches!(
                action,
                "detail" | "phone_detail" | "search" | "steer" | "start_console" | "continuation"
            )
        {
            tx.execute(
                "INSERT OR IGNORE INTO active_days(day,surface) VALUES(?,?)",
                [day, surface],
            )?;
        }
        let milestone = match action {
            "phone_detail" => Some("phone_view"),
            "search" | "steer" | "heartbeat" => Some(action),
            _ => None,
        };
        if let Some(name) = milestone {
            tx.execute(
                "INSERT OR IGNORE INTO milestones(name,first_at) VALUES(?,?)",
                [name, &at],
            )?;
        }
    }
    tx.commit()
}

fn snapshot(conn: &Connection, extended: bool) -> Result<Value> {
    let mut result = json!({"milestones":{},"active_days":{"web":[],"ios":[]}});
    let mut stmt = conn.prepare("SELECT name,first_at FROM milestones")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let name: String = r.get(0)?;
        result["milestones"][name] = json!({"first_at":r.get::<_,String>(1)?});
    }
    for surface in ["web", "ios"] {
        let mut stmt = conn.prepare("SELECT day FROM active_days WHERE surface=? ORDER BY day")?;
        let dates = stmt
            .query_map([surface], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>>>()?;
        result["active_days"][surface] = json!(dates);
    }
    if extended {
        let mut stmt = conn.prepare(
            "SELECT day,surface,action,outcome,count,first_at,last_at
             FROM daily_usage ORDER BY day,surface,action,outcome",
        )?;
        let usage = stmt.query_map([], |r| { Ok(json!({
            "day": r.get::<_, String>(0)?, "surface": r.get::<_, String>(1)?, "action": r.get::<_, String>(2)?,
            "outcome": r.get::<_, String>(3)?, "count": r.get::<_, i64>(4)?,
            "first_at": r.get::<_, String>(5)?, "last_at": r.get::<_, String>(6)?
        })) })?.collect::<Result<Vec<_>>>()?;
        result["daily_usage"] = Value::Array(usage);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, routing::get, Router};
    use tower::ServiceExt;
    #[tokio::test]
    async fn phone_details_and_failed_steers_are_distinct_from_activity() {
        let path = std::env::temp_dir().join(format!("funnel-{}.db", uuid::Uuid::new_v4()));
        let funnel = Funnel::new(Some(path.clone()), true);
        let app = Router::new()
            .route(
                "/api/timeline/sessions/{session_id}",
                get(|| async {
                    authenticated();
                    "ok"
                }),
            )
            .route(
                "/api/sessions/{session_id}/input",
                axum::routing::post(|| async {
                    authenticated();
                    axum::http::StatusCode::CONFLICT
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                funnel.clone(),
                observe,
            ));
        for (method, path, ua) in [
            ("POST", "/api/sessions/example/input", "Longhouse-iOS"),
            (
                "GET",
                "/api/timeline/sessions/example",
                "LonghouseWidget/123 CFNetwork/1",
            ),
            (
                "GET",
                "/api/timeline/sessions/example",
                "Longhouse/123 CFNetwork/1",
            ),
        ] {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("authorization", "Bearer example")
                        .header("user-agent", ua)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
        }
        let facts = funnel.snapshot().await.unwrap();
        assert!(facts["milestones"]["phone_view"].is_object());
        assert!(facts["milestones"]["steer"].is_null());
        assert_eq!(facts["daily_usage"].as_array().unwrap().len(), 2);
        assert_eq!(facts["daily_usage"][0]["count"], 1);
        assert_eq!(facts["daily_usage"][1]["outcome"], "4xx");
        assert_eq!(facts["active_days"]["ios"].as_array().unwrap().len(), 1);
        assert_eq!(facts["active_days"]["web"], json!([]));
        std::fs::remove_file(path).unwrap();
    }
}
