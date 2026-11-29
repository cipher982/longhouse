//! Which machine this install's upload history belongs to.
//!
//! The Runtime Host files every source epoch under the device its token was
//! issued for. The local registry does not carry that name, so if the token
//! changes to a different device, every later upload of an older transcript
//! names a predecessor the host keeps under the old device and is refused, and
//! the source stays blocked for good. That is how cube-bench's history blocked
//! 22 sources for a week after the machine re-enrolled as cube-ws.
//!
//! So the install records the identity its history was built under. The Machine
//! Agent refuses to ship under any other, and `longhouse auth` refuses to store
//! a token for another device before it overwrites the one that still works.
//! Changing a machine's name means connecting a new machine with fresh local
//! state; the old history stays on the host under the old name.
//!
//! Self-contained (rusqlite and chrono only) because the `longhouse` facade
//! includes it by path as well as the engine.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShippingIdentityChanged {
    pub recorded_tenant: String,
    pub recorded_machine: String,
    pub tenant: String,
    pub machine: String,
}

impl std::fmt::Display for ShippingIdentityChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let recorded = if self.recorded_tenant == self.tenant {
            format!("\"{}\"", self.recorded_machine)
        } else {
            format!(
                "\"{}\" on tenant {}",
                self.recorded_machine, self.recorded_tenant
            )
        };
        write!(
            f,
            "This machine's upload history was shipped as {recorded}, and a device token for \"{}\" cannot continue it: \
the Runtime Host keeps that history under the old device and would refuse every later upload of it. \
Either keep using the old device's token, or connect this computer as a new machine with fresh local state: \
longhouse uninstall --local-only --purge, then install and connect again. \
The history already uploaded stays in Longhouse under the old name, and transcript files on disk are not touched.",
            self.machine
        )
    }
}

impl std::error::Error for ShippingIdentityChanged {}

/// Why shipping as `machine` would split this install's history, or `None`.
///
/// `tenant` is `None` when the Runtime Host binds no identity to the token (a
/// host without the storage-v2 route); then only the device is compared. A database
/// that predates the record, or an install with no lineage yet, never conflicts.
pub fn conflict(
    conn: &Connection,
    tenant: Option<&str>,
    machine: &str,
) -> Result<Option<ShippingIdentityChanged>> {
    let has_record: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'shipping_identity')",
        [],
        |row| row.get(0),
    )?;
    if !has_record {
        return Ok(None);
    }
    let recorded: Option<(String, String)> = conn
        .query_row(
            "SELECT tenant_id, machine_id FROM shipping_identity WHERE singleton_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((recorded_tenant, recorded_machine)) = recorded else {
        return Ok(None);
    };
    let tenant = tenant.unwrap_or(&recorded_tenant).to_string();
    if recorded_tenant == tenant && recorded_machine == machine {
        return Ok(None);
    }
    let has_lineage: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM source_epoch_registry)",
        [],
        |row| row.get(0),
    )?;
    Ok(has_lineage.then(|| ShippingIdentityChanged {
        tenant,
        machine: machine.to_string(),
        recorded_tenant,
        recorded_machine,
    }))
}

/// Record or confirm the identity this install ships as; refuse a change.
pub fn settle(conn: &Connection, tenant: &str, machine: &str) -> Result<()> {
    if let Some(changed) = conflict(conn, Some(tenant), machine)? {
        return Err(changed.into());
    }
    conn.execute(
        "INSERT INTO shipping_identity (singleton_id, tenant_id, machine_id, recorded_at)
         VALUES (1, ?1, ?2, ?3)
         ON CONFLICT(singleton_id) DO UPDATE SET
            tenant_id = excluded.tenant_id,
            machine_id = excluded.machine_id,
            recorded_at = excluded.recorded_at",
        params![tenant, machine, chrono::Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two tables this module reads, as the engine's schema creates them.
    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE source_epoch_registry (source_epoch TEXT PRIMARY KEY);
             CREATE TABLE shipping_identity (
                singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
                tenant_id TEXT NOT NULL,
                machine_id TEXT NOT NULL,
                recorded_at TEXT NOT NULL
             );",
        )
        .unwrap();
        conn
    }

    fn add_lineage(conn: &Connection) {
        conn.execute("INSERT INTO source_epoch_registry VALUES ('e')", [])
            .unwrap();
    }

    #[test]
    fn first_start_records_and_same_identity_passes() {
        let conn = db();
        add_lineage(&conn);
        settle(&conn, "t", "cube-ws").unwrap();
        settle(&conn, "t", "cube-ws").unwrap();
    }

    #[test]
    fn a_new_device_over_existing_history_is_refused() {
        let conn = db();
        settle(&conn, "t", "cube-bench").unwrap();
        add_lineage(&conn);
        let error = settle(&conn, "t", "cube-ws").unwrap_err();
        let changed = error.downcast_ref::<ShippingIdentityChanged>().unwrap();
        assert_eq!(changed.recorded_machine, "cube-bench");
        assert!(error
            .to_string()
            .contains("longhouse uninstall --local-only --purge"));
        // Refusing changes nothing, so going back to the old token works.
        settle(&conn, "t", "cube-bench").unwrap();
    }

    #[test]
    fn an_install_with_no_history_takes_a_new_identity() {
        let conn = db();
        settle(&conn, "t", "old").unwrap();
        settle(&conn, "t", "new").unwrap();
        add_lineage(&conn);
        assert!(settle(&conn, "t", "old").is_err());
    }

    #[test]
    fn auth_compares_the_device_without_knowing_the_tenant() {
        let conn = db();
        settle(&conn, "t", "cube-bench").unwrap();
        add_lineage(&conn);
        assert_eq!(conflict(&conn, None, "cube-bench").unwrap(), None);
        let changed = conflict(&conn, None, "cube-ws").unwrap().unwrap();
        assert_eq!(changed.tenant, "t");
        assert!(changed.to_string().starts_with(
            "This machine's upload history was shipped as \"cube-bench\", and a device token for \"cube-ws\""
        ));
    }

    #[test]
    fn a_database_from_before_the_record_never_conflicts() {
        let conn = Connection::open_in_memory().unwrap();
        assert_eq!(conflict(&conn, None, "anything").unwrap(), None);
    }
}
