//! Durable, privacy-safe inventory of locally discovered transcript sources.
//!
//! Paths never leave the discovery boundary. The persisted snapshot contains
//! only provider-level aggregates so it is safe to include in heartbeats.

use std::collections::BTreeMap;

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::pending_source_envelope::StorageV2OutboxSnapshot;

const INVENTORY_SCHEMA_VERSION: u8 = 1;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSourceInventory {
    pub provider: String,
    pub source_count: u64,
    pub source_bytes: u64,
    pub wal_bytes: u64,
    pub footprint_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_modified_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newest_modified_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceInventoryObservation {
    pub observed_at: String,
    pub scan_duration_ms: u64,
    pub scan_error_count: u64,
    pub source_count: u64,
    pub source_bytes: u64,
    pub wal_bytes: u64,
    pub footprint_bytes: u64,
    pub providers: Vec<ProviderSourceInventory>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceInventorySnapshot {
    pub schema_version: u8,
    pub generation: u64,
    pub content_sha256: String,
    pub observed_at: String,
    pub scan_duration_ms: u64,
    pub scan_error_count: u64,
    pub source_count: u64,
    pub source_bytes: u64,
    pub wal_bytes: u64,
    pub footprint_bytes: u64,
    pub providers: Vec<ProviderSourceInventory>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ProviderHistoryProgress {
    pub provider: String,
    /// `bytes` for append-only files, `records` for SQLite-backed sources.
    pub unit: String,
    pub inventory_source_count: u64,
    pub inventory_source_bytes: u64,
    pub tracked_source_count: u64,
    pub complete_source_count: u64,
    pub observed_units: u64,
    pub acknowledged_units: u64,
    pub remaining_units: u64,
    /// True only when the reported observed units are a complete denominator.
    pub exact_total: bool,
    /// Whether every inventoried source has been reconciled into this cursor view.
    ///
    /// File providers can prove this from a clean inventory whose byte total is
    /// at least as fresh as the active epochs. SQLite providers require a later
    /// durable reconciliation checkpoint because inventory files and record
    /// epochs are not one-to-one.
    pub inventory_coverage_complete: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct HistoryImportProgress {
    pub acknowledged_source_bytes: u64,
    pub remaining_source_bytes: u64,
    pub acknowledged_records: u64,
    pub remaining_records: u64,
    pub pending_outbox_count: u64,
    pub pending_outbox_bytes: u64,
    pub blocked_source_count: u64,
    pub blocked_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_block_kind: Option<String>,
    pub providers: Vec<ProviderHistoryProgress>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistoryImportSnapshot {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inventory: Option<SourceInventorySnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<HistoryImportProgress>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryReconciliationAttempt {
    pub attempt_id: u64,
    pub inventory_generation: u64,
    pub content_sha256: String,
    pub discovered_source_count: u64,
}

impl Default for HistoryImportSnapshot {
    fn default() -> Self {
        Self {
            state: "discovering".to_string(),
            inventory: None,
            progress: None,
        }
    }
}

impl HistoryImportSnapshot {
    #[cfg(test)]
    pub fn load(conn: &Connection, outbox: &StorageV2OutboxSnapshot) -> Self {
        Self::load_with(conn, outbox, EpochProgressRead::Fresh)
    }

    /// `load`, but the per-provider epoch aggregate may be up to
    /// [`EPOCH_PROGRESS_MAX_AGE`] old. For the local status projection only,
    /// which rebuilds several times a second while a session ships.
    pub fn load_recent(conn: &Connection, outbox: &StorageV2OutboxSnapshot) -> Self {
        Self::load_with(conn, outbox, EpochProgressRead::Recent)
    }

    fn load_with(
        conn: &Connection,
        outbox: &StorageV2OutboxSnapshot,
        read: EpochProgressRead,
    ) -> Self {
        match load_inventory(conn) {
            Ok(Some(inventory)) => {
                match reconciliation_sealed(conn, &inventory).and_then(|sealed| {
                    load_progress(conn, &inventory, outbox, sealed, read).map(|p| (p, sealed))
                }) {
                    Ok((progress, sealed)) => Self {
                        state: if progress.blocked_source_count > 0 {
                            "blocked_source"
                        } else if progress_has_work(&progress) {
                            "importing"
                        } else if sealed {
                            "current"
                        } else {
                            "inventory_ready"
                        }
                        .to_string(),
                        inventory: Some(inventory),
                        progress: Some(progress),
                    },
                    Err(_) => Self::unavailable(),
                }
            }
            Ok(None) => Self::default(),
            Err(_) => Self::unavailable(),
        }
    }

    fn unavailable() -> Self {
        Self {
            state: "unavailable".to_string(),
            inventory: None,
            progress: None,
        }
    }

    pub fn apply_runtime_state(&mut self, offline: bool, paused: bool, background_active: bool) {
        if self.inventory.is_none() || self.state == "unavailable" {
            return;
        }
        let progress = self.progress.as_ref();
        let blocked = progress.is_some_and(|item| item.blocked_source_count > 0);
        let has_work = background_active || progress.is_some_and(progress_has_work);
        self.state = if blocked {
            "blocked_source"
        } else if offline && has_work {
            "offline"
        } else if paused && has_work {
            "paused"
        } else if has_work {
            "importing"
        } else if self.state == "current" {
            "current"
        } else {
            "inventory_ready"
        }
        .to_string();
    }
}

fn progress_has_work(progress: &HistoryImportProgress) -> bool {
    progress.pending_outbox_count > 0
        || progress.remaining_source_bytes > 0
        || progress.remaining_records > 0
        || progress
            .providers
            .iter()
            .any(|provider| !provider.inventory_coverage_complete)
}

#[derive(Default, Clone)]
struct EpochProgress {
    tracked_source_count: u64,
    complete_source_count: u64,
    observed_units: u64,
    acknowledged_units: u64,
    remaining_units: u64,
}

#[derive(Clone, Copy)]
enum EpochProgressRead {
    #[cfg(test)]
    Fresh,
    Recent,
}

/// How old a cached epoch aggregate may be for [`HistoryImportSnapshot::load_recent`].
///
/// The aggregate joins every current source epoch with its durable lane.
/// Each status build opens its own connection, so the join reads every page
/// cold (pread-bound; still the largest piece of a build on cinder at a 2 s
/// age, 2026-10-12). It feeds progress counters and the importing/current
/// label only, so ten seconds of lag is invisible next to an import, and the
/// periodic managed observation scan keeps rebuilding within that horizon.
pub const EPOCH_PROGRESS_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(30);

type EpochProgressByProvider = BTreeMap<String, EpochProgress>;

static RECENT_EPOCH_PROGRESS: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<String, (std::time::Instant, EpochProgressByProvider)>,
    >,
> = std::sync::LazyLock::new(Default::default);

/// Clear cached epoch progress after real shipping writes so progress counters
/// reflect newly acknowledged bytes on the next status projection.
pub fn invalidate_recent_epoch_progress() {
    if let Ok(mut cache) = RECENT_EPOCH_PROGRESS.lock() {
        cache.clear();
    }
}

fn epoch_progress(conn: &Connection, read: EpochProgressRead) -> Result<EpochProgressByProvider> {
    // Keyed by database file: an in-memory or unnamed database is never cached.
    let key = conn
        .path()
        .filter(|path| !path.is_empty())
        .map(str::to_string);
    if let (EpochProgressRead::Recent, Some(key)) = (read, key.as_ref()) {
        if let Ok(cache) = RECENT_EPOCH_PROGRESS.lock() {
            if let Some((at, progress)) = cache.get(key) {
                if at.elapsed() < EPOCH_PROGRESS_MAX_AGE {
                    return Ok(progress.clone());
                }
            }
        }
    }
    let progress = query_epoch_progress(conn)?;
    if let Some(key) = key {
        if let Ok(mut cache) = RECENT_EPOCH_PROGRESS.lock() {
            cache.insert(key, (std::time::Instant::now(), progress.clone()));
        }
    }
    Ok(progress)
}

fn query_epoch_progress(conn: &Connection) -> Result<EpochProgressByProvider> {
    const INDEXED_SQL: &str = "SELECT epoch.provider,
                COUNT(*),
                COALESCE(SUM(CASE
                    WHEN COALESCE(lane.last_position, 0) >= epoch.max_observed_len THEN 1
                    ELSE 0 END), 0),
                COALESCE(SUM(epoch.max_observed_len), 0),
                COALESCE(SUM(CASE
                    WHEN COALESCE(lane.last_position, 0) < epoch.max_observed_len
                    THEN COALESCE(lane.last_position, 0)
                    ELSE epoch.max_observed_len END), 0),
                COALESCE(SUM(CASE
                    WHEN COALESCE(lane.last_position, 0) < epoch.max_observed_len
                    THEN epoch.max_observed_len - COALESCE(lane.last_position, 0)
                    ELSE 0 END), 0)
         FROM source_epoch_registry AS epoch INDEXED BY idx_source_epoch_active_progress
         LEFT JOIN source_epoch_lane_state AS lane INDEXED BY idx_source_epoch_lane_durable
           ON lane.source_epoch = epoch.source_epoch AND lane.lane = 'durable'
         WHERE epoch.ended_at IS NULL
         GROUP BY epoch.provider";
    const FALLBACK_SQL: &str = "SELECT epoch.provider,
                COUNT(*),
                COALESCE(SUM(CASE
                    WHEN COALESCE(lane.last_position, 0) >= epoch.max_observed_len THEN 1
                    ELSE 0 END), 0),
                COALESCE(SUM(epoch.max_observed_len), 0),
                COALESCE(SUM(CASE
                    WHEN COALESCE(lane.last_position, 0) < epoch.max_observed_len
                    THEN COALESCE(lane.last_position, 0)
                    ELSE epoch.max_observed_len END), 0),
                COALESCE(SUM(CASE
                    WHEN COALESCE(lane.last_position, 0) < epoch.max_observed_len
                    THEN epoch.max_observed_len - COALESCE(lane.last_position, 0)
                    ELSE 0 END), 0)
         FROM source_epoch_registry AS epoch
         LEFT JOIN source_epoch_lane_state AS lane
           ON lane.source_epoch = epoch.source_epoch AND lane.lane = 'durable'
         WHERE epoch.ended_at IS NULL
         GROUP BY epoch.provider";
    let mut stmt = match conn.prepare(INDEXED_SQL) {
        Ok(stmt) => stmt,
        Err(_) => conn.prepare(FALLBACK_SQL)?,
    };
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            EpochProgress {
                tracked_source_count: row.get::<_, i64>(1)?.max(0) as u64,
                complete_source_count: row.get::<_, i64>(2)?.max(0) as u64,
                observed_units: row.get::<_, i64>(3)?.max(0) as u64,
                acknowledged_units: row.get::<_, i64>(4)?.max(0) as u64,
                remaining_units: row.get::<_, i64>(5)?.max(0) as u64,
            },
        ))
    })?;
    let mut epochs = BTreeMap::new();
    for row in rows {
        let (provider, progress) = row?;
        epochs.insert(provider, progress);
    }
    Ok(epochs)
}

fn load_progress(
    conn: &Connection,
    inventory: &SourceInventorySnapshot,
    outbox: &StorageV2OutboxSnapshot,
    reconciliation_sealed: bool,
    read: EpochProgressRead,
) -> Result<HistoryImportProgress> {
    let mut epochs = epoch_progress(conn, read)?;

    let mut providers = Vec::with_capacity(inventory.providers.len());
    let mut acknowledged_source_bytes = 0_u64;
    let mut remaining_source_bytes = 0_u64;
    let mut acknowledged_records = 0_u64;
    let mut remaining_records = 0_u64;
    for source in &inventory.providers {
        let epoch = epochs.remove(&source.provider).unwrap_or_default();
        let unit = provider_progress_unit(&source.provider);
        let (
            observed_units,
            acknowledged_units,
            remaining_units,
            exact_total,
            inventory_coverage_complete,
        ) = match unit {
            "bytes" => {
                // Inventory and epoch observation happen on independent ticks.
                // Never let an older inventory truncate newer durable work.
                let observed = source.source_bytes.max(epoch.observed_units);
                let acknowledged = epoch.acknowledged_units.min(observed);
                let remaining = observed.saturating_sub(acknowledged);
                let exact =
                    inventory.scan_error_count == 0 && source.source_bytes >= epoch.observed_units;
                acknowledged_source_bytes = acknowledged_source_bytes.saturating_add(acknowledged);
                remaining_source_bytes = remaining_source_bytes.saturating_add(remaining);
                (
                    observed,
                    acknowledged,
                    remaining,
                    exact,
                    reconciliation_sealed,
                )
            }
            "records" => {
                acknowledged_records =
                    acknowledged_records.saturating_add(epoch.acknowledged_units);
                remaining_records = remaining_records.saturating_add(epoch.remaining_units);
                (
                    epoch.observed_units,
                    epoch.acknowledged_units,
                    epoch.remaining_units,
                    false,
                    reconciliation_sealed,
                )
            }
            _ => (
                epoch.observed_units,
                epoch.acknowledged_units,
                epoch.remaining_units,
                false,
                false,
            ),
        };
        providers.push(ProviderHistoryProgress {
            provider: source.provider.clone(),
            unit: unit.to_string(),
            inventory_source_count: source.source_count,
            inventory_source_bytes: source.source_bytes,
            tracked_source_count: epoch.tracked_source_count,
            complete_source_count: epoch.complete_source_count,
            observed_units,
            acknowledged_units,
            remaining_units,
            exact_total,
            inventory_coverage_complete,
        });
    }
    // A watcher can observe and fully receipt a brand-new provider/source
    // after the last inventory scan. Keep that durable evidence visible rather
    // than dropping epoch providers until the next reconciliation inventory.
    for (provider, epoch) in epochs {
        let unit = provider_progress_unit(&provider);
        match unit {
            "bytes" => {
                acknowledged_source_bytes =
                    acknowledged_source_bytes.saturating_add(epoch.acknowledged_units);
                remaining_source_bytes =
                    remaining_source_bytes.saturating_add(epoch.remaining_units);
            }
            "records" => {
                acknowledged_records =
                    acknowledged_records.saturating_add(epoch.acknowledged_units);
                remaining_records = remaining_records.saturating_add(epoch.remaining_units);
            }
            _ => {}
        }
        providers.push(ProviderHistoryProgress {
            provider,
            unit: unit.to_string(),
            inventory_source_count: 0,
            inventory_source_bytes: 0,
            tracked_source_count: epoch.tracked_source_count,
            complete_source_count: epoch.complete_source_count,
            observed_units: epoch.observed_units,
            acknowledged_units: epoch.acknowledged_units,
            remaining_units: epoch.remaining_units,
            exact_total: false,
            inventory_coverage_complete: reconciliation_sealed && unit != "unknown",
        });
    }
    providers.sort_by(|left, right| left.provider.cmp(&right.provider));

    Ok(HistoryImportProgress {
        acknowledged_source_bytes,
        remaining_source_bytes,
        acknowledged_records,
        remaining_records,
        pending_outbox_count: outbox.pending_count,
        pending_outbox_bytes: outbox.pending_bytes,
        blocked_source_count: outbox.blocked_source_count,
        blocked_bytes: outbox.blocked_bytes,
        latest_block_kind: outbox.latest_block_kind.clone(),
        providers,
    })
}

pub fn abandon_open_reconciliation(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE history_reconciliation
         SET open_attempt_id = NULL,
             open_inventory_generation = NULL,
             open_content_sha256 = NULL,
             open_discovered_source_count = NULL,
             open_scan_error_count = NULL,
             open_started_at = NULL
         WHERE singleton_id = 1",
        [],
    )?;
    Ok(())
}

pub fn begin_reconciliation(
    conn: &mut Connection,
    inventory: &SourceInventorySnapshot,
) -> Result<Option<HistoryReconciliationAttempt>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO history_reconciliation (singleton_id) VALUES (1)
         ON CONFLICT(singleton_id) DO NOTHING",
        [],
    )?;
    let prior_ids: (Option<i64>, Option<i64>) = tx.query_row(
        "SELECT open_attempt_id, sealed_attempt_id
         FROM history_reconciliation WHERE singleton_id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let next_id = prior_ids
        .0
        .unwrap_or(0)
        .max(prior_ids.1.unwrap_or(0))
        .saturating_add(1);
    let sealed_matches: bool = tx.query_row(
        "SELECT COALESCE(sealed_inventory_generation = ?1
                         AND sealed_content_sha256 = ?2, 0)
         FROM history_reconciliation WHERE singleton_id = 1",
        params![inventory.generation, inventory.content_sha256],
        |row| row.get(0),
    )?;
    if inventory.scan_error_count > 0 {
        tx.execute(
            "UPDATE history_reconciliation
             SET open_attempt_id = NULL,
                 open_inventory_generation = NULL,
                 open_content_sha256 = NULL,
                 open_discovered_source_count = NULL,
                 open_scan_error_count = NULL,
                 open_started_at = NULL,
                 sealed_attempt_id = NULL,
                 sealed_inventory_generation = NULL,
                 sealed_content_sha256 = NULL,
                 sealed_at = NULL
             WHERE singleton_id = 1",
            [],
        )?;
        tx.commit()?;
        return Ok(None);
    }
    tx.execute(
        "UPDATE history_reconciliation
         SET open_attempt_id = ?1,
             open_inventory_generation = ?2,
             open_content_sha256 = ?3,
             open_discovered_source_count = ?4,
             open_scan_error_count = 0,
             open_started_at = ?5,
             sealed_attempt_id = CASE WHEN ?6 THEN sealed_attempt_id ELSE NULL END,
             sealed_inventory_generation = CASE WHEN ?6 THEN sealed_inventory_generation ELSE NULL END,
             sealed_content_sha256 = CASE WHEN ?6 THEN sealed_content_sha256 ELSE NULL END,
             sealed_at = CASE WHEN ?6 THEN sealed_at ELSE NULL END
         WHERE singleton_id = 1",
        params![
            next_id,
            inventory.generation,
            inventory.content_sha256,
            inventory.source_count,
            chrono::Utc::now().to_rfc3339(),
            sealed_matches,
        ],
    )?;
    tx.commit()?;
    Ok(Some(HistoryReconciliationAttempt {
        attempt_id: next_id.max(0) as u64,
        inventory_generation: inventory.generation,
        content_sha256: inventory.content_sha256.clone(),
        discovered_source_count: inventory.source_count,
    }))
}

