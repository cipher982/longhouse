//! Canonical `longhouse-server` CLI (with 100% backwards-compatible `longhouse-runtime` default).
//!
//! Invoking without a subcommand defaults directly to `serve`, preserving existing
//! `longhouse-runtime --bind ... --database ...` invocations seamlessly.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use chrono::{Duration as ChronoDuration, Utc};
use clap::{Args, Parser, Subcommand};
use longhouse_catalog_core::render_projection::SEMANTIC_PROJECTION_VERSION;
use longhouse_catalog_core::{CATALOG_SCHEMA_GENERATION, CATALOG_SCHEMA_VERSION};
use longhouse_catalogd::backup::{create_sqlite_snapshot, verify_sqlite_snapshot};
use longhouse_catalogd::schema::{initialize_catalog_schema, read_observed_catalog_meta};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::auth::AuthConfig;
use crate::context::{
    CatalogConfig, HostContext, HostContextConfig, SearchConfig, TenantConfig, TenantContext,
};
use crate::embedder::{embedd_router, EmbedderConfig, HostEmbedder};
use crate::google_jwks::resolve_data_dir;
use crate::object_store::{
    compute_envelope_id, encode_raw_object_payload, encode_render_object_payload, sha256_hex,
    EnvelopeRecord, ImmutableObjectStore, RENDER_FORMAT_VERSION,
};
use crate::projectors::{self, step_render_reclaim_once, step_render_shadow_once};
use crate::routes_auth::{
    hash_pbkdf2_sha256, DEFAULT_PBKDF2_ITERATIONS, OSS_DEFAULT_EMAIL, PASSWORD_AUTH_DEFAULT_EMAIL,
};
use crate::routes_health::{load_build_info, BuildInfo};
use crate::{
    build_router, control_channel, control_dispatch, routes_session_chat, shutdown_signal, AppState,
};

const MIN_SQLITE_VERSION: (i32, i32, i32) = (3, 51, 0);
const DEFAULT_SERVE_PORT: u16 = 8080;

// ---------------------------------------------------------------------------
// Top-level CLI grammar (backwards-compatible default to `serve`)
// ---------------------------------------------------------------------------

#[derive(Debug, Parser)]
#[command(
    name = "longhouse-server",
    about = "Longhouse pure-Rust Runtime Host server"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    #[command(flatten)]
    pub serve: ServeArgs,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the Longhouse Runtime Host HTTP/WebSocket server (default when no subcommand is given)
    Serve(ServeArgs),
    /// Run the standalone local embedding daemon (HTTP or Unix domain socket)
    Embedd(EmbeddArgs),
    /// Print build version and identity metadata
    Version(VersionArgs),
    /// Inspect resolved paths, build info, and SQLite schema state
    Status(StatusArgs),
    /// Hash a password with PBKDF2-HMAC-SHA256 for LONGHOUSE_PASSWORD_HASH
    HashPassword(HashPasswordArgs),
    /// Inspect resolved host and tenant configuration (secrets redacted)
    Config(ConfigArgs),
    /// Initialize or migrate the SQLite catalog schema
    Migrate(MigrateArgs),
    /// SQLite database diagnostics, backup, verification, and maintenance
    Db(DbArgs),
    /// Initialize local Longhouse data directory, config, and catalog database
    Onboard(OnboardArgs),
    /// Inspect or reclaim immutable Storage-v2 archive objects
    Archive(ArchiveArgs),
    /// Inspect Storage-v2 schema and object counts
    StorageMigrate(StorageMigrateArgs),
}

#[derive(Debug, Clone, Args)]
pub struct ServeArgs {
    /// Private JSON manifest selecting hosted tenants by exact HTTP authority.
    #[arg(long, env = "LONGHOUSE_TENANT_MANIFEST")]
    pub tenant_manifest: Option<PathBuf>,
    /// Interface/IP to bind when --bind is not provided
    #[arg(long, env = "LONGHOUSE_SERVER_HOST", default_value = "127.0.0.1")]
    pub host: String,
    /// TCP port to bind when --bind is not provided (defaults to 8080)
    #[arg(long, env = "LONGHOUSE_RUNTIME_PORT")]
    pub port: Option<u16>,
    /// Explicit host:port socket address (overrides --host and --port)
    #[arg(long, env = "LONGHOUSE_SERVER_BIND")]
    pub bind: Option<String>,
    /// Open longhouse-catalogd directly in-process against this SQLite DB (0 UDS hops)
    #[arg(long, env = "LONGHOUSE_CATALOG_DATABASE")]
    pub database: Option<PathBuf>,
    /// External catalogd LHR2 Unix socket (strangler mode when --database is unset)
    #[arg(long, env = "LONGHOUSE_CATALOGD_SOCKET")]
    pub catalog_socket: Option<PathBuf>,
    /// External read-only catalogd reader Unix socket (strangler mode)
    #[arg(long, env = "LONGHOUSE_CATALOG_READER_SOCKET")]
    pub reader_socket: Option<PathBuf>,
    /// Open longhouse-searchd directly in-process against this SQLite DB (0 UDS hops)
    #[arg(long, env = "LONGHOUSE_SEARCH_DATABASE")]
    pub search_database: Option<PathBuf>,
    /// External searchd LHR2 Unix socket (when --search-database is unset)
    #[arg(long, env = "LONGHOUSE_SEARCHD_SOCKET")]
    pub search_socket: Option<PathBuf>,
    /// Root directory for v2 storage objects
    #[arg(long, env = "LONGHOUSE_OBJECTS_ROOT")]
    pub objects_root: Option<PathBuf>,
    /// Persistent tenant data directory (defaults to LONGHOUSE_DATA_DIR, /data, or ./data)
    #[arg(long, env = "LONGHOUSE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Explicit runtime boot identifier
    #[arg(long, env = "LONGHOUSE_RUNTIME_BOOT_ID")]
    pub runtime_boot_id: Option<String>,
    /// Default single-tenant owner ID
    #[arg(long, env = "LONGHOUSE_OWNER_ID", default_value_t = 1)]
    pub owner_id: i64,
    /// Disable browser/API authentication (loopback-only unless --allow-public-no-auth)
    #[arg(
        long,
        env = "AUTH_DISABLED",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub auth_disabled: bool,
    /// Explicit opt-in to serve with authentication disabled on a non-loopback bind
    #[arg(
        long,
        env = "LONGHOUSE_ALLOW_PUBLIC_NO_AUTH",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub allow_public_no_auth: bool,
    /// HMAC secret for HS256 browser session JWTs
    #[arg(long, env = "JWT_SECRET")]
    pub jwt_secret: Option<String>,
    /// Control plane of the hosted tenants in --tenant-manifest
    #[arg(long, env = "CONTROL_PLANE_URL")]
    pub control_plane_url: Option<String>,
    /// Start in demo mode backed by sample Storage-v2 sessions
    #[arg(long, default_value_t = false)]
    pub demo: bool,
    /// Rebuild a fresh demo database on startup before seeding sample sessions
    #[arg(long, default_value_t = false)]
    pub demo_fresh: bool,
}

