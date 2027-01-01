//! Each machine's connection to this host, one row per machine in
//! `machine_presence`. `longhouse_core::machine_link` decides what it means.
//!
//! The columns, as used here:
//! - `state`: `connected` or `disconnected`.
//! - `source`: the connection's id. Only the connection that is recorded as
//!   open may close the row, so a late goodbye from a replaced one is ignored.
//! - `measured_at`: when that last changed.
//! - `idle_seconds`, `received_at`: how long the last outage past the grace
//!   lasted, and when it ended.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use longhouse_core::machine_link::LINK_GRACE_SECONDS;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::store::StoreError;
use crate::writer_runtime::CatalogWriteStore;

const CONNECTED: &str = "connected";
const DISCONNECTED: &str = "disconnected";

impl CatalogWriteStore {
    pub fn open_machine_link(
        &mut self,
        owner_id: i64,
        device_id: &str,
        connection_id: &str,
        at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let now = format_sqlite_naive_utc(at);
        self.with_write_tx(|conn| {
            let previous: Option<(String, String)> = conn
                .query_row(
                    "SELECT state, measured_at FROM machine_presence WHERE owner_id = ?1 AND device_id = ?2",
                    params![owner_id, device_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let outage = previous
                .filter(|(state, _)| state == DISCONNECTED)
                .and_then(|(_, since)| parse_sqlite_utc(&since))
                .map(|since| (at - since).num_seconds())
                .filter(|seconds| *seconds >= LINK_GRACE_SECONDS);
            conn.execute(
                "INSERT INTO machine_presence \
                     (owner_id, device_id, state, source, measured_at, received_at, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?5, ?5) \
                 ON CONFLICT (owner_id, device_id) DO UPDATE SET \
                     state = ?3, source = ?4, measured_at = ?5, updated_at = ?5, \
                     received_at = CASE WHEN ?6 IS NULL THEN received_at ELSE ?5 END, \
                     idle_seconds = COALESCE(?6, idle_seconds)",
                params![owner_id, device_id, CONNECTED, connection_id, now, outage],
            )?;
            let commit_seq = Self::advance_commit_seq(conn, at)?;
            Ok(json!({"changed": true, "commit_seq": commit_seq.to_string()}))
        })
    }

    pub fn close_machine_link(
        &mut self,
        owner_id: i64,
        device_id: &str,
        connection_id: &str,
        at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let changed = conn.execute(
                "UPDATE machine_presence SET state = ?1, measured_at = ?2, updated_at = ?2 \
                 WHERE owner_id = ?3 AND device_id = ?4 AND source = ?5 AND state = ?6",
                params![
                    DISCONNECTED,
                    format_sqlite_naive_utc(at),
                    owner_id,
                    device_id,
                    connection_id,
                    CONNECTED
                ],
            )? > 0;
            let commit_seq = if changed {
                Self::advance_commit_seq(conn, at)?
            } else {
                Self::current_commit_seq(conn)?
            };
            Ok(json!({"changed": changed, "commit_seq": commit_seq.to_string()}))
        })
    }

    /// Called just after a grace runs out. No row changes, but what the rows mean
    /// does, so the commit advances and every reader looks again. `changed` is
    /// false when the machine came back in time.
    pub fn lapse_machine_links(&mut self, at: DateTime<Utc>) -> Result<Value, StoreError> {
        let grace = Duration::seconds(LINK_GRACE_SECONDS);
        self.with_write_tx(|conn| {
            let lapsed: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM machine_presence \
                 WHERE state = ?1 AND measured_at > ?2 AND measured_at <= ?3)",
                params![
                    DISCONNECTED,
                    format_sqlite_naive_utc(at - grace - grace),
                    format_sqlite_naive_utc(at - grace)
                ],
                |r| r.get(0),
            )?;
            let commit_seq = if lapsed {
                Self::advance_commit_seq(conn, at)?
            } else {
                Self::current_commit_seq(conn)?
            };
            Ok(json!({"changed": lapsed, "commit_seq": commit_seq.to_string()}))
        })
    }

    /// No connection outlives the process that held it. The ones still open when
    /// the last process stopped dropped then, and this is the first moment
    /// anyone can say so: they get the whole grace from here. A machine that was
    /// already gone keeps the time it left.
    pub fn close_links_of_the_last_process(
        &mut self,
        at: DateTime<Utc>,
    ) -> Result<usize, StoreError> {
        self.with_write_tx(|conn| {
            let closed = conn.execute(
                "UPDATE machine_presence SET state = ?1, measured_at = ?2, updated_at = ?2 WHERE state = ?3",
                params![DISCONNECTED, format_sqlite_naive_utc(at), CONNECTED],
            )?;
            if closed > 0 {
                Self::advance_commit_seq(conn, at)?;
            }
            Ok(closed)
        })
    }
}

/// The `machine_link` fact of each device that ever connected.
pub(crate) fn machine_links(
    conn: &Connection,
    device_ids: &[String],
) -> Result<HashMap<String, Value>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT state, measured_at, received_at, idle_seconds FROM machine_presence \
         WHERE device_id = ?1 AND state IN ('connected', 'disconnected') \
         ORDER BY measured_at DESC LIMIT 1",
    )?;
    let mut links = HashMap::new();
    for device in device_ids {
        let link = stmt
            .query_row(params![device], |r| {
                let time = |raw: String| parse_sqlite_utc(&raw).map(format_python_utc_iso);
                let outage_seconds: Option<i64> = r.get(3)?;
                Ok(json!({
                    "connected": r.get::<_, String>(0)? == CONNECTED,
                    "changed_at": time(r.get(1)?),
                    "outage_ended_at": outage_seconds.and(time(r.get(2)?)),
                    "outage_seconds": outage_seconds,
                }))
            })
            .optional()?;
        if let Some(link) = link {
            links.insert(device.clone(), link);
        }
    }
    Ok(links)
}

