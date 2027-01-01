//! Runtime Host side of the managed Helm launch transaction.
//!
//! Registration creates a durable `pending` launch. The provider launcher must
//! then either confirm that its provider/control driver reached ready, or abort
//! with the startup error. A provider exit after confirmation is ordinary Helm
//! lifecycle, not a launch abort.

use crate::request_id::TagRequest;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Debug)]
struct ManagedRegistrationHttpError {
    provider_name: String,
    status: reqwest::StatusCode,
    /// The Runtime Host's own reason, when it gave one. A refusal it explains
    /// ("managed session already has a current run") is diagnosable from the
    /// CLI; the status alone is not, and cost a long investigation on
    /// 2026-09-25 when every 409 read as a bare "Conflict".
    detail: Option<String>,
}

/// Bound and sanitize a Runtime Host refusal body.
///
/// The body is another process's error text: it may be a FastAPI `detail`
/// string, an object with `code`/`message`, or an HTML error page. Take the
/// useful part, keep it to one bounded line, and never let control characters
/// reach the terminal the user is reading.
const REGISTRATION_ERROR_BODY_LIMIT: usize = 2048;

fn registration_error_detail(body: &str) -> Option<String> {
    if body.trim().is_empty() {
        return None;
    }
    // Only the host's structured `detail` is surfaced. An arbitrary body may be
    // a proxy's HTML page or a stack of unrelated text, and echoing it would put
    // another process's words in the user's terminal on a single status line.
    let extracted = serde_json::from_str::<Value>(body).ok().and_then(|value| {
        let detail = value.get("detail")?;
        match detail {
            Value::String(text) => Some(text.clone()),
            other => other
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| Some(other.to_string())),
        }
    })?;
    let sanitized = extracted
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    let collapsed = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded = collapsed
        .chars()
        .take(REGISTRATION_ERROR_BODY_LIMIT)
        .collect::<String>();
    let trimmed = bounded.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

impl std::fmt::Display for ManagedRegistrationHttpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.detail.as_deref() {
            Some(detail) => write!(
                formatter,
                "managed {} launch failed: Runtime Host returned HTTP {}: {}",
                self.provider_name, self.status, detail
            ),
            None => write!(
                formatter,
                "managed {} launch failed: Runtime Host returned HTTP {}",
                self.provider_name, self.status
            ),
        }
    }
}

impl std::error::Error for ManagedRegistrationHttpError {}

/// What registering a launch is actually allowed to cost
/// (`server/zerg/catalogd/client.py::MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS`).
///
/// This is the budget that decides the outcome. catalogd abandons the call at
/// this bound, so the route fails regardless of what the HTTP layer permits and
/// a client deadline beyond it only waits longer for a failure that already
/// happened. The 45s in `request_timeout.py` is a runaway-request ceiling, not
/// a statement about how long this work takes.
///
/// It is emphatically not the expected latency either. The product budget for
/// this database is 250ms p95 with a 1s alert threshold
/// (`config/speed-slos.toml`), and the 10s here
/// exists to cover cold schema and first-write costs after a Runtime Host
/// restart. Steady-state seconds on this route are a defect to investigate, not
/// a number to design deadlines around.
pub const MANAGED_LAUNCH_CATALOG_BUDGET: Duration = Duration::from_secs(10);

/// Margin over the catalogd budget for transport and the host's own overhead.
/// Small on purpose: it covers the hop, not a slow database.
const REGISTRATION_TRANSPORT_MARGIN: Duration = Duration::from_secs(2);

/// Deadline for the attempt the user waits on before the provider TUI starts.
///
/// Short because a human is watching, but abandoning is not free: the Runtime
/// Host cannot cancel a synchronous catalogd call when its client walks away
/// (see `catalogd/server.py`, which documents the same trap for reads), so a
/// timed-out attempt keeps occupying the single writer. Shortening this does
/// not reduce load, it converts one slow launch into queued work that the next
/// attempt has to wait behind. Degrading is safe only because recovery
/// converges the same client-minted identity afterwards.
pub const FOREGROUND_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(2);

/// Deadline for background recovery attempts.
///
/// Nothing waits on this thread, so it can afford the operation's full budget —
/// and no more. Waiting past `MANAGED_LAUNCH_CATALOG_BUDGET` cannot succeed,
/// because catalogd has already given up by then; it would only leave another
/// abandoned write on the queue.
pub const RECOVERY_REGISTRATION_TIMEOUT: Duration =
    MANAGED_LAUNCH_CATALOG_BUDGET.saturating_add(REGISTRATION_TRANSPORT_MARGIN);

/// Longest gap between recovery attempts. Recovery runs for the life of the
/// provider, so it backs off to a slow steady poll rather than giving up.
const RECOVERY_MAX_BACKOFF: Duration = Duration::from_secs(60);

/// How long a recovered registration waits for the provider to reach ready
/// before treating the launch as one that never started. Bounded only so a
/// leaked handle cannot wait forever — `cancel` is the signal that actually
/// ends this wait, and a bridge that is merely slow to come up must not be
/// mistaken for one that failed.
const PROVIDER_READY_WAIT_CAP: Duration = Duration::from_secs(300);

/// Gap before retrying after `attempt` consecutive failures.
///
/// Doubling, then flat at the cap. Pure so the policy can be asserted directly:
/// the failure mode being guarded against is a schedule that looks like a retry
/// loop but expires inside the first slow write on this route.
fn recovery_backoff(attempt: u32) -> Duration {
    Duration::from_secs(1u64 << attempt.min(6)).min(RECOVERY_MAX_BACKOFF)
}

/// Age past which a settled recovery receipt describes a launch nobody can act
/// on. Local health already ignores receipts for sessions this machine no longer
/// sees, so these are pure litter; pruning keeps the directory readable when
/// someone is debugging a live degradation.
const RETRY_RECEIPT_RETENTION: chrono::Duration = chrono::Duration::days(14);

/// Longest gap between launch-outcome replays. The provider is already running,
/// so this is a slow convergence poll rather than a race against a user.
const OUTCOME_RETRY_MAX_BACKOFF: Duration = RECOVERY_MAX_BACKOFF;

/// Slice size for sleeping between replays, so a provider that exits mid-gap
/// stops the retry within this bound rather than after the whole gap.
const OUTCOME_RETRY_POLL: Duration = Duration::from_millis(250);

// Facade-only: the engine binary reaches the Runtime Host through the bounded
// entry point, so these are dead there but live in `longhouse`.
//
// Used by the blocking resume path, which has no degraded fallback: a failure
// here fails the user's resume outright, so it must be at least as patient as
// the host's own budget or it fails resumes the host would have served. The
// wait that patience buys is bounded elsewhere: `CONNECT_TIMEOUT` keeps a dead
// or partitioned host from consuming the full budget in silence.
#[allow(dead_code)]
const REGISTRATION_TIMEOUT: Duration = RECOVERY_REGISTRATION_TIMEOUT;

/// What the Runtime Host allows itself for `POST
/// /api/agents/sessions/{id}/launch-outcome`, which takes no override and so
/// gets `DEFAULT_TIMEOUT_SECONDS` (`request_timeout.py`).
///
/// Same lesson as registration, same single-writer route: a 5s client deadline
/// against a 15s server budget abandoned confirmations a healthy-but-queued
/// host was still committing, leaving a running session with an unrecorded
/// outcome.
const LAUNCH_OUTCOME_SERVER_BUDGET: Duration = Duration::from_secs(15);

/// How long to spend establishing a connection, independent of the overall
/// deadline.
///
/// The two answer different questions. A total deadline sized to the host's
/// work budget is right for a host that accepted the request and is queued
/// behind the single writer; it is wrong for a blackholed link, where without
/// this the blocking resume path would sit silent for the full budget. Connect
/// refused and DNS failures already return early — a partitioned network is the
/// case that needs its own bound.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Client used for every Runtime Host call in this module, so the connect bound
/// cannot be applied to some call sites and forgotten at others.
fn runtime_host_client() -> reqwest::Client {
    crate::runtime_http::client_builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(concat!(
            "longhouse-engine/",
            env!("LONGHOUSE_BUILD_VERSION")
        ))
        .build()
        .expect("static managed-launch Runtime Host client configuration must be valid")
}

#[derive(Debug)]
struct ManagedLaunchOutcomeHttpError {
    outcome: &'static str,
    session_id: String,
    status: reqwest::StatusCode,
    detail: Option<String>,
}

impl std::fmt::Display for ManagedLaunchOutcomeHttpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.detail.as_deref() {
            Some(detail) => write!(
                formatter,
                "Runtime Host rejected managed launch {} for {} ({}): {}",
                self.outcome, self.session_id, self.status, detail
            ),
            None => write!(
                formatter,
                "Runtime Host rejected managed launch {} for {} ({})",
                self.outcome, self.session_id, self.status
            ),
        }
    }
}

impl std::error::Error for ManagedLaunchOutcomeHttpError {}

/// Whether replaying this confirmation could ever be accepted.
///
/// A conflict, a gone launch, or a refused token is a decided answer. Replaying
/// one polls a decision forever while the receipt claims a recovery.
fn outcome_failure_is_retryable(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ManagedLaunchOutcomeHttpError>())
        .is_none_or(|http_error| {
            http_error.status.is_server_error()
                || http_error.status == reqwest::StatusCode::REQUEST_TIMEOUT
                || http_error.status == reqwest::StatusCode::TOO_MANY_REQUESTS
        })
}