#[derive(Debug, Clone, Args)]
pub struct EmbeddArgs {
    /// Interface/IP to listen on when --socket-path is unset
    #[arg(long, env = "LONGHOUSE_EMBEDD_HOST", default_value = "127.0.0.1")]
    pub host: String,
    /// TCP port to listen on when --socket-path is unset
    #[arg(long, env = "LONGHOUSE_EMBEDD_PORT", default_value_t = 8090)]
    pub port: u16,
    /// Serve on a Unix domain socket instead of TCP
    #[arg(long, alias = "socket", env = "LONGHOUSE_EMBEDD_SOCKET")]
    pub socket_path: Option<PathBuf>,
    /// Octal permissions applied to --socket-path (default 0660)
    #[arg(long, env = "LONGHOUSE_EMBEDD_SOCKET_MODE", default_value = "0660")]
    pub socket_mode: String,
    /// Allow binding embedd TCP listener to non-loopback interfaces (explicit opt-in)
    #[arg(
        long,
        env = "LONGHOUSE_EMBEDD_ALLOW_PUBLIC",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub allow_public: bool,
    /// Directory containing local ONNX embedding model artifacts
    #[arg(long, env = "LONGHOUSE_EMBED_MODEL_DIR")]
    pub model_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub struct VersionArgs {
    /// Emit machine-readable JSON matching scripts/ci/assert-installed-build-identity.py
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct StatusArgs {
    /// Emit machine-readable JSON
    #[arg(long, default_value_t = false)]
    pub json: bool,
    /// Catalog SQLite database override
    #[arg(long, env = "LONGHOUSE_CATALOG_DATABASE")]
    pub database: Option<PathBuf>,
    /// Persistent data directory override
    #[arg(long, env = "LONGHOUSE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Storage-v2 objects root override
    #[arg(long, env = "LONGHOUSE_OBJECTS_ROOT")]
    pub objects_root: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub struct HashPasswordArgs {
    /// Plaintext password to hash (otherwise prompt on a terminal or read piped stdin)
    #[arg(long)]
    pub password: Option<String>,
    /// PBKDF2-HMAC-SHA256 iteration count
    #[arg(long, default_value_t = DEFAULT_PBKDF2_ITERATIONS)]
    pub iterations: u32,
}

#[derive(Debug, Clone, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum ConfigCommand {
    /// Print resolved host and tenant configuration with all secrets redacted
    Show(ConfigShowArgs),
}

#[derive(Debug, Clone, Args)]
pub struct ConfigShowArgs {
    /// Emit machine-readable JSON
    #[arg(long, default_value_t = false)]
    pub json: bool,
    /// Catalog SQLite database override
    #[arg(long, env = "LONGHOUSE_CATALOG_DATABASE")]
    pub database: Option<PathBuf>,
    /// Persistent data directory override
    #[arg(long, env = "LONGHOUSE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Storage-v2 objects root override
    #[arg(long, env = "LONGHOUSE_OBJECTS_ROOT")]
    pub objects_root: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub struct MigrateArgs {
    /// Catalog SQLite database path override
    #[arg(long, env = "LONGHOUSE_CATALOG_DATABASE")]
    pub database: Option<PathBuf>,
    /// SQLite DATABASE_URL override (sqlite:///...)
    #[arg(long)]
    pub database_url: Option<String>,
    /// Persistent data directory override
    #[arg(long, env = "LONGHOUSE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Emit machine-readable JSON
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct DbArgs {
    #[command(subcommand)]
    pub command: DbCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum DbCommand {
    /// Verify bundled SQLite version (>= 3.51.0), FTS5 contentless_delete, and dbstat
    SqliteCheck,
    /// Run quick_check, integrity_check, schema inspection, file sizes, and key table counts
    Doctor(DbDoctorArgs),
    /// Create a verified online SQLite backup snapshot
    Backup(DbBackupArgs),
    /// Verify a standalone SQLite backup snapshot (integrity, schema fence, SHA-256)
    Verify(DbVerifyArgs),
    /// Run PRAGMA optimize and truncate the WAL file
    Optimize(DbOptimizeArgs),
    /// Reclaim retired render rows and orphan render object files
    ReclaimRetiredRender(DbReclaimRetiredRenderArgs),
    /// Run the server's render shadow until it has nothing left to check:
    /// compare stored envelopes with a host render and host-render the ones
    /// the timeline cannot serve
    HostRebuild(DbHostRebuildArgs),
}

#[derive(Debug, Clone, Args)]
pub struct DbDoctorArgs {
    /// Catalog SQLite database path override
    #[arg(long, env = "LONGHOUSE_CATALOG_DATABASE")]
    pub database: Option<PathBuf>,
    /// Persistent data directory override
    #[arg(long, env = "LONGHOUSE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Emit machine-readable JSON
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct DbBackupArgs {
    /// Destination path for the standalone SQLite snapshot
    pub dest: PathBuf,
    /// Source catalog SQLite database path override
    #[arg(long, env = "LONGHOUSE_CATALOG_DATABASE")]
    pub database: Option<PathBuf>,
    /// Persistent data directory override
    #[arg(long, env = "LONGHOUSE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Emit machine-readable JSON
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct DbVerifyArgs {
    /// Path to standalone SQLite backup snapshot
    pub path: PathBuf,
    /// Optional expected lowercase SHA-256 hex digest
    #[arg(long)]
    pub expected_sha256: Option<String>,
    /// Emit machine-readable JSON
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct DbOptimizeArgs {
    /// Catalog SQLite database path override
    #[arg(long, env = "LONGHOUSE_CATALOG_DATABASE")]
    pub database: Option<PathBuf>,
    /// Persistent data directory override
    #[arg(long, env = "LONGHOUSE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Emit machine-readable JSON
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct DbReclaimRetiredRenderArgs {
    /// Catalog SQLite database path override
    #[arg(long, env = "LONGHOUSE_CATALOG_DATABASE")]
    pub database: Option<PathBuf>,
    /// Storage-v2 objects root override
    #[arg(long, env = "LONGHOUSE_OBJECTS_ROOT")]
    pub objects_root: Option<PathBuf>,
    /// Persistent data directory override
    #[arg(long, env = "LONGHOUSE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Minimum age in days before retired render rows are deleted
    #[arg(long)]
    pub min_age_days: Option<i64>,
}

#[derive(Debug, Clone, Args)]
pub struct DbHostRebuildArgs {
    /// Catalog SQLite database path override
    #[arg(long, env = "LONGHOUSE_CATALOG_DATABASE")]
    pub database: Option<PathBuf>,
    /// Storage-v2 objects root override
    #[arg(long, env = "LONGHOUSE_OBJECTS_ROOT")]
    pub objects_root: Option<PathBuf>,
    /// Persistent data directory override
    #[arg(long, env = "LONGHOUSE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Optional maximum number of passes
    #[arg(long)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Args)]
pub struct OnboardArgs {
    /// Deployment topology (e.g. local, self-host)
    #[arg(long, default_value = "local")]
    pub topology: String,
    /// Skip interactive prompts
    #[arg(long, default_value_t = false)]
    pub non_interactive: bool,
    /// Persistent data directory override
    #[arg(long, env = "LONGHOUSE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Emit machine-readable JSON
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct ArchiveArgs {
    #[command(subcommand)]
    pub command: ArchiveCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum ArchiveCommand {
    /// Report object-store file counts and byte totals (raw, render, media)
    Status(ArchiveStatusArgs),
    /// Reclaim retired and orphan render objects from the archive
    Reclaim(ArchiveReclaimArgs),
}

#[derive(Debug, Clone, Args)]
pub struct ArchiveStatusArgs {
    /// Storage-v2 objects root override
    #[arg(long, env = "LONGHOUSE_OBJECTS_ROOT")]
    pub objects_root: Option<PathBuf>,
    /// Catalog SQLite database path override (used to derive sibling objects-v2)
    #[arg(long, env = "LONGHOUSE_CATALOG_DATABASE")]
    pub database: Option<PathBuf>,
    /// Persistent data directory override
    #[arg(long, env = "LONGHOUSE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Emit machine-readable JSON
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct ArchiveReclaimArgs {
    /// Storage-v2 objects root override
    #[arg(long, env = "LONGHOUSE_OBJECTS_ROOT")]
    pub objects_root: Option<PathBuf>,
    /// Catalog SQLite database path override
    #[arg(long, env = "LONGHOUSE_CATALOG_DATABASE")]
    pub database: Option<PathBuf>,
    /// Persistent data directory override
    #[arg(long, env = "LONGHOUSE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Minimum age in days before retired render rows are deleted
    #[arg(long)]
    pub min_age_days: Option<i64>,
}

#[derive(Debug, Clone, Args)]
pub struct StorageMigrateArgs {
    #[command(subcommand)]
    pub command: StorageMigrateCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum StorageMigrateCommand {
    /// Report Storage-v2 schema version, generation, and object counts
    Status(StorageMigrateStatusArgs),
}

#[derive(Debug, Clone, Args)]
pub struct StorageMigrateStatusArgs {
    /// Catalog SQLite database path override
    #[arg(long, env = "LONGHOUSE_CATALOG_DATABASE")]
    pub database: Option<PathBuf>,
    /// Storage-v2 objects root override
    #[arg(long, env = "LONGHOUSE_OBJECTS_ROOT")]
    pub objects_root: Option<PathBuf>,
    /// Persistent data directory override
    #[arg(long, env = "LONGHOUSE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Emit machine-readable JSON
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn init_tracing() {
    use std::io::IsTerminal;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        // Color for a person at a terminal, plain text for a container log.
        .with_ansi(std::io::stdout().is_terminal())
        .init();
}

pub async fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        None => {
            init_tracing();
            cmd_serve(cli.serve).await
        }
        Some(Command::Serve(args)) => {
            init_tracing();
            cmd_serve(args).await
        }
        Some(Command::Embedd(args)) => {
            init_tracing();
            cmd_embedd(args).await
        }
        Some(Command::Version(args)) => cmd_version(args),
        Some(Command::Status(args)) => cmd_status(args),
        Some(Command::HashPassword(args)) => cmd_hash_password(args),
        Some(Command::Config(args)) => match args.command {
            ConfigCommand::Show(show_args) => cmd_config_show(show_args),
        },
        Some(Command::Migrate(args)) => cmd_migrate(args),
        Some(Command::Db(args)) => match args.command {
            DbCommand::SqliteCheck => cmd_db_sqlite_check(),
            DbCommand::Doctor(doc_args) => cmd_db_doctor(doc_args),
            DbCommand::Backup(bak_args) => cmd_db_backup(bak_args),
            DbCommand::Verify(ver_args) => cmd_db_verify(ver_args),
            DbCommand::Optimize(opt_args) => cmd_db_optimize(opt_args),
            DbCommand::ReclaimRetiredRender(rec_args) => {
                init_tracing();
                cmd_db_reclaim_retired_render(rec_args).await
            }
            DbCommand::HostRebuild(reb_args) => {
                init_tracing();
                cmd_db_host_rebuild(reb_args).await
            }
        },
        Some(Command::Onboard(args)) => cmd_onboard(args),
        Some(Command::Archive(args)) => match args.command {
            ArchiveCommand::Status(st_args) => cmd_archive_status(st_args),
            ArchiveCommand::Reclaim(rec_args) => {
                init_tracing();
                cmd_archive_reclaim(rec_args).await
            }
        },
        Some(Command::StorageMigrate(args)) => match args.command {
            StorageMigrateCommand::Status(st_args) => cmd_storage_migrate_status(st_args),
        },
    }
}

// ---------------------------------------------------------------------------
// Path, URL, socket address & startup config resolution helpers
// ---------------------------------------------------------------------------

use crate::env_config::{env_is_falsey as env_is_falsy, env_is_truthy, env_nonempty};

pub(crate) fn resolve_effective_data_dir(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = explicit {
        if !dir.as_os_str().is_empty() {
            return dir;
        }
    }
    resolve_data_dir()
}

/// Parse a SQLite `DATABASE_URL` (`sqlite:///rel/path.db`, `sqlite:////abs/path.db`,
/// `sqlite+pysqlite:///...`, `sqlite+aiosqlite:///...`, or plain filesystem path).
pub(crate) fn parse_sqlite_database_url(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("DATABASE_URL is empty");
    }

    let path_part = if let Some(rest) = trimmed.strip_prefix("sqlite:///") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("sqlite+pysqlite:///") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("sqlite+aiosqlite:///") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("sqlite://") {
        // Handle non-standard two-slash form if someone passes sqlite://:memory:
        rest
    } else if trimmed.contains("://") {
        anyhow::bail!("unsupported DATABASE_URL scheme (only sqlite:/// is supported): {trimmed}");
    } else {
        trimmed
    };

    let without_query = path_part.split('?').next().unwrap_or(path_part).trim();
    if without_query.is_empty() || without_query == ":memory:" {
        anyhow::bail!("in-memory SQLite DATABASE_URL is not supported for persistent runtime");
    }

    Ok(PathBuf::from(without_query))
}

/// Resolve the SQLite catalog DB path for CLI subcommands that always need a DB file.
pub(crate) fn resolve_cli_database_path(
    explicit_database: Option<PathBuf>,
    explicit_database_url: Option<&str>,
    data_dir: &Path,
) -> Result<PathBuf> {
    if let Some(db) = explicit_database {
        return Ok(db);
    }
    if let Some(url) = explicit_database_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return parse_sqlite_database_url(url);
    }
    if let Some(env_url) = env_nonempty("DATABASE_URL") {
        return parse_sqlite_database_url(&env_url);
    }
    Ok(data_dir.join("longhouse.db"))
}

fn live_catalog_sibling(path: &Path) -> Option<PathBuf> {
    let file_name = path.file_name()?.to_str()?;
    if file_name.ends_with("-live.db") {
        return Some(path.to_path_buf());
    }
    let stem = path.file_stem()?.to_str()?;
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    Some(parent.join(format!("{stem}-live.db")))
}

/// Resolve the SQLite catalog DB path for `serve`, honoring `--catalog-socket` UDS mode,
/// `--demo` / `--demo-fresh`, `DATABASE_URL`, and `<data_dir>/longhouse.db` fallback.
///
/// Hosted deployments set `DATABASE_URL` to the archive `longhouse.db`; the live catalog
/// is its `longhouse-live.db` sibling. An existing sibling wins so upgrades from the
/// split-store layout keep serving the same catalog. Fresh self-host installs with only
/// `longhouse.db` keep using it directly.
pub(crate) fn resolve_serve_database_path(
    explicit_database: Option<PathBuf>,
    catalog_socket: Option<&Path>,
    database_url_env: Option<&str>,
    data_dir: &Path,
    demo_mode: bool,
) -> Result<Option<PathBuf>> {
    if let Some(db) = explicit_database {
        return Ok(Some(db));
    }
    if demo_mode {
        return Ok(Some(data_dir.join("demo.db")));
    }
    if catalog_socket.is_some() {
        return Ok(None);
    }
    if let Some(env_url) = database_url_env.map(str::trim).filter(|s| !s.is_empty()) {
        let archive_path = parse_sqlite_database_url(env_url)?;
        if let Some(live_path) = live_catalog_sibling(&archive_path) {
            if live_path.exists() {
                return Ok(Some(live_path));
            }
        }
        return Ok(Some(archive_path));
    }
    let live_path = data_dir.join("longhouse-live.db");
    if live_path.exists() {
        return Ok(Some(live_path));
    }
    Ok(Some(data_dir.join("longhouse.db")))
}

pub(crate) fn resolve_objects_root_path(
    explicit: Option<PathBuf>,
    database_path: Option<&Path>,
    data_dir: &Path,
) -> PathBuf {
    if let Some(p) = explicit {
        return p;
    }
    for key in [
        "LONGHOUSE_OBJECTS_ROOT",
        "LONGHOUSE_STORAGE_V2_ROOT",
        "LONGHOUSE_STORAGE_OBJECTS_DIR",
    ] {
        if let Some(val) = env_nonempty(key) {
            return PathBuf::from(val);
        }
    }
    if let Some(parent) = database_path.and_then(Path::parent) {
        if !parent.as_os_str().is_empty() {
            return parent.join("objects-v2");
        }
    }
    data_dir.join("objects-v2")
}

/// Resolve `SocketAddr` from optional `--bind` (taking precedence) or `--host` + `--port`.
pub(crate) fn resolve_bind_addr(
    bind: Option<&str>,
    host: &str,
    port: Option<u16>,
    default_port: u16,
) -> Result<SocketAddr> {
    if let Some(raw_bind) = bind.map(str::trim).filter(|s| !s.is_empty()) {
        return raw_bind
            .parse::<SocketAddr>()
            .with_context(|| format!("invalid --bind socket address: '{raw_bind}'"));
    }
    let effective_port = port.unwrap_or(default_port);
    let trimmed_host = host.trim();
    let normalized = if trimmed_host.eq_ignore_ascii_case("localhost") || trimmed_host.is_empty() {
        "127.0.0.1"
    } else {
        trimmed_host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(trimmed_host)
    };
    let ip: IpAddr = normalized
        .parse()
        .with_context(|| format!("invalid --host IP address: '{trimmed_host}'"))?;
    Ok(SocketAddr::new(ip, effective_port))
}

/// Typed startup configuration for single-tenant owner bootstrap (resolved once at boot).
#[derive(Debug, Clone)]
pub(crate) struct SingleTenantStartupConfig {
    pub single_tenant: bool,
    pub testing: bool,
    pub owner_email_env: Option<String>,
    pub password_auth_configured: bool,
}

impl SingleTenantStartupConfig {
    pub fn from_env() -> Self {
        let single_tenant = !env_is_falsy("SINGLE_TENANT");
        let testing = env_is_truthy("TESTING");
        let owner_email_env = env_nonempty("OWNER_EMAIL");
        let password_auth_configured = env_nonempty("LONGHOUSE_PASSWORD").is_some()
            || env_nonempty("LONGHOUSE_PASSWORD_HASH").is_some();
        Self {
            single_tenant,
            testing,
            owner_email_env,
            password_auth_configured,
        }
    }

    /// Resolve `(email, provider, provider_user_id)` matching `server/zerg/services/single_tenant.py`
    /// and `server/zerg/lifespan.py:_enforce_single_tenant_startup`.
    pub fn resolve_owner_bootstrap(
        &self,
        auth_disabled: bool,
    ) -> Result<Option<(String, &'static str, Option<&'static str>)>> {
        if !self.single_tenant || self.testing {
            return Ok(None);
        }
        let email = if let Some(explicit) = self.owner_email_env.as_deref() {
            explicit.to_string()
        } else if auth_disabled {
            OSS_DEFAULT_EMAIL.to_string()
        } else if self.password_auth_configured {
            PASSWORD_AUTH_DEFAULT_EMAIL.to_string()
        } else {
            anyhow::bail!(
                "Single-tenant mode with auth enabled requires OWNER_EMAIL \
                 (or configure password auth via LONGHOUSE_PASSWORD_HASH). \
                 Set OWNER_EMAIL to the email of the instance owner, or use AUTH_DISABLED=1 for local mode."
            );
        };

        let provider = if email == OSS_DEFAULT_EMAIL || email == PASSWORD_AUTH_DEFAULT_EMAIL {
            "local"
        } else {
            "google"
        };
        let provider_user_id = if email == OSS_DEFAULT_EMAIL {
            Some("local-user-1")
        } else {
            None
        };
        Ok(Some((email, provider, provider_user_id)))
    }
}

fn remove_sqlite_family(path: &Path) {
    let base = path.as_os_str().to_string_lossy();
    for suffix in ["", "-wal", "-shm"] {
        let candidate = PathBuf::from(format!("{base}{suffix}"));
        if candidate.exists() {
            let _ = fs::remove_file(&candidate);
        }
    }
}

/// File in the data dir holding the signing secret of a host started without
/// `JWT_SECRET`. Created once with owner-only permissions and reused on every
/// later start, so managed-session tokens survive a restart.
const LOCAL_JWT_SECRET_FILE: &str = "jwt-secret";

fn load_or_create_local_jwt_secret(data_dir: &Path) -> Result<String> {
    use std::io::Write;

    let path = data_dir.join(LOCAL_JWT_SECRET_FILE);
    let read_existing = |path: &Path| -> Result<String> {
        let secret = fs::read_to_string(path)
            .with_context(|| format!("read {}", path.display()))?
            .trim()
            .to_string();
        if secret.len() < 32 {
            anyhow::bail!(
                "{} holds a secret shorter than 32 characters; delete it to generate a new one or set JWT_SECRET",
                path.display()
            );
        }
        Ok(secret)
    };
    if path.exists() {
        return read_existing(&path);
    }

    let mut bytes = [0u8; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .map_err(|_| anyhow!("OS CSPRNG unavailable"))?;
    let secret: String = bytes.iter().map(|b| format!("{b:02x}")).collect();

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(mut file) => {
            file.write_all(secret.as_bytes())
                .and_then(|()| file.sync_all())
                .with_context(|| format!("write {}", path.display()))?;
            Ok(secret)
        }
        // Another process created it first; use theirs.
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => read_existing(&path),
        Err(err) => Err(err).with_context(|| format!("create {}", path.display())),
    }
}

// ---------------------------------------------------------------------------
// (a) `serve`
// ---------------------------------------------------------------------------

async fn cmd_serve(args: ServeArgs) -> Result<()> {
    let bind_addr = resolve_bind_addr(
        args.bind.as_deref(),
        &args.host,
        args.port,
        DEFAULT_SERVE_PORT,
    )?;

    if let Some(path) = args.tenant_manifest.as_deref() {
        return crate::shared_host::serve(bind_addr, &args, path).await;
    }
    anyhow::ensure!(
        args.control_plane_url.is_none(),
        "a control plane serves its tenants from a list: set LONGHOUSE_TENANT_MANIFEST"
    );

    let demo_requested = args.demo || args.demo_fresh;
    let effective_auth_disabled = if demo_requested && bind_addr.ip().is_loopback() {
        true
    } else {
        args.auth_disabled
    };

    if effective_auth_disabled && !bind_addr.ip().is_loopback() && !args.allow_public_no_auth {
        anyhow::bail!(
            "refusing to bind {} with AUTH_DISABLED=true without LONGHOUSE_ALLOW_PUBLIC_NO_AUTH=1",
            bind_addr
        );
    }

    // With auth disabled, answer only localhost and IP-literal Host names
    // unless the operator opted into public no-auth serving.
    let enforce_local_host = effective_auth_disabled && !args.allow_public_no_auth;

    let data_dir = resolve_effective_data_dir(args.data_dir.clone());
    fs::create_dir_all(&data_dir)
        .with_context(|| format!("create data dir {}", data_dir.display()))?;

    let database_url_env = env_nonempty("DATABASE_URL");
    let resolved_database = resolve_serve_database_path(
        args.database.clone(),
        args.catalog_socket.as_deref(),
        database_url_env.as_deref(),
        &data_dir,
        demo_requested,
    )?;

    if let Some(ref db_path) = resolved_database {
        if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("create database parent dir {}", parent.display()))?;
        }
    }

    // Auto-derive sibling search.db when opening in-process SQLite without explicit search config.
    let auto_search_db = if args.search_database.is_none() && args.search_socket.is_none() {
        resolved_database
            .as_deref()
            .and_then(Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("search.db"))
    } else {
        None
    };
    let resolved_search_database = args
        .search_database
        .clone()
        .or_else(|| auto_search_db.clone());

    // Handle --demo-fresh reset before opening SQLite handles.
    if args.demo_fresh {
        if let Some(ref db_path) = resolved_database {
            remove_sqlite_family(db_path);
            if let Some(ref search_path) = auto_search_db {
                // Only clear sibling auto-derived search.db if no production longhouse.db shares the dir.
                let shares_real_db = db_path.parent().is_some_and(|p| {
                    p.join("longhouse.db").exists()
                        && db_path.file_name() != Some(std::ffi::OsStr::new("longhouse.db"))
                });
                if !shares_real_db {
                    remove_sqlite_family(search_path);
                }
            }
        }
    }

    let resolved_objects_root = Some(resolve_objects_root_path(
        args.objects_root.clone(),
        resolved_database.as_deref(),
        &data_dir,
    ));

    let single_tenant_cfg = SingleTenantStartupConfig::from_env();
    let host = Arc::new(HostContext::from_env()?);

    // Managed-session hook and coordination tokens are signed with this
    // secret, so a host without one cannot launch a single Helm session.
    let jwt_secret = match args.jwt_secret.filter(|s| !s.trim().is_empty()) {
        Some(secret) => Some(secret),
        None => Some(load_or_create_local_jwt_secret(&data_dir)?),
    };

    let mut tenant_cfg = TenantConfig::from_cli_and_env(
        resolved_database,
        args.catalog_socket,
        args.reader_socket,
        resolved_search_database,
        args.search_socket,
        resolved_objects_root,
        args.runtime_boot_id,
        AuthConfig {
            auth_disabled: effective_auth_disabled,
            jwt_secret,
            default_owner_id: args.owner_id,
            control_plane_auth: false,
        },
    )?;

    // Override data_dir if explicitly supplied via --data-dir.
    tenant_cfg.data_dir = data_dir;

    // Wire host embedder projector ID into in-process CatalogConfig.
    if let CatalogConfig::InProcess {
        ref mut embedding_projector_id,
        ..
    } = tenant_cfg.catalog
    {
        *embedding_projector_id = Some(host.embedder.projector_id().to_string());
    }

    // Apply demo-mode defaults onto typed TenantConfig.
    if demo_requested {
        tenant_cfg.default_list_days_back = 3650;
        tenant_cfg.utility.demo_mode = true;
        tenant_cfg.utility.app_mode = "demo".to_string();
    }

    let tenant = TenantContext::open(Arc::clone(&host), tenant_cfg)?;
    let state = tenant.app_state();

    // Single-tenant owner bootstrap at startup (non-testing).
    // Matches `server/zerg/services/single_tenant.py:bootstrap_owner_user`: if a
    // real owner already exists in the catalog and `OWNER_EMAIL` was not explicitly
    // overridden, keep the existing owner without failing startup.
    if single_tenant_cfg.single_tenant && !single_tenant_cfg.testing {
        let existing_owner = state
            .catalog
            .call("auth.owner.get.v2", json!({}))
            .await
            .ok()
            .and_then(|v| {
                v.get("found")
                    .and_then(Value::as_bool)
                    .filter(|&f| f)
                    .and_then(|_| v.get("owner_id").and_then(Value::as_i64))
            });
        if let Some(owner_id) =
            existing_owner.filter(|_| single_tenant_cfg.owner_email_env.is_none())
        {
            tracing::info!(
                owner_id,
                "single-tenant owner already exists in catalog, skipping bootstrap"
            );
        } else if let Some((email, provider, provider_user_id)) =
            single_tenant_cfg.resolve_owner_bootstrap(state.auth.auth_disabled)?
        {
            let res = state
                .catalog
                .call(
                    "auth.single_tenant.ensure.v2",
                    json!({
                        "email": email,
                        "provider": provider,
                        "provider_user_id": provider_user_id,
                    }),
                )
                .await
                .map_err(|err| anyhow!("single-tenant owner bootstrap failed: {err}"))?;
            if let Some(conflict) = res.get("conflict").and_then(Value::as_str) {
                anyhow::bail!("single-tenant owner bootstrap conflict: {conflict}");
            }
            tracing::info!(
                email = %email,
                provider = %provider,
                "single-tenant owner verified"
            );
        }

        if demo_requested {
            let seeded = seed_demo_sessions_if_empty(&state, args.demo_fresh).await?;
            if seeded > 0 {
                tracing::info!(seeded_sessions = seeded, "seeded demo sessions");
            }
        }
    } else if demo_requested {
        let seeded = seed_demo_sessions_if_empty(&state, args.demo_fresh).await?;
        if seeded > 0 {
            tracing::info!(seeded_sessions = seeded, "seeded demo sessions");
        }
    }

    if host.embedder.config().remote_url.is_some() {
        let embedder = Arc::clone(&host.embedder);
        tokio::spawn(async move {
            if let Err(err) = embedder.warm().await {
                tracing::warn!(
                    error = %err,
                    "remote embedder startup warm failed (will retry lazily)"
                );
            }
        });
    }
    projectors::spawn_tenant_projectors(state.clone());
    control_dispatch::spawn_console_background_tasks(state.clone());
    // The machines the last process was holding get their grace from this start.
    state.lifecycle.spawn_task({
        let state = state.clone();
        async move { control_channel::announce_lapsed_links(&state).await }
    });
    routes_session_chat::spawn_queued_input_recovery(state.clone());

    let shutdown_state = state.clone();
    let app = build_router(state, enforce_local_host);

    // The bound port is what the host agent's probe and every client treat as
    // "serving". A tenant is capped at its CPU quota, and boot work (storage
    // workers, searchd) throttled the first browser timeline reads past the 3.25 s
    // catalog budget for about 7 s after every bind (2026-12-14), so keep boot work
    // out of the first seconds; the web app waits on `catalog_unavailable` for the rest.
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("bind TCP listener on {bind_addr}"))?;
    tracing::info!(bind = %bind_addr, "longhouse-server listening");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        shutdown_state.lifecycle.cancel.cancel();
        shutdown_state.admission.begin_drain();
        shutdown_state
            .control_registry
            .broadcast_lifecycle(shutdown_state.admission.host_lifecycle_frame())
            .await;
        shutdown_state
            .client_ws_hub
            .close_all(1012, "host.lifecycle");
    })
    .await?;

    // Ensure background loops observe cancellation and exit cleanly before shutting down SQLite backends.
    tenant.shutdown_and_join(Duration::from_secs(2)).await;
    host.embedder.shutdown();
    host.normalizer.shutdown();
    Ok(())
}

// ---------------------------------------------------------------------------
// Demo session seeding helper (Storage-v2 raw + render objects + catalogd)
// ---------------------------------------------------------------------------

struct DemoSessionSpec {
    session_id: &'static str,
    source_epoch: &'static str,
    render_generation: &'static str,
    provider: &'static str,
    machine_id: &'static str,
    project: &'static str,
    cwd: &'static str,
    git_branch: &'static str,
    summary_title: &'static str,
    user_text: &'static str,
    assistant_text: &'static str,
    hours_ago: i64,
}

const DEMO_SESSIONS: &[DemoSessionSpec] = &[
    DemoSessionSpec {
        session_id: "10000000-0000-4000-8000-000000000001",
        source_epoch: "20000000-0000-4000-8000-000000000001",
        render_generation: "30000000-0000-4000-8000-000000000001",
        provider: "claude",
        machine_id: "demo-macbook",
        project: "longhouse",
        cwd: "/Users/demo/git/longhouse",
        git_branch: "main",
        summary_title: "Add semantic search to sessions timeline",
        user_text: "Add semantic search to the sessions timeline so users can find conversations by meaning.",
        assistant_text: "Implemented hybrid FTS5 + dense embedding recall with normalized 256-dim vectors and verified end-to-end latency.",
        hours_ago: 2,
    },
    DemoSessionSpec {
        session_id: "10000000-0000-4000-8000-000000000002",
        source_epoch: "20000000-0000-4000-8000-000000000002",
        render_generation: "30000000-0000-4000-8000-000000000002",
        provider: "codex",
        machine_id: "demo-workstation",
        project: "api-gateway",
        cwd: "/srv/code/api-gateway",
        git_branch: "feat/rate-limiter",
        summary_title: "Tighten sliding-window rate limiter on auth routes",
        user_text: "Audit the sliding-window rate limiter on login and refresh endpoints for memory bounds.",
        assistant_text: "Capped active key buckets with LRU eviction and added unit tests covering burst and retry-after headers.",
        hours_ago: 18,
    },
    DemoSessionSpec {
        session_id: "10000000-0000-4000-8000-000000000003",
        source_epoch: "20000000-0000-4000-8000-000000000003",
        render_generation: "30000000-0000-4000-8000-000000000003",
        provider: "opencode",
        machine_id: "demo-macbook",
        project: "web-client",
        cwd: "/Users/demo/git/web-client",
        git_branch: "fix/timeline-scroll",
        summary_title: "Fix virtualized transcript scroll anchor on live updates",
        user_text: "Transcript jumps upward when new assistant chunks stream in while reading earlier messages.",
        assistant_text: "Preserved relative scroll offset when scrolled away from bottom and added a sticky jump-to-latest pill.",
        hours_ago: 42,
    },
];

pub(crate) async fn seed_demo_sessions_if_empty(state: &AppState, force: bool) -> Result<usize> {
    if !force {
        let existing = state
            .catalog
            .call(
                "session.timeline.list.v2",
                json!({
                    "project": Value::Null,
                    "provider": Value::Null,
                    "environment": Value::Null,
                    "include_test": true,
                    "hide_autonomous": false,
                    "include_automation": true,
                    "include_hidden": true,
                    "device_id": Value::Null,
                    "days_back": 3650,
                    "limit": 1,
                    "offset": 0,
                    "owner_id": state.auth.default_owner_id,
                    "include_state_heads": true,
                }),
            )
            .await
            .map_err(|err| {
                anyhow!("failed to inspect existing sessions before demo seed: {err}")
            })?;
        let total = existing.get("total").and_then(Value::as_u64).unwrap_or(0);
        if total > 0 {
            return Ok(0);
        }
    }
    seed_demo_sessions(state).await
}

pub(crate) async fn seed_demo_sessions(state: &AppState) -> Result<usize> {
    let store = ImmutableObjectStore::new(state.objects_root.clone());
    let now = Utc::now();
    let tenant_id = state.lifecycle.tenant_id.clone();
    let owner_id = state.auth.default_owner_id.to_string();
    let mut seeded = 0usize;

    for spec in DEMO_SESSIONS {
        let session_uuid = Uuid::parse_str(spec.session_id)?;
        let epoch_uuid = Uuid::parse_str(spec.source_epoch)?;
        let gen_uuid = Uuid::parse_str(spec.render_generation)?;
        let started_at = now - ChronoDuration::hours(spec.hours_ago);
        let reply_at = started_at + ChronoDuration::seconds(14);
        let opaque_source_id = format!("demo/{}/{}.jsonl", spec.provider, spec.session_id);

        let rec0_bytes = serde_json::to_vec(&json!({
            "role": "user",
            "content": spec.user_text,
            "timestamp": started_at.to_rfc3339(),
        }))?;
        let rec1_bytes = serde_json::to_vec(&json!({
            "role": "assistant",
            "content": spec.assistant_text,
            "timestamp": reply_at.to_rfc3339(),
        }))?;

        let records = vec![
            EnvelopeRecord {
                ordinal: 0,
                source_position: 0,
                data: rec0_bytes,
            },
            EnvelopeRecord {
                ordinal: 1,
                source_position: 1,
                data: rec1_bytes,
            },
        ];
        let record_hashes: Vec<String> = records.iter().map(|r| sha256_hex(&r.data)).collect();
        let envelope_id = compute_envelope_id(
            &tenant_id,
            spec.machine_id,
            spec.provider,
            &opaque_source_id,
            epoch_uuid,
            "record_ordinal",
            0,
            2,
            &records,
        )
        .map_err(|e| anyhow!("compute demo envelope_id: {e}"))?;

        let raw_spec = json!({
            "tenant_id": tenant_id,
            "machine_id": spec.machine_id,
            "session_id": session_uuid.hyphenated().to_string(),
            "provider": spec.provider,
            "opaque_source_id": opaque_source_id,
            "source_epoch": epoch_uuid.hyphenated().to_string(),
            "range_kind": "record_ordinal",
            "range_start": 0,
            "range_end": 2,
            "provenance_kind": "native",
        });
        let raw_payload = encode_raw_object_payload(&raw_spec, &records)
            .map_err(|e| anyhow!("encode demo raw object: {e}"))?;
        let sealed_raw = store
            .seal_raw_object(&tenant_id, &envelope_id, &raw_payload)
            .map_err(|e| anyhow!("seal demo raw object: {e}"))?;

        let t0_us = started_at.timestamp_micros();
        let t1_us = reply_at.timestamp_micros();
        let ev0_id = format!("demo-{}-0", spec.provider);
        let ev1_id = format!("demo-{}-1", spec.provider);

        let render_spec = json!({
            "format_version": RENDER_FORMAT_VERSION,
            "session_id": session_uuid.hyphenated().to_string(),
            "render_generation": gen_uuid.hyphenated().to_string(),
            "parser_revision": "demo-v1",
            "ordering_revision": "v1",
            "machine_id": spec.machine_id,
            "provider": spec.provider,
            "opaque_source_id": opaque_source_id,
            "source_epoch": epoch_uuid.hyphenated().to_string(),
            "source_envelope_id": envelope_id,
            "records": [
                {
                    "event_id": ev0_id,
                    "order_time_us": t0_us,
                    "source_position": 0,
                    "event_subordinal": 0,
                    "raw_record_ordinal": 0,
                    "role": "user",
                    "content_text": spec.user_text,
                    "interaction_kind": "durable_user_message",
                },
                {
                    "event_id": ev1_id,
                    "order_time_us": t1_us,
                    "source_position": 1,
                    "event_subordinal": 0,
                    "raw_record_ordinal": 1,
                    "role": "assistant",
                    "content_text": spec.assistant_text,
                },
            ],
        });
        let render_payload = encode_render_object_payload(&render_spec)
            .map_err(|e| anyhow!("encode demo render object: {e}"))?;
        let sealed_render = store
            .seal_render_object(&tenant_id, &envelope_id, &render_payload)
            .map_err(|e| anyhow!("seal demo render object: {e}"))?;

        let order_key_0 = json!([
            t0_us,
            spec.machine_id,
            spec.provider,
            opaque_source_id,
            epoch_uuid.hyphenated().to_string(),
            0,
            0,
        ]);
        let order_key_1 = json!([
            t1_us,
            spec.machine_id,
            spec.provider,
            opaque_source_id,
            epoch_uuid.hyphenated().to_string(),
            1,
            0,
        ]);
        let first_order_key = serde_json::to_string(&order_key_0)?;
        let last_order_key = serde_json::to_string(&order_key_1)?;
        let sem_ver = if spec.provider.eq_ignore_ascii_case("claude") {
            0
        } else {
            SEMANTIC_PROJECTION_VERSION
        };

        let render_manifest = json!({
            "generation_id": gen_uuid.hyphenated().to_string(),
            "parser_revision": "demo-v1",
            "ordering_revision": "v1",
            "object_id": sealed_render.object_hash,
            "object_hash": sealed_render.object_hash,
            "payload_hash": sealed_render.payload_hash,
            "object_path": sealed_render.object_path,
            "uncompressed_size": sealed_render.uncompressed_bytes,
            "compressed_size": sealed_render.compressed_bytes,
            "event_count": 2,
            "first_order_key": first_order_key,
            "last_order_key": last_order_key,
            "user_messages": 1,
            "assistant_messages": 1,
            "tool_calls": 0,
            "abandoned_events": 0,
            "first_user_message_preview": spec.user_text,
            "first_user_message_title_source": spec.summary_title,
            "last_visible_text_preview": spec.assistant_text,
            "user_turns": [
                {
                    "event_id": ev0_id,
                    "order_key": order_key_0,
                    "parent_uuid": Value::Null,
                    "branch_kind": Value::Null,
                    "turn": true,
                    "preview": spec.user_text,
                }
            ],
            "turn_tail": Value::Null,
            "semantic_projection_version": sem_ver,
            "render_source": "host",
            "host_generation": true,
        });

        let commit_params = json!({
            "protocol_version": 2,
            "ingest_lane": "live",
            "tenant_id": tenant_id,
            "owner_id": owner_id,
            "session_id": session_uuid.hyphenated().to_string(),
            "machine_id": spec.machine_id,
            "provider": spec.provider,
            "opaque_source_id": opaque_source_id,
            "source_epoch": epoch_uuid.hyphenated().to_string(),
            "predecessor_source_epoch": Value::Null,
            "epoch_opened_at": started_at.to_rfc3339(),
            "range_kind": "record_ordinal",
            "range_start": 0,
            "range_end": 2,
            "record_hashes": record_hashes,
            "envelope_id": envelope_id,
            "object_hash": sealed_raw.object_hash,
            "payload_hash": sealed_raw.payload_hash,
            "compressed_hash": sealed_raw.object_hash,
            "object_path": sealed_raw.object_path,
            "uncompressed_size": sealed_raw.uncompressed_bytes,
            "compressed_size": sealed_raw.compressed_bytes,
            "provenance_kind": "native",
            "render_state": "ready",
            "media_refs": [],
            "projectors": ["search-v2", "semantic-v2"],
            "render_manifest": render_manifest,
            "session_facts": {
                "environment": "demo",
                "project": spec.project,
                "cwd": spec.cwd,
                "git_repo": Value::Null,
                "git_branch": spec.git_branch,
                "started_at": started_at.to_rfc3339(),
                "last_activity_at": reply_at.to_rfc3339(),
                "ended_at": Value::Null,
                "origin_kind": "shadow",
                "hidden_from_default_timeline": false,
                "launch_actor": Value::Null,
                "launch_surface": Value::Null,
            },
            "conversation_resets": [],
            "provider_facts": [],
            "sealed_at": Utc::now().to_rfc3339(),
        });

        state
            .catalog
            .call("storage.raw_object.commit.v2", commit_params)
            .await
            .map_err(|err| anyhow!("commit demo session {} failed: {err}", spec.session_id))?;
        seeded += 1;
    }

    Ok(seeded)
}

// ---------------------------------------------------------------------------
// (b) `embedd`
// ---------------------------------------------------------------------------

pub(crate) fn parse_octal_mode(raw: &str) -> Result<u32> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("0o")
        .or_else(|| trimmed.strip_prefix("0O"))
        .unwrap_or(trimmed);
    let mode = u32::from_str_radix(stripped, 8)
        .with_context(|| format!("invalid octal socket mode '{raw}'"))?;
    if mode > 0o7777 {
        anyhow::bail!("socket mode '{raw}' exceeds 07777");
    }
    Ok(mode)
}

#[cfg(unix)]
struct SocketFileGuard {
    path: PathBuf,
}

#[cfg(unix)]
impl Drop for SocketFileGuard {
    fn drop(&mut self) {
        let _ = unlink_existing_socket_safely(&self.path);
    }
}

#[cfg(unix)]
pub(crate) fn unlink_existing_socket_safely(socket_path: &Path) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    match fs::symlink_metadata(socket_path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                anyhow::bail!(
                    "refusing to unlink non-socket path at {}",
                    socket_path.display()
                );
            }
            if std::os::unix::net::UnixStream::connect(socket_path).is_ok() {
                anyhow::bail!(
                    "refusing to unlink active unix socket at {} (another embedd process is listening)",
                    socket_path.display()
                );
            }
            fs::remove_file(socket_path)
                .with_context(|| format!("remove stale unix socket {}", socket_path.display()))?;
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("stat {}", socket_path.display())),
    }
}

async fn cmd_embedd(args: EmbeddArgs) -> Result<()> {
    let mut cfg = EmbedderConfig::from_env();
    cfg.remote_url = None;
    if let Some(model_dir) = args.model_dir {
        cfg.model_dir = Some(model_dir);
    }

    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .pool_idle_timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?;
    let embedder = Arc::new(HostEmbedder::new(cfg, http));
    embedder
        .warm()
        .await
        .map_err(|err| anyhow!("embedd startup warm failed: {err}"))?;

    let app = embedd_router(Arc::clone(&embedder));

    if let Some(socket_path) = args.socket_path {
        #[cfg(not(unix))]
        {
            let _ = socket_path;
            anyhow::bail!("Unix domain sockets are not supported on this platform");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = parse_octal_mode(&args.socket_mode)?;
            if let Some(parent) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent)
                    .with_context(|| format!("create socket parent dir {}", parent.display()))?;
            }
            unlink_existing_socket_safely(&socket_path)?;
            let listener = tokio::net::UnixListener::bind(&socket_path)
                .with_context(|| format!("bind embedd unix socket {}", socket_path.display()))?;
            let _socket_guard = SocketFileGuard {
                path: socket_path.clone(),
            };
            fs::set_permissions(&socket_path, fs::Permissions::from_mode(mode))
                .with_context(|| format!("chmod {mode:o} on {}", socket_path.display()))?;
            tracing::info!(socket = %socket_path.display(), mode = format_args!("{mode:04o}"), "longhouse-server embedd listening");
            let serve_res = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown_signal())
                .await;
            drop(_socket_guard);
            embedder.shutdown();
            serve_res?;
        }
    } else {
        let addr = resolve_bind_addr(None, &args.host, Some(args.port), 8090)?;
        if !addr.ip().is_loopback() && !args.allow_public {
            anyhow::bail!(
                "refusing to bind unauthenticated embedd listener on non-loopback {addr} without --allow-public / LONGHOUSE_EMBEDD_ALLOW_PUBLIC=1"
            );
        }
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("bind embedd TCP listener on {addr}"))?;
        tracing::info!(bind = %addr, "longhouse-server embedd listening");
        let serve_res = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal())
            .await;
        embedder.shutdown();
        serve_res?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// (c) `version`
