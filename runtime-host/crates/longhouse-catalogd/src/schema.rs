//! Pure-Rust catalog schema ownership, additive startup migration, and schema-fence helpers.
//!
//! Mirrors `server/zerg/catalogd/schema.py` (schema version 5) so `longhouse-catalogd`
//! and `longhouse-runtime` can initialize and upgrade `longhouse-live.db` without
//! invoking Python/SQLAlchemy.

use chrono::{Duration, Utc};
pub use longhouse_catalog_core::{CATALOG_SCHEMA_GENERATION, CATALOG_SCHEMA_VERSION};
use longhouse_catalog_core::schema_fence::{FenceVerdict, ObservedCatalogMeta, SchemaFenceState};
use longhouse_catalog_core::time::{format_python_utc_iso, format_sqlite_naive_utc};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::collections::HashSet;
use std::path::Path;
use uuid::Uuid;

use crate::store::StoreError;

// Startup trusts this transactionally maintained accounting generation instead of
// rescanning every object: on a 50 GB catalog the rescan made catalogd startup take 78 s
// (a 502 window during reprovision) against about 3 s when the generation matches.
pub const STORAGE_TELEMETRY_ACCOUNTING_GENERATION: &str = "storage-telemetry-v2";
pub const SESSION_RENDER_STATE_GENERATION: &str = "session-render-state-v1";
pub const SUBAGENT_PARENT_GENERATION: &str = "subagent-parent-retired-v1";
pub const HUMAN_ROOT_WORKER_FLAG_GENERATION: &str = "human-root-worker-flag-v1";
pub const VOCABULARY_GENERATION: &str = "turn-step-follow-up-v1";
pub const CONSOLE_DONE_GENERATION: &str = "console-done-v1";
pub const CONSOLE_RUN_ORIGIN_GENERATION: &str = "console-run-origin-v1";
pub const RECEIPT_ORIGIN_GENERATION: &str = "receipt-origin-v1";

/// Indexes removed after installing all current declarations.
/// The single-column retired_at indexes are a planner trap.
///
/// 80% of raw and render object rows are retired and the planner statistics put
/// about 32 rows behind each value, so SQLite used these indexes for
/// `retired_at IS NULL` and walked every live row in the catalog instead of the
/// session's: 125 ms on raw objects and 250 ms on render objects per
/// session-scoped query (0.7 ms and 1.8 ms once dropped). Nothing selects
/// retired rows by time. A session-scoped catalog query must cost what the
/// session costs. Dropping them is not a schema version bump: an older binary
/// that rolls back recreates them itself.
pub const RETIRED_INDEXES: &[&str] = &[
    "ix_raw_objects_retired_at",
    "ix_render_objects_retired_at",
    // Replaced by ordered indexes with the same leading columns. Install
    // replacements first so interrupted upgrades keep indexed lookups.
    "ix_live_session_runs_thread_id",
    "ix_live_console_turns_thread_id",
    "ix_live_console_turns_session_id",
    "ix_session_provider_facts_session_kind_at",
    "ix_live_thread_aliases_thread_kind",
];

pub const RETIRED_TABLES: &[&str] = &[
    "refresh_sessions",
    "runner_health_incidents",
    "runner_jobs",
    "runner_enroll_tokens",
    "runners",
];

pub const RETIRED_FACT_REDUCER_TABLES: &[&str] = &[
    "fact_parity_deltas",
    "fact_conflicts",
    "fact_receipts",
    "fact_heads",
];

