#![recursion_limit = "256"]

//! `longhouse-catalogd` library exports for in-process embedding (Phase 3 `longhouse-runtime`)
//! and standalone CLI execution (`longhouse-catalogd --reader` / `--writer`).
//!
//! Design rules this crate exists to hold (the reasons the catalog is a separate
//! process with a small database):
//!
//! - One process owns every catalog SQLite connection, migration and WAL
//!   recovery. Its RPC is typed product operations, never SQL, and nothing else
//!   opens the catalog. Embedding it in the API process was rejected: a native
//!   `_sqlite3` crash has been observed, and remote control must survive a
//!   storage-engine failure. If the RPC budget is ever disproven, optimize the
//!   transport before collapsing the failure domains. When catalogd is down,
//!   terminal and control transports keep running and catalog calls return
//!   `catalog_unavailable`; they never fall back to another database.
//! - The catalog holds no raw provider JSON, transcript text or BLOBs, no row
//!   per source line or event, and no FTS content or vectors. Raw provider
//!   records live once in immutable raw objects; render objects, search,
//!   embeddings, summaries and worklog indexes are derived and rebuildable.
//!   (The design exists because one 138 GB mutable database serving raw history,
//!   operational state, projections, repair and search at once gave a one-row
//!   read a 503 behind a single read slot and a 511 KB worklog read six
//!   seconds.)
//! - Ingest is acknowledged only after the immutable bytes and their catalog
//!   receipt are both durable. Rename then manifest commit are not one
//!   transaction: a retry after the rename reuses the same object and completes
//!   registration. Until acknowledgement the provider log is the retry source,
//!   so there is no server-side durable request queue (Kafka, Redis or a generic
//!   job system were rejected: the Machine Agent already retains unacknowledged
//!   ranges, and another queue adds recovery states without removing a source of
//!   truth).
//! - Raw durability does not depend on rendering: a receipt can say
//!   `raw_state=durable` with `render_state=pending|failed`, media state is
//!   reported separately, and an exact retry returns the original receipt.
//! - Within a source epoch, accepted ranges are non-overlapping and monotonic
//!   apart from an exact retry. The same range with different record hashes, or
//!   a conflicting partial overlap, is `source_epoch_conflict`; rotation,
//!   truncation, rewrite or path reuse starts a new epoch and never reuses the
//!   old offset namespace. A session tombstone rejects every envelope for that
//!   session with `session_deleted`, so a Machine Agent retry cannot resurrect
//!   it. The envelope identity excludes parser revision, clocks, retry time,
//!   compression and object path; the byte contract is frozen by
//!   `schemas/storage-v2-contract-vectors.json`.
//! - Hot product state (login, timeline, launch, send, interrupt, heartbeat,
//!   readiness) never waits on archive reads, search, indexing or repair.
//!   PostgreSQL for hosted tenants and sealing history into SQLite shards were
//!   rejected (two persistence topologies and no fix for raw duplication; shard
//!   routing and a larger corruption surface). Reconsider Postgres only for
//!   multiple API replicas or measured catalog write contention.

pub mod backup;
pub mod dispatch;
pub mod dispatch_accounts;
pub mod dispatch_console;
pub mod dispatch_control_ops;
pub mod dispatch_directed_prefs;
pub mod dispatch_heartbeat;
pub mod dispatch_inputs;
pub mod dispatch_interactions;
pub mod dispatch_launch_facts;
pub mod dispatch_ops_admin;
pub mod dispatch_raw_commit;
pub mod dispatch_render_repair;
pub mod dispatch_runtime;
pub mod dispatch_session_facts;
pub mod dispatch_session_views;
pub mod dispatch_storage_maint;
pub mod dispatch_storage_writes;
pub mod dispatch_timeline;
pub mod dispatch_title_dep;
pub mod dispatch_visibility_ws;
pub mod dispatch_writer;
pub mod dto;
pub mod events;
pub mod schema;
pub mod store;
pub mod store_accounts;
pub mod store_console;
pub mod store_console_turns;
mod store_shadow_resume;
pub mod store_control;
pub mod store_control_ops;
pub mod store_directed_prefs;
pub mod store_heartbeat;
pub mod store_input_admission;
pub mod store_inputs;
pub mod store_interactions;
pub mod store_launch_facts;
pub mod store_machine_link;
pub mod store_ops_admin;
pub mod store_projectors;
pub mod store_raw_commit;
pub mod store_raw_lineage;
pub mod store_reads_extra;
pub mod store_input_anchors;
pub mod store_render_repair;
pub mod store_runtime;
pub mod store_runtime_interactions;
pub mod store_session_facts;
pub mod store_session_views;
pub mod store_state_writer;
pub mod store_storage_maint;
pub mod store_storage_reads;
pub mod store_storage_writes;
pub mod store_timeline;
pub mod store_title_dep;
pub mod store_transcript;
pub mod store_visibility_ws;
pub mod writer_runtime;
