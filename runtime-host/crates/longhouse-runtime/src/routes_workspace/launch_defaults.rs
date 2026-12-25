//! What a new session starts on: the one place that decides it, for web and iOS.
//!
//! The evidence is the sessions the owner started, on any client. No client
//! keeps its own memory, so a launch from the phone counts on the laptop.
//!
//! - **Machine** (and folder, ranked by `machine.workspace.list.v2`): where the
//!   owner has been working, by `usage_weight`. One launch elsewhere does not
//!   move it.
//! - **Agent, model and effort**: what the owner last started, on any machine,
//!   that this machine can run. People alternate between agents, so the newest
//!   choice predicts the next one better than a tally does (50% against 41% in
//!   the replay described at `usage_weight`).
//!
//! Without evidence: the first launchable machine, Codex or the first agent
//! offered, and the model `starting_model` falls back to.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use longhouse_catalog_core::visibility::usage_weight;
use longhouse_core::state_projector::parse_dt;
use serde_json::{json, Value};

use crate::http_util::str_field;
use crate::AppState;

struct Launch {
    device_id: String,
    provider: String,
    started_at: DateTime<Utc>,
    model: Option<String>,
    effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StartingModel {
    pub model: String,
    pub effort: Option<String>,
}

/// The sessions the owner started, newest first.
#[derive(Default)]
pub(crate) struct LaunchHistory(Vec<Launch>);

impl LaunchHistory {
    /// Defaults are a convenience: a failed read means no evidence, never a
    /// machine list or model list that does not load.
    pub(super) async fn load(state: &AppState, owner_id: i64) -> Self {
        match state
            .catalog
            .call("launch.recent.list.v2", json!({ "owner_id": owner_id }))
            .await
        {
            Ok(payload) => Self::from_rows(&payload["launches"]),
            Err(err) => {
                tracing::warn!(owner_id, %err, "recent launches unavailable; new sessions start on fallbacks");
                Self::default()
            }
        }
    }

    pub(super) fn from_rows(rows: &Value) -> Self {
        let text = |row: &Value, key: &str| {
            str_field(row, key)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        };
        Self(
            rows.as_array()
                .into_iter()
                .flatten()
                .filter_map(|row| {
                    Some(Launch {
                        device_id: text(row, "device_id")?,
                        provider: text(row, "provider")?.to_ascii_lowercase(),
                        started_at: parse_dt(row.get("started_at")?, true)?,
                        model: text(row, "model"),
                        effort: text(row, "effort").map(|e| e.to_ascii_lowercase()),
                    })
                })
                .collect(),
        )
    }

    pub(super) fn default_provider<'a>(&self, offered: &[&'a str]) -> Option<&'a str> {
        let find = |name: &str| offered.iter().copied().find(|p| *p == name);
        self.0
            .iter()
            .find_map(|launch| find(&launch.provider))
            .or_else(|| find("codex"))
            .or_else(|| offered.first().copied())
    }

    /// Sets `launch.is_default` on the launchable machine used most lately, or
    /// on the first launchable one. `machines` is already in display order.
    /// When a machine used more cannot start a session now, `launch.instead_of`
    /// names it, so the form can say why it starts somewhere else.
    pub(super) fn mark_default_machine(&self, machines: &mut [Value], now: DateTime<Utc>) {
        let mut score: HashMap<&str, f64> = HashMap::new();
        for launch in &self.0 {
            *score.entry(&launch.device_id).or_default() += usage_weight(now, launch.started_at);
        }
        let mut ready: Option<(usize, f64)> = None;
        let mut blocked: Option<(usize, f64)> = None;
        for (index, machine) in machines.iter().enumerate() {
            let can_launch = machine["launch"]["providers"]
                .as_array()
                .is_some_and(|providers| !providers.is_empty());
            let best = if can_launch { &mut ready } else { &mut blocked };
            let points = str_field(machine, "device_id")
                .and_then(|id| score.get(id))
                .copied()
                .unwrap_or(0.0);
            if best.is_none_or(|(_, top)| points > top) {
                *best = Some((index, points));
            }
        }
        let Some((index, points)) = ready else {
            return;
        };
        let usual = blocked
            .filter(|(_, top)| *top > points)
            .map(|(usual, _)| machines[usual]["device_id"].clone());
        machines[index]["launch"]["is_default"] = json!(true);
        machines[index]["launch"]["instead_of"] = json!(usual);
    }
}

