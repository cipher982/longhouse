-- Catalog created by catalogd at v0.1.85 (0619f0040a) from seed.py.
-- Recorded from that release. Its generator went with the Python catalogd; do not edit.
PRAGMA user_version=5;
BEGIN TRANSACTION;
CREATE TABLE apns_device_registrations (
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
);
CREATE TABLE apns_live_activity_registrations (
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
);
CREATE TABLE apns_widget_push_states (
	owner_id INTEGER NOT NULL,
	state_hash VARCHAR(64),
	last_push_at DATETIME,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	PRIMARY KEY (owner_id)
);
CREATE TABLE catalog_meta (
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
	planner_statistics_json TEXT,
	PRIMARY KEY (singleton),
	CONSTRAINT ck_catalog_meta_singleton CHECK (singleton = 1),
	CONSTRAINT ck_catalog_meta_schema_version_positive CHECK (schema_version > 0),
	CONSTRAINT ck_catalog_meta_commit_seq_nonnegative CHECK (commit_seq >= 0)
);
INSERT INTO "catalog_meta" VALUES(1,'18136ebd-cfab-49f9-a1ba-c765949f31c2',5,3,'2026-11-30T18:49:36.899105+00:00','2026-11-30T18:49:37.074603+00:00',NULL,NULL,NULL,'bb47a7569666396b6ac7daf1fdbefc23cdb6041d98ace5110a3f71acb256eed5','session-render-state-v1','subagent-parent-retired-v1','human-root-worker-flag-v1',NULL);
CREATE TABLE device_tokens (
	id VARCHAR(36) NOT NULL,
	owner_id INTEGER NOT NULL,
	device_id VARCHAR(255) NOT NULL,
	token_hash VARCHAR(64) NOT NULL,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	last_used_at DATETIME,
	revoked_at DATETIME,
	automation BOOLEAN DEFAULT 0 NOT NULL,
	PRIMARY KEY (id)
);
CREATE TABLE directed_inputs (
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
);
CREATE TABLE fact_conflicts (
	id INTEGER NOT NULL,
	family VARCHAR(32) NOT NULL,
	subject_key VARCHAR(1024) NOT NULL,
	source VARCHAR(64) NOT NULL,
	source_epoch VARCHAR(255) DEFAULT '' NOT NULL,
	position_key VARCHAR(64) NOT NULL,
	source_seq BIGINT,
	conflict_kind VARCHAR(32) NOT NULL,
	existing_hash VARCHAR(64) NOT NULL,
	incoming_hash VARCHAR(64) NOT NULL,
	detected_at DATETIME NOT NULL,
	commit_seq BIGINT NOT NULL,
	PRIMARY KEY (id),
	CONSTRAINT uq_fact_conflict_position_hash UNIQUE (family, subject_key, source, source_epoch, position_key, incoming_hash)
);
CREATE TABLE fact_heads (
	family VARCHAR(32) NOT NULL,
	subject_key VARCHAR(1024) NOT NULL,
	source VARCHAR(64) NOT NULL,
	source_epoch VARCHAR(255) DEFAULT '' NOT NULL,
	session_id VARCHAR(255),
	ordering_mode VARCHAR(16) NOT NULL,
	source_seq BIGINT,
	evidence_hash VARCHAR(64) NOT NULL,
	observed_at DATETIME,
	valid_until DATETIME,
	value_json TEXT NOT NULL,
	raw_locator VARCHAR(1024),
	updated_commit_seq BIGINT NOT NULL,
	received_at DATETIME NOT NULL,
	PRIMARY KEY (family, subject_key, source, source_epoch)
);
CREATE TABLE fact_parity_deltas (
	delta_key VARCHAR(64) NOT NULL,
	family VARCHAR(32) NOT NULL,
	subject_key VARCHAR(1024) NOT NULL,
	source VARCHAR(64) NOT NULL,
	source_epoch VARCHAR(255) DEFAULT '' NOT NULL,
	axis VARCHAR(64) NOT NULL,
	reason VARCHAR(32) NOT NULL,
	legacy_fingerprint VARCHAR(64) NOT NULL,
	shadow_head_hash VARCHAR(64) NOT NULL,
	detected_at DATETIME NOT NULL,
	commit_seq BIGINT NOT NULL,
	PRIMARY KEY (delta_key)
);
CREATE TABLE fact_receipts (
	id INTEGER NOT NULL,
	family VARCHAR(32) NOT NULL,
	subject_key VARCHAR(1024) NOT NULL,
	source VARCHAR(64) NOT NULL,
	source_epoch VARCHAR(255) DEFAULT '' NOT NULL,
	position_key VARCHAR(64) NOT NULL,
	source_seq BIGINT,
	dedupe_key VARCHAR(64) NOT NULL,
	evidence_hash VARCHAR(64) NOT NULL,
	received_at DATETIME NOT NULL,
	commit_seq BIGINT NOT NULL,
	PRIMARY KEY (id),
	CONSTRAINT uq_fact_receipt_candidate_dedupe UNIQUE (family, subject_key, source, source_epoch, dedupe_key),
	CONSTRAINT uq_fact_receipt_candidate_position UNIQUE (family, subject_key, source, source_epoch, position_key)
);
CREATE TABLE legacy_migration_runs (
	run_id VARCHAR(36) NOT NULL,
	legacy_high_watermark VARCHAR(255) NOT NULL,
	expected_session_count INTEGER NOT NULL,
	state VARCHAR(16) DEFAULT 'inventory' NOT NULL,
	commit_seq BIGINT NOT NULL,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	completed_at DATETIME,
	PRIMARY KEY (run_id)
);
CREATE TABLE legacy_migration_sessions (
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
);
CREATE TABLE live_archive_outbox (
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
);
CREATE TABLE live_console_turns (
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
	resume_provider_thread_id VARCHAR(1024),
	fork_from_provider_thread_id VARCHAR(1024),
	error TEXT,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	terminal_at DATETIME,
	PRIMARY KEY (id),
	UNIQUE (receipt_id)
);
CREATE TABLE live_control_leases (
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
);
CREATE TABLE live_heartbeat_stamps (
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
);
CREATE TABLE live_interaction_requests (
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
);
CREATE TABLE live_launch_readiness (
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
);
CREATE TABLE live_machine_control_operations (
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
);
CREATE TABLE live_runtime_state (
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
);
CREATE TABLE live_session_catalog (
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
	user_state VARCHAR(20) DEFAULT 'active' NOT NULL,
	user_state_at DATETIME,
	last_console_result_at DATETIME,
	last_console_result_outcome VARCHAR(20),
	last_read_at DATETIME,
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
);
CREATE TABLE live_session_connections (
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
	PRIMARY KEY (id),
	CONSTRAINT uq_live_connection_run_plane UNIQUE (run_id, control_plane)
);
CREATE TABLE live_session_input_attachments (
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
);
CREATE TABLE live_session_input_receipts (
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
	control_command_id VARCHAR(96),
	delivery_request_id VARCHAR(64),
	delivery_attempts INTEGER,
	error_json TEXT,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	expires_at DATETIME,
	PRIMARY KEY (id)
);
CREATE TABLE live_session_launch_attempts (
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
);
CREATE TABLE live_session_live_previews (
	session_id VARCHAR(36) NOT NULL,
	thread_id VARCHAR(255),
	turn_key VARCHAR(512) NOT NULL,
	seq INTEGER,
	preview_text TEXT NOT NULL,
	preview_role VARCHAR(32) DEFAULT 'assistant' NOT NULL,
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
);
CREATE TABLE live_session_runs (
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
);
CREATE TABLE live_session_thread_aliases (
	id INTEGER NOT NULL,
	thread_id VARCHAR(36) NOT NULL,
	provider VARCHAR(64) NOT NULL,
	alias_kind VARCHAR(48) NOT NULL,
	alias_value VARCHAR(1024) NOT NULL,
	first_seen_at DATETIME NOT NULL,
	last_seen_at DATETIME NOT NULL,
	PRIMARY KEY (id),
	CONSTRAINT uq_live_thread_alias UNIQUE (thread_id, provider, alias_kind, alias_value)
);
CREATE TABLE live_session_threads (
	id VARCHAR(36) NOT NULL,
	session_id VARCHAR(36) NOT NULL,
	provider VARCHAR(64) NOT NULL,
	device_id VARCHAR(255),
	cwd TEXT,
	provider_config_json TEXT,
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
);
CREATE TABLE live_sessions (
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
);
CREATE TABLE live_timeline_cards (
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
);
CREATE TABLE machine_presence (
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
);
CREATE TABLE media_objects (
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
);
CREATE TABLE notification_client_presence (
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
);
CREATE TABLE notification_events (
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
);
CREATE TABLE projector_state (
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
);
INSERT INTO "projector_state" VALUES('search-v2','6f1c0d6e-0000-4000-8000-000000000001',2,'2026-11-30 18:49:37.037810',0,NULL,NULL,NULL,NULL,'idle',0,NULL,NULL,NULL,NULL,NULL,2,'2026-11-30 18:49:36.994128','2026-11-30 18:49:37.037810');
INSERT INTO "projector_state" VALUES('render-v2','6f1c0d6e-0000-4000-8000-000000000004',3,'2026-11-30 18:49:37.074603',0,NULL,NULL,NULL,NULL,'idle',0,NULL,NULL,NULL,NULL,NULL,3,'2026-11-30 18:49:37.074603','2026-11-30 18:49:37.074603');
CREATE TABLE projector_store_bindings (
	projector VARCHAR(64) NOT NULL,
	store_id VARCHAR(36) NOT NULL,
	schema_generation VARCHAR(128) NOT NULL,
	commit_seq BIGINT NOT NULL,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	PRIMARY KEY (projector)
);
CREATE TABLE raw_objects (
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
	PRIMARY KEY (envelope_id)
);
INSERT INTO "raw_objects" VALUES('7ec2caf59c23154e92e67a8c94bf917d39d5779423655f5754e218d4a79094c0','tenant-a','6f1c0d6e-0000-4000-8000-000000000001','cinder','codex','6f1c0d6e-0000-4000-8000-000000000001.jsonl','6f1c0d6e-0000-4000-8000-000000000002','byte_offset','00000000000000000000','00000000000000000034',1,'0deee82e7d33185fb07623ea26b0e908de65d08671b2a52029e5f4c7c1a24985','361cf1f59a9957721dc241db49803f213944af146c6fb95c9d1ba5b59ae7b3f8','24cfeaacf2b82fa929280aa3398a5c6fe40ce8fed800fa44381b6a03542949b2','361cf1f59a9957721dc241db49803f213944af146c6fb95c9d1ba5b59ae7b3f8','raw/36/361cf1f59a9957721dc241db49803f213944af146c6fb95c9d1ba5b59ae7b3f8.zst',34,17,'native','4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945','ready','complete','[]',1,'2026-11-16 12:00:00.000000','2026-11-30 18:49:36.994128',NULL,NULL);
INSERT INTO "raw_objects" VALUES('e39eaa35b808117a954ace2bc8801638e01737f4877f8ef853e20a7dfba5554b','tenant-a','6f1c0d6e-0000-4000-8000-000000000001','cinder','codex','6f1c0d6e-0000-4000-8000-000000000001.jsonl','6f1c0d6e-0000-4000-8000-000000000002','byte_offset','00000000000000000034','00000000000000000068',1,'0deee82e7d33185fb07623ea26b0e908de65d08671b2a52029e5f4c7c1a24985','6cac03711cf60e36f054a950dc4554646d8575735162f80a8e27ca8679bc4f14','332b288e5cfe7fc747e1b15ec2424154583e6620821d5ffca9cc400fb15d7aa3','6cac03711cf60e36f054a950dc4554646d8575735162f80a8e27ca8679bc4f14','raw/6c/6cac03711cf60e36f054a950dc4554646d8575735162f80a8e27ca8679bc4f14.zst',34,17,'native','4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945','ready','complete','[]',2,'2026-11-16 12:00:00.000000','2026-11-30 18:49:37.037810',NULL,NULL);
INSERT INTO "raw_objects" VALUES('e49ebe0c304cb9b203afcff3efbff0b4f4b2c9cd60107bb245f887223bd8be76','tenant-a','6f1c0d6e-0000-4000-8000-000000000004','cinder','codex','6f1c0d6e-0000-4000-8000-000000000004.jsonl','6f1c0d6e-0000-4000-8000-000000000005','byte_offset','00000000000000000000','00000000000000000034',1,'0deee82e7d33185fb07623ea26b0e908de65d08671b2a52029e5f4c7c1a24985','c72d54e9e9f143f58a3cdd8830de7c129a8671c41159fd546dc655ba0aa3ccfa','90fb6cbffd20345cad651c847123f498e41bfd300bab2a509ca37a8952e6692b','c72d54e9e9f143f58a3cdd8830de7c129a8671c41159fd546dc655ba0aa3ccfa','raw/c7/c72d54e9e9f143f58a3cdd8830de7c129a8671c41159fd546dc655ba0aa3ccfa.zst',34,17,'native','4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945','pending','complete','[]',3,'2026-11-16 12:00:00.000000','2026-11-30 18:49:37.074603',NULL,NULL);
CREATE TABLE refresh_sessions (
	id INTEGER NOT NULL,
	token_hash VARCHAR(64) NOT NULL,
	user_id INTEGER NOT NULL,
	family_id VARCHAR(36) NOT NULL,
	parent_id INTEGER,
	created_at DATETIME NOT NULL,
	absolute_expires_at DATETIME NOT NULL,
	idle_expires_at DATETIME NOT NULL,
	used_at DATETIME,
	revoked_at DATETIME,
	PRIMARY KEY (id)
);
CREATE TABLE render_generations (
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
);
INSERT INTO "render_generations" VALUES('6f1c0d6e-0000-4000-8000-000000000003','6f1c0d6e-0000-4000-8000-000000000001','engine-parser-v2','semantic-order-v2','current','820d1ab77ee2cf770bde250c53d92d1488af90d94a29497588b7f9fd6d59f197',2,2,'[1700000000000000,"cinder","codex","6f1c0d6e-0000-4000-8000-000000000001.jsonl","6f1c0d6e-0000-4000-8000-000000000002",0,0]','[1700000000000001,"cinder","codex","6f1c0d6e-0000-4000-8000-000000000001.jsonl","6f1c0d6e-0000-4000-8000-000000000002",1,0]',2,'2026-11-30 18:49:36.994128','2026-11-30 18:49:37.037810',NULL);
CREATE TABLE render_objects (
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
);
INSERT INTO "render_objects" VALUES('6022a9fdd284ee36af43db1f61ce412a7bbec942684be22974ccb968d6c250ac','6f1c0d6e-0000-4000-8000-000000000003','6f1c0d6e-0000-4000-8000-000000000001','7ec2caf59c23154e92e67a8c94bf917d39d5779423655f5754e218d4a79094c0','6022a9fdd284ee36af43db1f61ce412a7bbec942684be22974ccb968d6c250ac','8f6702120208cdd13eaad4436ed50491595fc8a4d107c64438feff2c919673a1','render/v2/60/6022a9fdd284ee36af43db1f61ce412a7bbec942684be22974ccb968d6c250ac.zst',100,80,1,1,0,0,NULL,NULL,0,'Build it','Build it',NULL,NULL,0,'[1700000000000000,"cinder","codex","6f1c0d6e-0000-4000-8000-000000000001.jsonl","6f1c0d6e-0000-4000-8000-000000000002",0,0]','[1700000000000000,"cinder","codex","6f1c0d6e-0000-4000-8000-000000000001.jsonl","6f1c0d6e-0000-4000-8000-000000000002",0,0]',1700000000000000,'cinder','codex','6f1c0d6e-0000-4000-8000-000000000001.jsonl','6f1c0d6e-0000-4000-8000-000000000002',0,0,1700000000000000,'cinder','codex','6f1c0d6e-0000-4000-8000-000000000001.jsonl','6f1c0d6e-0000-4000-8000-000000000002',0,0,1,'2026-11-30 18:49:36.994128',NULL,NULL);
INSERT INTO "render_objects" VALUES('7d09cc2750e57ba7862efcda779136c2b925343d1fb24a8164a3cd7334313280','6f1c0d6e-0000-4000-8000-000000000003','6f1c0d6e-0000-4000-8000-000000000001','e39eaa35b808117a954ace2bc8801638e01737f4877f8ef853e20a7dfba5554b','7d09cc2750e57ba7862efcda779136c2b925343d1fb24a8164a3cd7334313280','1eeb6e81a0610804c4cd68ed898a5a74a76ca5ab5718ae5b05cc42091ab9f7a2','render/v2/7d/7d09cc2750e57ba7862efcda779136c2b925343d1fb24a8164a3cd7334313280.zst',100,80,1,1,0,0,NULL,NULL,0,'Build it','Build it',NULL,NULL,0,'[1700000000000001,"cinder","codex","6f1c0d6e-0000-4000-8000-000000000001.jsonl","6f1c0d6e-0000-4000-8000-000000000002",1,0]','[1700000000000001,"cinder","codex","6f1c0d6e-0000-4000-8000-000000000001.jsonl","6f1c0d6e-0000-4000-8000-000000000002",1,0]',1700000000000001,'cinder','codex','6f1c0d6e-0000-4000-8000-000000000001.jsonl','6f1c0d6e-0000-4000-8000-000000000002',1,0,1700000000000001,'cinder','codex','6f1c0d6e-0000-4000-8000-000000000001.jsonl','6f1c0d6e-0000-4000-8000-000000000002',1,0,2,'2026-11-30 18:49:37.037810',NULL,NULL);
CREATE TABLE render_shadow_envelopes (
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
);
CREATE TABLE runtime_dependency_state (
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
);
CREATE TABLE session_media_refs (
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
);
CREATE TABLE session_provider_facts (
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
);
CREATE TABLE session_tombstones (
	session_id VARCHAR(36) NOT NULL,
	deletion_id VARCHAR(36),
	deletion_revision BIGINT NOT NULL,
	deleted_at DATETIME NOT NULL,
	reason VARCHAR(64),
	commit_seq BIGINT NOT NULL,
	PRIMARY KEY (session_id),
	UNIQUE (deletion_id)
);
CREATE TABLE sessions (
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
	last_visible_text_preview TEXT,
	turn_state TEXT,
	transcript_revision BIGINT DEFAULT 0 NOT NULL,
	semantic_projection_version INTEGER DEFAULT 0 NOT NULL,
	current_render_generation VARCHAR(36),
	raw_state VARCHAR(16) DEFAULT 'pending' NOT NULL,
	render_state VARCHAR(16) DEFAULT 'pending' NOT NULL,
	media_state VARCHAR(16) DEFAULT 'complete' NOT NULL,
	missing_media_hashes_json TEXT DEFAULT '[]' NOT NULL,
	user_state VARCHAR(20) DEFAULT 'active' NOT NULL,
	last_console_result_at DATETIME,
	last_console_result_outcome VARCHAR(20),
	last_read_at DATETIME,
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
);
INSERT INTO "sessions" VALUES('6f1c0d6e-0000-4000-8000-000000000001','tenant-a','42','codex',NULL,'local','cinder','longhouse','/workspace/longhouse','cipher982/longhouse','main',NULL,'2026-11-16 12:00:00.000000','2026-11-16 12:00:00.000000',NULL,2,0,0,'Build it',NULL,NULL,0,NULL,NULL,NULL,NULL,'Build it','Build it','{"open":null,"through":"[1700000000000001,\"cinder\",\"codex\",\"6f1c0d6e-0000-4000-8000-000000000001.jsonl\",\"6f1c0d6e-0000-4000-8000-000000000002\",1,0]","turn_at_us":null}',2,0,'6f1c0d6e-0000-4000-8000-000000000003','durable','ready','complete','[]','active',NULL,NULL,NULL,NULL,0,'shadow',0,0,NULL,NULL,NULL,0,NULL,NULL,NULL,NULL,NULL,2,'2026-11-30 18:49:36.994128','2026-11-30 18:49:37.037810');
INSERT INTO "sessions" VALUES('6f1c0d6e-0000-4000-8000-000000000004','tenant-a','42','codex',NULL,'local','cinder','longhouse','/workspace/longhouse','cipher982/longhouse','main',NULL,'2026-11-16 12:00:00.000000','2026-11-16 12:00:00.000000',NULL,0,0,0,NULL,NULL,NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,3,0,NULL,'durable','pending','complete','[]','active',NULL,NULL,NULL,NULL,0,'shadow',0,0,NULL,NULL,NULL,0,NULL,NULL,NULL,NULL,NULL,3,'2026-11-30 18:49:37.074603','2026-11-30 18:49:37.074603');
CREATE TABLE source_epochs (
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
);
INSERT INTO "source_epochs" VALUES('6f1c0d6e-0000-4000-8000-000000000002','tenant-a','cinder','codex','6f1c0d6e-0000-4000-8000-000000000001.jsonl','byte_offset','open',NULL,NULL,'00000000000000000068',2,1,NULL,'2026-11-16 12:00:00.000000',NULL,NULL,'2026-11-30 18:49:36.994128','2026-11-30 18:49:37.037810');
INSERT INTO "source_epochs" VALUES('6f1c0d6e-0000-4000-8000-000000000005','tenant-a','cinder','codex','6f1c0d6e-0000-4000-8000-000000000004.jsonl','byte_offset','open',NULL,NULL,'00000000000000000034',1,3,NULL,'2026-11-16 12:00:00.000000',NULL,NULL,'2026-11-30 18:49:37.074603','2026-11-30 18:49:37.074603');
ANALYZE "sqlite_master";
CREATE TABLE storage_telemetry_counters (
	singleton INTEGER NOT NULL,
	raw_count BIGINT DEFAULT 0 NOT NULL,
	raw_bytes BIGINT DEFAULT 0 NOT NULL,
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
);
INSERT INTO "storage_telemetry_counters" VALUES(1,3,51,2,160,0,0,1,1,0,0,'storage-telemetry-v1','2026-11-30 18:49:37');
CREATE TABLE users (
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
);
CREATE UNIQUE INDEX ix_users_email ON users (email);
CREATE INDEX ix_users_provider_user_id ON users (provider_user_id);
CREATE INDEX ix_users_cp_user_id ON users (cp_user_id);
CREATE INDEX ix_refresh_sessions_user_id ON refresh_sessions (user_id);
CREATE UNIQUE INDEX ix_refresh_sessions_token_hash ON refresh_sessions (token_hash);
CREATE INDEX ix_refresh_sessions_parent_id ON refresh_sessions (parent_id);
CREATE INDEX ix_refresh_sessions_family_id ON refresh_sessions (family_id);
CREATE INDEX ix_device_tokens_owner_device ON device_tokens (owner_id, device_id);
CREATE UNIQUE INDEX ix_device_tokens_token_hash ON device_tokens (token_hash);
CREATE INDEX ix_device_tokens_owner_id ON device_tokens (owner_id);
CREATE INDEX ix_notification_client_presence_owner_seen ON notification_client_presence (owner_id, last_seen_at);
CREATE INDEX ix_notification_client_presence_session_id ON notification_client_presence (session_id);
CREATE INDEX ix_notification_client_presence_owner_id ON notification_client_presence (owner_id);
CREATE INDEX ix_notification_client_presence_owner_visible_seen ON notification_client_presence (owner_id, visible, last_seen_at);
CREATE INDEX ix_notification_events_session_id ON notification_events (session_id);
CREATE INDEX ix_live_notification_events_owner_session_type ON notification_events (owner_id, session_id, event_type);
CREATE INDEX ix_notification_events_collapse_key ON notification_events (collapse_key);
CREATE INDEX ix_live_notification_events_owner_unresolved ON notification_events (owner_id, resolved_at);
CREATE INDEX ix_notification_events_event_type ON notification_events (event_type);
CREATE INDEX ix_notification_events_owner_id ON notification_events (owner_id);
CREATE INDEX ix_live_machine_presence_owner_received ON machine_presence (owner_id, received_at);
CREATE INDEX ix_machine_presence_owner_id ON machine_presence (owner_id);
CREATE INDEX ix_apns_registration_owner_platform ON apns_device_registrations (owner_id, platform);
CREATE INDEX ix_apns_device_registrations_owner_id ON apns_device_registrations (owner_id);
CREATE INDEX ix_apns_live_activity_registrations_owner_id ON apns_live_activity_registrations (owner_id);
CREATE INDEX ix_apns_live_activity_owner_session ON apns_live_activity_registrations (owner_id, session_id, ended_at);
CREATE INDEX ix_apns_live_activity_registrations_session_id ON apns_live_activity_registrations (session_id);
CREATE INDEX ix_live_session_catalog_origin_kind ON live_session_catalog (origin_kind);
CREATE INDEX ix_live_session_catalog_updated_at ON live_session_catalog (updated_at);
CREATE INDEX ix_live_session_catalog_user_state ON live_session_catalog (user_state);
CREATE INDEX ix_live_session_catalog_last_activity_at ON live_session_catalog (last_activity_at);
CREATE INDEX ix_live_session_catalog_provider_started ON live_session_catalog (provider, started_at);
CREATE INDEX ix_live_session_catalog_project ON live_session_catalog (project);
CREATE INDEX ix_live_session_catalog_provider ON live_session_catalog (provider);
CREATE INDEX ix_live_session_catalog_primary_thread_id ON live_session_catalog (primary_thread_id);
CREATE INDEX ix_live_session_catalog_launch_surface ON live_session_catalog (launch_surface);
CREATE INDEX ix_live_session_catalog_started_at ON live_session_catalog (started_at);
CREATE INDEX ix_live_session_catalog_launch_actor ON live_session_catalog (launch_actor);
CREATE INDEX ix_live_session_catalog_environment ON live_session_catalog (environment);
CREATE INDEX ix_live_session_catalog_project_started ON live_session_catalog (project, started_at);
CREATE INDEX ix_live_session_catalog_device_id ON live_session_catalog (device_id);
CREATE INDEX ix_live_timeline_cards_environment ON live_timeline_cards (environment);
CREATE INDEX ix_live_timeline_cards_origin_kind ON live_timeline_cards (origin_kind);
CREATE INDEX ix_live_timeline_cards_activity ON live_timeline_cards (last_activity_at, started_at);
CREATE INDEX ix_live_timeline_cards_device_id ON live_timeline_cards (device_id);
CREATE INDEX ix_live_timeline_cards_launch_surface ON live_timeline_cards (launch_surface);
CREATE INDEX ix_live_timeline_cards_last_activity_at ON live_timeline_cards (last_activity_at);
CREATE INDEX ix_live_timeline_cards_project_provider ON live_timeline_cards (project, provider);
CREATE INDEX ix_live_timeline_cards_project ON live_timeline_cards (project);
CREATE INDEX ix_live_timeline_cards_provider ON live_timeline_cards (provider);
CREATE INDEX ix_live_timeline_cards_launch_actor ON live_timeline_cards (launch_actor);
CREATE INDEX ix_live_timeline_cards_started_at ON live_timeline_cards (started_at);
CREATE INDEX ix_live_timeline_cards_updated_at ON live_timeline_cards (updated_at);
CREATE INDEX ix_live_session_threads_device_id ON live_session_threads (device_id);
CREATE INDEX ix_live_session_threads_session_id ON live_session_threads (session_id);
CREATE INDEX ix_live_session_threads_parent_session_id ON live_session_threads (parent_session_id);
CREATE INDEX ix_live_session_threads_provider ON live_session_threads (provider);
CREATE INDEX ix_live_session_threads_parent_thread_id ON live_session_threads (parent_thread_id);
CREATE INDEX ix_live_session_threads_origin_kind ON live_session_threads (origin_kind);
CREATE INDEX ix_live_thread_aliases_lookup ON live_session_thread_aliases (provider, alias_kind, alias_value);
CREATE INDEX ix_live_session_thread_aliases_alias_kind ON live_session_thread_aliases (alias_kind);
CREATE INDEX ix_live_thread_aliases_thread_kind ON live_session_thread_aliases (thread_id, alias_kind);
CREATE UNIQUE INDEX ux_live_thread_aliases_provider_session_routing ON live_session_thread_aliases (provider, alias_value) WHERE alias_kind = 'provider_session_id';
CREATE INDEX ix_live_session_thread_aliases_thread_id ON live_session_thread_aliases (thread_id);
CREATE INDEX ix_live_session_runs_host_id ON live_session_runs (host_id);
CREATE INDEX ix_live_session_runs_thread_id ON live_session_runs (thread_id);
CREATE UNIQUE INDEX ux_live_connection_adapter_identity ON live_session_connections (adapter_connection_id) WHERE adapter_connection_id IS NOT NULL;
CREATE INDEX ix_live_session_connections_device_id ON live_session_connections (device_id);
CREATE INDEX ix_live_session_connections_state ON live_session_connections (state);
CREATE INDEX ix_live_session_connections_run_id ON live_session_connections (run_id);
CREATE INDEX ix_live_session_launch_attempts_state ON live_session_launch_attempts (state);
CREATE UNIQUE INDEX ix_live_launch_attempts_session_client_request ON live_session_launch_attempts (session_id, client_request_id) WHERE client_request_id IS NOT NULL;
CREATE INDEX ix_live_session_launch_attempts_owner_id ON live_session_launch_attempts (owner_id);
CREATE INDEX ix_live_session_launch_attempts_session_id ON live_session_launch_attempts (session_id);
CREATE INDEX ix_live_session_launch_attempts_command_id ON live_session_launch_attempts (command_id);
CREATE INDEX ix_live_session_launch_attempts_host_id ON live_session_launch_attempts (host_id);
CREATE INDEX ix_live_session_launch_attempts_client_request_id ON live_session_launch_attempts (client_request_id);
CREATE INDEX ix_live_sessions_last_seen_at ON live_sessions (last_seen_at);
CREATE INDEX ix_live_sessions_provider ON live_sessions (provider);
CREATE INDEX ix_live_sessions_owner_id ON live_sessions (owner_id);
CREATE INDEX ix_live_sessions_device_id ON live_sessions (device_id);
CREATE INDEX ix_directed_inputs_source_id ON directed_inputs (owner_id, source_session_id, id);
CREATE INDEX ix_directed_inputs_target_session_id ON directed_inputs (target_session_id);
CREATE INDEX ix_directed_inputs_owner_id ON directed_inputs (owner_id);
CREATE UNIQUE INDEX ix_directed_inputs_input_receipt_id ON directed_inputs (input_receipt_id);
CREATE INDEX ix_directed_inputs_source_session_id ON directed_inputs (source_session_id);
CREATE INDEX ix_directed_inputs_target_id ON directed_inputs (owner_id, target_session_id, id);
CREATE INDEX ix_directed_inputs_reply_to_id ON directed_inputs (reply_to_id);
CREATE INDEX ix_live_runtime_state_timeline_anchor_at ON live_runtime_state (timeline_anchor_at);
CREATE INDEX ix_live_runtime_state_device_provider ON live_runtime_state (device_id, provider);
CREATE INDEX ix_live_runtime_state_session_updated_version ON live_runtime_state (session_id, updated_at, runtime_version);
CREATE INDEX ix_live_runtime_state_run_id ON live_runtime_state (run_id);
CREATE INDEX ix_live_runtime_state_session_id ON live_runtime_state (session_id);
CREATE INDEX ix_live_runtime_state_device_id ON live_runtime_state (device_id);
CREATE INDEX ix_live_runtime_state_anchor ON live_runtime_state (timeline_anchor_at);
CREATE INDEX ix_live_runtime_state_thread_id ON live_runtime_state (thread_id);
CREATE INDEX ix_live_runtime_state_updated ON live_runtime_state (updated_at);
CREATE INDEX ix_live_runtime_state_provider ON live_runtime_state (provider);
CREATE INDEX ix_live_interaction_requests_provider_request_id ON live_interaction_requests (provider_request_id);
CREATE INDEX ix_live_interactions_session_status_seen ON live_interaction_requests (session_id, status, last_seen_at);
CREATE INDEX ix_live_interaction_requests_run_id ON live_interaction_requests (run_id);
CREATE INDEX ix_live_interaction_requests_session_id ON live_interaction_requests (session_id);
CREATE UNIQUE INDEX ix_live_interaction_requests_request_key ON live_interaction_requests (request_key);
CREATE INDEX ix_live_interaction_requests_runtime_key ON live_interaction_requests (runtime_key);
CREATE INDEX ix_live_interaction_requests_status ON live_interaction_requests (status);
CREATE INDEX ix_live_interaction_requests_provider ON live_interaction_requests (provider);
CREATE INDEX ix_live_control_leases_device_id ON live_control_leases (device_id);
CREATE INDEX ix_live_control_leases_heartbeat_at ON live_control_leases (heartbeat_at);
CREATE INDEX ix_live_control_leases_provider ON live_control_leases (provider);
CREATE INDEX ix_live_launch_readiness_expires_at ON live_launch_readiness (expires_at);
CREATE INDEX ix_live_launch_readiness_state_expires ON live_launch_readiness (state, expires_at);
CREATE INDEX ix_live_launch_readiness_device_id ON live_launch_readiness (device_id);
CREATE INDEX ix_live_launch_readiness_owner_id ON live_launch_readiness (owner_id);
CREATE INDEX ix_live_launch_readiness_command_id ON live_launch_readiness (command_id);
CREATE INDEX ix_live_launch_readiness_provider ON live_launch_readiness (provider);
CREATE INDEX ix_live_launch_readiness_created_at ON live_launch_readiness (created_at);
CREATE INDEX ix_live_launch_readiness_state ON live_launch_readiness (state);
CREATE INDEX ix_live_session_live_previews_updated ON live_session_live_previews (preview_updated_at);
CREATE INDEX ix_live_session_live_previews_observation ON live_session_live_previews (last_observation_id);
CREATE INDEX ix_live_machine_control_operations_command_id ON live_machine_control_operations (command_id);
CREATE INDEX ix_live_machine_control_ops_owner_status ON live_machine_control_operations (owner_id, status, created_at);
CREATE INDEX ix_live_machine_control_operations_session_id ON live_machine_control_operations (session_id);
CREATE UNIQUE INDEX ix_live_machine_control_ops_command ON live_machine_control_operations (command_id);
CREATE UNIQUE INDEX ux_live_machine_control_provider_live_active ON live_machine_control_operations (owner_id, device_id, provider, command_type) WHERE status IN ('queued', 'running') AND provider IS NOT NULL AND command_type = 'provider.live_proof';
CREATE INDEX ix_live_machine_control_operations_command_type ON live_machine_control_operations (command_type);
CREATE INDEX ix_live_machine_control_operations_expires_at ON live_machine_control_operations (expires_at);
CREATE INDEX ix_live_machine_control_operations_provider ON live_machine_control_operations (provider);
CREATE INDEX ix_live_machine_control_operations_device_id ON live_machine_control_operations (device_id);
CREATE INDEX ix_live_machine_control_operations_owner_id ON live_machine_control_operations (owner_id);
CREATE INDEX ix_live_session_input_receipts_durable_event_id ON live_session_input_receipts (durable_event_id);
CREATE INDEX ix_live_session_input_receipts_status ON live_session_input_receipts (status);
CREATE INDEX ix_live_session_input_receipts_session_status_created ON live_session_input_receipts (session_id, status, created_at);
CREATE INDEX ix_live_session_input_receipts_thread_id ON live_session_input_receipts (thread_id);
CREATE INDEX ix_live_session_input_receipts_delivery_request_id ON live_session_input_receipts (delivery_request_id);
CREATE INDEX ix_live_session_input_receipts_owner_id ON live_session_input_receipts (owner_id);
CREATE INDEX ix_live_session_input_receipts_created_at ON live_session_input_receipts (created_at);
CREATE INDEX ix_live_session_input_receipts_archive_session_input_id ON live_session_input_receipts (archive_session_input_id);
CREATE INDEX ix_live_session_input_receipts_device_id ON live_session_input_receipts (device_id);
CREATE INDEX ix_live_session_input_receipts_expires_at ON live_session_input_receipts (expires_at);
CREATE INDEX ix_live_session_input_receipts_payload_digest ON live_session_input_receipts (payload_digest);
CREATE INDEX ix_live_session_input_receipts_control_command_id ON live_session_input_receipts (control_command_id);
CREATE INDEX ix_live_session_input_receipts_session_id ON live_session_input_receipts (session_id);
CREATE UNIQUE INDEX ux_live_session_input_receipts_client_request ON live_session_input_receipts (owner_id, session_id, client_request_id) WHERE client_request_id IS NOT NULL;
CREATE INDEX ix_live_session_input_receipts_provider ON live_session_input_receipts (provider);
CREATE INDEX ix_live_console_turns_report_id ON live_console_turns (report_id);
CREATE UNIQUE INDEX ux_live_console_turn_one_owner ON live_console_turns (thread_id) WHERE state IN ('starting', 'active', 'draining');
CREATE INDEX ix_live_console_turns_state ON live_console_turns (state);
CREATE INDEX ix_live_console_turns_session_id ON live_console_turns (session_id);
CREATE INDEX ix_live_console_turns_created_at ON live_console_turns (created_at);
CREATE UNIQUE INDEX ix_live_console_turns_run_id ON live_console_turns (run_id);
CREATE INDEX ix_live_console_turns_thread_id ON live_console_turns (thread_id);
CREATE INDEX ix_live_console_turn_fifo ON live_console_turns (thread_id, state, created_at);
CREATE INDEX ix_live_session_input_attachments_expires_at ON live_session_input_attachments (expires_at);
CREATE INDEX ix_live_session_input_attachments_owner_id ON live_session_input_attachments (owner_id);
CREATE INDEX ix_live_input_attachments_receipt_created ON live_session_input_attachments (input_receipt_id, created_at);
CREATE INDEX ix_live_session_input_attachments_created_at ON live_session_input_attachments (created_at);
CREATE INDEX ix_live_input_attachments_expiry ON live_session_input_attachments (expires_at, id);
CREATE INDEX ix_live_session_input_attachments_session_id ON live_session_input_attachments (session_id);
CREATE INDEX ix_live_session_input_attachments_input_receipt_id ON live_session_input_attachments (input_receipt_id);
CREATE INDEX ix_live_archive_outbox_drain ON live_archive_outbox (drained_at, created_at);
CREATE INDEX ix_live_archive_outbox_created_at ON live_archive_outbox (created_at);
CREATE INDEX ix_live_archive_outbox_kind ON live_archive_outbox (kind);
CREATE INDEX ix_live_archive_outbox_drained_at ON live_archive_outbox (drained_at);
CREATE INDEX ix_live_heartbeat_stamps_received_at ON live_heartbeat_stamps (received_at);
CREATE INDEX ix_live_heartbeat_stamps_device_id ON live_heartbeat_stamps (device_id);
CREATE INDEX ix_live_heartbeats_device_received ON live_heartbeat_stamps (device_id, received_at);
CREATE INDEX ix_fact_heads_session_family_recent ON fact_heads (session_id, family, updated_commit_seq);
CREATE INDEX ix_fact_heads_subject ON fact_heads (family, subject_key);
CREATE INDEX ix_fact_heads_family_recent ON fact_heads (family, updated_commit_seq);
CREATE INDEX ix_fact_receipts_candidate_recent ON fact_receipts (family, subject_key, source, source_epoch, id);
CREATE INDEX ix_fact_conflicts_candidate_recent ON fact_conflicts (family, subject_key, source, source_epoch, id);
CREATE INDEX ix_fact_parity_deltas_candidate ON fact_parity_deltas (family, subject_key);
CREATE INDEX ix_fact_parity_deltas_recent ON fact_parity_deltas (commit_seq, delta_key);
CREATE INDEX ix_sessions_project_provider ON sessions (project, provider, last_activity_at);
CREATE INDEX ix_sessions_subagent_parent_session_id ON sessions (subagent_parent_session_id);
CREATE INDEX ix_sessions_origin_kind ON sessions (origin_kind);
CREATE INDEX ix_sessions_title_dependency_incident_id ON sessions (title_dependency_incident_id);
CREATE INDEX ix_sessions_updated_at ON sessions (updated_at);
CREATE INDEX ix_sessions_launch_actor ON sessions (launch_actor);
CREATE INDEX ix_sessions_environment ON sessions (environment);
CREATE INDEX ix_sessions_current_render_generation ON sessions (current_render_generation);
CREATE INDEX ix_sessions_launch_surface ON sessions (launch_surface);
CREATE INDEX ix_sessions_provider_native_scope ON sessions (provider, provider_session_id, owner_id, machine_id);
CREATE INDEX ix_sessions_started_at ON sessions (started_at);
CREATE INDEX ix_sessions_raw_state ON sessions (raw_state);
CREATE INDEX ix_sessions_last_activity_at ON sessions (last_activity_at);
CREATE INDEX ix_sessions_is_subagent ON sessions (is_subagent);
CREATE INDEX ix_sessions_project ON sessions (project);
CREATE INDEX ix_sessions_render_state ON sessions (render_state);
CREATE INDEX ix_sessions_owner_id ON sessions (owner_id);
CREATE INDEX ix_sessions_machine_id ON sessions (machine_id);
CREATE INDEX ix_sessions_provider ON sessions (provider);
CREATE INDEX ix_sessions_subagent_parent_provider_session_id ON sessions (subagent_parent_provider_session_id);
CREATE INDEX ix_sessions_media_state ON sessions (media_state);
CREATE INDEX ix_sessions_tenant_id ON sessions (tenant_id);
CREATE INDEX ix_sessions_timeline ON sessions (user_state, last_activity_at, started_at, session_id);
CREATE INDEX ix_sessions_subagent_parent_source_id ON sessions (subagent_parent_source_id);
CREATE INDEX ix_sessions_owner_timeline ON sessions (owner_id, hidden_from_default_timeline, user_state, last_activity_at, session_id);
CREATE INDEX ix_sessions_user_state ON sessions (user_state);
CREATE INDEX ix_sessions_title_retry_at ON sessions (title_retry_at);
CREATE INDEX ix_source_epochs_state ON source_epochs (state);
CREATE INDEX ix_source_epochs_predecessor_source_epoch ON source_epochs (predecessor_source_epoch);
CREATE INDEX ix_source_epochs_identity ON source_epochs (tenant_id, machine_id, provider, opaque_source_id, opened_at);
CREATE INDEX ix_source_epochs_replaced_by_source_epoch ON source_epochs (replaced_by_source_epoch);
CREATE INDEX ix_raw_objects_session_sealed ON raw_objects (session_id, sealed_at);
CREATE INDEX ix_raw_objects_source_identity ON raw_objects (tenant_id, machine_id, provider, opaque_source_id);
CREATE INDEX ix_raw_objects_session_source_order ON raw_objects (session_id, machine_id, provider, opaque_source_id, source_epoch, range_start, envelope_id);
CREATE INDEX ix_raw_objects_machine_source ON raw_objects (machine_id, provider, opaque_source_id, session_id);
CREATE INDEX ix_raw_objects_object_hash ON raw_objects (object_hash);
CREATE INDEX ix_raw_objects_session_commit ON raw_objects (session_id, commit_seq);
CREATE UNIQUE INDEX ix_raw_objects_epoch_range ON raw_objects (source_epoch, range_start, range_end);
CREATE INDEX ix_raw_objects_source_epoch ON raw_objects (source_epoch);
CREATE INDEX ix_raw_objects_session_id ON raw_objects (session_id);
CREATE INDEX ix_render_generations_session_id ON render_generations (session_id);
CREATE INDEX ix_render_generations_session_state ON render_generations (session_id, state, updated_at);
CREATE INDEX ix_render_generations_state ON render_generations (state);
CREATE INDEX ix_render_objects_generation_last_order ON render_objects (generation_id, last_order_time_us, last_machine_id, last_provider, last_opaque_source_id, last_source_epoch, last_source_position, last_event_subordinal);
CREATE INDEX ix_render_objects_source_envelope_id ON render_objects (source_envelope_id);
CREATE INDEX ix_render_objects_generation_id ON render_objects (generation_id);
CREATE INDEX ix_render_objects_retirement_revision ON render_objects (retirement_revision);
CREATE INDEX ix_render_objects_session_id ON render_objects (session_id);
CREATE INDEX ix_render_objects_generation_first_order ON render_objects (generation_id, first_order_time_us, first_machine_id, first_provider, first_opaque_source_id, first_source_epoch, first_source_position, first_event_subordinal, object_id);
CREATE INDEX ix_render_objects_object_hash ON render_objects (object_hash);
CREATE INDEX ix_media_objects_state ON media_objects (state);
CREATE INDEX ix_session_media_refs_media_hash ON session_media_refs (media_hash);
CREATE INDEX ix_session_media_refs_state ON session_media_refs (state);
CREATE INDEX ix_session_media_refs_session_state ON session_media_refs (session_id, state, id);
CREATE INDEX ix_session_media_refs_envelope_id ON session_media_refs (envelope_id);
CREATE INDEX ix_session_media_refs_session_id ON session_media_refs (session_id);
CREATE INDEX ix_projector_state_claim_expires_at ON projector_state (claim_expires_at);
CREATE INDEX ix_projector_state_lag ON projector_state (projector, completed_revision, desired_revision, session_id);
CREATE INDEX ix_projector_state_retry_at ON projector_state (retry_at);
CREATE INDEX ix_projector_state_active_claim_order ON projector_state (projector, updated_at, session_id) WHERE desired_revision > completed_revision;
CREATE INDEX ix_projector_state_failure_token ON projector_state (projector, last_failure_token) WHERE last_failure_token IS NOT NULL;
CREATE INDEX ix_projector_state_status ON projector_state (status);
CREATE INDEX ix_projector_state_completion_token ON projector_state (projector, last_completion_token) WHERE last_completion_token IS NOT NULL;
CREATE INDEX ix_projector_state_claim_token ON projector_state (claim_token);
CREATE INDEX ix_projector_state_claim_order ON projector_state (projector, updated_at, session_id);
CREATE INDEX ix_runtime_dependency_state_probe_expires_at ON runtime_dependency_state (probe_expires_at);
CREATE INDEX ix_runtime_dependency_incident ON runtime_dependency_state (use_case, state, incident_id);
CREATE INDEX ix_runtime_dependency_state_next_probe_at ON runtime_dependency_state (next_probe_at);
CREATE INDEX ix_runtime_dependency_state_state ON runtime_dependency_state (state);
CREATE INDEX ix_runtime_dependency_state_incident_id ON runtime_dependency_state (incident_id);
CREATE INDEX ix_legacy_migration_runs_state ON legacy_migration_runs (state);
CREATE INDEX ix_session_provider_facts_kind_at ON session_provider_facts (kind, at, source_position, id);
CREATE INDEX ix_session_provider_facts_source_epoch ON session_provider_facts (source_epoch);
CREATE INDEX ix_session_provider_facts_session_id ON session_provider_facts (session_id);
CREATE INDEX ix_session_provider_facts_session_kind_at ON session_provider_facts (session_id, kind, at);
CREATE INDEX ix_legacy_migration_claim ON legacy_migration_sessions (run_id, state, retry_at, lease_expires_at, session_id);
CREATE INDEX ix_legacy_migration_sessions_lease_expires_at ON legacy_migration_sessions (lease_expires_at);
CREATE INDEX ix_legacy_migration_sessions_claim_token ON legacy_migration_sessions (claim_token);
CREATE INDEX ix_legacy_migration_sessions_state ON legacy_migration_sessions (state);
CREATE INDEX ix_legacy_migration_sessions_retry_at ON legacy_migration_sessions (retry_at);
CREATE INDEX ix_render_shadow_envelopes_provider_outcome ON render_shadow_envelopes (provider, outcome);
CREATE INDEX ix_render_shadow_envelopes_session_id ON render_shadow_envelopes (session_id);
CREATE INDEX ix_render_shadow_envelopes_checked_at ON render_shadow_envelopes (checked_at);
CREATE TRIGGER storage_telemetry_raw_insert
            AFTER INSERT ON raw_objects WHEN NEW.retired_at IS NULL BEGIN
                UPDATE storage_telemetry_counters SET
                    raw_count = raw_count + 1,
                    raw_bytes = raw_bytes + NEW.compressed_size,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END;
