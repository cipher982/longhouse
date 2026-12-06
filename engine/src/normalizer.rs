//! `longhouse-normalizer`: the Runtime Host's render normalizer, and nothing else.
//!
//! The hosted runtime image runs this (not the whole engine) as the server's long-lived normalize-worker child.
//! The `mod` lines below are the contract: they are the only engine source the hosted image compiles, so
//! scripts/ops/normalizer_closure.py reads them to decide whether an engine change restarts the hosted server.
//! The compiler proves the list is sufficient (a missing module fails the build); a module left out of it can
//! never reach the normalizer. Add a `mod` here only when this binary fails to build without it, and never
//! reference another module by `#[path]` from here.
#![allow(dead_code, unused_imports)]

#[cfg(not(test))]
mod antigravity_acp;
#[cfg(not(test))]
mod antigravity_channel_control;
#[cfg(not(test))]
mod antigravity_subagents;
#[cfg(not(test))]
mod antigravity_workspace;
#[cfg(not(test))]
mod build_identity;
#[cfg(not(test))]
mod claude_channel_control;
#[cfg(not(test))]
mod claude_channel_server;
#[cfg(not(test))]
mod claude_lifecycle_hook;
#[cfg(not(test))]
mod claude_owner_input;
#[cfg(not(test))]
mod claude_print;
#[cfg(not(test))]
mod codex_app_server_canary;
#[cfg(not(test))]
mod codex_app_server_rpc;
#[cfg(not(test))]
mod codex_attachments;
#[cfg(not(test))]
mod codex_bridge;
#[cfg(not(test))]
mod codex_bridge_ownership;
#[cfg(not(test))]
mod codex_config;
#[cfg(not(test))]
mod codex_exec;
#[cfg(not(test))]
mod codex_live_kinds;
#[cfg(not(test))]
mod codex_slash;
#[cfg(not(test))]
mod codex_source;
#[cfg(not(test))]
mod codex_teardown;
#[cfg(not(test))]
mod codex_ws_relay;
#[cfg(not(test))]
mod compressed_source;
#[cfg(not(test))]
mod config;
#[cfg(not(test))]
mod console_adapter;
#[cfg(not(test))]
mod console_lifecycle;
#[cfg(not(test))]
mod console_permission;
#[cfg(not(test))]
mod console_rpc;
#[cfg(not(test))]
mod console_sink;
#[cfg(not(test))]
mod control_channel;
#[cfg(not(test))]
mod control_wait;
#[cfg(not(test))]
mod conversation_lock;
#[cfg(not(test))]
mod cursor_helm_control;
#[cfg(not(test))]
mod cursor_helm_launcher;
#[cfg(not(test))]
mod cursor_hooks;
#[cfg(not(test))]
mod cursor_launch_binding;
#[cfg(not(test))]
mod cursor_print;
#[cfg(not(test))]
mod cursor_store;
#[cfg(not(test))]
mod cursor_visibility;
#[cfg(not(test))]
mod dir_cache;
#[cfg(not(test))]
mod discovery;
#[cfg(not(test))]
mod error_tracker;
#[cfg(not(test))]
mod fault_injection;
#[cfg(not(test))]
mod heartbeat;
#[cfg(not(test))]
mod helm_control;
#[cfg(not(test))]
mod hook_outbox;
#[cfg(not(test))]
mod host_link;
#[cfg(not(test))]
mod import_scope;
#[cfg(not(test))]
mod input_attachments;
#[cfg(not(test))]
mod input_identity;
#[cfg(not(test))]
mod launch_label;
#[cfg(not(test))]
mod managed_antigravity_scan;
#[cfg(not(test))]
mod managed_bridge_scan;
#[cfg(not(test))]
mod managed_claude_scan;
#[cfg(not(test))]
mod managed_cursor_helm_scan;
#[cfg(not(test))]
mod managed_identity;
#[cfg(not(test))]
mod managed_identity_contract;
#[cfg(not(test))]
mod managed_launch_lifecycle;
#[cfg(not(test))]
mod managed_launch_payload;
#[cfg(not(test))]
mod managed_omp_helm_scan;
#[cfg(not(test))]
mod managed_opencode_scan;
#[cfg(not(test))]
mod managed_phase_contract;
#[cfg(not(test))]
mod managed_pi_helm_scan;
#[cfg(not(test))]
mod managed_resume_scan;
#[cfg(not(test))]
mod managed_scan;
#[cfg(not(test))]
mod managed_source_claim;
#[cfg(not(test))]
mod managed_terminal;
#[cfg(not(test))]
mod media_redaction;
#[cfg(not(test))]
mod media_upload;
#[cfg(not(test))]
mod omp_helm_control;
#[cfg(not(test))]
mod omp_helm_launcher;
#[cfg(not(test))]
mod omp_print;
#[cfg(not(test))]
mod omp_session;
#[cfg(not(test))]
mod opencode_bridge;
#[cfg(not(test))]
mod opencode_control;
#[cfg(not(test))]
mod opencode_db;
#[cfg(not(test))]
mod opencode_run;
#[cfg(not(test))]
mod opencode_server;
#[cfg(not(test))]
mod outbox;
#[cfg(not(test))]
mod permission_gate;
#[cfg(not(test))]
mod pi_helm_control;
#[cfg(not(test))]
mod pi_helm_launcher;
#[cfg(not(test))]
mod pi_print;
#[cfg(not(test))]
mod pi_session;
#[cfg(not(test))]
mod pipeline;
#[cfg(not(test))]
mod plaintext_http;
#[cfg(not(test))]
mod process_group;
#[cfg(not(test))]
mod process_identity;
#[cfg(not(test))]
mod provider_auth;
#[cfg(not(test))]
mod provider_readiness;
#[cfg(not(test))]
mod pty_relay;
#[cfg(not(test))]
mod qa_fault;
#[cfg(not(test))]
mod raw_records;
#[cfg(not(test))]
mod report_bundle;
#[cfg(not(test))]
mod resource_usage;
#[cfg(not(test))]
mod scheduler;
#[cfg(not(test))]
mod shipping;
#[cfg(not(test))]
mod shipping_stats;
#[cfg(not(test))]
mod sign_in;
#[cfg(not(test))]
mod slash_input;
#[cfg(not(test))]
mod state;
#[cfg(not(test))]
mod status_slot;
#[cfg(not(test))]
mod storage_v2_contract;
#[cfg(not(test))]
mod storage_v2_shipper;
#[cfg(not(test))]
mod text;
#[cfg(not(test))]
mod turn_claims;
#[cfg(not(test))]
mod unmanaged_bindings;
#[cfg(not(test))]
mod update;
#[cfg(not(test))]
mod warp_cli_agent;
#[cfg(not(test))]
fn main() -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    storage_v2_shipper::serve_normalize_worker(stdin.lock(), stdout.lock())
}

// The modules are tested through the longhouse-engine bin; their tests cannot compile against this narrower list.
#[cfg(test)]
fn main() {}