const LEGACY_STEP_FACT_KINDS: &[&str] = &["turn.usage", "turn.thinking", "turn.api_error"];
const IN_FLIGHT_TURN_STATES_SQL: &str = "('queued', 'starting', 'active', 'draining')";
const CONSOLE_TURN_ABANDONED_HOURS: i64 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableSpec {
    pub name: &'static str,
    pub create_sql: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexSpec {
    pub table: &'static str,
    pub name: &'static str,
    pub create_sql: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSchemaInit {
    pub catalog_id: String,
    pub schema_version: i64,
    pub commit_seq: i64,
    pub created_at: String,
    pub updated_at: String,
    pub created_fresh: bool,
    pub migrated_from_version: Option<i64>,
    pub added_columns: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DerivedColumn {
    name: String,
    ddl: String,
    unsafe_reason: Option<&'static str>,
}

/// All catalog-owned tables in topological creation order,
/// matching `zerg.catalogd.schema._declared_schema_statements()`.
pub const SCHEMA_TABLES: &[TableSpec] = &[
    TableSpec {
        name: "execution_receipts",
        create_sql: r"CREATE TABLE execution_receipts (
    owner_id INTEGER NOT NULL,
    device_id TEXT NOT NULL,
    journal_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    event_hash TEXT NOT NULL,
    disposition TEXT NOT NULL,
    successor_id TEXT,
    commit_seq TEXT NOT NULL,
    PRIMARY KEY (owner_id, device_id, journal_id, seq)
)",
    },
    TableSpec {
        name: "users",
        create_sql: r"CREATE TABLE users (
	id INTEGER NOT NULL,
	provider VARCHAR(64),
	provider_user_id VARCHAR(255),
	email VARCHAR(320) NOT NULL,
	cp_user_id INTEGER,
	email_verified BOOLEAN DEFAULT 1 NOT NULL,
	is_active BOOLEAN DEFAULT 1 NOT NULL,
	role VARCHAR(32) DEFAULT 'USER' NOT NULL,
	display_name VARCHAR(255),
	avatar_url TEXT,
	prefs JSON,
	context JSON DEFAULT '{}' NOT NULL,
	last_login DATETIME,
	created_at DATETIME,
	updated_at DATETIME,
	PRIMARY KEY (id)
)",
    },
    TableSpec {
        name: "auth_sessions",
        create_sql: r"CREATE TABLE auth_sessions (
	id VARCHAR(36) NOT NULL,
	owner_id INTEGER NOT NULL,
	token_hash VARCHAR(64) NOT NULL,
	kind VARCHAR(16) NOT NULL,
	created_at DATETIME NOT NULL,
	last_used_at DATETIME NOT NULL,
	PRIMARY KEY (id)
)",
    },
    TableSpec {
        name: "device_tokens",
        create_sql: r"CREATE TABLE device_tokens (
	id VARCHAR(36) NOT NULL,
	owner_id INTEGER NOT NULL,
	device_id VARCHAR(255) NOT NULL,
	token_hash VARCHAR(64) NOT NULL,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	last_used_at DATETIME,
	revoked_at DATETIME,
	automation BOOLEAN DEFAULT 0 NOT NULL,
	PRIMARY KEY (id)
)",
    },
    TableSpec {
        name: "notification_client_presence",
        create_sql: r"CREATE TABLE notification_client_presence (
	id INTEGER NOT NULL,
	owner_id INTEGER NOT NULL,
	client_id VARCHAR NOT NULL,
	client_type VARCHAR DEFAULT 'web' NOT NULL,
	visible BOOLEAN DEFAULT 0 NOT NULL,
	route VARCHAR,
	session_id VARCHAR,
	last_seen_at DATETIME NOT NULL,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	PRIMARY KEY (id),
	CONSTRAINT uq_notification_client_presence_owner_client UNIQUE (owner_id, client_id)
)",
    },
    TableSpec {
        name: "notification_events",
        create_sql: r"CREATE TABLE notification_events (
	id VARCHAR(36) NOT NULL,
	owner_id INTEGER NOT NULL,
	session_id VARCHAR(64),
	event_type VARCHAR(64) NOT NULL,
	state_key VARCHAR(255),
	collapse_key VARCHAR(255),
	event_started_at DATETIME NOT NULL,
	eligible_at DATETIME NOT NULL,
	delivered_at DATETIME,
	failed_at DATETIME,
	resolved_at DATETIME,
	dismissed_at DATETIME,
	channel_results JSON,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	PRIMARY KEY (id)
)",
    },
    TableSpec {
        name: "machine_presence",
        create_sql: r"CREATE TABLE machine_presence (
	id INTEGER NOT NULL,
	owner_id INTEGER NOT NULL,
	device_id VARCHAR(255) NOT NULL,
	state VARCHAR(32) NOT NULL,
	source VARCHAR(64) DEFAULT 'unknown' NOT NULL,
	idle_seconds INTEGER,
	measured_at DATETIME NOT NULL,
	received_at DATETIME NOT NULL,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	PRIMARY KEY (id),
	CONSTRAINT uq_live_machine_presence_owner_device UNIQUE (owner_id, device_id)
)",
    },
    TableSpec {
        name: "machine_sleeps",
        create_sql: r"CREATE TABLE machine_sleeps (
	id INTEGER NOT NULL,
	owner_id INTEGER NOT NULL,
	device_id VARCHAR(255) NOT NULL,
	slept_at DATETIME NOT NULL,
	woke_at DATETIME NOT NULL,
	received_at DATETIME NOT NULL,
	PRIMARY KEY (id),
	CONSTRAINT uq_machine_sleeps_owner_device_slept UNIQUE (owner_id, device_id, slept_at)
)",
    },
    TableSpec {
        name: "apns_device_registrations",
        create_sql: r"CREATE TABLE apns_device_registrations (
	id VARCHAR(36) NOT NULL,
	owner_id INTEGER NOT NULL,
	platform VARCHAR(32) DEFAULT 'ios' NOT NULL,
	device_token VARCHAR(255) NOT NULL,
	push_environment VARCHAR(32) DEFAULT 'sandbox' NOT NULL,
	app_build_id VARCHAR(255),
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	last_seen_at DATETIME NOT NULL,
	revoked_at DATETIME,
	PRIMARY KEY (id),
	CONSTRAINT uq_apns_registration_owner_token UNIQUE (owner_id, device_token)
)",
    },
    TableSpec {
        name: "apns_live_activity_registrations",
        create_sql: r"CREATE TABLE apns_live_activity_registrations (
	id VARCHAR(36) NOT NULL,
	owner_id INTEGER NOT NULL,
	session_id VARCHAR(64) NOT NULL,
	activity_id VARCHAR(255) NOT NULL,
	push_token VARCHAR(255) NOT NULL,
	push_environment VARCHAR(32) DEFAULT 'sandbox' NOT NULL,
	app_build_id VARCHAR(255),
	last_state_hash VARCHAR(64),
	last_push_at DATETIME,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	last_seen_at DATETIME NOT NULL,
	ended_at DATETIME,
	PRIMARY KEY (id),
	CONSTRAINT uq_apns_live_activity_owner_activity UNIQUE (owner_id, activity_id),
	CONSTRAINT uq_apns_live_activity_owner_token UNIQUE (owner_id, push_token)
)",
    },
    TableSpec {
        name: "apns_widget_push_states",
        create_sql: r"CREATE TABLE apns_widget_push_states (
	owner_id INTEGER NOT NULL,
	state_hash VARCHAR(64),
	last_push_at DATETIME,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	PRIMARY KEY (owner_id)
)",
    },
    TableSpec {
        name: "live_session_catalog",
        create_sql: r"CREATE TABLE live_session_catalog (
	session_id VARCHAR(36) NOT NULL,
	provider VARCHAR(50) NOT NULL,
	environment VARCHAR(20) NOT NULL,
	project VARCHAR(255),
	device_id VARCHAR(255),
	device_name VARCHAR(255),
	cwd TEXT,
	git_repo VARCHAR(500),
	git_branch VARCHAR(255),
	started_at DATETIME NOT NULL,
	ended_at DATETIME,
	closed_at DATETIME,
	close_reason VARCHAR(32),
	last_activity_at DATETIME,
	user_messages INTEGER DEFAULT 0 NOT NULL,
	assistant_messages INTEGER DEFAULT 0 NOT NULL,
	tool_calls INTEGER DEFAULT 0 NOT NULL,
	summary TEXT,
	summary_title VARCHAR(255),
	anchor_title VARCHAR(255),
	anchor_title_source VARCHAR(16),
	title_retry_at DATETIME,
	title_last_error VARCHAR(128),
	first_user_message_preview TEXT,
	last_visible_text_preview TEXT,
	last_user_message_preview TEXT,
	last_assistant_message_preview TEXT,
	transcript_revision INTEGER DEFAULT 0 NOT NULL,
	summary_revision INTEGER DEFAULT 0 NOT NULL,
	last_console_result_at DATETIME,
	last_console_result_outcome VARCHAR(20),
	last_read_at DATETIME,
	done_at DATETIME,
	last_user_input_at DATETIME,
	primary_thread_id VARCHAR(36),
	notification_muted BOOLEAN DEFAULT 0 NOT NULL,
	origin_kind VARCHAR(64),
	hidden_from_default_timeline INTEGER DEFAULT 0 NOT NULL,
	user_hidden_from_timeline INTEGER DEFAULT 0 NOT NULL,
	user_hidden_at DATETIME,
	launch_actor VARCHAR(32),
	launch_surface VARCHAR(32),
	permission_mode VARCHAR(32) DEFAULT 'bypass' NOT NULL,
	permission_mode_source VARCHAR(32),
	last_attention_push_state VARCHAR(64),
	last_attention_push_at DATETIME,
	last_attention_notification_id VARCHAR(36),
	created_at DATETIME,
	updated_at DATETIME,
	PRIMARY KEY (session_id)
)",
    },
    TableSpec {
        name: "live_timeline_cards",
        create_sql: r"CREATE TABLE live_timeline_cards (
	session_id VARCHAR(36) NOT NULL,
	provider VARCHAR(50) NOT NULL,
	environment VARCHAR(20) NOT NULL,
	project VARCHAR(255),
	device_id VARCHAR(255),
	cwd TEXT,
	started_at DATETIME NOT NULL,
	last_activity_at DATETIME,
	summary_title VARCHAR(255),
	first_user_message_preview TEXT,
	last_visible_text_preview TEXT,
	last_user_message_preview TEXT,
	last_assistant_message_preview TEXT,
	user_messages INTEGER DEFAULT 0 NOT NULL,
	assistant_messages INTEGER DEFAULT 0 NOT NULL,
	tool_calls INTEGER DEFAULT 0 NOT NULL,
	transcript_revision INTEGER DEFAULT 0 NOT NULL,
	archive_state VARCHAR(32) DEFAULT 'current' NOT NULL,
	archive_lag_records INTEGER DEFAULT 0 NOT NULL,
	archive_last_source_offset BIGINT,
	origin_kind VARCHAR(64),
	hidden_from_default_timeline INTEGER DEFAULT 0 NOT NULL,
	user_hidden_from_timeline INTEGER DEFAULT 0 NOT NULL,
	user_hidden_at DATETIME,
	launch_actor VARCHAR(32),
	launch_surface VARCHAR(32),
	derived_state VARCHAR(32) DEFAULT 'unknown' NOT NULL,
	derived_revision VARCHAR(128),
	parser_revision VARCHAR(128) NOT NULL,
	updated_at DATETIME,
	PRIMARY KEY (session_id)
)",
    },
    // Identity model (session, thread, run, connection). A session is product
    // identity (timeline, search, title, archive state). A thread is
    // Longhouse-owned causal continuity that survives provider quit and resume;
    // a subagent is a child thread, not a new session. A run is one provider
    // process invocation, and resuming after a reboot is a new run on the same
    // thread. A connection is Longhouse's control relationship to a run, so a
    // dying bridge flips connection state and never touches thread or session
    // ids. This split exists because one fat session row once carried all of
    // them, and the bugs "managed looks unmanaged", "subagent shadows parent"
    // and "resume creates a new session" all came from that collapse. Product
    // copy says "session"; "thread" and "run" are internal nouns.
    TableSpec {
        name: "live_session_threads",
        create_sql: r"CREATE TABLE live_session_threads (
	id VARCHAR(36) NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	provider VARCHAR(64) NOT NULL,
	device_id VARCHAR(255),
	cwd TEXT,
	provider_config_json TEXT,
	config_updated_at DATETIME,
	parent_thread_id VARCHAR(36),
	parent_session_id VARCHAR(36),
	parent_event_id INTEGER,
	branch_kind VARCHAR(20) DEFAULT 'root' NOT NULL,
	origin_kind VARCHAR(64),
	hidden_from_default_timeline INTEGER DEFAULT 0 NOT NULL,
	is_primary INTEGER DEFAULT 0 NOT NULL,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	PRIMARY KEY (id)
)",
    },
    TableSpec {
        // Aliases are lookup evidence (provider id, Longhouse override id,
        // source path, forked-from id), not identity, and are unique per
        // thread. The one exception is the provider_session_id routing index
        // below.
        name: "live_session_thread_aliases",
        create_sql: r"CREATE TABLE live_session_thread_aliases (
	id INTEGER NOT NULL,
	thread_id VARCHAR(36) NOT NULL,
	provider VARCHAR(64) NOT NULL,
	alias_kind VARCHAR(48) NOT NULL,
	alias_value VARCHAR(1024) NOT NULL,
	first_seen_at DATETIME NOT NULL,
	last_seen_at DATETIME NOT NULL,
	PRIMARY KEY (id),
	CONSTRAINT uq_live_thread_alias UNIQUE (thread_id, provider, alias_kind, alias_value)
)",
    },
    TableSpec {
        // Both boot_id and process_start_time are kept: boot id guards pid reuse
        // across reboots, start time tells processes apart within one boot.
        name: "live_session_runs",
        create_sql: r"CREATE TABLE live_session_runs (
	id VARCHAR(36) NOT NULL,
	thread_id VARCHAR(36) NOT NULL,
	provider VARCHAR(64) NOT NULL,
	host_id VARCHAR(255),
	boot_id VARCHAR(64),
	pid INTEGER,
	process_start_time DATETIME,
	cwd TEXT,
	argv_redacted_json TEXT,
	launch_origin VARCHAR(32) DEFAULT 'longhouse_spawned' NOT NULL,
	started_at DATETIME NOT NULL,
	ended_at DATETIME,
	exit_status VARCHAR(64),
	PRIMARY KEY (id)
)",
    },
    TableSpec {
        // Capabilities are typed boolean columns, not JSON: small, enumerated,
        // queryable and action-critical. `capabilities_extra_json` is
        // diagnostics only. A live process is not proof of control: control
        // comes from `acquisition_kind` plus the lease columns, never from pid
        // liveness or heartbeat freshness alone.
        name: "live_session_connections",
        create_sql: r"CREATE TABLE live_session_connections (
	id INTEGER NOT NULL,
	run_id VARCHAR(36) NOT NULL,
	adapter_connection_id VARCHAR(36),
	lease_generation VARCHAR(36),
	control_plane VARCHAR(32) NOT NULL,
	acquisition_kind VARCHAR(32) NOT NULL,
	state VARCHAR(32) DEFAULT 'attached' NOT NULL,
	external_name VARCHAR(255),
	device_id VARCHAR(255),
	can_send_input INTEGER DEFAULT 0 NOT NULL,
	can_interrupt INTEGER DEFAULT 0 NOT NULL,
	can_terminate INTEGER DEFAULT 0 NOT NULL,
	can_tail_output INTEGER DEFAULT 0 NOT NULL,
	can_resume INTEGER DEFAULT 0 NOT NULL,
	capabilities_extra_json TEXT,
	acquired_at DATETIME NOT NULL,
	released_at DATETIME,
	last_health_at DATETIME,
	control_source VARCHAR(64),
	control_state VARCHAR(32),
	control_observed_at DATETIME,
	control_lease_ttl_ms INTEGER,
	control_terminal_attached INTEGER,
	control_granted_ops_json TEXT,
	control_evidence_hash VARCHAR(64),
	control_valid_until DATETIME,
	PRIMARY KEY (id),
	CONSTRAINT uq_live_connection_run_plane UNIQUE (run_id, control_plane)
)",
    },
    TableSpec {
        name: "live_session_launch_attempts",
        create_sql: r"CREATE TABLE live_session_launch_attempts (
	id INTEGER NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	thread_id VARCHAR(36),
	run_id VARCHAR(36),
	provider VARCHAR(64) NOT NULL,
	host_id VARCHAR(255),
	owner_id INTEGER,
	execution_lifetime VARCHAR(32) DEFAULT 'live_control' NOT NULL,
	client_request_id VARCHAR(64),
	command_id VARCHAR(64),
	launch_fingerprint VARCHAR(64),
	state VARCHAR(32) DEFAULT 'pending' NOT NULL,
	error_code VARCHAR(64),
	error_message TEXT,
	expires_at DATETIME,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	PRIMARY KEY (id)
)",
    },
    TableSpec {
        name: "live_sessions",
        create_sql: r"CREATE TABLE live_sessions (
	session_id VARCHAR(36) NOT NULL,
	owner_id VARCHAR(36),
	provider VARCHAR(50) NOT NULL,
	device_id VARCHAR(255),
	machine_id VARCHAR(255),
	state VARCHAR(32) DEFAULT 'unknown' NOT NULL,
	started_at DATETIME,
	last_seen_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	PRIMARY KEY (session_id)
)",
    },
    TableSpec {
        name: "directed_inputs",
        create_sql: r"CREATE TABLE directed_inputs (
	id INTEGER NOT NULL,
	owner_id INTEGER NOT NULL,
	source_session_id VARCHAR(36) NOT NULL,
	target_session_id VARCHAR(36) NOT NULL,
	body TEXT NOT NULL,
	reply_to_id INTEGER,
	client_request_id VARCHAR(64) NOT NULL,
	input_receipt_id VARCHAR(36),
	created_at DATETIME NOT NULL,
	PRIMARY KEY (id),
	CONSTRAINT uq_directed_inputs_source_request UNIQUE (owner_id, source_session_id, client_request_id)
)",
    },
    TableSpec {
        name: "live_runtime_state",
        create_sql: r"CREATE TABLE live_runtime_state (
	runtime_key VARCHAR(255) NOT NULL,
	session_id CHAR(36),
	thread_id CHAR(36),
	run_id CHAR(36),
	provider VARCHAR(64) NOT NULL,
	device_id VARCHAR(255),
	phase VARCHAR(32) NOT NULL,
	phase_source VARCHAR(32) NOT NULL,
	active_tool VARCHAR(128),
	phase_started_at DATETIME,
	execution_started_at DATETIME,
	last_runtime_signal_at DATETIME,
	last_progress_at DATETIME,
	last_live_at DATETIME,
	last_asserted_at DATETIME,
	timeline_anchor_at DATETIME NOT NULL,
	freshness_expires_at DATETIME,
	terminal_state VARCHAR(32),
	terminal_reason VARCHAR(64),
	terminal_source VARCHAR(64),
	terminal_at DATETIME,
	pending_interaction_id VARCHAR(255),
	pending_interaction_kind VARCHAR(32),
	pending_interaction_opened_at DATETIME,
	pending_interaction_updated_at DATETIME,
	pending_interaction_projection_json JSON,
	pending_interaction_can_respond INTEGER DEFAULT 0 NOT NULL,
	runtime_version INTEGER DEFAULT 0 NOT NULL,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	PRIMARY KEY (runtime_key)
)",
    },
    TableSpec {
        name: "live_interaction_requests",
        create_sql: r"CREATE TABLE live_interaction_requests (
	id VARCHAR(36) NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	runtime_key VARCHAR(255) NOT NULL,
	run_id VARCHAR(36),
	provider VARCHAR(64) NOT NULL,
	request_key VARCHAR(255) NOT NULL,
	provider_request_id VARCHAR(255),
	source VARCHAR(64),
	reply_transport VARCHAR(64),
	kind VARCHAR(64) NOT NULL,
	status VARCHAR(32) NOT NULL,
	can_respond INTEGER DEFAULT 0 NOT NULL,
	request_payload_json JSON,
	projection_json JSON NOT NULL,
	response_payload_json JSON,
	response_text TEXT,
	occurred_at DATETIME NOT NULL,
	last_seen_at DATETIME NOT NULL,
	resolved_at DATETIME,
	expires_at DATETIME,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	PRIMARY KEY (id)
)",
    },
    TableSpec {
        name: "live_control_leases",
        create_sql: r"CREATE TABLE live_control_leases (
	id INTEGER NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	provider VARCHAR(50) NOT NULL,
	device_id VARCHAR(255) NOT NULL,
	machine_id VARCHAR(255),
	state VARCHAR(32) NOT NULL,
	sequence INTEGER,
	heartbeat_at DATETIME NOT NULL,
	payload_json TEXT,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	PRIMARY KEY (id),
	CONSTRAINT uq_live_control_lease UNIQUE (session_id, provider, device_id)
)",
    },
    TableSpec {
        name: "live_launch_readiness",
        create_sql: r"CREATE TABLE live_launch_readiness (
	session_id VARCHAR(36) NOT NULL,
	owner_id VARCHAR(36),
	client_request_id VARCHAR(255),
	provider VARCHAR(64) NOT NULL,
	device_id VARCHAR(255) NOT NULL,
	machine_id VARCHAR(255),
	project VARCHAR(255),
	execution_lifetime VARCHAR(32) NOT NULL,
	state VARCHAR(32) DEFAULT 'pending' NOT NULL,
	command_id VARCHAR(96),
	error_code VARCHAR(64),
	error_message TEXT,
	expires_at DATETIME,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	PRIMARY KEY (session_id),
	CONSTRAINT uq_live_launch_readiness_client_request UNIQUE (owner_id, device_id, provider, client_request_id)
)",
    },
    TableSpec {
        name: "live_session_live_previews",
        create_sql: r"CREATE TABLE live_session_live_previews (
	session_id VARCHAR(36) NOT NULL,
	thread_id VARCHAR(255),
	turn_key VARCHAR(512) NOT NULL,
	seq INTEGER,
	preview_text TEXT NOT NULL,
	preview_role VARCHAR(32) DEFAULT 'assistant' NOT NULL,
	kind VARCHAR(16) DEFAULT 'reply' NOT NULL,
	tool_name VARCHAR(128),
	tool_input_json TEXT,
	tool_output_text TEXT,
	tool_call_id VARCHAR(255),
	tool_call_state VARCHAR(32),
	provisional_cursor VARCHAR(512),
	provisional_complete INTEGER DEFAULT 0 NOT NULL,
	event_origin VARCHAR(32) DEFAULT 'live_provisional' NOT NULL,
	preview_observed_at DATETIME NOT NULL,
	preview_updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	source VARCHAR(128) NOT NULL,
	last_observation_id VARCHAR(512) NOT NULL,
	superseded_at DATETIME,
	superseded_by_event_id INTEGER,
	superseded_reason VARCHAR(64),
	PRIMARY KEY (session_id)
)",
    },
    TableSpec {
        name: "live_machine_control_operations",
        create_sql: r"CREATE TABLE live_machine_control_operations (
	id VARCHAR(36) NOT NULL,
	owner_id INTEGER,
	session_id VARCHAR(36),
	device_id VARCHAR(255) NOT NULL,
	command_type VARCHAR(64) NOT NULL,
	command_id VARCHAR(96) NOT NULL,
	provider VARCHAR(64),
	status VARCHAR(32) DEFAULT 'queued' NOT NULL,
	request_json TEXT NOT NULL,
	result_json TEXT,
	error_json TEXT,
	timeout_secs INTEGER DEFAULT 120 NOT NULL,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	started_at DATETIME,
	finished_at DATETIME,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	expires_at DATETIME,
	PRIMARY KEY (id)
)",
    },
    TableSpec {
        name: "live_session_input_receipts",
        create_sql: r"CREATE TABLE live_session_input_receipts (
	id VARCHAR(36) NOT NULL,
	owner_id INTEGER NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	thread_id VARCHAR(36),
	provider VARCHAR(64) NOT NULL,
	device_id VARCHAR(255),
	origin VARCHAR(16),
	client_request_id VARCHAR(255),
	intent VARCHAR(32) NOT NULL,
	status VARCHAR(32) NOT NULL,
	text TEXT NOT NULL,
	payload_digest VARCHAR(64),
	archive_session_input_id INTEGER,
	durable_event_id VARCHAR(128),
	durable_event_at DATETIME,
	control_command_id VARCHAR(96),
	delivery_request_id VARCHAR(64),
	delivery_attempts INTEGER,
	error_json TEXT,
	command_json TEXT,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	expires_at DATETIME,
	PRIMARY KEY (id)
)",
    },
    TableSpec {
        name: "live_console_turns",
        create_sql: r"CREATE TABLE live_console_turns (
	id VARCHAR(36) NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	thread_id VARCHAR(36) NOT NULL,
	receipt_id VARCHAR(36) NOT NULL,
	run_id VARCHAR(36),
	origin VARCHAR(16) DEFAULT 'user',
	wake_id VARCHAR(255),
	invocation_id VARCHAR(255),
	state VARCHAR(20) NOT NULL,
	report_id VARCHAR(36),
	attachments_json TEXT,
	provider VARCHAR(64) NOT NULL,
	device_id VARCHAR(255) NOT NULL,
	cwd TEXT NOT NULL,
	model VARCHAR(255),
	effort VARCHAR(32),
	resume_provider_thread_id VARCHAR(1024),
	fork_from_provider_thread_id VARCHAR(1024),
	fork_from_session_id VARCHAR(36),
	provider_prompt_prefix TEXT,
	error TEXT,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	terminal_at DATETIME,
	transcript_started_at DATETIME,
	PRIMARY KEY (id),
	UNIQUE (receipt_id)
)",
    },
    TableSpec {
        name: "live_session_input_attachments",
        create_sql: r"CREATE TABLE live_session_input_attachments (
	id VARCHAR(36) NOT NULL,
	input_receipt_id VARCHAR(36) NOT NULL,
	owner_id INTEGER NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	mime_type VARCHAR(64) NOT NULL,
	byte_size INTEGER NOT NULL,
	sha256 VARCHAR(64) NOT NULL,
	blob_path TEXT NOT NULL,
	original_filename VARCHAR(255),
	original_byte_size INTEGER,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	expires_at DATETIME NOT NULL,
	PRIMARY KEY (id)
)",
    },
    TableSpec {
        name: "live_archive_outbox",
        create_sql: r"CREATE TABLE live_archive_outbox (
	id INTEGER NOT NULL,
	idempotency_key VARCHAR(512) NOT NULL,
	kind VARCHAR(64) NOT NULL,
	payload_json TEXT NOT NULL,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	drained_at DATETIME,
	attempts INTEGER DEFAULT '0' NOT NULL,
	last_error TEXT,
	PRIMARY KEY (id),
	UNIQUE (idempotency_key)
)",
    },
    TableSpec {
        name: "live_heartbeat_stamps",
        create_sql: r"CREATE TABLE live_heartbeat_stamps (
	id INTEGER NOT NULL,
	device_id VARCHAR(255) NOT NULL,
	received_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	version VARCHAR(50),
	last_ship_at DATETIME,
	last_ship_attempt_at DATETIME,
	last_ship_result VARCHAR(64),
	last_ship_latency_ms INTEGER,
	last_ship_http_status INTEGER,
	spool_pending INTEGER DEFAULT '0' NOT NULL,
	spool_dead INTEGER DEFAULT '0' NOT NULL,
	parse_errors_1h INTEGER DEFAULT '0' NOT NULL,
	ship_attempts_1h INTEGER DEFAULT '0' NOT NULL,
	ship_successes_1h INTEGER DEFAULT '0' NOT NULL,
	ship_rate_limited_1h INTEGER DEFAULT '0' NOT NULL,
	ship_server_errors_1h INTEGER DEFAULT '0' NOT NULL,
	ship_payload_rejections_1h INTEGER DEFAULT '0' NOT NULL,
	ship_payload_too_large_1h INTEGER DEFAULT '0' NOT NULL,
	ship_retryable_client_errors_1h INTEGER DEFAULT '0' NOT NULL,
	ship_connect_errors_1h INTEGER DEFAULT '0' NOT NULL,
	ship_latency_p50_ms_1h INTEGER,
	ship_latency_p95_ms_1h INTEGER,
	disk_free_bytes BIGINT DEFAULT '0' NOT NULL,
	is_offline INTEGER DEFAULT '0' NOT NULL,
	raw_json TEXT,
	sessions_digest VARCHAR(128),
	sessions_sequence INTEGER,
	request_sha256 VARCHAR(64),
	catalog_result_json TEXT,
	PRIMARY KEY (id)
)",
    },
    TableSpec {
        name: "live_resume_contracts",
        create_sql: r"CREATE TABLE live_resume_contracts (
	session_id VARCHAR(36) NOT NULL,
	contract_state VARCHAR(32) NOT NULL,
	provider VARCHAR(64),
	provider_session_id VARCHAR(255),
	cwd VARCHAR(1024),
	unavailable_reason VARCHAR(128),
	source VARCHAR(64) NOT NULL,
	observed_at DATETIME NOT NULL,
	valid_until DATETIME NOT NULL,
	evidence_hash VARCHAR(64) NOT NULL,
	updated_commit_seq BIGINT DEFAULT 0 NOT NULL,
	updated_at DATETIME NOT NULL,
	PRIMARY KEY (session_id)
)",
    },
    TableSpec {
        name: "live_session_state",
        create_sql: r"CREATE TABLE live_session_state (
	session_id VARCHAR(36) NOT NULL,
	updated_commit_seq BIGINT DEFAULT 0 NOT NULL,
	updated_at DATETIME NOT NULL,
	activity_run_id VARCHAR(36),
	activity_kind VARCHAR(32),
	activity_raw_kind VARCHAR(64),
	activity_tool VARCHAR(255),
	activity_source VARCHAR(64),
	activity_observed_at DATETIME,
	activity_received_at DATETIME,
	activity_valid_until DATETIME,
	activity_asserted_at DATETIME,
	activity_sources_json TEXT,
	delegation_run_id VARCHAR(36),
	delegation_count INTEGER DEFAULT 0 NOT NULL,
	delegation_valid_until DATETIME,
	delegation_sources_json TEXT,
	delegation_edges_json TEXT,
	runtime_meta_json TEXT,
	runtime_meta_updated_at DATETIME,
	PRIMARY KEY (session_id)
)",
    },
    TableSpec {
        name: "sessions",
        create_sql: r"CREATE TABLE sessions (
	session_id VARCHAR(36) NOT NULL,
	tenant_id VARCHAR(255) NOT NULL,
	owner_id VARCHAR(64),
	provider VARCHAR(32) NOT NULL,
	provider_session_id VARCHAR(255),
	environment VARCHAR(32) DEFAULT 'local' NOT NULL,
	machine_id VARCHAR(255) NOT NULL,
	project VARCHAR(255),
	cwd TEXT,
	git_repo VARCHAR(500),
	git_branch VARCHAR(255),
	provider_version VARCHAR(64),
	started_at DATETIME NOT NULL,
	last_activity_at DATETIME NOT NULL,
	ended_at DATETIME,
	user_messages INTEGER DEFAULT 0 NOT NULL,
	assistant_messages INTEGER DEFAULT 0 NOT NULL,
	tool_calls INTEGER DEFAULT 0 NOT NULL,
	summary_title VARCHAR(255),
	anchor_title VARCHAR(255),
	anchor_title_source VARCHAR(16),
	title_attempt_count INTEGER DEFAULT 0 NOT NULL,
	title_last_attempt_at DATETIME,
	title_retry_at DATETIME,
	title_last_error VARCHAR(128),
	title_dependency_incident_id VARCHAR(36),
	first_user_message_preview TEXT,
	title_source_text TEXT,
	last_visible_text_preview TEXT,
	turn_state TEXT,
	transcript_revision BIGINT DEFAULT 0 NOT NULL,
	semantic_projection_version INTEGER DEFAULT 0 NOT NULL,
	current_render_generation VARCHAR(36),
	raw_state VARCHAR(16) DEFAULT 'pending' NOT NULL,
	render_state VARCHAR(16) DEFAULT 'pending' NOT NULL,
	media_state VARCHAR(16) DEFAULT 'complete' NOT NULL,
	missing_media_hashes_json TEXT DEFAULT '[]' NOT NULL,
	last_user_input_at DATETIME,
	notification_muted INTEGER DEFAULT 0 NOT NULL,
	origin_kind VARCHAR(64),
	hidden_from_default_timeline INTEGER DEFAULT 0 NOT NULL,
	user_hidden_from_timeline INTEGER DEFAULT 0 NOT NULL,
	user_hidden_at DATETIME,
	launch_actor VARCHAR(32),
	launch_surface VARCHAR(32),
	is_subagent INTEGER DEFAULT 0 NOT NULL,
	subagent_parent_provider_session_id VARCHAR(255),
	subagent_parent_source_id VARCHAR(255),
	subagent_parent_session_id VARCHAR(36),
	subagent_parent_tool_call_id VARCHAR(255),
	subagent_run_id VARCHAR(255),
	commit_seq BIGINT NOT NULL,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	PRIMARY KEY (session_id)
)",
    },
    TableSpec {
        name: "source_epochs",
        create_sql: r"CREATE TABLE source_epochs (
	source_epoch VARCHAR(36) NOT NULL,
	tenant_id VARCHAR(255) NOT NULL,
	machine_id VARCHAR(255) NOT NULL,
	provider VARCHAR(32) NOT NULL,
	opaque_source_id TEXT NOT NULL,
	range_kind VARCHAR(32) NOT NULL,
	state VARCHAR(16) DEFAULT 'open' NOT NULL,
	predecessor_source_epoch VARCHAR(36),
	replaced_by_source_epoch VARCHAR(36),
	accepted_through VARCHAR(20) DEFAULT '00000000000000000000' NOT NULL,
	object_count INTEGER DEFAULT 0 NOT NULL,
	commit_seq BIGINT NOT NULL,
	closed_commit_seq BIGINT,
	opened_at DATETIME NOT NULL,
	closed_at DATETIME,
	close_reason VARCHAR(64),
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	PRIMARY KEY (source_epoch)
)",
    },
    TableSpec {
        name: "raw_objects",
        create_sql: r"CREATE TABLE raw_objects (
	envelope_id VARCHAR(64) NOT NULL,
	tenant_id VARCHAR(255) NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	machine_id VARCHAR(255) NOT NULL,
	provider VARCHAR(32) NOT NULL,
	opaque_source_id TEXT NOT NULL,
	source_epoch VARCHAR(36) NOT NULL,
	range_kind VARCHAR(32) NOT NULL,
	range_start VARCHAR(20) NOT NULL,
	range_end VARCHAR(20) NOT NULL,
	record_count INTEGER NOT NULL,
	record_hashes_hash VARCHAR(64) NOT NULL,
	object_hash VARCHAR(64) NOT NULL,
	payload_hash VARCHAR(64) NOT NULL,
	compressed_hash VARCHAR(64) NOT NULL,
	object_path TEXT NOT NULL,
	uncompressed_size BIGINT NOT NULL,
	compressed_size BIGINT NOT NULL,
	provenance_kind VARCHAR(32) DEFAULT 'native' NOT NULL,
	media_refs_hash VARCHAR(64),
	render_state VARCHAR(16) DEFAULT 'pending' NOT NULL,
	media_state VARCHAR(16) DEFAULT 'complete' NOT NULL,
	missing_media_hashes_json TEXT DEFAULT '[]' NOT NULL,
	commit_seq BIGINT NOT NULL,
	sealed_at DATETIME NOT NULL,
	created_at DATETIME NOT NULL,
	retired_at DATETIME,
	retirement_revision BIGINT,
	reclaimed_at DATETIME,
	PRIMARY KEY (envelope_id)
)",
    },
    TableSpec {
        name: "render_generations",
        create_sql: r"CREATE TABLE render_generations (
	generation_id VARCHAR(36) NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	parser_revision VARCHAR(128) NOT NULL,
	ordering_revision VARCHAR(128) NOT NULL,
	state VARCHAR(16) NOT NULL,
	source_chain_hash VARCHAR(64) NOT NULL,
	object_count INTEGER DEFAULT 0 NOT NULL,
	event_count BIGINT DEFAULT 0 NOT NULL,
	first_order_key TEXT,
	last_order_key TEXT,
	commit_seq BIGINT NOT NULL,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	superseded_at DATETIME,
	PRIMARY KEY (generation_id),
	CONSTRAINT uq_render_generation_revision UNIQUE (session_id, parser_revision, ordering_revision)
)",
    },
    TableSpec {
        name: "render_objects",
        create_sql: r"CREATE TABLE render_objects (
	object_id VARCHAR(64) NOT NULL,
	generation_id VARCHAR(36) NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	source_envelope_id VARCHAR(64) NOT NULL,
	object_hash VARCHAR(64) NOT NULL,
	payload_hash VARCHAR(64) NOT NULL,
	object_path TEXT NOT NULL,
	uncompressed_size BIGINT NOT NULL,
	compressed_size BIGINT NOT NULL,
	event_count INTEGER NOT NULL,
	user_messages INTEGER DEFAULT 0 NOT NULL,
	assistant_messages INTEGER DEFAULT 0 NOT NULL,
	tool_calls INTEGER DEFAULT 0 NOT NULL,
	render_source VARCHAR(16),
	object_parser_revision VARCHAR(128),
	abandoned_events INTEGER,
	first_user_message_preview TEXT,
	first_user_message_title_source TEXT,
	last_visible_text_preview TEXT,
	user_turns TEXT,
	turn_tail TEXT,
	semantic_projection_version INTEGER DEFAULT 0 NOT NULL,
	first_order_key TEXT,
	last_order_key TEXT,
	first_order_time_us BIGINT,
	first_machine_id VARCHAR(255),
	first_provider VARCHAR(32),
	first_opaque_source_id TEXT,
	first_source_epoch VARCHAR(36),
	first_source_position BIGINT,
	first_event_subordinal BIGINT,
	last_order_time_us BIGINT,
	last_machine_id VARCHAR(255),
	last_provider VARCHAR(32),
	last_opaque_source_id TEXT,
	last_source_epoch VARCHAR(36),
	last_source_position BIGINT,
	last_event_subordinal BIGINT,
	commit_seq BIGINT NOT NULL,
	created_at DATETIME NOT NULL,
	retired_at DATETIME,
	retirement_revision BIGINT,
	PRIMARY KEY (object_id),
	CONSTRAINT uq_render_object_generation_source UNIQUE (generation_id, source_envelope_id)
)",
    },
    TableSpec {
        name: "session_tombstones",
        create_sql: r"CREATE TABLE session_tombstones (
	session_id VARCHAR(36) NOT NULL,
	deletion_id VARCHAR(36),
	deletion_revision BIGINT NOT NULL,
	deleted_at DATETIME NOT NULL,
	reason VARCHAR(64),
	commit_seq BIGINT NOT NULL,
	PRIMARY KEY (session_id),
	UNIQUE (deletion_id)
)",
    },
    TableSpec {
        name: "media_objects",
        create_sql: r"CREATE TABLE media_objects (
	media_hash VARCHAR(64) NOT NULL,
	state VARCHAR(16) NOT NULL,
	mime_type VARCHAR(255),
	byte_size BIGINT,
	object_path TEXT,
	thumb_hash VARCHAR(64),
	derived_from VARCHAR(64),
	width INTEGER,
	height INTEGER,
	commit_seq BIGINT NOT NULL,
	observed_at DATETIME NOT NULL,
	verified_at DATETIME,
	deleted_at DATETIME,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	PRIMARY KEY (media_hash)
)",
    },
    TableSpec {
        name: "session_media_refs",
        create_sql: r"CREATE TABLE session_media_refs (
	id INTEGER NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	media_hash VARCHAR(64) NOT NULL,
	envelope_id VARCHAR(64),
	ref_key VARCHAR(255) NOT NULL,
	state VARCHAR(16) DEFAULT 'active' NOT NULL,
	commit_seq BIGINT NOT NULL,
	created_at DATETIME NOT NULL,
	retired_at DATETIME,
	deletion_revision BIGINT,
	PRIMARY KEY (id),
	CONSTRAINT uq_session_media_ref UNIQUE (session_id, media_hash, envelope_id, ref_key)
)",
    },
    TableSpec {
        name: "projector_state",
        create_sql: r"CREATE TABLE projector_state (
	projector VARCHAR(64) NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	desired_revision BIGINT DEFAULT 0 NOT NULL,
	desired_at DATETIME,
	completed_revision BIGINT DEFAULT 0 NOT NULL,
	claimed_revision BIGINT,
	claim_token VARCHAR(64),
	worker_id VARCHAR(255),
	claim_expires_at DATETIME,
	status VARCHAR(16) DEFAULT 'idle' NOT NULL,
	failure_count INTEGER DEFAULT 0 NOT NULL,
	last_error_code VARCHAR(64),
	last_error_message TEXT,
	retry_at DATETIME,
	last_completion_token VARCHAR(64),
	last_failure_token VARCHAR(64),
	commit_seq BIGINT NOT NULL,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	PRIMARY KEY (projector, session_id)
)",
    },
    TableSpec {
        name: "runtime_dependency_state",
        create_sql: r"CREATE TABLE runtime_dependency_state (
	use_case VARCHAR(64) NOT NULL,
	provider VARCHAR(64) NOT NULL,
	model VARCHAR(255) NOT NULL,
	credential_binding VARCHAR(128) NOT NULL,
	state VARCHAR(16) DEFAULT 'healthy' NOT NULL,
	incident_id VARCHAR(36),
	failure_class VARCHAR(64),
	first_failure_at DATETIME,
	last_failure_at DATETIME,
	next_probe_at DATETIME,
	credential_generation VARCHAR(64) NOT NULL,
	probe_token VARCHAR(36),
	probe_expires_at DATETIME,
	last_failure_token VARCHAR(36),
	last_error VARCHAR(255),
	recovered_at DATETIME,
	legacy_repair_version INTEGER DEFAULT 0 NOT NULL,
	commit_seq BIGINT NOT NULL,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	PRIMARY KEY (use_case, provider, model, credential_binding)
)",
    },
    TableSpec {
        name: "projector_store_bindings",
        create_sql: r"CREATE TABLE projector_store_bindings (
	projector VARCHAR(64) NOT NULL,
	store_id VARCHAR(36) NOT NULL,
	schema_generation VARCHAR(128) NOT NULL,
	commit_seq BIGINT NOT NULL,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	PRIMARY KEY (projector)
)",
    },
    TableSpec {
        name: "legacy_migration_runs",
        create_sql: r"CREATE TABLE legacy_migration_runs (
	run_id VARCHAR(36) NOT NULL,
	legacy_high_watermark VARCHAR(255) NOT NULL,
	expected_session_count INTEGER NOT NULL,
	state VARCHAR(16) DEFAULT 'inventory' NOT NULL,
	commit_seq BIGINT NOT NULL,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	completed_at DATETIME,
	PRIMARY KEY (run_id)
)",
    },
    TableSpec {
        name: "session_provider_facts",
        create_sql: r"CREATE TABLE session_provider_facts (
	id INTEGER NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	kind VARCHAR(64) NOT NULL,
	at DATETIME NOT NULL,
	source_epoch VARCHAR(36) NOT NULL,
	source_position BIGINT NOT NULL,
	payload_json TEXT NOT NULL,
	commit_seq BIGINT NOT NULL,
	created_at DATETIME NOT NULL,
	PRIMARY KEY (id),
	CONSTRAINT uq_session_provider_facts_source UNIQUE (session_id, source_epoch, source_position, kind)
)",
    },
    TableSpec {
        name: "legacy_migration_sessions",
        create_sql: r"CREATE TABLE legacy_migration_sessions (
	run_id VARCHAR(36) NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	state VARCHAR(16) DEFAULT 'pending' NOT NULL,
	source_expected INTEGER NOT NULL,
	source_covered INTEGER DEFAULT 0 NOT NULL,
	source_missing INTEGER DEFAULT 0 NOT NULL,
	media_expected INTEGER NOT NULL,
	media_covered INTEGER DEFAULT 0 NOT NULL,
	media_missing INTEGER DEFAULT 0 NOT NULL,
	output_proof_hash VARCHAR(64),
	parity_proof_hash VARCHAR(64),
	error_code VARCHAR(64),
	error_message TEXT,
	attempts INTEGER DEFAULT 0 NOT NULL,
	claim_token VARCHAR(36),
	worker_id VARCHAR(255),
	lease_expires_at DATETIME,
	retry_at DATETIME,
	last_completion_token VARCHAR(36),
	last_failure_token VARCHAR(36),
	commit_seq BIGINT NOT NULL,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	verified_at DATETIME,
	PRIMARY KEY (run_id, session_id)
)",
    },
    TableSpec {
        name: "render_shadow_envelopes",
        create_sql: r"CREATE TABLE render_shadow_envelopes (
	envelope_id VARCHAR(64) NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	provider VARCHAR(64) NOT NULL,
	source_epoch VARCHAR(36) NOT NULL,
	range_start BIGINT NOT NULL,
	outcome VARCHAR(32) NOT NULL,
	detail TEXT,
	normalizer_revision VARCHAR(128) NOT NULL,
	elapsed_us BIGINT,
	checked_at DATETIME NOT NULL,
	PRIMARY KEY (envelope_id)
)",
    },
    TableSpec {
        name: "catalog_meta",
        create_sql: r"CREATE TABLE catalog_meta (
	singleton INTEGER NOT NULL,
	catalog_id TEXT NOT NULL,
	schema_version INTEGER NOT NULL,
	commit_seq INTEGER DEFAULT 0 NOT NULL,
	created_at TEXT NOT NULL,
	updated_at TEXT NOT NULL,
	deployment_activation_image_digest TEXT,
	deployment_activation_generation TEXT,
	deployment_activation_at TEXT,
	fact_reducer_generation TEXT,
	render_state_generation TEXT,
	subagent_parent_generation TEXT,
	human_root_worker_flag_generation TEXT,
	vocabulary_generation TEXT,
	console_done_generation TEXT,
	console_run_origin_generation TEXT,
	receipt_origin_generation TEXT,
	planner_statistics_json TEXT,
	PRIMARY KEY (singleton),
	CONSTRAINT ck_catalog_meta_singleton CHECK (singleton = 1),
	CONSTRAINT ck_catalog_meta_schema_version_positive CHECK (schema_version > 0),
	CONSTRAINT ck_catalog_meta_commit_seq_nonnegative CHECK (commit_seq >= 0)
)",
    },
    TableSpec {
        name: "storage_telemetry_counters",
        create_sql: r"CREATE TABLE storage_telemetry_counters (
	singleton INTEGER NOT NULL,
	raw_count BIGINT DEFAULT 0 NOT NULL,
	raw_bytes BIGINT DEFAULT 0 NOT NULL,
	raw_source_bytes BIGINT DEFAULT 0 NOT NULL,
	render_count BIGINT DEFAULT 0 NOT NULL,
	render_bytes BIGINT DEFAULT 0 NOT NULL,
	media_count BIGINT DEFAULT 0 NOT NULL,
	media_bytes BIGINT DEFAULT 0 NOT NULL,
	search_projector_rows BIGINT DEFAULT 0 NOT NULL,
	search_projector_lagging BIGINT DEFAULT 0 NOT NULL,
	search_projector_failed BIGINT DEFAULT 0 NOT NULL,
	search_projector_claimed BIGINT DEFAULT 0 NOT NULL,
	accounting_generation TEXT,
	updated_at TEXT NOT NULL,
	PRIMARY KEY (singleton),
	CONSTRAINT ck_storage_telemetry_counters_singleton CHECK (singleton = 1)
)",
    },
];