// ---------------------------------------------------------------------------

pub(crate) fn version_json_payload(info: &BuildInfo) -> Value {
    let qualified = if info.commit_short == "unknown" || info.commit_short.is_empty() {
        info.version.clone()
    } else if info.dirty {
        format!("{}+{}.dirty", info.version, info.commit_short)
    } else {
        format!("{}+{}", info.version, info.commit_short)
    };
    json!({
        "installed_version": qualified,
        "build": info,
    })
}

fn cmd_version(args: VersionArgs) -> Result<()> {
    let info = load_build_info();
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&version_json_payload(info))?
        );
    } else {
        println!("longhouse-server {} ({})", info.version, info.commit_short);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// (d) `status`
// ---------------------------------------------------------------------------

fn read_catalog_commit_seq(conn: &Connection) -> Option<i64> {
    conn.query_row(
        "SELECT commit_seq FROM catalog_meta WHERE id = 1",
        [],
        |row| row.get(0),
    )
    .ok()
}

fn inspect_sqlite_meta_readonly(db_path: &Path) -> Option<Value> {
    if !db_path.is_file() {
        return None;
    }
    let db_bytes = fs::metadata(db_path).ok().map(|m| m.len()).unwrap_or(0);
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let wal_bytes = fs::metadata(&wal_path).ok().map(|m| m.len()).unwrap_or(0);

    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_secs(2));
    let commit_seq = read_catalog_commit_seq(&conn);
    match read_observed_catalog_meta(&conn) {
        Ok(meta) => Some(json!({
            "exists": true,
            "db_bytes": db_bytes,
            "wal_bytes": wal_bytes,
            "catalog_id": meta.catalog_id,
            "schema_version": meta.meta_schema_version,
            "user_version": meta.user_version,
            "schema_generation": CATALOG_SCHEMA_GENERATION,
            "commit_seq": commit_seq,
        })),
        Err(err) => Some(json!({
            "exists": true,
            "db_bytes": db_bytes,
            "wal_bytes": wal_bytes,
            "schema_generation": CATALOG_SCHEMA_GENERATION,
            "error": format!("{err:?}"),
        })),
    }
}