#[cfg(test)]
mod tests {
    use super::*;
    use longhouse_core::machine_link::{MachineLink, OFFLINE, ONLINE, RECONNECTING};

    struct Db(std::path::PathBuf, CatalogWriteStore);

    impl Db {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("lh-link-{}", uuid::Uuid::new_v4()));
            let db = dir.join("live.db");
            crate::schema::initialize_catalog_schema(&db).unwrap();
            let store = CatalogWriteStore::open(&db, None).unwrap();
            Self(dir, store)
        }

        fn link(&self, now: &str) -> MachineLink {
            let links = machine_links(&self.1.conn, &["mac".to_string()]).unwrap();
            MachineLink::from_fact(links.get("mac").and_then(Value::as_object), at(now))
        }
    }

    impl Drop for Db {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn at(s: &str) -> DateTime<Utc> {
        parse_sqlite_utc(s).unwrap()
    }

    #[test]
    fn a_host_restart_reconnects_what_was_open_and_leaves_what_was_gone() {
        let mut db = Db::new();
        assert_eq!(db.link("2026-12-31T22:00:00Z"), MachineLink::NEVER_SEEN);
        db.1.open_machine_link(1, "mac", "a", at("2026-12-31T22:00:00Z"))
            .unwrap();
        db.1.open_machine_link(1, "old", "b", at("2026-12-31T20:00:00Z"))
            .unwrap();
        db.1.close_machine_link(1, "old", "b", at("2026-12-31T21:00:00Z"))
            .unwrap();

        let boot = at("2026-12-31T23:10:53Z");
        assert_eq!(db.1.close_links_of_the_last_process(boot).unwrap(), 1);
        assert_eq!(db.link("2026-12-31T23:12:07Z").state, RECONNECTING);
        assert_eq!(db.link("2026-12-31T23:12:53Z").state, OFFLINE);
        let links = machine_links(&db.1.conn, &["old".to_string()]).unwrap();
        let old = MachineLink::from_fact(links["old"].as_object(), boot);
        assert_eq!(
            (old.state, old.changed_at),
            (OFFLINE, Some(at("2026-12-31T21:00:00Z")))
        );

        db.1.open_machine_link(1, "mac", "c", at("2026-12-31T23:12:07Z"))
            .unwrap();
        let back = db.link("2027-01-01T12:00:00Z");
        assert_eq!((back.state, back.outage), (ONLINE, None));
    }

    #[test]
    fn a_lapse_is_announced_once_the_grace_is_over_and_only_if_the_machine_stayed_away() {
        let mut db = Db::new();
        db.1.open_machine_link(1, "mac", "a", at("2026-12-31T22:00:00Z"))
            .unwrap();
        db.1.close_machine_link(1, "mac", "a", at("2026-12-31T22:10:00Z"))
            .unwrap();
        let lapse =
            |db: &mut Db, now: &str| db.1.lapse_machine_links(at(now)).unwrap()["changed"].clone();
        assert_eq!(lapse(&mut db, "2026-12-31T22:11:59Z"), false);
        assert_eq!(lapse(&mut db, "2026-12-31T22:12:01Z"), true);
        // A machine gone since yesterday is not news each time another one drops.
        assert_eq!(lapse(&mut db, "2027-01-01T22:12:01Z"), false);
        db.1.open_machine_link(1, "mac", "b", at("2026-12-31T22:11:00Z"))
            .unwrap();
        assert_eq!(lapse(&mut db, "2026-12-31T22:12:01Z"), false);
    }

    #[test]
    fn a_replaced_connection_cannot_close_the_one_that_replaced_it() {
        let mut db = Db::new();
        db.1.open_machine_link(1, "mac", "first", at("2026-12-31T22:00:00Z"))
            .unwrap();
        db.1.open_machine_link(1, "mac", "second", at("2026-12-31T22:01:00Z"))
            .unwrap();
        let late =
            db.1.close_machine_link(1, "mac", "first", at("2026-12-31T22:01:01Z"))
                .unwrap();
        assert_eq!(late["changed"], false);
        assert_eq!(db.link("2026-12-31T23:00:00Z").state, ONLINE);
    }

    #[test]
    fn a_blip_after_a_long_outage_does_not_forget_it() {
        let mut db = Db::new();
        db.1.open_machine_link(1, "mac", "a", at("2026-12-31T10:00:00Z"))
            .unwrap();
        db.1.close_machine_link(1, "mac", "a", at("2026-12-31T11:00:00Z"))
            .unwrap();
        db.1.open_machine_link(1, "mac", "b", at("2026-12-31T11:30:00Z"))
            .unwrap();
        db.1.close_machine_link(1, "mac", "b", at("2026-12-31T11:31:00Z"))
            .unwrap();
        db.1.open_machine_link(1, "mac", "c", at("2026-12-31T11:31:05Z"))
            .unwrap();
        let outage = db.link("2026-12-31T11:32:00Z").outage.unwrap();
        assert_eq!(outage.lapsed_at, at("2026-12-31T11:02:00Z"));
        assert_eq!(outage.ended_at, at("2026-12-31T11:30:00Z"));
    }
}
