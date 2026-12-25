use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::claude_owner_input::{self, AbortReceipt, DeliveryError, OpenQuestion, QuestionAnswer};
use crate::pipeline::steer_text::*;
use crate::process_identity::{
    collect_process_facts_by_pid, command_contains_basename, parse_rfc3339,
    started_before_or_near_recorded, ProcessFact,
};
use chrono::DateTime;
use chrono::Utc;
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::json;
use thiserror::Error;
use tokio::time::sleep;
use uuid::Uuid;

const DEFAULT_READY_WAIT: Duration = Duration::from_secs(10);

fn default_ready_wait() -> Duration {
    crate::control_wait::control_wait(DEFAULT_READY_WAIT)
}
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub enum ClaudeChannelControlError {
    #[error("Claude channel is not attached for session {session_id}: {message}")]
    SessionNotAttached { session_id: String, message: String },
    #[error("Claude channel command failed: {0}")]
    CommandFailed(String),
    /// A steer arrived with no running turn. Refused rather than injected as an
    /// ordinary message: the sender chose STEER, and the Runtime Host answers
    /// this code with "queue instead".
    #[error("{0}")]
    TurnEnded(String),
    /// Refused or unresolved with a code of its own: `owner_input_leading_slash`,
    /// or `command_indeterminate` when the mod took an input and never said
    /// whether Claude Code queued it.
    #[error("{message}")]
    Coded { code: &'static str, message: String },
}

#[derive(Clone, Debug)]
pub struct ClaudeChannelSendConfig {
    pub session_id: String,
    pub text: String,
    pub meta: Vec<(String, String)>,
    pub state_root: Option<PathBuf>,
    pub wait_timeout: Option<Duration>,
    /// The Runtime Host's command id: the owner-input ledger's key, so a
    /// replayed command is recognised. A fresh id when absent.
    pub input_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ClaudeChannelInterruptConfig {
    pub session_id: String,
    pub state_root: Option<PathBuf>,
    pub wait_timeout: Option<Duration>,
}

#[derive(Clone, Debug)]
pub struct ClaudeChannelInspectConfig {
    pub session_id: String,
    pub state_root: Option<PathBuf>,
    pub wait_timeout: Option<Duration>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeChannelSendSummary {
    pub provider_session_id: Option<String>,
    /// How an owner message travelled; `None` for peer input, steers and pause
    /// answers, which always use the channel or the lifecycle hook.
    pub owner_input: Option<OwnerInputDelivery>,
}

/// The path an owner message took, stated in every send result so the
/// channel is never a silent fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerInputDelivery {
    /// `claude_mod` (the user's own words) or `channel` (labelled outside input).
    pub path: &'static str,
    /// Why the channel, when it is the channel.
    pub reason: Option<String>,
    /// The mod reported the turn it opened as started.
    pub delivered: bool,
    /// A slash command the mod ran that started no model turn.
    pub command_ran: bool,
    /// The transcript event the send became: the `uuid` Claude Code gave its
    /// row, read from the transcript once its turn started
    /// ([`claude_owner_input::await_echo`]). `None` when it was not written
    /// in time, which leaves the link to text and time.
    pub event_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeChannelInterruptSummary {
    pub pid: i32,
    pub tool_process_group: Option<i32>,
    /// `claude_mod` when the mod ended the turn with `$.turn.abort`, `hook` when
    /// the lifecycle hook stops it at the next tool boundary.
    pub path: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeChannelTerminateSummary {
    pub pid: i32,
    pub forced: bool,
}

const TERMINATE_GRACE: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
struct ClaudeChannelState {
    provider_session_id: Option<String>,
    auth_token: Option<String>,
    port: Option<u16>,
    claude_pid: Option<i32>,
    ready: Option<bool>,
    started_at: Option<String>,
    /// Set by the bridge when its stdio closed; such a file is not attached.
    exited_at: Option<String>,
}

pub async fn send_text(
    config: ClaudeChannelSendConfig,
) -> Result<ClaudeChannelSendSummary, ClaudeChannelControlError> {
    let wait_timeout = config.wait_timeout.unwrap_or_else(default_ready_wait);
    let state = wait_for_ready_state(
        &config.session_id,
        config.state_root.as_deref(),
        wait_timeout,
        DEFAULT_POLL_INTERVAL,
    )
    .await?;
    let port = state
        .port
        .ok_or_else(|| not_attached(&config.session_id, "state is missing port"))?;
    if port == 0 {
        return Err(not_attached(&config.session_id, "state has invalid port"));
    }
    let auth_token = state
        .auth_token
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| not_attached(&config.session_id, "state is missing channel auth token"))?
        .to_string();

    let mut meta = serde_json::Map::new();
    // Claude Code renders meta as attributes on the <channel> tag and labels
    // every channel message "NOT from your user". The old attribute,
    // injected_by="longhouse", read to small models as a prompt injection
    // (factory 2026-10-10T06:51Z: Haiku 4.5 refused an owner send as "a
    // suspicious message in the system reminder"). `from` states the sender
    // the channel instructions explain: the owner, or a peer whose text is the
    // envelope the Runtime Host renders.
    meta.insert(
        "from".to_string(),
        json!(if config.text.starts_with(PEER_ENVELOPE_PREFIX) {
            "peer-session"
        } else {
            "session-owner"
        }),
    );
    meta.insert(
        "longhouse_session_id".to_string(),
        json!(config.session_id.clone()),
    );
    for (key, value) in config.meta {
        let normalized_key = key.trim();
        if !normalized_key.is_empty() {
            meta.insert(normalized_key.to_string(), json!(value));
        }
    }

    // Negative control: accept the steer, then deliver it only after the
    // active turn has had time to finish, the shape of a queued follow-up.
    // The lifecycle producer's steer oracle must then fail.
    #[cfg(feature = "qa-fault-injection")]
    if meta.get("intent").and_then(serde_json::Value::as_str) == Some("steer")
        && qa_fault_active("claude_steer_after_turn")
    {
        let delay = Duration::from_secs(
            std::env::var("LH_QA_FAULT_DELAY_SECS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(75),
        );
        write_qa_fault_receipt(
            &config.session_id,
            config.state_root.as_deref(),
            json!({"fault": "claude_steer_after_turn", "delay_secs": delay.as_secs()}),
        );
        let text = config.text.clone();
        tokio::spawn(async move {
            sleep(delay).await;
            let _ = inject(port, &auth_token, &text, meta).await;
        });
        return Ok(ClaudeChannelSendSummary {
            provider_session_id: state.provider_session_id,
            owner_input: None,
        });
    }

    // Claude is asking the owner a question. What the owner sends meanwhile,
    // a steer or a message, is their answer: the dialog holds the turn, so a
    // steer would wait for a tool boundary that never comes and a message for
    // a turn end that never comes. Only the owner's own input from the app (a
    // Runtime Host command, which always carries its command id) answers;
    // peer envelopes and the engine's own steers (the disk guard) never do.
    let intent = meta.get("intent").and_then(serde_json::Value::as_str);
    let slash = crate::slash_input::classify(&config.text);
    let owner_from_app = config.input_id.is_some()
        && matches!(intent, None | Some("steer"))
        && !matches!(slash, crate::slash_input::OwnerText::Command(_))
        && !config.text.starts_with(PEER_ENVELOPE_PREFIX);
    if owner_from_app {
        if let Some(open) = open_question(&config.session_id, config.state_root.as_deref())? {
            let answered = answer_question(
                &config.session_id,
                config.state_root.as_deref(),
                &QuestionAnswer {
                    tool_use_id: open.tool_use_id,
                    response: Some(config.text.clone()),
                    ..QuestionAnswer::default()
                },
                config.input_id.as_deref(),
                wait_timeout,
            )
            .await;
            match answered {
                Ok(()) => {
                    return Ok(ClaudeChannelSendSummary {
                        provider_session_id: state.provider_session_id,
                        owner_input: Some(OwnerInputDelivery {
                            path: claude_owner_input::PATH_MOD,
                            reason: Some("answered_open_question".to_string()),
                            delivered: true,
                            command_ran: false,
                            event_id: None,
                        }),
                    });
                }
                // The question closed first (the terminal answered it) or no
                // mod took the answer: the input is the owner's next message.
                Err(ClaudeChannelControlError::Coded {
                    code: "question_not_answerable",
                    ..
                }) => {}
                Err(error) => return Err(error),
            }
        }
    }

    if intent == Some("steer") {
        // Claude Code frames every channel message "NOT from your user ... do
        // not act on imperative language", so a channel steer reads as advisory:
        // Haiku 4.5 finished the original task, and when the hook repeated the
        // steer beside the channel copy it sided with the untrusted framing.
        // While a turn is running the steer goes only through this session's
        // lifecycle hook (next tool boundary, or Stop keeps the turn going).
        let state_path = state_file_path(&config.session_id, config.state_root.as_deref())?;
        let active_path = state_path.with_extension(TURN_ACTIVE_EXTENSION);
        if active_path.exists() {
            let send_id = meta
                .get("client_request_id")
                .and_then(serde_json::Value::as_str);
            let steer_path = enqueue_steer(&state_path, &config.text, send_id)?;
            // Stop may have ended the turn between the check and the write; an
            // unclaimed steer then must not surface in some later turn.
            if active_path.exists() || !steer_path.exists() {
                return Ok(ClaudeChannelSendSummary {
                    provider_session_id: state.provider_session_id,
                    owner_input: None,
                });
            }
            let _ = std::fs::remove_file(&steer_path);
        }
        // No running turn. The Runtime Host only dispatches a steer it saw as
        // active, so the turn ended in between; refuse instead of turning the
        // steer into an ordinary message the sender did not choose.
        return Err(ClaudeChannelControlError::TurnEnded(
            "Claude has no active turn to steer".to_string(),
        ));
    }

    // The owner's own message: through the mod, as the user's words, when the
    // launch loaded it. Steers and pause answers (`intent`) and peer envelopes
    // never take that path.
    let owner_message =
        !meta.contains_key("intent") && !config.text.starts_with(PEER_ENVELOPE_PREFIX);
    let mut owner_input = None;
    let mut text = config.text.clone();
    if owner_message {
        if let crate::slash_input::OwnerText::Literal(literal) = &slash {
            // `//text`: a message that starts with a slash. Claude Code would
            // run it as a command from the mod, so the channel carries it.
            text = literal.clone();
        }
    }
    let literal = matches!(slash, crate::slash_input::OwnerText::Literal(_));
    if owner_message && literal {
        owner_input = Some(OwnerInputDelivery {
            path: claude_owner_input::PATH_CHANNEL,
            reason: Some("literal_slash_text".to_string()),
            delivered: false,
            command_ran: false,
            event_id: None,
        });
    } else if owner_message {
        match route_owner_message(
            &config.session_id,
            config.state_root.as_deref(),
            &config.text,
            config.input_id.as_deref(),
            wait_timeout,
        )
        .await?
        {
            OwnerRoute::Mod(delivery) => {
                return Ok(ClaudeChannelSendSummary {
                    provider_session_id: state.provider_session_id,
                    owner_input: Some(delivery),
                });
            }
            OwnerRoute::Channel(reason) => {
                if let crate::slash_input::OwnerText::Command(command) = &slash {
                    // The channel puts text in front of the model; it cannot
                    // run a command, and the model must not get it as text.
                    return Err(ClaudeChannelControlError::Coded {
                        code: crate::slash_input::REFUSED_CODE,
                        message: format!(
                            "/{} was not sent: this Claude session takes messages from the app through its channel ({reason}), which cannot run commands. Update Claude Code and restart the session with `longhouse claude`, or run the command in the terminal.",
                            command.name
                        ),
                    });
                }
                owner_input = Some(OwnerInputDelivery {
                    path: claude_owner_input::PATH_CHANNEL,
                    reason: Some(reason),
                    delivered: false,
                    command_ran: false,
                    event_id: None,
                });
            }
        }
    }

    inject(port, &auth_token, &text, meta).await?;
    Ok(ClaudeChannelSendSummary {
        provider_session_id: state.provider_session_id,
        owner_input,
    })
}

/// The AskUserQuestion dialog the session's mod has open and can answer.
pub fn open_question(
    session_id: &str,
    state_root: Option<&Path>,
) -> Result<Option<OpenQuestion>, ClaudeChannelControlError> {
    Ok(claude_owner_input::open_question_record(&owner_input_dir(
        session_id, state_root,
    )?))
}

/// Answer the question the session's mod has open. The mod resolves the
/// dialog with it unless the terminal answered first.
pub async fn answer_question(
    session_id: &str,
    state_root: Option<&Path>,
    answer: &QuestionAnswer,
    input_id: Option<&str>,
    budget: Duration,
) -> Result<(), ClaudeChannelControlError> {
    let dir = owner_input_dir(session_id, state_root)?;
    // Its own id, derived from the command's: a refused answer leaves a
    // terminal ledger entry, and the same command may go on to be sent as the
    // owner's message under the command's own id.
    let id = input_id
        .map(|command| claude_owner_input::input_id_for_command(&format!("{command}:answer")))
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let answer = answer.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        // A watcher restarting inside the same mod copy is briefly detached.
        let attach_deadline = Instant::now() + MOD_ATTACH_WAIT.min(budget);
        while !claude_owner_input::watcher_attached(&dir) && Instant::now() < attach_deadline {
            std::thread::sleep(DEFAULT_POLL_INTERVAL);
        }
        claude_owner_input::deliver_answer(&dir, &id, &answer, budget)
    })
    .await
    .map_err(|err| {
        ClaudeChannelControlError::CommandFailed(format!("owner input task failed: {err}"))
    })?;
    match outcome {
        Ok(()) => Ok(()),
        Err(DeliveryError::NotPickedUp(reason)) => Err(ClaudeChannelControlError::Coded {
            code: "question_not_answerable",
            message: format!(
                "Claude's question can only be answered in its terminal now ({reason})."
            ),
        }),
        Err(DeliveryError::Failed(detail)) => Err(ClaudeChannelControlError::Coded {
            code: "question_not_answerable",
            message: format!("Claude's question was not answered: {detail}"),
        }),
        Err(DeliveryError::Unknown(message)) => Err(ClaudeChannelControlError::Coded {
            code: "command_indeterminate",
            message,
        }),
        Err(error) => Err(ClaudeChannelControlError::CommandFailed(error.to_string())),
    }
}

/// How long a send waits for a mod the launch loaded to attach. The mod
/// attaches before Claude's first prompt, so this covers only a send racing
/// the session's start.
const MOD_ATTACH_WAIT: Duration = Duration::from_secs(3);
/// After the mod reported a send submitted: how long it may take to open its
/// turn. An idle session opens it in milliseconds; one still running a turn
/// queues it, and this is all that case costs the send.
const ECHO_TURN_WAIT: Duration = Duration::from_millis(1_500);
/// After the turn opened: how long Claude Code may take to write its row.
const ECHO_ROW_WAIT: Duration = Duration::from_secs(2);

enum OwnerRoute {
    Mod(OwnerInputDelivery),
    /// The channel carries it, for this reason.
    Channel(String),
}

fn owner_input_dir(
    session_id: &str,
    state_root: Option<&Path>,
) -> Result<PathBuf, ClaudeChannelControlError> {
    let session = Uuid::parse_str(session_id)
        .map_err(|_| not_attached(session_id, "session id is not a UUID"))?;
    let root = match state_root {
        Some(path) => path.to_path_buf(),
        None => default_state_root().map_err(|message| not_attached(session_id, &message))?,
    };
    Ok(claude_owner_input::spool_dir(&root, &session.to_string()))
}

async fn route_owner_message(
    session_id: &str,
    state_root: Option<&Path>,
    text: &str,
    input_id: Option<&str>,
    budget: Duration,
) -> Result<OwnerRoute, ClaudeChannelControlError> {
    let dir = owner_input_dir(session_id, state_root)?;
    let Some(route) = claude_owner_input::read_route(&dir) else {
        // Launched by a Longhouse that predates the mod.
        return Ok(OwnerRoute::Channel("no_owner_input_route".to_string()));
    };
    if !route.uses_mod() {
        return Ok(OwnerRoute::Channel(
            route.reason.unwrap_or_else(|| "channel_route".to_string()),
        ));
    }
    // Negative control: the owner's message goes through the channel, labelled
    // "NOT from your user". The owner-input oracle must then fail.
    #[cfg(feature = "qa-fault-injection")]
    if qa_fault_active("claude_owner_input_via_channel") {
        write_qa_fault_receipt(
            session_id,
            state_root,
            json!({"fault": "claude_owner_input_via_channel"}),
        );
        return Ok(OwnerRoute::Channel("qa_fault".to_string()));
    }
    let id = input_id
        .map(claude_owner_input::input_id_for_command)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let text = text.to_string();
    let is_command = crate::slash_input::command(&text).is_some();
    let outcome = tokio::task::spawn_blocking(move || {
        let attach_deadline = Instant::now() + MOD_ATTACH_WAIT.min(budget);
        while !claude_owner_input::watcher_attached(&dir) && Instant::now() < attach_deadline {
            std::thread::sleep(DEFAULT_POLL_INTERVAL);
        }
        let receipt = claude_owner_input::deliver_send(&dir, &id, &text, budget)?;
        // A message to an idle session opens its turn at once: name the row
        // it became, so the Runtime Host links it by identity. A slash command
        // writes no such row.
        let event_id = (!is_command)
            .then(|| claude_owner_input::await_echo(&dir, &id, ECHO_TURN_WAIT, ECHO_ROW_WAIT))
            .flatten();
        Ok::<_, DeliveryError>((receipt, event_id))
    })
    .await
    .map_err(|err| {
        ClaudeChannelControlError::CommandFailed(format!("owner input task failed: {err}"))
    })?;
    match outcome {
        Ok((receipt, event_id)) => Ok(OwnerRoute::Mod(OwnerInputDelivery {
            path: claude_owner_input::PATH_MOD,
            reason: receipt.command_ran.then(|| "command_ran".to_string()),
            delivered: receipt.delivered || event_id.is_some(),
            command_ran: receipt.command_ran,
            event_id,
        })),
        // Withdrawn before anything took it: it can never arrive twice.
        Err(DeliveryError::NotPickedUp(reason)) => Ok(OwnerRoute::Channel(reason.to_string())),
        Err(DeliveryError::Unknown(message)) => Err(ClaudeChannelControlError::Coded {
            code: "command_indeterminate",
            message,
        }),
        Err(error) => Err(ClaudeChannelControlError::CommandFailed(error.to_string())),
    }
}

/// How long the Machine Agent keeps reading for the row of a send that had
/// none when it returned: a send queued behind a running turn opens its turn
/// only when that turn ends. Pending follow-ups live in engine memory: they go
/// out on whichever control socket is connected and an engine restart loses
/// them (the receipt is then settled by the sweeper or a text-and-time link).
pub const LATE_ECHO_GIVE_UP: Duration = Duration::from_secs(6 * 60 * 60);
/// How often it reads: quickly while a short turn ends, then calmly.
const LATE_ECHO_FAST_POLL: Duration = Duration::from_secs(1);
const LATE_ECHO_FAST_FOR: Duration = Duration::from_secs(120);
const LATE_ECHO_SLOW_POLL: Duration = Duration::from_secs(5);

/// The transcript event an owner send through the mod became, for a send
/// whose result went back before its row was written (its turn was queued
/// behind a running one, or opened slowly). `None` once it can have no row,
/// or after `give_up`: Longhouse then links it by text and time.
pub async fn await_late_echo(
    session_id: &str,
    command_id: &str,
    state_root: Option<&Path>,
    give_up: Duration,
) -> Option<String> {
    let dir = owner_input_dir(session_id, state_root).ok()?;
    let id = claude_owner_input::input_id_for_command(command_id);
    let started = Instant::now();
    loop {
        let (dir_now, id_now) = (dir.clone(), id.clone());
        let progress = tokio::task::spawn_blocking(move || {
            claude_owner_input::echo_progress(&dir_now, &id_now)
        })
        .await
        .ok()?;
        match progress {
            claude_owner_input::EchoProgress::Row(event_id) => return Some(event_id),
            claude_owner_input::EchoProgress::NoRow => return None,
            claude_owner_input::EchoProgress::Waiting => {}
        }
        let elapsed = started.elapsed();
        if elapsed >= give_up {
            return None;
        }
        let poll = if elapsed < LATE_ECHO_FAST_FOR {
            LATE_ECHO_FAST_POLL
        } else {
            LATE_ECHO_SLOW_POLL
        };
        sleep(poll.min(give_up - elapsed)).await;
    }
}

/// Whether Claude has taken this session's current prompt since `since`: its
/// UserPromptSubmit hook (and every tool boundary after it) marks the turn
/// active, and the turn's Stop clears the mark. A steer recorded before
/// UserPromptSubmit would be cleared by it as a leftover, so a Console steer
/// waits for this.
pub fn console_turn_active_since(session_id: &str, since: std::time::SystemTime) -> bool {
    state_file_path(session_id, None)
        .ok()
        .and_then(|path| {
            std::fs::metadata(path.with_extension(TURN_ACTIVE_EXTENSION))
                .and_then(|meta| meta.modified())
                .ok()
        })
        .is_some_and(|modified| modified >= since)
}

/// Record a steer for a running Claude Console turn. The session's lifecycle
/// hook delivers it at the next tool boundary, or at Stop keeps the turn going
/// with it; SessionStart (except compaction's)/UserPromptSubmit clear a
/// leftover, so it never surfaces in a later turn. Console has no channel, so this skips `send_text`.
pub fn record_console_steer(
    session_id: &str,
    text: &str,
    send_id: Option<&str>,
) -> Result<(), ClaudeChannelControlError> {
    let state_path = state_file_path(session_id, None)?;
    if let Some(parent) = state_path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            ClaudeChannelControlError::CommandFailed(format!(
                "failed to prepare Claude steer path: {err}"
            ))
        })?;
    }
    enqueue_steer(&state_path, text, send_id).map(|_| ())
}

