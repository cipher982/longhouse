//! `longhouse-normalizer`: the Runtime Host's render normalizer, and nothing else.
//!
//! The hosted runtime image runs this (not the whole engine) as the server's long-lived normalize-worker child.
//! The `mod` lines below are the contract: they are the only engine source the hosted image compiles, so
//! scripts/ops/normalizer_closure.py reads them to decide whether an engine change restarts the hosted server.
//! The compiler proves the list is sufficient (a missing module fails the build); a module left out of it can
//! never reach the normalizer. Add a `mod` here only when this binary fails to build without it, and never
//! reference another module by `#[path]` from here.
//!
//! The list is the `normalize` tree (render, rebuild, the Cursor and OpenCode renders) plus the leaf modules it
//! parses with. None of them may reach the shipper, the bridges, the control channel, the daemon or the CLI: when
//! the build here needs one of those, move the code the normalizer uses into `normalize/` or `pipeline/` instead.
//! `state` is declared inline so the binary compiles `state/file_identity.rs` and not the Machine Agent's database.
#![allow(dead_code, unused_imports)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

#[cfg(not(test))]
mod antigravity_subagents;
#[cfg(not(test))]
mod antigravity_workspace;
#[cfg(not(test))]
mod codex_source;
#[cfg(not(test))]
mod compressed_source;
#[cfg(not(test))]
mod config;
#[cfg(not(test))]
mod cursor_launch_binding;
#[cfg(not(test))]
mod cursor_store;
#[cfg(not(test))]
mod cursor_visibility;
#[cfg(not(test))]
mod dir_cache;
#[cfg(not(test))]
mod import_scope;
#[cfg(not(test))]
mod launch_label;
#[cfg(not(test))]
mod managed_phase_contract;
#[cfg(not(test))]
mod media_redaction;
#[cfg(not(test))]
mod normalize;
#[cfg(not(test))]
mod opencode_db;
#[cfg(not(test))]
mod pipeline;
#[cfg(not(test))]
mod plaintext_http;
#[cfg(not(test))]
mod process_identity;
#[cfg(not(test))]
mod raw_records;
#[cfg(not(test))]
mod storage_v2_contract;
#[cfg(not(test))]
mod storage_v2_wire;
#[cfg(not(test))]
mod state {
    pub mod file_identity;
}
#[cfg(not(test))]
fn main() -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    normalize::rebuild::serve_normalize_worker(stdin.lock(), stdout.lock())
}

// The modules are tested through the longhouse-engine bin; their tests cannot compile against this narrower list.
#[cfg(test)]
fn main() {}