fn row_runs(row: &Value, model: &str) -> bool {
    str_field(row, "model").is_some_and(|m| m.eq_ignore_ascii_case(model))
        || row["effort_variants"].as_object().is_some_and(|variants| {
            variants
                .values()
                .filter_map(Value::as_str)
                .any(|v| v.eq_ignore_ascii_case(model))
        })
}

/// Not being retired, and not waiting for a newer CLI on this machine.
fn is_current(row: &Value) -> bool {
    row["tier"] != "deprecated" && row["update_required"] != true
}

/// The model a new `provider` session on `device_id` starts on. `rows` are the
/// picker's rows and `cli_default` is what the CLI's own config names. None
/// leaves the choice to the CLI, whose default the picker shows by name.
///
/// In order: the model last started that this machine can run; a pinned model;
/// the CLI's default unless it is being retired; the model that ran here last;
/// the first one the provider lists as current. A model only seen in history
/// ranks behind every listed one: it is off the list because it is old.
pub(super) fn starting_model(
    launches: &LaunchHistory,
    device_id: &str,
    provider: &str,
    multi_upstream: bool,
    rows: &[Value],
    cli_default: &Value,
) -> Option<StartingModel> {
    let listed = |row: &&Value| row["source"] == "machine" && is_current(row);
    let last_started = launches.0.iter().find_map(|launch| {
        let model = launch.model.as_deref()?;
        if !launch.provider.eq_ignore_ascii_case(provider) {
            return None;
        }
        let here = launch.device_id == device_id;
        // OMP, Pi and OpenCode ids name the account that pays, and that
        // belongs to the machine: never carry one to another machine.
        if multi_upstream && !here {
            return None;
        }
        let runs = match rows.iter().find(|row| row_runs(row, model)) {
            Some(row) if !is_current(row) => false,
            Some(row) => here || row["source"] == "machine",
            // A hand-typed id is on no list, but it did run here.
            None => here,
        };
        runs.then(|| StartingModel {
            model: model.to_string(),
            effort: launch.effort.clone(),
        })
    });
    if last_started.is_some() {
        return last_started;
    }

    let plain = |row: &Value| {
        str_field(row, "model").map(|model| StartingModel {
            model: model.to_string(),
            effort: None,
        })
    };
    if let Some(row) = rows.iter().filter(listed).find(|row| row["pinned"] == true) {
        return plain(row);
    }
    if !cli_default.is_null() {
        let outdated = str_field(cli_default, "model").is_some_and(|model| {
            rows.iter()
                .any(|row| row_runs(row, model) && !is_current(row))
        });
        if !outdated {
            return None;
        }
    }
    rows.iter()
        .filter(listed)
        .filter(|row| row["last_used_at"].is_string())
        .max_by_key(|row| str_field(row, "last_used_at").map(String::from))
        .or_else(|| {
            rows.iter()
                .filter(listed)
                .find(|row| row["tier"] == "primary")
        })
        .or_else(|| rows.iter().find(listed))
        // No list from this machine: only a model that ran on it is known to run.
        .or_else(|| rows.iter().find(|row| row["device_id"] == device_id))
        .and_then(plain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 24, 12, 0, 0).unwrap()
    }

    /// (hours ago, machine, agent, model, effort), newest first.
    fn history(rows: &[(i64, &str, &str, Option<&str>, Option<&str>)]) -> LaunchHistory {
        LaunchHistory::from_rows(&Value::Array(
            rows.iter()
                .map(|(hours, device, provider, model, effort)| {
                    json!({
                        "device_id": device, "provider": provider, "model": model, "effort": effort,
                        "started_at": (now() - Duration::hours(*hours)).to_rfc3339(),
                    })
                })
                .collect(),
        ))
    }

    fn machines(ids: &[(&str, bool)]) -> Vec<Value> {
        ids.iter()
            .map(|(id, ready)| {
                let providers = if *ready {
                    json!([{"provider": "codex"}])
                } else {
                    json!([])
                };
                json!({"device_id": id, "launch": {"providers": providers, "is_default": false}})
            })
            .collect()
    }

    fn default_machine(history: &LaunchHistory, ids: &[(&str, bool)]) -> Option<String> {
        let mut list = machines(ids);
        history.mark_default_machine(&mut list, now());
        let marked: Vec<_> = list
            .iter()
            .filter(|m| m["launch"]["is_default"] == true)
            .map(|m| m["device_id"].as_str().unwrap().to_string())
            .collect();
        assert!(marked.len() <= 1, "one default at most: {marked:?}");
        marked.into_iter().next()
    }

    fn listed(model: &str, tier: &str) -> Value {
        json!({"model": model, "source": "machine", "tier": tier, "last_used_at": null,
               "pinned": false, "update_required": false})
    }

    #[test]
    fn a_single_launch_elsewhere_does_not_move_the_default_machine() {
        let h = history(&[
            (1, "build-box", "codex", None, None),
            (5, "workbench", "claude", None, None),
            (20, "workbench", "codex", None, None),
            (30, "workbench", "claude", None, None),
            (40, "laptop", "omp", None, None),
        ]);
        let all = [("laptop", true), ("build-box", true), ("workbench", true)];
        assert_eq!(default_machine(&h, &all).as_deref(), Some("workbench"));
        // The usual machine is asleep: the next most used one, not the first by name.
        let asleep = [("build-box", true), ("spare", true), ("workbench", false)];
        assert_eq!(default_machine(&h, &asleep).as_deref(), Some("build-box"));
    }

    #[test]
    fn the_default_machine_names_the_usual_one_it_stands_in_for() {
        let h = history(&[
            (1, "build-box", "codex", None, None),
            (5, "workbench", "claude", None, None),
            (6, "workbench", "claude", None, None),
            (40, "laptop", "omp", None, None),
        ]);
        let instead_of = |ids: &[(&str, bool)]| {
            let mut list = machines(ids);
            h.mark_default_machine(&mut list, now());
            list.iter()
                .find(|m| m["launch"]["is_default"] == true)
                .map(|m| m["launch"]["instead_of"].clone())
        };
        assert_eq!(
            instead_of(&[("build-box", true), ("workbench", false)]),
            Some(json!("workbench"))
        );
        // A machine used less than the default is not missed.
        assert_eq!(
            instead_of(&[("workbench", true), ("laptop", false)]),
            Some(Value::Null)
        );
        assert_eq!(instead_of(&[("workbench", false)]), None);
    }

    #[test]
    fn a_machine_with_no_list_starts_only_on_a_model_that_ran_there() {
        let ran_on = |device: &str| {
            json!({"model": "gpt-6.3-astra", "source": "history", "device_id": device,
                   "tier": null, "last_used_at": "2026-12-05T00:00:00Z"})
        };
        let start = |rows: &[Value]| {
            starting_model(
                &LaunchHistory::default(),
                "workbench",
                "codex",
                false,
                rows,
                &Value::Null,
            )
            .map(|start| start.model)
        };
        assert_eq!(start(&[ran_on("laptop")]), None);
        assert_eq!(
            start(&[ran_on("laptop"), ran_on("workbench")]).as_deref(),
            Some("gpt-6.3-astra")
        );
    }

    #[test]
    fn without_launches_the_first_ready_machine_and_codex_are_the_defaults() {
        let none = LaunchHistory::default();
        assert_eq!(
            default_machine(&none, &[("a", false), ("b", true), ("c", true)]).as_deref(),
            Some("b")
        );
        assert_eq!(default_machine(&none, &[("a", false)]), None);
        assert_eq!(none.default_provider(&["claude", "codex"]), Some("codex"));
        assert_eq!(none.default_provider(&["claude", "omp"]), Some("claude"));
        assert_eq!(none.default_provider(&[]), None);
    }

    #[test]
    fn the_agent_is_the_last_one_started_that_the_machine_offers() {
        let h = history(&[
            (1, "workbench", "claude", None, None),
            (2, "laptop", "omp", None, None),
            (3, "workbench", "codex", None, None),
        ]);
        assert_eq!(h.default_provider(&["claude", "codex"]), Some("claude"));
        assert_eq!(h.default_provider(&["codex", "omp"]), Some("omp"));
    }

    #[test]
    fn a_machine_used_long_ago_starts_on_the_model_used_now() {
        let h = history(&[
            (1, "workbench", "codex", Some("gpt-6.3-astra"), Some("high")),
            (900, "build-box", "codex", Some("gpt-5.6-luna"), None),
        ]);
        let rows = [
            listed("gpt-6.3-astra", "primary"),
            listed("gpt-5.6-luna", "legacy"),
        ];
        let start = starting_model(&h, "build-box", "codex", false, &rows, &Value::Null).unwrap();
        assert_eq!(start.model, "gpt-6.3-astra");
        assert_eq!(start.effort.as_deref(), Some("high"));
        // Until that machine's CLI can run it.
        let old_cli = [listed("gpt-5.6-luna", "legacy")];
        let start = starting_model(&h, "build-box", "codex", false, &old_cli, &Value::Null);
        assert_eq!(start.unwrap().model, "gpt-5.6-luna");
    }

    #[test]
    fn the_last_started_model_beats_the_cli_config() {
        let h = history(&[(1, "workbench", "codex", Some("gpt-6.3-astra"), None)]);
        let rows = [
            listed("gpt-6.3-astra", "primary"),
            listed("gpt-6-luna", "legacy"),
        ];
        let config = json!({"model": "gpt-6-luna", "label": "GPT-6-Luna"});
        let start = starting_model(&h, "workbench", "codex", false, &rows, &config);
        assert_eq!(start.unwrap().model, "gpt-6.3-astra");
    }

    #[test]
    fn a_billing_route_never_crosses_machines() {
        let h = history(&[
            (
                1,
                "laptop",
                "omp",
                Some("amazon-bedrock/gpt-6.3-astra"),
                None,
            ),
            (9, "workbench", "omp", Some("cursor/gemini-4-neon"), None),
        ]);
        let rows = [
            listed("amazon-bedrock/gpt-6.3-astra", "primary"),
            listed("cursor/gemini-4-neon", "primary"),
        ];
        let start = |device| {
            starting_model(&h, device, "omp", true, &rows, &Value::Null)
                .unwrap()
                .model
        };
        assert_eq!(start("workbench"), "cursor/gemini-4-neon");
        assert_eq!(start("laptop"), "amazon-bedrock/gpt-6.3-astra");
    }

    #[test]
    fn retired_and_too_new_models_are_skipped_and_hand_typed_ones_kept() {
        let mut too_new = listed("gpt-7", "primary");
        too_new["update_required"] = json!(true);
        let rows = [
            too_new,
            listed("gpt-6-sol", "deprecated"),
            listed("gpt-6.3-astra", "primary"),
        ];
        let h = history(&[
            (1, "workbench", "codex", Some("gpt-7"), None),
            (2, "workbench", "codex", Some("gpt-6-sol"), None),
            (3, "workbench", "codex", Some("my-preview-id"), None),
        ]);
        let start = |device| starting_model(&h, device, "codex", false, &rows, &Value::Null);
        assert_eq!(start("workbench").unwrap().model, "my-preview-id");
        assert_eq!(start("laptop").unwrap().model, "gpt-6.3-astra");
    }

    #[test]
    fn effort_variants_match_the_row_that_holds_them() {
        let h = history(&[(1, "laptop", "antigravity", Some("gemini-helium-high"), None)]);
        let rows = [
            json!({"model": "gemini-helium-medium", "source": "machine", "tier": null,
            "effort_variants": {"medium": "gemini-helium-medium", "high": "gemini-helium-high"}}),
        ];
        let start = starting_model(&h, "workbench", "antigravity", false, &rows, &Value::Null);
        assert_eq!(start.unwrap().model, "gemini-helium-high");
    }

    #[test]
    fn with_no_launch_the_cli_decides_unless_its_default_is_retired_or_unnamed() {
        let none = LaunchHistory::default();
        let mut old = listed("gpt-5.6-luna", "deprecated");
        old["last_used_at"] = json!("2026-12-04T00:00:00Z");
        let unlisted = json!({"model": "gpt-5.5", "source": "history", "tier": null,
            "last_used_at": "2026-12-05T00:00:00Z"});
        let rows = [unlisted, old, listed("gpt-6.3-astra", "primary")];
        let start = |cli: Value| starting_model(&none, "workbench", "codex", false, &rows, &cli);
        assert_eq!(start(json!({"model": "gpt-6.3-astra", "label": "x"})), None);
        assert_eq!(
            start(json!({"model": "gpt-5.6-luna", "label": "x"}))
                .unwrap()
                .model,
            "gpt-6.3-astra"
        );
        assert_eq!(start(Value::Null).unwrap().model, "gpt-6.3-astra");
    }
}