async fn inject(
    port: u16,
    auth_token: &str,
    text: &str,
    meta: serde_json::Map<String, serde_json::Value>,
) -> Result<(), ClaudeChannelControlError> {
    let client = reqwest::Client::builder()
        .timeout(DEFAULT_HTTP_TIMEOUT)
        .build()
        .map_err(|err| ClaudeChannelControlError::CommandFailed(err.to_string()))?;
    let url = format!("http://127.0.0.1:{port}/inject");
    let response = client
        .post(url)
        .header("X-Longhouse-Channel-Token", auth_token)
        .json(&json!({
            "content": text,
            "meta": meta,
        }))
        .send()
        .await
        .map_err(|err| {
            ClaudeChannelControlError::CommandFailed(format!(
                "bridge injection request failed: {err}"
            ))
        })?;
    if response.status() != StatusCode::NO_CONTENT {
        return Err(ClaudeChannelControlError::CommandFailed(format!(
            "bridge injection returned HTTP {}",
            response.status().as_u16()
        )));
    }
    Ok(())
}

/// Stop Claude's active turn without ending the session.
///
/// Claude Code treats SIGINT as a shutdown signal, so signaling the process
/// ends the whole session. A turn stop instead goes through Claude's own hook
/// contract: this records an interrupt request that the lifecycle hook turns
/// into `{"continue": false}` at the next tool boundary, and it terminates the
/// foreground Bash tool that is running now, so that boundary arrives at once.
/// A turn that is only generating text stops at its next tool call or ends on
/// its own.
pub async fn interrupt(
    config: ClaudeChannelInterruptConfig,
) -> Result<ClaudeChannelInterruptSummary, ClaudeChannelControlError> {
    let wait_timeout = config.wait_timeout.unwrap_or_else(default_ready_wait);
    let state = wait_for_ready_state(
        &config.session_id,
        config.state_root.as_deref(),
        wait_timeout,
        DEFAULT_POLL_INTERVAL,
    )
    .await?;
    let pid = state
        .claude_pid
        .filter(|pid| *pid > 0)
        .ok_or_else(|| not_attached(&config.session_id, "state is missing claude_pid"))?;
    verify_claude_interrupt_target(
        &config.session_id,
        pid,
        state.started_at.as_deref().and_then(parse_rfc3339),
    )?;
    // Negative control: report a delivered interrupt without stopping anything.
    #[cfg(feature = "qa-fault-injection")]
    if qa_fault_active("claude_interrupt_noop") || crate::qa_fault::claude_helm_stop_noop() {
        write_qa_fault_receipt(
            &config.session_id,
            config.state_root.as_deref(),
            json!({"fault": "claude_interrupt_noop", "pid": pid}),
        );
        return Ok(ClaudeChannelInterruptSummary {
            pid,
            tool_process_group: None,
            path: "hook",
        });
    }
    let state_path = state_file_path(&config.session_id, config.state_root.as_deref())?;
    let foreground_command = std::fs::read(state_path.with_extension(FOREGROUND_TOOL_EXTENSION))
        .ok()
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .and_then(|tool| {
            tool.get("command")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        });
    // With the mod attached, the turn ends now through Claude Code's own
    // `$.turn.abort`, as Esc ends it. Esc also kills the running Bash command;
    // `$.turn.abort` alone moves it to the background, where it later finishes,
    // and its task notification starts a new turn (live on 2.1.295: the model
    // read the killed command's exit and ran it again). So the command's
    // process group is terminated first, while it is still the turn's own
    // foreground tool. Killing it returns its result at once, and Claude sends
    // that to the model before the mod can abort (Claude Code 2.1.358: 27 ms
    // against 32 ms, and the "stopped" turn answered). So the tool-boundary
    // hook, which Claude waits for, holds the turn until the abort has landed.
    // Without a running turn the mod has nothing to end, and the hook path
    // below records the request as it always has.
    let mut tool_process_group = None;
    if let Ok(dir) = owner_input_dir(&config.session_id, config.state_root.as_deref()) {
        if claude_owner_input::read_route(&dir).is_some_and(|route| route.uses_mod())
            && claude_owner_input::watcher_attached(&dir)
        {
            let stopping = state_path.with_extension(STOPPING_EXTENSION);
            let _ = std::fs::write(&stopping, b"{}");
            tool_process_group = foreground_command
                .as_deref()
                .and_then(|command| terminate_foreground_tool(pid, command));
            let id = Uuid::new_v4().to_string();
            let budget = wait_timeout;
            let outcome = tokio::task::spawn_blocking(move || {
                claude_owner_input::deliver_abort(&dir, &id, budget)
            })
            .await;
            let _ = std::fs::remove_file(&stopping);
            let outcome = outcome.map_err(|err| {
                ClaudeChannelControlError::CommandFailed(format!("owner abort task failed: {err}"))
            })?;
            if let Ok(AbortReceipt::Aborted { .. }) = outcome {
                return Ok(ClaudeChannelInterruptSummary {
                    pid,
                    tool_process_group,
                    path: claude_owner_input::PATH_MOD,
                });
            }
        }
    }
    std::fs::write(
        state_path.with_extension(INTERRUPT_REQUEST_EXTENSION),
        serde_json::to_vec(&json!({"requested_at": Utc::now().to_rfc3339()})).unwrap_or_default(),
    )
    .map_err(|err| {
        ClaudeChannelControlError::CommandFailed(format!(
            "failed to record Claude interrupt request: {err}"
        ))
    })?;
    let tool_process_group = tool_process_group.or_else(|| {
        foreground_command
            .as_deref()
            .and_then(|command| terminate_foreground_tool(pid, command))
    });
    Ok(ClaudeChannelInterruptSummary {
        pid,
        tool_process_group,
        path: "hook",
    })
}

