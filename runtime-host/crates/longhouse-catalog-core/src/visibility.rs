//! Pure domain logic for session origin visibility (`evaluate_origin_visibility`,
//! `visible_in_test_scope`) and human workspace suggestion ranking
//! (`rank_human_workspace_candidates`).

use chrono::{DateTime, Duration, Utc};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const INTERNAL_CANARY_PROVIDER_ALIASES: &[&str] = &["canary", "cnary"];
pub const INTERNAL_CANARY_LABEL_PREFIXES: &[&str] = &["canary", "cnary"];
pub const PROVIDER_LIVE_CANARY_CWD_SEGMENT: &str = "/canaries/provider-live/";
pub const PROVIDER_LIVE_PROOF_WORKTREE_MARKER: &str = "longhouse-provider-live-proof";
pub const PROVIDER_FACTORY_ARTIFACT_CWD_SEGMENT: &str = "/provider-factory/artifacts/";
pub const PROVIDER_FACTORY_TEMP_CWD_PREFIXES: &[&str] = &[
    "/tmp/provider-factory-",
    "/private/tmp/provider-factory-",
];
pub const PROVIDER_FACTORY_LIVE_CELL_CWD_PREFIXES: &[&str] = &[
    "/tmp/live-cell-run-",
    "/private/tmp/live-cell-run-",
];
pub const PROVIDER_FACTORY_MACHINE_ID: &str = "provider-factory-resume";
pub const PROVIDER_COORDINATION_PROBE_CWD_PREFIXES: &[&str] = &[
    "/tmp/lhx-claude-coord-",
    "/private/tmp/lhx-claude-coord-",
];
pub const PROVIDER_EVIDENCE_CWD_PREFIXES: &[&str] = &["/tmp/", "/private/tmp/"];
pub const PROVIDER_EVIDENCE_CWD_SEGMENT: &str = "/evidence/raw/";

pub const WORKSPACE_CANDIDATE_PAGE_SIZE: usize = 5_000;
pub const WORKSPACE_CANDIDATE_MAX_PAGES: usize = 20;

/// Half-life of a session's vote for the machine and folder a new session
/// starts on. Replaying 298 real web and iOS launches (December 2026)
/// against what they then chose: machine 77% right (the last one used: 71%),
/// folder 55% (last used: 42%; the day buckets this replaced: 45%). One to
/// three days scored the same; a week kept a retired machine on top.
const USAGE_HALF_LIFE_DAYS: f64 = 3.0;

fn norm_lower(value: Option<&str>) -> String {
    value.unwrap_or("").trim().to_ascii_lowercase()
}

fn norm_token(value: Option<&str>) -> String {
    value
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .replace('-', "_")
}

pub fn is_internal_canary_provider(provider: Option<&str>) -> bool {
    let p = norm_lower(provider);
    INTERNAL_CANARY_PROVIDER_ALIASES.contains(&p.as_str())
}

pub fn classify_provider_proof_environment(
    cwd: Option<&str>,
    machine_id: Option<&str>,
) -> Option<&'static str> {
    let norm_cwd = cwd.unwrap_or("").replace('\\', "/").to_ascii_lowercase();
    let norm_mid = norm_lower(machine_id);
    let is_proof = norm_cwd.contains(PROVIDER_LIVE_CANARY_CWD_SEGMENT)
        || norm_cwd.contains(PROVIDER_LIVE_PROOF_WORKTREE_MARKER)
        || norm_cwd.contains(PROVIDER_FACTORY_ARTIFACT_CWD_SEGMENT)
        || PROVIDER_FACTORY_TEMP_CWD_PREFIXES
            .iter()
            .any(|p| norm_cwd.starts_with(p))
        || PROVIDER_FACTORY_LIVE_CELL_CWD_PREFIXES
            .iter()
            .any(|p| norm_cwd.starts_with(p))
        || PROVIDER_COORDINATION_PROBE_CWD_PREFIXES
            .iter()
            .any(|p| norm_cwd.starts_with(p))
        || (PROVIDER_EVIDENCE_CWD_PREFIXES
            .iter()
            .any(|p| norm_cwd.starts_with(p))
            && norm_cwd.contains(PROVIDER_EVIDENCE_CWD_SEGMENT))
        || norm_mid == PROVIDER_FACTORY_MACHINE_ID;
    if is_proof {
        Some("test")
    } else {
        None
    }
}