CREATE TRIGGER storage_telemetry_raw_update
            AFTER UPDATE OF retired_at, compressed_size ON raw_objects BEGIN
                UPDATE storage_telemetry_counters SET
                    raw_count = raw_count
                        - CASE WHEN OLD.retired_at IS NULL THEN 1 ELSE 0 END
                        + CASE WHEN NEW.retired_at IS NULL THEN 1 ELSE 0 END,
                    raw_bytes = raw_bytes
                        - CASE WHEN OLD.retired_at IS NULL THEN OLD.compressed_size ELSE 0 END
                        + CASE WHEN NEW.retired_at IS NULL THEN NEW.compressed_size ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END;
CREATE TRIGGER storage_telemetry_raw_delete
            AFTER DELETE ON raw_objects WHEN OLD.retired_at IS NULL BEGIN
                UPDATE storage_telemetry_counters SET
                    raw_count = raw_count - 1,
                    raw_bytes = raw_bytes - OLD.compressed_size,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END;
CREATE TRIGGER storage_telemetry_render_insert
            AFTER INSERT ON render_objects WHEN NEW.retired_at IS NULL BEGIN
                UPDATE storage_telemetry_counters SET
                    render_count = render_count + 1,
                    render_bytes = render_bytes + NEW.compressed_size,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END;
