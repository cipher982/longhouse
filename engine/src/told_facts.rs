//! Which facts about this machine the Runtime Host still has to be told.
//!
//! The daemon describes the whole machine afresh on every pass, including
//! thousands of sessions that ended long ago. A report carries only the facts
//! the host does not already hold as they now stand; leaving one out takes
//! nothing back. No fact is taken as held for good: the host may have had
//! nothing to attach it to yet, such as the exit of a run it did not know. What
//! was told is kept in memory, so a restarted daemon tells everything once more.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

use crate::heartbeat::{
    ActivityEvidence, ContinuationEvidence, ControlEvidence, MachineEvidence, RunEvidence,
};

/// Facts in one report (`MAX_REDUCER_FACTS` on the host, which refuses more).
/// The rest go in the next ones.
const MAX_FACTS: usize = 256;

/// How long a fact that does not change is left unsaid. The Runtime Host offers
/// Resume for 12 hours after it was last told the session can be resumed
/// (`CONTINUATION_RETENTION_HOURS`).
const HOLDS: Duration = Duration::hours(4);

trait Fact: Serialize + Clone {
    /// What the fact is about, or None when it names no run or lease the host
    /// could attach it to. Such a fact stays on this machine.
    fn subject(&self) -> Option<String>;

    /// The fact without the time of the check that produced it. Every pass
    /// checks again, and that alone is not news.
    fn content(&self) -> Self;

    /// How long it goes unsaid once told. At most `HOLDS`.
    fn holds(&self) -> Duration {
        HOLDS
    }
}

impl Fact for ActivityEvidence {
    fn subject(&self) -> Option<String> {
        let run = self
            .run_id
            .as_deref()
            .filter(|run| !run.trim().is_empty())?;
        Some(format!("activity:{run}:{}", self.source))
    }

    /// The provider wrote this time when its status changed.
    fn content(&self) -> Self {
        self.clone()
    }
}

impl Fact for ControlEvidence {
    fn subject(&self) -> Option<String> {
        let lease = self.lease_generation.as_deref()?.trim();
        let connection = self.connection_id.as_deref()?.trim();
        (!lease.is_empty() && !connection.is_empty())
            .then(|| format!("control:{connection}:{lease}"))
    }

    fn content(&self) -> Self {
        Self {
            observed_at: String::new(),
            ..self.clone()
        }
    }

    /// A lease is renewed a third of the way in. One that is gone stays gone.
    fn holds(&self) -> Duration {
        if self.state == "detached" {
            return HOLDS;
        }
        HOLDS.min(Duration::milliseconds(self.lease_ttl_ms as i64) / 3)
    }
}

impl Fact for RunEvidence {
    fn subject(&self) -> Option<String> {
        Some(format!("run:{}", self.run_id))
    }

    fn content(&self) -> Self {
        Self {
            observed_at: String::new(),
            ..self.clone()
        }
    }
}

impl Fact for ContinuationEvidence {
    fn subject(&self) -> Option<String> {
        Some(format!("resume:{}:{}", self.session_id, self.raw_locator))
    }

    fn content(&self) -> Self {
        Self {
            observed_at: String::new(),
            valid_until: String::new(),
            ..self.clone()
        }
    }
}

/// The facts of one report: what each is about, and what it says.
#[derive(Debug, Default)]
pub(crate) struct Telling {
    at: DateTime<Utc>,
    facts: Vec<(String, String)>,
}

#[derive(Debug, Default)]
pub(crate) struct ToldFacts(HashMap<String, (String, DateTime<Utc>)>);

impl ToldFacts {
    /// Cut `evidence` down to what the host has to be told, most urgent first.
    pub(crate) fn keep_untold(&self, evidence: &mut MachineEvidence, at: DateTime<Utc>) -> Telling {
        let facts = Vec::new();
        let mut telling = Telling { at, facts };
        self.keep(&mut evidence.activity, &mut telling);
        self.keep(&mut evidence.control, &mut telling);
        self.keep(&mut evidence.run, &mut telling);
        self.keep(&mut evidence.continuation, &mut telling);
        telling
    }

