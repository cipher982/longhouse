#![recursion_limit = "256"]

//! `longhouse-catalogd` library exports for in-process embedding (Phase 3 `longhouse-runtime`)
//! and standalone CLI execution (`longhouse-catalogd --reader` / `--writer`).

pub mod dispatch;
pub mod dispatch_accounts;
pub mod dispatch_console;
pub mod dispatch_control_ops;
pub mod dispatch_directed_prefs;
pub mod dispatch_inputs;
pub mod dispatch_interactions;
pub mod dispatch_launch_facts;
pub mod dispatch_ops_admin;
pub mod dispatch_render_repair;
pub mod dispatch_session_facts;
pub mod dispatch_session_views;
pub mod dispatch_storage_maint;
pub mod dispatch_storage_writes;
pub mod dispatch_timeline;
pub mod dispatch_title_dep;
pub mod dispatch_visibility_ws;
pub mod dispatch_writer;
pub mod dto;
pub mod store;
pub mod store_accounts;
pub mod store_console;
pub mod store_console_turns;
pub mod store_control;
pub mod store_control_ops;
pub mod store_directed_prefs;
pub mod store_inputs;
pub mod store_interactions;
pub mod store_launch_facts;
pub mod store_ops_admin;
pub mod store_projectors;
pub mod store_reads_extra;
pub mod store_render_repair;
pub mod store_session_facts;
pub mod store_session_views;
pub mod store_storage_maint;
pub mod store_storage_reads;
pub mod store_storage_writes;
pub mod store_timeline;
pub mod store_title_dep;
pub mod store_transcript;
pub mod store_visibility_ws;
pub mod writer_runtime;