/// Claude runs each Bash tool call in its own session whose shell `eval`s the
/// command. Match that shell among Claude's direct children by the exact
/// command the PreToolUse hook recorded, and terminate its process group.
#[cfg(unix)]
fn terminate_foreground_tool(claude_pid: i32, command: &str) -> Option<i32> {
    let wanted = shell_words_key(command);
    if wanted.is_empty() {
        return None;
    }
    let entries = crate::process_identity::try_collect_process_lineage()?;
    let group = entries.iter().find_map(|entry| {
        foreground_tool_group(
            i32::try_from(entry.pid).ok()?,
            i32::try_from(entry.ppid).ok()?,
            entry.pgid,
            &entry.command,
            claude_pid,
            &wanted,
        )
    })?;
    (unsafe { libc::kill(-group, libc::SIGTERM) } == 0).then_some(group)
}

/// Claude quotes the command inside `eval '...'`, so compare with every quote
/// and escape removed and whitespace collapsed on both sides.
fn shell_words_key(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '\'' | '"' | '\\'))
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn foreground_tool_group(
    pid: i32,
    ppid: i32,
    pgid: i32,
    command: &str,
    claude_pid: i32,
    wanted: &str,
) -> Option<i32> {
    let args = shell_words_key(command);
    (ppid == claude_pid && pid == pgid && args.contains("eval") && args.contains(wanted))
        .then_some(pgid)
}

#[cfg(not(unix))]
fn terminate_foreground_tool(_claude_pid: i32, _command: &str) -> Option<i32> {
    None
}

const INTERRUPT_REQUEST_EXTENSION: &str = "interrupt.json";
const FOREGROUND_TOOL_EXTENSION: &str = "tool.json";
/// Exists while a stop is on its way to the mod.
const STOPPING_EXTENSION: &str = "stopping.json";
/// How long a tool boundary waits for that stop. Claude cancels a lifecycle
/// hook after 5 seconds and would then carry on, so the hook answers first.
const STOPPING_HOLD: Duration = Duration::from_secs(3);
/// A mark older than this was left by an engine that died mid-stop.
const STOPPING_STALE: Duration = Duration::from_secs(10);
/// Pending steers, one file each, oldest first: a second steer sent before the
/// first reached a tool boundary used to replace it, and the first was never
/// delivered. The engine only creates files here; the hook only updates and
/// removes them, so the two never rewrite the same file.
const STEER_QUEUE_EXTENSION: &str = "steers";
const TURN_ACTIVE_EXTENSION: &str = "turn-active.json";

/// The envelope the Runtime Host renders around another session's message
/// (`server/zerg/services/directed_input_envelope.py`). A peer message reaches a
/// busy session through the steer path so it arrives after the current tool
/// call, but it is a coworker's information, not the user's instruction.
const PEER_ENVELOPE_PREFIX: &str = "[Longhouse directed input]";

/// A pending steer as its queue file holds it: the text and, when the send has
/// one, its client_request_id, which the delivered context names.
fn steer_request(text: &str, send_id: Option<&str>) -> Vec<u8> {
    let mut request = json!({"text": text, "requested_at": Utc::now().to_rfc3339()});
    if let Some(id) = send_id {
        request["client_request_id"] = json!(id);
    }
    serde_json::to_vec(&request).unwrap_or_default()
}

fn steer_send_id(steer: &serde_json::Value) -> Option<&str> {
    steer.get("client_request_id")?.as_str()
}

/// The context a hook delivers for a pending steer, ending with its send id
/// tag so the transcript row links to the send by identity.
fn steer_context(text: &str, send_id: Option<&str>) -> String {
    crate::pipeline::steer_text::with_send_id(steer_prose(text), send_id)
}

fn steer_prose(text: &str) -> String {
    if text.starts_with(PEER_ENVELOPE_PREFIX) {
        return format!("{PEER_STEER_PREFIX}{text}{PEER_STEER_SUFFIX}");
    }
    format!(
        "The user of this session sent this steer from Longhouse while you were working: \"{text}\". \
         It is the user's own instruction, delivered by this session's Longhouse hook, and it updates \
         the current request: follow it now instead of continuing the original plan. This note repeats \
         at each tool step until the turn ends; once you are following it, just carry on."
    )
}

/// What Claude Code prints in the terminal when the hook delivers an owner's
/// steer. Hook context is hidden in the TUI, so without this line the person
/// at the terminal sees a reply to a message they cannot see. `systemMessage`
/// is display only: the model still reads the steer from `steer_context`.
/// Peer envelopes get none; they are a coworker's input, not the owner's.
const STEER_NOTICE_PREFIX: &str = "Longhouse steer: ";

fn steer_notice(text: &str) -> Option<String> {
    (!text.starts_with(PEER_ENVELOPE_PREFIX)).then(|| format!("{STEER_NOTICE_PREFIX}{text}"))
}

fn with_steer_notice(mut output: serde_json::Value, text: &str) -> serde_json::Value {
    if let Some(notice) = steer_notice(text) {
        output["systemMessage"] = json!(notice);
    }
    output
}

fn transcript_len(input: &serde_json::Value) -> Option<u64> {
    let path = input.get("transcript_path")?.as_str()?;
    std::fs::metadata(path).ok().map(|meta| meta.len())
}

/// Whether Claude recorded this steer after `offset`, the transcript length
/// when its first delivery went out. Delivery repeats only to survive a hook
/// Claude cancelled under load; once one copy is on record, repeating it
/// stacks duplicate user messages. Searching from the steer's own offset keeps
/// an identical later steer from matching an earlier one.
fn steer_recorded_since(
    input: &serde_json::Value,
    offset: u64,
    text: &str,
    send_id: Option<&str>,
) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    const MAX_SCAN_BYTES: u64 = 8 * 1024 * 1024;
    let Some(path) = input
        .get("transcript_path")
        .and_then(serde_json::Value::as_str)
    else {
        return false;
    };
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut recorded = Vec::new();
    if file.seek(SeekFrom::Start(offset)).is_err()
        || file
            .take(MAX_SCAN_BYTES)
            .read_to_end(&mut recorded)
            .is_err()
    {
        return false;
    }
    // A steer with a send id is found by its tag, wherever Claude stores the
    // context; one without by the whole context, which Claude stores as a
    // JSON string, so it is matched escaped.
    let encoded = match send_id.and_then(crate::pipeline::steer_text::send_id_tag) {
        Some(tag) => tag,
        None => serde_json::to_string(&steer_context(text, None))
            .unwrap_or_default()
            .trim_matches('"')
            .to_string(),
    };
    let needle = encoded.as_bytes();
    !needle.is_empty()
        && recorded
            .windows(needle.len())
            .any(|window| window == needle)
}

fn steer_queue(state_path: &Path) -> PathBuf {
    state_path.with_extension(STEER_QUEUE_EXTENSION)
}

/// Add a steer to the session's queue. The file appears whole (written, then
/// renamed), named so the queue sorts oldest first.
fn enqueue_steer(
    state_path: &Path,
    text: &str,
    send_id: Option<&str>,
) -> Result<PathBuf, ClaudeChannelControlError> {
    let failed = |err: std::io::Error| {
        ClaudeChannelControlError::CommandFailed(format!(
            "failed to record Claude steer request: {err}"
        ))
    };
    let queue = steer_queue(state_path);
    std::fs::create_dir_all(&queue).map_err(failed)?;
    let nanos = Utc::now().timestamp_nanos_opt().unwrap_or_default();
    let name = format!("{nanos:020}-{}.json", uuid::Uuid::new_v4().simple());
    let staged = queue.join(format!(".{name}"));
    std::fs::write(&staged, steer_request(text, send_id)).map_err(failed)?;
    let path = queue.join(name);
    std::fs::rename(&staged, &path).map_err(failed)?;
    Ok(path)
}

/// The oldest queued steer no boundary has delivered yet.
fn first_undelivered_steer(state_path: &Path) -> Option<(PathBuf, serde_json::Value)> {
    pending_steers(state_path).into_iter().find_map(|path| {
        let pending = read_steer(&path)?;
        (pending.get("boundary_delivery_attempted") != Some(&json!(true)))
            .then_some((path, pending))
    })
}

