//! Local proof that an ended Helm session still has enough retained provider
//! state to run its native cold-continuation command.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::process_identity::ProcessFact;

/// How long one contract observation stays valid. Retained contracts are kept
/// past this by the Runtime Host for a longer bounded horizon, because the
/// heartbeat identity budget cannot refresh hundreds of contracts per payload.
/// A contract is launch provenance and continuation input, never liveness or
/// control proof: catalog facts own those.
const CONTRACT_OBSERVATION_MINUTES: i64 = 20;

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct ResumeContractObservation {
    pub provider: String,
    pub session_id: String,
    pub provider_session_id: Option<String>,
    pub cwd: Option<String>,
    pub contract_state: String,
    pub unavailable_reason: Option<String>,
    pub source: String,
    pub raw_locator: String,
    pub observed_at: String,
    pub valid_until: String,
}

/// Retained provider contracts are machine evidence, not provider transcript
/// state. The daemon watches these directories so a contract created or
/// removed after startup triggers a fresh evidence projection.
pub fn resume_contract_dirs(longhouse_home: &Path) -> [PathBuf; 7] {
    [
        longhouse_home.join("managed-local/contracts/antigravity"),
        longhouse_home.join("managed-local/contracts/codex"),
        longhouse_home.join("managed-local/contracts/claude"),
        longhouse_home.join("managed-local/cursor-helm/binding-probes"),
        longhouse_home.join("managed-local/opencode/bridge/sessions"),
        longhouse_home.join("managed-local/pi-helm"),
        longhouse_home.join("managed-local/omp-helm"),
    ]
}

/// Scan retained contracts using one coherent process inventory.
///
/// A failed inventory is deliberately passed through as `None`: an owner
/// cannot be declared dead just because the identity probe was unavailable.
pub fn scan_resume_contracts_with_process_facts(
    longhouse_home: &Path,
    now: DateTime<Utc>,
    process_facts: Option<&HashMap<u32, ProcessFact>>,
) -> Vec<ResumeContractObservation> {
    let mut observations = Vec::new();
    let validators: [(&str, Validator); 7] = [
        ("antigravity", validate_antigravity),
        ("codex", validate_codex),
        ("claude", validate_claude),
        ("cursor", validate_cursor),
        ("opencode", validate_opencode),
        ("pi", validate_pi),
        ("omp", validate_omp),
    ];
    let mut context = ScanContext {
        process_facts,
        omp_resolved_binary: None,
        omp_binary_hashes: HashMap::new(),
    };
    for ((provider, validate), dir) in validators
        .into_iter()
        .zip(resume_contract_dirs(longhouse_home))
    {
        scan_dir(
            &dir,
            provider,
            now,
            &mut observations,
            validate,
            &mut context,
        );
    }
    observations.sort_by(|left, right| {
        (&left.provider, &left.session_id).cmp(&(&right.provider, &right.session_id))
    });
    observations
}

struct ScanContext<'a> {
    process_facts: Option<&'a HashMap<u32, ProcessFact>>,
    omp_resolved_binary: Option<Result<PathBuf, ()>>,
    omp_binary_hashes: HashMap<PathBuf, Result<String, ()>>,
}

impl ScanContext<'_> {
    fn omp_binary_identity(&mut self) -> Result<(PathBuf, String), &'static str> {
        let current_binary = self
            .omp_resolved_binary
            .get_or_insert_with(|| {
                crate::omp_helm_launcher::resolve_binary(None)
                    .map(PathBuf::from)
                    .map_err(|_| ())
            })
            .clone()
            .map_err(|_| "provider_incompatible")?;
        let binary_sha256 = self
            .omp_binary_hashes
            .entry(current_binary.clone())
            .or_insert_with(|| {
                crate::omp_helm_launcher::provider_binary_sha256(&current_binary).map_err(|_| ())
            })
            .clone()
            .map_err(|_| "provider_incompatible")?;
        Ok((current_binary, binary_sha256))
    }
}

type Validator =
    for<'a> fn(&Path, &str, &Value, &mut ScanContext<'a>) -> Result<(String, String), &'static str>;