/// All 254 catalog-owned indexes, matching
/// `zerg.catalogd.schema._declared_schema_statements()`.
pub const SCHEMA_INDEXES: &[IndexSpec] = &[
    IndexSpec {
        table: "users",
        name: "ix_users_email",
        create_sql: r"CREATE UNIQUE INDEX ix_users_email ON users (email)",
    },
    IndexSpec {
        table: "users",
        name: "ix_users_cp_user_id",
        create_sql: r"CREATE INDEX ix_users_cp_user_id ON users (cp_user_id)",
    },
    IndexSpec {
        table: "users",
        name: "ix_users_provider_user_id",
        create_sql: r"CREATE INDEX ix_users_provider_user_id ON users (provider_user_id)",
    },
    IndexSpec {
        table: "auth_sessions",
        name: "ix_auth_sessions_token_hash",
        create_sql: r"CREATE UNIQUE INDEX ix_auth_sessions_token_hash ON auth_sessions (token_hash)",
    },
    IndexSpec {
        table: "auth_sessions",
        name: "ix_auth_sessions_owner_id",
        create_sql: r"CREATE INDEX ix_auth_sessions_owner_id ON auth_sessions (owner_id)",
    },
    IndexSpec {
        table: "device_tokens",
        name: "ix_device_tokens_token_hash",
        create_sql: r"CREATE UNIQUE INDEX ix_device_tokens_token_hash ON device_tokens (token_hash)",
    },
    IndexSpec {
        table: "device_tokens",
        name: "ix_device_tokens_owner_device",
        create_sql: r"CREATE INDEX ix_device_tokens_owner_device ON device_tokens (owner_id, device_id)",
    },
    IndexSpec {
        table: "device_tokens",
        name: "ix_device_tokens_owner_id",
        create_sql: r"CREATE INDEX ix_device_tokens_owner_id ON device_tokens (owner_id)",
    },
    IndexSpec {
        table: "notification_client_presence",
        name: "ix_notification_client_presence_owner_id",
        create_sql: r"CREATE INDEX ix_notification_client_presence_owner_id ON notification_client_presence (owner_id)",
    },
    IndexSpec {
        table: "notification_client_presence",
        name: "ix_notification_client_presence_owner_visible_seen",
        create_sql: r"CREATE INDEX ix_notification_client_presence_owner_visible_seen ON notification_client_presence (owner_id, visible, last_seen_at)",
    },
    IndexSpec {
        table: "notification_client_presence",
        name: "ix_notification_client_presence_owner_seen",
        create_sql: r"CREATE INDEX ix_notification_client_presence_owner_seen ON notification_client_presence (owner_id, last_seen_at)",
    },
    IndexSpec {
        table: "notification_client_presence",
        name: "ix_notification_client_presence_session_id",
        create_sql: r"CREATE INDEX ix_notification_client_presence_session_id ON notification_client_presence (session_id)",
    },
    IndexSpec {
        table: "notification_events",
        name: "ix_notification_events_session_id",
        create_sql: r"CREATE INDEX ix_notification_events_session_id ON notification_events (session_id)",
    },
    IndexSpec {
        table: "notification_events",
        name: "ix_live_notification_events_owner_unresolved",
        create_sql: r"CREATE INDEX ix_live_notification_events_owner_unresolved ON notification_events (owner_id, resolved_at)",
    },
    IndexSpec {
        table: "notification_events",
        name: "ix_notification_events_collapse_key",
        create_sql: r"CREATE INDEX ix_notification_events_collapse_key ON notification_events (collapse_key)",
    },
    IndexSpec {
        table: "notification_events",
        name: "ix_notification_events_event_type",
        create_sql: r"CREATE INDEX ix_notification_events_event_type ON notification_events (event_type)",
    },
    IndexSpec {
        table: "notification_events",
        name: "ix_live_notification_events_owner_session_type",
        create_sql: r"CREATE INDEX ix_live_notification_events_owner_session_type ON notification_events (owner_id, session_id, event_type)",
    },
    IndexSpec {
        table: "notification_events",
        name: "ix_notification_events_owner_id",
        create_sql: r"CREATE INDEX ix_notification_events_owner_id ON notification_events (owner_id)",
    },
    IndexSpec {
        table: "machine_presence",
        name: "ix_live_machine_presence_owner_received",
        create_sql: r"CREATE INDEX ix_live_machine_presence_owner_received ON machine_presence (owner_id, received_at)",
    },
    IndexSpec {
        table: "machine_presence",
        name: "ix_machine_presence_owner_id",
        create_sql: r"CREATE INDEX ix_machine_presence_owner_id ON machine_presence (owner_id)",
    },
    IndexSpec {
        table: "machine_sleeps",
        name: "ix_machine_sleeps_owner_device_woke",
        create_sql: r"CREATE INDEX ix_machine_sleeps_owner_device_woke ON machine_sleeps (owner_id, device_id, woke_at)",
    },
    IndexSpec {
        table: "apns_device_registrations",
        name: "ix_apns_device_registrations_owner_id",
        create_sql: r"CREATE INDEX ix_apns_device_registrations_owner_id ON apns_device_registrations (owner_id)",
    },
    IndexSpec {
        table: "apns_device_registrations",
        name: "ix_apns_registration_owner_platform",
        create_sql: r"CREATE INDEX ix_apns_registration_owner_platform ON apns_device_registrations (owner_id, platform)",
    },
    IndexSpec {
        table: "apns_live_activity_registrations",
        name: "ix_apns_live_activity_registrations_session_id",
        create_sql: r"CREATE INDEX ix_apns_live_activity_registrations_session_id ON apns_live_activity_registrations (session_id)",
    },
    IndexSpec {
        table: "apns_live_activity_registrations",
        name: "ix_apns_live_activity_registrations_owner_id",
        create_sql: r"CREATE INDEX ix_apns_live_activity_registrations_owner_id ON apns_live_activity_registrations (owner_id)",
    },
    IndexSpec {
        table: "apns_live_activity_registrations",
        name: "ix_apns_live_activity_owner_session",
        create_sql: r"CREATE INDEX ix_apns_live_activity_owner_session ON apns_live_activity_registrations (owner_id, session_id, ended_at)",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_primary_thread_id",
        create_sql: r"CREATE INDEX ix_live_session_catalog_primary_thread_id ON live_session_catalog (primary_thread_id)",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_project",
        create_sql: r"CREATE INDEX ix_live_session_catalog_project ON live_session_catalog (project)",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_started_at",
        create_sql: r"CREATE INDEX ix_live_session_catalog_started_at ON live_session_catalog (started_at)",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_launch_actor",
        create_sql: r"CREATE INDEX ix_live_session_catalog_launch_actor ON live_session_catalog (launch_actor)",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_console_open",
        create_sql: r"CREATE INDEX ix_live_session_catalog_console_open ON live_session_catalog (origin_kind, done_at)",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_console_result_open",
        create_sql: r"CREATE INDEX ix_live_session_catalog_console_result_open ON live_session_catalog (last_console_result_at, done_at) WHERE last_console_result_at IS NOT NULL",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_device_id",
        create_sql: r"CREATE INDEX ix_live_session_catalog_device_id ON live_session_catalog (device_id)",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_provider",
        create_sql: r"CREATE INDEX ix_live_session_catalog_provider ON live_session_catalog (provider)",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_updated_at",
        create_sql: r"CREATE INDEX ix_live_session_catalog_updated_at ON live_session_catalog (updated_at)",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_origin_kind",
        create_sql: r"CREATE INDEX ix_live_session_catalog_origin_kind ON live_session_catalog (origin_kind)",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_launch_surface",
        create_sql: r"CREATE INDEX ix_live_session_catalog_launch_surface ON live_session_catalog (launch_surface)",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_environment",
        create_sql: r"CREATE INDEX ix_live_session_catalog_environment ON live_session_catalog (environment)",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_project_started",
        create_sql: r"CREATE INDEX ix_live_session_catalog_project_started ON live_session_catalog (project, started_at)",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_last_activity_at",
        create_sql: r"CREATE INDEX ix_live_session_catalog_last_activity_at ON live_session_catalog (last_activity_at)",
    },
    IndexSpec {
        table: "live_session_catalog",
        name: "ix_live_session_catalog_provider_started",
        create_sql: r"CREATE INDEX ix_live_session_catalog_provider_started ON live_session_catalog (provider, started_at)",
    },
    IndexSpec {
        table: "live_timeline_cards",
        name: "ix_live_timeline_cards_project",
        create_sql: r"CREATE INDEX ix_live_timeline_cards_project ON live_timeline_cards (project)",
    },
    IndexSpec {
        table: "live_timeline_cards",
        name: "ix_live_timeline_cards_provider",
        create_sql: r"CREATE INDEX ix_live_timeline_cards_provider ON live_timeline_cards (provider)",
    },
    IndexSpec {
        table: "live_timeline_cards",
        name: "ix_live_timeline_cards_last_activity_at",
        create_sql: r"CREATE INDEX ix_live_timeline_cards_last_activity_at ON live_timeline_cards (last_activity_at)",
    },
    IndexSpec {
        table: "live_timeline_cards",
        name: "ix_live_timeline_cards_device_id",
        create_sql: r"CREATE INDEX ix_live_timeline_cards_device_id ON live_timeline_cards (device_id)",
    },
    IndexSpec {
        table: "live_timeline_cards",
        name: "ix_live_timeline_cards_project_provider",
        create_sql: r"CREATE INDEX ix_live_timeline_cards_project_provider ON live_timeline_cards (project, provider)",
    },
    IndexSpec {
        table: "live_timeline_cards",
        name: "ix_live_timeline_cards_launch_actor",
        create_sql: r"CREATE INDEX ix_live_timeline_cards_launch_actor ON live_timeline_cards (launch_actor)",
    },
    IndexSpec {
        table: "live_timeline_cards",
        name: "ix_live_timeline_cards_updated_at",
        create_sql: r"CREATE INDEX ix_live_timeline_cards_updated_at ON live_timeline_cards (updated_at)",
    },
    IndexSpec {
        table: "live_timeline_cards",
        name: "ix_live_timeline_cards_environment",
        create_sql: r"CREATE INDEX ix_live_timeline_cards_environment ON live_timeline_cards (environment)",
    },
    IndexSpec {
        table: "live_timeline_cards",
        name: "ix_live_timeline_cards_activity",
        create_sql: r"CREATE INDEX ix_live_timeline_cards_activity ON live_timeline_cards (last_activity_at, started_at)",
    },
    IndexSpec {
        table: "live_timeline_cards",
        name: "ix_live_timeline_cards_origin_kind",
        create_sql: r"CREATE INDEX ix_live_timeline_cards_origin_kind ON live_timeline_cards (origin_kind)",
    },
    IndexSpec {
        table: "live_timeline_cards",
        name: "ix_live_timeline_cards_launch_surface",
        create_sql: r"CREATE INDEX ix_live_timeline_cards_launch_surface ON live_timeline_cards (launch_surface)",
    },
    IndexSpec {
        table: "live_timeline_cards",
        name: "ix_live_timeline_cards_started_at",
        create_sql: r"CREATE INDEX ix_live_timeline_cards_started_at ON live_timeline_cards (started_at)",
    },
    IndexSpec {
        table: "live_session_threads",
        name: "ix_live_session_threads_device_id",
        create_sql: r"CREATE INDEX ix_live_session_threads_device_id ON live_session_threads (device_id)",
    },
    IndexSpec {
        table: "live_session_threads",
        name: "ix_live_session_threads_parent_session_id",
        create_sql: r"CREATE INDEX ix_live_session_threads_parent_session_id ON live_session_threads (parent_session_id)",
    },
    IndexSpec {
        table: "live_session_threads",
        name: "ix_live_session_threads_session_id",
        create_sql: r"CREATE INDEX ix_live_session_threads_session_id ON live_session_threads (session_id)",
    },
    IndexSpec {
        table: "live_session_threads",
        name: "ix_live_session_threads_origin_kind",
        create_sql: r"CREATE INDEX ix_live_session_threads_origin_kind ON live_session_threads (origin_kind)",
    },
    IndexSpec {
        table: "live_session_threads",
        name: "ix_live_session_threads_provider",
        create_sql: r"CREATE INDEX ix_live_session_threads_provider ON live_session_threads (provider)",
    },
    IndexSpec {
        table: "live_session_threads",
        name: "ix_live_session_threads_parent_thread_id",
        create_sql: r"CREATE INDEX ix_live_session_threads_parent_thread_id ON live_session_threads (parent_thread_id)",
    },
    IndexSpec {
        table: "live_session_thread_aliases",
        name: "ix_live_session_thread_aliases_alias_kind",
        create_sql: r"CREATE INDEX ix_live_session_thread_aliases_alias_kind ON live_session_thread_aliases (alias_kind)",
    },
    IndexSpec {
        table: "live_session_thread_aliases",
        name: "ix_live_thread_aliases_lookup",
        create_sql: r"CREATE INDEX ix_live_thread_aliases_lookup ON live_session_thread_aliases (provider, alias_kind, alias_value)",
    },
    IndexSpec {
        table: "live_session_thread_aliases",
        name: "ix_live_thread_aliases_latest",
        create_sql: r"CREATE INDEX ix_live_thread_aliases_latest ON live_session_thread_aliases (thread_id, alias_kind, last_seen_at)",
    },
    IndexSpec {
        table: "live_session_thread_aliases",
        // Unique per provider because it routes managed control: two threads
        // owning one provider session id would make control read-only.
        name: "ux_live_thread_aliases_provider_session_routing",
        create_sql: r"CREATE UNIQUE INDEX ux_live_thread_aliases_provider_session_routing ON live_session_thread_aliases (provider, alias_value) WHERE alias_kind = 'provider_session_id'",
    },
    IndexSpec {
        table: "live_session_thread_aliases",
        name: "ix_live_session_thread_aliases_thread_id",
        create_sql: r"CREATE INDEX ix_live_session_thread_aliases_thread_id ON live_session_thread_aliases (thread_id)",
    },
    IndexSpec {
        table: "live_session_runs",
        name: "ix_live_session_runs_thread_id_latest",
        create_sql: r"CREATE INDEX ix_live_session_runs_thread_id_latest ON live_session_runs (thread_id, started_at)",
    },
    IndexSpec {
        table: "live_session_runs",
        name: "ix_live_session_runs_open_thread",
        create_sql: r"CREATE INDEX ix_live_session_runs_open_thread ON live_session_runs (thread_id) WHERE ended_at IS NULL",
    },
    IndexSpec {
        table: "live_session_runs",
        name: "ix_live_session_runs_host_id",
        create_sql: r"CREATE INDEX ix_live_session_runs_host_id ON live_session_runs (host_id)",
    },
    IndexSpec {
        table: "live_session_connections",
        name: "ix_live_session_connections_state",
        create_sql: r"CREATE INDEX ix_live_session_connections_state ON live_session_connections (state)",
    },
    IndexSpec {
        table: "live_session_connections",
        name: "ix_live_connection_control_valid",
        create_sql: r"CREATE INDEX ix_live_connection_control_valid ON live_session_connections (control_valid_until)",
    },
    IndexSpec {
        table: "live_session_connections",
        name: "ux_live_connection_adapter_identity",
        create_sql: r"CREATE UNIQUE INDEX ux_live_connection_adapter_identity ON live_session_connections (adapter_connection_id) WHERE adapter_connection_id IS NOT NULL",
    },
    // A live state read considers only control observations that have
    // not been released. Historical runs can greatly outnumber them.
    IndexSpec {
        table: "live_session_connections",
        name: "ix_live_connection_observed_control",
        create_sql: r"CREATE INDEX ix_live_connection_observed_control ON live_session_connections (run_id) WHERE released_at IS NULL AND control_observed_at IS NOT NULL",
    },
    IndexSpec {
        table: "live_session_connections",
        name: "ix_live_session_connections_run_id",
        create_sql: r"CREATE INDEX ix_live_session_connections_run_id ON live_session_connections (run_id)",
    },
    IndexSpec {
        table: "live_session_connections",
        name: "ix_live_session_connections_device_id",
        create_sql: r"CREATE INDEX ix_live_session_connections_device_id ON live_session_connections (device_id)",
    },
    IndexSpec {
        table: "live_session_launch_attempts",
        name: "ix_live_launch_attempts_session_client_request",
        create_sql: r"CREATE UNIQUE INDEX ix_live_launch_attempts_session_client_request ON live_session_launch_attempts (session_id, client_request_id) WHERE client_request_id IS NOT NULL",
    },
    IndexSpec {
        table: "live_session_launch_attempts",
        name: "ix_live_session_launch_attempts_session_id",
        create_sql: r"CREATE INDEX ix_live_session_launch_attempts_session_id ON live_session_launch_attempts (session_id)",
    },
    IndexSpec {
        table: "live_session_launch_attempts",
        name: "ix_live_session_launch_attempts_owner_id",
        create_sql: r"CREATE INDEX ix_live_session_launch_attempts_owner_id ON live_session_launch_attempts (owner_id)",
    },
    IndexSpec {
        table: "live_session_launch_attempts",
        name: "ix_live_session_launch_attempts_state",
        create_sql: r"CREATE INDEX ix_live_session_launch_attempts_state ON live_session_launch_attempts (state)",
    },
    IndexSpec {
        table: "live_session_launch_attempts",
        name: "ix_live_session_launch_attempts_client_request_id",
        create_sql: r"CREATE INDEX ix_live_session_launch_attempts_client_request_id ON live_session_launch_attempts (client_request_id)",
    },
    IndexSpec {
        table: "live_session_launch_attempts",
        name: "ix_live_session_launch_attempts_host_id",
        create_sql: r"CREATE INDEX ix_live_session_launch_attempts_host_id ON live_session_launch_attempts (host_id)",
    },
    IndexSpec {
        table: "live_session_launch_attempts",
        name: "ix_live_session_launch_attempts_command_id",
        create_sql: r"CREATE INDEX ix_live_session_launch_attempts_command_id ON live_session_launch_attempts (command_id)",
    },
    IndexSpec {
        table: "live_sessions",
        name: "ix_live_sessions_provider",
        create_sql: r"CREATE INDEX ix_live_sessions_provider ON live_sessions (provider)",
    },
    IndexSpec {
        table: "live_sessions",
        name: "ix_live_sessions_device_id",
        create_sql: r"CREATE INDEX ix_live_sessions_device_id ON live_sessions (device_id)",
    },
    IndexSpec {
        table: "live_sessions",
        name: "ix_live_sessions_last_seen_at",
        create_sql: r"CREATE INDEX ix_live_sessions_last_seen_at ON live_sessions (last_seen_at)",
    },
    IndexSpec {
        table: "live_sessions",
        name: "ix_live_sessions_owner_id",
        create_sql: r"CREATE INDEX ix_live_sessions_owner_id ON live_sessions (owner_id)",
    },
    IndexSpec {
        table: "directed_inputs",
        name: "ix_directed_inputs_input_receipt_id",
        create_sql: r"CREATE UNIQUE INDEX ix_directed_inputs_input_receipt_id ON directed_inputs (input_receipt_id)",
    },
    IndexSpec {
        table: "directed_inputs",
        name: "ix_directed_inputs_target_session_id",
        create_sql: r"CREATE INDEX ix_directed_inputs_target_session_id ON directed_inputs (target_session_id)",
    },
    IndexSpec {
        table: "directed_inputs",
        name: "ix_directed_inputs_owner_id",
        create_sql: r"CREATE INDEX ix_directed_inputs_owner_id ON directed_inputs (owner_id)",
    },
    IndexSpec {
        table: "directed_inputs",
        name: "ix_directed_inputs_source_session_id",
        create_sql: r"CREATE INDEX ix_directed_inputs_source_session_id ON directed_inputs (source_session_id)",
    },
    IndexSpec {
        table: "directed_inputs",
        name: "ix_directed_inputs_reply_to_id",
        create_sql: r"CREATE INDEX ix_directed_inputs_reply_to_id ON directed_inputs (reply_to_id)",
    },
    IndexSpec {
        table: "directed_inputs",
        name: "ix_directed_inputs_target_id",
        create_sql: r"CREATE INDEX ix_directed_inputs_target_id ON directed_inputs (owner_id, target_session_id, id)",
    },
    IndexSpec {
        table: "directed_inputs",
        name: "ix_directed_inputs_source_id",
        create_sql: r"CREATE INDEX ix_directed_inputs_source_id ON directed_inputs (owner_id, source_session_id, id)",
    },
    IndexSpec {
        table: "live_runtime_state",
        name: "ix_live_runtime_state_session_id",
        create_sql: r"CREATE INDEX ix_live_runtime_state_session_id ON live_runtime_state (session_id)",
    },
    IndexSpec {
        table: "live_runtime_state",
        name: "ix_live_runtime_state_device_id",
        create_sql: r"CREATE INDEX ix_live_runtime_state_device_id ON live_runtime_state (device_id)",
    },
    IndexSpec {
        table: "live_runtime_state",
        name: "ix_live_runtime_state_anchor",
        create_sql: r"CREATE INDEX ix_live_runtime_state_anchor ON live_runtime_state (timeline_anchor_at)",
    },
    IndexSpec {
        table: "live_runtime_state",
        name: "ix_live_runtime_state_updated",
        create_sql: r"CREATE INDEX ix_live_runtime_state_updated ON live_runtime_state (updated_at)",
    },
    IndexSpec {
        table: "live_runtime_state",
        name: "ix_live_runtime_state_thread_id",
        create_sql: r"CREATE INDEX ix_live_runtime_state_thread_id ON live_runtime_state (thread_id)",
    },
    IndexSpec {
        table: "live_runtime_state",
        name: "ix_live_runtime_state_device_provider",
        create_sql: r"CREATE INDEX ix_live_runtime_state_device_provider ON live_runtime_state (device_id, provider)",
    },
    IndexSpec {
        table: "live_runtime_state",
        name: "ix_live_runtime_state_timeline_anchor_at",
        create_sql: r"CREATE INDEX ix_live_runtime_state_timeline_anchor_at ON live_runtime_state (timeline_anchor_at)",
    },
    IndexSpec {
        table: "live_runtime_state",
        name: "ix_live_runtime_state_run_id",
        create_sql: r"CREATE INDEX ix_live_runtime_state_run_id ON live_runtime_state (run_id)",
    },
    IndexSpec {
        table: "live_runtime_state",
        name: "ix_live_runtime_state_session_updated_version",
        create_sql: r"CREATE INDEX ix_live_runtime_state_session_updated_version ON live_runtime_state (session_id, updated_at, runtime_version)",
    },
    IndexSpec {
        table: "live_runtime_state",
        name: "ix_live_runtime_state_provider",
        create_sql: r"CREATE INDEX ix_live_runtime_state_provider ON live_runtime_state (provider)",
    },
    IndexSpec {
        table: "live_interaction_requests",
        name: "ix_live_interaction_requests_provider",
        create_sql: r"CREATE INDEX ix_live_interaction_requests_provider ON live_interaction_requests (provider)",
    },
    IndexSpec {
        table: "live_interaction_requests",
        name: "ix_live_interaction_requests_runtime_key",
        create_sql: r"CREATE INDEX ix_live_interaction_requests_runtime_key ON live_interaction_requests (runtime_key)",
    },
    IndexSpec {
        table: "live_interaction_requests",
        name: "ix_live_interaction_requests_status",
        create_sql: r"CREATE INDEX ix_live_interaction_requests_status ON live_interaction_requests (status)",
    },
    IndexSpec {
        table: "live_interaction_requests",
        name: "ix_live_interaction_requests_request_key",
        create_sql: r"CREATE UNIQUE INDEX ix_live_interaction_requests_request_key ON live_interaction_requests (request_key)",
    },
    IndexSpec {
        table: "live_interaction_requests",
        name: "ix_live_interaction_requests_session_id",
        create_sql: r"CREATE INDEX ix_live_interaction_requests_session_id ON live_interaction_requests (session_id)",
    },
    IndexSpec {
        table: "live_interaction_requests",
        name: "ix_live_interaction_requests_run_id",
        create_sql: r"CREATE INDEX ix_live_interaction_requests_run_id ON live_interaction_requests (run_id)",
    },
    IndexSpec {
        table: "live_interaction_requests",
        name: "ix_live_interaction_requests_provider_request_id",
        create_sql: r"CREATE INDEX ix_live_interaction_requests_provider_request_id ON live_interaction_requests (provider_request_id)",
    },
    IndexSpec {
        table: "live_interaction_requests",
        name: "ix_live_interactions_session_status_seen",
        create_sql: r"CREATE INDEX ix_live_interactions_session_status_seen ON live_interaction_requests (session_id, status, last_seen_at)",
    },
    IndexSpec {
        table: "live_control_leases",
        name: "ix_live_control_leases_heartbeat_at",
        create_sql: r"CREATE INDEX ix_live_control_leases_heartbeat_at ON live_control_leases (heartbeat_at)",
    },
    IndexSpec {
        table: "live_control_leases",
        name: "ix_live_control_leases_provider",
        create_sql: r"CREATE INDEX ix_live_control_leases_provider ON live_control_leases (provider)",
    },
    IndexSpec {
        table: "live_control_leases",
        name: "ix_live_control_leases_device_id",
        create_sql: r"CREATE INDEX ix_live_control_leases_device_id ON live_control_leases (device_id)",
    },
    IndexSpec {
        table: "live_launch_readiness",
        name: "ix_live_launch_readiness_created_at",
        create_sql: r"CREATE INDEX ix_live_launch_readiness_created_at ON live_launch_readiness (created_at)",
    },
    IndexSpec {
        table: "live_launch_readiness",
        name: "ix_live_launch_readiness_owner_id",
        create_sql: r"CREATE INDEX ix_live_launch_readiness_owner_id ON live_launch_readiness (owner_id)",
    },
    IndexSpec {
        table: "live_launch_readiness",
        name: "ix_live_launch_readiness_device_id",
        create_sql: r"CREATE INDEX ix_live_launch_readiness_device_id ON live_launch_readiness (device_id)",
    },
    IndexSpec {
        table: "live_launch_readiness",
        name: "ix_live_launch_readiness_expires_at",
        create_sql: r"CREATE INDEX ix_live_launch_readiness_expires_at ON live_launch_readiness (expires_at)",
    },
    IndexSpec {
        table: "live_launch_readiness",
        name: "ix_live_launch_readiness_provider",
        create_sql: r"CREATE INDEX ix_live_launch_readiness_provider ON live_launch_readiness (provider)",
    },
    IndexSpec {
        table: "live_launch_readiness",
        name: "ix_live_launch_readiness_state_expires",
        create_sql: r"CREATE INDEX ix_live_launch_readiness_state_expires ON live_launch_readiness (state, expires_at)",
    },
    IndexSpec {
        table: "live_launch_readiness",
        name: "ix_live_launch_readiness_state",
        create_sql: r"CREATE INDEX ix_live_launch_readiness_state ON live_launch_readiness (state)",
    },
    IndexSpec {
        table: "live_launch_readiness",
        name: "ix_live_launch_readiness_command_id",
        create_sql: r"CREATE INDEX ix_live_launch_readiness_command_id ON live_launch_readiness (command_id)",
    },
    IndexSpec {
        table: "live_session_live_previews",
        name: "ix_live_session_live_previews_updated",
        create_sql: r"CREATE INDEX ix_live_session_live_previews_updated ON live_session_live_previews (preview_updated_at)",
    },
    IndexSpec {
        table: "live_session_live_previews",
        name: "ix_live_session_live_previews_observation",
        create_sql: r"CREATE INDEX ix_live_session_live_previews_observation ON live_session_live_previews (last_observation_id)",
    },
    IndexSpec {
        table: "live_machine_control_operations",
        name: "ix_live_machine_control_operations_device_id",
        create_sql: r"CREATE INDEX ix_live_machine_control_operations_device_id ON live_machine_control_operations (device_id)",
    },
    IndexSpec {
        table: "live_machine_control_operations",
        name: "ix_live_machine_control_ops_command",
        create_sql: r"CREATE UNIQUE INDEX ix_live_machine_control_ops_command ON live_machine_control_operations (command_id)",
    },
    IndexSpec {
        table: "live_machine_control_operations",
        name: "ix_live_machine_control_operations_provider",
        create_sql: r"CREATE INDEX ix_live_machine_control_operations_provider ON live_machine_control_operations (provider)",
    },
    IndexSpec {
        table: "live_machine_control_operations",
        name: "ix_live_machine_control_operations_owner_id",
        create_sql: r"CREATE INDEX ix_live_machine_control_operations_owner_id ON live_machine_control_operations (owner_id)",
    },
    IndexSpec {
        table: "live_machine_control_operations",
        name: "ux_live_machine_control_provider_live_active",
        create_sql: r"CREATE UNIQUE INDEX ux_live_machine_control_provider_live_active ON live_machine_control_operations (owner_id, device_id, provider, command_type) WHERE status IN ('queued', 'running') AND provider IS NOT NULL AND command_type = 'provider.live_proof'",
    },
    IndexSpec {
        table: "live_machine_control_operations",
        name: "ix_live_machine_control_operations_expires_at",
        create_sql: r"CREATE INDEX ix_live_machine_control_operations_expires_at ON live_machine_control_operations (expires_at)",
    },
    IndexSpec {
        table: "live_machine_control_operations",
        name: "ix_live_machine_control_operations_command_type",
        create_sql: r"CREATE INDEX ix_live_machine_control_operations_command_type ON live_machine_control_operations (command_type)",
    },
    IndexSpec {
        table: "live_machine_control_operations",
        name: "ix_live_machine_control_operations_session_id",
        create_sql: r"CREATE INDEX ix_live_machine_control_operations_session_id ON live_machine_control_operations (session_id)",
    },
    IndexSpec {
        table: "live_machine_control_operations",
        name: "ix_live_machine_control_ops_owner_status",
        create_sql: r"CREATE INDEX ix_live_machine_control_ops_owner_status ON live_machine_control_operations (owner_id, status, created_at)",
    },
    IndexSpec {
        table: "live_machine_control_operations",
        name: "ix_live_machine_control_operations_command_id",
        create_sql: r"CREATE INDEX ix_live_machine_control_operations_command_id ON live_machine_control_operations (command_id)",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ix_live_session_input_receipts_device_id",
        create_sql: r"CREATE INDEX ix_live_session_input_receipts_device_id ON live_session_input_receipts (device_id)",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ix_live_session_input_receipts_created_at",
        create_sql: r"CREATE INDEX ix_live_session_input_receipts_created_at ON live_session_input_receipts (created_at)",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ix_live_session_input_receipts_payload_digest",
        create_sql: r"CREATE INDEX ix_live_session_input_receipts_payload_digest ON live_session_input_receipts (payload_digest)",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ux_live_session_input_receipts_client_request",
        create_sql: r"CREATE UNIQUE INDEX ux_live_session_input_receipts_client_request ON live_session_input_receipts (owner_id, session_id, client_request_id) WHERE client_request_id IS NOT NULL",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ix_live_session_input_receipts_thread_id",
        create_sql: r"CREATE INDEX ix_live_session_input_receipts_thread_id ON live_session_input_receipts (thread_id)",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ix_live_session_input_receipts_control_command_id",
        create_sql: r"CREATE INDEX ix_live_session_input_receipts_control_command_id ON live_session_input_receipts (control_command_id)",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ix_live_session_input_receipts_owner_id",
        create_sql: r"CREATE INDEX ix_live_session_input_receipts_owner_id ON live_session_input_receipts (owner_id)",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ix_live_session_input_receipts_delivery_request_id",
        create_sql: r"CREATE INDEX ix_live_session_input_receipts_delivery_request_id ON live_session_input_receipts (delivery_request_id)",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ix_live_session_input_receipts_expires_at",
        create_sql: r"CREATE INDEX ix_live_session_input_receipts_expires_at ON live_session_input_receipts (expires_at)",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ix_live_session_input_receipts_archive_session_input_id",
        create_sql: r"CREATE INDEX ix_live_session_input_receipts_archive_session_input_id ON live_session_input_receipts (archive_session_input_id)",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ix_live_session_input_receipts_provider",
        create_sql: r"CREATE INDEX ix_live_session_input_receipts_provider ON live_session_input_receipts (provider)",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ix_live_session_input_receipts_session_id",
        create_sql: r"CREATE INDEX ix_live_session_input_receipts_session_id ON live_session_input_receipts (session_id)",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ix_live_session_input_receipts_status",
        create_sql: r"CREATE INDEX ix_live_session_input_receipts_status ON live_session_input_receipts (status)",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ix_live_session_input_receipts_durable_event_id",
        create_sql: r"CREATE INDEX ix_live_session_input_receipts_durable_event_id ON live_session_input_receipts (durable_event_id)",
    },
    IndexSpec {
        table: "live_session_input_receipts",
        name: "ix_live_session_input_receipts_session_status_created",
        create_sql: r"CREATE INDEX ix_live_session_input_receipts_session_status_created ON live_session_input_receipts (session_id, status, created_at)",
    },
    IndexSpec {
        table: "live_console_turns",
        name: "ix_live_console_turns_state",
        create_sql: r"CREATE INDEX ix_live_console_turns_state ON live_console_turns (state)",
    },
    IndexSpec {
        table: "live_console_turns",
        name: "ix_live_console_turn_fifo",
        create_sql: r"CREATE INDEX ix_live_console_turn_fifo ON live_console_turns (thread_id, state, created_at)",
    },
    IndexSpec {
        table: "live_console_turns",
        name: "ix_live_console_turns_report_id",
        create_sql: r"CREATE INDEX ix_live_console_turns_report_id ON live_console_turns (report_id)",
    },
    IndexSpec {
        table: "live_console_turns",
        name: "ux_live_console_turn_one_owner",
        create_sql: r"CREATE UNIQUE INDEX ux_live_console_turn_one_owner ON live_console_turns (thread_id) WHERE state IN ('starting', 'active', 'draining')",
    },
    // Include the tie-breaker here. Otherwise SQLite may read through
    // later receipt-less turns looking for the next matching timestamp.
    IndexSpec {
        table: "live_console_turns",
        name: "ix_live_console_turns_session_id_first",
        create_sql: r"CREATE INDEX ix_live_console_turns_session_id_first ON live_console_turns (session_id, created_at, id)",
    },
    // Session state only needs outstanding turns. Completed history can be
    // large even when there is no active Console work on the page.
    IndexSpec {
        table: "live_console_turns",
        name: "ix_live_console_turns_outstanding",
        create_sql: r"CREATE INDEX ix_live_console_turns_outstanding ON live_console_turns (session_id) WHERE state IN ('queued', 'starting', 'active', 'draining')",
    },
    IndexSpec {
        table: "live_console_turns",
        name: "ix_live_console_turns_created_at",
        create_sql: r"CREATE INDEX ix_live_console_turns_created_at ON live_console_turns (created_at)",
    },
    IndexSpec {
        table: "live_console_turns",
        name: "ix_live_console_turns_run_id",
        create_sql: r"CREATE UNIQUE INDEX ix_live_console_turns_run_id ON live_console_turns (run_id)",
    },
    IndexSpec {
        table: "live_console_turns",
        name: "ix_live_console_turns_thread_id_latest",
        create_sql: r"CREATE INDEX ix_live_console_turns_thread_id_latest ON live_console_turns (thread_id, created_at)",
    },
    IndexSpec {
        table: "live_session_input_attachments",
        name: "ix_live_session_input_attachments_created_at",
        create_sql: r"CREATE INDEX ix_live_session_input_attachments_created_at ON live_session_input_attachments (created_at)",
    },
    IndexSpec {
        table: "live_session_input_attachments",
        name: "ix_live_session_input_attachments_session_id",
        create_sql: r"CREATE INDEX ix_live_session_input_attachments_session_id ON live_session_input_attachments (session_id)",
    },
    IndexSpec {
        table: "live_session_input_attachments",
        name: "ix_live_session_input_attachments_expires_at",
        create_sql: r"CREATE INDEX ix_live_session_input_attachments_expires_at ON live_session_input_attachments (expires_at)",
    },
    IndexSpec {
        table: "live_session_input_attachments",
        name: "ix_live_session_input_attachments_input_receipt_id",
        create_sql: r"CREATE INDEX ix_live_session_input_attachments_input_receipt_id ON live_session_input_attachments (input_receipt_id)",
    },
    IndexSpec {
        table: "live_session_input_attachments",
        name: "ix_live_session_input_attachments_owner_id",
        create_sql: r"CREATE INDEX ix_live_session_input_attachments_owner_id ON live_session_input_attachments (owner_id)",
    },
    IndexSpec {
        table: "live_session_input_attachments",
        name: "ix_live_input_attachments_receipt_created",
        create_sql: r"CREATE INDEX ix_live_input_attachments_receipt_created ON live_session_input_attachments (input_receipt_id, created_at)",
    },
    IndexSpec {
        table: "live_session_input_attachments",
        name: "ix_live_input_attachments_expiry",
        create_sql: r"CREATE INDEX ix_live_input_attachments_expiry ON live_session_input_attachments (expires_at, id)",
    },
    IndexSpec {
        table: "live_archive_outbox",
        name: "ix_live_archive_outbox_created_at",
        create_sql: r"CREATE INDEX ix_live_archive_outbox_created_at ON live_archive_outbox (created_at)",
    },
    IndexSpec {
        table: "live_archive_outbox",
        name: "ix_live_archive_outbox_kind",
        create_sql: r"CREATE INDEX ix_live_archive_outbox_kind ON live_archive_outbox (kind)",
    },
    IndexSpec {
        table: "live_archive_outbox",
        name: "ix_live_archive_outbox_drain",
        create_sql: r"CREATE INDEX ix_live_archive_outbox_drain ON live_archive_outbox (drained_at, created_at)",
    },
    IndexSpec {
        table: "live_archive_outbox",
        name: "ix_live_archive_outbox_drained_at",
        create_sql: r"CREATE INDEX ix_live_archive_outbox_drained_at ON live_archive_outbox (drained_at)",
    },
    IndexSpec {
        table: "live_heartbeat_stamps",
        name: "ix_live_heartbeat_stamps_device_id",
        create_sql: r"CREATE INDEX ix_live_heartbeat_stamps_device_id ON live_heartbeat_stamps (device_id)",
    },
    IndexSpec {
        table: "live_heartbeat_stamps",
        name: "ix_live_heartbeats_device_received",
        create_sql: r"CREATE INDEX ix_live_heartbeats_device_received ON live_heartbeat_stamps (device_id, received_at)",
    },
    IndexSpec {
        table: "live_heartbeat_stamps",
        name: "ix_live_heartbeat_stamps_received_at",
        create_sql: r"CREATE INDEX ix_live_heartbeat_stamps_received_at ON live_heartbeat_stamps (received_at)",
    },
    IndexSpec {
        table: "live_session_state",
        name: "ix_live_session_state_delegation_live",
        create_sql: r"CREATE INDEX ix_live_session_state_delegation_live ON live_session_state (delegation_valid_until, delegation_count)",
    },
    IndexSpec {
        table: "live_session_state",
        name: "ix_live_session_state_activity_live",
        create_sql: r"CREATE INDEX ix_live_session_state_activity_live ON live_session_state (activity_valid_until)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_machine_id",
        create_sql: r"CREATE INDEX ix_sessions_machine_id ON sessions (machine_id)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_raw_state",
        create_sql: r"CREATE INDEX ix_sessions_raw_state ON sessions (raw_state)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_timeline",
        create_sql: r"CREATE INDEX ix_sessions_timeline ON sessions (last_activity_at, started_at, session_id)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_render_state",
        create_sql: r"CREATE INDEX ix_sessions_render_state ON sessions (render_state)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_updated_at",
        create_sql: r"CREATE INDEX ix_sessions_updated_at ON sessions (updated_at)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_owner_timeline",
        create_sql: r"CREATE INDEX ix_sessions_owner_timeline ON sessions (owner_id, hidden_from_default_timeline, user_hidden_from_timeline, last_activity_at, session_id)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_project_provider",
        create_sql: r"CREATE INDEX ix_sessions_project_provider ON sessions (project, provider, last_activity_at)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_media_state",
        create_sql: r"CREATE INDEX ix_sessions_media_state ON sessions (media_state)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_provider_native_scope",
        create_sql: r"CREATE INDEX ix_sessions_provider_native_scope ON sessions (provider, provider_session_id, owner_id, machine_id)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_project",
        create_sql: r"CREATE INDEX ix_sessions_project ON sessions (project)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_started_at",
        create_sql: r"CREATE INDEX ix_sessions_started_at ON sessions (started_at)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_last_activity_at",
        create_sql: r"CREATE INDEX ix_sessions_last_activity_at ON sessions (last_activity_at)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_origin_kind",
        create_sql: r"CREATE INDEX ix_sessions_origin_kind ON sessions (origin_kind)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_launch_actor",
        create_sql: r"CREATE INDEX ix_sessions_launch_actor ON sessions (launch_actor)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_launch_surface",
        create_sql: r"CREATE INDEX ix_sessions_launch_surface ON sessions (launch_surface)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_is_subagent",
        create_sql: r"CREATE INDEX ix_sessions_is_subagent ON sessions (is_subagent)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_title_retry_at",
        create_sql: r"CREATE INDEX ix_sessions_title_retry_at ON sessions (title_retry_at)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_tenant_id",
        create_sql: r"CREATE INDEX ix_sessions_tenant_id ON sessions (tenant_id)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_subagent_parent_provider_session_id",
        create_sql: r"CREATE INDEX ix_sessions_subagent_parent_provider_session_id ON sessions (subagent_parent_provider_session_id)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_owner_id",
        create_sql: r"CREATE INDEX ix_sessions_owner_id ON sessions (owner_id)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_title_dependency_incident_id",
        create_sql: r"CREATE INDEX ix_sessions_title_dependency_incident_id ON sessions (title_dependency_incident_id)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_subagent_parent_source_id",
        create_sql: r"CREATE INDEX ix_sessions_subagent_parent_source_id ON sessions (subagent_parent_source_id)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_provider",
        create_sql: r"CREATE INDEX ix_sessions_provider ON sessions (provider)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_subagent_parent_session_id",
        create_sql: r"CREATE INDEX ix_sessions_subagent_parent_session_id ON sessions (subagent_parent_session_id)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_current_render_generation",
        create_sql: r"CREATE INDEX ix_sessions_current_render_generation ON sessions (current_render_generation)",
    },
    IndexSpec {
        table: "sessions",
        name: "ix_sessions_environment",
        create_sql: r"CREATE INDEX ix_sessions_environment ON sessions (environment)",
    },
    IndexSpec {
        table: "source_epochs",
        name: "ix_source_epochs_replaced_by_source_epoch",
        create_sql: r"CREATE INDEX ix_source_epochs_replaced_by_source_epoch ON source_epochs (replaced_by_source_epoch)",
    },
    IndexSpec {
        table: "source_epochs",
        name: "ix_source_epochs_identity",
        create_sql: r"CREATE INDEX ix_source_epochs_identity ON source_epochs (tenant_id, machine_id, provider, opaque_source_id, opened_at)",
    },
    IndexSpec {
        table: "source_epochs",
        name: "ix_source_epochs_state",
        create_sql: r"CREATE INDEX ix_source_epochs_state ON source_epochs (state)",
    },
    IndexSpec {
        table: "source_epochs",
        name: "ix_source_epochs_predecessor_source_epoch",
        create_sql: r"CREATE INDEX ix_source_epochs_predecessor_source_epoch ON source_epochs (predecessor_source_epoch)",
    },
    IndexSpec {
        table: "raw_objects",
        name: "ix_raw_objects_session_source_order",
        create_sql: r"CREATE INDEX ix_raw_objects_session_source_order ON raw_objects (session_id, machine_id, provider, opaque_source_id, source_epoch, range_start, envelope_id)",
    },
    IndexSpec {
        table: "raw_objects",
        name: "ix_raw_objects_object_hash",
        create_sql: r"CREATE INDEX ix_raw_objects_object_hash ON raw_objects (object_hash)",
    },
    IndexSpec {
        table: "raw_objects",
        name: "ix_raw_objects_source_epoch",
        create_sql: r"CREATE INDEX ix_raw_objects_source_epoch ON raw_objects (source_epoch)",
    },
    IndexSpec {
        table: "raw_objects",
        name: "ix_raw_objects_epoch_range",
        create_sql: r"CREATE UNIQUE INDEX ix_raw_objects_epoch_range ON raw_objects (source_epoch, range_start, range_end)",
    },
    IndexSpec {
        table: "raw_objects",
        name: "ix_raw_objects_machine_source",
        create_sql: r"CREATE INDEX ix_raw_objects_machine_source ON raw_objects (machine_id, provider, opaque_source_id, session_id)",
    },
    IndexSpec {
        table: "raw_objects",
        name: "ix_raw_objects_source_identity",
        create_sql: r"CREATE INDEX ix_raw_objects_source_identity ON raw_objects (tenant_id, machine_id, provider, opaque_source_id)",
    },
    IndexSpec {
        table: "raw_objects",
        name: "ix_raw_objects_session_id",
        create_sql: r"CREATE INDEX ix_raw_objects_session_id ON raw_objects (session_id)",
    },
    IndexSpec {
        table: "raw_objects",
        name: "ix_raw_objects_session_sealed",
        create_sql: r"CREATE INDEX ix_raw_objects_session_sealed ON raw_objects (session_id, sealed_at)",
    },
    IndexSpec {
        table: "raw_objects",
        name: "ix_raw_objects_session_commit",
        create_sql: r"CREATE INDEX ix_raw_objects_session_commit ON raw_objects (session_id, commit_seq)",
    },
    IndexSpec {
        table: "render_generations",
        name: "ix_render_generations_state",
        create_sql: r"CREATE INDEX ix_render_generations_state ON render_generations (state)",
    },
    IndexSpec {
        table: "render_generations",
        name: "ix_render_generations_session_id",
        create_sql: r"CREATE INDEX ix_render_generations_session_id ON render_generations (session_id)",
    },
    IndexSpec {
        table: "render_generations",
        name: "ix_render_generations_session_state",
        create_sql: r"CREATE INDEX ix_render_generations_session_state ON render_generations (session_id, state, updated_at)",
    },
    IndexSpec {
        table: "render_objects",
        name: "ix_render_objects_retirement_revision",
        create_sql: r"CREATE INDEX ix_render_objects_retirement_revision ON render_objects (retirement_revision)",
    },
    IndexSpec {
        table: "render_objects",
        name: "ix_render_objects_object_hash",
        create_sql: r"CREATE INDEX ix_render_objects_object_hash ON render_objects (object_hash)",
    },
    IndexSpec {
        table: "render_objects",
        name: "ix_render_objects_generation_first_order",
        create_sql: r"CREATE INDEX ix_render_objects_generation_first_order ON render_objects (generation_id, first_order_time_us, first_machine_id, first_provider, first_opaque_source_id, first_source_epoch, first_source_position, first_event_subordinal, object_id)",
    },
    IndexSpec {
        table: "render_objects",
        name: "ix_render_objects_generation_id",
        create_sql: r"CREATE INDEX ix_render_objects_generation_id ON render_objects (generation_id)",
    },
    IndexSpec {
        table: "render_objects",
        name: "ix_render_objects_session_id",
        create_sql: r"CREATE INDEX ix_render_objects_session_id ON render_objects (session_id)",
    },
    IndexSpec {
        table: "render_objects",
        name: "ix_render_objects_generation_last_order",
        create_sql: r"CREATE INDEX ix_render_objects_generation_last_order ON render_objects (generation_id, last_order_time_us, last_machine_id, last_provider, last_opaque_source_id, last_source_epoch, last_source_position, last_event_subordinal)",
    },
    IndexSpec {
        table: "render_objects",
        name: "ix_render_objects_source_envelope_id",
        create_sql: r"CREATE INDEX ix_render_objects_source_envelope_id ON render_objects (source_envelope_id)",
    },
    IndexSpec {
        table: "render_objects",
        name: "ix_render_objects_generation_commit_seq",
        create_sql: r"CREATE INDEX ix_render_objects_generation_commit_seq ON render_objects (generation_id, commit_seq)",
    },
    IndexSpec {
        table: "media_objects",
        name: "ix_media_objects_state",
        create_sql: r"CREATE INDEX ix_media_objects_state ON media_objects (state)",
    },
    IndexSpec {
        table: "session_media_refs",
        name: "ix_session_media_refs_envelope_id",
        create_sql: r"CREATE INDEX ix_session_media_refs_envelope_id ON session_media_refs (envelope_id)",
    },
    IndexSpec {
        table: "session_media_refs",
        name: "ix_session_media_refs_session_id",
        create_sql: r"CREATE INDEX ix_session_media_refs_session_id ON session_media_refs (session_id)",
    },
    IndexSpec {
        table: "session_media_refs",
        name: "ix_session_media_refs_state",
        create_sql: r"CREATE INDEX ix_session_media_refs_state ON session_media_refs (state)",
    },
    IndexSpec {
        table: "session_media_refs",
        name: "ix_session_media_refs_session_state",
        create_sql: r"CREATE INDEX ix_session_media_refs_session_state ON session_media_refs (session_id, state, id)",
    },
    IndexSpec {
        table: "session_media_refs",
        name: "ix_session_media_refs_media_hash",
        create_sql: r"CREATE INDEX ix_session_media_refs_media_hash ON session_media_refs (media_hash)",
    },
    IndexSpec {
        table: "projector_state",
        name: "ix_projector_state_completion_token",
        create_sql: r"CREATE INDEX ix_projector_state_completion_token ON projector_state (projector, last_completion_token) WHERE last_completion_token IS NOT NULL",
    },
    IndexSpec {
        table: "projector_state",
        name: "ix_projector_state_status",
        create_sql: r"CREATE INDEX ix_projector_state_status ON projector_state (status)",
    },
    IndexSpec {
        table: "projector_state",
        name: "ix_projector_state_claim_order",
        create_sql: r"CREATE INDEX ix_projector_state_claim_order ON projector_state (projector, updated_at, session_id)",
    },
    IndexSpec {
        table: "projector_state",
        name: "ix_projector_state_claim_token",
        create_sql: r"CREATE INDEX ix_projector_state_claim_token ON projector_state (claim_token)",
    },
    IndexSpec {
        table: "projector_state",
        name: "ix_projector_state_failure_token",
        create_sql: r"CREATE INDEX ix_projector_state_failure_token ON projector_state (projector, last_failure_token) WHERE last_failure_token IS NOT NULL",
    },
    IndexSpec {
        table: "projector_state",
        name: "ix_projector_state_active_claim_order",
        create_sql: r"CREATE INDEX ix_projector_state_active_claim_order ON projector_state (projector, updated_at, session_id) WHERE desired_revision > completed_revision",
    },
    IndexSpec {
        table: "projector_state",
        name: "ix_projector_state_retry_at",
        create_sql: r"CREATE INDEX ix_projector_state_retry_at ON projector_state (retry_at)",
    },
    IndexSpec {
        table: "projector_state",
        name: "ix_projector_state_claim_expires_at",
        create_sql: r"CREATE INDEX ix_projector_state_claim_expires_at ON projector_state (claim_expires_at)",
    },
    IndexSpec {
        table: "projector_state",
        name: "ix_projector_state_lag",
        create_sql: r"CREATE INDEX ix_projector_state_lag ON projector_state (projector, completed_revision, desired_revision, session_id)",
    },
    IndexSpec {
        table: "runtime_dependency_state",
        name: "ix_runtime_dependency_incident",
        create_sql: r"CREATE INDEX ix_runtime_dependency_incident ON runtime_dependency_state (use_case, state, incident_id)",
    },
    IndexSpec {
        table: "runtime_dependency_state",
        name: "ix_runtime_dependency_state_state",
        create_sql: r"CREATE INDEX ix_runtime_dependency_state_state ON runtime_dependency_state (state)",
    },
    IndexSpec {
        table: "runtime_dependency_state",
        name: "ix_runtime_dependency_state_next_probe_at",
        create_sql: r"CREATE INDEX ix_runtime_dependency_state_next_probe_at ON runtime_dependency_state (next_probe_at)",
    },
    IndexSpec {
        table: "runtime_dependency_state",
        name: "ix_runtime_dependency_state_incident_id",
        create_sql: r"CREATE INDEX ix_runtime_dependency_state_incident_id ON runtime_dependency_state (incident_id)",
    },
    IndexSpec {
        table: "runtime_dependency_state",
        name: "ix_runtime_dependency_state_probe_expires_at",
        create_sql: r"CREATE INDEX ix_runtime_dependency_state_probe_expires_at ON runtime_dependency_state (probe_expires_at)",
    },
    IndexSpec {
        table: "legacy_migration_runs",
        name: "ix_legacy_migration_runs_state",
        create_sql: r"CREATE INDEX ix_legacy_migration_runs_state ON legacy_migration_runs (state)",
    },
    IndexSpec {
        table: "session_provider_facts",
        name: "ix_session_provider_facts_session_id",
        create_sql: r"CREATE INDEX ix_session_provider_facts_session_id ON session_provider_facts (session_id)",
    },
    IndexSpec {
        table: "session_provider_facts",
        name: "ix_session_provider_facts_session_kind_latest",
        create_sql: r"CREATE INDEX ix_session_provider_facts_session_kind_latest ON session_provider_facts (session_id, kind, at, source_position)",
    },
    IndexSpec {
        table: "session_provider_facts",
        name: "ix_session_provider_facts_kind_at",
        create_sql: r"CREATE INDEX ix_session_provider_facts_kind_at ON session_provider_facts (kind, at, source_position, id)",
    },
    IndexSpec {
        table: "session_provider_facts",
        name: "ix_session_provider_facts_source_epoch",
        create_sql: r"CREATE INDEX ix_session_provider_facts_source_epoch ON session_provider_facts (source_epoch)",
    },
    IndexSpec {
        table: "legacy_migration_sessions",
        name: "ix_legacy_migration_claim",
        create_sql: r"CREATE INDEX ix_legacy_migration_claim ON legacy_migration_sessions (run_id, state, retry_at, lease_expires_at, session_id)",
    },
    IndexSpec {
        table: "legacy_migration_sessions",
        name: "ix_legacy_migration_sessions_retry_at",
        create_sql: r"CREATE INDEX ix_legacy_migration_sessions_retry_at ON legacy_migration_sessions (retry_at)",
    },
    IndexSpec {
        table: "legacy_migration_sessions",
        name: "ix_legacy_migration_sessions_claim_token",
        create_sql: r"CREATE INDEX ix_legacy_migration_sessions_claim_token ON legacy_migration_sessions (claim_token)",
    },
    IndexSpec {
        table: "legacy_migration_sessions",
        name: "ix_legacy_migration_sessions_lease_expires_at",
        create_sql: r"CREATE INDEX ix_legacy_migration_sessions_lease_expires_at ON legacy_migration_sessions (lease_expires_at)",
    },
    IndexSpec {
        table: "legacy_migration_sessions",
        name: "ix_legacy_migration_sessions_state",
        create_sql: r"CREATE INDEX ix_legacy_migration_sessions_state ON legacy_migration_sessions (state)",
    },
    IndexSpec {
        table: "render_shadow_envelopes",
        name: "ix_render_shadow_envelopes_checked_at",
        create_sql: r"CREATE INDEX ix_render_shadow_envelopes_checked_at ON render_shadow_envelopes (checked_at)",
    },
    IndexSpec {
        table: "render_shadow_envelopes",
        name: "ix_render_shadow_envelopes_provider_outcome",
        create_sql: r"CREATE INDEX ix_render_shadow_envelopes_provider_outcome ON render_shadow_envelopes (provider, outcome)",
    },
    IndexSpec {
        table: "render_shadow_envelopes",
        name: "ix_render_shadow_envelopes_session_id",
        create_sql: r"CREATE INDEX ix_render_shadow_envelopes_session_id ON render_shadow_envelopes (session_id)",
    },
];