pub fn is_internal_canary(
    provider: Option<&str>,
    project: Option<&str>,
    machine_id: Option<&str>,
) -> bool {
    if is_internal_canary_provider(provider) {
        return true;
    }
    let proj = norm_lower(project);
    let mid = norm_lower(machine_id);
    INTERNAL_CANARY_LABEL_PREFIXES.iter().any(|prefix| {
        proj == *prefix
            || proj.starts_with(&format!("{prefix}-"))
            || mid == *prefix
            || mid.ends_with(&format!("-{prefix}"))
    })
}

#[derive(Debug, Clone, Default)]
pub struct SessionVisibilityFacts {
    pub provider: Option<String>,
    pub project: Option<String>,
    pub environment: Option<String>,
    pub origin_kind: Option<String>,
    pub launch_actor: Option<String>,
    pub launch_surface: Option<String>,
    pub cwd: Option<String>,
    pub machine_id: Option<String>,
    pub primary_thread_is_worker_only: bool,
    pub is_subagent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginVisibilityDecision {
    pub system_hidden: bool,
    pub title_origin_eligible: bool,
    pub reason_keys: Vec<&'static str>,
}

/// Mirrors `zerg.provider_contract.session_visibility_policy.evaluate_origin_visibility`.
///
/// Hide only on durable, positive evidence that a row is automation, test or
/// worker-only support state. Plain parentage is not enough, and missing or
/// unknown lineage fails visible: hiding an unknown native transcript would
/// lose real user work. Never add a prompt-text or transcript-content
/// heuristic here (`^Reply with exactly LH_*`, `^Hatch execution contract:`
/// were rejected): purity comes from the producer declaring itself
/// (`launch_actor`, `launch_surface`, `origin_kind`, a Hatch launch label) or
/// from structural markers such as scratch cwd paths. A native transcript in a
/// monitored provider root is a human session by default.
pub fn evaluate_origin_visibility(facts: &SessionVisibilityFacts) -> OriginVisibilityDecision {
    let mut reasons: Vec<&'static str> = Vec::new();
    let origin_kind = norm_lower(facts.origin_kind.as_deref());
    let environment = norm_lower(facts.environment.as_deref());
    let launch_actor = norm_lower(facts.launch_actor.as_deref());
    let launch_surface = norm_lower(facts.launch_surface.as_deref());

    if matches!(origin_kind.as_str(), "hatch_automation" | "test_or_canary") {
        reasons.push("hidden_origin");
    }
    if matches!(environment.as_str(), "test" | "e2e") {
        reasons.push("test_environment");
    }
    if matches!(
        launch_surface.as_str(),
        "product-e2e" | "e2e" | "test" | "qa" | "ci" | "canary" | "factory_assurance"
    ) {
        reasons.push("test_launch_surface");
    }
    if launch_actor == "automation" {
        reasons.push("automation_actor");
    }
    if classify_provider_proof_environment(facts.cwd.as_deref(), facts.machine_id.as_deref())
        == Some("test")
    {
        reasons.push("provider_proof");
    }
    if is_internal_canary(
        facts.provider.as_deref(),
        facts.project.as_deref(),
        facts.machine_id.as_deref(),
    ) {
        reasons.push("internal_canary");
    }
    // Every site that recomputes visibility (ingest, the corpus-wide reconcile
    // sweep, resume) must pass `is_subagent`, or the sweep reveals hidden
    // workers in the default timeline again (2026-08-26: 35 of the first 50
    // timeline rows on the dogfood host were subagents).
    if facts.primary_thread_is_worker_only || facts.is_subagent {
        reasons.push("worker_only");
    }

    let hidden = !reasons.is_empty();
    OriginVisibilityDecision {
        system_hidden: hidden,
        title_origin_eligible: !hidden,
        reason_keys: reasons,
    }
}

/// Mirrors `zerg.provider_contract.session_visibility_policy.visible_in_test_scope`.
pub fn visible_in_test_scope(decision: &OriginVisibilityDecision) -> bool {
    !decision.reason_keys.is_empty()
        && decision
            .reason_keys
            .iter()
            .all(|k| matches!(*k, "test_environment" | "test_launch_surface"))
}

// --- Workspace suggestion ranking ---

#[derive(Debug, Clone)]
pub struct WorkspaceSessionFacts {
    pub device_id: Option<String>,
    pub provider: Option<String>,
    pub environment: Option<String>,
    pub project: Option<String>,
    pub cwd: Option<String>,
    pub git_repo: Option<String>,
    pub git_branch: Option<String>,
    pub last_activity_at: Option<DateTime<Utc>>,
    pub started_at: Option<DateTime<Utc>>,
    pub origin_kind: Option<String>,
    pub hidden_from_default_timeline: bool,
    pub user_hidden_from_timeline: bool,
    pub launch_actor: Option<String>,
    pub is_sidechain: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceSuggestionEntry {
    pub path: String,
    pub label: String,
    pub git_repo: Option<String>,
    pub git_branch: Option<String>,
    pub score: f64,
    pub last_used_at: Option<DateTime<Utc>>,
    pub session_count: i64,
    pub device_id: Option<String>,
}

fn admissible_workspace_facts<'a>(
    facts: &'a WorkspaceSessionFacts,
    device_id: &str,
    since: DateTime<Utc>,
) -> Option<(&'a str, DateTime<Utc>)> {
    if facts.device_id.as_deref() != Some(device_id) {
        return None;
    }
    let path = facts.cwd.as_deref().unwrap_or("");
    if !path.starts_with('/') {
        return None;
    }
    let used_at = facts.last_activity_at.or(facts.started_at)?;
    if used_at < since {
        return None;
    }
    if matches!(norm_token(facts.environment.as_deref()).as_str(), "test" | "e2e") {
        return None;
    }
    if facts.hidden_from_default_timeline || facts.is_sidechain {
        return None;
    }
    if matches!(
        norm_token(facts.origin_kind.as_deref()).as_str(),
        "hatch_automation" | "test_or_canary"
    ) {
        return None;
    }
    if is_internal_canary(
        facts.provider.as_deref(),
        facts.project.as_deref(),
        facts.device_id.as_deref(),
    ) {
        return None;
    }
    if classify_provider_proof_environment(Some(path), facts.device_id.as_deref()) == Some("test") {
        return None;
    }
    Some((path, used_at))
}

fn classify_workspace_candidate<'a>(
    facts: &'a WorkspaceSessionFacts,
    device_id: &str,
    since: DateTime<Utc>,
) -> Option<(&'a str, DateTime<Utc>)> {
    let admissible = admissible_workspace_facts(facts, device_id, since)?;
    // Proven human workspace first
    if matches!(
        norm_token(facts.launch_actor.as_deref()).as_str(),
        "user" | "human_ui" | "human_shell"
    ) {
        return Some(admissible);
    }
    // Failing that, a tracked git checkout
    if !facts.git_repo.as_deref().unwrap_or("").trim().is_empty() {
        return Some(admissible);
    }
    None
}