fn scan_dir(
    dir: &Path,
    provider: &str,
    now: DateTime<Utc>,
    observations: &mut Vec<ResumeContractObservation>,
    validate: Validator,
    context: &mut ScanContext<'_>,
) {
    // Contracts are reread every managed scan (5 s) and almost never change;
    // the directory cache rereads only files whose stamp moved. Validation,
    // which checks the world each contract points at, still runs every scan.
    fn parse_contract(
        path: &Path,
        bytes: std::io::Result<Vec<u8>>,
    ) -> Option<(PathBuf, Option<Value>)> {
        let value = bytes
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        Some((path.to_path_buf(), value))
    }
    let Ok(contracts) =
        crate::dir_cache::parsed_json_dir(dir, parse_contract, |left, right| left.0.cmp(&right.0))
    else {
        return;
    };
    for item in contracts.iter() {
        let (path, parsed) = &**item;
        let path = path.as_path();
        let Some(session_id) = path
            .file_name()
            .and_then(|value| value.to_str())
            .and_then(|value| value.strip_suffix(".json"))
        else {
            continue;
        };
        if session_id.ends_with(".observed-backup") || Uuid::parse_str(session_id).is_err() {
            continue;
        }
        let validation = parsed
            .as_ref()
            .ok_or("contract_invalid")
            .and_then(|value| validate(path, session_id, value, context));
        let (provider_session_id, cwd, contract_state, unavailable_reason) = match validation {
            Ok((provider_session_id, cwd)) => (
                Some(provider_session_id),
                Some(cwd),
                "valid".to_string(),
                None,
            ),
            Err(reason) => (None, None, "invalid".to_string(), Some(reason.to_string())),
        };
        observations.push(ResumeContractObservation {
            provider: provider.to_string(),
            session_id: session_id.to_string(),
            provider_session_id,
            cwd,
            contract_state,
            unavailable_reason,
            source: "managed_resume_contract_scan".to_string(),
            raw_locator: format!("{provider}/{session_id}"),
            observed_at: now.to_rfc3339(),
            valid_until: (now + Duration::minutes(CONTRACT_OBSERVATION_MINUTES)).to_rfc3339(),
        });
    }
}

fn validate_codex(
    path: &Path,
    session_id: &str,
    value: &Value,
    _context: &mut ScanContext<'_>,
) -> Result<(String, String), &'static str> {
    validate_common(value, session_id, "codex", 2)?;
    let cwd = valid_directory(value.pointer("/workspace/canonical_cwd"))?;
    valid_file(value.pointer("/provider_binary/path"))?;
    let state_path = value
        .pointer("/control/state_path")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or("provider_state_missing")?;
    let longhouse_home = path.ancestors().nth(4).ok_or("contract_invalid")?;
    if !canonical_path_is_within(&state_path, longhouse_home) {
        return Err("contract_invalid");
    }
    let state: Value = fs::read(&state_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or("provider_state_missing")?;
    let provider_session_id = nonempty(state.get("thread_id")).ok_or("provider_state_missing")?;
    let thread_path = nonempty(state.get("thread_path")).ok_or("provider_state_missing")?;
    if !Path::new(&thread_path).is_file() {
        return Err("provider_state_missing");
    }
    Ok((provider_session_id, cwd))
}

/// `longhouse antigravity` writes the contract; the hook state it points at
/// holds the conversation id agy resumes by (`agy --conversation <full id>`).
fn validate_antigravity(
    path: &Path,
    session_id: &str,
    value: &Value,
    _context: &mut ScanContext<'_>,
) -> Result<(String, String), &'static str> {
    validate_common(value, session_id, "antigravity", 1)?;
    let cwd = valid_directory(value.pointer("/workspace/canonical_cwd"))?;
    valid_file(value.pointer("/provider_binary/path"))?;
    let state_path = value
        .pointer("/control/state_path")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or("provider_state_missing")?;
    let longhouse_home = path.ancestors().nth(4).ok_or("contract_invalid")?;
    if !canonical_path_is_within(&state_path, longhouse_home) {
        return Err("contract_invalid");
    }
    let state: Value = fs::read(&state_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or("provider_state_missing")?;
    if state.get("session_id").and_then(Value::as_str) != Some(session_id) {
        return Err("contract_invalid");
    }
    // A short prefix silently starts a new conversation, so only a full id resumes.
    let provider_session_id = nonempty(state.get("conversation_id"))
        .filter(|value| Uuid::parse_str(value).is_ok())
        .ok_or("provider_state_missing")?;
    let transcript = nonempty(state.get("transcript_path")).ok_or("provider_state_missing")?;
    if !Path::new(&transcript).is_file() {
        return Err("provider_state_missing");
    }
    Ok((provider_session_id, cwd))
}