const STORAGE_TELEMETRY_TRIGGERS: &[(&str, &str)] = &[
    (
        "storage_telemetry_raw_insert",
        r#"CREATE TRIGGER IF NOT EXISTS storage_telemetry_raw_insert
            AFTER INSERT ON raw_objects WHEN NEW.retired_at IS NULL BEGIN
                UPDATE storage_telemetry_counters SET
                    raw_count = raw_count + 1,
                    raw_bytes = raw_bytes + NEW.compressed_size,
                    raw_source_bytes = raw_source_bytes + NEW.uncompressed_size,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END"#,
    ),
    (
        "storage_telemetry_raw_update",
        r#"CREATE TRIGGER IF NOT EXISTS storage_telemetry_raw_update
            AFTER UPDATE OF retired_at, compressed_size, uncompressed_size ON raw_objects BEGIN
                UPDATE storage_telemetry_counters SET
                    raw_count = raw_count
                        - CASE WHEN OLD.retired_at IS NULL THEN 1 ELSE 0 END
                        + CASE WHEN NEW.retired_at IS NULL THEN 1 ELSE 0 END,
                    raw_bytes = raw_bytes
                        - CASE WHEN OLD.retired_at IS NULL THEN OLD.compressed_size ELSE 0 END
                        + CASE WHEN NEW.retired_at IS NULL THEN NEW.compressed_size ELSE 0 END,
                    raw_source_bytes = raw_source_bytes
                        - CASE WHEN OLD.retired_at IS NULL THEN OLD.uncompressed_size ELSE 0 END
                        + CASE WHEN NEW.retired_at IS NULL THEN NEW.uncompressed_size ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END"#,
    ),
    (
        "storage_telemetry_raw_delete",
        r#"CREATE TRIGGER IF NOT EXISTS storage_telemetry_raw_delete
            AFTER DELETE ON raw_objects WHEN OLD.retired_at IS NULL BEGIN
                UPDATE storage_telemetry_counters SET
                    raw_count = raw_count - 1,
                    raw_bytes = raw_bytes - OLD.compressed_size,
                    raw_source_bytes = raw_source_bytes - OLD.uncompressed_size,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END"#,
    ),
    (
        "storage_telemetry_render_insert",
        r#"CREATE TRIGGER IF NOT EXISTS storage_telemetry_render_insert
            AFTER INSERT ON render_objects WHEN NEW.retired_at IS NULL BEGIN
                UPDATE storage_telemetry_counters SET
                    render_count = render_count + 1,
                    render_bytes = render_bytes + NEW.compressed_size,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END"#,
    ),
    (
        "storage_telemetry_render_update",
        r#"CREATE TRIGGER IF NOT EXISTS storage_telemetry_render_update
            AFTER UPDATE OF retired_at, compressed_size ON render_objects BEGIN
                UPDATE storage_telemetry_counters SET
                    render_count = render_count
                        - CASE WHEN OLD.retired_at IS NULL THEN 1 ELSE 0 END
                        + CASE WHEN NEW.retired_at IS NULL THEN 1 ELSE 0 END,
                    render_bytes = render_bytes
                        - CASE WHEN OLD.retired_at IS NULL THEN OLD.compressed_size ELSE 0 END
                        + CASE WHEN NEW.retired_at IS NULL THEN NEW.compressed_size ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END"#,
    ),
    (
        "storage_telemetry_render_delete",
        r#"CREATE TRIGGER IF NOT EXISTS storage_telemetry_render_delete
            AFTER DELETE ON render_objects WHEN OLD.retired_at IS NULL BEGIN
                UPDATE storage_telemetry_counters SET
                    render_count = render_count - 1,
                    render_bytes = render_bytes - OLD.compressed_size,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END"#,
    ),
    (
        "storage_telemetry_media_insert",
        r#"CREATE TRIGGER IF NOT EXISTS storage_telemetry_media_insert
            AFTER INSERT ON media_objects WHEN NEW.state = 'present' BEGIN
                UPDATE storage_telemetry_counters SET
                    media_count = media_count + 1,
                    media_bytes = media_bytes + COALESCE(NEW.byte_size, 0),
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END"#,
    ),
    (
        "storage_telemetry_media_update",
        r#"CREATE TRIGGER IF NOT EXISTS storage_telemetry_media_update
            AFTER UPDATE OF state, byte_size ON media_objects BEGIN
                UPDATE storage_telemetry_counters SET
                    media_count = media_count
                        - CASE WHEN OLD.state = 'present' THEN 1 ELSE 0 END
                        + CASE WHEN NEW.state = 'present' THEN 1 ELSE 0 END,
                    media_bytes = media_bytes
                        - CASE WHEN OLD.state = 'present' THEN COALESCE(OLD.byte_size, 0) ELSE 0 END
                        + CASE WHEN NEW.state = 'present' THEN COALESCE(NEW.byte_size, 0) ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END"#,
    ),
    (
        "storage_telemetry_media_delete",
        r#"CREATE TRIGGER IF NOT EXISTS storage_telemetry_media_delete
            AFTER DELETE ON media_objects WHEN OLD.state = 'present' BEGIN
                UPDATE storage_telemetry_counters SET
                    media_count = media_count - 1,
                    media_bytes = media_bytes - COALESCE(OLD.byte_size, 0),
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END"#,
    ),
    (
        "storage_telemetry_projector_insert",
        r#"CREATE TRIGGER IF NOT EXISTS storage_telemetry_projector_insert
            AFTER INSERT ON projector_state WHEN NEW.projector = 'search-v2' BEGIN
                UPDATE storage_telemetry_counters SET
                    search_projector_rows = search_projector_rows + 1,
                    search_projector_lagging = search_projector_lagging
                        + CASE WHEN NEW.desired_revision > NEW.completed_revision THEN 1 ELSE 0 END,
                    search_projector_failed = search_projector_failed
                        + CASE WHEN NEW.status IN ('failed', 'quarantined') THEN 1 ELSE 0 END,
                    search_projector_claimed = search_projector_claimed
                        + CASE WHEN NEW.claim_token IS NOT NULL THEN 1 ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END"#,
    ),
    (
        "storage_telemetry_projector_update",
        r#"CREATE TRIGGER IF NOT EXISTS storage_telemetry_projector_update
            AFTER UPDATE OF projector, desired_revision, completed_revision, status, claim_token ON projector_state BEGIN
                UPDATE storage_telemetry_counters SET
                    search_projector_rows = search_projector_rows
                        - CASE WHEN OLD.projector = 'search-v2' THEN 1 ELSE 0 END
                        + CASE WHEN NEW.projector = 'search-v2' THEN 1 ELSE 0 END,
                    search_projector_lagging = search_projector_lagging
                        - CASE WHEN OLD.projector = 'search-v2'
                            AND OLD.desired_revision > OLD.completed_revision THEN 1 ELSE 0 END
                        + CASE WHEN NEW.projector = 'search-v2'
                            AND NEW.desired_revision > NEW.completed_revision THEN 1 ELSE 0 END,
                    search_projector_failed = search_projector_failed
                        - CASE WHEN OLD.projector = 'search-v2' AND OLD.status IN ('failed', 'quarantined') THEN 1 ELSE 0 END
                        + CASE WHEN NEW.projector = 'search-v2' AND NEW.status IN ('failed', 'quarantined') THEN 1 ELSE 0 END,
                    search_projector_claimed = search_projector_claimed
                        - CASE WHEN OLD.projector = 'search-v2' AND OLD.claim_token IS NOT NULL THEN 1 ELSE 0 END
                        + CASE WHEN NEW.projector = 'search-v2' AND NEW.claim_token IS NOT NULL THEN 1 ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END"#,
    ),
    (
        "storage_telemetry_projector_delete",
        r#"CREATE TRIGGER IF NOT EXISTS storage_telemetry_projector_delete
            AFTER DELETE ON projector_state WHEN OLD.projector = 'search-v2' BEGIN
                UPDATE storage_telemetry_counters SET
                    search_projector_rows = search_projector_rows - 1,
                    search_projector_lagging = search_projector_lagging
                        - CASE WHEN OLD.desired_revision > OLD.completed_revision THEN 1 ELSE 0 END,
                    search_projector_failed = search_projector_failed
                        - CASE WHEN OLD.status IN ('failed', 'quarantined') THEN 1 ELSE 0 END,
                    search_projector_claimed = search_projector_claimed
                        - CASE WHEN OLD.claim_token IS NOT NULL THEN 1 ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END"#,
    ),
];