fn cmd_status(args: StatusArgs) -> Result<()> {
    let data_dir = resolve_effective_data_dir(args.data_dir);
    let db_path = resolve_cli_database_path(args.database, None, &data_dir)?;
    let objects_root = resolve_objects_root_path(args.objects_root, Some(&db_path), &data_dir);
    let build = load_build_info();
    let sqlite = inspect_sqlite_meta_readonly(&db_path).unwrap_or_else(|| {
        json!({
            "exists": false,
            "expected_schema_version": CATALOG_SCHEMA_VERSION,
            "expected_schema_generation": CATALOG_SCHEMA_GENERATION,
        })
    });

    let payload = json!({
        "build": build,
        "data_dir": data_dir,
        "database": db_path,
        "objects_root": objects_root,
        "sqlite": sqlite,
    });

    if args.json {
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!(
            "longhouse-server {} ({})",
            build.version, build.commit_short
        );
        println!("  data_dir:     {}", data_dir.display());
        println!("  database:     {}", db_path.display());
        println!("  objects_root: {}", objects_root.display());
        if sqlite.get("exists").and_then(Value::as_bool) == Some(true) {
            println!(
                "  schema:       v{} ({})",
                sqlite
                    .get("schema_version")
                    .and_then(Value::as_i64)
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "unknown".to_string()),
                sqlite
                    .get("schema_generation")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
            );
            if let Some(seq) = sqlite.get("commit_seq").and_then(Value::as_i64) {
                println!("  commit_seq:   {seq}");
            }
        } else {
            println!("  schema:       not initialized");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// (e) `hash-password`
// ---------------------------------------------------------------------------

fn cmd_hash_password(args: HashPasswordArgs) -> Result<()> {
    use std::io::IsTerminal;

    // The installer captures stdout as the hash. Keep both prompts on the terminal.
    let password = match args.password {
        Some(p) => p,
        None if io::stdin().is_terminal() => {
            let first = rpassword::prompt_password("New Longhouse password: ")?;
            if first.is_empty() {
                anyhow::bail!("password cannot be empty");
            }
            if first != rpassword::prompt_password("Confirm password: ")? {
                anyhow::bail!("passwords do not match");
            }
            first
        }
        None => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .context("read password from stdin")?;
            buf.trim_end_matches(&['\r', '\n'][..]).to_string()
        }
    };
    if password.is_empty() {
        anyhow::bail!("password cannot be empty");
    }
    let hashed = hash_pbkdf2_sha256(&password, args.iterations)
        .map_err(|code| anyhow!("failed to hash password: {code}"))?;
    println!("{hashed}");
    Ok(())
}

// ---------------------------------------------------------------------------
// (f) `config show`
// ---------------------------------------------------------------------------

fn redact_opt<T>(val: &Option<T>) -> Value {
    if val.is_some() {
        json!("<redacted>")
    } else {
        Value::Null
    }
}

fn redact_url_opt(val: &Option<String>) -> Value {
    let Some(raw) = val.as_deref() else {
        return Value::Null;
    };
    let without_query = raw.split(['?', '#']).next().unwrap_or(raw);
    if let Some((scheme, rest)) = without_query.split_once("://") {
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(authority_end);
        let safe_tail = if tail.len() > 1 { "/<redacted>" } else { tail };
        if let Some((_, host_port)) = authority.rsplit_once('@') {
            return Value::String(format!("{scheme}://<redacted>@{host_port}{safe_tail}"));
        }
        return Value::String(format!("{scheme}://{authority}{safe_tail}"));
    }
    Value::String(without_query.to_string())
}

pub(crate) fn redacted_config_json(
    host_cfg: &HostContextConfig,
    tenant_cfg: &TenantConfig,
) -> Value {
    let catalog_json = match &tenant_cfg.catalog {
        CatalogConfig::InProcess {
            database_path,
            runtime_boot_id,
            embedding_projector_id,
            writer_max_depth,
            writer_derived_max_depth,
            e2e_reset_enabled,
        } => json!({
            "mode": "inprocess",
            "database_path": database_path,
            "runtime_boot_id": runtime_boot_id,
            "embedding_projector_id": embedding_projector_id,
            "writer_max_depth": writer_max_depth,
            "writer_derived_max_depth": writer_derived_max_depth,
            "e2e_reset_enabled": e2e_reset_enabled,
        }),
        CatalogConfig::Uds {
            catalog_socket,
            reader_socket,
        } => json!({
            "mode": "uds",
            "catalog_socket": catalog_socket,
            "reader_socket": reader_socket,
        }),
    };

    let search_json = match &tenant_cfg.search {
        SearchConfig::InProcess {
            database_path,
            objects_root,
            e2e_reset_enabled,
        } => json!({
            "mode": "inprocess",
            "database_path": database_path,
            "objects_root": objects_root,
            "e2e_reset_enabled": e2e_reset_enabled,
        }),
        SearchConfig::Uds { socket_path } => json!({
            "mode": "uds",
            "socket_path": socket_path,
        }),
        SearchConfig::Disabled => json!({ "mode": "disabled" }),
    };

    json!({
        "host": {
            "build_info": host_cfg.build_info,
            "frontend_dist_dir": host_cfg.frontend_dist_dir,
            "static_dir": host_cfg.static_dir,
            "embedder": {
                "remote_url": redact_url_opt(&host_cfg.embedder.remote_url),
                "model_dir": host_cfg.embedder.model_dir,
                "model": host_cfg.embedder.model,
                "dims": host_cfg.embedder.dims,
                "projector_id": host_cfg.embedder.projector_id,
                "intra_op_threads": host_cfg.embedder.intra_op_threads,
                "query_threads": host_cfg.embedder.query_threads,
                "max_tokens": host_cfg.embedder.max_tokens,
                "projector_disabled": host_cfg.embedder.projector_disabled,
            },
        },
        "tenant": {
            "tenant_id": tenant_cfg.tenant_id,
            "data_dir": tenant_cfg.data_dir,
            "objects_root": tenant_cfg.objects_root,
            "catalog": catalog_json,
            "search": search_json,
            "auth": {
                "auth_disabled": tenant_cfg.auth.auth_disabled,
                "default_owner_id": tenant_cfg.auth.default_owner_id,
                "control_plane_auth": tenant_cfg.auth.control_plane_auth,
                "jwt_secret": redact_opt(&tenant_cfg.auth.jwt_secret),
            },
            "agents_rate_limit_max_requests": tenant_cfg.agents_rate_limit_max_requests,
            "default_list_days_back": tenant_cfg.default_list_days_back,
            "internal_api_secret": redact_opt(&tenant_cfg.internal_api_secret),
            "public_origin_configured": tenant_cfg.public_origin_configured,
            "projectors": {
                "testing": tenant_cfg.projectors.testing,
                "e2e_mode": tenant_cfg.projectors.e2e_mode,
                "search_projector_enabled": tenant_cfg.projectors.search_projector_enabled,
                "semantic_projector_enabled": tenant_cfg.projectors.semantic_projector_enabled,
                "embeddings_projector_disabled": tenant_cfg.projectors.embeddings_projector_disabled,
                "render_shadow_enabled": tenant_cfg.projectors.render_shadow_enabled,
                "host_render_enabled": tenant_cfg.projectors.host_render_enabled,
                "render_reclaim_enabled": tenant_cfg.projectors.render_reclaim_enabled,
                "titles_reconciler_enabled": tenant_cfg.projectors.titles_reconciler_enabled,
                "ai_titles_enabled": tenant_cfg.projectors.ai_titles_enabled,
                "title_model": tenant_cfg.projectors.title_model,
                "openrouter_api_key": redact_opt(&tenant_cfg.projectors.openrouter_api_key),
                "control_plane_url": redact_url_opt(&tenant_cfg.projectors.control_plane_url),
                "control_plane_internal_secret": redact_opt(&tenant_cfg.projectors.control_plane_internal_secret),
                "apns_enabled": tenant_cfg.projectors.apns_enabled,
                "apns_key_path": tenant_cfg.projectors.apns_key_path,
                "apns_private_key_p8": redact_opt(&tenant_cfg.projectors.apns_private_key_p8),
                "apns_key_id": tenant_cfg.projectors.apns_key_id,
                "apns_team_id": tenant_cfg.projectors.apns_team_id,
                "apns_bundle_id": tenant_cfg.projectors.apns_bundle_id,
                "apns_use_sandbox": tenant_cfg.projectors.apns_use_sandbox,
            },
            "utility": {
                "environment": tenant_cfg.utility.environment,
                "testing": tenant_cfg.utility.testing,
                "single_tenant": tenant_cfg.utility.single_tenant,
                "app_mode": tenant_cfg.utility.app_mode,
                "demo_mode": tenant_cfg.utility.demo_mode,
                "app_public_url": tenant_cfg.utility.app_public_url,
                "public_site_url": tenant_cfg.utility.public_site_url,
                "public_api_url": tenant_cfg.utility.public_api_url,
                "control_plane_url": redact_url_opt(&tenant_cfg.utility.control_plane_url),
                "instance_id": tenant_cfg.utility.instance_id,
                "canary_token": redact_opt(&tenant_cfg.utility.canary_token),
                "metrics_token": redact_opt(&tenant_cfg.utility.metrics_token),
            },
        },
    })
}

fn cmd_config_show(args: ConfigShowArgs) -> Result<()> {
    let data_dir = resolve_effective_data_dir(args.data_dir);
    let db_path = resolve_cli_database_path(args.database, None, &data_dir)?;
    let objects_root = resolve_objects_root_path(args.objects_root, Some(&db_path), &data_dir);
    let search_db = env_nonempty("LONGHOUSE_SEARCH_DATABASE")
        .map(PathBuf::from)
        .or_else(|| {
            db_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.join("search.db"))
        });

    let host_cfg = HostContextConfig::from_env();
    let mut tenant_cfg = TenantConfig::from_cli_and_env(
        Some(db_path),
        None,
        None,
        search_db,
        env_nonempty("LONGHOUSE_SEARCHD_SOCKET").map(PathBuf::from),
        Some(objects_root),
        env_nonempty("LONGHOUSE_RUNTIME_BOOT_ID"),
        AuthConfig {
            auth_disabled: env_is_truthy("AUTH_DISABLED"),
            jwt_secret: env_nonempty("JWT_SECRET"),
            default_owner_id: env_nonempty("LONGHOUSE_OWNER_ID")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(1),
            control_plane_auth: false,
        },
    )?;
    tenant_cfg.data_dir = data_dir;
    if let CatalogConfig::InProcess {
        ref mut embedding_projector_id,
        ..
    } = tenant_cfg.catalog
    {
        *embedding_projector_id = Some(host_cfg.embedder.projector_id.clone());
    }

    let payload = redacted_config_json(&host_cfg, &tenant_cfg);
    if args.json {
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("{}", serde_json::to_string_pretty(&payload)?);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// (g) `migrate`
// ---------------------------------------------------------------------------

fn cmd_migrate(args: MigrateArgs) -> Result<()> {
    let data_dir = resolve_effective_data_dir(args.data_dir);
    let db_path =
        resolve_cli_database_path(args.database, args.database_url.as_deref(), &data_dir)?;
    if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("create parent dir {}", parent.display()))?;
    }

    let init = initialize_catalog_schema(&db_path)
        .map_err(|err| anyhow!("catalog migration failed on {}: {err:?}", db_path.display()))?;

    let payload = json!({
        "database": db_path,
        "catalog_id": init.catalog_id,
        "schema_version": init.schema_version,
        "schema_generation": CATALOG_SCHEMA_GENERATION,
        "commit_seq": init.commit_seq,
        "created_fresh": init.created_fresh,
        "migrated_from_version": init.migrated_from_version,
        "added_columns": init.added_columns,
    });

    if args.json {
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!(
            "Catalog schema ready: {} (v{}, generation={}, commit_seq={}, fresh={})",
            db_path.display(),
            init.schema_version,
            CATALOG_SCHEMA_GENERATION,
            init.commit_seq,
            init.created_fresh,
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// (h) `db` subcommands
// ---------------------------------------------------------------------------

pub(crate) fn run_sqlite_check() -> Result<String> {
    let ver_num = rusqlite::version_number();
    let major = ver_num / 1_000_000;
    let minor = (ver_num / 1_000) % 1_000;
    let patch = ver_num % 1_000;
    let ver_str = rusqlite::version();

    if (major, minor, patch) < MIN_SQLITE_VERSION {
        anyhow::bail!(
            "SQLite version {ver_str} is below required minimum {}.{}.{}",
            MIN_SQLITE_VERSION.0,
            MIN_SQLITE_VERSION.1,
            MIN_SQLITE_VERSION.2
        );
    }

    let conn = Connection::open_in_memory().context("open in-memory SQLite connection")?;
    conn.execute(
        "CREATE VIRTUAL TABLE t USING fts5(x, content='', contentless_delete=1)",
        [],
    )
    .context("FTS5 contentless_delete=1 check failed")?;
    let _dbstat_count: i64 = conn
        .query_row("SELECT count(*) FROM dbstat", [], |row| row.get(0))
        .context("dbstat virtual table check failed")?;

    Ok(format!(
        "SQLite {ver_str} OK: FTS5 contentless_delete + dbstat available"
    ))
}

fn cmd_db_sqlite_check() -> Result<()> {
    let msg = run_sqlite_check()?;
    println!("{msg}");
    Ok(())
}

fn query_pragma_lines(conn: &Connection, pragma: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(pragma)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn table_row_count(conn: &Connection, table: &str) -> Option<i64> {
    let exists: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |row| row.get(0),
        )
        .ok()?;
    if exists == 0 {
        return None;
    }
    let sql = format!("SELECT count(*) FROM \"{table}\"");
    conn.query_row(&sql, [], |row| row.get(0)).ok()
}

pub(crate) fn run_db_doctor(db_path: &Path) -> Result<Value> {
    if !db_path.is_file() {
        anyhow::bail!("catalog database does not exist: {}", db_path.display());
    }
    let db_bytes = fs::metadata(db_path)?.len();
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let wal_bytes = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);

    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open SQLite read-only {}", db_path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;

    let quick_check = query_pragma_lines(&conn, "PRAGMA quick_check")?;
    let integrity_check = query_pragma_lines(&conn, "PRAGMA integrity_check")?;
    let quick_ok = quick_check.len() == 1 && quick_check[0] == "ok";
    let integrity_ok = integrity_check.len() == 1 && integrity_check[0] == "ok";

    let meta = read_observed_catalog_meta(&conn).ok();
    let commit_seq = read_catalog_commit_seq(&conn);
    let mut counts = Map::new();
    for table in [
        "sessions",
        "users",
        "device_tokens",
        "raw_objects",
        "render_objects",
        "media_objects",
    ] {
        if let Some(n) = table_row_count(&conn, table) {
            counts.insert(table.to_string(), json!(n));
        }
    }

    Ok(json!({
        "ok": quick_ok && integrity_ok,
        "database": db_path,
        "db_bytes": db_bytes,
        "wal_bytes": wal_bytes,
        "quick_check": quick_check,
        "integrity_check": integrity_check,
        "schema_version": meta.as_ref().map(|m| m.meta_schema_version),
        "user_version": meta.as_ref().map(|m| m.user_version),
        "schema_generation": CATALOG_SCHEMA_GENERATION,
        "catalog_id": meta.as_ref().map(|m| m.catalog_id.clone()),
        "commit_seq": commit_seq,
        "table_counts": counts,
    }))
}

fn cmd_db_doctor(args: DbDoctorArgs) -> Result<()> {
    let data_dir = resolve_effective_data_dir(args.data_dir);
    let db_path = resolve_cli_database_path(args.database, None, &data_dir)?;
    let report = run_db_doctor(&db_path)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("Database: {}", db_path.display());
        println!("  ok:                {}", report["ok"]);
        println!("  db_bytes:          {}", report["db_bytes"]);
        println!("  wal_bytes:         {}", report["wal_bytes"]);
        println!(
            "  schema:            v{} ({})",
            report["schema_version"], report["schema_generation"]
        );
        println!("  quick_check:       {}", report["quick_check"]);
        println!("  integrity_check:   {}", report["integrity_check"]);
        if let Some(counts) = report.get("table_counts").and_then(Value::as_object) {
            println!("  table_counts:");
            for (k, v) in counts {
                println!("    {k}: {v}");
            }
        }
    }
    if report.get("ok").and_then(Value::as_bool) != Some(true) {
        anyhow::bail!(
            "SQLite integrity verification failed for {}",
            db_path.display()
        );
    }
    Ok(())
}

fn cmd_db_backup(args: DbBackupArgs) -> Result<()> {
    let data_dir = resolve_effective_data_dir(args.data_dir);
    let db_path = resolve_cli_database_path(args.database, None, &data_dir)?;
    let receipt = create_sqlite_snapshot(&db_path, &args.dest).map_err(|err| {
        anyhow!(
            "backup failed ({} -> {}): {err:?}",
            db_path.display(),
            args.dest.display()
        )
    })?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&receipt)?);
    } else {
        println!(
            "Backup created: {} (bytes={}, sha256={}, schema=v{}, commit_seq={})",
            receipt.snapshot_path.display(),
            receipt.byte_size,
            receipt.sha256,
            receipt.schema_version,
            receipt.commit_seq,
        );
    }
    Ok(())
}