fn validate_claude(
    _path: &Path,
    session_id: &str,
    value: &Value,
    _context: &mut ScanContext<'_>,
) -> Result<(String, String), &'static str> {
    validate_common(value, session_id, "claude", 1)?;
    let cwd = valid_directory(value.pointer("/workspace/canonical_cwd"))?;
    valid_file(value.pointer("/provider_binary/path"))?;
    let provider_session_id = nonempty(value.get("provider_session_id"))
        .filter(|value| Uuid::parse_str(value).is_ok())
        .ok_or("provider_state_missing")?;
    match nonempty(value.get("permission_mode")).as_deref() {
        Some("bypass" | "provider_local" | "remote_approve") => {}
        _ => return Err("contract_invalid"),
    }
    Ok((provider_session_id, cwd))
}

fn validate_cursor(
    _path: &Path,
    session_id: &str,
    value: &Value,
    _context: &mut ScanContext<'_>,
) -> Result<(String, String), &'static str> {
    if value.get("schema_version").and_then(Value::as_u64) != Some(2)
        || value.get("provider").and_then(Value::as_str) != Some("cursor")
        || value.get("session_id").and_then(Value::as_str) != Some(session_id)
        || value.get("status").and_then(Value::as_str) != Some("observed")
    {
        return Err("contract_invalid");
    }
    let cwd = valid_directory(value.get("cwd"))?;
    valid_file(value.get("provider_binary"))?;
    let provider_session_id = nonempty(value.get("conversation_uuid"))
        .filter(|value| Uuid::parse_str(value).is_ok())
        .ok_or("provider_state_missing")?;
    Ok((provider_session_id, cwd))
}

fn validate_opencode(
    _path: &Path,
    session_id: &str,
    value: &Value,
    _context: &mut ScanContext<'_>,
) -> Result<(String, String), &'static str> {
    if value.get("schema_version").and_then(Value::as_u64) != Some(1)
        || value.get("provider").and_then(Value::as_str) != Some("opencode")
        || value.get("longhouse_session_id").and_then(Value::as_str) != Some(session_id)
    {
        return Err("contract_invalid");
    }
    let cwd = valid_directory(value.get("cwd"))?;
    valid_file(value.get("provider_binary"))?;
    let provider_session_id =
        nonempty(value.get("provider_session_id")).ok_or("provider_state_missing")?;
    Ok((provider_session_id, cwd))
}

fn validate_pi(
    _path: &Path,
    session_id: &str,
    value: &Value,
    _context: &mut ScanContext<'_>,
) -> Result<(String, String), &'static str> {
    validate_common(value, session_id, "pi", 1)?;
    let cwd = valid_directory(value.get("cwd"))?;
    crate::pi_helm_launcher::resolve_binary(None).map_err(|_| "provider_incompatible")?;
    let provider_session_id =
        nonempty(value.get("provider_session_id")).ok_or("provider_state_missing")?;
    let session_file = nonempty(value.get("session_file")).ok_or("provider_state_missing")?;
    let actual = crate::pi_session::read_session_header_id(Path::new(&session_file))
        .map_err(|_| "provider_state_missing")?;
    if actual != provider_session_id {
        return Err("provider_state_missing");
    }
    Ok((provider_session_id, cwd))
}
fn validate_omp(
    _path: &Path,
    session_id: &str,
    value: &Value,
    context: &mut ScanContext<'_>,
) -> Result<(String, String), &'static str> {
    if value.get("schema_version").and_then(Value::as_u64) != Some(1)
        || value.get("provider").and_then(Value::as_str) != Some("omp")
        || value.get("session_id").and_then(Value::as_str) != Some(session_id)
        || !matches!(
            value.get("status").and_then(Value::as_str),
            Some("ready" | "degraded" | "stopped")
        )
    {
        return Err("contract_invalid");
    }
    let cwd = valid_directory(value.get("cwd"))?;
    let retained_binary = nonempty(value.get("provider_binary")).ok_or("provider_incompatible")?;
    let (current_binary, current_sha256) = context.omp_binary_identity()?;
    let expected_sha256 =
        nonempty(value.get("provider_binary_sha256")).ok_or("provider_incompatible")?;
    if fs::canonicalize(&retained_binary).ok() != fs::canonicalize(&current_binary).ok()
        || current_sha256 != expected_sha256
    {
        return Err("provider_incompatible");
    }
    validate_omp_owners(value, context.process_facts)?;
    let provider_session_id =
        nonempty(value.get("native_session_id")).ok_or("provider_state_missing")?;
    let session_file = nonempty(value.get("session_file")).ok_or("provider_state_missing")?;
    verify_omp_session_file_cached(Path::new(&session_file), &provider_session_id, &cwd)
        .map_err(|_| "provider_state_missing")?;
    Ok((provider_session_id, cwd))
}