pub fn try_seal_reconciliation(conn: &mut Connection, attempt_id: u64) -> Result<bool> {
    let attempt_id = i64::try_from(attempt_id)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let open: Option<(i64, String, i64)> = tx
        .query_row(
            "SELECT open_inventory_generation, open_content_sha256, open_scan_error_count
             FROM history_reconciliation
             WHERE singleton_id = 1 AND open_attempt_id = ?1",
            [attempt_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((generation, content_sha256, scan_error_count)) = open else {
        return Ok(false);
    };
    let inventory_matches: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM source_inventory
             WHERE singleton_id = 1 AND generation = ?1
               AND content_sha256 = ?2 AND scan_error_count = 0
         )",
        params![generation, content_sha256],
        |row| row.get(0),
    )?;
    if scan_error_count != 0 || !inventory_matches {
        return Ok(false);
    }
    let pending_envelopes: i64 =
        tx.query_row("SELECT COUNT(*) FROM pending_source_envelope", [], |row| {
            row.get(0)
        })?;
    let lagging_epochs: i64 = tx.query_row(
        "SELECT COUNT(*)
         FROM source_epoch_registry AS epoch
         LEFT JOIN source_epoch_lane_state AS lane
           ON lane.source_epoch = epoch.source_epoch AND lane.lane = 'durable'
         WHERE epoch.ended_at IS NULL
           AND COALESCE(lane.last_position, 0) < epoch.max_observed_len",
        [],
        |row| row.get(0),
    )?;
    if pending_envelopes > 0 || lagging_epochs > 0 {
        return Ok(false);
    }
    tx.execute(
        "UPDATE history_reconciliation
         SET sealed_attempt_id = open_attempt_id,
             sealed_inventory_generation = open_inventory_generation,
             sealed_content_sha256 = open_content_sha256,
             sealed_at = ?2,
             open_attempt_id = NULL,
             open_inventory_generation = NULL,
             open_content_sha256 = NULL,
             open_discovered_source_count = NULL,
             open_scan_error_count = NULL,
             open_started_at = NULL
         WHERE singleton_id = 1 AND open_attempt_id = ?1",
        params![attempt_id, chrono::Utc::now().to_rfc3339()],
    )?;
    tx.commit()?;
    Ok(true)
}