/// A bounded, sanitized plain-text body, for hosts that answer with prose.
///
/// `registration_error_detail` only surfaces the structured `detail` field, so
/// a proxy or bare-text refusal would otherwise reach the user as a status
/// code with no reason at all.
fn bounded_plain_body(body: &str) -> Option<String> {
    let collapsed = body
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    let collapsed = collapsed.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded = collapsed.chars().take(500).collect::<String>();
    let trimmed = bounded.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Why a registration attempt failed, in the terms the user needs.
///
/// "Unavailable" and "did not answer in time" are different facts about the
/// host and lead to different actions. Collapsing them let a queueing delay
/// report itself as an outage.
pub fn registration_failure_summary(error: &anyhow::Error, deadline: Duration) -> String {
    for cause in error.chain() {
        if let Some(http_error) = cause.downcast_ref::<ManagedRegistrationHttpError>() {
            return match http_error.detail.as_deref() {
                Some(detail) => format!(
                    "Runtime Host returned HTTP {}: {}",
                    http_error.status, detail
                ),
                None => format!("Runtime Host returned HTTP {}", http_error.status),
            };
        }
        if let Some(request_error) = cause.downcast_ref::<reqwest::Error>() {
            if request_error.is_timeout() {
                return format!("Runtime Host did not answer within {}s", deadline.as_secs());
            }
            if request_error.is_connect() {
                return "Runtime Host is unreachable".to_string();
            }
        }
    }
    // The host can also time the request out on its own side and answer 503
    // with this detail (`server/zerg/middleware/request_timeout.py`). That is
    // the same fact as a client-side timeout — the host was up and working —
    // so it must not fall through to the generic arm and read as a rejection.
    let text = format!("{error:#}");
    if text.contains("Request timed out") {
        return "Runtime Host timed out its own request".to_string();
    }
    format!("registration failed ({text})")
}

fn registration_failure_is_conflict(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ManagedRegistrationHttpError>())
        .is_some_and(|http_error| http_error.status == reqwest::StatusCode::CONFLICT)
}

fn registration_failure_is_retryable(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ManagedRegistrationHttpError>())
        .is_none_or(|http_error| {
            http_error.status.is_server_error()
                || http_error.status == reqwest::StatusCode::REQUEST_TIMEOUT
                || http_error.status == reqwest::StatusCode::TOO_MANY_REQUESTS
        })
}

/// Directory scanned by native local health (`device::collect_managed_launch_recovery`)
/// to decide whether a managed launch is still recovering its registration.
/// A degraded launch writes a receipt here so the menu bar and `longhouse
/// doctor` can see the degradation from another process; process liveness
/// alone must never be read as proof that control exists.
/// `agent_dir` is the caller's `<longhouse home>/agent`. It is passed in rather
/// than resolved here because the engine and the facade binary each own their
/// own home resolution and this module is shared by both.
fn retry_receipt_path(
    agent_dir: &std::path::Path,
    kind: &str,
    session_id: &str,
) -> anyhow::Result<std::path::PathBuf> {
    let directory = agent_dir.join("managed-local").join(kind);
    std::fs::create_dir_all(&directory).context("create managed launch recovery directory")?;
    Ok(directory.join(format!("{session_id}.json")))
}

fn registration_retry_path(
    agent_dir: &std::path::Path,
    session_id: &str,
) -> anyhow::Result<std::path::PathBuf> {
    retry_receipt_path(agent_dir, "registration-retries", session_id)
}

/// Record that a launch started without Runtime Host registration and is
/// retrying. `exhausted` flips the receipt to a terminal state so health can
/// distinguish "recovering" from "gave up".
#[derive(Clone, Debug, PartialEq, Eq)]
enum RegistrationRetryOutcome {
    Recovering,
    Recovered,
    Exhausted,
    Stopped,
    // Used by the `longhouse` launcher binary.
    #[allow(dead_code)]
    Abandoned,
}

impl RegistrationRetryOutcome {
    fn as_wire(&self) -> &'static str {
        match self {
            Self::Recovering => "recovering",
            Self::Recovered => "recovered",
            Self::Exhausted => "exhausted",
            Self::Stopped => "stopped",
            Self::Abandoned => "abandoned",
        }
    }
}

#[derive(Clone, Debug)]
struct RegistrationRetryState {
    outcome: RegistrationRetryOutcome,
    attempts: u32,
    started_at: String,
    last_attempt_at: Option<String>,
    last_error: Option<String>,
    recovered_at: Option<String>,
    stopped_at: Option<String>,
}

impl RegistrationRetryState {
    fn new() -> Self {
        Self {
            outcome: RegistrationRetryOutcome::Recovering,
            attempts: 0,
            started_at: chrono::Utc::now().to_rfc3339(),
            last_attempt_at: None,
            last_error: None,
            recovered_at: None,
            stopped_at: None,
        }
    }

    fn exhausted(&self) -> bool {
        matches!(
            self.outcome,
            RegistrationRetryOutcome::Exhausted
                | RegistrationRetryOutcome::Stopped
                | RegistrationRetryOutcome::Abandoned
        )
    }
}

fn record_registration_retry_state(
    agent_dir: &std::path::Path,
    session_id: &str,
    provider: &str,
    state: &RegistrationRetryState,
) -> anyhow::Result<()> {
    let path = registration_retry_path(agent_dir, session_id)?;
    if let Some(directory) = path.parent() {
        prune_stale_retry_receipts(directory);
    }
    let payload = json!({
        "schema_version": 2,
        "session_id": session_id,
        "provider": provider,
        "registration_state": state.outcome.as_wire(),
        "recovery_exhausted": state.exhausted(),
        "attempt_count": state.attempts,
        "last_attempt_at": state.last_attempt_at,
        "last_error": state.last_error,
        "recovered_at": state.recovered_at,
        "stopped_at": state.stopped_at,
        // Coordination authority is minted by the Runtime Host at registration.
        // A degraded launch never had one, and this receipt does not imply the
        // running provider acquires it later.
        "coordination_state": "unavailable",
        "created_at": state.started_at,
    });
    std::fs::write(&path, serde_json::to_vec_pretty(&payload)?)
        .with_context(|| format!("write managed launch recovery receipt {}", path.display()))
}

#[cfg(test)]
pub fn record_registration_retry(
    agent_dir: &std::path::Path,
    session_id: &str,
    provider: &str,
    exhausted: bool,
) -> anyhow::Result<()> {
    let mut state = RegistrationRetryState::new();
    if exhausted {
        state.outcome = RegistrationRetryOutcome::Exhausted;
        state.stopped_at = Some(chrono::Utc::now().to_rfc3339());
    }
    record_registration_retry_state(agent_dir, session_id, provider, &state)
}

/// Drop the receipt once registration succeeds, so health stops reporting
/// active recovery.
pub fn clear_registration_retry(agent_dir: &std::path::Path, session_id: &str) {
    if let Ok(path) = registration_retry_path(agent_dir, session_id) {
        let _ = std::fs::remove_file(path);
    }
}

/// Record that a provider is running with an unsettled durable launch outcome.
///
/// Registration already succeeded here, so coordination authority exists and
/// the session is genuinely controllable; only the confirmation is unrecorded.
/// That is a weaker degradation than a failed registration and health reads it
/// from its own directory, where a fresh receipt is ordinary convergence and an
/// aged or exhausted one is real degradation.
pub fn record_outcome_retry(
    agent_dir: &std::path::Path,
    session_id: &str,
    provider: &str,
    exhausted: bool,
) -> anyhow::Result<()> {
    let path = retry_receipt_path(agent_dir, "outcome-retries", session_id)?;
    if let Some(directory) = path.parent() {
        prune_stale_retry_receipts(directory);
    }
    let payload = json!({
        "schema_version": 1,
        "session_id": session_id,
        "provider": provider,
        "recovery_exhausted": exhausted,
        "stage": "confirmation",
        "coordination_state": "available",
        "created_at": chrono::Utc::now().to_rfc3339(),
    });
    std::fs::write(&path, serde_json::to_vec_pretty(&payload)?)
        .with_context(|| format!("write managed launch outcome receipt {}", path.display()))
}

/// Drop the receipt once the outcome is durably recorded.
pub fn clear_outcome_retry(agent_dir: &std::path::Path, session_id: &str) {
    if let Ok(path) = retry_receipt_path(agent_dir, "outcome-retries", session_id) {
        let _ = std::fs::remove_file(path);
    }
}

/// Delete receipts old enough that no recovery could still act on them.
///
/// Only age decides. A receipt for a session that merely looks gone is not safe
/// to remove — the same trap `collect_managed_launch_recovery` documents, where
/// a failed provider scan makes every live session look absent — but a receipt
/// from two weeks ago describes a launch that ended regardless of what the
/// scanner can see today. Best effort throughout: losing this cleanup is
/// cosmetic, and a receipt we cannot parse is left for a human to look at.
fn prune_stale_retry_receipts(directory: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let cutoff = chrono::Utc::now() - RETRY_RECEIPT_RETENTION;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let created_at = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|payload| {
                payload
                    .get("created_at")
                    .and_then(Value::as_str)
                    .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            });
        if let Some(created_at) = created_at {
            if created_at.with_timezone(&chrono::Utc) < cutoff {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// How long a receipt for an unobserved session must sit untouched before the
/// daemon retires it. A launch writes its receipt before the provider's state
/// file exists, and a recovering launch rewrites it on every attempt, so a
/// recent write means the launch may still be in flight.
#[allow(dead_code)] // Engine-only; the facade compiles this module too.
pub const RETRY_RECEIPT_RETIRE_GRACE: Duration = Duration::from_secs(10 * 60);

/// Retire launch-recovery receipts whose session this machine no longer
/// observes, and apply the age retention to both receipt directories.
///
/// A receipt says "this launch is degraded". Once its session is gone the
/// claim is about the past, and leaving the file in place made it a standing
/// alarm: local health only suppresses such receipts while it can see at least
/// one other managed session, so a machine with no live managed sessions
/// flipped to "Managed session recovery needs attention" for launches that had
/// ended days earlier. Health cannot tell an empty session list from a failed
/// scan; the observation pass can, so the decision lives here.
///
/// The caller must pass `observed` only from a complete enumeration (valid
/// process inventory, every provider directory resolved, nothing carried
/// forward). A partial scan makes live sessions look absent. The resumable
/// contract is a separate file under `managed-local/contracts` and is not
/// touched here. Returns how many receipts were removed.
#[allow(dead_code)] // Engine-only; the facade compiles this module too.
pub fn retire_unobserved_retry_receipts(
    agent_dir: &std::path::Path,
    observed: &std::collections::HashSet<String>,
    now: std::time::SystemTime,
) -> usize {
    let mut retired = 0usize;
    for kind in ["registration-retries", "outcome-retries"] {
        let directory = agent_dir.join("managed-local").join(kind);
        prune_stale_retry_receipts(&directory);
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Some(session_id) = retry_receipt_session_id(&path) else {
                // Unparseable receipts stay visible as `unreadable` in health.
                continue;
            };
            if observed.contains(&session_id) {
                continue;
            }
            let settled = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age >= RETRY_RECEIPT_RETIRE_GRACE);
            if settled && std::fs::remove_file(&path).is_ok() {
                retired = retired.saturating_add(1);
            }
        }
    }
    retired
}