fn cmd_db_verify(args: DbVerifyArgs) -> Result<()> {
    let receipt =
        verify_sqlite_snapshot(&args.path, args.expected_sha256.as_deref()).map_err(|err| {
            anyhow!(
                "backup verification failed for {}: {err:?}",
                args.path.display()
            )
        })?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&receipt)?);
    } else {
        println!(
            "Backup verified: {} (bytes={}, sha256={}, schema=v{}, commit_seq={})",
            receipt.snapshot_path.display(),
            receipt.byte_size,
            receipt.sha256,
            receipt.schema_version,
            receipt.commit_seq,
        );
    }
    Ok(())
}

fn cmd_db_optimize(args: DbOptimizeArgs) -> Result<()> {
    let data_dir = resolve_effective_data_dir(args.data_dir);
    let db_path = resolve_cli_database_path(args.database, None, &data_dir)?;
    if !db_path.is_file() {
        anyhow::bail!("catalog database does not exist: {}", db_path.display());
    }
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open SQLite read-write {}", db_path.display()))?;
    conn.busy_timeout(Duration::from_secs(30))?;
    conn.execute_batch("PRAGMA optimize;")?;
    let (busy, log_frames, checkpointed): (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;

    let payload = json!({
        "ok": busy == 0,
        "database": db_path,
        "wal_checkpoint": {
            "busy": busy,
            "log_frames": log_frames,
            "checkpointed_frames": checkpointed,
        },
    });
    if args.json {
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!(
            "Optimized {}: wal_checkpoint(TRUNCATE) busy={} log={} checkpointed={}",
            db_path.display(),
            busy,
            log_frames,
            checkpointed,
        );
    }
    Ok(())
}

fn open_maintenance_tenant(
    database: Option<PathBuf>,
    objects_root: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    enable_render_shadow: bool,
    min_age_days: Option<i64>,
) -> Result<(Arc<HostContext>, TenantContext, PathBuf, PathBuf)> {
    let resolved_data_dir = resolve_effective_data_dir(data_dir);
    let db_path = resolve_cli_database_path(database, None, &resolved_data_dir)?;
    let resolved_objects_root =
        resolve_objects_root_path(objects_root, Some(&db_path), &resolved_data_dir);
    if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }

    let host = Arc::new(HostContext::from_env()?);
    let mut tenant_cfg = TenantConfig::from_cli_and_env(
        Some(db_path.clone()),
        None,
        None,
        None,
        None,
        Some(resolved_objects_root.clone()),
        None,
        AuthConfig {
            auth_disabled: true,
            jwt_secret: None,
            default_owner_id: 1,
            control_plane_auth: false,
        },
    )?;
    tenant_cfg.data_dir = resolved_data_dir;
    tenant_cfg.search = SearchConfig::Disabled;
    if let CatalogConfig::InProcess {
        ref mut embedding_projector_id,
        ..
    } = tenant_cfg.catalog
    {
        *embedding_projector_id = Some(host.embedder.projector_id().to_string());
    }
    if enable_render_shadow {
        tenant_cfg.projectors.render_shadow_enabled = true;
        tenant_cfg.projectors.host_render_enabled = true;
    }
    if let Some(days) = min_age_days {
        tenant_cfg.projectors.render_reclaim_min_age_days = days.clamp(1, 365);
    }
    let tenant = TenantContext::open(Arc::clone(&host), tenant_cfg)?;
    Ok((host, tenant, db_path, resolved_objects_root))
}