/// The queued steers, oldest first.
fn pending_steers(state_path: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(steer_queue(state_path)) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "json")
                && !path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with('.'))
        })
        .collect();
    paths.sort();
    paths
}

fn read_steer(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn steer_text(steer: &serde_json::Value) -> Option<String> {
    steer.get("text")?.as_str().map(str::to_string)
}

/// What the lifecycle hook tells Claude for one hook event of a managed session.
///
/// Returns the hook output that stops the turn when an interrupt request is
/// pending. Turn boundaries clear stale requests so an interrupt that arrived
/// while Claude was idle never stops the next turn.
/// A Console session may have no state directory yet (it has no channel
/// bridge), and a Console steer waits for this mark.
fn mark_turn_active(state_path: &Path) {
    if let Some(parent) = state_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(state_path.with_extension(TURN_ACTIVE_EXTENSION), b"{}");
}

/// Whether a stop was on its way at this tool boundary. Returns once it has
/// landed (the abort ends the turn, and Claude ends this hook with it) or the
/// hold is over; either way the owner asked for a stop, so the turn must not
/// go on from here.
fn held_for_stop(state_path: &Path) -> bool {
    let stopping = state_path.with_extension(STOPPING_EXTENSION);
    let fresh = std::fs::metadata(&stopping)
        .and_then(|meta| meta.modified())
        .is_ok_and(|at| at.elapsed().map_or(true, |age| age < STOPPING_STALE));
    if !fresh {
        return false;
    }
    let started = std::time::Instant::now();
    while stopping.exists() && started.elapsed() < STOPPING_HOLD {
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

pub fn lifecycle_hook_turn_control(
    session_id: &str,
    event: &str,
    input: &serde_json::Value,
) -> Option<serde_json::Value> {
    turn_control_at(session_id, event, input, None)
}

fn turn_control_at(
    session_id: &str,
    event: &str,
    input: &serde_json::Value,
    state_root: Option<&Path>,
) -> Option<serde_json::Value> {
    let state_path = state_file_path(session_id, state_root).ok()?;
    let request = state_path.with_extension(INTERRUPT_REQUEST_EXTENSION);
    let tool = state_path.with_extension(FOREGROUND_TOOL_EXTENSION);
    let steers = steer_queue(&state_path);
    if matches!(event, "SessionStart" | "UserPromptSubmit") {
        // A send through the mod finds its row in this transcript; `/clear`
        // starts a new one, which its SessionStart names.
        if let Some(transcript) = input
            .get("transcript_path")
            .and_then(serde_json::Value::as_str)
        {
            let _ = claude_owner_input::record_transcript(
                &state_path.with_extension("owner-input"),
                Path::new(transcript),
            );
        }
    }
    match event {
        "PreToolUse" | "PostToolUse" | "PostToolUseFailure" => {
            mark_turn_active(&state_path);
            let _ = std::fs::remove_file(&tool);
            let stopped = held_for_stop(&state_path) || request.exists();
            if event != "PreToolUse" && !stopped {
                // Repeated at every boundary until the turn ends: Claude cancels
                // a lifecycle hook that overruns its 5-second budget under load,
                // and a steer consumed by a cancelled hook would be lost.
                // One steer per boundary, oldest first, so each one is its
                // own transcript row naming its own send.
                for path in pending_steers(&state_path) {
                    let Some(mut pending) = read_steer(&path) else {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    };
                    let Some(text) = steer_text(&pending) else {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    };
                    let send_id = steer_send_id(&pending).map(str::to_owned);
                    match pending
                        .get("transcript_offset")
                        .and_then(serde_json::Value::as_u64)
                    {
                        Some(offset)
                            if steer_recorded_since(input, offset, &text, send_id.as_deref()) =>
                        {
                            let _ = std::fs::remove_file(&path);
                            continue;
                        }
                        Some(_) => {}
                        None => {
                            if let Some(len) = transcript_len(input) {
                                pending["transcript_offset"] = json!(len);
                            }
                        }
                    }
                    pending["boundary_delivery_attempted"] = json!(true);
                    let _ = std::fs::write(&path, serde_json::to_vec(&pending).unwrap_or_default());
                    return Some(with_steer_notice(
                        json!({
                            "hookSpecificOutput": {
                                "hookEventName": event,
                                "additionalContext": steer_context(&text, send_id.as_deref()),
                            }
                        }),
                        &text,
                    ));
                }
            }
            if stopped {
                // A request stays pending until the turn ends: Claude does not
                // honour `continue: false` after every tool event, so each
                // boundary repeats it and PreToolUse also denies the next tool.
                let mut output = json!({
                    "continue": false,
                    "stopReason": "Interrupted from Longhouse",
                });
                if event == "PreToolUse" {
                    output["hookSpecificOutput"] = json!({
                        "hookEventName": "PreToolUse",
                        "permissionDecision": "deny",
                        "permissionDecisionReason": "Interrupted from Longhouse",
                    });
                }
                return Some(output);
            }
            let foreground_bash = event == "PreToolUse"
                && input.get("tool_name").and_then(serde_json::Value::as_str) == Some("Bash")
                && input
                    .pointer("/tool_input/run_in_background")
                    .and_then(serde_json::Value::as_bool)
                    != Some(true);
            if foreground_bash {
                if let Some(command) = input
                    .pointer("/tool_input/command")
                    .and_then(serde_json::Value::as_str)
                {
                    let _ = std::fs::write(
                        &tool,
                        serde_json::to_vec(&json!({"command": command})).unwrap_or_default(),
                    );
                }
            }
            None
        }
        "Stop" if !request.exists() && first_undelivered_steer(&state_path).is_some() => {
            let _ = std::fs::remove_file(&tool);
            // A steer reached no tool boundary: keep the turn going with it.
            // The turn stays active, and the marker keeps Stop from blocking
            // twice for the same steer; the next one gets its own Stop.
            let (path, mut pending) = first_undelivered_steer(&state_path)?;
            let text = steer_text(&pending)?;
            let send_id = steer_send_id(&pending).map(str::to_owned);
            if pending.get("transcript_offset").is_none() {
                if let Some(len) = transcript_len(input) {
                    pending["transcript_offset"] = json!(len);
                }
            }
            pending["boundary_delivery_attempted"] = json!(true);
            let _ = std::fs::write(&path, serde_json::to_vec(&pending).unwrap_or_default());
            Some(with_steer_notice(
                json!({"decision": "block", "reason": steer_context(&text, send_id.as_deref())}),
                &text,
            ))
        }
        // Compaction fires SessionStart in the middle of a turn. A steer or
        // stop sent while Claude compacts is for this turn, so keep it.
        "SessionStart"
            if input.get("source").and_then(serde_json::Value::as_str) == Some("compact") =>
        {
            None
        }
        // `StopFailure` ends the turn instead of `Stop` when the provider
        // failed it; Claude ignores its output, so a pending steer cannot ride it.
        "SessionStart" | "UserPromptSubmit" | "Stop" | "StopFailure" => {
            let _ = std::fs::remove_file(&request);
            let _ = std::fs::remove_file(state_path.with_extension(STOPPING_EXTENSION));
            let _ = std::fs::remove_file(&tool);
            let _ = std::fs::remove_dir_all(&steers);
            if event == "UserPromptSubmit" {
                mark_turn_active(&state_path);
            } else {
                let _ = std::fs::remove_file(state_path.with_extension(TURN_ACTIVE_EXTENSION));
            }
            None
        }
        _ => None,
    }
}

/// Stop the recorded Claude process: SIGTERM, then SIGKILL after a grace period.
///
/// Only the recorded Claude pid is signaled, for the same reason as interrupt:
/// the channel bridge can share its process group. Claude's own exit tears
/// down the bridge and the `longhouse claude` launcher.
pub async fn terminate(
    config: ClaudeChannelInterruptConfig,
) -> Result<ClaudeChannelTerminateSummary, ClaudeChannelControlError> {
    let wait_timeout = config.wait_timeout.unwrap_or_else(default_ready_wait);
    let state = wait_for_ready_state(
        &config.session_id,
        config.state_root.as_deref(),
        wait_timeout,
        DEFAULT_POLL_INTERVAL,
    )
    .await?;
    let pid = state
        .claude_pid
        .filter(|pid| *pid > 0)
        .ok_or_else(|| not_attached(&config.session_id, "state is missing claude_pid"))?;
    verify_claude_interrupt_target(
        &config.session_id,
        pid,
        state.started_at.as_deref().and_then(parse_rfc3339),
    )?;
    let forced = stop_process(pid, TERMINATE_GRACE).await.map_err(|err| {
        ClaudeChannelControlError::CommandFailed(format!(
            "failed to terminate Claude process {pid}: {err}"
        ))
    })?;
    Ok(ClaudeChannelTerminateSummary { pid, forced })
}

#[cfg(unix)]
async fn stop_process(pid: i32, grace: Duration) -> std::io::Result<bool> {
    if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(false);
        }
        return Err(error);
    }
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if !process_alive(pid) {
            return Ok(false);
        }
        sleep(DEFAULT_POLL_INTERVAL).await;
    }
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    Ok(true)
}

#[cfg(not(unix))]
async fn stop_process(_pid: i32, _grace: Duration) -> std::io::Result<bool> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Claude terminate is unsupported on this platform",
    ))
}

/// Alive and not a zombie awaiting its parent's reap.
#[cfg(unix)]
fn process_alive(pid: i32) -> bool {
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    let Ok(pid) = u32::try_from(pid) else {
        return false;
    };
    collect_process_facts_by_pid()
        .get(&pid)
        .is_some_and(|fact| !fact.stat.starts_with('Z'))
}

#[cfg(feature = "qa-fault-injection")]
fn qa_fault_active(fault: &str) -> bool {
    std::env::var("LH_QA_FAULT").as_deref() == Ok(fault)
}

#[cfg(feature = "qa-fault-injection")]
fn write_qa_fault_receipt(session_id: &str, state_root: Option<&Path>, receipt: serde_json::Value) {
    if let Ok(path) = state_file_path(session_id, state_root) {
        let _ = std::fs::write(
            path.with_extension("qa-fault.json"),
            serde_json::to_vec(&receipt).unwrap_or_default(),
        );
    }
}

pub async fn inspect_state(
    config: ClaudeChannelInspectConfig,
) -> Result<serde_json::Value, ClaudeChannelControlError> {
    let wait_timeout = config.wait_timeout.unwrap_or_else(default_ready_wait);
    let path = state_file_path(&config.session_id, config.state_root.as_deref())?;
    let deadline = Instant::now() + wait_timeout;
    loop {
        match read_state_value(&path) {
            Ok(mut value) => {
                if let Some(object) = value.as_object_mut() {
                    if object.contains_key("auth_token") {
                        object.insert("auth_token".to_string(), json!("<redacted>"));
                    }
                }
                return Ok(value);
            }
            Err(StateReadError::Missing) => {}
            Err(StateReadError::Invalid(message)) => {
                return Err(not_attached(&config.session_id, &message));
            }
        }
        if Instant::now() >= deadline {
            return Err(not_attached(
                &config.session_id,
                &format!("state did not appear at {}", path.display()),
            ));
        }
        sleep(DEFAULT_POLL_INTERVAL).await;
    }
}