    fn keep<F: Fact>(&self, facts: &mut Vec<F>, telling: &mut Telling) {
        facts.retain(|fact| {
            let Some(subject) = fact.subject().filter(|_| telling.facts.len() < MAX_FACTS) else {
                return false;
            };
            let content = serde_json::to_string(&fact.content()).expect("a fact must serialize");
            let held = self.0.get(&subject).is_some_and(|(told, told_at)| {
                *told == content
                    && (Duration::zero()..fact.holds()).contains(&(telling.at - *told_at))
            });
            if !held {
                telling.facts.push((subject, content));
            }
            !held
        });
    }

    /// The host answered for a report. `partial` means it could not use one of
    /// the facts. What is wrong is in the fact itself, so it would be next time
    /// too. True when the report was full, so there may be more to tell.
    pub(crate) fn record(&mut self, telling: Telling, answer: Option<&str>) -> bool {
        if !matches!(answer, Some("applied" | "partial")) {
            return false;
        }
        let full = telling.facts.len() == MAX_FACTS;
        let at = telling.at;
        // Due again whatever it says, or about something this machine no longer
        // describes.
        self.0.retain(|_, (_, told_at)| at - *told_at < HOLDS);
        self.0.extend(
            telling
                .facts
                .into_iter()
                .map(|(subject, content)| (subject, (content, at))),
        );
        full
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control(name: &str, state: &str) -> ControlEvidence {
        ControlEvidence {
            authority_class: "provider_control".to_string(),
            provider: "omp".to_string(),
            session_id: name.to_string(),
            run_id: Some(format!("run-{name}")),
            provider_session_id: None,
            connection_id: Some(name.to_string()),
            lease_generation: Some("1".to_string()),
            ownership: "managed".to_string(),
            state: state.to_string(),
            terminal_attached: None,
            bridge_status: None,
            thread_subscription_status: None,
            lease_ttl_ms: 15 * 60 * 1000,
            granted_operations: Vec::new(),
            source: "omp_helm_scan".to_string(),
            observed_at: String::new(),
        }
    }

    fn exit(run: &str) -> RunEvidence {
        RunEvidence {
            authority_class: "exact_process_exit".to_string(),
            provider: "omp".to_string(),
            session_id: "dead".to_string(),
            run_id: run.to_string(),
            state: "ended".to_string(),
            end_reason: "process_gone".to_string(),
            process_role: "provider".to_string(),
            pid: 7,
            process_start_time: "then".to_string(),
            boot_id: "boot".to_string(),
            source: "omp_helm_scan".to_string(),
            observed_at: String::new(),
        }
    }

    fn resumable(name: &str) -> ContinuationEvidence {
        ContinuationEvidence {
            authority_class: "retained_launch_contract".to_string(),
            provider: "omp".to_string(),
            session_id: name.to_string(),
            provider_session_id: None,
            cwd: None,
            contract_state: "valid".to_string(),
            unavailable_reason: None,
            observed_at: String::new(),
            valid_until: String::new(),
            source: "scan".to_string(),
            raw_locator: format!("{name}.json"),
        }
    }

    /// The machine as one pass finds it: every time-of-check is the pass's own.
    fn machine(
        mut control: Vec<ControlEvidence>,
        mut continuation: Vec<ContinuationEvidence>,
        at: DateTime<Utc>,
    ) -> MachineEvidence {
        control
            .iter_mut()
            .for_each(|fact| fact.observed_at = at.to_rfc3339());
        continuation
            .iter_mut()
            .for_each(|fact| fact.observed_at = at.to_rfc3339());
        MachineEvidence {
            schema_version: 3,
            observed_at: at.to_rfc3339(),
            run: Vec::new(),
            activity: Vec::new(),
            control,
            process_snapshot_scopes: Vec::new(),
            continuation,
        }
    }

    #[test]
    fn a_quiet_machine_repeats_only_what_would_lapse() {
        let start = DateTime::UNIX_EPOCH;
        let mut told = ToldFacts::default();
        let mut report = |minute: i64, live: &str| {
            let at = start + Duration::minutes(minute);
            let leases = vec![control("live", live), control("dead", "detached")];
            let mut evidence = machine(leases, vec![resumable("old")], at);
            evidence.run = vec![exit("dead")];
            evidence.run[0].observed_at = at.to_rfc3339();
            let telling = told.keep_untold(&mut evidence, at);
            let said: Vec<String> = telling
                .facts
                .iter()
                .map(|(about, _)| about.clone())
                .collect();
            told.record(telling, Some("applied"));
            said.join(" ")
        };
        let (live, dead, old) = ("control:live:1", "control:dead:1", "resume:old:old.json");

        assert_eq!(
            report(0, "attached"),
            format!("{live} {dead} run:dead {old}")
        );
        assert_eq!(report(1, "attached"), "");
        assert_eq!(report(2, "degraded"), live, "a change goes out at once");
        assert_eq!(report(6, "degraded"), "");
        assert_eq!(report(7, "degraded"), live, "a third of its 15 minutes");
        let all = format!("{live} {dead} run:dead {old}");
        assert_eq!(report(4 * 60, "degraded"), all, "nothing is held for good");
        assert_eq!(report(-60, "degraded"), all, "the clock went back");
    }

    #[test]
    fn more_facts_than_fit_follow_in_the_next_reports_behind_the_live_ones() {
        let at = DateTime::UNIX_EPOCH;
        let history: Vec<_> = (0..MAX_FACTS * 2)
            .map(|n| resumable(&n.to_string()))
            .collect();
        let mut told = ToldFacts::default();
        let mut reports = Vec::new();
        for _ in 0..3 {
            let mut evidence = machine(vec![control("live", "attached")], history.clone(), at);
            let telling = told.keep_untold(&mut evidence, at);
            let more = told.record(telling, Some("applied"));
            reports.push((evidence.control.len(), evidence.continuation.len(), more));
        }
        assert_eq!(
            reports,
            [
                (1, MAX_FACTS - 1, true),
                (0, MAX_FACTS, true),
                (0, 1, false)
            ]
        );
    }

    #[test]
    fn a_fact_is_told_until_the_host_answers_for_it() {
        let at = DateTime::UNIX_EPOCH;
        let mut told = ToldFacts::default();
        let mut tell = |answer| {
            let mut evidence = machine(vec![control("live", "attached")], Vec::new(), at);
            let telling = told.keep_untold(&mut evidence, at);
            told.record(telling, answer);
            evidence.control.len()
        };
        assert_eq!(tell(None), 1);
        assert_eq!(tell(Some("failed")), 1);
        assert_eq!(tell(Some("partial")), 1);
        assert_eq!(tell(Some("applied")), 0, "a partial answer is an answer");
    }

    #[test]
    fn what_this_machine_no_longer_describes_is_forgotten() {
        let mut told = ToldFacts::default();
        for hour in 0..24 {
            let at = DateTime::UNIX_EPOCH + Duration::hours(hour);
            let mut evidence = machine(Vec::new(), vec![resumable(&hour.to_string())], at);
            let telling = told.keep_untold(&mut evidence, at);
            told.record(telling, Some("applied"));
        }
        assert_eq!(told.0.len(), 4);
    }

    #[test]
    fn a_fact_about_no_run_or_lease_stays_on_the_machine() {
        let mut unowned = control("live", "attached");
        unowned.connection_id = None;
        let mut evidence = machine(vec![unowned], Vec::new(), DateTime::UNIX_EPOCH);
        let telling = ToldFacts::default().keep_untold(&mut evidence, DateTime::UNIX_EPOCH);
        assert!(evidence.control.is_empty() && telling.facts.is_empty());
    }
}