async fn cmd_db_reclaim_retired_render(args: DbReclaimRetiredRenderArgs) -> Result<()> {
    let (host, tenant, _db_path, _objects_root) = open_maintenance_tenant(
        args.database,
        args.objects_root,
        args.data_dir,
        false,
        args.min_age_days,
    )?;
    let state = tenant.app_state();
    let result = step_render_reclaim_once(&state).await;
    tenant.shutdown();
    host.embedder.shutdown();
    host.normalizer.shutdown();
    let val = result?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

async fn cmd_db_host_rebuild(args: DbHostRebuildArgs) -> Result<()> {
    let (host, tenant, db_path, objects_root) =
        open_maintenance_tenant(args.database, args.objects_root, args.data_dir, true, None)?;
    let state = tenant.app_state();
    let normalizer_available = state.host.normalizer.is_available();
    let max_passes = args.limit.unwrap_or(250).max(1);
    let mut backoff: HashMap<String, Instant> = HashMap::new();
    let mut passes = 0usize;
    let mut sessions_processed = 0usize;

    if normalizer_available {
        while passes < max_passes {
            let count = step_render_shadow_once(&state, &mut backoff).await?;
            passes += 1;
            sessions_processed += count;
            if count == 0 {
                break;
            }
        }
    }

    let summary = json!({
        "database": db_path,
        "objects_root": objects_root,
        "normalizer_available": normalizer_available,
        "passes": passes,
        "sessions_processed": sessions_processed,
        "backed_off": backoff.len(),
    });

    tenant.shutdown();
    host.embedder.shutdown();
    host.normalizer.shutdown();
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

// ---------------------------------------------------------------------------
// (i) `onboard`
// ---------------------------------------------------------------------------

fn cmd_onboard(args: OnboardArgs) -> Result<()> {
    let data_dir = resolve_effective_data_dir(args.data_dir);
    fs::create_dir_all(&data_dir)
        .with_context(|| format!("create data dir {}", data_dir.display()))?;
    let objects_root = data_dir.join("objects-v2");
    fs::create_dir_all(&objects_root)
        .with_context(|| format!("create objects dir {}", objects_root.display()))?;

    let db_path = data_dir.join("longhouse.db");
    let init = initialize_catalog_schema(&db_path)
        .map_err(|err| anyhow!("initialize catalog schema failed: {err:?}"))?;

    let config_path = data_dir.join("server.json");
    let config_created = if !config_path.exists() {
        let minimal = json!({
            "topology": args.topology,
            "data_dir": data_dir,
            "database": db_path,
            "objects_root": objects_root,
            "created_at": Utc::now().to_rfc3339(),
        });
        fs::write(&config_path, serde_json::to_vec_pretty(&minimal)?)
            .with_context(|| format!("write {}", config_path.display()))?;
        true
    } else {
        false
    };

    let payload = json!({
        "topology": args.topology,
        "non_interactive": args.non_interactive,
        "data_dir": data_dir,
        "config_path": config_path,
        "config_created": config_created,
        "database": db_path,
        "objects_root": objects_root,
        "schema_version": init.schema_version,
        "schema_generation": CATALOG_SCHEMA_GENERATION,
        "created_fresh_db": init.created_fresh,
    });

    if args.json {
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!(
            "Longhouse Runtime Host initialized (topology={})",
            args.topology
        );
        println!("  data_dir:     {}", data_dir.display());
        println!(
            "  config:       {} ({})",
            config_path.display(),
            if config_created {
                "created"
            } else {
                "existing"
            }
        );
        println!(
            "  database:     {} (schema v{})",
            db_path.display(),
            init.schema_version
        );
        println!("  objects_root: {}", objects_root.display());
        println!(
            "Start with: longhouse-server serve --data-dir {}",
            data_dir.display()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// (j) `archive` (`status` / `reclaim`)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ObjectBucketStats {
    pub files: u64,
    pub bytes: u64,
}

fn scan_dir_files(root: &Path) -> ObjectBucketStats {
    let mut stats = ObjectBucketStats::default();
    if !root.is_dir() {
        return stats;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.file_type().is_dir() {
                stack.push(path);
            } else if meta.file_type().is_file() {
                stats.files = stats.files.saturating_add(1);
                stats.bytes = stats.bytes.saturating_add(meta.len());
            }
        }
    }
    stats
}

pub(crate) fn inspect_archive_objects(objects_root: &Path) -> Value {
    let raw = scan_dir_files(&objects_root.join("raw"));
    let render = scan_dir_files(&objects_root.join("render"));
    let media = scan_dir_files(&objects_root.join("media"));
    // Pack files contain several kinds of history. Charge their physical
    // size once, independently of how many catalog entries they satisfy.
    let packed = scan_dir_files(&objects_root.join("pack-v1"));
    let total_files = raw.files + render.files + media.files + packed.files;
    let total_bytes = raw.bytes + render.bytes + media.bytes + packed.bytes;
    json!({
        "objects_root": objects_root,
        "exists": objects_root.is_dir(),
        "raw": { "files": raw.files, "bytes": raw.bytes },
        "render": { "files": render.files, "bytes": render.bytes },
        "media": { "files": media.files, "bytes": media.bytes },
        "packed": { "files": packed.files, "bytes": packed.bytes },
        "total_files": total_files,
        "total_bytes": total_bytes,
    })
}

fn cmd_archive_status(args: ArchiveStatusArgs) -> Result<()> {
    let data_dir = resolve_effective_data_dir(args.data_dir);
    let db_path = resolve_cli_database_path(args.database, None, &data_dir)?;
    let objects_root = resolve_objects_root_path(args.objects_root, Some(&db_path), &data_dir);
    let report = inspect_archive_objects(&objects_root);
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("Archive objects root: {}", objects_root.display());
        println!(
            "  raw:    {} files ({} bytes)",
            report["raw"]["files"], report["raw"]["bytes"]
        );
        println!(
            "  render: {} files ({} bytes)",
            report["render"]["files"], report["render"]["bytes"]
        );
        println!(
            "  media:  {} files ({} bytes)",
            report["media"]["files"], report["media"]["bytes"]
        );
        println!(
            "  packed: {} files ({} bytes)",
            report["packed"]["files"], report["packed"]["bytes"]
        );
        println!(
            "  total:  {} files ({} bytes)",
            report["total_files"], report["total_bytes"]
        );
    }
    Ok(())
}

async fn cmd_archive_reclaim(args: ArchiveReclaimArgs) -> Result<()> {
    cmd_db_reclaim_retired_render(DbReclaimRetiredRenderArgs {
        database: args.database,
        objects_root: args.objects_root,
        data_dir: args.data_dir,
        min_age_days: args.min_age_days,
    })
    .await
}

// ---------------------------------------------------------------------------
// (k) `storage-migrate status`
// ---------------------------------------------------------------------------

fn cmd_storage_migrate_status(args: StorageMigrateStatusArgs) -> Result<()> {
    let data_dir = resolve_effective_data_dir(args.data_dir);
    let db_path = resolve_cli_database_path(args.database, None, &data_dir)?;
    let objects_root = resolve_objects_root_path(args.objects_root, Some(&db_path), &data_dir);

    let archive = inspect_archive_objects(&objects_root);
    let mut db_counts = Map::new();
    let mut schema_version: Option<i64> = None;
    let mut catalog_id: Option<String> = None;
    let mut commit_seq: Option<i64> = None;

    if db_path.is_file() {
        if let Ok(conn) = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            let _ = conn.busy_timeout(Duration::from_secs(2));
            if let Ok(meta) = read_observed_catalog_meta(&conn) {
                schema_version = Some(meta.meta_schema_version);
                catalog_id = Some(meta.catalog_id);
            }
            commit_seq = read_catalog_commit_seq(&conn);
            for table in [
                "sessions",
                "source_epochs",
                "raw_objects",
                "render_generations",
                "render_objects",
                "media_objects",
                "legacy_migration_runs",
            ] {
                if let Some(n) = table_row_count(&conn, table) {
                    db_counts.insert(table.to_string(), json!(n));
                }
            }
        }
    }

    let payload = json!({
        "database": db_path,
        "database_exists": db_path.is_file(),
        "catalog_id": catalog_id,
        "schema_version": schema_version,
        "expected_schema_version": CATALOG_SCHEMA_VERSION,
        "schema_generation": CATALOG_SCHEMA_GENERATION,
        "commit_seq": commit_seq,
        "catalog_counts": db_counts,
        "object_store": archive,
    });

    if args.json {
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("Storage-v2 status: {}", db_path.display());
        println!(
            "  schema:       {} (expected v{}, generation={})",
            schema_version
                .map(|v| format!("v{v}"))
                .unwrap_or_else(|| "uninitialized".to_string()),
            CATALOG_SCHEMA_VERSION,
            CATALOG_SCHEMA_GENERATION,
        );
        println!(
            "  object_store: {} files ({} bytes) at {}",
            archive["total_files"],
            archive["total_bytes"],
            objects_root.display(),
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_auth::verify_pbkdf2_sha256;

    #[test]
    fn cli_defaults_to_serve_when_invoked_without_subcommand() {
        let cli = Cli::try_parse_from([
            "longhouse-runtime",
            "--bind",
            "127.0.0.1:8088",
            "--database",
            "/tmp/live.db",
            "--auth-disabled",
        ])
        .expect("backwards-compatible invocation parses");
        assert!(cli.command.is_none());
        assert_eq!(cli.serve.bind.as_deref(), Some("127.0.0.1:8088"));
        assert_eq!(cli.serve.database, Some(PathBuf::from("/tmp/live.db")));
        assert!(cli.serve.auth_disabled);
    }

    #[test]
    fn cli_parses_all_subcommands_cleanly() {
        let serve = Cli::try_parse_from([
            "longhouse-server",
            "serve",
            "--host",
            "0.0.0.0",
            "--port",
            "9001",
            "--demo-fresh",
        ])
        .unwrap();
        match serve.command {
            Some(Command::Serve(a)) => {
                assert_eq!(a.host, "0.0.0.0");
                assert_eq!(a.port, Some(9001));
                assert!(a.demo_fresh);
            }
            other => panic!("expected Serve, got {other:?}"),
        }

        let embedd = Cli::try_parse_from([
            "longhouse-server",
            "embedd",
            "--socket-path",
            "/tmp/embedd.sock",
            "--socket-mode",
            "0660",
            "--model-dir",
            "/tmp/models",
        ])
        .unwrap();
        match embedd.command {
            Some(Command::Embedd(a)) => {
                assert_eq!(a.socket_path, Some(PathBuf::from("/tmp/embedd.sock")));
                assert_eq!(a.socket_mode, "0660");
                assert_eq!(a.model_dir, Some(PathBuf::from("/tmp/models")));
            }
            other => panic!("expected Embedd, got {other:?}"),
        }

        assert!(matches!(
            Cli::try_parse_from(["longhouse-server", "version", "--json"])
                .unwrap()
                .command,
            Some(Command::Version(VersionArgs { json: true }))
        ));
        assert!(matches!(
            Cli::try_parse_from(["longhouse-server", "db", "sqlite-check"])
                .unwrap()
                .command,
            Some(Command::Db(DbArgs {
                command: DbCommand::SqliteCheck
            }))
        ));
        assert!(matches!(
            Cli::try_parse_from(["longhouse-server", "config", "show", "--json"])
                .unwrap()
                .command,
            Some(Command::Config(ConfigArgs {
                command: ConfigCommand::Show(ConfigShowArgs { json: true, .. })
            }))
        ));
        assert!(matches!(
            Cli::try_parse_from(["longhouse-server", "archive", "status", "--json"])
                .unwrap()
                .command,
            Some(Command::Archive(ArchiveArgs {
                command: ArchiveCommand::Status(ArchiveStatusArgs { json: true, .. })
            }))
        ));
        assert!(matches!(
            Cli::try_parse_from(["longhouse-server", "storage-migrate", "status", "--json"])
                .unwrap()
                .command,
            Some(Command::StorageMigrate(StorageMigrateArgs {
                command: StorageMigrateCommand::Status(StorageMigrateStatusArgs { json: true, .. })
            }))
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "longhouse-server",
                "onboard",
                "--topology",
                "local",
                "--non-interactive"
            ])
            .unwrap()
            .command,
            Some(Command::Onboard(OnboardArgs {
                non_interactive: true,
                ..
            }))
        ));
    }

    #[test]
    fn parse_sqlite_database_url_handles_relative_absolute_and_query() {
        assert_eq!(
            parse_sqlite_database_url("sqlite:////var/data/longhouse.db").unwrap(),
            PathBuf::from("/var/data/longhouse.db")
        );
        assert_eq!(
            parse_sqlite_database_url("sqlite:///data/longhouse.db?timeout=30").unwrap(),
            PathBuf::from("data/longhouse.db")
        );
        assert_eq!(
            parse_sqlite_database_url("sqlite+pysqlite:////tmp/test.db").unwrap(),
            PathBuf::from("/tmp/test.db")
        );
        assert!(parse_sqlite_database_url("sqlite:///:memory:").is_err());
        assert!(parse_sqlite_database_url("postgresql://localhost/db").is_err());
    }

    #[test]
    fn resolve_bind_addr_prefers_explicit_bind_over_host_port() {
        let a = resolve_bind_addr(Some("0.0.0.0:9999"), "127.0.0.1", Some(8080), 8080).unwrap();
        assert_eq!(a, "0.0.0.0:9999".parse::<SocketAddr>().unwrap());

        let b = resolve_bind_addr(None, "127.0.0.1", None, 8080).unwrap();
        assert_eq!(b, "127.0.0.1:8080".parse::<SocketAddr>().unwrap());

        let c = resolve_bind_addr(Some(""), "localhost", Some(8123), 8080).unwrap();
        assert_eq!(c, "127.0.0.1:8123".parse::<SocketAddr>().unwrap());

        let d = resolve_bind_addr(None, "::1", Some(8088), 8080).unwrap();
        assert_eq!(d, "[::1]:8088".parse::<SocketAddr>().unwrap());
    }

    #[test]
    fn resolve_serve_database_path_precedence() {
        let data_dir = Path::new("/tmp/lh-data");
        // Explicit --database wins
        assert_eq!(
            resolve_serve_database_path(
                Some(PathBuf::from("/custom/a.db")),
                Some(Path::new("/tmp/cat.sock")),
                Some("sqlite:////env/b.db"),
                data_dir,
                false,
            )
            .unwrap(),
            Some(PathBuf::from("/custom/a.db"))
        );
        // --catalog-socket keeps UDS mode (returns None)
        assert_eq!(
            resolve_serve_database_path(
                None,
                Some(Path::new("/tmp/cat.sock")),
                Some("sqlite:////env/b.db"),
                data_dir,
                false,
            )
            .unwrap(),
            None
        );
        // DATABASE_URL used when --database & --catalog-socket are unset
        assert_eq!(
            resolve_serve_database_path(None, None, Some("sqlite:////env/b.db"), data_dir, false,)
                .unwrap(),
            Some(PathBuf::from("/env/b.db"))
        );
        // Falls back to <data_dir>/longhouse.db
        assert_eq!(
            resolve_serve_database_path(None, None, None, data_dir, false).unwrap(),
            Some(PathBuf::from("/tmp/lh-data/longhouse.db"))
        );
        // Demo mode defaults to <data_dir>/demo.db
        assert_eq!(
            resolve_serve_database_path(None, None, None, data_dir, true).unwrap(),
            Some(PathBuf::from("/tmp/lh-data/demo.db"))
        );
    }

    #[test]
    fn resolve_serve_database_path_prefers_existing_live_catalog_sibling() {
        let dir = std::env::temp_dir().join(format!(
            "longhouse-cli-live-catalog-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("longhouse.db");
        let live = dir.join("longhouse-live.db");
        fs::write(&archive, b"archive").unwrap();

        assert_eq!(
            resolve_serve_database_path(
                None,
                None,
                Some("sqlite:////tmp/missing/longhouse.db"),
                &dir,
                false,
            )
            .unwrap(),
            Some(PathBuf::from("/tmp/missing/longhouse.db"))
        );
        fs::write(&live, b"live").unwrap();
        assert_eq!(
            resolve_serve_database_path(
                None,
                None,
                Some(&format!("sqlite:///{}", archive.display())),
                &dir,
                false,
            )
            .unwrap(),
            Some(live.clone())
        );
        assert_eq!(
            resolve_serve_database_path(None, None, None, &dir, false).unwrap(),
            Some(live)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_tenant_owner_resolution_matches_python_precedence() {
        let cfg = SingleTenantStartupConfig {
            single_tenant: true,
            testing: false,
            owner_email_env: None,
            password_auth_configured: false,
        };
        assert_eq!(
            cfg.resolve_owner_bootstrap(true).unwrap(),
            Some((OSS_DEFAULT_EMAIL.to_string(), "local", Some("local-user-1")))
        );
        assert!(cfg.resolve_owner_bootstrap(false).is_err());

        let pw_cfg = SingleTenantStartupConfig {
            single_tenant: true,
            testing: false,
            owner_email_env: None,
            password_auth_configured: true,
        };
        assert_eq!(
            pw_cfg.resolve_owner_bootstrap(false).unwrap(),
            Some((PASSWORD_AUTH_DEFAULT_EMAIL.to_string(), "local", None))
        );

        let hosted_cfg = SingleTenantStartupConfig {
            single_tenant: true,
            testing: false,
            owner_email_env: Some("owner@example.com".to_string()),
            password_auth_configured: false,
        };
        assert_eq!(
            hosted_cfg.resolve_owner_bootstrap(false).unwrap(),
            Some(("owner@example.com".to_string(), "google", None))
        );
    }

    #[test]
    fn sqlite_check_passes_bundled_version_fts5_and_dbstat() {
        let msg = run_sqlite_check().expect("bundled SQLite check should pass");
        assert!(msg.contains("OK: FTS5 contentless_delete + dbstat available"));
    }

    #[test]
    fn pbkdf2_hash_roundtrips_with_verify() {
        let sample_pw = ["correct", "horse", "battery", "staple"].join("-");
        let hashed = hash_pbkdf2_sha256(&sample_pw, 1_000).expect("hash succeeds");
        assert!(hashed.starts_with("pbkdf2_sha256$1000$"));
        assert_eq!(verify_pbkdf2_sha256(&sample_pw, &hashed), Ok(true));
        assert_eq!(verify_pbkdf2_sha256("wrong-value", &hashed), Ok(false));
    }

    #[test]
    fn version_json_matches_build_identity_script_contract() {
        let info = BuildInfo {
            version: "0.1.88".to_string(),
            commit: "abcdef1234567890abcdef1234567890abcdef12".to_string(),
            commit_short: "abcdef12".to_string(),
            dirty: false,
            built_at: "2026-12-14T00:00:00Z".to_string(),
            channel: "main".to_string(),
        };
        let payload = version_json_payload(&info);
        assert_eq!(payload["installed_version"], "0.1.88+abcdef12");
        assert_eq!(payload["build"]["commit"], info.commit);
        assert_eq!(payload["build"]["version"], info.version);
    }

    #[test]
    fn local_jwt_secret_is_created_once_owner_only_and_reused() {
        let dir = std::env::temp_dir().join(format!(
            "longhouse-cli-jwt-secret-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let first = load_or_create_local_jwt_secret(&dir).unwrap();
        assert_eq!(first.len(), 64);
        assert_eq!(load_or_create_local_jwt_secret(&dir).unwrap(), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join(LOCAL_JWT_SECRET_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        fs::write(dir.join(LOCAL_JWT_SECRET_FILE), "short").unwrap();
        assert!(load_or_create_local_jwt_secret(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_show_redacts_all_secrets() {
        let secret_val = ["unit", "test", "secret", "value"].join("-");
        let host_cfg = HostContextConfig {
            build_info: BuildInfo {
                version: "0.1.88".to_string(),
                commit: "unknown".to_string(),
                commit_short: "unknown".to_string(),
                dirty: false,
                built_at: "unknown".to_string(),
                channel: "dev".to_string(),
            },
            frontend_dist_dir: None,
            static_dir: None,
            normalizer: crate::normalizer_pool::NormalizerPoolConfig::default(),
            embedder: EmbedderConfig::default(),
        };
        let mut tenant_cfg = TenantConfig {
            shares_process: false,
            tenant_id: "local".to_string(),
            stored_bytes_ceiling: 0,
            catalog: CatalogConfig::InProcess {
                database_path: PathBuf::from("/tmp/longhouse.db"),
                runtime_boot_id: None,
                embedding_projector_id: Some("embeddings-test".to_string()),
                writer_max_depth: 64,
                writer_derived_max_depth: 16,
                e2e_reset_enabled: false,
            },
            search: SearchConfig::Disabled,
            objects_root: PathBuf::from("/tmp/objects-v2"),
            data_dir: PathBuf::from("/tmp"),
            auth: AuthConfig {
                auth_disabled: false,
                jwt_secret: Some(secret_val.clone()),
                default_owner_id: 1,
                control_plane_auth: false,
            },
            agents_rate_limit_max_requests: 600,
            default_list_days_back: 14,
            internal_api_secret: Some(secret_val.clone()),
            public_origin_configured: false,
            projectors: projectors::ProjectorsConfig::default(),
            utility: crate::routes_utility::UtilityConfig::default(),
            auth_runtime: crate::routes_auth::AuthRuntimeConfig::default(),
            frontend: crate::routes_frontend::FrontendConfig::default(),
            storage: crate::routes_storage::StorageConfig::default(),
            client_ws_hub: crate::routes_streams::ClientWsHubConfig::default(),
        };
        tenant_cfg.projectors.openrouter_api_key = Some(secret_val.clone());
        tenant_cfg.projectors.control_plane_internal_secret = Some(secret_val.clone());
        tenant_cfg.projectors.apns_private_key_p8 = Some(secret_val.clone());
        tenant_cfg.utility.canary_token = Some(secret_val.clone());
        tenant_cfg.utility.metrics_token = Some(secret_val.clone());
        tenant_cfg.projectors.control_plane_url = Some(format!(
            "https://user:{secret_val}@cp.example.com/internal/{secret_val}?key={secret_val}"
        ));

        let rendered =
            serde_json::to_string(&redacted_config_json(&host_cfg, &tenant_cfg)).unwrap();
        assert!(
            !rendered.contains(&secret_val),
            "secret leaked into config show"
        );
        assert!(rendered.contains("<redacted>"));
        assert_eq!(
            redact_url_opt(&Some("https://user:pw@example.com/secret/path?q=1".into())),
            json!("https://<redacted>@example.com/<redacted>")
        );
        assert_eq!(
            redact_url_opt(&Some("https://example.com/webhook/token123".into())),
            json!("https://example.com/<redacted>")
        );
        assert_eq!(
            redact_url_opt(&Some("https://example.com/".into())),
            json!("https://example.com/")
        );
    }

    #[test]
    fn db_migrate_doctor_backup_verify_and_archive_status_roundtrip() {
        let tmp =
            std::env::temp_dir().join(format!("longhouse-cli-db-test-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("longhouse.db");
        let backup_path = tmp.join("backup.db");

        let init = initialize_catalog_schema(&db_path).expect("migrate succeeds");
        assert_eq!(init.schema_version, CATALOG_SCHEMA_VERSION);

        let doc = run_db_doctor(&db_path).expect("doctor succeeds");
        assert_eq!(doc["ok"], true);
        assert_eq!(doc["schema_version"], CATALOG_SCHEMA_VERSION);
        assert_eq!(doc["schema_generation"], CATALOG_SCHEMA_GENERATION);

        let receipt = create_sqlite_snapshot(&db_path, &backup_path).expect("backup succeeds");
        let verified =
            verify_sqlite_snapshot(&backup_path, Some(&receipt.sha256)).expect("verify succeeds");
        assert_eq!(verified.sha256, receipt.sha256);

        let objects_root = tmp.join("objects-v2");
        fs::create_dir_all(objects_root.join("raw/v2/aa")).unwrap();
        fs::write(objects_root.join("raw/v2/aa/test.zst"), b"12345").unwrap();
        let arch = inspect_archive_objects(&objects_root);
        assert_eq!(arch["raw"]["files"], 1);
        assert_eq!(arch["raw"]["bytes"], 5);
        assert_eq!(arch["total_files"], 1);
        fs::create_dir_all(objects_root.join("pack-v1")).unwrap();
        fs::write(objects_root.join("pack-v1/source.db"), b"123").unwrap();
        let combined = inspect_archive_objects(&objects_root);
        assert_eq!(combined["packed"]["bytes"], 3);
        assert_eq!(combined["total_files"], 2);
        assert_eq!(combined["total_bytes"], 8);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn unlink_existing_socket_safely_refuses_regular_file() {
        let tmp = std::env::temp_dir().join(format!(
            "longhouse-cli-sock-test-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let regular = tmp.join("not-a-socket");
        fs::write(&regular, b"keep-me").unwrap();
        let err = unlink_existing_socket_safely(&regular).unwrap_err();
        assert!(err.to_string().contains("non-socket"));
        assert!(regular.exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn demo_session_seeding_commits_visible_sessions() {
        let tmp = std::env::temp_dir().join(format!(
            "longhouse-cli-demo-test-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("demo.db");
        let search_db = tmp.join("search.db");
        let objects_root = tmp.join("objects-v2");
        fs::create_dir_all(&objects_root).unwrap();

        let host = Arc::new(HostContext::from_env().unwrap());
        let tenant = TenantContext::open(
            Arc::clone(&host),
            TenantConfig {
                shares_process: false,
                tenant_id: "demo".to_string(),
                stored_bytes_ceiling: 0,
                catalog: CatalogConfig::InProcess {
                    database_path: db_path,
                    runtime_boot_id: Some("demo-boot".to_string()),
                    embedding_projector_id: Some(host.embedder.projector_id().to_string()),
                    writer_max_depth: 64,
                    writer_derived_max_depth: 16,
                    e2e_reset_enabled: false,
                },
                search: SearchConfig::InProcess {
                    database_path: search_db,
                    objects_root: objects_root.clone(),
                    e2e_reset_enabled: false,
                },
                objects_root,
                data_dir: tmp.clone(),
                auth: AuthConfig {
                    auth_disabled: true,
                    jwt_secret: None,
                    default_owner_id: 1,
                    control_plane_auth: false,
                },
                agents_rate_limit_max_requests: 600,
                default_list_days_back: 3650,
                internal_api_secret: None,
                public_origin_configured: false,
                projectors: projectors::ProjectorsConfig::default(),
                utility: crate::routes_utility::UtilityConfig::default(),
                auth_runtime: crate::routes_auth::AuthRuntimeConfig::default(),
                frontend: crate::routes_frontend::FrontendConfig::default(),
                storage: crate::routes_storage::StorageConfig::default(),
                client_ws_hub: crate::routes_streams::ClientWsHubConfig::default(),
            },
        )
        .unwrap();

        let state = tenant.app_state();
        state
            .catalog
            .call(
                "auth.single_tenant.ensure.v2",
                json!({
                    "email": OSS_DEFAULT_EMAIL,
                    "provider": "local",
                    "provider_user_id": "local-user-1",
                }),
            )
            .await
            .unwrap();

        let seeded = seed_demo_sessions_if_empty(&state, false).await.unwrap();
        assert_eq!(seeded, DEMO_SESSIONS.len());

        // Second call without force is a no-op because sessions already exist.
        let seeded_again = seed_demo_sessions_if_empty(&state, false).await.unwrap();
        assert_eq!(seeded_again, 0);

        let timeline = state
            .catalog
            .call(
                "session.timeline.list.v2",
                json!({
                    "project": Value::Null,
                    "provider": Value::Null,
                    "environment": Value::Null,
                    "include_test": false,
                    "hide_autonomous": true,
                    "include_automation": false,
                    "include_hidden": false,
                    "device_id": Value::Null,
                    "days_back": 3650,
                    "limit": 20,
                    "offset": 0,
                    "owner_id": 1,
                    "include_state_heads": true,
                }),
            )
            .await
            .unwrap();
        let rows = timeline["rows"].as_array().unwrap();
        assert_eq!(rows.len(), DEMO_SESSIONS.len());

        tenant.shutdown();
        host.embedder.shutdown();
        host.normalizer.shutdown();
        let _ = fs::remove_dir_all(&tmp);
    }
}