fn reconciliation_sealed(conn: &Connection, inventory: &SourceInventorySnapshot) -> Result<bool> {
    let sealed = conn
        .query_row(
            "SELECT sealed_inventory_generation = ?1 AND sealed_content_sha256 = ?2
             FROM history_reconciliation
             WHERE singleton_id = 1 AND sealed_attempt_id IS NOT NULL",
            params![inventory.generation, inventory.content_sha256],
            |row| row.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false);
    Ok(sealed && inventory.scan_error_count == 0)
}

fn provider_progress_unit(provider: &str) -> &'static str {
    match provider {
        "claude" | "codex" | "antigravity" | "gemini" | "cursor_acp" | "omp" | "pi" => "bytes",
        "cursor" | "grok" | "opencode" => "records",
        _ => "unknown",
    }
}

pub fn persist_inventory(
    conn: &Connection,
    mut observation: SourceInventoryObservation,
) -> Result<SourceInventorySnapshot> {
    observation
        .providers
        .sort_by(|left, right| left.provider.cmp(&right.provider));
    let content_sha256 = content_digest(&observation)?;
    let previous: Option<(u64, String)> = conn
        .query_row(
            "SELECT generation, content_sha256 FROM source_inventory WHERE singleton_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let generation = match previous {
        Some((generation, digest)) if digest == content_sha256 => generation,
        Some((generation, _)) => generation.saturating_add(1),
        None => 1,
    };
    let providers_json = serde_json::to_string(&observation.providers)?;
    conn.execute(
        "INSERT INTO source_inventory (
            singleton_id, schema_version, generation, content_sha256,
            observed_at, scan_duration_ms, scan_error_count, source_count,
            source_bytes, wal_bytes, footprint_bytes, providers_json
         ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(singleton_id) DO UPDATE SET
            schema_version = excluded.schema_version,
            generation = excluded.generation,
            content_sha256 = excluded.content_sha256,
            observed_at = excluded.observed_at,
            scan_duration_ms = excluded.scan_duration_ms,
            scan_error_count = excluded.scan_error_count,
            source_count = excluded.source_count,
            source_bytes = excluded.source_bytes,
            wal_bytes = excluded.wal_bytes,
            footprint_bytes = excluded.footprint_bytes,
            providers_json = excluded.providers_json",
        params![
            INVENTORY_SCHEMA_VERSION,
            generation,
            content_sha256,
            observation.observed_at,
            observation.scan_duration_ms,
            observation.scan_error_count,
            observation.source_count,
            observation.source_bytes,
            observation.wal_bytes,
            observation.footprint_bytes,
            providers_json,
        ],
    )?;
    Ok(load_inventory(conn)?.expect("persisted source inventory must be readable"))
}