/// Open (or create) the catalog SQLite database at `db_path` and ensure it is
/// initialized or upgraded to `CATALOG_SCHEMA_VERSION`.
pub fn initialize_catalog_schema(db_path: &Path) -> Result<CatalogSchemaInit, StoreError> {
    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| {
                StoreError::Sqlite(format!(
                    "failed to create catalog parent dir {}: {err}",
                    parent.display()
                ))
            })?;
        }
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    initialize_catalog_schema_on_conn(&conn)
}

/// Configure connection PRAGMAs and initialize or idempotently upgrade the
/// catalog schema on an already-open read-write `Connection`.
pub fn initialize_catalog_schema_on_conn(
    conn: &Connection,
) -> Result<CatalogSchemaInit, StoreError> {
    configure_writer_pragmas(conn)?;

    let existing_tables = list_user_tables(conn)?;
    let has_meta_table = existing_tables.contains("catalog_meta");
    let user_version = read_user_version(conn)?;
    let mut migrated_from_version: Option<i64> = None;

    if has_meta_table {
        let meta = read_raw_catalog_meta(conn)?;
        validate_catalog_meta_fields(&meta)?;
        if user_version != meta.schema_version {
            return Err(StoreError::Sqlite(format!(
                "PRAGMA user_version={user_version} does not match catalog_meta.schema_version={}",
                meta.schema_version
            )));
        }
        if meta.schema_version > CATALOG_SCHEMA_VERSION {
            return Err(StoreError::Sqlite(format!(
                "catalog schema_version={} is newer than supported version={CATALOG_SCHEMA_VERSION}",
                meta.schema_version
            )));
        }
        if meta.schema_version < CATALOG_SCHEMA_VERSION {
            migrate_catalog_schema(conn, meta.schema_version)?;
            migrated_from_version = Some(meta.schema_version);
        }
    } else if user_version != 0 {
        return Err(StoreError::Sqlite(format!(
            "PRAGMA user_version={user_version} is set but catalog_meta is missing"
        )));
    }

    // Fast path: empty database replays all declared DDL + catalog_meta in one transaction.
    let created_fresh = if existing_tables.is_empty() && user_version == 0 {
        replay_fresh_schema_if_empty(conn)?
    } else {
        false
    };

    let mut added_columns: Vec<(String, String)> = Vec::new();
    if !created_fresh {
        let mut live_tables = list_user_tables(conn)?;
        create_missing_tables(conn, &live_tables)?;
        added_columns = apply_safe_additive_columns(conn, &live_tables)?;
        live_tables = list_user_tables(conn)?;

        if has_meta_table {
            reconcile_console_done_and_drop_user_state(conn)?;
            reconcile_console_run_origins(conn)?;
            reconcile_receipt_origins(conn)?;
        }

        retire_abandoned_console_turns(conn)?;
        mirror_user_hides_from_catalog(conn)?;
        create_missing_declared_indexes(conn)?;
        drop_retired_indexes(conn)?;
        drop_retired_tables(conn)?;
        drop_retired_fact_reducer_tables(conn)?;

        if !has_meta_table && live_tables.contains("catalog_meta") {
            insert_initial_catalog_meta(conn)?;
        }
    }

    retire_cursor_transcript_twins(conn)?;
    reconcile_session_render_state(conn)?;
    reconcile_vocabulary(conn)?;
    initialize_storage_telemetry_accounting(conn)?;

    let final_user_version = read_user_version(conn)?;
    let final_meta = read_raw_catalog_meta(conn)?;
    validate_catalog_meta_fields(&final_meta)?;
    if final_meta.schema_version != CATALOG_SCHEMA_VERSION {
        return Err(StoreError::Sqlite(format!(
            "catalog_meta.schema_version={} does not match expected {CATALOG_SCHEMA_VERSION}",
            final_meta.schema_version
        )));
    }
    if final_user_version != CATALOG_SCHEMA_VERSION {
        return Err(StoreError::Sqlite(format!(
            "PRAGMA user_version={final_user_version} does not match expected {CATALOG_SCHEMA_VERSION}"
        )));
    }

    Ok(CatalogSchemaInit {
        catalog_id: final_meta.catalog_id,
        schema_version: final_meta.schema_version,
        commit_seq: final_meta.commit_seq,
        created_at: final_meta.created_at,
        updated_at: final_meta.updated_at,
        created_fresh,
        migrated_from_version,
        added_columns,
    })
}

