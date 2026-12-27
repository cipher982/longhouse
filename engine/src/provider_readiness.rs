//! Why a provider cannot run here, rather than only whether it can.
//!
//! The Machine Agent used to advertise a provider on one fact: its binary was
//! found on PATH. Present is not authenticated and not able to run, so a CLI
//! that was installed but signed out was offered in the launch picker and then
//! failed at turn time as `adapter_unavailable` -- a dead end whose cause the
//! machine already knew and threw away.
//!
//! The probe is declared per provider in `schemas/managed_providers.yml` and
//! travels in the embedded contract manifest, so the engine never decides for
//! itself what authenticated means. A provider whose probe cannot answer
//! reports `unknown`; nothing here guesses. `unknown` still launches, so a
//! provider without a probe is offered while signed out: give each one a probe.
//!
//! **What readiness proves is asymmetric, and the weak direction is the useful
//! one.** A local status command can prove a credential is *absent* cheaply and
//! reliably. It cannot prove one still *works*, because that is a fact about
//! the provider's servers, not this disk. Observed on a real machine: `claude
//! auth status` reported `loggedIn: true` on a Max plan while every turn failed
//! with "OAuth session expired and could not be refreshed". `Ready` therefore
//! means "installed, and holding a credential the CLI itself accepts as
//! present" -- never "a turn will succeed". The only proof of that is a turn.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// A probe is a liveness question, not work. If a provider CLI cannot answer
/// within this budget it is treated as unanswerable rather than waited on --
/// readiness is computed on the hello path and must not hold it open.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadinessState {
    /// Installed, and holding a credential the CLI accepts as present.
    ///
    /// Not a promise that a turn will succeed: a stored credential can still be
    /// expired or unrefreshable server-side, which no local probe can see.
    Ready,
    /// No binary. The user has not installed this provider here.
    CliMissing,
    /// Binary present, provider says it is not signed in.
    NotAuthenticated,
    /// No safe way to ask. Never inferred from binary presence.
    Unknown,
}