CREATE TRIGGER storage_telemetry_render_update
            AFTER UPDATE OF retired_at, compressed_size ON render_objects BEGIN
                UPDATE storage_telemetry_counters SET
                    render_count = render_count
                        - CASE WHEN OLD.retired_at IS NULL THEN 1 ELSE 0 END
                        + CASE WHEN NEW.retired_at IS NULL THEN 1 ELSE 0 END,
                    render_bytes = render_bytes
                        - CASE WHEN OLD.retired_at IS NULL THEN OLD.compressed_size ELSE 0 END
                        + CASE WHEN NEW.retired_at IS NULL THEN NEW.compressed_size ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END;
CREATE TRIGGER storage_telemetry_render_delete
            AFTER DELETE ON render_objects WHEN OLD.retired_at IS NULL BEGIN
                UPDATE storage_telemetry_counters SET
                    render_count = render_count - 1,
                    render_bytes = render_bytes - OLD.compressed_size,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END;
CREATE TRIGGER storage_telemetry_media_insert
            AFTER INSERT ON media_objects WHEN NEW.state = 'present' BEGIN
                UPDATE storage_telemetry_counters SET
                    media_count = media_count + 1,
                    media_bytes = media_bytes + COALESCE(NEW.byte_size, 0),
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END;
CREATE TRIGGER storage_telemetry_media_update
            AFTER UPDATE OF state, byte_size ON media_objects BEGIN
                UPDATE storage_telemetry_counters SET
                    media_count = media_count
                        - CASE WHEN OLD.state = 'present' THEN 1 ELSE 0 END
                        + CASE WHEN NEW.state = 'present' THEN 1 ELSE 0 END,
                    media_bytes = media_bytes
                        - CASE WHEN OLD.state = 'present' THEN COALESCE(OLD.byte_size, 0) ELSE 0 END
                        + CASE WHEN NEW.state = 'present' THEN COALESCE(NEW.byte_size, 0) ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END;
CREATE TRIGGER storage_telemetry_media_delete
            AFTER DELETE ON media_objects WHEN OLD.state = 'present' BEGIN
                UPDATE storage_telemetry_counters SET
                    media_count = media_count - 1,
                    media_bytes = media_bytes - COALESCE(OLD.byte_size, 0),
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END;
CREATE TRIGGER storage_telemetry_projector_insert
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
            END;
CREATE TRIGGER storage_telemetry_projector_update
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
            END;
CREATE TRIGGER storage_telemetry_projector_delete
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
            END;
COMMIT;
