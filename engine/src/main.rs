#![cfg_attr(not(test), deny(clippy::unwrap_used))]

#[cfg(test)]
mod agent_state_guard;
mod antigravity_acp;
mod antigravity_channel_control;
mod antigravity_failure_watch;
mod antigravity_helm_live;
mod antigravity_step_errors;
mod antigravity_subagents;
mod antigravity_workspace;
mod archive_resume;
mod bench;
mod build_identity;
mod claude_channel_control;
mod claude_channel_server;
mod claude_helm_live;
mod claude_lifecycle_hook;
// Shared with the longhouse launcher, which uses the launch half (the route).
#[allow(dead_code)]
mod claude_owner_input;
mod claude_permission_gate;
mod claude_print;
mod codex_app_server_canary;
mod codex_app_server_rpc;
mod codex_attachments;
mod codex_bridge;
mod codex_bridge_ownership;
mod codex_config;
mod codex_exec;
mod codex_live_kinds;
#[cfg(test)]
mod codex_rpc_golden;
mod codex_slash;
mod codex_source;
mod codex_teardown;
mod codex_ws_relay;
mod commands;
mod compressed_source;
mod config;
mod console_adapter;
mod console_lifecycle;
mod console_log_retention;
mod console_permission;
mod console_rpc;
mod console_sink;
#[cfg(test)]
mod console_sink_golden;
mod control_channel;
mod control_wait;
mod conversation_lock;
mod cursor_acp;
mod cursor_helm_control;
mod cursor_helm_launcher;
mod cursor_hooks;
mod cursor_launch_binding;
mod cursor_print;
mod cursor_store;
mod cursor_visibility;
mod daemon;
mod daily_log;
mod device;
mod dir_cache;
mod discovery;
mod disk_guard;
mod durability_audit;
mod error_tracker;
mod execution_journal;
mod fault_injection;
mod flight;
mod fork_staging;
mod heartbeat;
mod helm_control;
mod hook_outbox;
mod host_link;
mod import_history;
mod import_scope;
mod input_attachments;
mod input_identity;
mod launch_label;
mod local_history;
mod machine_agent_lock;
mod managed_antigravity_scan;
mod managed_bridge_scan;
mod managed_claude_scan;
mod managed_contract_janitor;
mod managed_cursor_helm_scan;
mod managed_identity;
// Generated from schemas/ by scripts/generate/*_rs.py, whose --check validators
// compare byte-for-byte; rustfmt must not rewrite them (it did, breaking
// validate-managed-identity on main).
#[rustfmt::skip]
mod managed_identity_contract;
mod managed_launch_lifecycle;
mod managed_launch_payload;
mod managed_omp_helm_scan;
mod managed_opencode_scan;
#[rustfmt::skip]
mod managed_phase_contract;
mod managed_pi_helm_scan;
mod managed_process_janitor;
mod managed_resume_scan;
mod managed_scan;
mod managed_source_claim;
mod managed_terminal;
mod media_redaction;
mod media_upload;
mod normalize;
mod omp_helm_control;
mod omp_helm_launcher;
mod omp_live;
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
mod provider_models;
mod provider_models_refresh;
mod provider_readiness;
mod pty_relay;
mod qa_fault;
mod raw_records;
mod report_bundle;
mod request_id;
mod resource_usage;
mod runtime_http;
mod scheduler;
mod session_note;
mod ship_trace;
mod shipping;
mod shipping_stats;
mod sign_in;
mod slash_input;
mod spawn_responsibility;
mod state;
mod status_slot;
mod storage_v2_contract;
mod storage_v2_shipper;
mod storage_v2_wire;
mod text;
mod told_facts;
mod turn_claims;
mod unmanaged_bindings;
mod update;
mod warp_cli_agent;
mod watcher;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use serde_json::json;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use codex_app_server_canary::{
    parse_app_server_transport, parse_remote_tui_subscribe_phase,
    run as run_codex_app_server_canary, CanaryConfig,
};
use codex_bridge::{
    cmd_codex_bridge_attach, cmd_codex_bridge_interrupt, cmd_codex_bridge_pause_response,
    cmd_codex_bridge_run, cmd_codex_bridge_send, cmd_codex_bridge_start, cmd_codex_bridge_steer,
    cmd_codex_bridge_stop, BridgeAttachConfig, BridgeInterruptConfig, BridgeLaunchMode,
    BridgePauseResponseConfig, BridgeRunConfig, BridgeSendConfig, BridgeStartConfig,
    BridgeSteerConfig, BridgeSteerError, BridgeStopConfig,
};
use config::ShipperConfig;
use pipeline::compressor::CompressionAlgo;
use state::db::open_db;

/// Parse the `--attachments-json` CLI flag into the engine's typed
/// `AttachmentRef` list. Empty / `None` / `null` / `[]` all collapse to no
/// attachments so text-only callers don't need to special-case the flag.
fn parse_attachments_cli_arg(
    raw: Option<&str>,
) -> anyhow::Result<Vec<crate::codex_attachments::AttachmentRef>> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let value: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|e| anyhow::anyhow!("--attachments-json is not valid JSON: {e}"))?;
    crate::codex_attachments::parse_attachments(&serde_json::json!({ "attachments": value }))
}

fn parse_json_value_cli_arg(
    name: &str,
    raw: Option<&str>,
) -> anyhow::Result<Option<serde_json::Value>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    serde_json::from_str(trimmed)
        .map(Some)
        .map_err(|e| anyhow::anyhow!("{name} is not valid JSON: {e}"))
}

fn run_claude_owner_input(command: ClaudeOwnerInputCommands) -> anyhow::Result<()> {
    let dir = |session: &str, state_root: Option<PathBuf>| -> anyhow::Result<PathBuf> {
        let owner = claude_lifecycle_hook::owner(session)
            .ok_or_else(|| anyhow::anyhow!("no matching Claude owner for this native session"))?;
        let root = match state_root {
            Some(root) => root,
            None => claude_channel_control::default_state_root().map_err(anyhow::Error::msg)?,
        };
        Ok(claude_owner_input::spool_dir(&root, &owner.session_id))
    };
    match command {
        ClaudeOwnerInputCommands::Watch {
            session,
            instance,
            state_root,
        } => {
            let dir = dir(&session, state_root)?;
            // Claude Code ends the watcher with the mod; if Claude dies first the
            // watcher is reparented, and stops rather than hold the lock.
            #[cfg(unix)]
            let parent = unsafe { libc::getppid() };
            #[cfg(unix)]
            let keep = move || unsafe { libc::getppid() } == parent;
            #[cfg(not(unix))]
            let keep = || true;
            let mut out = std::io::stdout().lock();
            match claude_owner_input::watch(&dir, &instance, &mut out, keep) {
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                other => other.map_err(Into::into),
            }
        }
        ClaudeOwnerInputCommands::Claim {
            session,
            id,
            state_root,
        } => {
            if !claude_owner_input::claim(&dir(&session, state_root)?, &id)? {
                std::process::exit(3);
            }
            Ok(())
        }
        ClaudeOwnerInputCommands::QuestionOpen {
            session,
            tool_use_id,
            instance,
            state_root,
        } => {
            let mut raw = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut raw)?;
            let questions: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|e| anyhow::anyhow!("stdin is not the questions JSON: {e}"))?;
            claude_owner_input::open_question(
                &dir(&session, state_root)?,
                &claude_owner_input::OpenQuestion {
                    tool_use_id,
                    instance,
                    questions,
                    opened_at: chrono::Utc::now().to_rfc3339(),
                },
            )?;
            Ok(())
        }
        ClaudeOwnerInputCommands::QuestionClose {
            session,
            tool_use_id,
            state_root,
        } => {
            claude_owner_input::close_question(&dir(&session, state_root)?, &tool_use_id)?;
            Ok(())
        }
        ClaudeOwnerInputCommands::Ack {
            session,
            id,
            state,
            detail,
            turn_id,
            state_root,
        } => {
            if !claude_owner_input::ACK_STATES.contains(&state.as_str()) {
                anyhow::bail!(
                    "--state must be one of {}",
                    claude_owner_input::ACK_STATES.join(", ")
                );
            }
            claude_owner_input::append_ledger(
                &dir(&session, state_root)?,
                &id,
                &state,
                detail.as_deref(),
                turn_id.as_deref(),
            )?;
            Ok(())
        }
    }
}

fn parse_meta_entries(entries: Vec<String>) -> anyhow::Result<Vec<(String, String)>> {
    let mut parsed = Vec::new();
    for entry in entries {
        let raw = entry.trim();
        if raw.is_empty() {
            continue;
        }
        let Some((key, value)) = raw.split_once('=') else {
            anyhow::bail!("--meta entries must use key=value, got {entry:?}");
        };
        let key = key.trim();
        if key.is_empty() {
            anyhow::bail!("--meta entries must include a non-empty key, got {entry:?}");
        }
        parsed.push((key.to_string(), value.to_string()));
    }
    Ok(parsed)
}

fn duration_from_secs(secs: f64) -> anyhow::Result<Duration> {
    if !secs.is_finite() || secs < 0.0 {
        anyhow::bail!("--wait-secs must be a finite non-negative number");
    }
    Ok(Duration::from_secs_f64(secs))
}

fn parse_compression_algo(s: &str) -> anyhow::Result<CompressionAlgo> {
    match s.to_lowercase().as_str() {
        "gzip" | "gz" => Ok(CompressionAlgo::Gzip),
        "zstd" | "zstandard" => Ok(CompressionAlgo::Zstd),
        _ => anyhow::bail!("Unknown compression: {}. Use 'gzip' or 'zstd'", s),
    }
}

fn require_codex_bridge_token_env() -> anyhow::Result<String> {
    let token = std::env::var(codex_bridge::CODEX_BRIDGE_TOKEN_ENV).map_err(|_| {
        anyhow::anyhow!(
            "{} must be set for codex-bridge start/run",
            codex_bridge::CODEX_BRIDGE_TOKEN_ENV
        )
    })?;
    if token.trim().is_empty() {
        anyhow::bail!(
            "{} must not be empty for codex-bridge start/run",
            codex_bridge::CODEX_BRIDGE_TOKEN_ENV
        );
    }
    Ok(token)
}