#[allow(dead_code)] // Engine-only; the facade compiles this module too.
fn retry_receipt_session_id(path: &std::path::Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let payload: Value = serde_json::from_str(&raw).ok()?;
    let payload = payload.as_object()?;
    payload
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_string)
        })
        .filter(|id| !id.is_empty())
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)] // Fields are split across the facade and engine binary consumers.
pub struct ManagedLaunchResponse {
    pub session_id: String,
    pub run_id: String,
    pub provider_session_id: Option<String>,
    pub permission_mode: Option<String>,
    pub hook_token: Option<String>,
    pub managed_transport: Option<String>,
    pub coordination_token: Option<String>,
}

impl ManagedLaunchResponse {
    pub fn validate_transport(
        &self,
        provider_name: &str,
        expected_transport: &str,
    ) -> anyhow::Result<()> {
        if self.managed_transport.as_deref() != Some(expected_transport) {
            anyhow::bail!(
                "Runtime Host returned an unsupported managed-local transport for {provider_name} (expected {expected_transport}, got {})",
                self.managed_transport.as_deref().unwrap_or("missing")
            );
        }
        Ok(())
    }

    pub fn coordination_token(&self) -> Option<&str> {
        self.coordination_token
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    pub fn require_authority(
        &self,
        provider_name: &str,
        expected_transport: &str,
    ) -> anyhow::Result<&str> {
        self.validate_transport(provider_name, expected_transport)?;
        self.coordination_token()
            .context("Longhouse did not issue coordination authority for this session")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchOutcome {
    Confirmed,
    Aborted,
}

pub struct ManagedLaunchTransaction<'a> {
    runtime: &'a tokio::runtime::Runtime,
    url: &'a str,
    device_token: &'a str,
    session_id: &'a str,
    run_id: &'a str,
    confirmed: bool,
}

impl<'a> ManagedLaunchTransaction<'a> {
    pub fn new(
        runtime: &'a tokio::runtime::Runtime,
        url: &'a str,
        device_token: &'a str,
        session_id: &'a str,
        run_id: &'a str,
    ) -> Self {
        Self {
            runtime,
            url,
            device_token,
            session_id,
            run_id,
            confirmed: false,
        }
    }

    pub fn confirm(&mut self) -> anyhow::Result<()> {
        self.runtime.block_on(report_launch_outcome(
            self.url,
            self.device_token,
            self.session_id,
            self.run_id,
            LaunchOutcome::Confirmed,
            None,
        ))?;
        self.confirmed = true;
        Ok(())
    }

    /// Settle a launch as aborted with the reason the owner sees, while the
    /// provider process may keep running on its own. Best effort: the launch
    /// is settled either way, so `Drop` never reports a second outcome.
    pub fn abort(&mut self, reason: &str, notices: &DeferredNotices) {
        self.confirmed = true;
        let error = anyhow::anyhow!("{reason}");
        if let Err(error) = self.runtime.block_on(report_launch_outcome(
            self.url,
            self.device_token,
            self.session_id,
            self.run_id,
            LaunchOutcome::Aborted,
            Some(&error),
        )) {
            notices.push(format!(
                "Longhouse warning: the launch abort could not be recorded: {error:#}"
            ));
        }
    }

    /// Settle a launch whose provider process already exists.
    ///
    /// Confirmation is bookkeeping about a process that is already spawned, so
    /// a Runtime Host outage must never unspawn it. Every caller previously
    /// treated a failed confirm as a fatal launch error and killed the
    /// provider, which turned one lost HTTP response into "Longhouse will not
    /// let you open your agent" — including the common case where the outcome
    /// committed durably and only the response was lost.
    ///
    /// Degrading marks the transaction settled, because its `Drop` would
    /// otherwise report a launch abort for a provider that really did start,
    /// and hands the same idempotent outcome to a background retry that lasts
    /// as long as the provider does.
    pub fn confirm_or_degrade(
        &mut self,
        provider: &str,
        agent_dir: &std::path::Path,
        notices: &DeferredNotices,
        provider_alive: Option<Arc<AtomicBool>>,
    ) {
        let error = match self.confirm() {
            Ok(()) => return,
            Err(error) => error,
        };
        self.confirmed = true;
        // The first attempt already knows whether a replay could ever be
        // accepted, so a decided refusal settles here instead of spending one
        // more round trip to learn the same thing.
        if !outcome_failure_is_retryable(&error) {
            notices.push(format!(
                "Longhouse warning: {provider} is running but its launch outcome was rejected: {error:#}"
            ));
            let _ = record_outcome_retry(agent_dir, self.session_id, provider, true);
            return;
        }
        notices.push(format!(
            "Longhouse warning: {provider} started but Longhouse could not record the launch outcome; retrying in the background: {error:#}"
        ));
        if let Err(error) = record_outcome_retry(agent_dir, self.session_id, provider, false) {
            notices.push(format!(
                "Longhouse warning: could not record {provider} launch outcome recovery state: {error:#}"
            ));
        }
        spawn_launch_outcome_retry(
            self.url,
            self.device_token,
            self.session_id,
            self.run_id,
            provider,
            agent_dir.to_path_buf(),
            notices.clone(),
            provider_alive,
        );
    }
}

/// Replay one unrecorded launch confirmation until the Runtime Host accepts it.
///
/// The outcome is idempotent on (session, run): the Runtime Host accepts an
/// exact replay of an already-committed confirmation instead of treating it as
/// a conflict, so retrying a lost response cannot corrupt durable state.
///
/// The loop lasts as long as the provider process does. What it replaced ran
/// five attempts inside about fifteen seconds, which is shorter than one slow
/// write on this route: on 2026-11-13 a rented tenant held its single catalog
/// writer for 148s, and a launch whose confirm landed in that window was left
/// permanently unrecorded even though the session itself was registered and
/// running. Attempts stay immediate-first, because a detached launch returns in
/// milliseconds and takes this thread with it.
fn spawn_launch_outcome_retry(
    url: &str,
    device_token: &str,
    session_id: &str,
    run_id: &str,
    provider: &str,
    agent_dir: PathBuf,
    notices: DeferredNotices,
    provider_alive: Option<Arc<AtomicBool>>,
) {
    let url = url.to_string();
    let device_token = device_token.to_string();
    let session_id = session_id.to_string();
    let run_id = run_id.to_string();
    let provider = provider.to_string();
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Runtime::new() else {
            let _ = record_outcome_retry(&agent_dir, &session_id, &provider, true);
            return;
        };
        let provider_gone = || {
            provider_alive
                .as_ref()
                .is_some_and(|flag| !flag.load(Ordering::Acquire))
        };
        let mut last_error = None;
        let mut attempt = 0_u32;
        loop {
            if provider_gone() {
                settle_unrecorded_outcome(&agent_dir, &session_id, &provider, &notices, last_error);
                return;
            }
            if attempt > 0 {
                // Sliced so a provider that exits mid-backoff stops the retry
                // promptly instead of after the next full gap.
                let gap = outcome_backoff(attempt - 1);
                let mut slept = Duration::ZERO;
                while slept < gap {
                    if provider_gone() {
                        settle_unrecorded_outcome(
                            &agent_dir,
                            &session_id,
                            &provider,
                            &notices,
                            last_error,
                        );
                        return;
                    }
                    std::thread::sleep(OUTCOME_RETRY_POLL);
                    slept += OUTCOME_RETRY_POLL;
                }
            }
            match runtime.block_on(report_launch_outcome(
                &url,
                &device_token,
                &session_id,
                &run_id,
                LaunchOutcome::Confirmed,
                None,
            )) {
                Ok(()) => {
                    clear_outcome_retry(&agent_dir, &session_id);
                    return;
                }
                Err(error) => {
                    // A refusal the host will repeat (409 conflict, 404 gone,
                    // 401 token, 400 shape) is not a slow write: replaying it
                    // would poll a decided answer forever and keep the receipt
                    // claiming a recovery that cannot converge.
                    if !outcome_failure_is_retryable(&error) {
                        notices.push(format!(
                            "Longhouse warning: {provider} is running but its launch outcome was rejected: {error:#}"
                        ));
                        let _ = record_outcome_retry(&agent_dir, &session_id, &provider, true);
                        return;
                    }
                    last_error = Some(error);
                }
            }
            attempt = attempt.saturating_add(1);
        }
    });
}

/// Nobody will replay this confirmation now: the provider has exited.
///
/// `recovery_exhausted` is the honest state, an outcome that was never
/// recorded and no longer has a running launch to describe. Without settling it
/// the receipt keeps claiming a recovery that has no thread behind it, which is
/// exactly what local health showed after the 2026-11-13 writer stall.
fn settle_unrecorded_outcome(
    agent_dir: &std::path::Path,
    session_id: &str,
    provider: &str,
    notices: &DeferredNotices,
    last_error: Option<anyhow::Error>,
) {
    if let Some(error) = last_error {
        notices.push(format!(
            "Longhouse warning: {provider} exited before its launch outcome was recorded: {error:#}"
        ));
    }
    let _ = record_outcome_retry(agent_dir, session_id, provider, true);
}

/// Gap before retrying an unrecorded launch outcome: doubling, then flat.
///
/// Pure so the policy can be asserted directly. The failure it guards against is
/// a schedule that looks like a retry loop but expires inside the first slow
/// write on the route it calls.
fn outcome_backoff(attempt: u32) -> Duration {
    Duration::from_secs(1u64 << attempt.min(6)).min(OUTCOME_RETRY_MAX_BACKOFF)
}