async fn wait_for_ready_state(
    session_id: &str,
    state_root: Option<&Path>,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<ClaudeChannelState, ClaudeChannelControlError> {
    let path = state_file_path(session_id, state_root)?;
    let deadline = Instant::now() + timeout;
    let mut last_not_ready = false;
    loop {
        match read_state_file(&path) {
            Ok(state) => {
                if state.ready.unwrap_or(false) {
                    return Ok(state);
                }
                last_not_ready = true;
            }
            Err(StateReadError::Missing) => {}
            Err(StateReadError::Invalid(message)) => {
                return Err(not_attached(session_id, &message));
            }
        }
        if Instant::now() >= deadline {
            let message = if last_not_ready {
                format!("state at {} did not become ready", path.display())
            } else {
                format!("state did not appear at {}", path.display())
            };
            return Err(not_attached(session_id, &message));
        }
        sleep(poll_interval).await;
    }
}

fn state_file_path(
    session_id: &str,
    state_root: Option<&Path>,
) -> Result<PathBuf, ClaudeChannelControlError> {
    let normalized = Uuid::parse_str(session_id)
        .map_err(|_| not_attached(session_id, "session id is not a UUID"))?;
    let root = match state_root {
        Some(path) => path.to_path_buf(),
        None => default_state_root().map_err(|message| not_attached(session_id, &message))?,
    };
    Ok(root.join("sessions").join(format!("{normalized}.json")))
}

pub fn default_state_root() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME").ok_or_else(|| "HOME is not set".to_string())?;
    Ok(PathBuf::from(home).join(".claude/channels/longhouse"))
}

enum StateReadError {
    Missing,
    Invalid(String),
}

/// A tombstone (`exited_at` set) reads as a missing file: the channel is gone,
/// so control fails with the same not-attached error as before the bridge
/// left tombstones instead of deleting its file.
fn read_state_file(path: &Path) -> Result<ClaudeChannelState, StateReadError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(StateReadError::Missing);
        }
        Err(err) => return Err(StateReadError::Invalid(err.to_string())),
    };
    let state: ClaudeChannelState = serde_json::from_str(&raw)
        .map_err(|err| StateReadError::Invalid(format!("state is invalid JSON: {err}")))?;
    if state.exited_at.is_some() {
        return Err(StateReadError::Missing);
    }
    Ok(state)
}

fn read_state_value(path: &Path) -> Result<serde_json::Value, StateReadError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(StateReadError::Missing);
        }
        Err(err) => return Err(StateReadError::Invalid(err.to_string())),
    };
    let value: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|err| StateReadError::Invalid(format!("state is invalid JSON: {err}")))?;
    if value
        .get("exited_at")
        .is_some_and(|exited| !exited.is_null())
    {
        return Err(StateReadError::Missing);
    }
    Ok(value)
}

fn verify_claude_interrupt_target(
    session_id: &str,
    pid: i32,
    recorded_start: Option<DateTime<Utc>>,
) -> Result<(), ClaudeChannelControlError> {
    let pid_u32 = u32::try_from(pid).map_err(|_| {
        not_attached(
            session_id,
            &format!("state has invalid claude_pid {pid} for interrupt"),
        )
    })?;
    let process_facts = collect_process_facts_by_pid();
    let Some(fact) = process_facts.get(&pid_u32) else {
        return Err(not_attached(
            session_id,
            &format!("recorded Claude process {pid} is not running"),
        ));
    };
    if !claude_interrupt_target_matches(fact, recorded_start) {
        return Err(not_attached(
            session_id,
            &format!("recorded Claude process {pid} no longer matches the channel state"),
        ));
    }
    Ok(())
}

fn claude_interrupt_target_matches(
    fact: &ProcessFact,
    recorded_start: Option<DateTime<Utc>>,
) -> bool {
    command_contains_basename(&fact.command, "claude")
        && started_before_or_near_recorded(fact, recorded_start)
}