/// Read `PRAGMA user_version` and `catalog_meta` from any open connection.
pub fn read_observed_catalog_meta(conn: &Connection) -> Result<ObservedCatalogMeta, StoreError> {
    let user_version = read_user_version(conn)?;
    let (catalog_id, meta_schema_version): (String, i64) = conn.query_row(
        "SELECT catalog_id, schema_version FROM catalog_meta WHERE singleton = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(ObservedCatalogMeta {
        user_version,
        meta_schema_version,
        catalog_id,
    })
}

/// Observe the database's schema markers and evaluate them against `fence`.
/// Pins `catalog_id` into `fence` when compatible.
pub fn verify_schema_fence(
    conn: &Connection,
    fence: &mut SchemaFenceState,
) -> Result<ObservedCatalogMeta, StoreError> {
    let observed = read_observed_catalog_meta(conn)?;
    match fence.evaluate(&observed) {
        FenceVerdict::Compatible => {
            fence.pin_catalog_id(observed.catalog_id.clone());
            Ok(observed)
        }
        FenceVerdict::SchemaMismatch { reason } => Err(StoreError::Sqlite(format!(
            "catalog schema mismatch: {reason}"
        ))),
        FenceVerdict::CatalogIdentityChanged { expected, observed } => Err(StoreError::Sqlite(
            format!("catalog identity changed: expected {expected}, observed {observed}"),
        )),
    }
}

fn configure_writer_pragmas(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 30000;
         PRAGMA wal_autocheckpoint = 0;
         PRAGMA journal_size_limit = 134217728;
         PRAGMA temp_store = MEMORY;",
    )?;
    Ok(())
}

fn run_immediate_tx<T, F>(conn: &Connection, f: F) -> Result<T, StoreError>
where
    F: FnOnce(&Connection) -> Result<T, StoreError>,
{
    if !conn.is_autocommit() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    match f(conn) {
        Ok(value) => {
            if let Err(err) = conn.execute_batch("COMMIT") {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Err(StoreError::from(err));
            }
            Ok(value)
        }
        Err(err) => {
            if !conn.is_autocommit() {
                let _ = conn.execute_batch("ROLLBACK");
            }
            Err(err)
        }
    }
}

fn read_user_version(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

fn list_user_tables(conn: &Connection) -> Result<HashSet<String>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = HashSet::new();
    for row in rows {
        out.insert(row?);
    }
    Ok(out)
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn list_table_columns(conn: &Connection, table_name: &str) -> Result<HashSet<String>, StoreError> {
    let quoted = quote_ident(table_name);
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({quoted})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    let mut out = HashSet::new();
    for row in rows {
        out.insert(row?);
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct RawCatalogMeta {
    catalog_id: String,
    schema_version: i64,
    commit_seq: i64,
    created_at: String,
    updated_at: String,
}

fn read_raw_catalog_meta(conn: &Connection) -> Result<RawCatalogMeta, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT singleton, catalog_id, schema_version, commit_seq, created_at, updated_at          FROM catalog_meta",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            RawCatalogMeta {
                catalog_id: row.get(1)?,
                schema_version: row.get(2)?,
                commit_seq: row.get(3)?,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
            },
        ))
    })?;
    let mut found = Vec::new();
    for row in rows {
        found.push(row?);
    }
    if found.len() != 1 {
        return Err(StoreError::Sqlite(format!(
            "catalog_meta must contain exactly one row; found {}",
            found.len()
        )));
    }
    let (singleton, meta) = found.pop().expect("len checked == 1");
    if singleton != 1 {
        return Err(StoreError::Sqlite(format!(
            "catalog_meta.singleton must be 1; found {singleton}"
        )));
    }
    Ok(meta)
}

fn validate_catalog_meta_fields(meta: &RawCatalogMeta) -> Result<(), StoreError> {
    Uuid::parse_str(&meta.catalog_id).map_err(|_| {
        StoreError::Sqlite(format!(
            "catalog_meta.catalog_id is not a valid UUID: {}",
            meta.catalog_id
        ))
    })?;
    if meta.schema_version <= 0 {
        return Err(StoreError::Sqlite(format!(
            "catalog_meta.schema_version must be positive; found {}",
            meta.schema_version
        )));
    }
    if meta.commit_seq < 0 {
        return Err(StoreError::Sqlite(format!(
            "catalog_meta.commit_seq must be non-negative; found {}",
            meta.commit_seq
        )));
    }
    if chrono::DateTime::parse_from_rfc3339(meta.created_at.trim()).is_err()
        || chrono::DateTime::parse_from_rfc3339(meta.updated_at.trim()).is_err()
    {
        return Err(StoreError::Sqlite(
            "catalog_meta timestamps must be timezone-aware ISO-8601".to_string(),
        ));
    }
    Ok(())
}

/// Retire every Cursor transcript-file session whose store copy renders, matching
/// `server/zerg/catalogd/schema.py:retire_cursor_transcript_twins`.
fn retire_cursor_transcript_twins(conn: &Connection) -> Result<usize, StoreError> {
    let tables = list_user_tables(conn)?;
    if !tables.contains("sessions") {
        return Ok(0);
    }
    let candidates: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT session_id FROM sessions \
             WHERE provider = 'cursor' \
               AND session_id = provider_session_id \
               AND render_state != 'retired'",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let mut twins: Vec<String> = Vec::new();
    for conversation in candidates {
        let store_key = longhouse_catalog_core::envelope::cursor_store_session_id(&conversation);
        let store_ready: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM sessions \
                 WHERE session_id = ?1 AND provider = 'cursor' AND render_state = 'ready'",
                params![store_key],
                |row| row.get(0),
            )
            .optional()?;
        if store_ready.is_some() {
            twins.push(conversation);
        }
    }
    if twins.is_empty() {
        return Ok(0);
    }
    let observed_at = Utc::now();
    let mut retired = 0usize;
    for chunk in twins.chunks(200) {
        run_immediate_tx(conn, |tx| {
            for conversation in chunk {
                crate::store_raw_lineage::retire_cursor_transcript_twin(
                    tx,
                    conversation,
                    Some(conversation.as_str()),
                    observed_at,
                )?;
                retired += 1;
            }
            Ok(())
        })?;
    }
    Ok(retired)
}

fn replay_fresh_schema_if_empty(conn: &Connection) -> Result<bool, StoreError> {
    run_immediate_tx(conn, |tx| {
        let object_count: i64 =
            tx.query_row("SELECT COUNT(*) FROM sqlite_master", [], |row| row.get(0))?;
        let uv = read_user_version(tx)?;
        if object_count != 0 || uv != 0 {
            return Ok(false);
        }
        for table in SCHEMA_TABLES {
            tx.execute_batch(table.create_sql)?;
        }
        for index in SCHEMA_INDEXES {
            tx.execute_batch(index.create_sql)?;
        }
        insert_catalog_meta_row(tx)?;
        tx.execute_batch(&format!("PRAGMA user_version = {CATALOG_SCHEMA_VERSION};"))?;
        Ok(true)
    })
}

fn insert_initial_catalog_meta(conn: &Connection) -> Result<(), StoreError> {
    run_immediate_tx(conn, |tx| {
        let existing: i64 =
            tx.query_row("SELECT COUNT(*) FROM catalog_meta", [], |row| row.get(0))?;
        if existing == 0 {
            insert_catalog_meta_row(tx)?;
            tx.execute_batch(&format!("PRAGMA user_version = {CATALOG_SCHEMA_VERSION};"))?;
        }
        Ok(())
    })
}

fn insert_catalog_meta_row(tx: &Connection) -> Result<(), StoreError> {
    let now_iso = format_python_utc_iso(Utc::now());
    let catalog_id = Uuid::new_v4().hyphenated().to_string();
    tx.execute(
        "INSERT INTO catalog_meta (            singleton, catalog_id, schema_version, commit_seq, created_at, updated_at,             fact_reducer_generation, render_state_generation, subagent_parent_generation,             human_root_worker_flag_generation, vocabulary_generation, console_done_generation,             console_run_origin_generation, receipt_origin_generation         ) VALUES (1, ?1, ?2, 0, ?3, ?3, NULL, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            catalog_id,
            CATALOG_SCHEMA_VERSION,
            now_iso,
            SESSION_RENDER_STATE_GENERATION,
            SUBAGENT_PARENT_GENERATION,
            HUMAN_ROOT_WORKER_FLAG_GENERATION,
            VOCABULARY_GENERATION,
            CONSOLE_DONE_GENERATION,
            CONSOLE_RUN_ORIGIN_GENERATION,
            RECEIPT_ORIGIN_GENERATION,
        ],
    )?;
    Ok(())
}

fn create_missing_tables(
    conn: &Connection,
    existing_tables: &HashSet<String>,
) -> Result<(), StoreError> {
    let missing: Vec<&TableSpec> = SCHEMA_TABLES
        .iter()
        .filter(|t| !existing_tables.contains(t.name))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    run_immediate_tx(conn, |tx| {
        let live = list_user_tables(tx)?;
        for table in missing {
            if !live.contains(table.name) {
                tx.execute_batch(table.create_sql)?;
            }
        }
        Ok(())
    })
}