fn env_string(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_i32(name: &str) -> Option<i32> {
    env_string(name).and_then(|value| value.parse::<i32>().ok())
}

fn resolve_codex_bridge_start_roots(
    state_root: Option<PathBuf>,
    longhouse_home: Option<PathBuf>,
    isolation_root: Option<PathBuf>,
) -> anyhow::Result<(Option<PathBuf>, Option<PathBuf>)> {
    if let Some(root) = isolation_root {
        let longhouse_home = root.join("longhouse");
        return Ok((
            Some(longhouse_home.join("managed-local").join("codex-bridge")),
            Some(longhouse_home),
        ));
    }
    if state_root.is_some() && longhouse_home.is_none() {
        anyhow::bail!(
            "--state-root only isolates bridge files; pass --longhouse-home too or use --isolation-root <dir>"
        );
    }
    Ok((state_root, longhouse_home))
}

fn parse_codex_bridge_launch_mode(raw: &str) -> anyhow::Result<BridgeLaunchMode> {
    BridgeLaunchMode::from_cli_value(raw)
        .ok_or_else(|| anyhow::anyhow!("invalid Codex bridge launch mode: {raw}"))
}

#[derive(Parser)]
#[command(
    name = "longhouse-engine",
    version = env!("LONGHOUSE_BUILD_QUALIFIED"),
    about = "Longhouse session shipper (Rust engine)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Print the engine's compiled build identity
    BuildIdentity {
        /// Emit the full build identity as JSON
        #[arg(long)]
        json: bool,
    },

    /// Salvage a shipper state database SQLite refuses to open
    RecoverState {
        /// State database to recover (defaults to the configured shipper DB)
        #[arg(long)]
        db: Option<PathBuf>,

        /// Report what each table would yield without writing anything
        #[arg(long)]
        dry_run: bool,

        /// JSON output
        #[arg(long)]
        json: bool,
    },

    /// Parse a JSONL file and report event counts (dev/validation tool)
    Parse {
        /// Path to session JSONL file
        path: PathBuf,

        /// Byte offset to start from
        #[arg(long, default_value = "0")]
        offset: u64,

        /// Print parsed events as JSON
        #[arg(long)]
        dump_events: bool,

        /// Print parsed provider facts (turn durations, recaps, titles) as JSON
        #[arg(long)]
        dump_facts: bool,

        /// Explicit provider name (e.g. omp, pi, claude, codex, antigravity)
        #[arg(long)]
        provider: Option<String>,

        /// Also build + gzip-compress the ingest payload
        #[arg(long)]
        compress: bool,
    },

    /// Run multi-file benchmark (compare against Python profiling baselines)
    Bench {
        /// Scale level: L1 (1 file, largest), L2 (10% of files), L3 (100% of files)
        #[arg(long, default_value = "L1")]
        level: String,

        /// Include compression in benchmark
        #[arg(long)]
        compress: bool,

        /// Use rayon parallel file processing
        #[arg(long)]
        parallel: bool,

        /// Number of worker threads (default: CPU count)
        #[arg(long, default_value = "0")]
        workers: usize,

        /// Compression algorithm: zstd (default) or gzip
        #[arg(long, default_value = "zstd")]
        compression: String,

        /// Mode B: actually POST each compressed payload to this ingest URL
        /// and measure end-to-end shipping throughput (events/sec, server
        /// queue/exec p50/p95). When unset the bench is parse+compress only
        /// (Mode A).
        #[arg(long)]
        ship_url: Option<String>,

        /// Auth token for --ship-url (required when ship-url is set).
        #[arg(long)]
        ship_token: Option<String>,

        /// Authenticated machine id for storage-v2 capability negotiation
        /// (required when ship-url is set). Must match the device token identity.
        #[arg(long)]
        ship_machine_id: Option<String>,

        /// Number of concurrent in-flight POSTs in Mode B.
        #[arg(long, default_value = "1")]
        ship_concurrency: usize,

        /// Mode B: inject this many live-lane probe POSTs while archive uploads run.
        #[arg(long, default_value = "0")]
        mixed_live_count: usize,

        /// Mode B: fail when mixed live probe p95 exceeds this threshold.
        #[arg(long, default_value = "10000")]
        mixed_live_max_p95_ms: f64,

        /// Generate this many synthetic Claude JSONL files instead of reading ~/.claude/projects.
        #[arg(long, default_value = "0")]
        synthetic_files: usize,

        /// Number of synthetic transcript events per generated file.
        #[arg(long, default_value = "200")]
        synthetic_events_per_file: usize,

        /// Approximate text bytes per synthetic event.
        #[arg(long, default_value = "1024")]
        synthetic_bytes_per_event: usize,
    },

    /// Daemon mode: watch for file changes and ship incrementally
    Connect {
        /// API URL override (default: from ~/.longhouse/machine/state.json)
        #[arg(long)]
        url: Option<String>,

        /// API token override (default: from ~/.longhouse/machine/device-token)
        #[arg(long)]
        token: Option<String>,

        /// SQLite DB path override
        #[arg(long)]
        db: Option<PathBuf>,

        /// Compression algorithm: gzip (default) or zstd
        #[arg(long, default_value = "zstd")]
        compression: String,

        /// Reconciliation full scan interval in seconds
        #[arg(long, default_value = "300")]
        fallback_scan_secs: u64,

        /// Retry interval for failed transcript shipments, in seconds
        #[arg(long, default_value = "30")]
        spool_replay_secs: u64,

        /// Archive repair mode: paused, trickle, or drain
        #[arg(long, default_value = "drain")]
        archive_repair_mode: String,

        /// Maximum compressed batch size in bytes before splitting/dead-lettering
        #[arg(long)]
        max_batch_bytes: Option<u64>,

        /// Log directory for rolling log files (default: ~/.longhouse/agent/logs, or LONGHOUSE_LOG_DIR env)
        #[arg(long)]
        log_dir: Option<PathBuf>,

        /// Human-readable name for this machine (default: from ~/.longhouse/machine/state.json or hostname)
        #[arg(long)]
        machine_name: Option<String>,
    },

    /// One-shot: scan all provider sessions and ship new events
    Ship {
        /// API URL override (default: from ~/.longhouse/machine/state.json)
        #[arg(long)]
        url: Option<String>,

        /// API token override (default: from ~/.longhouse/machine/device-token)
        #[arg(long)]
        token: Option<String>,

        /// SQLite DB path override
        #[arg(long)]
        db: Option<PathBuf>,

        /// Ship a single file instead of scanning all providers
        #[arg(long)]
        file: Option<PathBuf>,

        /// Provider name override when using --file (claude, codex, antigravity, opencode)
        #[arg(long)]
        provider: Option<String>,

        /// Number of parallel workers (default: CPU count)
        #[arg(long, default_value = "0")]
        workers: usize,

        /// JSON output (machine readable)
        #[arg(long)]
        json: bool,

        /// Compression algorithm: zstd (default) or gzip
        #[arg(long, default_value = "zstd")]
        compression: String,

        /// Maximum compressed batch size in bytes before splitting/dead-lettering
        #[arg(long)]
        max_batch_bytes: Option<u64>,

        /// Human-readable name for this machine (default: from ~/.longhouse/machine/state.json or hostname)
        #[arg(long)]
        machine_name: Option<String>,

        /// Override session ID for managed-local sessions (uses provider's native ID as provider_session_id)
        #[arg(long)]
        session_id: Option<String>,

        /// When using --file, only ship once the unread range includes assistant/tool reply evidence
        #[arg(long)]
        require_reply_evidence: bool,

        /// When using --file, re-parse the whole file under a new source epoch.
        /// The host retires everything the old epoch shipped and serves the
        /// re-parsed copy, so this refreshes a session after a parser fix.
        #[arg(long)]
        replay: bool,
    },

    /// Print the argv the Antigravity Console adapter builds, so a release
    /// canary can execute the adapter's own command line instead of a replica.
    AntigravityConsoleArgv {},

    /// Dev canary: talk directly to `codex app-server` over stdio and capture the full stream
    CodexAppServerCanary {
        /// Initial user prompt to send as the first turn
        #[arg(long)]
        prompt: String,

        /// Working directory to bind the thread to (default: current directory)
        #[arg(long)]
        cwd: Option<PathBuf>,

        /// Reuse an explicit home root instead of creating a fresh temp one; the canary maps CODEX_HOME to <home>/.codex
        #[arg(long)]
        home: Option<PathBuf>,

        /// Approval policy stamped onto thread start/resume
        #[arg(long, default_value = "never")]
        approval_policy: String,

        /// Sandbox mode stamped onto thread start/resume
        #[arg(long, default_value = "read-only")]
        sandbox: String,

        /// Optional model override for thread/turn start
        #[arg(long)]
        model: Option<String>,

        /// Optional reasoning effort override for turn/start
        #[arg(long)]
        effort: Option<String>,

        /// Codex binary to invoke
        #[arg(long, default_value = "codex")]
        codex_bin: String,

        /// App-server transport for the canary client
        #[arg(long, default_value = "stdio")]
        app_server_transport: String,

        /// WebSocket listen port when using --app-server-transport websocket (0 = auto)
        #[arg(long, default_value = "0")]
        listen_port: u16,

        /// Session source tag stamped into new threads
        #[arg(long, default_value = "longhouse_canary")]
        session_source: String,

        /// Resume an existing Codex app-server thread instead of creating a new one
        #[arg(long)]
        resume_thread_id: Option<String>,

        /// Optional follow-up input to send via turn/steer after the initial turn starts
        #[arg(long)]
        steer_text: Option<String>,

        /// Delay before sending --steer-text
        #[arg(long, default_value = "1500")]
        steer_after_ms: u64,

        /// Delay before sending turn/interrupt
        #[arg(long)]
        interrupt_after_ms: Option<u64>,

        /// Auto-approve server-initiated approval requests instead of declining them
        #[arg(long)]
        auto_approve: bool,

        /// Spawn a real `codex --remote` TUI against the managed app-server before sending the prompt
        #[arg(long)]
        spawn_remote_tui: bool,

        /// How long to wait for the remote TUI to stay alive after launch
        #[arg(long, default_value = "3000")]
        remote_tui_grace_ms: u64,

        /// Optional path for the PTY log captured from the remote TUI when --spawn-remote-tui is used
        #[arg(long)]
        remote_tui_log: Option<PathBuf>,

        /// When a second client should subscribe to a remote-TUI-owned thread
        #[arg(long, default_value = "postturn")]
        remote_tui_subscribe_phase: String,

        /// Probe thread/read after the run and report turn count
        #[arg(long)]
        probe_thread_read: bool,

        /// Probe thread/list after the run and report whether the managed thread is discoverable
        #[arg(long)]
        probe_thread_list: bool,

        /// Overall timeout for the full canary run
        #[arg(long, default_value = "60")]
        event_timeout_secs: u64,

        /// Write every client/server message as JSONL for debugging
        #[arg(long)]
        log_jsonl: Option<PathBuf>,

        /// Print the final summary as JSON instead of human-readable text
        #[arg(long)]
        json: bool,

        /// Use the real HOME/CODEX_HOME instead of the default isolated temp home root
        #[arg(long)]
        real_home: bool,

        /// Keep the isolated temp home root after the run for manual inspection
        #[arg(long)]
        keep_home: bool,

        /// Verify Codex hook presence by watching the isolated outbox for idle/thinking/idle
        #[arg(long)]
        verify_hooks: bool,

        /// Sleep this many ms between each websocket message read. Used by the remote
        /// backpressure probe to deliberately drain slower than the server produces,
        /// so the server-side outbound queue can fill and trip the slow-connection
        /// disconnect path on unpatched Codex. 0 disables throttling.
        #[arg(long, default_value = "0")]
        ws_read_throttle_ms: u64,

        /// Insert a drain-and-forward TCP relay between codex's WS listener
        /// and the canary client. The relay sets SO_RCVBUF/SO_SNDBUF to the
        /// platform max on all sockets so kernel buffers stay generous,
        /// giving codex's internal mpsc(128) room to flush. Experiment to
        /// see whether this prevents the slow-connection disconnect bug
        /// without forking codex.
        #[arg(long)]
        proxy_codex_ws: bool,
    },

    /// Bind a transcript path to a managed Longhouse session ID.
    ///
    /// Used by launchers and operator tools to tell the daemon which session
    /// ID to use when shipping a managed-local transcript. Must be called
    /// BEFORE the transcript has new content to ship.
    Bind {
        /// Canonical absolute path to the transcript file
        #[arg(long)]
        path: PathBuf,

        /// Managed Longhouse session ID
        #[arg(long)]
        session_id: String,

        /// Provider name (claude, codex, antigravity)
        #[arg(long, default_value = "claude")]
        provider: String,

        /// SQLite DB path override
        #[arg(long)]
        db: Option<PathBuf>,
    },

    /// Native managed Codex bridge utilities
    CodexBridge {
        #[command(subcommand)]
        command: CodexBridgeCommands,
    },

    /// Native managed Claude channel utilities
    ClaudeChannel {
        #[command(subcommand)]
        command: ClaudeChannelCommands,
    },

    /// The owner-input queue Longhouse's Claude Code mod reads (Claude Helm)
    ClaudeOwnerInput {
        #[command(subcommand)]
        command: ClaudeOwnerInputCommands,
    },

    /// Receives the reply text Longhouse's Claude Code mod forwards and publishes
    /// it as the live preview; `longhouse claude` starts it and closes its stdin.
    ClaudeLiveRelay {
        #[arg(long)]
        socket: PathBuf,

        #[arg(long)]
        session: String,

        #[arg(long)]
        run: String,

        #[arg(long, default_value = "")]
        provider_session: String,
    },

    /// Native Claude PreToolUse permission hook (installed by the device facade).
    ClaudePermissionGate,

    #[command(hide = true)]
    OpencodeCoordination,
    #[command(hide = true)]
    ManagedChannel {
        #[arg(value_parser = ["pi", "omp", "antigravity", "claude"])]
        provider: String,
        native: Option<String>,
    },

    /// Native Claude lifecycle hook (installed by the device facade).
    ClaudeLifecycleHook,

    /// Native managed Cursor Helm control utilities
    CursorHelm {
        #[command(subcommand)]
        command: CursorHelmCommands,
    },
    /// Launch and control a stock interactive Pi session through a private local channel.
    PiHelm {
        #[command(subcommand)]
        command: PiHelmCommands,
    },
    /// Launch and control a stock interactive OMP session through a private local channel.
    OmpHelm {
        #[command(subcommand)]
        command: OmpHelmCommands,
    },
    /// Native Cursor transcript/binding evidence hook.
    CursorLifecycleHook {
        #[arg(default_value = "unknown")]
        event: String,
    },
    /// Native fail-closed Cursor permission hook.
    CursorPermissionHook {
        #[arg(default_value = "unknown")]
        event: String,
    },

    /// Start or stop the native OpenCode localhost server bridge.
    OpencodeBridge {
        #[command(subcommand)]
        command: OpencodeBridgeCommands,
    },

    /// Native device command surface scaffold
    Device {
        #[command(subcommand)]
        command: DeviceCommands,
    },

    /// Native-pair update status, checks, and rollback
    Update {
        #[command(subcommand)]
        command: UpdateCommands,
    },

    /// Host disk guard: free-space pressure and recent writers
    DiskGuard {
        #[command(subcommand)]
        command: DiskGuardCommands,
    },
}