/// Register one managed launch with the Runtime Host.
///
/// Every provider gets the same deadline, status/body error, response decode,
/// and launch-identity validation. Provider drivers validate only their own
/// transport-specific fields after this returns.
#[allow(dead_code)]
pub fn register_managed_launch(
    runtime: &tokio::runtime::Runtime,
    url: &str,
    device_token: &str,
    provider_name: &str,
    payload: &Value,
    expected_session_id: Option<&str>,
) -> anyhow::Result<ManagedLaunchResponse> {
    register_managed_launch_with_timeout(
        runtime,
        url,
        device_token,
        provider_name,
        payload,
        expected_session_id,
        REGISTRATION_TIMEOUT,
    )
}

/// Register with a caller-selected bound. Degraded Helm uses a short first
/// attempt so a Runtime Host outage cannot gate the provider TUI, then retries
/// the same client-minted identity in the background.
pub fn register_managed_launch_with_timeout(
    runtime: &tokio::runtime::Runtime,
    url: &str,
    device_token: &str,
    provider_name: &str,
    payload: &Value,
    expected_session_id: Option<&str>,
    timeout: std::time::Duration,
) -> anyhow::Result<ManagedLaunchResponse> {
    let endpoint = format!(
        "{}/api/sessions/managed-local/this-device",
        url.trim_end_matches('/')
    );
    let response = runtime.block_on(async {
        let response = runtime_host_client()
            .post(endpoint)
            .header("X-Agents-Token", device_token)
            .tag_request("launch-lifecycle")
            .json(payload)
            .timeout(timeout)
            .send()
            .await
            .with_context(|| format!("register managed {provider_name} launch"))?;
        let status = response.status();
        if !status.is_success() {
            // The refusal reason is the whole diagnosis; read what the host
            // sent before dropping the response.
            let detail = response
                .text()
                .await
                .ok()
                .and_then(|body| registration_error_detail(&body));
            return Err(anyhow::Error::new(ManagedRegistrationHttpError {
                provider_name: provider_name.to_string(),
                status,
                detail,
            }));
        }
        let body = response
            .text()
            .await
            .with_context(|| format!("read managed {provider_name} registration response"))?;
        serde_json::from_str::<ManagedLaunchResponse>(&body)
            .with_context(|| format!("decode managed {provider_name} registration response"))
    })?;
    validate_launch_identity(response, provider_name, expected_session_id)
}

fn validate_launch_identity(
    response: ManagedLaunchResponse,
    provider_name: &str,
    expected_session_id: Option<&str>,
) -> anyhow::Result<ManagedLaunchResponse> {
    if response.session_id.trim().is_empty() {
        anyhow::bail!("Runtime Host returned no {provider_name} session identity");
    }
    if response.run_id.trim().is_empty() {
        anyhow::bail!("Runtime Host returned no {provider_name} run identity");
    }
    if expected_session_id.is_some_and(|expected| response.session_id != expected) {
        anyhow::bail!("Runtime Host returned a mismatched {provider_name} session identity");
    }
    Ok(response)
}

impl Drop for ManagedLaunchTransaction<'_> {
    fn drop(&mut self) {
        if self.confirmed {
            return;
        }
        let launch_error = anyhow::anyhow!("provider launcher exited before readiness");
        if let Err(error) = self.runtime.block_on(report_launch_outcome(
            self.url,
            self.device_token,
            self.session_id,
            self.run_id,
            LaunchOutcome::Aborted,
            Some(&launch_error),
        )) {
            eprintln!(
                "Longhouse warning: launch failed and its abort could not be recorded: {error:#}"
            );
        }
    }
}

impl LaunchOutcome {
    fn as_wire(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Aborted => "aborted",
        }
    }
}

pub async fn report_launch_outcome(
    url: &str,
    device_token: &str,
    session_id: &str,
    run_id: &str,
    outcome: LaunchOutcome,
    error: Option<&anyhow::Error>,
) -> anyhow::Result<()> {
    let (error_code, error_message) = match outcome {
        LaunchOutcome::Confirmed => (None, None),
        LaunchOutcome::Aborted => (
            Some("provider_launch_failed"),
            error.map(|value| truncate(&format!("{value:#}"), 2000)),
        ),
    };
    let response = runtime_host_client()
        .post(format!(
            "{}/api/agents/sessions/{session_id}/launch-outcome",
            url.trim_end_matches('/')
        ))
        .header("X-Agents-Token", device_token)
        .tag_request("launch-outcome")
        .json(&json!({
            "run_id": run_id,
            "outcome": outcome.as_wire(),
            "error_code": error_code,
            "error_message": error_message,
        }))
        .timeout(LAUNCH_OUTCOME_SERVER_BUDGET)
        .send()
        .await
        .context("send managed launch outcome")?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(anyhow::Error::new(ManagedLaunchOutcomeHttpError {
            outcome: match outcome {
                LaunchOutcome::Confirmed => "confirmed",
                LaunchOutcome::Aborted => "aborted",
            },
            session_id: session_id.to_string(),
            status,
            detail: registration_error_detail(&body).or_else(|| bounded_plain_body(&body)),
        }));
    }
    let payload: Value = response
        .json()
        .await
        .context("decode managed launch outcome response")?;
    if payload.get("recorded").and_then(Value::as_bool) != Some(true) {
        anyhow::bail!("Runtime Host did not record managed launch outcome for {session_id}");
    }
    Ok(())
}