/// How much one use at `used_at` counts at `now`: recent use beats old use, and
/// a habit beats a one-off. The one weight behind every "where" default.
pub fn usage_weight(now: DateTime<Utc>, used_at: DateTime<Utc>) -> f64 {
    let age_days = ((now - used_at).num_milliseconds() as f64 / 86_400_000.0).max(0.0);
    0.5_f64.powf(age_days / USAGE_HALF_LIFE_DAYS)
}

fn home_prefix_and_rel(path: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() >= 3
        && parts[0].is_empty()
        && matches!(parts[1], "Users" | "home")
        && !parts[2].is_empty()
        && parts[2] != ".."
        && parts[2] != "."
    {
        if parts[3..].contains(&"..") {
            return None;
        }
        let home_prefix = format!("/{}/{}", parts[1], parts[2]);
        let rel = parts[3..].join("/");
        return Some((home_prefix, rel));
    }
    None
}

fn compact_path(path: &str) -> String {
    match home_prefix_and_rel(path) {
        Some((_, rel)) if !rel.is_empty() => format!("~/{rel}"),
        Some(_) => "~".to_string(),
        None => path.to_string(),
    }
}

fn normalize_git_repo(git_repo: Option<&str>) -> Option<String> {
    let mut raw = git_repo.unwrap_or("").trim().to_ascii_lowercase();
    if raw.is_empty() {
        return None;
    }
    for prefix in ["https://", "http://", "ssh://"] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            raw = rest.to_string();
            break;
        }
    }
    if let Some(rest) = raw.strip_prefix("git@") {
        if let Some((host, tail)) = rest.split_once(':') {
            raw = format!("{host}/{tail}");
        } else {
            raw = rest.to_string();
        }
    }
    while raw.ends_with('/') {
        raw.pop();
    }
    if let Some(stripped) = raw.strip_suffix(".git") {
        raw = stripped.to_string();
    }
    if raw.is_empty() {
        None
    } else {
        Some(raw)
    }
}