/// Transcripts already verified whole, keyed by what was verified, with the
/// file's rest stamp at verification time.
///
/// `verify_exact_session_file` parses every record of a retained OMP
/// transcript, and every managed observation scan re-validates every
/// retained contract: on cinder that is ~270 stopped sessions and 1.4 GB of
/// JSONL, re-read continuously. A stopped transcript does not change, so the
/// verdict is reused while the file keeps the identity, length and mtime it
/// was verified at (`rest_stamp`; a file written in the last
/// `AT_REST_AFTER` is never reused). Only successes are kept: a failure is
/// re-checked every scan, exactly as before.
static VERIFIED_OMP_SESSION_FILES: std::sync::LazyLock<
    std::sync::Mutex<HashMap<(PathBuf, String, String), VerifiedOmpSessionFile>>,
> = std::sync::LazyLock::new(Default::default);

struct VerifiedOmpSessionFile {
    stamp: String,
    /// The workspace the transcript header names, and where it resolved
    /// when verified: an alias can be retargeted with no file changing.
    header_cwd: String,
    header_cwd_resolved: Option<PathBuf>,
}

/// Entries kept at once: well above any machine's retained OMP contracts; the
/// bound only stops unbounded growth from path churn.
const MAX_VERIFIED_OMP_SESSION_FILES: usize = 4096;

fn verify_omp_session_file_cached(
    session_file: &Path,
    native_id: &str,
    cwd: &str,
) -> anyhow::Result<()> {
    // Stamp before reading, so a write that lands during the read moves the
    // stamp the next scan compares against. The stamp also carries what the
    // verdict depends on besides content: the path's own file type (a
    // symlink swapped in or out), the target's identity, and where the
    // transcript and the expected workspace resolve to now.
    let link = fs::symlink_metadata(session_file)
        .ok()
        .map(|metadata| metadata.file_type().is_symlink());
    let workspace = fs::canonicalize(cwd).ok();
    let resolved = fs::canonicalize(session_file).ok();
    let stamp = fs::metadata(session_file)
        .ok()
        .and_then(|metadata| crate::state::file_identity::rest_stamp(&metadata))
        .zip(link)
        .zip(workspace)
        .zip(resolved)
        .map(|(((stamp, link), workspace), resolved)| {
            format!(
                "{stamp}|link={link}|{}|{}",
                workspace.display(),
                resolved.display()
            )
        });
    let key = (
        session_file.to_path_buf(),
        native_id.to_string(),
        cwd.to_string(),
    );
    if let (Some(stamp), Ok(cache)) = (stamp.as_deref(), VERIFIED_OMP_SESSION_FILES.lock()) {
        // Readability is not in any stamp (a chmod moves neither identity,
        // length nor mtime), so a cached success also needs the file to open.
        if cache.get(&key).is_some_and(|verified| {
            verified.stamp == stamp
                && fs::canonicalize(&verified.header_cwd).ok() == verified.header_cwd_resolved
        }) && fs::File::open(session_file).is_ok()
        {
            return Ok(());
        }
    }
    let header = crate::omp_session::verify_exact_session_file(session_file, native_id, Some(cwd))?;
    if let (Some(stamp), Ok(mut cache)) = (stamp, VERIFIED_OMP_SESSION_FILES.lock()) {
        if cache.len() >= MAX_VERIFIED_OMP_SESSION_FILES && !cache.contains_key(&key) {
            cache.clear();
        }
        cache.insert(
            key,
            VerifiedOmpSessionFile {
                stamp,
                header_cwd_resolved: fs::canonicalize(&header.cwd).ok(),
                header_cwd: header.cwd,
            },
        );
    }
    Ok(())
}