fn truncate(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The menu bar showed "Managed session recovery needs attention" for
    /// launches that ended days earlier whenever the machine had no live
    /// managed session. A complete enumeration that no longer sees the session
    /// must retire its receipt so nothing downstream can count it.
    #[test]
    fn retire_removes_settled_receipts_for_unobserved_sessions_only() {
        let agent_dir = tempfile::tempdir().unwrap();
        let ended = "ended-session";
        let live = "live-session";
        let fresh = "fresh-launch";
        record_registration_retry(agent_dir.path(), ended, "Claude", true).unwrap();
        record_outcome_retry(agent_dir.path(), ended, "Claude", true).unwrap();
        record_outcome_retry(agent_dir.path(), live, "Claude", true).unwrap();
        record_registration_retry(agent_dir.path(), fresh, "Codex", false).unwrap();
        let receipt = |kind: &str, id: &str| {
            agent_dir
                .path()
                .join("managed-local")
                .join(kind)
                .join(format!("{id}.json"))
        };
        let age = |path: std::path::PathBuf| {
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(std::time::SystemTime::now() - RETRY_RECEIPT_RETIRE_GRACE * 2)
                .unwrap();
        };
        age(receipt("registration-retries", ended));
        age(receipt("outcome-retries", ended));
        age(receipt("outcome-retries", live));

        let observed = std::collections::HashSet::from([live.to_string()]);
        let retired = retire_unobserved_retry_receipts(
            agent_dir.path(),
            &observed,
            std::time::SystemTime::now(),
        );

        assert_eq!(retired, 2);
        assert!(!receipt("registration-retries", ended).exists());
        assert!(!receipt("outcome-retries", ended).exists());
        // Still observed: its degradation is current and must stay visible.
        assert!(receipt("outcome-retries", live).exists());
        // Unobserved but written inside the grace: the provider may not have
        // published its state file yet, so this is not proof the launch ended.
        assert!(receipt("registration-retries", fresh).exists());
    }

    /// An unreadable receipt is health's `unreadable` evidence; retiring it
    /// would erase the only sign that something wrote garbage.
    #[test]
    fn retire_leaves_unparseable_receipts_for_health_to_report() {
        let agent_dir = tempfile::tempdir().unwrap();
        let directory = agent_dir
            .path()
            .join("managed-local")
            .join("outcome-retries");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("garbage.json");
        std::fs::write(&path, b"not json").unwrap();
        let later = std::time::SystemTime::now() + RETRY_RECEIPT_RETIRE_GRACE * 2;

        let retired = retire_unobserved_retry_receipts(
            agent_dir.path(),
            &std::collections::HashSet::new(),
            later,
        );

        assert_eq!(retired, 0);
        assert!(path.exists());
    }

    fn response(session_id: &str, run_id: &str) -> ManagedLaunchResponse {
        ManagedLaunchResponse {
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
            provider_session_id: None,
            permission_mode: None,
            hook_token: None,
            managed_transport: None,
            coordination_token: None,
        }
    }

    /// Pin the client deadline to the budget that actually decides the outcome.
    ///
    /// Bounded on both sides deliberately. Too short abandons work the host is
    /// still doing — and cannot cancel — which is how a queued write became a
    /// reported outage. Too long is the opposite failure and the more insidious
    /// one: it cannot succeed, since catalogd has already given up, and it lets
    /// a database regression hide behind a patient client instead of surfacing.
    #[test]
    fn registration_deadline_tracks_the_catalogd_launch_budget() {
        let source = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../runtime-host/crates/longhouse-runtime/src/catalog_backend.rs"),
        )
        .expect("read the catalog backend launch budget");
        let declared = source
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once('=')?;
                (name.trim() == "pub const MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS: u64")
                    .then(|| value.trim_end_matches(';').trim().parse::<f64>().ok())
                    .flatten()
            })
            .expect("find MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS");
        assert_eq!(
            MANAGED_LAUNCH_CATALOG_BUDGET.as_secs_f64(),
            declared,
            "engine budget drifted from what catalogd gives this call"
        );
        assert!(
            RECOVERY_REGISTRATION_TIMEOUT > MANAGED_LAUNCH_CATALOG_BUDGET,
            "the client must outlast catalogd or it abandons a decided call"
        );
        assert!(
            RECOVERY_REGISTRATION_TIMEOUT <= MANAGED_LAUNCH_CATALOG_BUDGET * 2,
            "a deadline far past catalogd's own bound absorbs a slow database \
             instead of reporting one; fix the write, do not widen the wait"
        );
        // The foreground attempt is the one a human is watching.
        assert!(FOREGROUND_REGISTRATION_TIMEOUT < RECOVERY_REGISTRATION_TIMEOUT);
    }

    /// Recovery has to outlive the thing it is recovering from. The schedule it
    /// replaced ran five attempts inside about fifteen seconds — less than a
    /// single slow write on this route — so any host that came back a minute
    /// later found nothing still trying.
    #[test]
    fn recovery_keeps_trying_for_the_life_of_a_session() {
        assert!(
            recovery_backoff(0) <= Duration::from_secs(1),
            "react fast to a blip"
        );
        assert!(
            recovery_backoff(1) > recovery_backoff(0),
            "back off under sustained failure"
        );
        assert_eq!(
            recovery_backoff(u32::MAX),
            RECOVERY_MAX_BACKOFF,
            "a long outage must settle into a slow poll, not an ever-growing gap"
        );

        assert_eq!(
            recovery_backoff(10_000),
            RECOVERY_MAX_BACKOFF,
            "recovery must remain safe to run for the provider's whole lifetime"
        );
    }

    /// A recovered registration whose confirmation fails must degrade, not
    /// abort. Aborting posts `aborted` for a provider that is running right
    /// now — the launcher's own `confirm_or_degrade` exists precisely because
    /// an unrecorded outcome is a far weaker problem than a false abort.
    #[test]
    fn a_failed_confirmation_degrades_instead_of_aborting_a_live_provider() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, requests) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut buffer = [0_u8; 8192];
                let Ok(size) = stream.read(&mut buffer) else {
                    continue;
                };
                let request = String::from_utf8_lossy(&buffer[..size]).to_string();
                // Registration works; every launch-outcome POST is rejected.
                let (status, body) = if request.contains("managed-local/this-device") {
                    (
                        "200 OK",
                        json!({"session_id": "session-unconfirmed", "run_id": "run-unconfirmed"})
                            .to_string(),
                    )
                } else {
                    (
                        "503 Service Unavailable",
                        r#"{"detail":"writer busy"}"#.to_string(),
                    )
                };
                let _ = sender.send(request);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });

        let agent_dir = tempfile::tempdir().unwrap();
        let registration_receipt = agent_dir
            .path()
            .join("managed-local")
            .join("registration-retries")
            .join("session-unconfirmed.json");
        {
            let retry = spawn_managed_registration_retry(
                &format!("http://{address}"),
                "device-token",
                "Codex",
                json!({"session_id": "session-unconfirmed"}),
                "session-unconfirmed",
                DeferredNotices::default(),
                agent_dir.path().to_path_buf(),
            );
            retry.provider_alive.store(true, Ordering::Release);

            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while registration_receipt.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(
                !registration_receipt.exists(),
                "registration itself succeeded, so its receipt must be cleared"
            );
        }

        let mut outcomes = Vec::new();
        while let Ok(request) = requests.recv_timeout(Duration::from_millis(500)) {
            if request.contains("launch-outcome") {
                outcomes.push(request);
            }
        }
        assert!(!outcomes.is_empty(), "confirmation was never attempted");
        for outcome in &outcomes {
            assert!(
                !outcome.contains(r#""outcome":"aborted""#),
                "a running provider was reported as an aborted launch: {outcome}"
            );
        }
        assert!(
            outcome_receipt(agent_dir.path(), "session-unconfirmed").exists(),
            "an unconfirmed outcome must leave its own recovery receipt"
        );
    }

    /// A launcher that goes away mid-attempt must not leave a receipt claiming
    /// a recovery is still running. The thread is detached, so nothing else
    /// will ever correct it.
    #[test]
    fn dropping_the_handle_settles_a_recovery_still_in_flight() {
        // Nothing listens here, so every attempt fails and the thread stays in
        // its retry loop rather than reaching a terminal state on its own.
        let agent_dir = tempfile::tempdir().unwrap();
        let receipt = agent_dir
            .path()
            .join("managed-local")
            .join("registration-retries")
            .join("session-dropped.json");
        {
            let _retry = spawn_managed_registration_retry(
                "http://127.0.0.1:1",
                "device-token",
                "Codex",
                json!({"session_id": "session-dropped"}),
                "session-dropped",
                DeferredNotices::default(),
                agent_dir.path().to_path_buf(),
            );
            let payload: Value = serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
            assert_eq!(payload["recovery_exhausted"], json!(false));
        }

        let payload: Value = serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
        assert_eq!(
            payload["recovery_exhausted"],
            json!(true),
            "receipt still claims an active recovery after its handle went away"
        );
        assert_eq!(payload["registration_state"], json!("stopped"));
    }

    #[test]
    fn detached_abandonment_remains_distinct_from_provider_exit() {
        let agent_dir = tempfile::tempdir().unwrap();
        let receipt = agent_dir
            .path()
            .join("managed-local")
            .join("registration-retries")
            .join("session-detached.json");
        {
            let retry = spawn_managed_registration_retry(
                "http://127.0.0.1:1",
                "device-token",
                "Codex",
                json!({"session_id": "session-detached"}),
                "session-detached",
                DeferredNotices::default(),
                agent_dir.path().to_path_buf(),
            );
            retry.provider_alive.store(true, Ordering::Release);
            retry.abandon();
        }

        // Let the retry thread cross a cancellation checkpoint after the
        // handle is gone. A late wakeup must preserve the launcher's more
        // specific terminal reason.
        std::thread::sleep(Duration::from_millis(300));

        let payload: Value = serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
        assert_eq!(payload["registration_state"], json!("abandoned"));
        assert_eq!(payload["recovery_exhausted"], json!(true));
    }

    #[test]
    fn failure_summary_separates_a_slow_host_from_a_missing_one() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        // Nothing listens on this port, so the connection is refused outright.
        let unreachable = runtime
            .block_on(async {
                runtime_host_client()
                    .post("http://127.0.0.1:1/api/sessions/managed-local/this-device")
                    .send()
                    .await
            })
            .map_err(|error| anyhow::Error::new(error).context("register managed Codex launch"))
            .unwrap_err();
        assert_eq!(
            registration_failure_summary(&unreachable, Duration::from_secs(45)),
            "Runtime Host is unreachable"
        );

        let (url, _requests) = spawn_stalled_server();
        let slow = runtime
            .block_on(async {
                runtime_host_client()
                    .post(format!("{url}/api/sessions/managed-local/this-device"))
                    .timeout(Duration::from_millis(200))
                    .send()
                    .await
            })
            .map_err(|error| anyhow::Error::new(error).context("register managed Codex launch"))
            .unwrap_err();
        assert_eq!(
            registration_failure_summary(&slow, Duration::from_secs(45)),
            "Runtime Host did not answer within 45s",
            "a host that accepted the connection and kept working is not an outage"
        );
    }

    #[test]
    fn a_conflict_is_final_for_a_launch_and_a_wait_for_a_resume() {
        let refusal = |status| {
            anyhow::Error::new(ManagedRegistrationHttpError {
                provider_name: "OMP".to_string(),
                status,
                detail: None,
            })
        };
        let conflict = refusal(reqwest::StatusCode::CONFLICT);
        assert!(!registration_failure_is_retryable(&conflict));
        assert!(registration_failure_is_conflict(&conflict));
        assert!(!registration_failure_is_conflict(&refusal(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR
        )));
        assert!(!registration_failure_is_conflict(&anyhow::anyhow!(
            "offline"
        )));
    }

    #[test]
    fn http_failure_summary_carries_the_hosts_structured_detail() {
        // A refusal the host explains must reach the user: a bare "Conflict" is
        // what made the 2026-09-25 resume failure undiagnosable from the CLI.
        let error = anyhow::Error::new(ManagedRegistrationHttpError {
            provider_name: "Claude resume".to_string(),
            status: reqwest::StatusCode::CONFLICT,
            detail: registration_error_detail(
                r#"{"detail":"managed session already has a current run"}"#,
            ),
        });
        assert_eq!(
            registration_failure_summary(&error, Duration::from_secs(45)),
            "Runtime Host returned HTTP 409 Conflict: managed session already has a current run"
        );
        assert_eq!(
            error.to_string(),
            "managed Claude resume launch failed: Runtime Host returned HTTP 409 Conflict: managed session already has a current run"
        );

        let structured = registration_error_detail(
            r#"{"detail":{"code":"conflict","message":"runner revoked"}}"#,
        );
        assert_eq!(structured.as_deref(), Some("runner revoked"));
    }

    #[test]
    fn registration_error_detail_ignores_unstructured_or_dangerous_bodies() {
        // No JSON `detail` means nothing is surfaced: proxy pages, HTML and
        // unrelated text must never be echoed back to the user's terminal.
        assert_eq!(
            registration_error_detail("<!DOCTYPE html>\n<html>proxy</html>"),
            None
        );
        assert_eq!(registration_error_detail(""), None);
        assert_eq!(registration_error_detail("upstream connect error"), None);
        assert_eq!(
            registration_error_detail(r#"{"error":"no detail field"}"#),
            None
        );

        // Control characters and unbounded length are stripped from a real detail.
        let noisy = format!(r#"{{"detail":"line one\ntwo\u0000{}"}}"#, "x".repeat(4096));
        let detail = registration_error_detail(&noisy).expect("detail extracted");
        assert!(!detail.contains('\n'));
        assert!(!detail.contains('\u{0}'));
        assert!(detail.len() <= REGISTRATION_ERROR_BODY_LIMIT);
    }

    #[test]
    fn http_failure_summary_never_exposes_the_response_body() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request);
            let body = "<!DOCTYPE html>\n<html>private proxy detail</html>";
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .unwrap();
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = register_managed_launch_with_timeout(
            &runtime,
            &format!("http://{address}"),
            "device-token",
            "Claude",
            &json!({"session_id": "session-http"}),
            Some("session-http"),
            Duration::from_secs(2),
        )
        .unwrap_err();

        let summary = registration_failure_summary(&error, Duration::from_secs(2));
        assert_eq!(summary, "Runtime Host returned HTTP 502 Bad Gateway");
        assert!(!summary.contains('<'));
        assert!(!summary.contains('\n'));
    }

    /// Accept connections and never answer, so the client hits its own deadline.
    fn spawn_stalled_server() -> (String, std::sync::mpsc::Sender<()>) {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                held.push(stream);
                if receiver.try_recv().is_ok() {
                    return;
                }
            }
        });
        (format!("http://{address}"), sender)
    }

    #[test]
    fn stale_receipts_are_pruned_and_recent_ones_survive() {
        let agent_dir = tempfile::tempdir().unwrap();
        let directory = agent_dir
            .path()
            .join("managed-local")
            .join("registration-retries");
        std::fs::create_dir_all(&directory).unwrap();

        let write = |name: &str, created_at: chrono::DateTime<chrono::Utc>| {
            std::fs::write(
                directory.join(format!("{name}.json")),
                serde_json::to_vec(&json!({
                    "schema_version": 1,
                    "session_id": name,
                    "created_at": created_at.to_rfc3339(),
                }))
                .unwrap(),
            )
            .unwrap();
        };
        let now = chrono::Utc::now();
        write("ancient", now - chrono::Duration::days(30));
        write("recent", now - chrono::Duration::hours(1));
        // A receipt we cannot date is left alone: deleting evidence we failed to
        // parse is how a debugging session loses the thing it needed.
        std::fs::write(directory.join("unparseable.json"), b"{not json").unwrap();

        prune_stale_retry_receipts(&directory);

        assert!(!directory.join("ancient.json").exists());
        assert!(directory.join("recent.json").exists());
        assert!(directory.join("unparseable.json").exists());
    }

    /// The regression this whole path exists for.
    ///
    /// The host is up and answers correctly — it is just slower than the old 2s
    /// client deadline and well inside its own 45s budget. That is the incident
    /// exactly: every attempt died on the client's own stopwatch, recovery
    /// declared the host unavailable, and the session ran its whole life
    /// unregistered. A test that merely returns a fast 503 does not reproduce
    /// it, because retrying past a fast rejection is something the old loop
    /// already did.
    #[test]
    fn recovery_converges_when_the_host_is_slower_than_the_foreground_deadline() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        // Comfortably past FOREGROUND_REGISTRATION_TIMEOUT (and the old 2s
        // recovery deadline), far inside the server budget recovery now honors.
        const HOST_THINKING_TIME: Duration = Duration::from_secs(4);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, requests) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let sender = sender.clone();
                std::thread::spawn(move || {
                    let mut buffer = [0_u8; 8192];
                    let Ok(size) = stream.read(&mut buffer) else {
                        return;
                    };
                    let request = String::from_utf8_lossy(&buffer[..size]).to_string();
                    let (status, body) = if request.contains("managed-local/this-device") {
                        // Accept, then hold the request open the way a write
                        // queued behind the single writer does.
                        std::thread::sleep(HOST_THINKING_TIME);
                        (
                            "200 OK",
                            json!({"session_id": "session-late", "run_id": "run-late"}).to_string(),
                        )
                    } else {
                        ("200 OK", r#"{"recorded":true}"#.to_string())
                    };
                    let _ = sender.send(request);
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    );
                });
            }
        });
        let url = format!("http://{address}");

        let agent_dir = tempfile::tempdir().unwrap();
        let notices = DeferredNotices::default();
        let recovered = Arc::new(AtomicBool::new(false));
        let recovered_for_hook = Arc::clone(&recovered);
        let retry = spawn_managed_registration_retry_with_hook(
            &url,
            "device-token",
            "Codex",
            json!({"session_id": "session-late"}),
            "session-late",
            notices,
            agent_dir.path().to_path_buf(),
            Some(Arc::new(move |_| {
                recovered_for_hook.store(true, Ordering::Release);
            })),
        );
        // The provider is already running; recovery only confirms once it is.
        retry.provider_alive.store(true, Ordering::Release);

        let receipt = agent_dir
            .path()
            .join("managed-local")
            .join("registration-retries")
            .join("session-late.json");
        assert!(
            receipt.exists(),
            "degradation must be visible while it lasts"
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while receipt.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            !receipt.exists(),
            "recovery abandoned a host that was working and answered inside its own budget"
        );
        assert!(
            recovered.load(Ordering::Acquire),
            "recovery hook must receive the Runtime Host response before confirmation"
        );

        let mut confirmed = false;
        while let Ok(request) = requests.recv_timeout(Duration::from_millis(500)) {
            if request.contains("launch-outcome") {
                confirmed = true;
            }
        }
        assert!(
            confirmed,
            "a recovered registration must still confirm its launch"
        );
        assert_eq!(retry.provider_exit_summary(), None);
        drop(retry);
    }

    #[test]
    fn stopped_registration_recovery_still_reports_exit_summary() {
        let agent_dir = tempfile::tempdir().unwrap();
        let retry = ManagedRegistrationRetry {
            provider_alive: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(RegistrationRetryState {
                outcome: RegistrationRetryOutcome::Recovering,
                attempts: 3,
                started_at: "2026-11-25T00:00:00Z".to_string(),
                last_attempt_at: Some("2026-11-25T00:00:10Z".to_string()),
                last_error: Some("Runtime Host returned HTTP 503".to_string()),
                recovered_at: None,
                stopped_at: None,
            })),
            agent_dir: agent_dir.path().to_path_buf(),
            session_id: "session-stopped".to_string(),
            provider: "Antigravity".to_string(),
        };
        let summary = retry
            .provider_exit_summary()
            .expect("unrecovered registration must still report on exit");
        assert!(summary.contains("Antigravity exited before managed registration recovered"));
        assert!(summary.contains("3 attempts"));
        assert!(summary.contains("Runtime Host returned HTTP 503"));
    }

    #[test]
    fn launch_outcome_wire_names_are_stable() {
        assert_eq!(LaunchOutcome::Confirmed.as_wire(), "confirmed");
        assert_eq!(LaunchOutcome::Aborted.as_wire(), "aborted");
    }

    #[test]
    fn error_text_is_bounded_by_characters() {
        assert_eq!(truncate("aéb", 2), "aé");
    }

    #[test]
    fn registration_requires_shared_launch_identities() {
        assert!(validate_launch_identity(response("session", ""), "Codex", None).is_err());
        assert!(validate_launch_identity(response("", "run"), "Codex", None).is_err());
        assert!(validate_launch_identity(
            response("unexpected", "run"),
            "Cursor",
            Some("expected")
        )
        .is_err());
        assert!(
            validate_launch_identity(response("expected", "run"), "Cursor", Some("expected"))
                .is_ok()
        );
    }

    #[test]
    fn managed_launch_runtime_client_sends_owned_user_agent() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 8192];
            let size = stream.read(&mut buffer).unwrap();
            sender
                .send(String::from_utf8_lossy(&buffer[..size]).to_string())
                .unwrap();
            let body = r#"{"session_id":"session-user-agent","run_id":"run-user-agent"}"#;
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .unwrap();
        });

        let runtime = tokio::runtime::Runtime::new().unwrap();
        register_managed_launch(
            &runtime,
            &format!("http://{address}"),
            "device-token",
            "Codex",
            &json!({"session_id": "session-user-agent"}),
            Some("session-user-agent"),
        )
        .unwrap();

        let request = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            request.to_ascii_lowercase().contains(&format!(
                "user-agent: longhouse-engine/{}",
                env!("LONGHOUSE_BUILD_VERSION")
            )),
            "managed launch request omitted its owned client identity: {request}"
        );
    }

    /// Serve every launch-outcome POST with `status`, reporting each request body.
    fn spawn_outcome_server(status: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut buffer = [0_u8; 8192];
                let Ok(size) = stream.read(&mut buffer) else {
                    continue;
                };
                if sender
                    .send(String::from_utf8_lossy(&buffer[..size]).to_string())
                    .is_err()
                {
                    return;
                }
                let body = r#"{"recorded":true,"detail":"Launch outcomes require catalogd"}"#;
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        (format!("http://{address}"), receiver)
    }

    fn outcome_receipt(agent_dir: &std::path::Path, session_id: &str) -> std::path::PathBuf {
        agent_dir
            .join("managed-local")
            .join("outcome-retries")
            .join(format!("{session_id}.json"))
    }

    #[test]
    fn failed_confirmation_degrades_instead_of_unspawning_a_running_provider() {
        let (url, requests) = spawn_outcome_server("503 Service Unavailable");
        let agent_dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let notices = DeferredNotices::default();
        {
            let mut transaction =
                ManagedLaunchTransaction::new(&runtime, &url, "device-token", "session-1", "run-1");
            transaction.confirm_or_degrade("Claude", agent_dir.path(), &notices, None);
        }

        let confirm = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(confirm.contains(r#""outcome":"confirmed""#));
        // The provider really started, so dropping an unconfirmed transaction
        // must never report a launch abort. The background retry replays the
        // same confirmation immediately -- a detached launch exits too fast for
        // a delayed first attempt to reach anything -- so assert on what those
        // replays SAY rather than on their absence.
        while let Ok(replay) = requests.recv_timeout(Duration::from_millis(300)) {
            assert!(
                replay.contains(r#""outcome":"confirmed""#),
                "degraded launch replayed something other than its confirmation: {replay}"
            );
        }

        let payload: Value = serde_json::from_slice(
            &std::fs::read(outcome_receipt(agent_dir.path(), "session-1")).unwrap(),
        )
        .unwrap();
        assert_eq!(payload["recovery_exhausted"], json!(false));
        assert_eq!(payload["stage"], json!("confirmation"));
        assert_eq!(payload["coordination_state"], json!("available"));
        assert!(notices
            .drain()
            .iter()
            .any(|message| message.contains("could not record the launch outcome")));
    }

    #[test]
    fn recorded_confirmation_leaves_no_degradation_receipt() {
        let (url, requests) = spawn_outcome_server("200 OK");
        let agent_dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let notices = DeferredNotices::default();
        {
            let mut transaction =
                ManagedLaunchTransaction::new(&runtime, &url, "device-token", "session-2", "run-2");
            transaction.confirm_or_degrade("Claude", agent_dir.path(), &notices, None);
        }

        assert!(requests
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .contains(r#""outcome":"confirmed""#));
        assert!(requests.recv_timeout(Duration::from_millis(250)).is_err());
        assert!(!outcome_receipt(agent_dir.path(), "session-2").exists());
        assert!(notices.drain().is_empty());
    }

    /// An outcome retry outlives the old five-attempt budget, and stops the
    /// moment the provider it describes is gone: the receipt then says
    /// exhausted, so local health stops reporting a recovery with no thread
    /// behind it.
    #[test]
    fn unrecorded_outcome_keeps_retrying_until_the_provider_exits() {
        let (url, requests) = spawn_outcome_server("503 Service Unavailable");
        let agent_dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let notices = DeferredNotices::default();
        let provider_alive = Arc::new(AtomicBool::new(true));
        {
            let mut transaction =
                ManagedLaunchTransaction::new(&runtime, &url, "device-token", "session-9", "run-9");
            transaction.confirm_or_degrade(
                "Claude",
                agent_dir.path(),
                &notices,
                Some(Arc::clone(&provider_alive)),
            );
        }

        // The foreground confirm plus the immediate first replay.
        requests.recv_timeout(Duration::from_secs(5)).unwrap();
        requests.recv_timeout(Duration::from_secs(5)).unwrap();
        // Past the old budget: the retry must still have a live thread behind
        // it, and the receipt must still read as active recovery.
        std::thread::sleep(Duration::from_millis(500));
        let receipt = outcome_receipt(agent_dir.path(), "session-9");
        let payload: Value = serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
        assert_eq!(payload["recovery_exhausted"], json!(false));

        provider_alive.store(false, Ordering::Release);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut settled = false;
        while std::time::Instant::now() < deadline {
            if let Ok(raw) = std::fs::read(&receipt) {
                let payload: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
                if payload["recovery_exhausted"] == json!(true) {
                    settled = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(settled, "a provider exit must settle the outcome receipt");
        assert!(
            notices
                .drain()
                .iter()
                .any(|message| message.contains("exited before its launch outcome was recorded")),
            "the user must be told the outcome was abandoned"
        );
        // Nothing replays it after the settle.
        assert!(requests.recv_timeout(Duration::from_millis(1500)).is_err());
    }

    #[test]
    fn outcome_backoff_outlives_a_slow_write_and_caps() {
        assert!(outcome_backoff(0) <= Duration::from_secs(1));
        assert_eq!(outcome_backoff(3), Duration::from_secs(8));
        assert_eq!(
            outcome_backoff(u32::MAX),
            OUTCOME_RETRY_MAX_BACKOFF,
            "a long outage must settle into a slow poll, not an ever-growing gap"
        );
        // The schedule this replaced was five attempts inside ~15s.
        let legacy_budget: Duration = (0..5)
            .map(|attempt| Duration::from_secs(2u64.pow(attempt)))
            .sum();
        assert!(
            outcome_backoff(6) > legacy_budget,
            "one gap must already outlast the whole schedule that stranded launches"
        );
    }

    /// A decided refusal is not a slow write: a 409 must settle the receipt
    /// instead of replaying the same rejected confirmation every minute.
    #[test]
    fn a_rejected_outcome_stops_replaying_and_settles() {
        let (url, requests) = spawn_outcome_server("409 Conflict");
        let agent_dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let notices = DeferredNotices::default();
        {
            let mut transaction =
                ManagedLaunchTransaction::new(&runtime, &url, "device-token", "session-7", "run-7");
            transaction.confirm_or_degrade("Claude", agent_dir.path(), &notices, None);
        }

        // Only the foreground confirm: a decided refusal is not replayed.
        requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            requests.recv_timeout(Duration::from_millis(1500)).is_err(),
            "a 409 must not be replayed, not even once"
        );

        let payload: Value = serde_json::from_slice(
            &std::fs::read(outcome_receipt(agent_dir.path(), "session-7")).unwrap(),
        )
        .unwrap();
        assert_eq!(payload["recovery_exhausted"], json!(true));
        assert!(notices
            .drain()
            .iter()
            .any(|message| message.contains("launch outcome was rejected")));
    }

    #[test]
    fn authority_requires_expected_transport_and_nonempty_token() {
        let mut response = response("session", "run");
        response.managed_transport = Some("codex_app_server".to_string());
        response.coordination_token = Some("  secret  ".to_string());
        assert_eq!(
            response
                .require_authority("Codex", "codex_app_server")
                .unwrap(),
            "secret"
        );
        assert!(response
            .require_authority("Codex", "claude_channel_bridge")
            .is_err());
        response.coordination_token = Some("  ".to_string());
        assert!(response
            .require_authority("Codex", "codex_app_server")
            .is_err());
    }
}

/// Buffered user-facing notices produced by a background thread while a
/// managed provider TUI owns the shared terminal. Drained and printed only
/// after the child exits and the terminal is restored, so raw text never lands
/// inside the provider's alternate screen.
#[derive(Clone, Default)]
pub struct DeferredNotices(Arc<Mutex<Vec<String>>>);

impl DeferredNotices {
    pub fn push(&self, message: String) {
        if let Ok(mut guard) = self.0.lock() {
            guard.push(message);
        }
    }

    pub fn drain(&self) -> Vec<String> {
        if let Ok(mut guard) = self.0.lock() {
            std::mem::take(&mut *guard)
        } else {
            Vec::new()
        }
    }
}

/// A new Helm launch makes one bounded registration attempt and starts the provider
/// even when it fails, retrying in the background under the same identity (4xx
/// policy or auth failures stop at once, transient ones retry for the provider's
/// lifetime). Coordination authority is never injected into a running bridge
/// later: that would create a mutable credential lifecycle across provider
/// processes for a case a relaunch already covers, so coordination fails closed
/// until relaunch. Notices are buffered (`DeferredNotices`) so the retry thread
/// never writes over the provider's TUI.
pub struct ManagedRegistrationRetry {
    pub provider_alive: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    state: Arc<Mutex<RegistrationRetryState>>,
    // Identify the receipt this handle is responsible for settling, from both
    // `abandon` (used by the facade's detached launch paths) and `Drop`.
    agent_dir: PathBuf,
    session_id: String,
    provider: String,
}

impl ManagedRegistrationRetry {
    fn stop_recovery_as(&self, outcome: RegistrationRetryOutcome) {
        if let Ok(mut state) = self.state.lock() {
            if state.outcome == RegistrationRetryOutcome::Recovering {
                state.outcome = outcome;
                state.stopped_at = Some(chrono::Utc::now().to_rfc3339());
                let _ = record_registration_retry_state(
                    &self.agent_dir,
                    &self.session_id,
                    &self.provider,
                    &state,
                );
            }
        }
        // Publish cancellation only after the terminal reason is durable.
        // Otherwise the retry thread can observe `cancel`, settle `stopped`,
        // and win the mutex before a detached launcher records `abandoned`.
        self.cancel.store(true, Ordering::Release);
    }

    fn stop_recovery(&self) {
        self.stop_recovery_as(RegistrationRetryOutcome::Stopped);
    }

    /// Render an actionable recovery notice after the provider has released the
    /// terminal. Silent when registration recovered cleanly while the session
    /// was running: reporting an hours-old healed startup hiccup on exit adds
    /// noise with nothing for the user to act on.
    pub fn provider_exit_summary(&self) -> Option<String> {
        self.stop_recovery();
        let state = self
            .state
            .lock()
            .map(|value| value.clone())
            .unwrap_or_else(|_| {
                let mut state = RegistrationRetryState::new();
                state.outcome = RegistrationRetryOutcome::Stopped;
                state
            });
        match state.outcome {
            RegistrationRetryOutcome::Recovered => None,
            RegistrationRetryOutcome::Exhausted | RegistrationRetryOutcome::Abandoned => Some(
                format!(
                    "Longhouse: {} ran without managed registration; recovery stopped after {} attempt{}.{}",
                    self.provider,
                    state.attempts,
                    if state.attempts == 1 { "" } else { "s" },
                    state
                        .last_error
                        .as_deref()
                        .map(|error| format!(" Last attempt: {error}."))
                        .unwrap_or_default(),
                ),
            ),
            RegistrationRetryOutcome::Recovering | RegistrationRetryOutcome::Stopped => Some(
                format!(
                    "Longhouse: {} exited before managed registration recovered; retries have stopped after {} attempt{}.{}",
                    self.provider,
                    state.attempts,
                    if state.attempts == 1 { "" } else { "s" },
                    state
                        .last_error
                        .as_deref()
                        .map(|error| format!(" Last attempt: {error}."))
                        .unwrap_or_default(),
                ),
            ),
        }
    }

    /// Give up on recovery from the launcher side. A detached launch returns
    /// immediately and takes the retry thread with it, so the receipt must be
    /// settled here rather than left reporting a recovery that is not running.
    // Used by the `longhouse` launcher binary.
    #[allow(dead_code)]
    pub fn abandon(&self) {
        self.stop_recovery_as(RegistrationRetryOutcome::Abandoned);
    }
}

impl Drop for ManagedRegistrationRetry {
    fn drop(&mut self) {
        self.stop_recovery();
        // The recovery thread is detached and only observes `cancel` between
        // attempts, so a process exiting mid-request kills it with the receipt
        // still reading "recovering" — a durable claim about a thread that no
        // longer exists, and a window this deadline change made longer.
        //
        // Settling here is safe because recovery cannot usefully finish once
        // the provider is gone: confirmation requires a live provider. Both
        // interleavings are benign — if the thread already cleared the receipt
        // there is nothing to settle, and if it is still running its own
        // terminal write supersedes this one.
    }
}

/// Recover a managed launch whose first bounded registration attempt failed.
///
/// The provider is already running locally and owns the terminal, so this must
/// never block the caller and never print directly: notices are buffered until
/// the provider exits. `provider` is the user-facing label used in those
/// notices, so every managed provider reports its own name.
pub fn spawn_managed_registration_retry(
    url: &str,
    token: &str,
    provider: &str,
    payload: serde_json::Value,
    session_id: &str,
    notices: DeferredNotices,
    agent_dir: PathBuf,
) -> ManagedRegistrationRetry {
    spawn_managed_registration_retry_with_hook(
        url, token, provider, payload, session_id, notices, agent_dir, None,
    )
}

pub fn spawn_managed_registration_retry_with_hook(
    url: &str,
    token: &str,
    provider: &str,
    payload: serde_json::Value,
    session_id: &str,
    notices: DeferredNotices,
    agent_dir: PathBuf,
    on_recovered: Option<Arc<dyn Fn(&ManagedLaunchResponse) + Send + Sync>>,
) -> ManagedRegistrationRetry {
    spawn_registration_retry(
        url,
        token,
        provider,
        payload,
        session_id,
        notices,
        agent_dir,
        on_recovered,
        false,
    )
}

/// Register a run that resumes a session whose previous run died unobserved.
///
/// The Runtime Host refuses a second current run with 409 until the dead run's
/// control lease lapses and a resume attempt retires it, so here a conflict is
/// a wait, not a verdict. A fresh launch keeps treating it as final.
pub fn spawn_managed_resume_registration_retry(
    url: &str,
    token: &str,
    provider: &str,
    payload: serde_json::Value,
    session_id: &str,
    notices: DeferredNotices,
    agent_dir: PathBuf,
    on_recovered: Option<Arc<dyn Fn(&ManagedLaunchResponse) + Send + Sync>>,
) -> ManagedRegistrationRetry {
    spawn_registration_retry(
        url,
        token,
        provider,
        payload,
        session_id,
        notices,
        agent_dir,
        on_recovered,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_registration_retry(
    url: &str,
    token: &str,
    provider: &str,
    payload: serde_json::Value,
    session_id: &str,
    notices: DeferredNotices,
    agent_dir: PathBuf,
    on_recovered: Option<Arc<dyn Fn(&ManagedLaunchResponse) + Send + Sync>>,
    conflict_is_transient: bool,
) -> ManagedRegistrationRetry {
    let url = url.to_string();
    let token = token.to_string();
    let provider = provider.to_string();
    let session_id = session_id.to_string();
    let provider_alive = Arc::new(AtomicBool::new(false));
    let cancel = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(RegistrationRetryState::new()));
    let provider_alive_for_thread = Arc::clone(&provider_alive);
    let cancel_for_thread = Arc::clone(&cancel);
    let state_for_thread = Arc::clone(&state);
    let retry_agent_dir = agent_dir.clone();
    let retry_provider = provider.clone();
    let retry_session_id = session_id.clone();
    let on_recovered_for_thread = on_recovered;
    // Publish the degraded state before the provider takes over the terminal.
    // Local health runs in a different process, so it can only see this launch
    // as degraded through a durable receipt; process liveness is not proof that
    // control exists.
    let initial_state = state
        .lock()
        .map(|value| value.clone())
        .unwrap_or_else(|_| RegistrationRetryState::new());
    if let Err(error) =
        record_registration_retry_state(&agent_dir, &session_id, &provider, &initial_state)
    {
        notices.push(format!(
            "Longhouse warning: could not record {provider} launch recovery state: {error:#}"
        ));
    }
    std::thread::spawn(move || {
        let settle = |outcome: RegistrationRetryOutcome, error: Option<String>| {
            if let Ok(mut state) = state_for_thread.lock() {
                // The launcher may have settled the receipt while an HTTP
                // attempt was in flight. Preserve that more specific reason;
                // a late retry-thread wakeup must not turn `abandoned` into
                // `stopped` and erase the fact that the provider can remain
                // alive without registration.
                if state.outcome != RegistrationRetryOutcome::Recovering {
                    return;
                }
                state.outcome = outcome;
                if error.is_some() {
                    state.last_error = error;
                }
                state.stopped_at = Some(chrono::Utc::now().to_rfc3339());
                let _ = record_registration_retry_state(&agent_dir, &session_id, &provider, &state);
            }
        };
        // Recovery lasts as long as the provider does. The old loop gave up
        // after five attempts inside ~15 seconds, which is shorter than a single
        // slow write on this route — so a host that answered a minute later, or
        // a session that outlived a brief blip, was stranded unregistered for
        // its whole life with nothing left running to converge it.
        let mut attempt = 0_u32;
        loop {
            if cancel_for_thread.load(Ordering::Acquire) {
                settle(RegistrationRetryOutcome::Stopped, None);
                return;
            }
            // Provider launchers set this only after their control driver is
            // usable. For providers whose process is immediately usable it is
            // set right after spawn; OMP sets it after native identity binding.
            // Registration before that point would adopt an unready session.
            let mut waited_for_provider = Duration::ZERO;
            while !provider_alive_for_thread.load(Ordering::Acquire) {
                if cancel_for_thread.load(Ordering::Acquire) {
                    settle(RegistrationRetryOutcome::Stopped, None);
                    return;
                }
                if waited_for_provider >= PROVIDER_READY_WAIT_CAP {
                    settle(
                        RegistrationRetryOutcome::Exhausted,
                        Some("provider never became ready before registration".to_string()),
                    );
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
                waited_for_provider += Duration::from_millis(100);
            }
            let Ok(runtime) = tokio::runtime::Runtime::new() else {
                settle(
                    RegistrationRetryOutcome::Exhausted,
                    Some("could not create the local retry runtime".to_string()),
                );
                return;
            };
            if let Ok(mut state) = state_for_thread.lock() {
                state.attempts = attempt.saturating_add(1);
                state.last_attempt_at = Some(chrono::Utc::now().to_rfc3339());
                let _ = record_registration_retry_state(&agent_dir, &session_id, &provider, &state);
            }
            let result = register_managed_launch_with_timeout(
                &runtime,
                &url,
                &token,
                &format!("{provider} degraded"),
                &payload,
                Some(&session_id),
                RECOVERY_REGISTRATION_TIMEOUT,
            );
            if cancel_for_thread.load(Ordering::Acquire) {
                settle(RegistrationRetryOutcome::Stopped, None);
                return;
            }
            match result {
                Ok(response) => {
                    if response.provider_session_id.as_deref()
                        != payload
                            .get("provider_session_id")
                            .and_then(|value| value.as_str())
                    {
                        notices.push(format!(
                            "Longhouse warning: degraded {provider} registration returned a different provider identity"
                        ));
                        let _transaction = ManagedLaunchTransaction::new(
                            &runtime,
                            &url,
                            &token,
                            &response.session_id,
                            &response.run_id,
                        );
                        settle(
                            RegistrationRetryOutcome::Exhausted,
                            Some("Runtime Host returned a different provider identity".to_string()),
                        );
                    } else {
                        if let Some(on_recovered) = on_recovered_for_thread.as_ref() {
                            on_recovered(&response);
                        }
                        let mut transaction = ManagedLaunchTransaction::new(
                            &runtime,
                            &url,
                            &token,
                            &response.session_id,
                            &response.run_id,
                        );
                        // Wait for the provider to reach ready. The old fixed
                        // 10s cutoff aborted launches whose bridge merely
                        // started slowly under load, which contradicts
                        // recovering for the life of the provider; `cancel` is
                        // the real end-of-life signal, and the cap below only
                        // exists so a leaked handle cannot wait forever.
                        let mut waited = Duration::ZERO;
                        while waited < PROVIDER_READY_WAIT_CAP {
                            if cancel_for_thread.load(Ordering::Acquire) {
                                settle(RegistrationRetryOutcome::Stopped, None);
                                return;
                            }
                            if provider_alive_for_thread.load(Ordering::Acquire) {
                                // Registration itself succeeded, so the
                                // registration receipt is finished either way.
                                // A failed confirmation is a weaker
                                // degradation with its own receipt and its own
                                // retry -- and must never abort a provider that
                                // is running, which is what dropping this
                                // transaction unconfirmed would have posted.
                                transaction.confirm_or_degrade(
                                    &provider,
                                    &agent_dir,
                                    &notices,
                                    Some(Arc::clone(&provider_alive_for_thread)),
                                );
                                if let Ok(mut state) = state_for_thread.lock() {
                                    state.outcome = RegistrationRetryOutcome::Recovered;
                                    state.recovered_at = Some(chrono::Utc::now().to_rfc3339());
                                }
                                clear_registration_retry(&agent_dir, &session_id);
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(100));
                            waited += Duration::from_millis(100);
                        }
                        notices.push(format!(
                            "Longhouse warning: {provider} never became ready after its registration recovered"
                        ));
                        settle(
                            RegistrationRetryOutcome::Exhausted,
                            Some(
                                "provider never became ready after registration recovered"
                                    .to_string(),
                            ),
                        );
                    }
                    return;
                }
                Err(error)
                    if registration_failure_is_retryable(&error)
                        || (conflict_is_transient && registration_failure_is_conflict(&error)) =>
                {
                    let summary =
                        registration_failure_summary(&error, RECOVERY_REGISTRATION_TIMEOUT);
                    if let Ok(mut state) = state_for_thread.lock() {
                        state.last_error = Some(summary);
                        let _ = record_registration_retry_state(
                            &agent_dir,
                            &session_id,
                            &provider,
                            &state,
                        );
                    }
                    let backoff = recovery_backoff(attempt);
                    let mut slept = Duration::ZERO;
                    while slept < backoff {
                        if cancel_for_thread.load(Ordering::Acquire) {
                            // The provider exited mid-backoff. Settle the
                            // receipt: returning without it left health reading
                            // a recovery that no longer had a thread behind it.
                            settle(RegistrationRetryOutcome::Stopped, None);
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(200));
                        slept += Duration::from_millis(200);
                    }
                    attempt = attempt.saturating_add(1);
                }
                Err(error) => {
                    settle(
                        RegistrationRetryOutcome::Exhausted,
                        Some(registration_failure_summary(
                            &error,
                            RECOVERY_REGISTRATION_TIMEOUT,
                        )),
                    );
                }
            }
        }
    });
    ManagedRegistrationRetry {
        provider_alive,
        cancel,
        state,
        agent_dir: retry_agent_dir,
        session_id: retry_session_id,
        provider: retry_provider,
    }
}
