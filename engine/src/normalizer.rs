//! `longhouse-normalizer`: the Runtime Host's render normalizer, and nothing else.
//!
//! The hosted runtime image runs this (not the whole engine) as the server's long-lived normalize-worker child.
//! The `mod` lines below are the contract: they are the only engine source the hosted image compiles, so
//! scripts/ops/normalizer_closure.py reads them to decide whether an engine change restarts the hosted server.
//! The compiler proves the list is sufficient (a missing module fails the build); a module left out of it can
//! never reach the normalizer. Add a `mod` here only when this binary fails to build without it, and never
//! reference another module by `#[path]` from here.
#![allow(dead_code, unused_imports)]

mod antigravity_acp;
mod antigravity_channel_control;
mod antigravity_subagents;
mod antigravity_workspace;
mod build_identity;
mod claude_channel_control;
mod claude_channel_server;
mod claude_lifecycle_hook;
mod claude_owner_input;
mod claude_print;
mod codex_app_server_canary;
mod codex_app_server_rpc;
mod codex_attachments;
mod codex_bridge;
mod codex_bridge_ownership;
mod codex_config;
mod codex_exec;
mod codex_live_kinds;
mod codex_slash;
mod codex_source;
mod codex_teardown;
mod codex_ws_relay;
mod compressed_source;
mod config;
mod console_adapter;
mod console_lifecycle;
mod console_permission;
mod console_rpc;
mod console_sink;
mod control_channel;
mod control_wait;
mod cursor_helm_control;
mod cursor_helm_launcher;
mod cursor_hooks;
mod cursor_launch_binding;
mod cursor_print;
mod cursor_store;
mod cursor_visibility;
mod dir_cache;
mod discovery;
mod error_tracker;
mod fault_injection;
mod heartbeat;
mod helm_control;
mod hook_outbox;
mod host_link;
mod import_scope;
mod input_attachments;
mod input_identity;
mod launch_label;
mod managed_antigravity_scan;
mod managed_bridge_scan;
mod managed_claude_scan;
mod managed_cursor_helm_scan;
mod managed_identity;
mod managed_identity_contract;
mod managed_launch_lifecycle;
mod managed_launch_payload;
mod managed_omp_helm_scan;
mod managed_opencode_scan;
mod managed_phase_contract;
mod managed_pi_helm_scan;
mod managed_resume_scan;
mod managed_scan;
mod managed_source_claim;
mod managed_terminal;
mod media_redaction;
mod media_upload;
mod omp_helm_control;
mod omp_helm_launcher;
mod omp_print;
mod omp_session;
mod opencode_bridge;
mod opencode_control;
mod opencode_db;
mod opencode_run;
mod opencode_server;
mod outbox;
mod permission_gate;
mod pi_helm_control;
mod pi_helm_launcher;
mod pi_print;
mod pi_session;
mod pipeline;
mod plaintext_http;
mod process_group;
mod process_identity;
mod provider_auth;
mod provider_readiness;
mod pty_relay;
mod qa_fault;
mod raw_records;
mod report_bundle;
mod resource_usage;
mod scheduler;
mod shipping;
mod shipping_stats;
mod sign_in;
mod slash_input;
mod state;
mod status_slot;
mod storage_v2_contract;
mod storage_v2_shipper;
mod text;
mod turn_claims;
mod unmanaged_bindings;
mod update;
mod warp_cli_agent;
fn main() -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    storage_v2_shipper::serve_normalize_worker(stdin.lock(), stdout.lock())
}