#[derive(Default)]
struct WsGroup {
    count: i64,
    score: f64,
    last_used_at: Option<DateTime<Utc>>,
    git_repo: Option<String>,
    git_branch: Option<String>,
    device_id: Option<String>,
}

fn to_sorted_entries(groups: HashMap<String, WsGroup>) -> Vec<WorkspaceSuggestionEntry> {
    let mut built: Vec<WorkspaceSuggestionEntry> = groups
        .into_iter()
        .map(|(path, g)| WorkspaceSuggestionEntry {
            label: compact_path(&path),
            path,
            git_repo: g.git_repo,
            git_branch: g.git_branch,
            score: g.score,
            last_used_at: g.last_used_at,
            session_count: g.count,
            device_id: g.device_id,
        })
        .collect();
    built.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.last_used_at.cmp(&a.last_used_at))
            .then_with(|| a.path.cmp(&b.path))
    });
    built
}

/// Mirrors `zerg.services.workspace_suggestion_projection.rank_human_workspace_candidates`.
pub fn rank_human_workspace_candidates(
    facts: &[WorkspaceSessionFacts],
    device_id: &str,
    now: DateTime<Utc>,
    days_back: i64,
    limit: usize,
    remote_facts: &[WorkspaceSessionFacts],
) -> Vec<WorkspaceSuggestionEntry> {
    let since = now - Duration::days(days_back);
    let mut groups: HashMap<String, WsGroup> = HashMap::new();
    let mut local_repos: HashSet<String> = HashSet::new();
    let mut target_home_prefix: Option<String> = None;
    let mut target_home_seen_at: Option<DateTime<Utc>> = None;

    for item in facts {
        let Some((path, used_at)) = classify_workspace_candidate(item, device_id, since) else {
            continue;
        };
        let group = groups.entry(path.to_string()).or_insert_with(|| WsGroup {
            device_id: Some(device_id.to_string()),
            ..Default::default()
        });
        group.count += 1;
        group.score += usage_weight(now, used_at);
        if group.last_used_at.map(|t| used_at > t).unwrap_or(true) {
            group.last_used_at = Some(used_at);
            group.git_repo = item.git_repo.clone();
            group.git_branch = item.git_branch.clone();
        }
        if let Some(repo_key) = normalize_git_repo(item.git_repo.as_deref()) {
            local_repos.insert(repo_key);
        }
        if let Some((prefix, _)) = home_prefix_and_rel(path) {
            if target_home_seen_at.map(|t| used_at > t).unwrap_or(true) {
                target_home_prefix = Some(prefix);
                target_home_seen_at = Some(used_at);
            }
        }
    }

    let mut entries = to_sorted_entries(groups);

    if !remote_facts.is_empty() && entries.len() < limit {
        let local_paths: HashSet<String> = entries.iter().map(|e| e.path.clone()).collect();
        let mut remote_groups: HashMap<String, WsGroup> = HashMap::new();
        for item in remote_facts {
            let remote_dev = item.device_id.as_deref().unwrap_or("").trim();
            if remote_dev.is_empty() || remote_dev == device_id {
                continue;
            }
            let Some((raw_path, used_at)) = classify_workspace_candidate(item, remote_dev, since)
            else {
                continue;
            };
            let Some(repo_key) = normalize_git_repo(item.git_repo.as_deref()) else {
                continue;
            };
            if local_repos.contains(&repo_key) {
                continue;
            }
            let Some((_, rel)) = home_prefix_and_rel(raw_path) else {
                continue;
            };
            let rewritten_path = match &target_home_prefix {
                Some(prefix) if !rel.is_empty() => format!("{prefix}/{rel}"),
                Some(prefix) => prefix.clone(),
                None if !rel.is_empty() => format!("~/{rel}"),
                None => "~".to_string(),
            };
            if local_paths.contains(&rewritten_path) {
                continue;
            }
            let group = remote_groups.entry(rewritten_path).or_default();
            group.count += 1;
            group.score += usage_weight(now, used_at);
            if group.last_used_at.map(|t| used_at > t).unwrap_or(true) {
                group.last_used_at = Some(used_at);
                group.git_repo = item.git_repo.clone();
                group.git_branch = item.git_branch.clone();
                group.device_id = Some(remote_dev.to_string());
            }
        }
        let remaining = limit.saturating_sub(entries.len());
        entries.extend(to_sorted_entries(remote_groups).into_iter().take(remaining));
    }

    entries.truncate(limit);
    entries
}