impl ReadinessState {
    pub fn as_str(self) -> &'static str {
        match self {
            ReadinessState::Ready => "ready",
            ReadinessState::CliMissing => "cli_missing",
            ReadinessState::NotAuthenticated => "not_authenticated",
            ReadinessState::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderReadiness {
    pub provider: String,
    pub state: ReadinessState,
    /// What the user would do next. Absent when there is nothing to fix.
    pub remediation: Option<String>,
}

impl ProviderReadiness {
    pub fn to_json(&self) -> Value {
        let mut entry = json!({"provider": self.provider, "state": self.state.as_str()});
        if let Some(remediation) = &self.remediation {
            entry["remediation"] = remediation.as_str().into();
        }
        entry
    }
}

/// Whether the environment holds a credential the provider would use. Status
/// commands do not see these: `CURSOR_API_KEY=… cursor-agent status` answers
/// "Not logged in", and a turn runs on the key all the same.
fn env_credential(probe: &Value, env_lookup: impl Fn(&str) -> Option<OsString>) -> bool {
    let names = probe["env_credentials"].as_array().into_iter().flatten();
    names
        .filter_map(Value::as_str)
        .any(|name| env_lookup(name).is_some_and(|value| !value.is_empty()))
}

/// Read a JSON probe's stdout. Only the yes or no leaves this function: `claude
/// auth status` includes the account email and organization id, and readiness
/// is sent to the Runtime Host.
fn interpret_json(logged_in_field: &str, stdout: &str) -> ReadinessState {
    let payload: Value = serde_json::from_str(stdout.trim()).unwrap_or_default();
    match &payload[logged_in_field] {
        Value::Bool(true) => ReadinessState::Ready,
        Value::Bool(false) => ReadinessState::NotAuthenticated,
        // The accounts or models the CLI can use: none means signed out.
        Value::Array(usable) if usable.is_empty() => ReadinessState::NotAuthenticated,
        Value::Array(_) => ReadinessState::Ready,
        _ => ReadinessState::Unknown,
    }
}

fn remediation_for(state: ReadinessState, contract: &Value) -> Option<String> {
    match state {
        ReadinessState::Ready | ReadinessState::Unknown => None,
        ReadinessState::CliMissing => Some(format!(
            "Install the {} CLI on this machine",
            contract["provider_cli_binary"].as_str().unwrap_or_default()
        )),
        ReadinessState::NotAuthenticated => Some(
            contract["auth_probe"]["signed_out_help"]
                .as_str()
                .unwrap_or("Signed out on this machine")
                .to_string(),
        ),
    }
}

/// Resolve one provider's readiness by its manifest `auth_probe`, whose shape
/// `_validate_auth_probe` enforces. `binary` is the CLI, when it is installed.
pub async fn readiness_for_contract(contract: &Value, binary: Option<&OsStr>) -> ProviderReadiness {
    let state = match binary {
        None => ReadinessState::CliMissing,
        Some(binary) => ask(&contract["auth_probe"], binary).await,
    };
    ProviderReadiness {
        provider: contract["provider"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        state,
        remediation: remediation_for(state, contract),
    }
}

async fn ask(probe: &Value, binary: &OsStr) -> ReadinessState {
    if probe["disposition"] == "not_required"
        || env_credential(probe, |name| std::env::var_os(name))
    {
        return ReadinessState::Ready;
    }
    let argv = probe["argv"].as_array().into_iter().flatten();
    let argv: Vec<&str> = argv.filter_map(Value::as_str).collect();
    // Bare, a provider CLI opens a session.
    if argv.is_empty() {
        return ReadinessState::Unknown;
    }
    let Some((exit, stdout)) = run_probe(binary, &argv).await else {
        return ReadinessState::Unknown;
    };
    let text = |field: &str| probe[field].as_str().unwrap_or_default();
    match (text("format"), exit) {
        ("json", _) => interpret_json(text("logged_in_field"), &stdout),
        ("text", _) if stdout.contains(text("signed_out_text")) => ReadinessState::NotAuthenticated,
        // Only 1 is a "no". A CLI too old for the command exits 2 with its
        // usage, and that is no answer.
        ("exit_code", Some(1)) => ReadinessState::NotAuthenticated,
        (_, Some(0)) => ReadinessState::Ready,
        _ => ReadinessState::Unknown,
    }
}

async fn run_probe(binary: &OsStr, argv: &[&str]) -> Option<(Option<i32>, String)> {
    let mut command = tokio::process::Command::new(binary);
    crate::managed_identity::ManagedIdentity::scrub(&mut command);
    command.args(argv);
    command.stdin(std::process::Stdio::null());
    command.kill_on_drop(true);
    let output = tokio::time::timeout(PROBE_TIMEOUT, command.output()).await;
    match output {
        Ok(Ok(output)) => Some((
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
        )),
        // Both a spawn failure and a timeout mean unanswered, not signed out.
        // Reporting NotAuthenticated here would tell users to re-run a login
        // that was never the problem.
        _ => None,
    }
}

/// How long a "ready" answer stands before the CLI is asked again. Some probes
/// take two seconds of CPU, and readiness is reported every minute. Every other
/// answer is asked again each time, so a sign-in shows up at once; a login that
/// lapses in between shows up as a refused turn (`provider_auth`).
const READY_FOR: Duration = Duration::from_secs(10 * 60);

type ReadyAnswers = Mutex<HashMap<(String, OsString), (Instant, ProviderReadiness)>>;

/// [`readiness_for_contract`], asking a provider that is ready only now and then.
pub async fn current_readiness(contract: &Value, binary: Option<OsString>) -> ProviderReadiness {
    static READY: OnceLock<ReadyAnswers> = OnceLock::new();
    let answers = READY.get_or_init(Default::default);
    let key = binary.clone().map(|binary| {
        let provider = contract["provider"].as_str().unwrap_or_default();
        (provider.to_string(), binary)
    });
    if let Some(key) = &key {
        let held = answers.lock().expect("readiness lock").get(key).cloned();
        if let Some((_, answer)) = held.filter(|(at, _)| at.elapsed() < READY_FOR) {
            return answer;
        }
    }
    let answer = readiness_for_contract(contract, binary.as_deref()).await;
    if let Some(key) = key.filter(|_| answer.state == ReadinessState::Ready) {
        let mut held = answers.lock().expect("readiness lock");
        held.insert(key, (Instant::now(), answer.clone()));
    }
    answer
}

/// Readiness keyed by provider, for the hello frame.
pub fn readiness_map(entries: Vec<ProviderReadiness>) -> Value {
    let mut map = BTreeMap::new();
    for entry in entries {
        map.insert(entry.provider.clone(), entry.to_json());
    }
    Value::Object(map.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_json_probe_answers_yes_no_or_nothing() {
        use ReadinessState::{NotAuthenticated, Ready, Unknown};
        for (field, stdout, expected) in [
            (
                "loggedIn",
                r#"{"loggedIn":true,"email":"a@example.com"}"#,
                Ready,
            ),
            (
                "loggedIn",
                r#"{"loggedIn":false,"authMethod":"none"}"#,
                NotAuthenticated,
            ),
            // `omp models --json` lists only the models it holds a key for.
            ("models", r#"{"models":[{"id":"a"}]}"#, Ready),
            ("models", r#"{"models":[]}"#, NotAuthenticated),
            // A CLI that changed its output must not report every machine signed out.
            ("loggedIn", "", Unknown),
            ("loggedIn", "not json at all", Unknown),
            ("loggedIn", "{}", Unknown),
            ("loggedIn", r#"{"loggedIn":"yes"}"#, Unknown),
        ] {
            assert_eq!(interpret_json(field, stdout), expected, "{stdout:?}");
        }
    }

    #[tokio::test]
    async fn a_command_the_cli_does_not_know_is_no_answer() {
        let ask = |script: &'static str, mut probe: Value| async move {
            probe["argv"] = json!(["-c", script]);
            let contract = json!({"provider": "p", "auth_probe": probe});
            readiness_for_contract(&contract, Some(OsStr::new("/bin/sh"))).await
        };
        let exit = || json!({"format": "exit_code"});
        assert_eq!(ask("exit 0", exit()).await.state, ReadinessState::Ready);
        assert_eq!(ask("exit 2", exit()).await.state, ReadinessState::Unknown);
        let signed_out = ask("exit 1", exit()).await;
        assert_eq!(signed_out.state, ReadinessState::NotAuthenticated);
        assert_eq!(
            signed_out.remediation.as_deref(),
            Some("Signed out on this machine")
        );

        let text = || {
            json!({"format": "text", "signed_out_text": "No models available",
                "signed_out_help": "Run `pee login` on this machine"})
        };
        let models = ask("echo model-a", text()).await;
        assert_eq!(models.state, ReadinessState::Ready);
        assert_eq!(ask("exit 1", text()).await.state, ReadinessState::Unknown);
        let signed_out = ask("echo No models available.", text()).await;
        assert_eq!(signed_out.state, ReadinessState::NotAuthenticated);
        assert_eq!(
            signed_out.remediation.as_deref(),
            Some("Run `pee login` on this machine")
        );
    }

    #[test]
    fn a_key_in_the_environment_counts_as_signed_in() {
        let probe = json!({"env_credentials": ["CURSOR_API_KEY"]});
        let set = |value: &'static str| {
            move |name: &str| (name == "CURSOR_API_KEY").then(|| OsString::from(value))
        };
        assert!(env_credential(&probe, set("k")));
        assert!(!env_credential(&probe, set("")));
        assert!(!env_credential(&probe, |_| None));
    }

    #[tokio::test]
    async fn a_ready_provider_is_not_asked_every_time_and_a_signed_out_one_is() {
        let dir = tempfile::tempdir().unwrap();
        let signed_in = dir.path().join("signed-in");
        let asked = dir.path().join("asked");
        let contract = json!({
            "provider": "cache-test",
            "auth_probe": {"format": "exit_code",
                "argv": ["-c", format!("echo x >> {}; test -e {}", asked.display(), signed_in.display())]},
        });
        let ask = || current_readiness(&contract, Some(OsString::from("/bin/sh")));
        assert_eq!(ask().await.state, ReadinessState::NotAuthenticated);
        std::fs::write(&signed_in, "").unwrap();
        assert_eq!(ask().await.state, ReadinessState::Ready);
        assert_eq!(ask().await.state, ReadinessState::Ready);
        assert_eq!(std::fs::read_to_string(&asked).unwrap().lines().count(), 2);
    }

    #[tokio::test]
    async fn a_missing_cli_is_an_install_and_one_that_cannot_run_is_no_answer() {
        let contract = json!({
            "provider": "codex",
            "provider_cli_binary": "codex",
            "auth_probe": {"argv": ["login", "status"], "format": "exit_code"},
        });
        let missing = readiness_for_contract(&contract, None).await;
        assert_eq!(missing.state, ReadinessState::CliMissing);
        assert!(missing.remediation.unwrap().contains("Install"));
        let broken = OsStr::new("/nonexistent/longhouse-probe-should-not-exist");
        let broken = readiness_for_contract(&contract, Some(broken)).await;
        assert_eq!(broken.state, ReadinessState::Unknown);
    }
}
