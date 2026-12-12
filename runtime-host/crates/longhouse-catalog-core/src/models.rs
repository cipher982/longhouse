//! Pure model-history ranking logic (zero SQLite, zero I/O).

use crate::time::format_python_utc_iso;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::HashMap;

/// Mirrors `zerg.catalogd.store_mixins.machines._ranked_model_history`:
/// Newest use per model id (case-insensitive), target `device_id`'s models first.
pub fn rank_model_history(
    used: &[(String, DateTime<Utc>, String)],
    device_id: &str,
    limit: usize,
) -> Vec<Value> {
    let mut newest: HashMap<String, (String, DateTime<Utc>, String)> = HashMap::new();
    let mut local_newest: HashMap<String, DateTime<Utc>> = HashMap::new();

    for (model, last_at, used_on) in used {
        let trimmed = model.trim();
        if trimmed.is_empty() || trimmed.starts_with('<') {
            continue;
        }
        let key = trimmed.to_lowercase();
        match newest.get(&key) {
            None => {
                newest.insert(key.clone(), (trimmed.to_string(), *last_at, used_on.clone()));
            }
            Some((_, prev_at, _)) if *last_at > *prev_at => {
                newest.insert(key.clone(), (trimmed.to_string(), *last_at, used_on.clone()));
            }
            _ => {}
        }
        if used_on == device_id {
            match local_newest.get(&key) {
                None => {
                    local_newest.insert(key, *last_at);
                }
                Some(prev_at) if *last_at > *prev_at => {
                    local_newest.insert(key, *last_at);
                }
                _ => {}
            }
        }
    }

    let mut ranked: Vec<(String, (String, DateTime<Utc>, String))> = newest.into_iter().collect();
    ranked.sort_by(|(k_a, (_, dt_a, _)), (k_b, (_, dt_b, _))| {
        let local_a = local_newest.contains_key(k_a);
        let local_b = local_newest.contains_key(k_b);
        let eff_a = local_newest.get(k_a).copied().unwrap_or(*dt_a);
        let eff_b = local_newest.get(k_b).copied().unwrap_or(*dt_b);
        (!local_a)
            .cmp(&(!local_b))
            .then_with(|| eff_b.cmp(&eff_a))
            .then_with(|| k_a.cmp(k_b))
    });

    ranked
        .into_iter()
        .take(limit)
        .map(|(key, (model, last_at, used_on))| {
            let eff_at = local_newest.get(&key).copied().unwrap_or(last_at);
            let eff_dev = if local_newest.contains_key(&key) {
                device_id
            } else {
                used_on.as_str()
            };
            json!({
                "model": model,
                "last_used_at": format_python_utc_iso(eff_at),
                "device_id": eff_dev,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn ranks_local_models_first_and_filters_synthetic() {
        let t1 = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 6, 1, 11, 0, 0).unwrap();
        let t3 = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let rows = vec![
            ("<synthetic>".into(), t3, "dev-a".into()),
            ("".into(), t3, "dev-a".into()),
            ("gpt-5".into(), t3, "dev-b".into()),
            ("claude-sonnet-4".into(), t1, "dev-a".into()),
            ("CLAUDE-SONNET-4".into(), t2, "dev-b".into()),
        ];
        let ranked = rank_model_history(&rows, "dev-a", 10);
        assert_eq!(ranked.len(), 2);
        // dev-a model comes first even though dev-b's gpt-5 is newer
        assert_eq!(ranked[0]["device_id"], "dev-a");
        assert_eq!(ranked[0]["model"], "CLAUDE-SONNET-4");
        assert_eq!(ranked[0]["last_used_at"], format_python_utc_iso(t1));
        assert_eq!(ranked[1]["device_id"], "dev-b");
        assert_eq!(ranked[1]["model"], "gpt-5");
    }
}
