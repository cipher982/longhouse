//! Which machine this install's upload history belongs to.
//!
//! The Runtime Host files every source epoch under the device its token was
//! issued for. The local registry does not carry that name, so if the token
//! changes to a different device, every later upload of an older transcript
//! names a predecessor the host keeps under the old device and is refused, and
//! the source stays blocked for good. That is how cube-bench's history blocked
//! 22 sources for a week after the machine re-enrolled as cube-ws.
//!
//! So the install records the identity its history was built under and refuses
//! to ship under any other. Changing a machine's name means connecting a new
//! machine with fresh local state; the old history stays on the host under the
//! old name.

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
            "This machine's upload history was shipped as {recorded}, but its device token is now \"{}\". \
The Runtime Host keeps that history under the old device, so uploads made under the new one would be refused. \
Either reconnect with the old device's token, or connect as a new machine with fresh local state: \
longhouse uninstall --local-only --purge, then connect again. The history already uploaded stays in Longhouse under the old name.",
            self.machine
        )
    }
}

impl std::error::Error for ShippingIdentityChanged {}

/// Record or confirm the identity this install ships as.
///
/// The first call records it. An install with no source lineage yet can take a
/// new identity freely, since nothing on the host is filed under the old one.
pub fn settle(conn: &Connection, tenant: &str, machine: &str) -> Result<()> {
    let recorded: Option<(String, String)> = conn
        .query_row(
            "SELECT tenant_id, machine_id FROM shipping_identity WHERE singleton_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((recorded_tenant, recorded_machine)) = recorded {
        if recorded_tenant == tenant && recorded_machine == machine {
            return Ok(());
        }
        let has_lineage: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM source_epoch_registry)",
            [],
            |row| row.get(0),
        )?;
        if has_lineage {
            return Err(ShippingIdentityChanged {
                recorded_tenant,
                recorded_machine,
                tenant: tenant.to_string(),
                machine: machine.to_string(),
            }
            .into());
        }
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

    /// A throwaway database; the directory lives as long as the returned guard.
    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::state::db::open_db(Some(&dir.path().join("state.db"))).unwrap();
        (dir, conn)
    }

    fn add_lineage(conn: &Connection) {
        conn.execute(
            "INSERT INTO source_epoch_registry (
                source_epoch, provider, opaque_source_id, file_incarnation,
                start_reason, max_observed_len, created_at, updated_at
             ) VALUES ('e', 'claude', 'path-sha256:aa', 'fixture', 'initial', 1, 'now', 'now')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn first_start_records_and_same_identity_passes() {
        let (_dir, conn) = db();
        add_lineage(&conn);
        settle(&conn, "t", "cube-ws").unwrap();
        settle(&conn, "t", "cube-ws").unwrap();
    }

    #[test]
    fn a_new_device_over_existing_history_is_refused() {
        let (_dir, conn) = db();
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
        let (_dir, conn) = db();
        settle(&conn, "t", "old").unwrap();
        settle(&conn, "t", "new").unwrap();
        add_lineage(&conn);
        assert!(settle(&conn, "t", "old").is_err());
    }
}