#[derive(Subcommand)]
enum DiskGuardCommands {
    /// Show the guard's last evaluation and live free space
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum UpdateCommands {
    /// Print the last recorded update status.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Run an update check now instead of waiting for the daemon's tick.
    Check {
        #[arg(long)]
        json: bool,
    },
    /// List native releases already present on this machine.
    ///
    /// These are the versions `rollback` can reach without a network.
    Releases {
        #[arg(long)]
        json: bool,
    },
    /// Reinstall a release already on disk. Never touches the network.
    Rollback {
        /// Release version to restore, e.g. `0.1.32`.
        #[arg(long)]
        version: String,
    },
}

#[derive(Subcommand)]
enum OpencodeBridgeCommands {
    /// Start a stock OpenCode server and create its managed provider session.
    Start {
        #[arg(long)]
        session_id: String,
        #[arg(long)]
        run_id: String,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        opencode_bin: Option<String>,
        #[arg(long)]
        claude_dir: Option<PathBuf>,
        #[arg(long, default_value = "detached")]
        launch_mode: String,
        #[arg(long)]
        resume_provider_session_id: Option<String>,
        #[arg(long)]
        model: Option<String>,
    },
    /// Stop a native OpenCode bridge only when its recorded process identity matches.
    Stop {
        #[arg(long)]
        session_id: String,
        #[arg(long)]
        claude_dir: Option<PathBuf>,
        #[arg(long)]
        terminal_reason: Option<String>,
    },
    /// Attach the stock OpenCode TUI without exposing bridge credentials.
    Attach {
        #[arg(long)]
        session_id: String,
        #[arg(long)]
        opencode_bin: Option<String>,
        #[arg(long)]
        claude_dir: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
    },
}

#[derive(Subcommand)]
enum DeviceCommands {
    /// Read local conversation text into the Mac app over its private stdout pipe.
    #[command(hide = true)]
    LocalHistory,

    /// Print the native device-entrypoint contract
    Plan {
        /// Emit the full native device-entrypoint contract as JSON
        #[arg(long)]
        json: bool,
    },

    /// Print the current native device command status summary
    Status {
        /// Emit the status summary as JSON
        #[arg(long)]
        json: bool,
    },

    /// Print the projects agents have worked in here, as JSON, for Longhouse.app
    #[command(hide = true)]
    Projects,

    /// Print the machine's import scope and how much local history it covers
    ImportScope {
        /// Emit the scope and per-provider counts as JSON
        #[arg(long)]
        json: bool,
    },

    /// Print the native local-health snapshot used by Longhouse.app
    LocalHealth {
        /// Emit the local health snapshot as JSON
        #[arg(long)]
        json: bool,

        /// Longhouse state root override; reads <state-root>/agent/engine-status.json
        #[arg(long)]
        state_root: Option<PathBuf>,
    },