fn validate_omp_owners(
    value: &Value,
    process_facts: Option<&HashMap<u32, ProcessFact>>,
) -> Result<(), &'static str> {
    let mut owners = Vec::new();
    for (pid_key, birth_key) in [
        ("launcher_pid", "launcher_process_start_time"),
        ("provider_pid", "provider_process_start_time"),
    ] {
        match (
            value.get(pid_key).and_then(Value::as_u64),
            nonempty(value.get(birth_key)),
        ) {
            (None, None) => {}
            (Some(pid), Some(start)) if pid > 0 && pid <= u32::MAX as u64 => {
                owners.push((pid, start));
            }
            (Some(_), Some(_)) => return Err("contract_invalid"),
            _ => return Err("owner_unverifiable"),
        }
    }
    if owners.is_empty() {
        return Ok(());
    }
    let Some(facts) = process_facts else {
        return Err("owner_unverifiable");
    };
    for (pid, expected_start) in owners {
        if facts
            .get(&(pid as u32))
            .is_some_and(|fact| fact.lstart == expected_start)
        {
            return Err("execution_owner_alive");
        }
    }
    Ok(())
}

fn validate_common(
    value: &Value,
    session_id: &str,
    provider: &str,
    schema_version: u64,
) -> Result<(), &'static str> {
    if value.get("schema_version").and_then(Value::as_u64) != Some(schema_version)
        || value.get("provider").and_then(Value::as_str) != Some(provider)
        || value.get("session_id").and_then(Value::as_str) != Some(session_id)
    {
        return Err("contract_invalid");
    }
    Ok(())
}

/// A contract whose launch directory is gone is unusable for continuation.
/// Providers lose the environment they were launched in (a session whose cwd
/// was deleted made Claude's hook runner fail with `ENOENT ... posix_spawn
/// '/bin/sh'`, which read as a Longhouse hook failure though `/bin/sh` was
/// fine), so the contract is checked directly and the reason names the broken
/// piece (`workspace_missing`), never a generic unhealthy state.
fn valid_directory(value: Option<&Value>) -> Result<String, &'static str> {
    let value = nonempty(value).ok_or("workspace_missing")?;
    let canonical = fs::canonicalize(&value).map_err(|_| "workspace_missing")?;
    if !canonical.is_dir() {
        return Err("workspace_missing");
    }
    Ok(value)
}

fn canonical_path_is_within(path: &Path, root: &Path) -> bool {
    let Ok(path) = fs::canonicalize(path) else {
        return false;
    };
    let Ok(root) = fs::canonicalize(root) else {
        return false;
    };
    path.starts_with(root)
}

fn valid_file(value: Option<&Value>) -> Result<(), &'static str> {
    let value = nonempty(value).ok_or("provider_incompatible")?;
    fs::canonicalize(value)
        .ok()
        .filter(|path| path.is_file())
        .map(|_| ())
        .ok_or("provider_incompatible")
}