/// Helper to aggregate visibility reason counts in deterministic key order.
pub fn increment_reason_counts(counts: &mut BTreeMap<String, i64>, reasons: &[&str]) {
    for r in reasons {
        *counts.entry((*r).to_string()).or_insert(0) += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn visibility_policy_distinguishes_test_scope_from_automation() {
        let test_env = evaluate_origin_visibility(&SessionVisibilityFacts {
            environment: Some("test".into()),
            ..Default::default()
        });
        assert!(test_env.system_hidden);
        assert!(visible_in_test_scope(&test_env));

        let auto = evaluate_origin_visibility(&SessionVisibilityFacts {
            environment: Some("test".into()),
            origin_kind: Some("hatch_automation".into()),
            ..Default::default()
        });
        assert!(auto.system_hidden);
        assert!(!visible_in_test_scope(&auto));

        let human = evaluate_origin_visibility(&SessionVisibilityFacts {
            provider: Some("claude".into()),
            project: Some("zerg".into()),
            cwd: Some("/Users/dev/git/zerg".into()),
            ..Default::default()
        });
        assert!(!human.system_hidden);
        assert!(!visible_in_test_scope(&human));
    }

    #[test]
    fn unknown_lineage_and_prompt_like_text_fail_visible() {
        // A parent-less child and a project name that looks like a harness
        // prompt carry no positive evidence, so the row stays on the timeline.
        let d = evaluate_origin_visibility(&SessionVisibilityFacts {
            provider: Some("claude".into()),
            project: Some("Reply with exactly LH_OK".into()),
            primary_thread_is_worker_only: false,
            is_subagent: false,
            ..Default::default()
        });
        assert!(!d.system_hidden);
        assert!(d.title_origin_eligible);
        let worker = evaluate_origin_visibility(&SessionVisibilityFacts {
            is_subagent: true,
            ..Default::default()
        });
        assert_eq!(worker.reason_keys, vec!["worker_only"]);
    }

    #[test]
    fn workspace_ranking_prefers_local_and_rewrites_remote_home_prefix() {
        let now = Utc.with_ymd_and_hms(2026, 12, 12, 0, 0, 0).unwrap();
        let local = vec![WorkspaceSessionFacts {
            device_id: Some("cinder".into()),
            provider: Some("claude".into()),
            environment: Some("mac".into()),
            project: Some("zerg".into()),
            cwd: Some("/Users/david/git/zerg".into()),
            git_repo: Some("git@github.com:cipher982/longhouse.git".into()),
            git_branch: Some("main".into()),
            last_activity_at: Some(now - Duration::hours(2)),
            started_at: Some(now - Duration::hours(3)),
            origin_kind: None,
            hidden_from_default_timeline: false,
            user_hidden_from_timeline: false,
            launch_actor: Some("user".into()),
            is_sidechain: false,
        }];
        let remote = vec![
            WorkspaceSessionFacts {
                device_id: Some("cube-ws".into()),
                provider: Some("claude".into()),
                environment: Some("linux".into()),
                project: Some("other".into()),
                cwd: Some("/home/david/git/other".into()),
                git_repo: Some("https://github.com/cipher982/other.git".into()),
                git_branch: Some("main".into()),
                last_activity_at: Some(now - Duration::hours(1)),
                started_at: Some(now - Duration::hours(1)),
                origin_kind: None,
                hidden_from_default_timeline: false,
                user_hidden_from_timeline: false,
                launch_actor: None,
                is_sidechain: false,
            },
            // Same repo as local -> deduplicated out
            WorkspaceSessionFacts {
                device_id: Some("cube-ws".into()),
                provider: Some("claude".into()),
                environment: Some("linux".into()),
                project: Some("zerg".into()),
                cwd: Some("/home/david/git/zerg".into()),
                git_repo: Some("https://github.com/cipher982/longhouse".into()),
                git_branch: Some("main".into()),
                last_activity_at: Some(now - Duration::hours(1)),
                started_at: Some(now - Duration::hours(1)),
                origin_kind: None,
                hidden_from_default_timeline: false,
                user_hidden_from_timeline: false,
                launch_actor: Some("user".into()),
                is_sidechain: false,
            },
        ];
        let ranked = rank_human_workspace_candidates(&local, "cinder", now, 30, 5, &remote);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].path, "/Users/david/git/zerg");
        assert_eq!(ranked[0].label, "~/git/zerg");
        assert_eq!(ranked[1].path, "/Users/david/git/other");
        assert_eq!(ranked[1].device_id.as_deref(), Some("cube-ws"));
    }

    #[test]
    fn usage_weight_lets_a_habit_beat_a_one_off_and_new_use_beat_old() {
        let now = Utc.with_ymd_and_hms(2026, 12, 24, 12, 0, 0).unwrap();
        let days = |d: i64| usage_weight(now, now - Duration::days(d));
        assert!((days(0) - 1.0).abs() < 1e-9);
        assert!((days(3) - 0.5).abs() < 1e-9);
        // One launch today loses to a few over the last two days.
        assert!(days(0) < days(1) + days(1) + days(2));
        // Thirty launches a month ago lose to one today.
        assert!(30.0 * days(30) < days(0));
        // A clock ahead of ours never counts for more than now.
        assert!((usage_weight(now, now + Duration::hours(5)) - 1.0).abs() < 1e-9);
    }
}