    /// Inspect retained source evidence for blocked storage-v2 sources.
    ///
    /// Health output has told users to run this since before it existed; the
    /// only affordance was a button in the macOS panel, and resolving the
    /// 2026-08-04 block required hand-editing SQLite.
    ShippingInspect {
        /// Limit to one source epoch instead of every blocked source.
        #[arg(long)]
        source_epoch: Option<String>,

        /// List every active source, not only those holding an upload.
        #[arg(long)]
        all: bool,

        /// Emit the inspection as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Discard a blocked source's retained envelope after inspecting it.
    ///
    /// Deliberately no `retry`: re-posting an identical envelope that was
    /// structurally refused cannot change the admission fact, so it would only
    /// look like an action. The local transcript file is untouched — this drops
    /// the queued upload attempt, not the evidence.
    /// Re-derive what should be durable from the source files and the sealed
    /// payload files, and compare it with the cursors this machine and the host
    /// claim. Read-only; exits non-zero on any alarm.
    DurabilityAudit {
        /// JSON map of `source_epoch` to the host's `accepted_through`.
        #[arg(long)]
        receipts: Option<std::path::PathBuf>,
        /// Audit only this many prefix bytes per epoch (sampled prefix).
        #[arg(long)]
        sample_bytes: Option<u64>,
        /// Audit at most this many of the most recent epochs.
        #[arg(long)]
        limit: Option<usize>,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Ship a session again that a Runtime Host reported deleted.
    ///
    /// A 410 `session_deleted` makes this machine pass the session's later
    /// turns over for an hour at a time. Use this when the session is back on
    /// the host (a restore or an undelete) and should ship now.
    ShippingResume {
        /// The Longhouse session id the host reported deleted.
        #[arg(long)]
        session_id: String,
    },

    ShippingDiscard {
        /// The source epoch to discard, as reported by shipping-inspect.
        #[arg(long)]
        source_epoch: String,

        /// Required. Discarding is not reversible from here.
        #[arg(long)]
        confirm: bool,
    },

    /// Print a read-only native repair recommendation from local state
    RepairPlan {
        /// Emit the native repair recommendation as JSON
        #[arg(long)]
        json: bool,

        /// Longhouse state root override; reads <state-root>/agent and <state-root>/machine
        #[arg(long)]
        state_root: Option<PathBuf>,
    },

    /// Restart an existing configured Machine Agent service when native repair can do so safely
    Repair {
        /// Emit the native repair execution result as JSON
        #[arg(long)]
        json: bool,

        /// Plan the native repair action without restarting the service
        #[arg(long)]
        dry_run: bool,

        /// Create or repair the stable-home Machine Agent service artifact
        #[arg(long)]
        repair_service: bool,

        /// Longhouse state root override; reads <state-root>/agent and <state-root>/machine
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ClaudeChannelCommands {
    /// Run the local MCP channel bridge that Claude connects to over stdio
    Serve {
        #[arg(long)]
        session_id: Option<String>,

        #[arg(long)]
        run_id: Option<String>,

        #[arg(long)]
        provider_session_id: Option<String>,

        #[arg(long)]
        state_root: Option<PathBuf>,

        #[arg(long, default_value = "0")]
        port: u16,

        #[arg(long)]
        claude_pid: Option<i32>,

        #[arg(long)]
        cwd: Option<String>,
    },

    /// Send a live message into the active Claude channel bridge
    Send {
        #[arg(long)]
        session_id: String,

        #[arg(long)]
        text: String,

        #[arg(long)]
        meta: Vec<String>,

        #[arg(long)]
        state_root: Option<PathBuf>,

        #[arg(long, default_value = "10.0")]
        wait_secs: f64,
    },

    /// Send SIGINT to the Claude process associated with the bridge state
    Interrupt {
        #[arg(long)]
        session_id: String,

        #[arg(long)]
        state_root: Option<PathBuf>,

        #[arg(long, default_value = "10.0")]
        wait_secs: f64,
    },

    /// Print the current local bridge state without exposing secrets
    Inspect {
        #[arg(long)]
        session_id: String,

        #[arg(long)]
        state_root: Option<PathBuf>,

        #[arg(long, default_value = "10.0")]
        wait_secs: f64,
    },
}

#[derive(Subcommand)]
enum ClaudeOwnerInputCommands {
    /// Stream this session's owner inputs as JSON lines until stdout closes
    Watch {
        #[arg(long)]
        session: String,

        /// The mod copy running this watcher; questions another copy left
        /// open are dropped when it starts
        #[arg(long, default_value = "")]
        instance: String,

        #[arg(long)]
        state_root: Option<PathBuf>,
    },

    /// Take a pending input before submitting it; exits 3 when it is gone
    Claim {
        #[arg(long)]
        session: String,

        #[arg(long)]
        id: String,

        #[arg(long)]
        state_root: Option<PathBuf>,
    },

    /// Record the AskUserQuestion dialog the mod has open; reads its
    /// `questions` input as JSON on stdin
    QuestionOpen {
        #[arg(long)]
        session: String,

        #[arg(long)]
        tool_use_id: String,

        /// The mod copy holding the dialog
        #[arg(long)]
        instance: String,

        #[arg(long)]
        state_root: Option<PathBuf>,
    },

    /// Clear the open question record if it is still this call's
    QuestionClose {
        #[arg(long)]
        session: String,

        #[arg(long)]
        tool_use_id: String,

        #[arg(long)]
        state_root: Option<PathBuf>,
    },

    /// Record what happened to a claimed input
    Ack {
        #[arg(long)]
        session: String,

        #[arg(long)]
        id: String,

        #[arg(long)]
        state: String,

        #[arg(long)]
        detail: Option<String>,

        #[arg(long)]
        turn_id: Option<String>,

        #[arg(long)]
        state_root: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum CursorHelmCommands {
    /// Install the native Cursor lifecycle and permission hooks.
    ConfigureHooks {
        #[arg(long)]
        cursor_dir: Option<PathBuf>,
    },
    /// Launch stock cursor-agent in a native-owned PTY.
    Launch {
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        token: Option<String>,
        #[arg(long)]
        resume_session: Option<String>,
        #[arg(long)]
        cursor_bin: Option<String>,
        #[arg(long)]
        config_dir: Option<PathBuf>,
        #[arg(long, alias = "permission-policy")]
        permission_mode: Option<String>,
        #[arg(long)]
        verbose: bool,
        #[arg(long)]
        open: bool,
        #[arg(last = true, allow_hyphen_values = true)]
        cursor_args: Vec<String>,
    },
    /// Terminate a live Cursor Helm session via its control socket
    Stop {
        #[arg(long)]
        session_id: String,

        /// Override the cursor-helm state directory (tests / isolation)
        #[arg(long)]
        state_root: Option<PathBuf>,
    },

    /// Send text into a live Cursor Helm session
    Send {
        #[arg(long)]
        session_id: String,

        #[arg(long)]
        text: String,

        #[arg(long)]
        state_root: Option<PathBuf>,
    },

    /// Interrupt the active Cursor Helm turn
    Interrupt {
        #[arg(long)]
        session_id: String,

        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Serve the Cursor MCP coordination tools for the inherited session.
    CoordinationMcp,
}

#[derive(Subcommand)]
enum PiHelmCommands {
    /// Launch the stock Pi TUI in the invoking terminal.
    Launch {
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        session_dir: Option<PathBuf>,
        #[arg(long)]
        resume_session: Option<String>,
        #[arg(long)]
        pi_bin: Option<String>,
        #[arg(long)]
        url: Option<String>,
    },
    /// Send input to the native Pi session, using Pi's follow-up queue while busy.
    Send {
        #[arg(long)]
        session_id: String,
        #[arg(long)]
        text: String,
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Queue native Pi steering input for the next model call.
    Steer {
        #[arg(long)]
        session_id: String,
        #[arg(long)]
        text: String,
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Abort the current native Pi operation.
    Abort {
        #[arg(long)]
        session_id: String,
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Terminate the owned Pi execution and its process group.
    Terminate {
        #[arg(long)]
        session_id: String,
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum OmpHelmCommands {
    /// Launch the stock OMP TUI in the invoking terminal.
    Launch {
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        profile: Option<String>,
        #[arg(long)]
        session_dir: Option<PathBuf>,
        #[arg(long)]
        resume_session: Option<String>,
        #[arg(long)]
        omp_bin: Option<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        token: Option<String>,
    },
    /// Send input to the native OMP session, using its native follow-up queue while busy.
    Send {
        #[arg(long)]
        session_id: String,
        #[arg(long)]
        text: String,
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Steer the active native OMP turn.
    Steer {
        #[arg(long)]
        session_id: String,
        #[arg(long)]
        text: String,
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Abort the active native OMP turn.
    Abort {
        #[arg(long)]
        session_id: String,
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Terminate the owned OMP execution.
    Terminate {
        #[arg(long)]
        session_id: String,
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum CodexBridgeCommands {
    /// Start a detached bridge daemon and print the ready thread metadata
    Start {
        #[arg(long)]
        session_id: String,

        /// Catalog-owned execution identity for this managed launch.
        #[arg(long)]
        run_id: Option<String>,

        #[arg(long)]
        cwd: PathBuf,

        #[arg(long)]
        url: String,

        #[arg(long, default_value = "codex")]
        codex_bin: String,

        #[arg(long)]
        approval_policy: Option<String>,

        #[arg(long)]
        sandbox: Option<String>,

        #[arg(long)]
        model: Option<String>,

        #[arg(long)]
        model_reasoning_effort: Option<String>,

        #[arg(long)]
        machine_name: Option<String>,

        #[arg(long)]
        auto_approve: bool,

        /// Debug/canary: hold structured user-input requests for Longhouse response instead of immediate fallback.
        #[arg(long, hide = true)]
        hold_user_input_requests: bool,

        /// Debug/canary: hold permission-approval requests for Longhouse response instead of immediate auto-accept/decline.
        #[arg(long, hide = true)]
        hold_permission_requests: bool,

        #[arg(long)]
        state_root: Option<PathBuf>,

        #[arg(long)]
        longhouse_home: Option<PathBuf>,

        /// Dev/test isolation root. Sets the bridge state root to
        /// <root>/longhouse/managed-local/codex-bridge and Longhouse home to
        /// <root>/longhouse.
        #[arg(long, conflicts_with_all = ["state_root", "longhouse_home"])]
        isolation_root: Option<PathBuf>,

        #[arg(long)]
        log_file: Option<PathBuf>,

        #[arg(long, default_value_t = 25)]
        start_timeout_secs: u64,

        /// Create the initial Codex thread ourselves via thread/start.
        #[arg(long)]
        create_initial_thread: bool,

        /// Resume an existing Codex thread instead of creating a fresh one.
        #[arg(long)]
        resume_thread_id: Option<String>,

        /// Existing Codex rollout/transcript path for --resume-thread-id.
        #[arg(long)]
        resume_thread_path: Option<String>,

        /// Persisted lifecycle mode for this bridge.
        #[arg(long, default_value = "tui")]
        launch_mode: String,

        /// Pid of the CLI wrapper launching this bridge. The bridge exits once
        /// neither this wrapper nor a provider terminal remains.
        #[arg(long)]
        owner_pid: Option<u32>,

        #[arg(long)]
        json: bool,
    },

    /// Long-lived bridge daemon process (normally started via `codex-bridge start`)
    Run {
        #[arg(long)]
        session_id: String,

        /// Launch-scoped execution identity forwarded by `codex-bridge start`.
        #[arg(long, hide = true)]
        run_id: Option<String>,

        /// Launch-scoped control identity forwarded by `codex-bridge start`.
        #[arg(long, hide = true)]
        connection_id: Option<String>,

        /// Launch-scoped lease generation forwarded by `codex-bridge start`.
        #[arg(long, hide = true)]
        lease_generation: Option<String>,

        #[arg(long)]
        cwd: PathBuf,

        #[arg(long)]
        url: String,

        #[arg(long, default_value = "codex")]
        codex_bin: String,

        #[arg(long)]
        approval_policy: Option<String>,

        #[arg(long)]
        sandbox: Option<String>,

        #[arg(long)]
        model: Option<String>,

        #[arg(long)]
        model_reasoning_effort: Option<String>,

        #[arg(long)]
        machine_name: Option<String>,

        #[arg(long)]
        auto_approve: bool,

        /// Debug/canary: hold structured user-input requests for Longhouse response instead of immediate fallback.
        #[arg(long, hide = true)]
        hold_user_input_requests: bool,

        /// Debug/canary: hold permission-approval requests for Longhouse response instead of immediate auto-accept/decline.
        #[arg(long, hide = true)]
        hold_permission_requests: bool,

        #[arg(long)]
        longhouse_home: Option<PathBuf>,

        #[arg(long)]
        state_file: PathBuf,

        #[arg(long)]
        log_file: PathBuf,

        /// Create the initial Codex thread ourselves via thread/start.
        #[arg(long)]
        create_initial_thread: bool,

        /// Resume an existing Codex thread instead of creating a fresh one.
        #[arg(long)]
        resume_thread_id: Option<String>,

        /// Existing Codex rollout/transcript path for --resume-thread-id.
        #[arg(long)]
        resume_thread_path: Option<String>,

        /// Persisted lifecycle mode for this bridge.
        #[arg(long, default_value = "tui")]
        launch_mode: String,

        /// Pid of the CLI wrapper launching this bridge. The bridge exits once
        /// neither this wrapper nor a provider terminal remains.
        #[arg(long)]
        owner_pid: Option<u32>,
    },

    /// Attach stock Codex TUI to a running managed bridge
    Attach {
        #[arg(long)]
        session_id: String,

        #[arg(long)]
        state_root: Option<PathBuf>,

        #[arg(long)]
        codex_bin: Option<String>,
    },

    /// Send a prompt into a running managed bridge thread
    Send {
        #[arg(long)]
        session_id: String,

        #[arg(long)]
        text: String,

        #[arg(long)]
        state_root: Option<PathBuf>,

        /// Debug/operator escape hatch: route directly to Codex app-server if bridge IPC is unavailable.
        #[arg(long, hide = true)]
        allow_direct_ws_fallback: bool,

        /// JSON array of attachment refs: `[{"id":"...","mime_type":"image/png","sha256":"...","blob_url":"..."}]`.
        /// Empty / unset means text-only.
        #[arg(long)]
        attachments_json: Option<String>,

        #[arg(long)]
        json: bool,
    },

    /// Interrupt the currently active turn for a managed bridge thread
    Interrupt {
        #[arg(long)]
        session_id: String,

        #[arg(long)]
        state_root: Option<PathBuf>,
    },

    /// Send a mid-turn steer into the currently active turn.
    ///
    /// Exits 2 and prints `error_code: turn_ended` when the app-server
    /// reports the expected turn id is no longer active — callers should
    /// treat that as a product-level "too late" signal rather than a
    /// generic failure.
    Steer {
        #[arg(long)]
        session_id: String,

        #[arg(long)]
        text: String,

        #[arg(long)]
        state_root: Option<PathBuf>,

        /// JSON array of attachment refs (same shape as `send --attachments-json`).
        #[arg(long)]
        attachments_json: Option<String>,
    },

    /// Answer a held structured provider question through the managed bridge IPC socket.
    #[command(hide = true)]
    PauseResponse {
        #[arg(long)]
        session_id: String,

        #[arg(long)]
        request_key: String,

        #[arg(long, default_value = "answer")]
        decision: String,

        #[arg(long)]
        answers_json: Option<String>,

        #[arg(long)]
        content_json: Option<String>,

        #[arg(long)]
        message: Option<String>,

        #[arg(long)]
        state_root: Option<PathBuf>,

        #[arg(long)]
        json: bool,
    },

    /// Terminate a managed bridge and its local Codex app-server child
    Stop {
        #[arg(long)]
        session_id: String,

        #[arg(long)]
        state_root: Option<PathBuf>,

        /// Terminal reason to record when the bridge accepts the stop.
        #[arg(long)]
        reason: Option<String>,

        /// Acknowledge that this terminates the provider execution.
        #[arg(long)]
        force: bool,
    },
}

fn resolve_log_dir(log_dir_arg: Option<&std::path::Path>) -> std::path::PathBuf {
    if let Some(p) = log_dir_arg {
        return p.to_path_buf();
    }
    if let Ok(dir) = std::env::var("LONGHOUSE_LOG_DIR") {
        return std::path::PathBuf::from(dir);
    }
    config::get_agent_log_dir().unwrap_or_else(|_| {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        std::path::PathBuf::from(home)
            .join(".longhouse")
            .join("agent")
            .join("logs")
    })
}

fn prune_old_logs(log_dir: &std::path::Path, keep_days: u64) {
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(keep_days * 86400))
        .unwrap_or(std::time::UNIX_EPOCH);

    if let Ok(entries) = std::fs::read_dir(log_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            // daily_log::DailyLogFile writes files named "engine.log.YYYY-MM-DD"
            // Match by file_name prefix rather than extension
            let is_engine_log = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("engine.log"))
                .unwrap_or(false);
            if is_engine_log {
                if let Ok(meta) = std::fs::metadata(&path) {
                    if let Ok(modified) = meta.modified() {
                        if modified < cutoff {
                            let _ = std::fs::remove_file(&path);
                        }
                    }
                }
            }
        }
    }
}

/// The log filter: `RUST_LOG` as comma-separated `target=level` / `level`
/// directives, then `longhouse_engine=info` on top.
///
/// Matches what `EnvFilter::from_default_env().add_directive(..)` did for
/// those directives: an unparseable directive is skipped, an empty or
/// entirely invalid `RUST_LOG` means ERROR for everything, and the engine's
/// own target is always INFO. Span and field directives are not supported.
fn log_filter(rust_log: Option<&str>) -> tracing_subscriber::filter::Targets {
    use tracing_subscriber::filter::{LevelFilter, Targets};

    let mut filter = Targets::new();
    let mut any_valid = false;
    for directive in rust_log.unwrap_or("").split(',').map(str::trim) {
        if directive.is_empty() {
            continue;
        }
        let Ok(parsed) = directive.parse::<Targets>() else {
            continue;
        };
        any_valid = true;
        if let Some(level) = parsed.default_level() {
            filter = filter.with_default(level);
        }
        for (target, level) in parsed.iter() {
            filter = filter.with_target(target.to_string(), level);
        }
    }
    if !any_valid {
        filter = filter.with_default(LevelFilter::ERROR);
    }
    filter.with_target("longhouse_engine", LevelFilter::INFO)
}

fn init_tracing_subscriber<W>(writer: W, ansi: bool) -> anyhow::Result<()>
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_ansi(ansi);
    tracing_subscriber::registry()
        .with(log_filter(std::env::var("RUST_LOG").ok().as_deref()))
        .with(fmt_layer)
        .try_init()?;
    Ok(())
}

/// Commands that hand the invoking terminal to a full-screen provider TUI.
/// Their stderr is the TUI's screen, so a log line written there is drawn over
/// it; they log to the daily engine log file like the daemon does. Code that
/// runs while the TUI is up must use `tracing` (or `DeferredNotices` for text
/// the user needs after exit), never `eprintln!`.
fn owns_terminal(command: &Commands) -> bool {
    matches!(
        command,
        Commands::OmpHelm {
            command: OmpHelmCommands::Launch { .. }
        } | Commands::PiHelm {
            command: PiHelmCommands::Launch { .. }
        } | Commands::CursorHelm {
            command: CursorHelmCommands::Launch { .. }
        } | Commands::CodexBridge {
            command: CodexBridgeCommands::Attach { .. }
        } | Commands::OpencodeBridge {
            command: OpencodeBridgeCommands::Attach { .. }
        }
    )
}

/// Log to the rolling daily engine log file, pruning week-old files.
fn init_file_tracing(log_dir: Option<&std::path::Path>) -> anyhow::Result<()> {
    let log_path = resolve_log_dir(log_dir);
    std::fs::create_dir_all(&log_path)?;
    prune_old_logs(&log_path, 7);
    init_tracing_subscriber(daily_log::DailyLogFile::new(log_path, "engine.log"), false)
}

fn main() -> anyhow::Result<()> {
    // A provider launch can re-exec this binary as its disclaiming trampoline.
    spawn_responsibility::run_trampoline_if_requested();
    // A QA engine reads the factory's fault selection before anything else (no-op in a release build).
    qa_fault::load_config();
    let cli = Cli::parse();

    // One Machine Agent per Longhouse home, taken before anything else: the
    // cleanup below would otherwise delete a running agent's files. Held until
    // this process exits.
    let _machine_agent_lock = if matches!(cli.command, Commands::Connect { .. }) {
        let (lock, acquired) = machine_agent_lock::acquire(&config::get_agent_dir()?)?;
        if let machine_agent_lock::Acquired::TookOverFrom(pid) = acquired {
            eprintln!("Taking over from a Machine Agent that is no longer running (pid {pid}).");
        }
        Some(lock)
    } else {
        None
    };

    // Drop leftover image-attach blobs from prior processes before touching
    // anything else. Cheap, best-effort, no-op when empty.
    if matches!(cli.command, Commands::Connect { .. }) {
        crate::codex_attachments::cleanup_orphan_tmpdirs();
        crate::input_attachments::cleanup_orphan_console_staging();
        crate::fork_staging::cleanup_orphan_fork_staging();
    }

    // The daemon and terminal-owning commands use the rolling log file; every
    // other command logs to stderr as usual.
    match &cli.command {
        Commands::Connect { log_dir, .. } => init_file_tracing(log_dir.as_deref())?,
        command if owns_terminal(command) => init_file_tracing(None)?,
        _ => {
            init_tracing_subscriber(std::io::stderr, true)?;
        }
    }

    match cli.command {
        Commands::DiskGuard {
            command: DiskGuardCommands::Status { json },
        } => {
            let state = disk_guard::state_path()
                .as_deref()
                .and_then(disk_guard::read_state);
            let live_free = config::get_longhouse_home()
                .ok()
                .and_then(|home| disk_guard::free_bytes(&home));
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "live_free_bytes": live_free,
                        "guard": state,
                    }))?
                );
            } else {
                const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
                if let Some(free) = live_free {
                    println!("free now: {:.1} GiB", free as f64 / GIB);
                }
                match state {
                    None => println!("guard: no evaluation recorded (engine not running?)"),
                    Some(state) => {
                        println!(
                            "level: {}  burn: {:.2} GiB/min  eta: {}  (as of {})",
                            state.level.as_str(),
                            state.burn_gib_per_min,
                            state
                                .eta_minutes
                                .map(|eta| format!("{eta:.0} min"))
                                .unwrap_or_else(|| "-".to_string()),
                            state
                                .updated_at
                                .map(|at| at.to_rfc3339())
                                .unwrap_or_default(),
                        );
                        for writer in &state.writers {
                            println!(
                                "writer: {} {} {} MiB recently ({})",
                                writer.provider,
                                writer.session_id,
                                writer.bytes_written_recently / (1024 * 1024),
                                writer.top_command
                            );
                        }
                    }
                }
            }
        }
        Commands::BuildIdentity { json } => {
            let identity = build_identity::BuildIdentity::current();
            if json {
                println!("{}", serde_json::to_string_pretty(&identity)?);
            } else {
                println!("version: {}", identity.version);
                println!("commit: {}", identity.commit);
                println!("commit_short: {}", identity.commit_short);
                println!("dirty: {}", identity.dirty);
                println!("built_at: {}", identity.built_at);
                println!("channel: {}", identity.channel);
            }
        }
        Commands::Connect {
            url,
            token,
            db,
            compression,
            fallback_scan_secs,
            spool_replay_secs,
            archive_repair_mode,
            max_batch_bytes,
            log_dir: _,
            machine_name,
        } => {
            let algo = parse_compression_algo(&compression)?;
            let archive_repair_mode = daemon::ArchiveRepairMode::parse(&archive_repair_mode)?;
            let shipper_config = ShipperConfig::from_env()?.with_overrides(
                url.as_deref(),
                token.as_deref(),
                db.as_deref(),
                None,
                machine_name.as_deref(),
                max_batch_bytes,
            );
            // The stored address is judged by the same plaintext-http rule
            // `longhouse auth` applied when it was stored: a hand-edited or
            // older state file does not get to send the token in the clear.
            shipper_config.enforce_transport()?;
            pipeline::compressor::set_machine_name(&shipper_config.machine_name);

            let connect_config = daemon::ConnectConfig {
                shipper_config,
                algo,
                fallback_scan_secs,
                spool_replay_secs,
                archive_repair_mode,
                flight_recorder_dir: if flight::flight_recorder_enabled() {
                    Some(config::get_agent_flight_dir()?)
                } else {
                    None
                },
            };

            // Keep LocalSet-based transcript jobs available while letting Send
            // tasks such as the control WebSocket heartbeat and HTTP egress
            // work run on worker threads if local file processing stalls.
            let default_worker_threads = (config::cpu_count() / 2).max(4);
            let worker_threads = std::env::var("LONGHOUSE_ENGINE_WORKER_THREADS")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .filter(|value| *value > 0)
                .unwrap_or(default_worker_threads);
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(worker_threads)
                .enable_all()
                .build()?;
            let local = tokio::task::LocalSet::new();
            rt.block_on(local.run_until(daemon::run(connect_config)))?;
        }
        Commands::Parse {
            path,
            offset,
            dump_events,
            dump_facts,
            provider,
            compress,
        } => {
            commands::cmd_parse::cmd_parse(
                &path,
                offset,
                dump_events,
                dump_facts,
                provider.as_deref(),
                compress,
            )?;
        }
        Commands::RecoverState { db, dry_run, json } => {
            let db_path = state::db::resolve_db_path(db.as_deref())?;
            let report = state::recover::recover_state_database(&db_path, dry_run)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "{} {}",
                    if report.dry_run {
                        "Would recover"
                    } else {
                        "Recovered"
                    },
                    db_path.display()
                );
                for table in &report.tables {
                    println!(
                        "  {:<24} {:>7} kept  {:>7} rejected  ({} attributed)",
                        table.table, table.recovered, table.rejected, table.attributed
                    );
                }
                for note in &report.notes {
                    println!("  note: {note}");
                }
            }
        }
        Commands::Bench {
            level,
            compress,
            parallel,
            workers,
            compression,
            ship_url,
            ship_token,
            ship_machine_id,
            ship_concurrency,
            mixed_live_count,
            mixed_live_max_p95_ms,
            synthetic_files,
            synthetic_events_per_file,
            synthetic_bytes_per_event,
        } => {
            let algo = parse_compression_algo(&compression)?;
            commands::cmd_bench::cmd_bench(
                &level,
                compress,
                parallel,
                workers,
                algo,
                ship_url.as_deref(),
                ship_token.as_deref(),
                ship_machine_id.as_deref(),
                ship_concurrency.max(1),
                mixed_live_count,
                mixed_live_max_p95_ms,
                synthetic_files,
                synthetic_events_per_file,
                synthetic_bytes_per_event,
            )?;
        }
        Commands::Ship {
            url,
            token,
            db,
            file,
            provider,
            workers,
            json,
            compression,
            max_batch_bytes,
            machine_name,
            session_id,
            require_reply_evidence,
            replay,
        } => {
            let algo = parse_compression_algo(&compression)?;
            // Initialize machine name for payload labeling
            if let Some(ref name) = machine_name {
                pipeline::compressor::set_machine_name(name);
            } else {
                // Load from canonical machine state (reads ~/.longhouse/machine/state.json)
                let cfg = ShipperConfig::from_env().unwrap_or_default();
                pipeline::compressor::set_machine_name(&cfg.machine_name);
            }
            // Build tokio runtime for async HTTP
            let rt = tokio::runtime::Runtime::new()?;
            if let Some(path) = file.as_ref() {
                rt.block_on(commands::cmd_ship::cmd_ship_file(
                    path,
                    provider.as_deref(),
                    url.as_deref(),
                    token.as_deref(),
                    db.as_deref(),
                    json,
                    algo,
                    max_batch_bytes,
                    session_id.as_deref(),
                    require_reply_evidence,
                    replay,
                    machine_name.as_deref(),
                ))?;
            } else {
                rt.block_on(commands::cmd_ship::cmd_ship(
                    url.as_deref(),
                    token.as_deref(),
                    db.as_deref(),
                    workers,
                    json,
                    algo,
                    max_batch_bytes,
                    machine_name.as_deref(),
                ))?;
            }
        }
        Commands::AntigravityConsoleArgv {} => {
            let argv = antigravity_acp::console_turn_argv();
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "binary_env": "LONGHOUSE_ANTIGRAVITY_BIN",
                    "default_binary": antigravity_acp::DEFAULT_ANTIGRAVITY_BIN,
                    "args": argv,
                }))?
            );
        }
        Commands::CodexAppServerCanary {
            prompt,
            cwd,
            home,
            approval_policy,
            sandbox,
            model,
            effort,
            codex_bin,
            app_server_transport,
            listen_port,
            session_source,
            resume_thread_id,
            steer_text,
            steer_after_ms,
            interrupt_after_ms,
            auto_approve,
            spawn_remote_tui,
            remote_tui_grace_ms,
            remote_tui_log,
            remote_tui_subscribe_phase,
            probe_thread_read,
            probe_thread_list,
            event_timeout_secs,
            log_jsonl,
            json,
            real_home,
            keep_home,
            verify_hooks,
            ws_read_throttle_ms,
            proxy_codex_ws,
        } => {
            let rt = tokio::runtime::Runtime::new()?;
            let summary = rt.block_on(run_codex_app_server_canary(CanaryConfig {
                prompt,
                cwd: cwd.unwrap_or(std::env::current_dir()?),
                home_override: home,
                approval_policy,
                sandbox,
                model,
                effort,
                codex_bin,
                app_server_transport: parse_app_server_transport(&app_server_transport)?,
                listen_port,
                session_source,
                resume_thread_id,
                steer_text,
                steer_after_ms,
                interrupt_after_ms,
                auto_approve,
                spawn_remote_tui,
                remote_tui_grace_ms,
                remote_tui_log,
                remote_tui_subscribe_phase: parse_remote_tui_subscribe_phase(
                    &remote_tui_subscribe_phase,
                )?,
                probe_thread_read,
                probe_thread_list,
                event_timeout_secs,
                log_jsonl,
                isolate_home: !real_home,
                keep_home,
                verify_hooks,
                ws_read_throttle_ms,
                proxy_codex_ws,
            }))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!("thread_id: {}", summary.thread_id);
                println!("turn_id: {}", summary.turn_id);
                println!("turn_status: {}", summary.turn_status);
                println!("sandbox: {}", summary.sandbox);
                if !summary.assistant_text.is_empty() {
                    println!("assistant_text: {}", summary.assistant_text);
                }
                if let Some(path) = summary.log_jsonl.as_deref() {
                    println!("log_jsonl: {}", path);
                }
                if let Some(home) = summary.isolated_home_path.as_deref() {
                    println!("isolated_home: {}", home);
                }
                println!("effective_home: {}", summary.effective_home_path);
                println!(
                    "effective_codex_home: {}",
                    summary.effective_codex_home_path
                );
                println!(
                    "remote_tui_subscribe_phase: {}",
                    summary.remote_tui_subscribe_phase
                );
                if let Some(path) = summary.thread_path.as_deref() {
                    println!("thread_path: {}", path);
                    println!("thread_path_exists: {}", summary.thread_path_exists);
                    println!(
                        "thread_path_within_home: {}",
                        summary.thread_path_within_home
                    );
                }
                if summary.hook_session_id.is_some() {
                    println!("hook_states: {:?}", summary.hook_states);
                    println!(
                        "hook_notification_counts: {:?}",
                        summary.hook_notification_counts
                    );
                }
                if !summary.server_request_counts.is_empty() {
                    println!("server_request_counts: {:?}", summary.server_request_counts);
                }
                if let Some(turn_count) = summary.thread_read_turn_count {
                    println!("thread_read_turn_count: {}", turn_count);
                }
                if let Some(thread_list_count) = summary.thread_list_count {
                    println!("thread_list_count: {}", thread_list_count);
                }
                if let Some(contains_thread) = summary.thread_list_contains_thread {
                    println!("thread_list_contains_thread: {}", contains_thread);
                }
                if !summary.response_errors.is_empty() {
                    println!("response_errors: {:?}", summary.response_errors);
                }
            }
        }
        Commands::Bind {
            path,
            session_id,
            provider,
            db,
        } => {
            let conn = open_db(db.as_deref())?;
            let sb = state::session_binding::SessionBinding::new(&conn);
            let canonical = std::fs::canonicalize(&path)
                .unwrap_or_else(|_| path.clone())
                .to_string_lossy()
                .to_string();
            if provider.eq_ignore_ascii_case("codex") {
                if let Some(reason) = codex_bridge::codex_managed_bind_rejection_reason(
                    &session_id,
                    &canonical,
                    None,
                )? {
                    eprintln!("{reason}");
                    return Ok(());
                }
            }
            sb.bind(&canonical, &session_id, &provider)?;
            eprintln!("Bound {} → {}", canonical, session_id);
        }
        Commands::Update { command } => match command {
            UpdateCommands::Status { json } => {
                // `None` is printed as an explicit "never checked" rather than
                // an empty object, so the absence of a check is legible.
                let status = update::read_status();
                if json {
                    println!("{}", serde_json::to_string_pretty(&status)?);
                } else {
                    match status {
                        Some(status) => println!("{}", update::describe_status(&status)),
                        None => println!("No update check has completed on this machine yet."),
                    }
                }
            }
            UpdateCommands::Check { json } => {
                let client = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::limited(5))
                    .build()?;
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(update::run_check_once(&client));
                let status = update::read_status();
                if json {
                    println!("{}", serde_json::to_string_pretty(&status)?);
                } else if let Some(status) = status {
                    println!("{}", update::describe_status(&status));
                }
            }
            UpdateCommands::Releases { json } => {
                let versions = update::local_release_versions();
                if json {
                    println!("{}", serde_json::to_string_pretty(&versions)?);
                } else if versions.is_empty() {
                    println!("No native releases are staged locally.");
                } else {
                    for version in versions {
                        println!("{version}");
                    }
                }
            }
            UpdateCommands::Rollback { version } => {
                update::rollback_to_local(&version)?;
                println!("Reinstalled {version}. Restart the Longhouse engine service to run it.");
            }
        },
        Commands::Device { command } => match command {
            DeviceCommands::Plan { json } => {
                device::cmd_device_plan(json)?;
            }
            DeviceCommands::Status { json } => {
                device::cmd_device_status(json)?;
            }
            DeviceCommands::ShippingInspect {
                source_epoch,
                all,
                json,
            } => {
                device::cmd_shipping_inspect(source_epoch.as_deref(), all, json)?;
            }
            DeviceCommands::DurabilityAudit {
                receipts,
                sample_bytes,
                limit,
                json,
            } => {
                device::cmd_durability_audit(receipts.as_deref(), sample_bytes, limit, json)?;
            }
            DeviceCommands::ShippingResume { session_id } => {
                device::cmd_shipping_resume(&session_id)?;
            }
            DeviceCommands::ShippingDiscard {
                source_epoch,
                confirm,
            } => {
                device::cmd_shipping_discard(&source_epoch, confirm)?;
            }
            DeviceCommands::LocalHistory => local_history::run()?,
            DeviceCommands::Projects => discovery::cmd_projects()?,
            DeviceCommands::ImportScope { json } => {
                discovery::cmd_import_scope(json)?;
            }
            DeviceCommands::LocalHealth { json, state_root } => {
                device::cmd_device_local_health(json, state_root.as_deref())?;
            }
            DeviceCommands::RepairPlan { json, state_root } => {
                device::cmd_device_repair_plan(json, state_root.as_deref())?;
            }
            DeviceCommands::Repair {
                json,
                dry_run,
                repair_service,
                state_root,
            } => {
                device::cmd_device_repair(json, dry_run, repair_service, state_root.as_deref())?;
            }
        },
        Commands::OpencodeBridge { command } => match command {
            OpencodeBridgeCommands::Start {
                session_id,
                run_id,
                cwd,
                display_name,
                opencode_bin,
                claude_dir,
                launch_mode,
                resume_provider_session_id,
                model,
            } => {
                let result = opencode_bridge::start(opencode_bridge::StartConfig {
                    session_id,
                    run_id,
                    cwd,
                    display_name,
                    opencode_bin,
                    claude_dir,
                    launch_mode,
                    resume_provider_session_id,
                    coordination_token: std::env::var("LONGHOUSE_COORDINATION_TOKEN")
                        .unwrap_or_default(),
                    model,
                })?;
                println!("{}", serde_json::to_string(&result)?);
            }
            OpencodeBridgeCommands::Stop {
                session_id,
                claude_dir,
                terminal_reason,
            } => {
                let rt = tokio::runtime::Runtime::new()?;
                let result = rt.block_on(opencode_bridge::stop(
                    &session_id,
                    claude_dir,
                    terminal_reason.as_deref(),
                ))?;
                println!(
                    "{}",
                    serde_json::to_string(&json!({"pid": result.pid, "stopped": result.stopped}))?
                );
            }
            OpencodeBridgeCommands::Attach {
                session_id,
                opencode_bin,
                claude_dir,
                model,
            } => {
                let exit = opencode_bridge::attach(&session_id, opencode_bin, claude_dir, model)?;
                if exit != 0 {
                    std::process::exit(exit);
                }
            }
        },
        Commands::ClaudeChannel { command } => match command {
            ClaudeChannelCommands::Serve {
                session_id,
                run_id,
                provider_session_id,
                state_root,
                port,
                claude_pid,
                cwd,
            } => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(claude_channel_server::run(
                    claude_channel_server::ClaudeChannelServeConfig {
                        session_id,
                        run_id,
                        provider_session_id,
                        state_root,
                        port,
                        auth_token: env_string("LONGHOUSE_CHANNEL_AUTH_TOKEN"),
                        claude_pid: claude_pid.or_else(|| env_i32("LONGHOUSE_CHANNEL_PARENT_PID")),
                        cwd: cwd.or_else(|| env_string("LONGHOUSE_CHANNEL_CWD")),
                    },
                ))?;
            }
            ClaudeChannelCommands::Send {
                session_id,
                text,
                meta,
                state_root,
                wait_secs,
            } => {
                let rt = tokio::runtime::Runtime::new()?;
                let summary = rt.block_on(claude_channel_control::send_text(
                    claude_channel_control::ClaudeChannelSendConfig {
                        session_id,
                        text,
                        meta: parse_meta_entries(meta)?,
                        state_root,
                        wait_timeout: Some(duration_from_secs(wait_secs)?),
                        input_id: None,
                    },
                ))?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "provider_session_id": summary.provider_session_id,
                        "owner_input_path": summary.owner_input.as_ref().map(|input| input.path),
                        "owner_input_reason": summary.owner_input.as_ref().and_then(|input| input.reason.clone()),
                    }))?
                );
            }
            ClaudeChannelCommands::Interrupt {
                session_id,
                state_root,
                wait_secs,
            } => {
                let rt = tokio::runtime::Runtime::new()?;
                let summary = rt.block_on(claude_channel_control::interrupt(
                    claude_channel_control::ClaudeChannelInterruptConfig {
                        session_id,
                        state_root,
                        wait_timeout: Some(duration_from_secs(wait_secs)?),
                    },
                ))?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "pid": summary.pid,
                        "abort_path": summary.path,
                    }))?
                );
            }
            ClaudeChannelCommands::Inspect {
                session_id,
                state_root,
                wait_secs,
            } => {
                let rt = tokio::runtime::Runtime::new()?;
                let state = rt.block_on(claude_channel_control::inspect_state(
                    claude_channel_control::ClaudeChannelInspectConfig {
                        session_id,
                        state_root,
                        wait_timeout: Some(duration_from_secs(wait_secs)?),
                    },
                ))?;
                println!("{}", serde_json::to_string_pretty(&state)?);
            }
        },
        Commands::ClaudeOwnerInput { command } => run_claude_owner_input(command)?,
        Commands::ClaudeLiveRelay {
            socket,
            session,
            run,
            provider_session,
        } => {
            #[cfg(unix)]
            claude_helm_live::run(&socket, &session, &run, &provider_session)?;
            #[cfg(not(unix))]
            {
                let _ = (socket, session, run, provider_session);
                anyhow::bail!("claude-live-relay needs Unix sockets");
            }
        }
        Commands::ClaudePermissionGate => {
            claude_permission_gate::run()?;
        }
        Commands::OpencodeCoordination => {
            let owner = conversation_lock::ExecutionOwner::for_process(
                &config::get_longhouse_home()?,
                "opencode",
            )
            .context("no matching OpenCode process")?;
            std::env::set_var(
                claude_channel_server::MCP_ROLE_ENV,
                claude_channel_server::MCP_ROLE_COORDINATION,
            );
            std::env::remove_var("LONGHOUSE_COORDINATION_TOKEN_FILE");
            std::env::remove_var("LONGHOUSE_COORDINATION_TOKEN");
            if let Some(token) = owner.channel["coordination_token"].as_str() {
                std::env::set_var("LONGHOUSE_COORDINATION_TOKEN", token);
            }
            tokio::runtime::Runtime::new()?.block_on(claude_channel_server::run(
                claude_channel_server::ClaudeChannelServeConfig {
                    session_id: Some(owner.session_id),
                    run_id: None,
                    provider_session_id: None,
                    state_root: None,
                    port: 0,
                    auth_token: None,
                    claude_pid: None,
                    cwd: None,
                },
            ))?;
        }
        Commands::ManagedChannel { provider, native } => {
            use conversation_lock::ExecutionOwner;
            let home = config::get_longhouse_home()?;
            if provider == "claude" {
                // A mod may only learn its live socket. The permission token
                // stays inside the engine. This lookup can never rotate an id.
                let id = native.as_deref().context("missing Claude conversation")?;
                let owner = ExecutionOwner::for_callback(&home, "claude", id)
                    .context("no matching Claude process")?;
                println!(
                    "{}",
                    serde_json::json!({"liveSocket": owner.channel["liveSocket"]})
                );
                return Ok(());
            }
            let (native, session_start) = if provider == "antigravity" {
                let input: serde_json::Value = serde_json::from_reader(std::io::stdin().lock())?;
                let id = input["conversationId"]
                    .as_str()
                    .context("missing Antigravity conversation")?;
                (
                    Some(id.to_owned()),
                    input["hookEventName"] == "SessionStart",
                )
            } else {
                (native, false)
            };
            let owner = match native {
                Some(id) => {
                    ExecutionOwner::bind_callback(&home, &provider, &id, provider != "antigravity")
                }
                None => ExecutionOwner::for_process(&home, &provider),
            }
            .context("no matching provider process")?;
            let mut channel = owner.channel;
            if session_start {
                channel["sessionNote"] = serde_json::json!(session_note::text());
            }
            println!("{}", channel);
        }
        Commands::ClaudeLifecycleHook => {
            claude_lifecycle_hook::run()?;
        }
        Commands::CursorHelm { command } => {
            let rt = tokio::runtime::Runtime::new()?;
            match command {
                CursorHelmCommands::ConfigureHooks { cursor_dir } => {
                    let path = cursor_hooks::configure(cursor_dir)?;
                    println!("Configured native Cursor hooks in {}", path.display());
                }
                CursorHelmCommands::Launch {
                    cwd,
                    project,
                    name,
                    url,
                    token,
                    resume_session,
                    cursor_bin,
                    config_dir,
                    permission_mode,
                    verbose,
                    open,
                    cursor_args,
                } => {
                    let exit_code =
                        cursor_helm_launcher::launch(cursor_helm_launcher::LaunchConfig {
                            cwd,
                            project,
                            name,
                            url,
                            token,
                            resume_session,
                            cursor_bin,
                            config_dir,
                            permission_mode,
                            verbose,
                            open,
                            cursor_args,
                        })?;
                    if exit_code != 0 {
                        std::process::exit(exit_code);
                    }
                }
                CursorHelmCommands::Stop {
                    session_id,
                    state_root,
                } => {
                    let summary = rt
                        .block_on(cursor_helm_control::terminate(
                            &session_id,
                            state_root.as_deref(),
                        ))
                        .map_err(|err| anyhow::anyhow!("{err}"))?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": true,
                            "exit_code": summary.exit_code,
                            "stdout": summary.stdout,
                            "stderr": summary.stderr,
                        }))?
                    );
                }
                CursorHelmCommands::Send {
                    session_id,
                    text,
                    state_root,
                } => {
                    let summary = rt
                        .block_on(cursor_helm_control::send_text(
                            &session_id,
                            &text,
                            state_root.as_deref(),
                        ))
                        .map_err(|err| anyhow::anyhow!("{err}"))?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": true,
                            "exit_code": summary.exit_code,
                            "stdout": summary.stdout,
                            "stderr": summary.stderr,
                        }))?
                    );
                }
                CursorHelmCommands::Interrupt {
                    session_id,
                    state_root,
                } => {
                    let summary = rt
                        .block_on(cursor_helm_control::interrupt(
                            &session_id,
                            state_root.as_deref(),
                        ))
                        .map_err(|err| anyhow::anyhow!("{err}"))?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": true,
                            "exit_code": summary.exit_code,
                            "stdout": summary.stdout,
                            "stderr": summary.stderr,
                        }))?
                    );
                }
                CursorHelmCommands::CoordinationMcp => {
                    cursor_helm_launcher::serve_coordination_mcp()?;
                }
            }
        }
        Commands::PiHelm { command } => {
            let rt = tokio::runtime::Runtime::new()?;
            match command {
                PiHelmCommands::Launch {
                    cwd,
                    prompt,
                    provider,
                    model,
                    session_dir,
                    resume_session,
                    pi_bin,
                    url,
                } => {
                    let exit = pi_helm_launcher::launch(pi_helm_launcher::LaunchConfig {
                        cwd,
                        prompt,
                        provider,
                        model,
                        session_dir,
                        resume_session,
                        pi_bin,
                        url,
                        token: None,
                    })?;
                    if exit != 0 {
                        std::process::exit(exit);
                    }
                }
                PiHelmCommands::Send {
                    session_id,
                    text,
                    state_root,
                } => {
                    let summary = rt
                        .block_on(pi_helm_control::dispatch(
                            &session_id,
                            pi_helm_control::CommandKind::Send,
                            Some(&text),
                            state_root.as_deref(),
                            None,
                        ))
                        .map_err(|error| anyhow::anyhow!(error))?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "provider_session_id": summary.provider_session_id,
                            "status": summary.status,
                        }))?
                    );
                }
                PiHelmCommands::Steer {
                    session_id,
                    text,
                    state_root,
                } => {
                    let summary = rt
                        .block_on(pi_helm_control::dispatch(
                            &session_id,
                            pi_helm_control::CommandKind::Steer,
                            Some(&text),
                            state_root.as_deref(),
                            None,
                        ))
                        .map_err(|error| anyhow::anyhow!(error))?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "provider_session_id": summary.provider_session_id,
                            "status": summary.status,
                        }))?
                    );
                }
                PiHelmCommands::Abort {
                    session_id,
                    state_root,
                } => {
                    rt.block_on(pi_helm_control::dispatch(
                        &session_id,
                        pi_helm_control::CommandKind::Abort,
                        None,
                        state_root.as_deref(),
                        None,
                    ))
                    .map_err(|error| anyhow::anyhow!(error))?;
                    println!("{{\"ok\":true}}");
                }
                PiHelmCommands::Terminate {
                    session_id,
                    state_root,
                } => {
                    rt.block_on(pi_helm_control::dispatch(
                        &session_id,
                        pi_helm_control::CommandKind::Terminate,
                        None,
                        state_root.as_deref(),
                        None,
                    ))
                    .map_err(|error| anyhow::anyhow!(error))?;
                    println!("{{\"ok\":true}}");
                }
            }
        }
        Commands::OmpHelm { command } => {
            let rt = tokio::runtime::Runtime::new()?;
            match command {
                OmpHelmCommands::Launch {
                    cwd,
                    prompt,
                    model,
                    profile,
                    session_dir,
                    resume_session,
                    omp_bin,
                    url,
                    token,
                } => {
                    let exit = omp_helm_launcher::launch(omp_helm_launcher::LaunchConfig {
                        cwd,
                        prompt,
                        model,
                        profile,
                        session_dir,
                        resume_session,
                        omp_bin,
                        url,
                        token,
                    })?;
                    if exit != 0 {
                        std::process::exit(exit);
                    }
                }
                OmpHelmCommands::Send {
                    session_id,
                    text,
                    state_root,
                } => {
                    let summary = rt
                        .block_on(omp_helm_control::dispatch(
                            &session_id,
                            omp_helm_control::CommandKind::Send,
                            Some(&text),
                            state_root.as_deref(),
                            None,
                            None,
                        ))
                        .map_err(|error| anyhow::anyhow!(error))?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &json!({"ok": true, "native_session_id": summary.native_session_id, "status": summary.status})
                        )?
                    );
                }
                OmpHelmCommands::Steer {
                    session_id,
                    text,
                    state_root,
                } => {
                    let summary = rt
                        .block_on(omp_helm_control::dispatch(
                            &session_id,
                            omp_helm_control::CommandKind::Steer,
                            Some(&text),
                            state_root.as_deref(),
                            None,
                            None,
                        ))
                        .map_err(|error| anyhow::anyhow!(error))?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &json!({"ok": true, "native_session_id": summary.native_session_id, "status": summary.status})
                        )?
                    );
                }
                OmpHelmCommands::Abort {
                    session_id,
                    state_root,
                } => {
                    let summary = rt
                        .block_on(omp_helm_control::dispatch(
                            &session_id,
                            omp_helm_control::CommandKind::Abort,
                            None,
                            state_root.as_deref(),
                            None,
                            None,
                        ))
                        .map_err(|error| anyhow::anyhow!(error))?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "native_session_id": summary.native_session_id,
                            "status": summary.status,
                        }))?
                    );
                }
                OmpHelmCommands::Terminate {
                    session_id,
                    state_root,
                } => {
                    let summary = rt
                        .block_on(omp_helm_control::dispatch(
                            &session_id,
                            omp_helm_control::CommandKind::Terminate,
                            None,
                            state_root.as_deref(),
                            None,
                            None,
                        ))
                        .map_err(|error| anyhow::anyhow!(error))?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "native_session_id": summary.native_session_id,
                            "status": summary.status,
                        }))?
                    );
                }
            }
        }
        Commands::CursorLifecycleHook { event } => cursor_hooks::lifecycle(&event),
        Commands::CursorPermissionHook { event } => cursor_hooks::permission(&event)?,
        Commands::CodexBridge { command } => {
            let rt = tokio::runtime::Runtime::new()?;
            match command {
                CodexBridgeCommands::Start {
                    session_id,
                    run_id,
                    cwd,
                    url,
                    codex_bin,
                    approval_policy,
                    sandbox,
                    model,
                    model_reasoning_effort,
                    machine_name,
                    auto_approve,
                    hold_user_input_requests,
                    hold_permission_requests,
                    state_root,
                    longhouse_home,
                    isolation_root,
                    log_file,
                    start_timeout_secs,
                    create_initial_thread,
                    resume_thread_id,
                    resume_thread_path,
                    launch_mode,
                    owner_pid,
                    json,
                } => {
                    let token = require_codex_bridge_token_env()?;
                    let (state_root, longhouse_home) = resolve_codex_bridge_start_roots(
                        state_root,
                        longhouse_home,
                        isolation_root,
                    )?;
                    let launch_mode = parse_codex_bridge_launch_mode(&launch_mode)?;
                    let summary = rt.block_on(cmd_codex_bridge_start(BridgeStartConfig {
                        session_id,
                        run_id,
                        cwd,
                        api_url: url,
                        api_token: token,
                        codex_bin,
                        approval_policy,
                        sandbox,
                        model,
                        model_reasoning_effort,
                        machine_name,
                        auto_approve,
                        hold_user_input_requests,
                        hold_permission_requests,
                        state_root,
                        longhouse_home,
                        owner_pid,
                        log_file,
                        start_timeout_secs,
                        create_initial_thread,
                        resume_thread_id,
                        resume_thread_path,
                        launch_mode,
                    }))?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&summary)?);
                    } else {
                        println!("session_id: {}", summary.session_id);
                        println!("pid: {}", summary.pid);
                        println!("state_file: {}", summary.state_file);
                        println!("log_file: {}", summary.log_file);
                        println!("ws_url: {}", summary.ws_url);
                        if let Some(ref tid) = summary.thread_id {
                            println!("thread_id: {tid}");
                        }
                        if let Some(path) = summary.thread_path.as_deref() {
                            println!("thread_path: {}", path);
                        }
                    }
                }
                CodexBridgeCommands::Run {
                    session_id,
                    run_id,
                    connection_id,
                    lease_generation,
                    cwd,
                    url,
                    codex_bin,
                    approval_policy,
                    sandbox,
                    model,
                    model_reasoning_effort,
                    machine_name,
                    auto_approve,
                    hold_user_input_requests,
                    hold_permission_requests,
                    longhouse_home,
                    state_file,
                    log_file,
                    create_initial_thread,
                    resume_thread_id,
                    resume_thread_path,
                    launch_mode,
                    owner_pid,
                } => {
                    let token = require_codex_bridge_token_env()?;
                    let launch_mode = parse_codex_bridge_launch_mode(&launch_mode)?;
                    rt.block_on(cmd_codex_bridge_run(BridgeRunConfig {
                        owner_pid,
                        session_id,
                        run_id,
                        connection_id,
                        lease_generation,
                        cwd,
                        api_url: url,
                        api_token: token,
                        codex_bin,
                        approval_policy,
                        sandbox,
                        model,
                        model_reasoning_effort,
                        machine_name,
                        auto_approve,
                        hold_user_input_requests,
                        hold_permission_requests,
                        longhouse_home,
                        state_file,
                        log_file,
                        create_initial_thread,
                        resume_thread_id,
                        resume_thread_path,
                        launch_mode,
                    }))?;
                }
                CodexBridgeCommands::Attach {
                    session_id,
                    state_root,
                    codex_bin,
                } => {
                    let exit_code = cmd_codex_bridge_attach(BridgeAttachConfig {
                        session_id,
                        state_root,
                        codex_bin,
                    })?;
                    if exit_code != 0 {
                        std::process::exit(exit_code);
                    }
                }
                CodexBridgeCommands::Send {
                    session_id,
                    text,
                    state_root,
                    allow_direct_ws_fallback,
                    attachments_json,
                    json,
                } => {
                    let attachments = parse_attachments_cli_arg(attachments_json.as_deref())?;
                    let summary = rt.block_on(cmd_codex_bridge_send(BridgeSendConfig {
                        session_id,
                        text,
                        state_root,
                        allow_direct_ws_fallback,
                        attachments,
                    }))?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&summary)?);
                    } else {
                        println!("session_id: {}", summary.session_id);
                        println!("thread_id: {}", summary.thread_id);
                        println!("turn_id: {}", summary.turn_id);
                        println!("turn_status: {}", summary.turn_status);
                    }
                }
                CodexBridgeCommands::Interrupt {
                    session_id,
                    state_root,
                } => {
                    rt.block_on(cmd_codex_bridge_interrupt(BridgeInterruptConfig {
                        session_id,
                        state_root,
                    }))?;
                }
                CodexBridgeCommands::Steer {
                    session_id,
                    text,
                    state_root,
                    attachments_json,
                } => {
                    let attachments = parse_attachments_cli_arg(attachments_json.as_deref())?;
                    let res = rt.block_on(cmd_codex_bridge_steer(BridgeSteerConfig {
                        session_id,
                        text,
                        state_root,
                        attachments,
                    }));
                    match res {
                        Ok(()) => {}
                        Err(BridgeSteerError::NoActiveTurn) => {
                            // Structured product-level signal: the turn
                            // the caller expected has already ended. Use
                            // exit code 2 so the backend can distinguish
                            // this from a generic failure without parsing
                            // stderr.
                            eprintln!("error_code: turn_ended");
                            std::process::exit(2);
                        }
                        Err(BridgeSteerError::TurnEnded(msg)) => {
                            eprintln!("error_code: turn_ended");
                            eprintln!("error_detail: {msg}");
                            std::process::exit(2);
                        }
                        Err(err) => return Err(anyhow::anyhow!(err)),
                    }
                }
                CodexBridgeCommands::PauseResponse {
                    session_id,
                    request_key,
                    decision,
                    answers_json,
                    content_json,
                    message,
                    state_root,
                    json,
                } => {
                    let answers =
                        parse_json_value_cli_arg("--answers-json", answers_json.as_deref())?;
                    let content =
                        parse_json_value_cli_arg("--content-json", content_json.as_deref())?;
                    let response =
                        rt.block_on(cmd_codex_bridge_pause_response(BridgePauseResponseConfig {
                            session_id,
                            state_root,
                            request_key,
                            decision,
                            answers,
                            content,
                            message,
                        }))?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&response)?);
                    } else {
                        println!(
                            "status: {}",
                            response
                                .get("status")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("resolved")
                        );
                    }
                }
                CodexBridgeCommands::Stop {
                    session_id,
                    state_root,
                    reason,
                    force,
                } => {
                    rt.block_on(cmd_codex_bridge_stop(BridgeStopConfig {
                        session_id,
                        state_root,
                        terminal_reason: reason,
                        force,
                    }))?;
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_filter_keeps_env_filter_semantics() {
        use tracing::Level;

        let unset = log_filter(None);
        assert!(unset.would_enable("longhouse_engine::daemon", &Level::INFO));
        assert!(!unset.would_enable("longhouse_engine::daemon", &Level::DEBUG));
        assert!(unset.would_enable("hyper", &Level::ERROR));
        assert!(!unset.would_enable("hyper", &Level::WARN));

        let invalid = log_filter(Some("longhouse_engine=loud"));
        assert!(invalid.would_enable("hyper", &Level::ERROR));
        assert!(!invalid.would_enable("hyper", &Level::WARN));

        let mixed = log_filter(Some("warn, longhouse_engine::daemon=trace,bogus=nope"));
        assert!(mixed.would_enable("hyper", &Level::WARN));
        assert!(!mixed.would_enable("hyper", &Level::INFO));
        assert!(mixed.would_enable("longhouse_engine::daemon", &Level::TRACE));
        assert!(mixed.would_enable("longhouse_engine::watcher", &Level::INFO));
        assert!(!mixed.would_enable("longhouse_engine::watcher", &Level::DEBUG));

        // Only the target named in RUST_LOG: everything else stays off, as
        // with EnvFilter.
        let targeted = log_filter(Some("reqwest=debug"));
        assert!(targeted.would_enable("reqwest::connect", &Level::DEBUG));
        assert!(!targeted.would_enable("hyper", &Level::ERROR));
    }

    #[test]
    fn terminal_owning_commands_log_to_file_not_stderr() {
        let owns = |args: &[&str]| {
            let argv = std::iter::once("longhouse-engine").chain(args.iter().copied());
            owns_terminal(&Cli::try_parse_from(argv).unwrap().command)
        };
        assert!(owns(&["omp-helm", "launch"]));
        assert!(owns(&["pi-helm", "launch"]));
        assert!(owns(&["cursor-helm", "launch"]));
        assert!(owns(&["codex-bridge", "attach", "--session-id", "s"]));
        assert!(owns(&["opencode-bridge", "attach", "--session-id", "s"]));
        assert!(!owns(&["disk-guard", "status"]));
        assert!(!owns(&["build-identity"]));
    }

    #[test]
    fn codex_bridge_isolation_root_sets_both_roots() {
        let root = PathBuf::from("/tmp/lh-codex-bridge-test");
        let (state_root, longhouse_home) =
            resolve_codex_bridge_start_roots(None, None, Some(root.clone())).unwrap();

        let expected_longhouse_home = root.join("longhouse");
        assert_eq!(
            state_root,
            Some(
                expected_longhouse_home
                    .join("managed-local")
                    .join("codex-bridge")
            )
        );
        assert_eq!(longhouse_home, Some(expected_longhouse_home));
    }

    #[test]
    fn codex_bridge_state_root_requires_longhouse_home() {
        let err = resolve_codex_bridge_start_roots(Some(PathBuf::from("/tmp/state")), None, None)
            .unwrap_err()
            .to_string();

        assert!(err.contains("--state-root only isolates bridge files"));
    }

    #[test]
    fn codex_bridge_explicit_roots_pass_through() {
        let state = PathBuf::from("/tmp/state");
        let home = PathBuf::from("/tmp/home");
        let (state_root, longhouse_home) =
            resolve_codex_bridge_start_roots(Some(state.clone()), Some(home.clone()), None)
                .unwrap();

        assert_eq!(state_root, Some(state));
        assert_eq!(longhouse_home, Some(home));
    }

    #[test]
    fn codex_bridge_start_create_initial_thread_keeps_tui_launch_mode() {
        let cli = Cli::try_parse_from([
            "longhouse-engine",
            "codex-bridge",
            "start",
            "--session-id",
            "00000000-0000-0000-0000-000000000001",
            "--run-id",
            "11111111-1111-4111-8111-111111111111",
            "--cwd",
            "/tmp",
            "--url",
            "https://longhouse.test",
            "--create-initial-thread",
        ])
        .unwrap();

        match cli.command {
            Commands::CodexBridge {
                command:
                    CodexBridgeCommands::Start {
                        run_id,
                        create_initial_thread,
                        launch_mode,
                        ..
                    },
            } => {
                assert_eq!(
                    run_id.as_deref(),
                    Some("11111111-1111-4111-8111-111111111111")
                );
                assert!(create_initial_thread);
                assert_eq!(
                    parse_codex_bridge_launch_mode(&launch_mode).unwrap(),
                    BridgeLaunchMode::Tui
                );
            }
            _ => panic!("expected codex-bridge start command"),
        }
    }

    #[test]
    fn device_plan_cli_parses() {
        let cli = Cli::try_parse_from(["longhouse-engine", "device", "plan", "--json"]).unwrap();

        match cli.command {
            Commands::Device {
                command: DeviceCommands::Plan { json },
            } => assert!(json),
            _ => panic!("expected device plan command"),
        }
    }

    #[test]
    fn device_status_cli_parses() {
        let cli = Cli::try_parse_from(["longhouse-engine", "device", "status", "--json"]).unwrap();

        match cli.command {
            Commands::Device {
                command: DeviceCommands::Status { json },
            } => assert!(json),
            _ => panic!("expected device status command"),
        }
    }

    #[test]
    fn device_local_health_cli_parses() {
        let cli = Cli::try_parse_from([
            "longhouse-engine",
            "device",
            "local-health",
            "--json",
            "--state-root",
            "/tmp/longhouse-state",
        ])
        .unwrap();

        match cli.command {
            Commands::Device {
                command: DeviceCommands::LocalHealth { json, state_root },
            } => {
                assert!(json);
                assert_eq!(state_root.unwrap(), PathBuf::from("/tmp/longhouse-state"));
            }
            _ => panic!("expected device local-health command"),
        }
    }

    #[test]
    fn device_repair_plan_cli_parses() {
        let cli = Cli::try_parse_from([
            "longhouse-engine",
            "device",
            "repair-plan",
            "--json",
            "--state-root",
            "/tmp/longhouse-state",
        ])
        .unwrap();

        match cli.command {
            Commands::Device {
                command: DeviceCommands::RepairPlan { json, state_root },
            } => {
                assert!(json);
                assert_eq!(state_root.unwrap(), PathBuf::from("/tmp/longhouse-state"));
            }
            _ => panic!("expected device repair-plan command"),
        }
    }

    #[test]
    fn device_repair_cli_parses() {
        let cli = Cli::try_parse_from([
            "longhouse-engine",
            "device",
            "repair",
            "--json",
            "--dry-run",
            "--state-root",
            "/tmp/longhouse-state",
        ])
        .unwrap();

        match cli.command {
            Commands::Device {
                command:
                    DeviceCommands::Repair {
                        json,
                        dry_run,
                        repair_service,
                        state_root,
                    },
            } => {
                assert!(json);
                assert!(dry_run);
                assert!(!repair_service);
                assert_eq!(state_root.unwrap(), PathBuf::from("/tmp/longhouse-state"));
            }
            _ => panic!("expected device repair command"),
        }
    }

    #[test]
    fn device_repair_service_cli_parses() {
        let cli = Cli::try_parse_from([
            "longhouse-engine",
            "device",
            "repair",
            "--json",
            "--dry-run",
            "--repair-service",
            "--state-root",
            "/tmp/longhouse-state",
        ])
        .unwrap();

        match cli.command {
            Commands::Device {
                command:
                    DeviceCommands::Repair {
                        json,
                        dry_run,
                        repair_service,
                        state_root,
                    },
            } => {
                assert!(json);
                assert!(dry_run);
                assert!(repair_service);
                assert_eq!(state_root.unwrap(), PathBuf::from("/tmp/longhouse-state"));
            }
            _ => panic!("expected device repair command"),
        }
    }

    #[test]
    fn codex_bridge_start_detached_ui_launch_mode_is_explicit() {
        let cli = Cli::try_parse_from([
            "longhouse-engine",
            "codex-bridge",
            "start",
            "--session-id",
            "00000000-0000-0000-0000-000000000001",
            "--cwd",
            "/tmp",
            "--url",
            "https://longhouse.test",
            "--create-initial-thread",
            "--launch-mode",
            "detached-ui",
        ])
        .unwrap();

        match cli.command {
            Commands::CodexBridge {
                command:
                    CodexBridgeCommands::Start {
                        create_initial_thread,
                        launch_mode,
                        ..
                    },
            } => {
                assert!(create_initial_thread);
                assert_eq!(
                    parse_codex_bridge_launch_mode(&launch_mode).unwrap(),
                    BridgeLaunchMode::DetachedUi
                );
            }
            _ => panic!("expected codex-bridge start command"),
        }
    }

    #[test]
    fn codex_bridge_start_accepts_resume_thread_target() {
        let cli = Cli::try_parse_from([
            "longhouse-engine",
            "codex-bridge",
            "start",
            "--session-id",
            "00000000-0000-0000-0000-000000000001",
            "--cwd",
            "/tmp",
            "--url",
            "https://longhouse.test",
            "--resume-thread-id",
            "thread-abc",
            "--resume-thread-path",
            "/tmp/thread-abc.jsonl",
        ])
        .unwrap();

        match cli.command {
            Commands::CodexBridge {
                command:
                    CodexBridgeCommands::Start {
                        resume_thread_id,
                        resume_thread_path,
                        create_initial_thread,
                        ..
                    },
            } => {
                assert!(!create_initial_thread);
                assert_eq!(resume_thread_id.as_deref(), Some("thread-abc"));
                assert_eq!(resume_thread_path.as_deref(), Some("/tmp/thread-abc.jsonl"));
            }
            _ => panic!("expected codex-bridge start command"),
        }
    }

    #[test]
    fn codex_bridge_send_direct_ws_fallback_defaults_off() {
        let cli = Cli::try_parse_from([
            "longhouse-engine",
            "codex-bridge",
            "send",
            "--session-id",
            "sess-test",
            "--text",
            "hello",
        ])
        .unwrap();

        match cli.command {
            Commands::CodexBridge {
                command:
                    CodexBridgeCommands::Send {
                        allow_direct_ws_fallback,
                        ..
                    },
            } => assert!(!allow_direct_ws_fallback),
            _ => panic!("expected codex-bridge send command"),
        }
    }

    #[test]
    fn codex_bridge_send_accepts_explicit_direct_ws_fallback() {
        let cli = Cli::try_parse_from([
            "longhouse-engine",
            "codex-bridge",
            "send",
            "--session-id",
            "sess-test",
            "--text",
            "hello",
            "--allow-direct-ws-fallback",
        ])
        .unwrap();

        match cli.command {
            Commands::CodexBridge {
                command:
                    CodexBridgeCommands::Send {
                        allow_direct_ws_fallback,
                        ..
                    },
            } => assert!(allow_direct_ws_fallback),
            _ => panic!("expected codex-bridge send command"),
        }
    }

    #[test]
    fn codex_bridge_send_parses_attachments_json() {
        let attach_id = uuid::Uuid::new_v4().to_string();
        let session_id = uuid::Uuid::new_v4().to_string();
        let blob_url = format!(
            "/api/agents/sessions/{}/inputs/1/attachments/{}/blob",
            session_id, attach_id
        );
        let attachments = serde_json::json!([
            {
                "id": attach_id,
                "mime_type": "image/png",
                "sha256": "a".repeat(64),
                "blob_url": blob_url,
            }
        ])
        .to_string();
        let cli = Cli::try_parse_from([
            "longhouse-engine",
            "codex-bridge",
            "send",
            "--session-id",
            "sess-test",
            "--text",
            "look at this",
            "--attachments-json",
            &attachments,
        ])
        .unwrap();
        match cli.command {
            Commands::CodexBridge {
                command:
                    CodexBridgeCommands::Send {
                        attachments_json, ..
                    },
            } => {
                let parsed = parse_attachments_cli_arg(attachments_json.as_deref()).unwrap();
                assert_eq!(parsed.len(), 1);
                assert_eq!(parsed[0].id, attach_id);
                assert_eq!(parsed[0].blob_url, blob_url);
            }
            _ => panic!("expected codex-bridge send command"),
        }
    }

    #[test]
    fn parse_attachments_cli_arg_handles_missing_and_empty() {
        assert!(parse_attachments_cli_arg(None).unwrap().is_empty());
        assert!(parse_attachments_cli_arg(Some("")).unwrap().is_empty());
        assert!(parse_attachments_cli_arg(Some("   ")).unwrap().is_empty());
        assert!(parse_attachments_cli_arg(Some("[]")).unwrap().is_empty());
    }

    #[test]
    fn parse_attachments_cli_arg_rejects_invalid_json() {
        assert!(parse_attachments_cli_arg(Some("not json")).is_err());
    }

    #[test]
    fn codex_bridge_steer_accepts_attachments_json() {
        let attach_id = uuid::Uuid::new_v4().to_string();
        let session_id = uuid::Uuid::new_v4().to_string();
        let blob_url = format!(
            "/api/agents/sessions/{}/inputs/2/attachments/{}/blob",
            session_id, attach_id
        );
        let attachments = serde_json::json!([
            {
                "id": attach_id,
                "mime_type": "image/jpeg",
                "sha256": "b".repeat(64),
                "blob_url": blob_url,
            }
        ])
        .to_string();
        let cli = Cli::try_parse_from([
            "longhouse-engine",
            "codex-bridge",
            "steer",
            "--session-id",
            "sess-test",
            "--text",
            "fine-tune",
            "--attachments-json",
            &attachments,
        ])
        .unwrap();
        match cli.command {
            Commands::CodexBridge {
                command:
                    CodexBridgeCommands::Steer {
                        attachments_json, ..
                    },
            } => {
                let parsed = parse_attachments_cli_arg(attachments_json.as_deref()).unwrap();
                assert_eq!(parsed.len(), 1);
                assert_eq!(parsed[0].id, attach_id);
            }
            _ => panic!("expected codex-bridge steer command"),
        }
    }

    #[test]
    fn codex_bridge_stop_accepts_terminal_reason() {
        let cli = Cli::try_parse_from([
            "longhouse-engine",
            "codex-bridge",
            "stop",
            "--session-id",
            "sess-test",
            "--reason",
            "terminal_disconnected",
        ])
        .unwrap();

        match cli.command {
            Commands::CodexBridge {
                command:
                    CodexBridgeCommands::Stop {
                        session_id,
                        reason,
                        force,
                        ..
                    },
            } => {
                assert_eq!(session_id, "sess-test");
                assert_eq!(reason.as_deref(), Some("terminal_disconnected"));
                assert!(!force);
            }
            _ => panic!("expected codex-bridge stop command"),
        }
    }
}