fn nonempty(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scan_resume_contracts(
        longhouse_home: &Path,
        now: DateTime<Utc>,
    ) -> Vec<ResumeContractObservation> {
        let process_facts = crate::process_identity::try_collect_process_facts_by_pid();
        scan_resume_contracts_with_process_facts(longhouse_home, now, process_facts.as_ref())
    }

    #[test]
    fn claude_contract_becomes_bounded_resume_proof() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("workspace");
        let binary = root.path().join("claude");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(&binary, b"binary").unwrap();
        let session_id = "11111111-1111-4111-8111-111111111111";
        let dir = root.path().join("managed-local/contracts/claude");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("{session_id}.json")),
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "provider": "claude",
                "session_id": session_id,
                "provider_session_id": "22222222-2222-4222-8222-222222222222",
                "permission_mode": "bypass",
                "workspace": {"canonical_cwd": cwd},
                "provider_binary": {"path": binary}
            }))
            .unwrap(),
        )
        .unwrap();
        let observations = scan_resume_contracts(root.path(), Utc::now());
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].contract_state, "valid");
        assert_eq!(observations[0].provider, "claude");
        assert_eq!(observations[0].raw_locator, format!("claude/{session_id}"));
    }

    #[test]
    fn every_launch_tier_provider_emits_valid_resume_evidence() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("workspace-link");
        let binary = root.path().join("provider");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(&binary, b"binary").unwrap();

        let codex_id = "11111111-1111-4111-8111-111111111111";
        let codex_thread = root.path().join("codex-thread.jsonl");
        fs::write(&codex_thread, b"{}").unwrap();
        let codex_state_dir = root.path().join("managed-local/codex-bridge/sessions");
        fs::create_dir_all(&codex_state_dir).unwrap();
        let codex_state = codex_state_dir.join(format!("{codex_id}.json"));
        fs::write(
            &codex_state,
            serde_json::to_vec(&json!({"thread_id": "thread-codex", "thread_path": codex_thread}))
                .unwrap(),
        )
        .unwrap();
        write_contract(
            root.path(),
            "managed-local/contracts/codex",
            codex_id,
            json!({
                "schema_version": 2,
                "provider": "codex",
                "session_id": codex_id,
                "workspace": {"canonical_cwd": cwd},
                "provider_binary": {"path": binary},
                "control": {"state_path": codex_state},
            }),
        );

        let cursor_id = "22222222-2222-4222-8222-222222222222";
        write_contract(
            root.path(),
            "managed-local/cursor-helm/binding-probes",
            cursor_id,
            json!({
                "schema_version": 2,
                "provider": "cursor",
                "session_id": cursor_id,
                "status": "observed",
                "cwd": cwd,
                "provider_binary": binary,
                "conversation_uuid": "33333333-3333-4333-8333-333333333333",
            }),
        );

        let opencode_id = "44444444-4444-4444-8444-444444444444";
        write_contract(
            root.path(),
            "managed-local/opencode/bridge/sessions",
            opencode_id,
            json!({
                "schema_version": 1,
                "provider": "opencode",
                "longhouse_session_id": opencode_id,
                "cwd": cwd,
                "provider_binary": binary,
                "provider_session_id": "ses_opencode",
            }),
        );

        let antigravity_id = "55555555-5555-4555-8555-555555555555";
        let conversation = "66666666-6666-4666-8666-666666666666";
        let agy_transcript = root.path().join("transcript_full.jsonl");
        fs::write(&agy_transcript, b"{}").unwrap();
        let agy_state_dir = root.path().join("managed-local/antigravity/sessions");
        fs::create_dir_all(&agy_state_dir).unwrap();
        let agy_state = agy_state_dir.join(format!("{antigravity_id}.json"));
        fs::write(
            &agy_state,
            serde_json::to_vec(&json!({
                "session_id": antigravity_id,
                "conversation_id": conversation,
                "transcript_path": agy_transcript,
            }))
            .unwrap(),
        )
        .unwrap();
        write_contract(
            root.path(),
            "managed-local/contracts/antigravity",
            antigravity_id,
            json!({
                "schema_version": 1,
                "provider": "antigravity",
                "session_id": antigravity_id,
                "workspace": {"canonical_cwd": cwd},
                "provider_binary": {"path": binary},
                "control": {"state_path": agy_state},
            }),
        );

        let observations = scan_resume_contracts(root.path(), Utc::now());
        assert_eq!(observations.len(), 4);
        assert!(observations
            .iter()
            .all(|item| item.contract_state == "valid"));
        assert_eq!(
            observations
                .iter()
                .map(|item| item.provider.as_str())
                .collect::<Vec<_>>(),
            vec!["antigravity", "codex", "cursor", "opencode"]
        );
        let agy = &observations[0];
        assert_eq!(agy.provider_session_id.as_deref(), Some(conversation));

        // A conversation id agy would read as a prefix, or a lost history, offers no Resume.
        fs::write(
            &agy_state,
            serde_json::to_vec(&json!({
                "session_id": antigravity_id,
                "conversation_id": "66666666",
                "transcript_path": agy_transcript,
            }))
            .unwrap(),
        )
        .unwrap();
        let observations = scan_resume_contracts(root.path(), Utc::now() + Duration::seconds(1));
        let agy = observations
            .iter()
            .find(|item| item.provider == "antigravity")
            .unwrap();
        assert_eq!(agy.contract_state, "invalid");
        assert_eq!(
            agy.unavailable_reason.as_deref(),
            Some("provider_state_missing")
        );
    }

    #[test]
    fn invalid_and_unconfined_contracts_emit_typed_unavailability() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("workspace");
        let binary = root.path().join("provider");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(&binary, b"binary").unwrap();
        let outside_state = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            outside_state.path(),
            serde_json::to_vec(
                &json!({"thread_id": "secret", "thread_path": outside_state.path()}),
            )
            .unwrap(),
        )
        .unwrap();
        let session_id = "55555555-5555-4555-8555-555555555555";
        write_contract(
            root.path(),
            "managed-local/contracts/codex",
            session_id,
            json!({
                "schema_version": 2,
                "provider": "codex",
                "session_id": session_id,
                "workspace": {"canonical_cwd": cwd},
                "provider_binary": {"path": binary},
                "control": {"state_path": outside_state.path()},
            }),
        );
        let observations = scan_resume_contracts(root.path(), Utc::now());
        assert_eq!(observations[0].contract_state, "invalid");
        assert_eq!(
            observations[0].unavailable_reason.as_deref(),
            Some("contract_invalid")
        );
        assert!(observations[0].provider_session_id.is_none());
    }

    #[test]
    fn omp_resume_scan_matches_launch_binary_identity_and_exact_source_policy() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("workspace");
        let binary = root.path().join("omp");
        let other_binary = root.path().join("other-omp");
        let session_file = root.path().join("session.jsonl");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(&binary, b"omp-binary").unwrap();
        fs::write(&other_binary, b"different-omp-binary").unwrap();
        fs::write(
            &session_file,
            format!(
                "{{\"type\":\"session\",\"id\":\"native-omp\",\"cwd\":\"{}\"}}\n",
                cwd.display()
            ),
        )
        .unwrap();
        let session_id = "66666666-6666-4666-8666-666666666666";
        let contract = json!({
            "schema_version": 1,
            "provider": "omp",
            "session_id": session_id,
            "status": "stopped",
            "cwd": cwd,
            "provider_binary": binary,
            "provider_binary_sha256": crate::omp_helm_launcher::provider_binary_sha256(&binary).unwrap(),
            "native_session_id": "native-omp",
            "session_file": session_file,
        });
        write_contract(
            root.path(),
            "managed-local/omp-helm",
            session_id,
            contract.clone(),
        );
        let second_session_id = "77777777-7777-4777-8777-777777777777";
        let second_session_file = root.path().join("second-session.jsonl");
        fs::write(
            &second_session_file,
            format!(
                "{{\"type\":\"session\",\"id\":\"native-omp-two\",\"cwd\":\"{}\"}}\n",
                cwd.display()
            ),
        )
        .unwrap();
        let mut second_contract = contract;
        second_contract["session_id"] = json!(second_session_id);
        second_contract["native_session_id"] = json!("native-omp-two");
        second_contract["session_file"] = json!(second_session_file);
        write_contract(
            root.path(),
            "managed-local/omp-helm",
            second_session_id,
            second_contract,
        );

        let valid = temp_env::with_var("LONGHOUSE_OMP_BIN", Some(binary.to_str().unwrap()), || {
            scan_resume_contracts(root.path(), Utc::now())
        });
        assert_eq!(valid.len(), 2);
        assert!(valid.iter().all(|item| item.contract_state == "valid"));

        let mismatch = temp_env::with_var(
            "LONGHOUSE_OMP_BIN",
            Some(other_binary.to_str().unwrap()),
            || scan_resume_contracts(root.path(), Utc::now()),
        );
        assert_eq!(mismatch.len(), 2);
        assert!(mismatch.iter().all(|item| {
            item.contract_state == "invalid"
                && item.unavailable_reason.as_deref() == Some("provider_incompatible")
        }));

        fs::write(&binary, b"omp-binary-mutated").unwrap();
        let mutated =
            temp_env::with_var("LONGHOUSE_OMP_BIN", Some(binary.to_str().unwrap()), || {
                scan_resume_contracts_with_process_facts(
                    root.path(),
                    Utc::now(),
                    Some(&HashMap::new()),
                )
            });
        assert_eq!(mutated.len(), 2);
        assert!(mutated.iter().all(|item| {
            item.contract_state == "invalid"
                && item.unavailable_reason.as_deref() == Some("provider_incompatible")
        }));
    }

    #[test]
    fn omp_session_verification_is_redone_when_the_transcript_changes() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let session_file = root.path().join("session.jsonl");
        let rested = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let write = |native_id: &str, modified: std::time::SystemTime| {
            fs::write(
                &session_file,
                format!(
                    "{{\"type\":\"session\",\"id\":\"{native_id}\",\"cwd\":\"{}\"}}\n",
                    cwd.display()
                ),
            )
            .unwrap();
            fs::File::options()
                .write(true)
                .open(&session_file)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        };
        let cwd_text = cwd.to_str().unwrap();

        write("native-omp", rested);
        verify_omp_session_file_cached(&session_file, "native-omp", cwd_text).unwrap();
        verify_omp_session_file_cached(&session_file, "native-omp", cwd_text).unwrap();

        // The provider rewrote the transcript under another identity: the
        // earlier success must not be reused.
        write("someone-else", rested + std::time::Duration::from_secs(1));
        assert!(verify_omp_session_file_cached(&session_file, "native-omp", cwd_text).is_err());

        // Swapping the path for a symlink to an identical, already-verified
        // file must reach the real validator, not the cached verdict.
        write("native-omp", rested + std::time::Duration::from_secs(2));
        verify_omp_session_file_cached(&session_file, "native-omp", cwd_text).unwrap();
        let target = root.path().join("moved.jsonl");
        fs::rename(&session_file, &target).unwrap();
        std::os::unix::fs::symlink(&target, &session_file).unwrap();
        let uncached = crate::omp_session::verify_exact_session_file(
            &session_file,
            "native-omp",
            Some(cwd_text),
        )
        .is_ok();
        assert_eq!(
            verify_omp_session_file_cached(&session_file, "native-omp", cwd_text).is_ok(),
            uncached
        );

        // Read access removed (stamp unchanged): no cached success.
        fs::remove_file(&session_file).unwrap();
        fs::rename(&target, &session_file).unwrap();
        verify_omp_session_file_cached(&session_file, "native-omp", cwd_text).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&session_file, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = verify_omp_session_file_cached(&session_file, "native-omp", cwd_text);
        fs::set_permissions(&session_file, fs::Permissions::from_mode(0o600)).unwrap();
        // Root opens a 0o000 file anyway (CI containers run as root).
        if unsafe { libc::geteuid() } != 0 {
            assert!(unreadable.is_err());
        }
    }

    #[test]
    fn omp_session_verification_follows_a_retargeted_workspace_alias() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let elsewhere = root.path().join("elsewhere");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&workspace, &alias).unwrap();
        let session_file = root.path().join("session.jsonl");
        fs::write(
            &session_file,
            format!(
                "{{\"type\":\"session\",\"id\":\"native-omp\",\"cwd\":\"{}\"}}\n",
                alias.display()
            ),
        )
        .unwrap();
        fs::File::options()
            .write(true)
            .open(&session_file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        let cwd = workspace.to_str().unwrap();
        let before =
            crate::omp_session::verify_exact_session_file(&session_file, "native-omp", Some(cwd))
                .is_ok();
        assert_eq!(
            verify_omp_session_file_cached(&session_file, "native-omp", cwd).is_ok(),
            before
        );

        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &alias).unwrap();
        let after =
            crate::omp_session::verify_exact_session_file(&session_file, "native-omp", Some(cwd))
                .is_ok();
        assert_eq!(
            verify_omp_session_file_cached(&session_file, "native-omp", cwd).is_ok(),
            after
        );
    }

    #[test]
    fn omp_resume_owner_with_incomplete_birth_identity_is_unavailable() {
        let pid = std::process::id();
        assert_eq!(
            validate_omp_owners(&json!({"launcher_pid": pid}), None),
            Err("owner_unverifiable")
        );
        assert_eq!(
            validate_omp_owners(
                &json!({
                    "provider_process_start_time": "Mon Jan  1 00:00:00 2024"
                }),
                None,
            ),
            Err("owner_unverifiable")
        );

        let birth = "Mon Jan  1 00:00:00 2024";
        let owner = json!({
            "launcher_pid": pid,
            "launcher_process_start_time": birth,
        });
        assert_eq!(validate_omp_owners(&owner, None), Err("owner_unverifiable"));
        let facts = HashMap::from([(
            pid,
            ProcessFact {
                pid,
                tty: "??".to_string(),
                stat: "S".to_string(),
                lstart: birth.to_string(),
                command: "omp-helm".to_string(),
                start_time: None,
            },
        )]);
        assert_eq!(
            validate_omp_owners(&owner, Some(&facts)),
            Err("execution_owner_alive")
        );
    }

    fn write_contract(root: &Path, relative_dir: &str, session_id: &str, value: Value) {
        let dir = root.join(relative_dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("{session_id}.json")),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
    }
}