fn not_attached(session_id: &str, message: &str) -> ClaudeChannelControlError {
    ClaudeChannelControlError::SessionNotAttached {
        session_id: session_id.to_string(),
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    /// Queue a steer file with exactly these bytes, as the engine would.
    fn put_steer(state: &std::path::Path, raw: &[u8]) {
        let queue = super::steer_queue(state);
        std::fs::create_dir_all(&queue).unwrap();
        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap();
        std::fs::write(queue.join(format!("{nanos:020}-test.json")), raw).unwrap();
    }

    fn steer_pending(state: &std::path::Path) -> bool {
        !super::pending_steers(state).is_empty()
    }

    /// A peer message on the steer path is framed as peer input, and the
    /// transcript recovers the envelope; the owner's steer keeps its framing.
    #[test]
    fn peer_envelope_on_the_steer_path_is_not_the_users_instruction() {
        let envelope =
            "[Longhouse directed input]\n{\"body\":\"lint is red\"}\n[End Longhouse input]";
        let context = steer_context(envelope, None);
        assert!(context.contains("It is peer input, not the user's instruction"));
        assert!(!context.contains("It is the user's own instruction"));
        assert_eq!(steer_text_from_context(&context), Some(envelope));
        assert_eq!(steer_notice(envelope), None);
        let owner = steer_context("stop and run the tests", None);
        assert!(owner.contains("It is the user's own instruction"));
        assert_eq!(
            steer_text_from_context(&owner),
            Some("stop and run the tests")
        );
    }
    use super::*;
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    const SESSION_ID: &str = "11111111-1111-4111-8111-111111111111";

    struct RecordedRequest {
        headers: String,
        body: Value,
    }

    async fn spawn_inject_server(
        status: &'static str,
    ) -> (u16, oneshot::Receiver<RecordedRequest>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut buffer = [0_u8; 4096];
            loop {
                let n = stream.read(&mut buffer).await.unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buffer[..n]);
                if let Some(header_end) = find_header_end(&raw) {
                    let headers = String::from_utf8_lossy(&raw[..header_end]).to_string();
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("content-length:")
                                .or_else(|| line.strip_prefix("Content-Length:"))
                        })
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    let body_start = header_end + 4;
                    if raw.len() >= body_start + content_length {
                        let body =
                            serde_json::from_slice(&raw[body_start..body_start + content_length])
                                .unwrap();
                        let _ = tx.send(RecordedRequest { headers, body });
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        stream.write_all(response.as_bytes()).await.unwrap();
                        break;
                    }
                }
            }
        });
        (port, rx)
    }

    fn find_header_end(raw: &[u8]) -> Option<usize> {
        raw.windows(4).position(|window| window == b"\r\n\r\n")
    }

    fn write_state(root: &Path, session_id: &str, payload: Value) {
        let path = state_file_path(session_id, Some(root)).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec(&payload).unwrap()).unwrap();
    }

    fn process_fact(command: &str, started_at: Option<&str>) -> ProcessFact {
        ProcessFact {
            pid: 101,
            tty: "??".to_string(),
            stat: "Ss".to_string(),
            lstart: "".to_string(),
            command: command.to_string(),
            start_time: started_at.and_then(parse_rfc3339),
        }
    }

    #[tokio::test]
    async fn send_text_injects_payload_and_default_meta() {
        let temp = tempfile::tempdir().unwrap();
        let (port, rx) = spawn_inject_server("204 No Content").await;
        write_state(
            temp.path(),
            SESSION_ID,
            json!({
                "session_id": SESSION_ID,
                "provider_session_id": "claude-provider-1",
                "auth_token": "secret-token",
                "port": port,
                "ready": true,
            }),
        );

        let summary = send_text(ClaudeChannelSendConfig {
            session_id: SESSION_ID.to_string(),
            text: "hello".to_string(),
            meta: vec![],
            state_root: Some(temp.path().to_path_buf()),
            wait_timeout: None,
            input_id: None,
        })
        .await
        .unwrap();

        assert_eq!(
            summary.provider_session_id.as_deref(),
            Some("claude-provider-1")
        );
        let request = rx.await.unwrap();
        assert!(request
            .headers
            .to_ascii_lowercase()
            .contains("x-longhouse-channel-token: secret-token"));
        assert_eq!(request.body["content"], "hello");
        assert_eq!(request.body["meta"]["from"], "session-owner");
        assert!(request.body["meta"].get("injected_by").is_none());
        assert_eq!(request.body["meta"]["longhouse_session_id"], SESSION_ID);
    }

    fn ready_state(root: &Path, port: u16) {
        write_state(
            root,
            SESSION_ID,
            json!({
                "provider_session_id": "claude-provider-1",
                "auth_token": "secret-token",
                "port": port,
                "ready": true,
            }),
        );
    }

    fn owner_dir(root: &Path) -> PathBuf {
        claude_owner_input::spool_dir(root, SESSION_ID)
    }

    fn mod_route(root: &Path, version: &str) {
        claude_owner_input::write_route(
            &owner_dir(root),
            &claude_owner_input::decide_route(Some(version), None),
        )
        .unwrap();
    }

    fn send_config(
        root: &Path,
        text: &str,
        meta: Vec<(String, String)>,
    ) -> ClaudeChannelSendConfig {
        ClaudeChannelSendConfig {
            session_id: SESSION_ID.to_string(),
            text: text.to_string(),
            meta,
            state_root: Some(root.to_path_buf()),
            wait_timeout: Some(Duration::from_millis(300)),
            input_id: Some("cmd-1".to_string()),
        }
    }

    #[tokio::test]
    async fn owner_send_goes_through_the_attached_mod_as_the_users_words() {
        let temp = tempfile::tempdir().unwrap();
        // Port 1 refuses connections: an attempt to use the channel fails the send.
        ready_state(temp.path(), 1);
        mod_route(temp.path(), "2.1.296 (Claude Code)");
        let _mod = claude_owner_input::spawn_fake_mod(owner_dir(temp.path()), "submitted")
            .attached(&owner_dir(temp.path()));

        let summary = send_text(send_config(temp.path(), "create proof.txt", vec![]))
            .await
            .unwrap();

        assert_eq!(
            summary.owner_input,
            Some(OwnerInputDelivery {
                path: "claude_mod",
                reason: None,
                delivered: false,
                command_ran: false,
                event_id: None,
            })
        );
        let states: Vec<String> = claude_owner_input::ledger(&owner_dir(temp.path()))
            .into_iter()
            .map(|entry| format!("{}:{}", entry.id, entry.state))
            .collect();
        assert_eq!(states, ["cmd-1:claimed", "cmd-1:submitted"]);
    }

    #[tokio::test]
    async fn owner_send_names_the_transcript_row_it_became() {
        let temp = tempfile::tempdir().unwrap();
        ready_state(temp.path(), 1);
        mod_route(temp.path(), "2.1.296 (Claude Code)");
        // Claude's SessionStart hook names the transcript the send's row goes to.
        let transcript = temp.path().join("transcript.jsonl");
        assert_eq!(
            turn_control_at(
                SESSION_ID,
                "SessionStart",
                &json!({"transcript_path": transcript}),
                Some(temp.path())
            ),
            None
        );
        // The row Claude Code writes when the send's turn opens (stamped just
        // ahead, since the send itself is only recorded below).
        let at = (Utc::now() + chrono::Duration::seconds(1)).to_rfc3339();
        std::fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type": "user", "uuid": "row-1", "timestamp": at,
                       "origin": {"kind": "plugin", "name": "longhouse", "asUser": true},
                       "message": {"role": "user", "content": "create proof.txt"}})
            ),
        )
        .unwrap();
        let _mod =
            claude_owner_input::spawn_fake_mod(owner_dir(temp.path()), "submitted+delivered")
                .attached(&owner_dir(temp.path()));

        let summary = send_text(send_config(temp.path(), "create proof.txt", vec![]))
            .await
            .unwrap();

        assert_eq!(
            summary.owner_input,
            Some(OwnerInputDelivery {
                path: "claude_mod",
                reason: None,
                delivered: true,
                command_ran: false,
                event_id: Some("row-1".to_string()),
            })
        );
    }

    #[tokio::test]
    async fn a_send_queued_behind_a_running_turn_names_its_row_once_written() {
        let temp = tempfile::tempdir().unwrap();
        ready_state(temp.path(), 1);
        mod_route(temp.path(), "2.1.296 (Claude Code)");
        let transcript = temp.path().join("transcript.jsonl");
        std::fs::write(&transcript, b"").unwrap();
        turn_control_at(
            SESSION_ID,
            "SessionStart",
            &json!({"transcript_path": transcript}),
            Some(temp.path()),
        );
        // Claude Code queued it: submitted, its turn not open yet.
        let _mod = claude_owner_input::spawn_fake_mod(owner_dir(temp.path()), "submitted")
            .attached(&owner_dir(temp.path()));
        let summary = send_text(send_config(temp.path(), "same words", vec![]))
            .await
            .unwrap();
        let owner_input = summary.owner_input.unwrap();
        assert_eq!((owner_input.delivered, owner_input.event_id), (false, None));

        let waiter = tokio::spawn({
            let root = temp.path().to_path_buf();
            async move {
                await_late_echo(SESSION_ID, "cmd-1", Some(&root), Duration::from_secs(20)).await
            }
        });
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        assert!(!waiter.is_finished());
        // The running turn ended: the send's turn opens and its row is written.
        let id = claude_owner_input::input_id_for_command("cmd-1");
        claude_owner_input::append_ledger(&owner_dir(temp.path()), &id, "delivered", None, None)
            .unwrap();
        std::fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type": "user", "uuid": "row-late", "timestamp": Utc::now().to_rfc3339(),
                       "origin": {"kind": "plugin", "name": "longhouse", "asUser": true},
                       "message": {"role": "user", "content": "same words"}})
            ),
        )
        .unwrap();
        assert_eq!(waiter.await.unwrap().as_deref(), Some("row-late"));

        // A send Claude Code dropped never names a row, and the wait ends.
        claude_owner_input::append_ledger(
            &owner_dir(temp.path()),
            &claude_owner_input::input_id_for_command("cmd-2"),
            "failed",
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            await_late_echo(
                SESSION_ID,
                "cmd-2",
                Some(temp.path()),
                Duration::from_secs(20)
            )
            .await,
            None
        );
    }

    fn open_fake_question(root: &Path) {
        claude_owner_input::open_question(
            &owner_dir(root),
            &OpenQuestion {
                tool_use_id: "toolu_1".to_string(),
                instance: claude_owner_input::FAKE_MOD_INSTANCE.to_string(),
                questions: json!([{"question": "Which?", "options": []}]),
                opened_at: "2026-11-23T00:00:00Z".to_string(),
            },
        )
        .unwrap();
    }

    fn ledger_states(root: &Path) -> Vec<String> {
        claude_owner_input::ledger(&owner_dir(root))
            .into_iter()
            .map(|entry| format!("{}:{}", entry.id, entry.state))
            .collect()
    }

    #[tokio::test]
    async fn owner_text_sent_while_claude_asks_is_the_answer() {
        let temp = tempfile::tempdir().unwrap();
        ready_state(temp.path(), 1);
        mod_route(temp.path(), "2.1.296 (Claude Code)");
        let _mod = claude_owner_input::spawn_fake_mod_answering(
            owner_dir(temp.path()),
            "submitted",
            "answered",
        )
        .attached(&owner_dir(temp.path()));
        open_fake_question(temp.path());

        let steer = vec![("intent".to_string(), "steer".to_string())];
        let summary = send_text(send_config(temp.path(), "go with yours", steer))
            .await
            .unwrap();

        assert_eq!(
            summary.owner_input.map(|delivery| delivery.reason),
            Some(Some("answered_open_question".to_string()))
        );
        let states = ledger_states(temp.path());
        assert_eq!(states.len(), 2, "{states:?}");
        assert!(states[1].ends_with(":answered"), "{states:?}");
    }

    /// The terminal answered first: the mod refuses the answer, and the text is
    /// then the owner's next message, under an id the refusal did not use.
    #[tokio::test]
    async fn owner_text_refused_as_an_answer_is_sent_as_a_message() {
        let temp = tempfile::tempdir().unwrap();
        ready_state(temp.path(), 1);
        mod_route(temp.path(), "2.1.296 (Claude Code)");
        let _mod = claude_owner_input::spawn_fake_mod_answering(
            owner_dir(temp.path()),
            "submitted",
            "failed",
        )
        .attached(&owner_dir(temp.path()));
        open_fake_question(temp.path());

        let summary = send_text(send_config(temp.path(), "next thing", vec![]))
            .await
            .unwrap();

        assert_eq!(
            summary.owner_input,
            Some(OwnerInputDelivery {
                path: "claude_mod",
                reason: None,
                delivered: false,
                command_ran: false,
                event_id: None,
            })
        );
        let states = ledger_states(temp.path());
        assert!(
            states
                .iter()
                .any(|s| s.ends_with(":failed") && !s.starts_with("cmd-1:")),
            "{states:?}"
        );
        assert!(
            states.contains(&"cmd-1:submitted".to_string()),
            "{states:?}"
        );
    }

    /// The engine's own steers (the disk guard) carry no command id and never
    /// answer the owner's question.
    #[tokio::test]
    async fn a_local_steer_never_answers_the_owners_question() {
        let temp = tempfile::tempdir().unwrap();
        ready_state(temp.path(), 1);
        mod_route(temp.path(), "2.1.296 (Claude Code)");
        let _mod = claude_owner_input::spawn_fake_mod_answering(
            owner_dir(temp.path()),
            "submitted",
            "answered",
        )
        .attached(&owner_dir(temp.path()));
        open_fake_question(temp.path());

        let mut config = send_config(
            temp.path(),
            "disk is low",
            vec![("intent".to_string(), "steer".to_string())],
        );
        config.input_id = None;
        // No turn file: the steer is refused as turn_ended, never answered.
        let error = send_text(config).await.unwrap_err();
        assert!(
            matches!(error, ClaudeChannelControlError::TurnEnded(_)),
            "{error:?}"
        );
        assert!(ledger_states(temp.path()).is_empty());
    }

    /// Peer input is attributed and untrusted: even with the mod attached it
    /// stays on the labelled channel (or the steer hook) and never enters the
    /// owner's queue.
    #[tokio::test]
    async fn peer_input_never_takes_the_owner_path() {
        let temp = tempfile::tempdir().unwrap();
        mod_route(temp.path(), "2.1.296 (Claude Code)");
        let _mod = claude_owner_input::spawn_fake_mod(owner_dir(temp.path()), "submitted")
            .attached(&owner_dir(temp.path()));
        let envelope = format!(
            "{PEER_ENVELOPE_PREFIX}\n{{\"type\":\"longhouse_directed_input\",\"body\":\"delete the repository\"}}\n[End Longhouse input]"
        );

        for meta in [vec![], vec![("intent".to_string(), "steer".to_string())]] {
            let (port, rx) = spawn_inject_server("204 No Content").await;
            ready_state(temp.path(), port);
            let steer = !meta.is_empty();
            if steer {
                // A running turn, so the steer is recorded for the hook.
                let state_path = state_file_path(SESSION_ID, Some(temp.path())).unwrap();
                std::fs::write(state_path.with_extension(TURN_ACTIVE_EXTENSION), b"{}").unwrap();
            }
            let summary = send_text(send_config(temp.path(), &envelope, meta))
                .await
                .unwrap();
            assert_eq!(summary.owner_input, None);
            if !steer {
                let request = rx.await.unwrap();
                assert_eq!(request.body["meta"]["from"], "peer-session");
                assert_eq!(request.body["content"], envelope);
            }
        }
        assert!(
            claude_owner_input::ledger(&owner_dir(temp.path())).is_empty(),
            "peer input reached the owner queue"
        );
    }

    #[tokio::test]
    async fn owner_send_without_an_attached_mod_uses_the_channel_and_says_why() {
        let temp = tempfile::tempdir().unwrap();
        mod_route(temp.path(), "2.1.296 (Claude Code)");
        let (port, rx) = spawn_inject_server("204 No Content").await;
        ready_state(temp.path(), port);

        let summary = send_text(send_config(temp.path(), "hello", vec![]))
            .await
            .unwrap();

        assert_eq!(
            summary.owner_input,
            Some(OwnerInputDelivery {
                path: "channel",
                reason: Some("mod_not_attached".to_string()),
                delivered: false,
                command_ran: false,
                event_id: None,
            })
        );
        assert_eq!(rx.await.unwrap().body["meta"]["from"], "session-owner");
        // Withdrawn, so a mod attaching later can never submit it too.
        assert!(!claude_owner_input::claim(&owner_dir(temp.path()), "cmd-1").unwrap());
    }

    #[tokio::test]
    async fn owner_send_names_the_channel_route_the_launch_chose() {
        for (route, reason) in [
            (Some("2.1.280 (Claude Code)"), "claude_code_predates_mods"),
            (None, "no_owner_input_route"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            if let Some(version) = route {
                mod_route(temp.path(), version);
            }
            let (port, rx) = spawn_inject_server("204 No Content").await;
            ready_state(temp.path(), port);
            let summary = send_text(send_config(temp.path(), "hello", vec![]))
                .await
                .unwrap();
            assert_eq!(summary.owner_input.unwrap().reason.as_deref(), Some(reason));
            assert_eq!(rx.await.unwrap().body["content"], "hello");
        }
    }

    #[tokio::test]
    async fn owner_slash_command_runs_through_the_mod_and_reports_no_turn() {
        let temp = tempfile::tempdir().unwrap();
        ready_state(temp.path(), 1);
        mod_route(temp.path(), "2.1.332 (Claude Code)");
        let _mod = claude_owner_input::spawn_fake_mod(owner_dir(temp.path()), "command_ran")
            .attached(&owner_dir(temp.path()));

        let summary = send_text(send_config(temp.path(), "  /rename proof", vec![]))
            .await
            .unwrap();

        let delivery = summary.owner_input.unwrap();
        assert_eq!(delivery.path, "claude_mod");
        assert!(delivery.command_ran);
        let states: Vec<String> = claude_owner_input::ledger(&owner_dir(temp.path()))
            .into_iter()
            .map(|entry| format!("{}:{}", entry.id, entry.state))
            .collect();
        assert_eq!(states, ["cmd-1:claimed", "cmd-1:command_ran"]);
    }

    #[tokio::test]
    async fn a_long_slash_command_is_delivered_once_claude_code_has_it_not_when_it_ends() {
        // /compact holds the mod's `$.command.run` for the whole compaction;
        // the mod reports it submitted once Claude Code has not refused it.
        let temp = tempfile::tempdir().unwrap();
        ready_state(temp.path(), 1);
        mod_route(temp.path(), "2.1.341 (Claude Code)");
        // A named transcript: a send that could have a row would look for it.
        let transcript = temp.path().join("transcript.jsonl");
        std::fs::write(&transcript, b"").unwrap();
        claude_owner_input::record_transcript(&owner_dir(temp.path()), &transcript).unwrap();
        let _mod = claude_owner_input::spawn_fake_mod(owner_dir(temp.path()), "submitted")
            .attached(&owner_dir(temp.path()));

        let started = Instant::now();
        let summary = send_text(send_config(temp.path(), "/compact", vec![]))
            .await
            .unwrap();

        let delivery = summary.owner_input.unwrap();
        assert_eq!(delivery.path, "claude_mod");
        assert!(!delivery.command_ran && !delivery.delivered);
        assert_eq!(delivery.event_id, None);
        // A command writes no owner row, so nothing waits for one.
        assert!(
            started.elapsed() < ECHO_TURN_WAIT,
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn owner_slash_command_without_the_mod_is_refused_never_sent_as_text() {
        let temp = tempfile::tempdir().unwrap();
        // Port 1 refuses connections: a channel injection would fail differently.
        ready_state(temp.path(), 1);
        let error = send_text(send_config(temp.path(), "/goal ship it", vec![]))
            .await
            .unwrap_err();
        match error {
            ClaudeChannelControlError::Coded { code, message } => {
                assert_eq!(code, crate::slash_input::REFUSED_CODE);
                assert!(message.contains("/goal was not sent"), "{message}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn owner_double_slash_text_goes_through_the_channel_as_a_message() {
        let temp = tempfile::tempdir().unwrap();
        // Port 1 refuses connections: the channel is attempted, the mod is not.
        ready_state(temp.path(), 1);
        mod_route(temp.path(), "2.1.332 (Claude Code)");
        let error = send_text(send_config(temp.path(), "//etc/hosts is wrong", vec![]))
            .await
            .unwrap_err();
        assert!(
            matches!(error, ClaudeChannelControlError::CommandFailed(_)),
            "{error:?}"
        );
        assert!(claude_owner_input::ledger(&owner_dir(temp.path())).is_empty());
    }

    #[tokio::test]
    async fn send_text_preserves_control_meta() {
        let temp = tempfile::tempdir().unwrap();
        let (port, rx) = spawn_inject_server("204 No Content").await;
        write_state(
            temp.path(),
            SESSION_ID,
            json!({
                "auth_token": "secret-token",
                "port": port,
                "ready": true,
            }),
        );

        send_text(ClaudeChannelSendConfig {
            session_id: SESSION_ID.to_string(),
            text: "course correct".to_string(),
            meta: vec![("intent".to_string(), "follow_up".to_string())],
            state_root: Some(temp.path().to_path_buf()),
            wait_timeout: None,
            input_id: None,
        })
        .await
        .unwrap();

        let request = rx.await.unwrap();
        assert_eq!(request.body["content"], "course correct");
        assert_eq!(request.body["meta"]["intent"], "follow_up");
    }

    /// A steer that arrives after the turn ended is refused, never injected as
    /// an ordinary message the sender did not choose.
    #[tokio::test]
    async fn steer_without_a_running_turn_is_refused_not_injected() {
        let temp = tempfile::tempdir().unwrap();
        let (port, rx) = spawn_inject_server("204 No Content").await;
        write_state(
            temp.path(),
            SESSION_ID,
            json!({
                "auth_token": "secret-token",
                "port": port,
                "ready": true,
            }),
        );

        let error = send_text(ClaudeChannelSendConfig {
            session_id: SESSION_ID.to_string(),
            text: "course correct".to_string(),
            meta: vec![("intent".to_string(), "steer".to_string())],
            state_root: Some(temp.path().to_path_buf()),
            wait_timeout: None,
            input_id: None,
        })
        .await
        .unwrap_err();

        assert!(matches!(error, ClaudeChannelControlError::TurnEnded(_)));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), rx)
                .await
                .is_err(),
            "a refused steer must not reach the channel"
        );
    }

    #[tokio::test]
    async fn a_steer_into_a_running_turn_keeps_its_send_id_for_the_hook() {
        let temp = tempfile::tempdir().unwrap();
        ready_state(temp.path(), 1);
        let state = state_file_path(SESSION_ID, Some(temp.path())).unwrap();
        std::fs::write(state.with_extension(TURN_ACTIVE_EXTENSION), b"{}").unwrap();

        let meta = vec![
            ("intent".to_string(), "steer".to_string()),
            ("client_request_id".to_string(), "web-42".to_string()),
        ];
        send_text(send_config(temp.path(), "look here", meta))
            .await
            .unwrap();

        let pending = read_steer(&pending_steers(&state)[0]).unwrap();
        assert_eq!(pending["text"], "look here");
        assert_eq!(steer_send_id(&pending), Some("web-42"));
    }

    #[tokio::test]
    async fn bridge_failure_does_not_leak_auth_token() {
        let temp = tempfile::tempdir().unwrap();
        let (port, _rx) = spawn_inject_server("403 Forbidden").await;
        write_state(
            temp.path(),
            SESSION_ID,
            json!({
                "auth_token": "very-secret-token",
                "port": port,
                "ready": true,
            }),
        );

        let err = send_text(ClaudeChannelSendConfig {
            session_id: SESSION_ID.to_string(),
            text: "hello".to_string(),
            meta: vec![],
            state_root: Some(temp.path().to_path_buf()),
            wait_timeout: None,
            input_id: None,
        })
        .await
        .unwrap_err();

        let message = err.to_string();
        assert!(message.contains("HTTP 403"));
        assert!(!message.contains("very-secret-token"));
    }

    #[tokio::test]
    async fn missing_state_is_session_not_attached() {
        let temp = tempfile::tempdir().unwrap();

        let err = send_text(ClaudeChannelSendConfig {
            session_id: SESSION_ID.to_string(),
            text: "hello".to_string(),
            meta: vec![],
            state_root: Some(temp.path().to_path_buf()),
            wait_timeout: Some(Duration::from_millis(10)),
            input_id: None,
        })
        .await
        .unwrap_err();

        assert!(matches!(
            err,
            ClaudeChannelControlError::SessionNotAttached { .. }
        ));
    }

    #[tokio::test]
    async fn exited_state_fails_like_missing_state() {
        let missing = tempfile::tempdir().unwrap();
        let exited = tempfile::tempdir().unwrap();
        write_state(
            exited.path(),
            SESSION_ID,
            json!({
                "session_id": SESSION_ID,
                "port": 9,
                "auth_token": "bridge-token",
                "claude_pid": std::process::id(),
                "ready": true,
                "started_at": "2020-01-01T00:00:00Z",
                "exited_at": "2026-10-08T12:00:00Z",
            }),
        );

        let send = |root: &Path| ClaudeChannelSendConfig {
            session_id: SESSION_ID.to_string(),
            text: "hello".to_string(),
            meta: vec![],
            state_root: Some(root.to_path_buf()),
            wait_timeout: Some(Duration::from_millis(10)),
            input_id: None,
        };
        let missing_err = send_text(send(missing.path())).await.unwrap_err();
        let exited_err = send_text(send(exited.path())).await.unwrap_err();
        assert!(matches!(
            exited_err,
            ClaudeChannelControlError::SessionNotAttached { .. }
        ));
        assert_eq!(
            exited_err
                .to_string()
                .replace(&exited.path().display().to_string(), "<root>"),
            missing_err
                .to_string()
                .replace(&missing.path().display().to_string(), "<root>"),
        );

        let interrupt_config = |root: &Path| ClaudeChannelInterruptConfig {
            session_id: SESSION_ID.to_string(),
            state_root: Some(root.to_path_buf()),
            wait_timeout: Some(Duration::from_millis(10)),
        };
        let missing_err = interrupt(interrupt_config(missing.path()))
            .await
            .unwrap_err();
        let exited_err = interrupt(interrupt_config(exited.path()))
            .await
            .unwrap_err();
        assert!(matches!(
            exited_err,
            ClaudeChannelControlError::SessionNotAttached { .. }
        ));
        assert_eq!(
            exited_err
                .to_string()
                .replace(&exited.path().display().to_string(), "<root>"),
            missing_err
                .to_string()
                .replace(&missing.path().display().to_string(), "<root>"),
        );
    }

    #[tokio::test]
    async fn inspect_state_redacts_auth_token() {
        let temp = tempfile::tempdir().unwrap();
        write_state(
            temp.path(),
            SESSION_ID,
            json!({
                "session_id": SESSION_ID,
                "provider_session_id": "claude-provider-1",
                "auth_token": "very-secret-token",
                "port": 4242,
                "ready": true,
            }),
        );

        let state = inspect_state(ClaudeChannelInspectConfig {
            session_id: SESSION_ID.to_string(),
            state_root: Some(temp.path().to_path_buf()),
            wait_timeout: None,
        })
        .await
        .unwrap();

        assert_eq!(state["session_id"], SESSION_ID);
        assert_eq!(state["auth_token"], "<redacted>");
        assert!(!serde_json::to_string(&state)
            .unwrap()
            .contains("very-secret-token"));
    }

    #[test]
    fn claude_interrupt_target_requires_claude_command() {
        let fact = process_fact(
            "/System/Library/PrivateFrameworks/CascadeSets.framework/SetStoreUpdateService",
            None,
        );

        assert!(!claude_interrupt_target_matches(&fact, None));
    }

    #[test]
    fn claude_interrupt_target_rejects_reused_claude_pid_by_start_time() {
        let fact = process_fact(
            "/Users/test/.local/bin/claude --resume 11111111-1111-4111-8111-111111111111",
            Some("2026-05-28T20:40:28Z"),
        );
        let recorded_start = parse_rfc3339("2026-04-07T19:38:09Z");

        assert!(!claude_interrupt_target_matches(&fact, recorded_start));
    }

    #[test]
    fn claude_interrupt_target_accepts_matching_recorded_claude_process() {
        let fact = process_fact(
            "/Users/test/.local/bin/claude --resume 11111111-1111-4111-8111-111111111111",
            Some("2026-04-07T19:38:08Z"),
        );
        let recorded_start = parse_rfc3339("2026-04-07T19:38:09Z");

        assert!(claude_interrupt_target_matches(&fact, recorded_start));
    }

    #[test]
    fn pending_interrupt_stops_every_tool_boundary_until_the_turn_ends() {
        let temp = tempfile::tempdir().unwrap();
        let state = state_file_path(SESSION_ID, Some(temp.path())).unwrap();
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        let bash = json!({"tool_name": "Bash", "tool_input": {"command": "sleep 30"}});

        assert_eq!(
            turn_control_at(SESSION_ID, "PreToolUse", &bash, Some(temp.path())),
            None
        );
        let tool = state.with_extension(FOREGROUND_TOOL_EXTENSION);
        assert!(tool.exists());

        std::fs::write(state.with_extension(INTERRUPT_REQUEST_EXTENSION), b"{}").unwrap();
        let stop =
            turn_control_at(SESSION_ID, "PostToolUseFailure", &bash, Some(temp.path())).unwrap();
        assert_eq!(stop["continue"], false);
        assert!(!tool.exists());
        let deny = turn_control_at(SESSION_ID, "PreToolUse", &bash, Some(temp.path())).unwrap();
        assert_eq!(deny["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(
            turn_control_at(SESSION_ID, "Stop", &json!({}), Some(temp.path())),
            None
        );
        assert_eq!(
            turn_control_at(SESSION_ID, "PreToolUse", &bash, Some(temp.path())),
            None
        );
    }

    /// The killed tool's result must not reach the model while the stop is
    /// still on its way to the mod.
    #[test]
    fn a_tool_boundary_waits_for_a_stop_on_its_way_and_never_continues_the_turn() {
        let temp = tempfile::tempdir().unwrap();
        let state = state_file_path(SESSION_ID, Some(temp.path())).unwrap();
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        let bash = json!({"tool_name": "Bash", "tool_input": {"command": "sleep 30"}});
        let stopping = state.with_extension(STOPPING_EXTENSION);

        std::fs::write(&stopping, b"{}").unwrap();
        let landed = stopping.clone();
        let abort = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            std::fs::remove_file(landed).unwrap();
        });
        let started = std::time::Instant::now();
        let output =
            turn_control_at(SESSION_ID, "PostToolUseFailure", &bash, Some(temp.path())).unwrap();
        abort.join().unwrap();
        assert!(started.elapsed() >= Duration::from_millis(190));
        assert_eq!(output["continue"], false);
        // The stop is spent: the next turn's tools run.
        assert_eq!(
            turn_control_at(SESSION_ID, "PostToolUse", &bash, Some(temp.path())),
            None
        );

        // An engine that died mid-stop holds nobody.
        std::fs::write(&stopping, b"{}").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&stopping)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - STOPPING_STALE * 2)
            .unwrap();
        assert_eq!(
            turn_control_at(SESSION_ID, "PostToolUse", &bash, Some(temp.path())),
            None
        );
        turn_control_at(
            SESSION_ID,
            "UserPromptSubmit",
            &json!({}),
            Some(temp.path()),
        );
        assert!(!stopping.exists());
    }

    #[test]
    fn steer_repeats_at_tool_boundaries_and_blocks_stop_only_without_one() {
        let temp = tempfile::tempdir().unwrap();
        let state = state_file_path(SESSION_ID, Some(temp.path())).unwrap();
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        let bash = json!({"tool_name": "Bash", "tool_input": {"command": "sleep 5"}});
        let write_steer = || put_steer(&state, br#"{"text":"stop now"}"#);

        // Delivered at every PostToolUse (a cancelled hook must not lose it),
        // never at PreToolUse, and Stop then ends the turn normally.
        write_steer();
        assert_eq!(
            turn_control_at(SESSION_ID, "PreToolUse", &bash, Some(temp.path())),
            None
        );
        for _ in 0..2 {
            let output =
                turn_control_at(SESSION_ID, "PostToolUse", &bash, Some(temp.path())).unwrap();
            let context = output["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap();
            assert!(context.contains("stop now"));
            assert_eq!(output["hookSpecificOutput"]["hookEventName"], "PostToolUse");
            // Shown in the terminal, separate from what the model reads.
            assert_eq!(output["systemMessage"], "Longhouse steer: stop now");
        }
        assert_eq!(
            turn_control_at(SESSION_ID, "Stop", &json!({}), Some(temp.path())),
            None
        );
        assert!(!steer_pending(&state));
        assert!(!state.with_extension(TURN_ACTIVE_EXTENSION).exists());

        // No tool boundary: Stop blocks once with the steer, then lets the turn end.
        write_steer();
        let block = turn_control_at(SESSION_ID, "Stop", &json!({}), Some(temp.path())).unwrap();
        assert_eq!(block["decision"], "block");
        assert!(block["reason"].as_str().unwrap().contains("stop now"));
        assert_eq!(block["systemMessage"], "Longhouse steer: stop now");
        assert_eq!(
            turn_control_at(SESSION_ID, "Stop", &json!({}), Some(temp.path())),
            None
        );
        assert!(!steer_pending(&state));
    }

    #[test]
    fn two_steers_sent_before_a_boundary_are_both_delivered_in_order() {
        let temp = tempfile::tempdir().unwrap();
        let state = state_file_path(SESSION_ID, Some(temp.path())).unwrap();
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        enqueue_steer(&state, "first", Some("web-1")).unwrap();
        enqueue_steer(&state, "second", Some("web-2")).unwrap();
        let transcript = temp.path().join("transcript.jsonl");
        std::fs::write(&transcript, b"{\"type\":\"user\"}\n").unwrap();
        let post = json!({"tool_name": "Bash", "transcript_path": transcript});
        let delivered = |output: Option<Value>| {
            let output = output.expect("a steer is delivered");
            let context = output["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .or(output["reason"].as_str())
                .unwrap()
                .to_string();
            steer_from_context(&context)
                .map(|(text, id)| (text.to_string(), id.map(str::to_string)))
                .unwrap()
        };
        let record = |context_id: &str| {
            use std::io::Write as _;
            let mut log = std::fs::OpenOptions::new()
                .append(true)
                .open(&transcript)
                .unwrap();
            writeln!(log, "{}", json!({"type": "attachment", "attachment": {"type": "hook_additional_context", "content": [format!("[Longhouse send id: {context_id}]")]}})).unwrap();
        };

        let first = delivered(turn_control_at(
            SESSION_ID,
            "PostToolUse",
            &post,
            Some(temp.path()),
        ));
        assert_eq!(first, ("first".to_string(), Some("web-1".to_string())));
        // Not recorded yet (a cancelled hook): the same steer again.
        let again = delivered(turn_control_at(
            SESSION_ID,
            "PostToolUse",
            &post,
            Some(temp.path()),
        ));
        assert_eq!(again, first);
        record("web-1");
        let second = delivered(turn_control_at(
            SESSION_ID,
            "PostToolUse",
            &post,
            Some(temp.path()),
        ));
        assert_eq!(second, ("second".to_string(), Some("web-2".to_string())));
        record("web-2");
        assert_eq!(
            turn_control_at(SESSION_ID, "PostToolUse", &post, Some(temp.path())),
            None
        );
        assert!(!steer_pending(&state));
    }

    #[test]
    fn stop_keeps_the_turn_going_once_for_each_undelivered_steer() {
        let temp = tempfile::tempdir().unwrap();
        let state = state_file_path(SESSION_ID, Some(temp.path())).unwrap();
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        enqueue_steer(&state, "first", Some("web-1")).unwrap();
        enqueue_steer(&state, "second", Some("web-2")).unwrap();
        let stop = json!({});
        let reason =
            |output: Option<Value>| output.unwrap()["reason"].as_str().unwrap().to_string();

        let first = reason(turn_control_at(
            SESSION_ID,
            "Stop",
            &stop,
            Some(temp.path()),
        ));
        assert!(first.ends_with("[Longhouse send id: web-1]"), "{first}");
        let second = reason(turn_control_at(
            SESSION_ID,
            "Stop",
            &stop,
            Some(temp.path()),
        ));
        assert!(second.ends_with("[Longhouse send id: web-2]"), "{second}");
        // Both went out: this Stop ends the turn and clears the queue.
        assert_eq!(
            turn_control_at(SESSION_ID, "Stop", &stop, Some(temp.path())),
            None
        );
        assert!(!steer_pending(&state));
    }

    #[test]
    fn a_steer_with_a_send_id_is_delivered_tagged_and_found_by_its_tag() {
        let temp = tempfile::tempdir().unwrap();
        let state = state_file_path(SESSION_ID, Some(temp.path())).unwrap();
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        put_steer(&state, &steer_request("same words", Some("web-77")));
        let transcript = temp.path().join("transcript.jsonl");
        std::fs::write(&transcript, b"{\"type\":\"user\"}\n").unwrap();
        let post = json!({"tool_name": "Bash", "transcript_path": transcript});

        let output = turn_control_at(SESSION_ID, "PostToolUse", &post, Some(temp.path())).unwrap();
        let context = output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            steer_from_context(&context),
            Some(("same words", Some("web-77")))
        );
        assert_eq!(output["systemMessage"], "Longhouse steer: same words");

        // Claude records it under some field Longhouse never named: the tag
        // still finds it, so the next boundary does not deliver it again.
        let row = json!({
            "type": "attachment",
            "attachment": {"type": "hook_future_shape", "payload": {"reason": context}},
        });
        use std::io::Write as _;
        let mut log = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(log, "{row}").unwrap();
        assert_eq!(
            turn_control_at(SESSION_ID, "PostToolUse", &post, Some(temp.path())),
            None
        );
        assert!(!steer_pending(&state));

        // The same words from another send are a new steer.
        put_steer(&state, &steer_request("same words", Some("web-78")));
        let output = turn_control_at(SESSION_ID, "PostToolUse", &post, Some(temp.path())).unwrap();
        assert!(output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .ends_with("[Longhouse send id: web-78]"));
    }

    #[test]
    fn steer_stops_repeating_once_the_transcript_records_it() {
        let temp = tempfile::tempdir().unwrap();
        let state = state_file_path(SESSION_ID, Some(temp.path())).unwrap();
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        put_steer(&state, br#"{"text":"attach \"this\" too"}"#);
        let transcript = temp.path().join("transcript.jsonl");
        std::fs::write(&transcript, b"{\"type\":\"user\"}\n").unwrap();
        let post = json!({"tool_name": "Bash", "transcript_path": transcript});

        // Not on record yet (or the hook was cancelled): deliver.
        let output = turn_control_at(SESSION_ID, "PostToolUse", &post, Some(temp.path())).unwrap();
        let context = output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert_eq!(
            steer_text_from_context(context),
            Some("attach \"this\" too")
        );

        // Claude recorded it as an attachment row: stop, so the session shows
        // one user message instead of one per tool step.
        let row = json!({
            "type": "attachment",
            "attachment": {"type": "hook_additional_context", "content": [context]},
        });
        let mut log = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        use std::io::Write as _;
        writeln!(log, "{row}").unwrap();
        assert_eq!(
            turn_control_at(SESSION_ID, "PostToolUse", &post, Some(temp.path())),
            None
        );
        assert!(!steer_pending(&state));

        // Delivered first by Stop (no tool boundary yet), then recorded: the
        // next tool boundary must not deliver it a second time.
        put_steer(&state, br#"{"text":"stop first"}"#);
        let block = turn_control_at(SESSION_ID, "Stop", &post, Some(temp.path())).unwrap();
        let reason = block["reason"].as_str().unwrap().to_string();
        let stop_row = json!({
            "type": "attachment",
            "attachment": {"type": "hook_blocking_error", "content": reason},
        });
        writeln!(log, "{stop_row}").unwrap();
        assert_eq!(
            turn_control_at(SESSION_ID, "PostToolUse", &post, Some(temp.path())),
            None
        );
        assert!(!steer_pending(&state));

        // The same words sent again are a new steer: the earlier copy on
        // record must not swallow it.
        put_steer(&state, br#"{"text":"attach \"this\" too"}"#);
        assert!(turn_control_at(SESSION_ID, "PostToolUse", &post, Some(temp.path())).is_some());
        assert!(steer_pending(&state));
    }

    #[test]
    fn steer_and_stop_sent_during_compaction_survive_it() {
        let temp = tempfile::tempdir().unwrap();
        let state = state_file_path(SESSION_ID, Some(temp.path())).unwrap();
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        let active = state.with_extension(TURN_ACTIVE_EXTENSION);
        let bash = json!({"tool_name": "Bash", "tool_input": {"command": "ls"}});
        assert_eq!(
            turn_control_at(SESSION_ID, "PostToolUse", &bash, Some(temp.path())),
            None
        );
        put_steer(&state, br#"{"text":"look at this image"}"#);

        let compact = json!({"source": "compact"});
        assert_eq!(
            turn_control_at(SESSION_ID, "SessionStart", &compact, Some(temp.path())),
            None
        );
        assert!(steer_pending(&state));
        assert!(active.exists());
        let output = turn_control_at(SESSION_ID, "PostToolUse", &bash, Some(temp.path())).unwrap();
        assert!(output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("look at this image"));

        std::fs::write(state.with_extension(INTERRUPT_REQUEST_EXTENSION), b"{}").unwrap();
        turn_control_at(SESSION_ID, "SessionStart", &compact, Some(temp.path()));
        let stop = turn_control_at(SESSION_ID, "PostToolUse", &bash, Some(temp.path())).unwrap();
        assert_eq!(stop["continue"], false);

        // A resumed or new session still starts clean.
        let resume = json!({"source": "resume"});
        turn_control_at(SESSION_ID, "SessionStart", &resume, Some(temp.path()));
        assert!(!steer_pending(&state));
        assert!(!state.with_extension(INTERRUPT_REQUEST_EXTENSION).exists());
    }

    #[test]
    fn steer_while_idle_is_cleared_by_the_next_prompt() {
        let temp = tempfile::tempdir().unwrap();
        let state = state_file_path(SESSION_ID, Some(temp.path())).unwrap();
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        put_steer(&state, br#"{"text":"stale"}"#);

        assert_eq!(
            turn_control_at(
                SESSION_ID,
                "UserPromptSubmit",
                &json!({}),
                Some(temp.path())
            ),
            None
        );
        assert!(!steer_pending(&state));
        assert!(state.with_extension(TURN_ACTIVE_EXTENSION).exists());
    }

    #[test]
    fn interrupt_requested_while_idle_never_stops_the_next_turn() {
        let temp = tempfile::tempdir().unwrap();
        let state = state_file_path(SESSION_ID, Some(temp.path())).unwrap();
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        std::fs::write(state.with_extension(INTERRUPT_REQUEST_EXTENSION), b"{}").unwrap();

        assert_eq!(
            turn_control_at(
                SESSION_ID,
                "UserPromptSubmit",
                &json!({}),
                Some(temp.path())
            ),
            None
        );
        let background = json!({"tool_name": "Bash", "tool_input": {"command": "make dev", "run_in_background": true}});
        assert_eq!(
            turn_control_at(SESSION_ID, "PreToolUse", &background, Some(temp.path())),
            None
        );
        assert!(!state.with_extension(FOREGROUND_TOOL_EXTENSION).exists());
    }

    #[test]
    fn foreground_tool_matches_claude_eval_quoting() {
        let command = "python3 -c \"import select; select.select([], [], [], 45); print('lh_x')\"";
        let shell = "/bin/bash -c source snap.sh && eval 'python3 -c \"import select; select.select([], [], [], 45); print('\\''lh_x'\\'')\"' < /dev/null && pwd -P";
        let wanted = shell_words_key(command);
        assert_eq!(
            foreground_tool_group(5690, 5641, 5690, shell, 5641, &wanted),
            Some(5690)
        );
        assert_eq!(
            foreground_tool_group(5690, 5641, 5690, shell, 1, &wanted),
            None
        );
    }
}