fn single_column_unique_index_columns() -> HashSet<(&'static str, &'static str)> {
    let mut out = HashSet::new();
    for idx in SCHEMA_INDEXES {
        let sql = idx.create_sql.trim();
        let upper = sql.to_ascii_uppercase();
        if !upper.starts_with("CREATE UNIQUE INDEX ") || upper.contains(" WHERE ") {
            continue;
        }
        if let (Some(open), Some(close)) = (sql.find('('), sql.rfind(')')) {
            let inner = sql[open + 1..close].trim();
            if !inner.contains(',') {
                let col = inner.trim_matches('"').trim();
                if !col.is_empty() {
                    out.insert((idx.table, col));
                }
            }
        }
    }
    out
}

fn derive_table_columns(
    table: &TableSpec,
    unique_index_cols: &HashSet<(&'static str, &'static str)>,
) -> Vec<DerivedColumn> {
    let lines: Vec<&str> = table
        .create_sql
        .lines()
        .skip(1)
        .map(|l| l.trim().trim_end_matches(',').trim())
        .filter(|l| !l.is_empty() && *l != ")")
        .collect();

    let mut pk_cols: HashSet<String> = HashSet::new();
    let mut unique_cols: HashSet<String> = HashSet::new();
    let mut fk_cols: HashSet<String> = HashSet::new();
    let mut raw_cols: Vec<(String, String)> = Vec::new();

    for line in &lines {
        let upper = line.to_ascii_uppercase();
        if upper.starts_with("PRIMARY KEY (") {
            if let (Some(open), Some(close)) = (line.find('('), line.rfind(')')) {
                for col in line[open + 1..close].split(',') {
                    pk_cols.insert(col.trim().trim_matches('"').to_string());
                }
            }
        } else if upper.starts_with("FOREIGN KEY")
            || (upper.starts_with("CONSTRAINT ") && upper.contains("FOREIGN KEY"))
        {
            if let Some(fk_pos) = upper.find("FOREIGN KEY") {
                let rest = &line[fk_pos..];
                if let (Some(open), Some(close)) = (rest.find('('), rest.find(')')) {
                    for col in rest[open + 1..close].split(',') {
                        fk_cols.insert(col.trim().trim_matches('"').to_string());
                    }
                }
            }
        } else if upper.starts_with("UNIQUE (") {
            if let (Some(open), Some(close)) = (line.find('('), line.rfind(')')) {
                let cols: Vec<String> = line[open + 1..close]
                    .split(',')
                    .map(|c| c.trim().trim_matches('"').to_string())
                    .filter(|c| !c.is_empty())
                    .collect();
                if cols.len() == 1 {
                    unique_cols.insert(cols[0].clone());
                }
            }
        } else if upper.starts_with("CONSTRAINT ") || upper.starts_with("CHECK ") {
            // Table-level constraint, not a column definition.
        } else if let Some(first_tok) = line.split_whitespace().next() {
            let col_name = first_tok.trim_matches('"').to_string();
            raw_cols.push((col_name, (*line).to_string()));
        }
    }

    raw_cols
        .into_iter()
        .map(|(name, ddl)| {
            let upper = ddl.to_ascii_uppercase();
            let unsafe_reason = if pk_cols.contains(&name) || upper.contains(" PRIMARY KEY") {
                Some("primary key")
            } else if unique_cols.contains(&name)
                || upper.contains(" UNIQUE")
                || unique_index_cols.contains(&(table.name, name.as_str()))
            {
                Some("unique constraint")
            } else if fk_cols.contains(&name) || upper.contains(" REFERENCES ") {
                Some("foreign key")
            } else if upper.contains(" NOT NULL") && !upper.contains(" DEFAULT ") {
                Some("NOT NULL without a server default")
            } else if upper.contains("CURRENT_TIMESTAMP") {
                Some("non-constant server default")
            } else {
                None
            };
            DerivedColumn {
                name,
                ddl,
                unsafe_reason,
            }
        })
        .collect()
}

fn apply_safe_additive_columns(
    conn: &Connection,
    existing_tables: &HashSet<String>,
) -> Result<Vec<(String, String)>, StoreError> {
    let unique_index_cols = single_column_unique_index_columns();
    let mut pending: Vec<(String, String, String)> = Vec::new();
    let mut unsafe_cols: Vec<String> = Vec::new();

    for table in SCHEMA_TABLES {
        if !existing_tables.contains(table.name) {
            continue;
        }
        let live_cols = list_table_columns(conn, table.name)?;
        for col in derive_table_columns(table, &unique_index_cols) {
            if live_cols.contains(&col.name) {
                continue;
            }
            if let Some(reason) = col.unsafe_reason {
                unsafe_cols.push(format!("{}.{} ({reason})", table.name, col.name));
            } else {
                pending.push((table.name.to_string(), col.name, col.ddl));
            }
        }
    }

    if !unsafe_cols.is_empty() {
        unsafe_cols.sort();
        return Err(StoreError::Sqlite(format!(
            "catalog requires an explicit migration for: {}",
            unsafe_cols.join(", ")
        )));
    }

    if pending.is_empty() {
        return Ok(Vec::new());
    }

    run_immediate_tx(conn, |tx| {
        for (table_name, _col_name, col_ddl) in &pending {
            let quoted_table = quote_ident(table_name);
            tx.execute_batch(&format!(
                "ALTER TABLE {quoted_table} ADD COLUMN {col_ddl};"
            ))?;
        }
        Ok(())
    })?;

    Ok(pending
        .into_iter()
        .map(|(table, col, _)| (table, col))
        .collect())
}

fn create_missing_declared_indexes(conn: &Connection) -> Result<(), StoreError> {
    let mut stmt = conn.prepare("SELECT tbl_name, name FROM sqlite_master WHERE type = 'index'")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut existing: HashSet<(String, String)> = HashSet::new();
    for row in rows {
        existing.insert(row?);
    }
    drop(stmt);

    let missing: Vec<&IndexSpec> = SCHEMA_INDEXES
        .iter()
        .filter(|idx| !existing.contains(&(idx.table.to_string(), idx.name.to_string())))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }

    run_immediate_tx(conn, |tx| {
        for idx in missing {
            let sql = idx
                .create_sql
                .replacen("CREATE UNIQUE INDEX ", "CREATE UNIQUE INDEX IF NOT EXISTS ", 1)
                .replacen("CREATE INDEX ", "CREATE INDEX IF NOT EXISTS ", 1);
            tx.execute_batch(&sql)?;
        }
        Ok(())
    })
}

fn drop_indexes_using_columns(
    tx: &Connection,
    table_name: &str,
    dropped_columns: &HashSet<&str>,
) -> Result<(), StoreError> {
    let quoted_table = quote_ident(table_name);
    let mut stmt = tx.prepare(&format!("PRAGMA index_list({quoted_table})"))?;
    let indexes: Vec<(String, String)> = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);

    for (index_name, origin) in indexes {
        if origin != "c" {
            continue;
        }
        let quoted_idx = quote_ident(&index_name);
        let mut info_stmt = tx.prepare(&format!("PRAGMA index_info({quoted_idx})"))?;
        let cols: Vec<Option<String>> = info_stmt
            .query_map([], |row| row.get::<_, Option<String>>(2))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(info_stmt);

        if cols
            .iter()
            .flatten()
            .any(|col| dropped_columns.contains(col.as_str()))
        {
            tx.execute_batch(&format!("DROP INDEX IF EXISTS {quoted_idx};"))?;
        }
    }
    Ok(())
}

fn migrate_catalog_schema(conn: &Connection, from_version: i64) -> Result<(), StoreError> {
    for current_version in from_version..CATALOG_SCHEMA_VERSION {
        let next_version = current_version + 1;
        let now_iso = format_python_utc_iso(Utc::now());
        run_immediate_tx(conn, |tx| {
            let durable_version: i64 = tx.query_row(
                "SELECT schema_version FROM catalog_meta WHERE singleton = 1",
                [],
                |row| row.get(0),
            )?;
            let uv = read_user_version(tx)?;
            if durable_version != current_version || uv != current_version {
                return Err(StoreError::Sqlite(
                    "catalog schema markers changed during migration".to_string(),
                ));
            }
            match current_version {
                1 => migrate_v1_hide_empty_human_launch_shells(tx)?,
                2 => migrate_v2_replace_session_messages(tx)?,
                3 => migrate_v3_enforce_provider_session_alias_routing(tx)?,
                4 => migrate_v4_drop_loop_mode_columns(tx)?,
                other => {
                    return Err(StoreError::Sqlite(format!(
                        "missing catalog schema migration {other}->{next_version}"
                    )));
                }
            }
            tx.execute(
                "UPDATE catalog_meta SET schema_version = ?1, updated_at = ?2 WHERE singleton = 1",
                params![next_version, now_iso],
            )?;
            tx.execute_batch(&format!("PRAGMA user_version = {next_version};"))?;
            Ok(())
        })?;
    }
    Ok(())
}

fn migrate_v1_hide_empty_human_launch_shells(tx: &Connection) -> Result<(), StoreError> {
    let tables = list_user_tables(tx)?;
    let human_launch = "(launch_actor IN ('user', 'human_ui', 'human_shell')                         OR launch_surface IN ('web', 'ios', 'console', 'terminal', 'api'))";
    for table in ["live_session_catalog", "live_timeline_cards", "sessions"] {
        if tables.contains(table) {
            tx.execute_batch(&format!(
                "UPDATE {table} SET hidden_from_default_timeline = 1                  WHERE hidden_from_default_timeline = 0 AND transcript_revision = 0                    AND user_messages = 0 AND assistant_messages = 0 AND tool_calls = 0                    AND {human_launch};"
            ))?;
        }
    }
    Ok(())
}

fn migrate_v2_replace_session_messages(tx: &Connection) -> Result<(), StoreError> {
    tx.execute_batch("DROP TABLE IF EXISTS session_messages;")?;
    Ok(())
}

fn migrate_v3_enforce_provider_session_alias_routing(tx: &Connection) -> Result<(), StoreError> {
    let tables = list_user_tables(tx)?;
    if !tables.contains("live_session_thread_aliases") {
        return Ok(());
    }
    tx.execute_batch(
        "DELETE FROM live_session_thread_aliases
         WHERE id IN (
             WITH ranked AS (
                 SELECT
                     id,
                     ROW_NUMBER() OVER (
                         PARTITION BY provider, alias_value
                         ORDER BY last_seen_at DESC, id DESC
                     ) AS rn
                 FROM live_session_thread_aliases
                 WHERE alias_kind = 'provider_session_id'
             )
             SELECT id FROM ranked WHERE rn > 1
         );
         CREATE UNIQUE INDEX IF NOT EXISTS ux_live_thread_aliases_provider_session_routing
         ON live_session_thread_aliases(provider, alias_value)
         WHERE alias_kind = 'provider_session_id';",
    )?;
    Ok(())
}

fn migrate_v4_drop_loop_mode_columns(tx: &Connection) -> Result<(), StoreError> {
    let mut tables: Vec<String> = list_user_tables(tx)?.into_iter().collect();
    tables.sort();
    let drop_set: HashSet<&str> = ["loop_mode"].into_iter().collect();
    for table in tables {
        let cols = list_table_columns(tx, &table)?;
        if cols.contains("loop_mode") {
            drop_indexes_using_columns(tx, &table, &drop_set)?;
            let quoted = quote_ident(&table);
            tx.execute_batch(&format!("ALTER TABLE {quoted} DROP COLUMN loop_mode;"))?;
        }
    }
    Ok(())
}

fn drop_retired_indexes(conn: &Connection) -> Result<(), StoreError> {
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'index'")?;
    let existing: HashSet<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<HashSet<_>, _>>()?;
    drop(stmt);

    let to_drop: Vec<&str> = RETIRED_INDEXES
        .iter()
        .copied()
        .filter(|name| existing.contains(*name))
        .collect();
    if to_drop.is_empty() {
        return Ok(());
    }
    run_immediate_tx(conn, |tx| {
        for name in to_drop {
            tx.execute_batch(&format!("DROP INDEX IF EXISTS {name};"))?;
        }
        Ok(())
    })
}

fn drop_retired_tables(conn: &Connection) -> Result<(), StoreError> {
    let existing = list_user_tables(conn)?;
    let to_drop: Vec<&str> = RETIRED_TABLES
        .iter()
        .copied()
        .filter(|name| existing.contains(*name))
        .collect();
    if to_drop.is_empty() {
        return Ok(());
    }
    run_immediate_tx(conn, |tx| {
        for name in to_drop {
            tx.execute_batch(&format!("DROP TABLE IF EXISTS {name};"))?;
        }
        Ok(())
    })
}