pub fn load_inventory(conn: &Connection) -> Result<Option<SourceInventorySnapshot>> {
    let row: Option<(
        u8,
        u64,
        String,
        String,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        String,
    )> = conn
        .query_row(
            "SELECT schema_version, generation, content_sha256, observed_at,
                    scan_duration_ms, scan_error_count, source_count,
                    source_bytes, wal_bytes, footprint_bytes, providers_json
             FROM source_inventory WHERE singleton_id = 1",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                ))
            },
        )
        .optional()?;
    row.map(
        |(
            schema_version,
            generation,
            content_sha256,
            observed_at,
            scan_duration_ms,
            scan_error_count,
            source_count,
            source_bytes,
            wal_bytes,
            footprint_bytes,
            providers_json,
        )| {
            Ok(SourceInventorySnapshot {
                schema_version,
                generation,
                content_sha256,
                observed_at,
                scan_duration_ms,
                scan_error_count,
                source_count,
                source_bytes,
                wal_bytes,
                footprint_bytes,
                providers: serde_json::from_str(&providers_json)?,
            })
        },
    )
    .transpose()
}

fn content_digest(observation: &SourceInventoryObservation) -> Result<String> {
    #[derive(Serialize)]
    struct Content<'a> {
        scan_error_count: u64,
        source_count: u64,
        source_bytes: u64,
        providers: Vec<StableProvider<'a>>,
    }

    #[derive(Serialize)]
    struct StableProvider<'a> {
        provider: &'a str,
        source_count: u64,
        source_bytes: u64,
    }

    let bytes = serde_json::to_vec(&Content {
        scan_error_count: observation.scan_error_count,
        source_count: observation.source_count,
        source_bytes: observation.source_bytes,
        providers: observation
            .providers
            .iter()
            .map(|provider| StableProvider {
                provider: &provider.provider,
                source_count: provider.source_count,
                source_bytes: provider.source_bytes,
            })
            .collect(),
    })?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::db;

    fn observation(source_count: u64, observed_at: &str) -> SourceInventoryObservation {
        SourceInventoryObservation {
            observed_at: observed_at.to_string(),
            scan_duration_ms: 12,
            scan_error_count: 0,
            source_count,
            source_bytes: source_count * 100,
            wal_bytes: 0,
            footprint_bytes: source_count * 100,
            providers: vec![ProviderSourceInventory {
                provider: "claude".to_string(),
                source_count,
                source_bytes: source_count * 100,
                wal_bytes: 0,
                footprint_bytes: source_count * 100,
                oldest_modified_at_ms: Some(1),
                newest_modified_at_ms: Some(2),
            }],
        }
    }

    #[test]
    fn unchanged_content_keeps_generation_but_refreshes_observation() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = db::open_db(Some(tmp.path())).unwrap();
        let first = persist_inventory(&conn, observation(2, "2026-07-20T10:00:00Z")).unwrap();
        let second = persist_inventory(&conn, observation(2, "2026-07-20T10:05:00Z")).unwrap();
        assert_eq!(first.generation, 1);
        assert_eq!(second.generation, 1);
        assert_eq!(second.observed_at, "2026-07-20T10:05:00Z");
    }

    #[test]
    fn changed_content_advances_generation() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = db::open_db(Some(tmp.path())).unwrap();
        persist_inventory(&conn, observation(2, "2026-07-20T10:00:00Z")).unwrap();
        let changed = persist_inventory(&conn, observation(3, "2026-07-20T10:01:00Z")).unwrap();
        assert_eq!(changed.generation, 2);
    }

    #[test]
    fn volatile_wal_bytes_do_not_advance_generation_and_survive_restart() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = db::open_db(Some(tmp.path())).unwrap();
        let mut first = observation(2, "2026-07-20T10:00:00Z");
        first.wal_bytes = 50;
        first.footprint_bytes += 50;
        first.providers[0].wal_bytes = 50;
        first.providers[0].footprint_bytes += 50;
        persist_inventory(&conn, first).unwrap();

        let mut second = observation(2, "2026-07-20T10:05:00Z");
        second.wal_bytes = 500;
        second.footprint_bytes += 500;
        second.providers[0].wal_bytes = 500;
        second.providers[0].footprint_bytes += 500;
        let updated = persist_inventory(&conn, second).unwrap();
        assert_eq!(updated.generation, 1);
        assert_eq!(updated.wal_bytes, 500);
        drop(conn);

        let reopened = db::open_connection(tmp.path()).unwrap();
        let loaded = HistoryImportSnapshot::load(&reopened, &StorageV2OutboxSnapshot::default());
        assert_eq!(loaded.state, "importing");
        assert_eq!(loaded.inventory.unwrap().wal_bytes, 500);
    }

    #[test]
    fn progress_uses_bytes_for_files_and_records_for_sqlite_without_fake_percent() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = db::open_db(Some(tmp.path())).unwrap();
        persist_inventory(
            &conn,
            SourceInventoryObservation {
                observed_at: "2026-07-20T10:00:00Z".to_string(),
                scan_duration_ms: 1,
                scan_error_count: 0,
                source_count: 2,
                source_bytes: 6_000,
                wal_bytes: 0,
                footprint_bytes: 6_000,
                providers: vec![
                    ProviderSourceInventory {
                        provider: "codex".to_string(),
                        source_count: 1,
                        source_bytes: 1_000,
                        wal_bytes: 0,
                        footprint_bytes: 1_000,
                        oldest_modified_at_ms: None,
                        newest_modified_at_ms: None,
                    },
                    ProviderSourceInventory {
                        provider: "opencode".to_string(),
                        source_count: 1,
                        source_bytes: 5_000,
                        wal_bytes: 0,
                        footprint_bytes: 5_000,
                        oldest_modified_at_ms: None,
                        newest_modified_at_ms: None,
                    },
                ],
            },
        )
        .unwrap();
        for (epoch, provider, max_len, position) in [
            ("epoch-codex", "codex", 800_i64, 600_i64),
            ("epoch-opencode-a", "opencode", 10, 7),
            ("epoch-opencode-b", "opencode", 20, 20),
        ] {
            conn.execute(
                "INSERT INTO source_epoch_registry (
                    source_epoch, provider, opaque_source_id, file_incarnation,
                    predecessor_epoch, start_reason, max_observed_len, source_revision,
                    bound_session_id, created_at, updated_at, ended_at, end_reason
                 ) VALUES (?1, ?2, ?3, 'incarnation', NULL, 'initial', ?4, NULL,
                           NULL, '2026-07-20T10:00:00Z', '2026-07-20T10:00:00Z', NULL, NULL)",
                params![epoch, provider, format!("opaque-{epoch}"), max_len],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO source_epoch_lane_state (source_epoch, lane, last_position, updated_at)
                 VALUES (?1, 'durable', ?2, '2026-07-20T10:00:00Z')",
                params![epoch, position],
            )
            .unwrap();
        }

        let snapshot = HistoryImportSnapshot::load(&conn, &StorageV2OutboxSnapshot::default());
        assert_eq!(snapshot.state, "importing");
        let progress = snapshot.progress.unwrap();
        assert_eq!(progress.acknowledged_source_bytes, 600);
        assert_eq!(progress.remaining_source_bytes, 400);
        assert_eq!(progress.acknowledged_records, 27);
        assert_eq!(progress.remaining_records, 3);
        assert_eq!(progress.providers[0].unit, "bytes");
        assert!(progress.providers[0].exact_total);
        assert!(!progress.providers[0].inventory_coverage_complete);
        assert_eq!(progress.providers[0].observed_units, 1_000);
        assert_eq!(progress.providers[1].unit, "records");
        assert!(!progress.providers[1].exact_total);
        assert!(!progress.providers[1].inventory_coverage_complete);
        assert_eq!(progress.providers[1].tracked_source_count, 2);
        assert_eq!(progress.providers[1].complete_source_count, 1);

        let encoded = serde_json::to_string(&progress).unwrap();
        assert!(!encoded.contains("opaque-"));
        assert!(!encoded.contains("path"));
        assert!(!encoded.contains("percent"));
    }

    #[test]
    fn sqlite_inventory_without_epochs_remains_importing_without_claiming_zero_is_complete() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = db::open_db(Some(tmp.path())).unwrap();
        persist_inventory(
            &conn,
            SourceInventoryObservation {
                observed_at: "2026-07-20T10:00:00Z".to_string(),
                scan_duration_ms: 1,
                scan_error_count: 0,
                source_count: 1,
                source_bytes: 5_000,
                wal_bytes: 100,
                footprint_bytes: 5_100,
                providers: vec![ProviderSourceInventory {
                    provider: "cursor".to_string(),
                    source_count: 1,
                    source_bytes: 5_000,
                    wal_bytes: 100,
                    footprint_bytes: 5_100,
                    oldest_modified_at_ms: None,
                    newest_modified_at_ms: None,
                }],
            },
        )
        .unwrap();

        let snapshot = HistoryImportSnapshot::load(&conn, &StorageV2OutboxSnapshot::default());
        assert_eq!(snapshot.state, "importing");
        let provider = &snapshot.progress.unwrap().providers[0];
        assert_eq!(provider.observed_units, 0);
        assert_eq!(provider.remaining_units, 0);
        assert_eq!(provider.tracked_source_count, 0);
        assert!(!provider.exact_total);
        assert!(!provider.inventory_coverage_complete);
    }

    #[test]
    fn newer_epoch_than_inventory_never_reports_an_exact_zero_remainder() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = db::open_db(Some(tmp.path())).unwrap();
        persist_inventory(&conn, observation(1, "2026-07-20T10:00:00Z")).unwrap();
        conn.execute(
            "INSERT INTO source_epoch_registry (
                source_epoch, provider, opaque_source_id, file_incarnation,
                predecessor_epoch, start_reason, max_observed_len, source_revision,
                bound_session_id, created_at, updated_at, ended_at, end_reason
             ) VALUES ('epoch-newer', 'claude', 'opaque-newer', 'incarnation', NULL,
                       'initial', 150, NULL, NULL, '2026-07-20T10:01:00Z',
                       '2026-07-20T10:01:00Z', NULL, NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO source_epoch_lane_state (source_epoch, lane, last_position, updated_at)
             VALUES ('epoch-newer', 'durable', 100, '2026-07-20T10:01:00Z')",
            [],
        )
        .unwrap();

        let snapshot = HistoryImportSnapshot::load(&conn, &StorageV2OutboxSnapshot::default());
        assert_eq!(snapshot.state, "importing");
        let provider = &snapshot.progress.unwrap().providers[0];
        assert_eq!(provider.inventory_source_bytes, 100);
        assert_eq!(provider.observed_units, 150);
        assert_eq!(provider.acknowledged_units, 100);
        assert_eq!(provider.remaining_units, 50);
        assert!(!provider.exact_total);
        assert!(!provider.inventory_coverage_complete);
    }

    #[test]
    fn durable_seal_promotes_record_coverage_and_current_across_restart() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut conn = db::open_db(Some(tmp.path())).unwrap();
        let inventory = persist_inventory(
            &conn,
            SourceInventoryObservation {
                observed_at: "2026-07-20T10:00:00Z".to_string(),
                scan_duration_ms: 1,
                scan_error_count: 0,
                source_count: 1,
                source_bytes: 5_000,
                wal_bytes: 0,
                footprint_bytes: 5_000,
                providers: vec![ProviderSourceInventory {
                    provider: "opencode".to_string(),
                    source_count: 1,
                    source_bytes: 5_000,
                    wal_bytes: 0,
                    footprint_bytes: 5_000,
                    oldest_modified_at_ms: None,
                    newest_modified_at_ms: None,
                }],
            },
        )
        .unwrap();
        conn.execute(
            "INSERT INTO source_epoch_registry (
                source_epoch, provider, opaque_source_id, file_incarnation,
                predecessor_epoch, start_reason, max_observed_len, source_revision,
                bound_session_id, created_at, updated_at, ended_at, end_reason
             ) VALUES ('epoch-records', 'opencode', 'opaque-records', 'incarnation', NULL,
                       'initial', 10, NULL, NULL, '2026-07-20T10:00:00Z',
                       '2026-07-20T10:00:00Z', NULL, NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO source_epoch_lane_state (source_epoch, lane, last_position, updated_at)
             VALUES ('epoch-records', 'durable', 10, '2026-07-20T10:00:00Z')",
            [],
        )
        .unwrap();

        let before = HistoryImportSnapshot::load(&conn, &StorageV2OutboxSnapshot::default());
        assert_eq!(before.state, "importing");
        assert!(!before.progress.unwrap().providers[0].inventory_coverage_complete);

        let attempt = begin_reconciliation(&mut conn, &inventory)
            .unwrap()
            .unwrap();
        assert!(try_seal_reconciliation(&mut conn, attempt.attempt_id).unwrap());
        let sealed = HistoryImportSnapshot::load(&conn, &StorageV2OutboxSnapshot::default());
        assert_eq!(sealed.state, "current");
        let sealed_provider = &sealed.progress.unwrap().providers[0];
        assert!(!sealed_provider.exact_total);
        assert!(sealed_provider.inventory_coverage_complete);

        conn.execute(
            "INSERT INTO source_epoch_registry (
                source_epoch, provider, opaque_source_id, file_incarnation,
                predecessor_epoch, start_reason, max_observed_len, source_revision,
                bound_session_id, created_at, updated_at, ended_at, end_reason
             ) VALUES ('epoch-live-delta', 'cursor', 'opaque-live-delta', 'incarnation', NULL,
                       'initial', 2, NULL, NULL, '2026-07-20T10:01:00Z',
                       '2026-07-20T10:01:00Z', NULL, NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO source_epoch_lane_state (source_epoch, lane, last_position, updated_at)
             VALUES ('epoch-live-delta', 'durable', 2, '2026-07-20T10:01:00Z')",
            [],
        )
        .unwrap();
        let with_live_delta =
            HistoryImportSnapshot::load(&conn, &StorageV2OutboxSnapshot::default());
        assert_eq!(with_live_delta.state, "current");
        let progress = with_live_delta.progress.unwrap();
        assert_eq!(progress.providers.len(), 2);
        assert_eq!(progress.providers[0].provider, "cursor");
        assert_eq!(progress.providers[0].inventory_source_count, 0);
        assert!(progress.providers[0].inventory_coverage_complete);
        drop(conn);

        let reopened = db::open_connection(tmp.path()).unwrap();
        let restarted = HistoryImportSnapshot::load(&reopened, &StorageV2OutboxSnapshot::default());
        assert_eq!(restarted.state, "current");
    }

    #[test]
    fn lagging_epoch_blocks_seal_and_startup_abandons_only_open_attempt() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut conn = db::open_db(Some(tmp.path())).unwrap();
        let inventory = persist_inventory(&conn, observation(1, "2026-07-20T10:00:00Z")).unwrap();
        conn.execute(
            "INSERT INTO source_epoch_registry (
                source_epoch, provider, opaque_source_id, file_incarnation,
                predecessor_epoch, start_reason, max_observed_len, source_revision,
                bound_session_id, created_at, updated_at, ended_at, end_reason
             ) VALUES ('epoch-lag', 'claude', 'opaque-lag', 'incarnation', NULL,
                       'initial', 100, NULL, NULL, '2026-07-20T10:00:00Z',
                       '2026-07-20T10:00:00Z', NULL, NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO source_epoch_lane_state (source_epoch, lane, last_position, updated_at)
             VALUES ('epoch-lag', 'durable', 90, '2026-07-20T10:00:00Z')",
            [],
        )
        .unwrap();
        let first = begin_reconciliation(&mut conn, &inventory)
            .unwrap()
            .unwrap();
        assert!(!try_seal_reconciliation(&mut conn, first.attempt_id).unwrap());
        abandon_open_reconciliation(&conn).unwrap();
        assert!(!reconciliation_sealed(&conn, &inventory).unwrap());

        conn.execute(
            "UPDATE source_epoch_lane_state SET last_position = 100
             WHERE source_epoch = 'epoch-lag' AND lane = 'durable'",
            [],
        )
        .unwrap();
        let second = begin_reconciliation(&mut conn, &inventory)
            .unwrap()
            .unwrap();
        assert!(try_seal_reconciliation(&mut conn, second.attempt_id).unwrap());
        let verify = begin_reconciliation(&mut conn, &inventory)
            .unwrap()
            .unwrap();
        abandon_open_reconciliation(&conn).unwrap();
        assert!(reconciliation_sealed(&conn, &inventory).unwrap());
        assert_ne!(verify.attempt_id, second.attempt_id);

        let mut errored = observation(1, "2026-07-20T10:05:00Z");
        errored.scan_error_count = 1;
        let errored_inventory = persist_inventory(&conn, errored).unwrap();
        assert!(begin_reconciliation(&mut conn, &errored_inventory)
            .unwrap()
            .is_none());
        assert!(!reconciliation_sealed(&conn, &errored_inventory).unwrap());
    }

    #[test]
    fn runtime_state_preserves_block_pause_and_offline_precedence() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = db::open_db(Some(tmp.path())).unwrap();
        persist_inventory(&conn, observation(1, "2026-07-20T10:00:00Z")).unwrap();
        let mut snapshot = HistoryImportSnapshot::load(
            &conn,
            &StorageV2OutboxSnapshot {
                blocked_source_count: 1,
                blocked_bytes: 10,
                latest_block_kind: Some("source_epoch_conflict".to_string()),
                ..StorageV2OutboxSnapshot::default()
            },
        );
        snapshot.apply_runtime_state(true, true, true);
        assert_eq!(snapshot.state, "blocked_source");

        let mut snapshot = HistoryImportSnapshot::load(&conn, &StorageV2OutboxSnapshot::default());
        snapshot.apply_runtime_state(false, true, true);
        assert_eq!(snapshot.state, "paused");
        snapshot.apply_runtime_state(true, false, true);
        assert_eq!(snapshot.state, "offline");
    }

    #[test]
    fn omp_and_pi_use_byte_units_and_seal_to_current() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut conn = db::open_db(Some(tmp.path())).unwrap();
        let inventory = persist_inventory(
            &conn,
            SourceInventoryObservation {
                observed_at: "2026-12-07T10:00:00Z".to_string(),
                scan_duration_ms: 1,
                scan_error_count: 0,
                source_count: 2,
                source_bytes: 1_500,
                wal_bytes: 0,
                footprint_bytes: 1_500,
                providers: vec![
                    ProviderSourceInventory {
                        provider: "omp".to_string(),
                        source_count: 1,
                        source_bytes: 1_000,
                        wal_bytes: 0,
                        footprint_bytes: 1_000,
                        oldest_modified_at_ms: None,
                        newest_modified_at_ms: None,
                    },
                    ProviderSourceInventory {
                        provider: "pi".to_string(),
                        source_count: 1,
                        source_bytes: 500,
                        wal_bytes: 0,
                        footprint_bytes: 500,
                        oldest_modified_at_ms: None,
                        newest_modified_at_ms: None,
                    },
                ],
            },
        )
        .unwrap();
        for (epoch, provider, size) in
            [("epoch-omp", "omp", 1_000_i64), ("epoch-pi", "pi", 500_i64)]
        {
            conn.execute(
                "INSERT INTO source_epoch_registry (
                    source_epoch, provider, opaque_source_id, file_incarnation,
                    predecessor_epoch, start_reason, max_observed_len, source_revision,
                    bound_session_id, created_at, updated_at, ended_at, end_reason
                 ) VALUES (?1, ?2, ?3, 'incarnation', NULL, 'initial', ?4, NULL,
                           NULL, '2026-12-07T10:00:00Z', '2026-12-07T10:00:00Z', NULL, NULL)",
                params![epoch, provider, format!("opaque-{epoch}"), size],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO source_epoch_lane_state (source_epoch, lane, last_position, updated_at)
                 VALUES (?1, 'durable', ?2, '2026-12-07T10:00:00Z')",
                params![epoch, size],
            )
            .unwrap();
        }

        let attempt = begin_reconciliation(&mut conn, &inventory)
            .unwrap()
            .unwrap();
        assert!(try_seal_reconciliation(&mut conn, attempt.attempt_id).unwrap());

        let snapshot = HistoryImportSnapshot::load(&conn, &StorageV2OutboxSnapshot::default());
        assert_eq!(snapshot.state, "current");
        let progress = snapshot.progress.unwrap();
        assert_eq!(progress.acknowledged_source_bytes, 1_500);
        assert_eq!(progress.remaining_source_bytes, 0);
        assert_eq!(progress.providers.len(), 2);
        for provider in &progress.providers {
            assert_eq!(provider.unit, "bytes");
            assert_eq!(provider.remaining_units, 0);
            assert!(provider.inventory_coverage_complete);
        }
    }
}