fn drop_retired_fact_reducer_tables(conn: &Connection) -> Result<(), StoreError> {
    let existing = list_user_tables(conn)?;
    let meta_cols = list_table_columns(conn, "catalog_meta")?;
    let has_marker = meta_cols.contains("fact_reducer_generation");
    let marker: Option<String> = if has_marker {
        conn.query_row(
            "SELECT fact_reducer_generation FROM catalog_meta WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .optional()?
        .flatten()
    } else {
        None
    };
    let has_retired_table = RETIRED_FACT_REDUCER_TABLES
        .iter()
        .any(|name| existing.contains(*name));
    if !has_retired_table && marker.is_none() {
        return Ok(());
    }
    run_immediate_tx(conn, |tx| {
        for name in RETIRED_FACT_REDUCER_TABLES {
            tx.execute_batch(&format!("DROP TABLE IF EXISTS {name};"))?;
        }
        if has_marker {
            tx.execute(
                "UPDATE catalog_meta SET fact_reducer_generation = NULL WHERE singleton = 1",
                [],
            )?;
        }
        Ok(())
    })
}

fn reconcile_console_done_and_drop_user_state(conn: &Connection) -> Result<(), StoreError> {
    run_immediate_tx(conn, |tx| {
        let marker: Option<Option<String>> = tx
            .query_row(
                "SELECT console_done_generation FROM catalog_meta WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(current_marker) = marker else {
            return Ok(());
        };
        if current_marker.as_deref() == Some(CONSOLE_DONE_GENERATION) {
            return Ok(());
        }

        let now = Utc::now();
        let now_iso = format_python_utc_iso(now);
        let unread_cutoff_iso = format_python_utc_iso(now - Duration::days(30));
        let tables = list_user_tables(tx)?;

        if tables.contains("live_session_catalog") {
            let cat_cols = list_table_columns(tx, "live_session_catalog")?;
            if cat_cols.contains("user_state") {
                tx.execute(
                    "UPDATE live_session_catalog                      SET user_hidden_from_timeline = 1,                          user_hidden_at = COALESCE(user_hidden_at, updated_at, ?1)                      WHERE user_state IN ('archived', 'snoozed')                        AND COALESCE(user_hidden_from_timeline, 0) = 0",
                    [&now_iso],
                )?;
                if tables.contains("live_timeline_cards") {
                    tx.execute(
                        "UPDATE live_timeline_cards                          SET user_hidden_from_timeline = 1,                              user_hidden_at = COALESCE(user_hidden_at, ?1)                          WHERE session_id IN (                              SELECT session_id FROM live_session_catalog                              WHERE user_state IN ('archived', 'snoozed')                          ) AND COALESCE(user_hidden_from_timeline, 0) = 0",
                        [&now_iso],
                    )?;
                }
            }

            if tables.contains("live_session_launch_attempts") {
                tx.execute_batch(
                    "UPDATE live_session_catalog
                     SET origin_kind = 'console'
                     WHERE origin_kind IS NULL
                       AND (
                         EXISTS (
                           SELECT 1 FROM live_session_launch_attempts la
                           WHERE la.session_id = live_session_catalog.session_id
                             AND la.execution_lifetime = 'one_shot'
                         ) OR (
                           launch_surface IN ('web', 'ios', 'api')
                           AND NOT EXISTS (
                             SELECT 1 FROM live_session_launch_attempts la
                             WHERE la.session_id = live_session_catalog.session_id
                               AND la.execution_lifetime = 'live_control'
                           )
                         )
                       );",
                )?;
            } else {
                tx.execute_batch(
                    "UPDATE live_session_catalog
                     SET origin_kind = 'console'
                     WHERE origin_kind IS NULL AND launch_surface IN ('web', 'ios', 'api');",
                )?;
            }

            let active_turn_clause = if tables.contains("live_console_turns") {
                "EXISTS (SELECT 1 FROM live_console_turns t                  WHERE t.session_id = live_session_catalog.session_id                    AND t.state IN ('queued', 'starting', 'active', 'draining'))"
            } else {
                "0"
            };
            let pending_interaction_clause = if tables.contains("live_interaction_requests") {
                "EXISTS (SELECT 1 FROM live_interaction_requests ir                  WHERE ir.session_id = live_session_catalog.session_id                    AND ir.status = 'pending')"
            } else {
                "0"
            };
            tx.execute(
                &format!(
                    "UPDATE live_session_catalog                      SET done_at = COALESCE(last_console_result_at, last_activity_at, started_at, ?1)                      WHERE done_at IS NULL                        AND NOT (                          COALESCE(origin_kind, '') = 'console'                          AND closed_at IS NULL                          AND ({active_turn_clause} OR {pending_interaction_clause} OR (                            COALESCE(hidden_from_default_timeline, 0) = 0                            AND COALESCE(user_hidden_from_timeline, 0) = 0                            AND last_console_result_at IS NOT NULL                            AND (last_read_at IS NULL OR last_console_result_at > last_read_at)                            AND last_console_result_at >= ?2                          ))                        )"
                ),
                params![now_iso, unread_cutoff_iso],
            )?;

            let cat_drop_candidates = ["user_state", "user_state_at"];
            let cat_drops: HashSet<&str> = cat_drop_candidates
                .into_iter()
                .filter(|c| cat_cols.contains(*c))
                .collect();
            if !cat_drops.is_empty() {
                drop_indexes_using_columns(tx, "live_session_catalog", &cat_drops)?;
                let mut sorted: Vec<&str> = cat_drops.into_iter().collect();
                sorted.sort();
                for col in sorted {
                    let quoted_col = quote_ident(col);
                    tx.execute_batch(&format!(
                        "ALTER TABLE \"live_session_catalog\" DROP COLUMN {quoted_col};"
                    ))?;
                }
            }
        }

        if tables.contains("sessions") {
            let st_cols = list_table_columns(tx, "sessions")?;
            if st_cols.contains("user_state") {
                tx.execute(
                    "UPDATE sessions                      SET user_hidden_from_timeline = 1,                          user_hidden_at = COALESCE(user_hidden_at, updated_at, ?1)                      WHERE user_state IN ('archived', 'snoozed')                        AND COALESCE(user_hidden_from_timeline, 0) = 0",
                    [&now_iso],
                )?;
            }
            let st_drop_candidates = [
                "user_state",
                "last_console_result_at",
                "last_console_result_outcome",
                "last_read_at",
            ];
            let st_drops: HashSet<&str> = st_drop_candidates
                .into_iter()
                .filter(|c| st_cols.contains(*c))
                .collect();
            if !st_drops.is_empty() {
                drop_indexes_using_columns(tx, "sessions", &st_drops)?;
                let mut sorted: Vec<&str> = st_drops.into_iter().collect();
                sorted.sort();
                for col in sorted {
                    let quoted_col = quote_ident(col);
                    tx.execute_batch(&format!(
                        "ALTER TABLE \"sessions\" DROP COLUMN {quoted_col};"
                    ))?;
                }
            }
        }

        tx.execute(
            "UPDATE catalog_meta SET console_done_generation = ?1 WHERE singleton = 1",
            [CONSOLE_DONE_GENERATION],
        )?;
        Ok(())
    })
}

fn reconcile_console_run_origins(conn: &Connection) -> Result<(), StoreError> {
    run_immediate_tx(conn, |tx| {
        let marker: Option<Option<String>> = tx
            .query_row(
                "SELECT console_run_origin_generation FROM catalog_meta WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(current_marker) = marker else {
            return Ok(());
        };
        if current_marker.as_deref() == Some(CONSOLE_RUN_ORIGIN_GENERATION) {
            return Ok(());
        }
        let tables = list_user_tables(tx)?;
        if tables.contains("live_session_runs") && tables.contains("live_console_turns") {
            tx.execute_batch(
                "UPDATE live_session_runs
                 SET launch_origin = 'console_turn'
                 WHERE COALESCE(launch_origin, '') != 'console_turn'
                   AND id IN (
                     SELECT DISTINCT run_id FROM live_console_turns WHERE run_id IS NOT NULL
                   );",
            )?;
        }
        tx.execute(
            "UPDATE catalog_meta SET console_run_origin_generation = ?1 WHERE singleton = 1",
            [CONSOLE_RUN_ORIGIN_GENERATION],
        )?;
        Ok(())
    })
}

fn reconcile_receipt_origins(conn: &Connection) -> Result<(), StoreError> {
    run_immediate_tx(conn, |tx| {
        let marker: Option<Option<String>> = tx
            .query_row(
                "SELECT receipt_origin_generation FROM catalog_meta WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(current_marker) = marker else {
            return Ok(());
        };
        if current_marker.as_deref() == Some(RECEIPT_ORIGIN_GENERATION) {
            return Ok(());
        }
        let tables = list_user_tables(tx)?;
        if tables.contains("live_session_input_receipts") && tables.contains("live_console_turns") {
            tx.execute_batch(
                "UPDATE live_session_input_receipts
                 SET origin = COALESCE(
                   (SELECT turn.origin FROM live_console_turns AS turn
                    WHERE turn.receipt_id = live_session_input_receipts.id AND turn.origin IS NOT NULL
                    LIMIT 1),
                   CASE WHEN client_request_id LIKE 'wake:%' THEN 'wake' ELSE 'user' END
                 )
                 WHERE origin IS NULL;",
            )?;
        }
        tx.execute(
            "UPDATE catalog_meta SET receipt_origin_generation = ?1 WHERE singleton = 1",
            [RECEIPT_ORIGIN_GENERATION],
        )?;
        Ok(())
    })
}

fn reconcile_session_render_state(conn: &Connection) -> Result<(), StoreError> {
    run_immediate_tx(conn, |tx| {
        let marker: Option<String> = tx.query_row(
            "SELECT render_state_generation FROM catalog_meta WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?;
        if marker.as_deref() == Some(SESSION_RENDER_STATE_GENERATION) {
            return Ok(());
        }
        tx.execute_batch(
            "UPDATE sessions SET render_state = 'ready'
             WHERE render_state = 'pending'
               AND current_render_generation IS NOT NULL
               AND EXISTS (SELECT 1 FROM render_generations g
                           WHERE g.generation_id = sessions.current_render_generation
                             AND g.session_id = sessions.session_id
                             AND g.state = 'current')
               AND EXISTS (SELECT 1 FROM render_objects o
                           WHERE o.generation_id = sessions.current_render_generation
                             AND o.retired_at IS NULL);",
        )?;
        tx.execute(
            "UPDATE catalog_meta SET render_state_generation = ?1 WHERE singleton = 1",
            [SESSION_RENDER_STATE_GENERATION],
        )?;
        Ok(())
    })
}

fn reconcile_vocabulary(conn: &Connection) -> Result<(), StoreError> {
    run_immediate_tx(conn, |tx| {
        let marker: Option<String> = tx.query_row(
            "SELECT vocabulary_generation FROM catalog_meta WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?;
        if marker.as_deref() == Some(VOCABULARY_GENERATION) {
            return Ok(());
        }
        let tables = list_user_tables(tx)?;
        if tables.contains("session_provider_facts") {
            tx.execute(
                "UPDATE OR IGNORE session_provider_facts                  SET kind = 'step.' || substr(kind, 6)                  WHERE kind IN (?1, ?2, ?3)",
                params![
                    LEGACY_STEP_FACT_KINDS[0],
                    LEGACY_STEP_FACT_KINDS[1],
                    LEGACY_STEP_FACT_KINDS[2],
                ],
            )?;
            tx.execute(
                "DELETE FROM session_provider_facts                  WHERE kind IN (?1, ?2, ?3) AND EXISTS (                      SELECT 1 FROM session_provider_facts twin                      WHERE twin.session_id = session_provider_facts.session_id                        AND twin.source_epoch = session_provider_facts.source_epoch                        AND twin.source_position = session_provider_facts.source_position                        AND twin.kind = 'step.' || substr(session_provider_facts.kind, 6)                  )",
                params![
                    LEGACY_STEP_FACT_KINDS[0],
                    LEGACY_STEP_FACT_KINDS[1],
                    LEGACY_STEP_FACT_KINDS[2],
                ],
            )?;
        }
        if tables.contains("live_session_input_receipts") {
            tx.execute(
                "UPDATE live_session_input_receipts SET intent = 'follow_up' WHERE intent = 'queue'",
                [],
            )?;
        }
        tx.execute(
            "UPDATE catalog_meta SET vocabulary_generation = ?1 WHERE singleton = 1",
            [VOCABULARY_GENERATION],
        )?;
        Ok(())
    })
}

fn retire_abandoned_console_turns(conn: &Connection) -> Result<usize, StoreError> {
    let tables = list_user_tables(conn)?;
    if !tables.contains("live_console_turns") || !tables.contains("live_session_catalog") {
        return Ok(0);
    }
    let now = Utc::now();
    let stamp = format_sqlite_naive_utc(now);
    let cutoff = format_sqlite_naive_utc(now - Duration::hours(CONSOLE_TURN_ABANDONED_HOURS));

    let mut abandoned = format!(
        "SELECT id FROM live_console_turns          WHERE state IN {IN_FLIGHT_TURN_STATES_SQL} AND terminal_at IS NULL            AND COALESCE(updated_at, created_at) < ?1"
    );
    if tables.contains("live_runtime_state") {
        abandoned.push_str(
            " AND NOT EXISTS (SELECT 1 FROM live_runtime_state r               WHERE r.session_id = live_console_turns.session_id AND MAX(                COALESCE(r.last_runtime_signal_at, ''), COALESCE(r.last_progress_at, ''),                 COALESCE(r.last_asserted_at, '')) >= ?1)",
        );
    }
    if tables.contains("live_session_state") {
        abandoned.push_str(
            " AND NOT EXISTS (SELECT 1 FROM live_session_state s               WHERE s.session_id = live_console_turns.session_id                 AND (live_console_turns.run_id IS NULL OR s.activity_run_id = live_console_turns.run_id)                 AND MAX(COALESCE(s.activity_observed_at, ''), COALESCE(s.activity_received_at, ''),                         COALESCE(s.activity_asserted_at, '')) >= ?1)",
        );
    }

    let found: i64 =
        conn.query_row(&format!("SELECT EXISTS ({abandoned})"), [&cutoff], |row| {
            row.get(0)
        })?;
    if found == 0 {
        return Ok(0);
    }

    run_immediate_tx(conn, |tx| {
        tx.execute(
            &format!("CREATE TEMP TABLE abandoned_turns AS {abandoned}"),
            [&cutoff],
        )?;
        tx.execute(
            "UPDATE live_session_catalog              SET done_at = COALESCE(last_console_result_at, last_activity_at, started_at, ?1),                  updated_at = ?1              WHERE done_at IS NULL AND session_id IN (                  SELECT session_id FROM live_console_turns                  WHERE id IN (SELECT id FROM abandoned_turns)              )",
            [&stamp],
        )?;
        if tables.contains("live_session_input_receipts") {
            tx.execute(
                "UPDATE live_session_input_receipts SET status = 'failed', updated_at = ?1                  WHERE status IN ('queued', 'delivering') AND id IN (                      SELECT receipt_id FROM live_console_turns                      WHERE id IN (SELECT id FROM abandoned_turns)                  )",
                [&stamp],
            )?;
        }
        if tables.contains("live_session_connections") {
            tx.execute(
                "UPDATE live_session_connections                  SET state = 'ended', released_at = ?1,                      can_send_input = 0, can_interrupt = 0, can_terminate = 0,                      can_tail_output = 0, can_resume = 0                  WHERE released_at IS NULL AND run_id IN (                      SELECT run_id FROM live_console_turns                      WHERE id IN (SELECT id FROM abandoned_turns)                  )",
                [&stamp],
            )?;
        }
        if tables.contains("live_session_runs") {
            tx.execute(
                "UPDATE live_session_runs                  SET ended_at = ?1, exit_status = COALESCE(exit_status, 'console_turn_abandoned')                  WHERE ended_at IS NULL AND id IN (                      SELECT run_id FROM live_console_turns                      WHERE id IN (SELECT id FROM abandoned_turns)                  )",
                [&stamp],
            )?;
        }
        let retired = tx.execute(
            "UPDATE live_console_turns              SET state = 'failed', terminal_at = ?1, updated_at = ?1,                  error = COALESCE(error, 'The run stopped reporting and never ended; Longhouse ended the turn.')              WHERE id IN (SELECT id FROM abandoned_turns)",
            [&stamp],
        )?;
        tx.execute_batch("DROP TABLE abandoned_turns;")?;
        Ok(retired)
    })
}

fn mirror_user_hides_from_catalog(conn: &Connection) -> Result<usize, StoreError> {
    let tables = list_user_tables(conn)?;
    if !tables.contains("live_session_catalog") {
        return Ok(0);
    }
    let targets: Vec<&str> = ["sessions", "live_timeline_cards"]
        .into_iter()
        .filter(|t| tables.contains(*t))
        .collect();
    if targets.is_empty() {
        return Ok(0);
    }
    let drift = targets
        .iter()
        .map(|table| {
            format!(
                "SELECT 1 FROM {table} t JOIN live_session_catalog c ON c.session_id = t.session_id                  WHERE t.user_hidden_from_timeline != c.user_hidden_from_timeline"
            )
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let has_drift: i64 =
        conn.query_row(&format!("SELECT EXISTS ({drift})"), [], |row| row.get(0))?;
    if has_drift == 0 {
        return Ok(0);
    }
    let stamp = format_sqlite_naive_utc(Utc::now());
    run_immediate_tx(conn, |tx| {
        let mut changed = 0usize;
        for table in &targets {
            changed += tx.execute(
                &format!(
                    "UPDATE {table} SET                        user_hidden_from_timeline = (SELECT c.user_hidden_from_timeline                          FROM live_session_catalog c WHERE c.session_id = {table}.session_id),                        user_hidden_at = (SELECT c.user_hidden_at                          FROM live_session_catalog c WHERE c.session_id = {table}.session_id),                        updated_at = ?1                      WHERE EXISTS (SELECT 1 FROM live_session_catalog c                        WHERE c.session_id = {table}.session_id                          AND c.user_hidden_from_timeline != {table}.user_hidden_from_timeline)"
                ),
                [&stamp],
            )?;
        }
        Ok(changed)
    })
}

fn initialize_storage_telemetry_accounting(conn: &Connection) -> Result<(), StoreError> {
    let now_iso = format_python_utc_iso(Utc::now());
    run_immediate_tx(conn, |tx| {
        let counter: Option<(i64, Option<String>)> = tx
            .query_row(
                "SELECT singleton, accounting_generation                  FROM storage_telemetry_counters WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        let mut trig_stmt = tx.prepare("SELECT name FROM sqlite_master WHERE type = 'trigger'")?;
        let installed: HashSet<String> = trig_stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<HashSet<_>, _>>()?;
        drop(trig_stmt);

        let triggers_complete = STORAGE_TELEMETRY_TRIGGERS
            .iter()
            .all(|(name, _)| installed.contains(*name));

        if let Some((_singleton, generation)) = counter {
            if triggers_complete {
                if generation.as_deref() == Some(STORAGE_TELEMETRY_ACCOUNTING_GENERATION) {
                    return Ok(());
                }
                if generation.is_none() {
                    tx.execute(
                        "UPDATE storage_telemetry_counters                          SET accounting_generation = ?1 WHERE singleton = 1",
                        [STORAGE_TELEMETRY_ACCOUNTING_GENERATION],
                    )?;
                    return Ok(());
                }
            }
        }

        tx.execute("DELETE FROM storage_telemetry_counters WHERE singleton = 1", [])?;
        tx.execute(
            "INSERT INTO storage_telemetry_counters (
                singleton, raw_count, raw_bytes, raw_source_bytes, render_count, render_bytes,
                media_count, media_bytes, search_projector_rows,
                search_projector_lagging, search_projector_failed,
                search_projector_claimed, accounting_generation, updated_at
            )
            SELECT
                1,
                (SELECT COUNT(*) FROM raw_objects WHERE retired_at IS NULL),
                (SELECT COALESCE(SUM(compressed_size), 0) FROM raw_objects WHERE retired_at IS NULL),
                (SELECT COALESCE(SUM(uncompressed_size), 0) FROM raw_objects WHERE retired_at IS NULL),
                (SELECT COUNT(*) FROM render_objects WHERE retired_at IS NULL),
                (SELECT COALESCE(SUM(compressed_size), 0) FROM render_objects WHERE retired_at IS NULL),
                (SELECT COUNT(*) FROM media_objects WHERE state = 'present'),
                (SELECT COALESCE(SUM(byte_size), 0) FROM media_objects WHERE state = 'present'),
                (SELECT COUNT(*) FROM projector_state WHERE projector = 'search-v2'),
                (SELECT COUNT(*) FROM projector_state
                    WHERE projector = 'search-v2' AND desired_revision > completed_revision),
                (SELECT COUNT(*) FROM projector_state
                    WHERE projector = 'search-v2' AND status IN ('failed', 'quarantined')),
                (SELECT COUNT(*) FROM projector_state
                    WHERE projector = 'search-v2' AND claim_token IS NOT NULL),
                ?1,
                ?2",
            params![STORAGE_TELEMETRY_ACCOUNTING_GENERATION, now_iso],
        )?;

        for (name, _) in STORAGE_TELEMETRY_TRIGGERS {
            tx.execute_batch(&format!("DROP TRIGGER IF EXISTS {name};"))?;
        }
        for (_, ddl) in STORAGE_TELEMETRY_TRIGGERS {
            tx.execute_batch(ddl)?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn declared_indexes_never_recreate_retired_indexes() {
        for spec in SCHEMA_INDEXES {
            assert!(
                !RETIRED_INDEXES.contains(&spec.name),
                "{} is a retired index",
                spec.name
            );
        }
    }

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "lh-{prefix}-{}-{}",
                std::process::id(),
                Uuid::new_v4()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn empty_db_init_creates_all_tables_indexes_triggers_and_passes_fence() {
        let dir = TempDirGuard::new("schema-fresh");
        let db_path = dir.path().join("longhouse-live.db");

        let init = initialize_catalog_schema(&db_path).expect("fresh catalog init");
        assert!(init.created_fresh);
        assert_eq!(init.schema_version, CATALOG_SCHEMA_VERSION);
        assert_eq!(init.commit_seq, 0);
        assert!(Uuid::parse_str(&init.catalog_id).is_ok());
        assert!(init.added_columns.is_empty());

        let conn = Connection::open(&db_path).expect("reopen");
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        let uv: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(uv, CATALOG_SCHEMA_VERSION);
        let integrity: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");

        let tables = list_user_tables(&conn).unwrap();
        assert_eq!(tables.len(), SCHEMA_TABLES.len());
        for spec in SCHEMA_TABLES {
            assert!(tables.contains(spec.name), "missing table {}", spec.name);
        }

        let index_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(index_count as usize, SCHEMA_INDEXES.len());

        let trigger_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(trigger_count as usize, STORAGE_TELEMETRY_TRIGGERS.len());

        let mut fence = SchemaFenceState::default();
        let observed = verify_schema_fence(&conn, &mut fence).expect("schema fence passes");
        assert_eq!(observed.user_version, CATALOG_SCHEMA_VERSION);
        assert_eq!(observed.meta_schema_version, CATALOG_SCHEMA_VERSION);
        assert_eq!(observed.catalog_id, init.catalog_id);
        assert_eq!(
            fence.initial_catalog_id.as_deref(),
            Some(init.catalog_id.as_str())
        );
    }

    #[test]
    fn reopening_a_catalog_replaces_the_history_indexes_without_rewriting_runs() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_catalog_schema_on_conn(&conn).unwrap();
        conn.execute_batch(
            "DROP INDEX ix_live_session_runs_thread_id_latest;
             DROP INDEX ix_live_console_turns_session_id_first;
             DROP INDEX ix_live_console_turns_outstanding;
             DROP INDEX ix_live_console_turns_thread_id_latest;
             DROP INDEX ix_live_connection_observed_control;
             DROP INDEX ix_live_session_runs_open_thread;
             DROP INDEX ix_live_thread_aliases_latest;
             CREATE INDEX ix_live_thread_aliases_thread_kind ON live_session_thread_aliases (thread_id, alias_kind);
             DROP INDEX ix_session_provider_facts_session_kind_latest;
             CREATE INDEX ix_session_provider_facts_session_kind_at ON session_provider_facts (session_id, kind, at);
             CREATE INDEX ix_live_session_runs_thread_id ON live_session_runs (thread_id);
             CREATE INDEX ix_live_console_turns_session_id ON live_console_turns (session_id);
             CREATE INDEX ix_live_console_turns_thread_id ON live_console_turns (thread_id);
             INSERT INTO live_session_runs (id, thread_id, provider, started_at)
             VALUES ('run', 'thread', 'test', '2026-01-01');",
        )
        .unwrap();
        initialize_catalog_schema_on_conn(&conn).unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'index'")
            .unwrap();
        let names = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<HashSet<String>, _>>()
            .unwrap();
        assert!(RETIRED_INDEXES.iter().all(|name| !names.contains(*name)));
        assert!(SCHEMA_INDEXES
            .iter()
            .all(|index| names.contains(index.name)));
        let id: String = conn
            .query_row("SELECT id FROM live_session_runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(id, "run");
    }

    #[test]
    fn reinit_is_idempotent_and_preserves_catalog_id_and_commit_seq() {
        let dir = TempDirGuard::new("schema-idempotent");
        let db_path = dir.path().join("longhouse-live.db");

        let first = initialize_catalog_schema(&db_path).expect("first init");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE catalog_meta SET commit_seq = 42 WHERE singleton = 1",
                [],
            )
            .unwrap();
        }

        let second = initialize_catalog_schema(&db_path).expect("second init");
        assert!(!second.created_fresh);
        assert_eq!(second.catalog_id, first.catalog_id);
        assert_eq!(second.commit_seq, 42);
        assert_eq!(second.schema_version, CATALOG_SCHEMA_VERSION);
        assert!(second.added_columns.is_empty());
        assert!(second.migrated_from_version.is_none());
    }

    #[test]
    fn rejects_newer_schema_version() {
        let dir = TempDirGuard::new("schema-newer");
        let db_path = dir.path().join("longhouse-live.db");
        let _ = initialize_catalog_schema(&db_path).unwrap();

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE catalog_meta SET schema_version = ?1 WHERE singleton = 1",
                [CATALOG_SCHEMA_VERSION + 1],
            )
            .unwrap();
            conn.execute_batch(&format!(
                "PRAGMA user_version = {};",
                CATALOG_SCHEMA_VERSION + 1
            ))
            .unwrap();
        }

        let err = initialize_catalog_schema(&db_path).unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("newer than supported version"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn upgrades_synthetic_v4_and_missing_safe_column() {
        let dir = TempDirGuard::new("schema-v4-additive");
        let db_path = dir.path().join("longhouse-live.db");
        let first = initialize_catalog_schema(&db_path).unwrap();

        // Simulate a v4 DB that still had `loop_mode` and missed a safe additive column.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "ALTER TABLE sessions ADD COLUMN loop_mode VARCHAR(32) DEFAULT 'assist';
                 ALTER TABLE sessions DROP COLUMN title_source_text;
                 UPDATE catalog_meta SET schema_version = 4 WHERE singleton = 1;
                 PRAGMA user_version = 4;",
            )
            .unwrap();
        }

        let upgraded = initialize_catalog_schema(&db_path).expect("upgrade from v4");
        assert!(!upgraded.created_fresh);
        assert_eq!(upgraded.catalog_id, first.catalog_id);
        assert_eq!(upgraded.migrated_from_version, Some(4));
        assert!(upgraded
            .added_columns
            .contains(&("sessions".to_string(), "title_source_text".to_string())));

        let conn = Connection::open(&db_path).unwrap();
        let cols = list_table_columns(&conn, "sessions").unwrap();
        assert!(!cols.contains("loop_mode"));
        assert!(cols.contains("title_source_text"));

        let mut fence = SchemaFenceState::default();
        verify_schema_fence(&conn, &mut fence).expect("upgraded DB passes fence");
    }

    #[test]
    fn upgrades_released_v0_1_85_fixture_cleanly() {
        let fixture_path = std::env::var_os("LONGHOUSE_CATALOG_UPGRADE_FIXTURE")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../../server/tests_lite/fixtures/catalog_upgrade/v0.1.85.sql")
            });
        assert!(
            fixture_path.exists(),
            "missing upgrade fixture at {}",
            fixture_path.display()
        );
        run_v0_1_85_upgrade_assertion(&fixture_path);
    }

    fn run_v0_1_85_upgrade_assertion(fixture_path: &Path) {
        let dir = TempDirGuard::new("schema-v0185");
        let db_path = dir.path().join("v0185.db");
        let dump_sql = std::fs::read_to_string(fixture_path).expect("read v0.1.85.sql");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(&dump_sql).expect("load v0.1.85 fixture");
        }

        let upgraded = initialize_catalog_schema(&db_path).expect("upgrade v0.1.85 fixture");
        assert!(!upgraded.created_fresh);
        assert_eq!(
            upgraded.catalog_id,
            "18136ebd-cfab-49f9-a1ba-c765949f31c2"
        );
        assert_eq!(upgraded.commit_seq, 3);
        assert_eq!(upgraded.schema_version, CATALOG_SCHEMA_VERSION);
        assert!(
            !upgraded.added_columns.is_empty(),
            "expected additive columns to be added on v0.1.85 upgrade"
        );

        let conn = Connection::open(&db_path).unwrap();
        let tables = list_user_tables(&conn).unwrap();
        assert_eq!(tables.len(), SCHEMA_TABLES.len());
        for retired in RETIRED_FACT_REDUCER_TABLES {
            assert!(!tables.contains(*retired), "retired table {retired} remains");
        }
        let cat_cols = list_table_columns(&conn, "live_session_catalog").unwrap();
        assert!(cat_cols.contains("done_at"));
        assert!(!cat_cols.contains("user_state"));
        assert!(!cat_cols.contains("user_state_at"));

        let session_cols = list_table_columns(&conn, "sessions").unwrap();
        assert!(!session_cols.contains("user_state"));
        assert!(!session_cols.contains("last_console_result_at"));

        let mut fence = SchemaFenceState::default();
        verify_schema_fence(&conn, &mut fence).expect("upgraded v0.1.85 passes fence");

        // Second pass must be a clean no-op preserving identity and commit_seq.
        let second = initialize_catalog_schema(&db_path).expect("second pass on v0.1.85");
        assert_eq!(second.catalog_id, upgraded.catalog_id);
        assert_eq!(second.commit_seq, upgraded.commit_seq);
        assert!(second.added_columns.is_empty());
    }
}
