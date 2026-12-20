//! Speed SLOs: `config/speed-slos.toml`, embedded at build time. Each SLO is a
//! percentile of one latency series over a window, judged against a target.
//! Samples are sorted into the SLOs that take them as they are recorded and
//! kept as per-minute histograms. `/api/speed` reports every SLO over the window
//! it is asked for, and the selfcheck over the last hour; Sauron's speed watch
//! pages on the selfcheck rows.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::LazyLock;

use longhouse_catalog_core::writer_policy::LATENCY_BUCKETS_SECONDS;
use serde::Deserialize;
use serde_json::{json, Value};

const REGISTRY: &str = include_str!("../../../../config/speed-slos.toml");

/// The series an SLO can name, and the labels each one's samples carry.
pub const HTTP_REQUEST_SECONDS: &str = "http_request_seconds"; // route (template)
pub const STREAM_PUSH_SECONDS: &str = "stream_push_seconds"; // stream
pub const TIMELINE_PAINT_SECONDS: &str = "timeline_paint_seconds"; // hop, view, surface
pub const CATALOG_WRITER_QUEUE_WAIT_SECONDS: &str = "catalog_writer_queue_wait_seconds";
const METRICS: [&str; 4] = [
    HTTP_REQUEST_SECONDS,
    STREAM_PUSH_SECONDS,
    TIMELINE_PAINT_SECONDS,
    CATALOG_WRITER_QUEUE_WAIT_SECONDS,
];

/// The route label of an `/api/` request no route matched.
pub const UNMATCHED_ROUTE: &str = "unmatched";
/// The longest window `/api/speed` serves.
pub(crate) const RETENTION_S: i64 = 7 * 86_400;
const SELFCHECK_WINDOW_S: i64 = 3_600;
/// A selfcheck failure needs at least this many samples behind it.
const SELFCHECK_MIN_SAMPLES: u64 = 20;

static CONFIG: LazyLock<SpeedConfig> =
    LazyLock::new(|| parse(REGISTRY).expect("embedded config/speed-slos.toml is valid"));

#[derive(Debug, Clone, Deserialize)]
struct RouteGroup {
    id: String,
    prefixes: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

impl RouteGroup {
    fn matches(&self, route: &str) -> bool {
        !self.exclude.iter().any(|r| r == route)
            && self.prefixes.iter().any(|p| route.starts_with(p.as_str()))
    }
}

#[derive(Debug, Deserialize)]
struct Slo {
    id: String,
    title: String,
    metric: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(rename = "route_group")]
    route_group_id: Option<String>,
    percentile: u8,
    target_ms: f64,
    #[serde(default = "default_min_samples")]
    min_samples: u64,
    #[serde(default)]
    diagnostic: bool,
    #[serde(default)]
    description: String,
    #[serde(skip)]
    route_group: Option<RouteGroup>,
}

fn default_min_samples() -> u64 {
    20
}

impl Slo {
    /// Whether a sample of `metric` with these labels counts toward this SLO:
    /// every label the SLO lists must match, and a route group must take the route.
    fn takes(&self, metric: &str, labels: &[(&str, &str)]) -> bool {
        let has = |key: &str, value: &str| labels.iter().any(|(k, v)| *k == key && *v == value);
        self.metric == metric
            && self.labels.iter().all(|(k, v)| has(k, v))
            && self.route_group.as_ref().is_none_or(|group| {
                labels
                    .iter()
                    .any(|(k, route)| *k == "route" && group.matches(route))
            })
    }
}

#[derive(Debug, Deserialize)]
struct SpeedConfig {
    #[serde(default, rename = "route_group")]
    route_groups: Vec<RouteGroup>,
    #[serde(default, rename = "slo")]
    slos: Vec<Slo>,
}

fn parse(text: &str) -> Result<SpeedConfig, String> {
    let mut config: SpeedConfig = toml::from_str(text).map_err(|e| e.to_string())?;
    let mut group_ids = HashSet::new();
    for group in &config.route_groups {
        if group.id == "other" || !group_ids.insert(&group.id) || group.prefixes.is_empty() {
            return Err(format!(
                "route group {:?} is reserved, duplicated or has no prefix",
                group.id
            ));
        }
    }
    let mut slo_ids = HashSet::new();
    for slo in &mut config.slos {
        if !slo_ids.insert(slo.id.clone()) {
            return Err(format!("duplicate speed SLO id {:?}", slo.id));
        }
        if !METRICS.contains(&slo.metric.as_str()) {
            return Err(format!(
                "speed SLO {:?}: the runtime records no {:?}",
                slo.id, slo.metric
            ));
        }
        if ![50, 95, 99].contains(&slo.percentile) || slo.target_ms <= 0.0 || slo.min_samples < 1 {
            return Err(format!(
                "speed SLO {:?}: percentile must be 50, 95 or 99, target_ms and min_samples positive",
                slo.id
            ));
        }
        if let Some(id) = &slo.route_group_id {
            slo.route_group = config.route_groups.iter().find(|g| &g.id == id).cloned();
            if slo.route_group.is_none() || slo.metric != HTTP_REQUEST_SECONDS {
                return Err(format!(
                    "speed SLO {:?}: route_group must name a [[route_group]] and needs {HTTP_REQUEST_SECONDS}",
                    slo.id
                ));
            }
        }
    }
    Ok(config)
}

// Most route-minutes hit very few bounds. Store only occupied bins for the
// seven-day history, then merge them into the same histogram used by SLOs.
#[derive(Clone, Debug, Default)]
pub(crate) struct SparseHistogram(Vec<(u8, u32)>);

fn latency_bucket(ms: f64) -> usize {
    let seconds = ms.max(0.0) / 1000.0;
    LATENCY_BUCKETS_SECONDS.partition_point(|&bound| bound < seconds)
}

impl SparseHistogram {
    pub(crate) fn observe_ms(&mut self, ms: f64) {
        const { assert!(LATENCY_BUCKETS_SECONDS.len() <= u8::MAX as usize) }
        let index = latency_bucket(ms) as u8;
        if let Some((_, count)) = self.0.iter_mut().find(|(i, _)| *i == index) {
            *count = count.saturating_add(1);
        } else {
            self.0.push((index, 1));
        }
    }

    pub(crate) fn merge_into(&self, target: &mut Histogram) {
        let counts = target.sized();
        for &(i, count) in &self.0 {
            counts[i as usize] += u64::from(count);
        }
    }
}

/// Latency counts on the catalog writer's log-spaced bounds, plus one overflow
/// bucket, so raw samples and catalogd's histograms merge the same way.
#[derive(Debug, Clone, Default)]
pub(crate) struct Histogram {
    counts: Vec<u64>,
}

impl Histogram {
    fn observe_ms(&mut self, ms: f64) {
        let bucket = latency_bucket(ms);
        self.sized()[bucket] += 1;
    }

    /// Add per-bucket counts laid out on the same bounds.
    fn add_counts(&mut self, counts: &[u64]) {
        for (slot, n) in self.sized().iter_mut().zip(counts) {
            *slot += n;
        }
    }

    fn sized(&mut self) -> &mut Vec<u64> {
        self.counts.resize(LATENCY_BUCKETS_SECONDS.len() + 1, 0);
        &mut self.counts
    }

    pub(crate) fn n(&self) -> u64 {
        self.counts.iter().sum()
    }

    /// Interpolated quantile, geometric within a bucket since the bounds are log-spaced.
    fn quantile_ms(&self, q: f64) -> Option<f64> {
        let n = self.n();
        if n == 0 {
            return None;
        }
        let rank = q * n as f64;
        let (mut cumulative, mut lower) = (0u64, 0.0f64);
        for (i, &count) in self.counts.iter().enumerate() {
            let Some(&upper) = LATENCY_BUCKETS_SECONDS.get(i) else {
                break; // above the top bound: report the bound
            };
            if count > 0 && (cumulative + count) as f64 >= rank {
                let fraction = (rank - cumulative as f64) / count as f64;
                let seconds = if lower <= 0.0 {
                    upper * fraction
                } else {
                    lower * (upper / lower).powf(fraction)
                };
                return Some((seconds * 10_000.0).round() / 10.0);
            }
            cumulative += count;
            lower = upper;
        }
        Some((lower * 10_000.0).round() / 10.0)
    }

    /// The quantile once at least one sample lies at or above it on average
    /// (n >= 1 / (1 - q): 2 for p50, 20 for p95, 100 for p99).
    pub(crate) fn reported_ms(&self, q: f64) -> Option<f64> {
        let needed = (1.0 / (1.0 - q)).round() as u64;
        (self.n() >= needed).then(|| self.quantile_ms(q)).flatten()
    }
}

/// One SLO over the samples in `hist` (`SpeedSloResult` in the OpenAPI schema).
fn slo_row(slo: &Slo, hist: &Histogram) -> Value {
    let n = hist.n();
    let value = hist.reported_ms(f64::from(slo.percentile) / 100.0);
    let status = match value {
        Some(v) if n >= slo.min_samples && v <= slo.target_ms => "pass",
        Some(_) if n >= slo.min_samples => "fail",
        _ => "no_data",
    };
    json!({
        "id": slo.id,
        "title": slo.title,
        "description": slo.description,
        "metric": slo.metric,
        "labels": slo.labels,
        "route_group": slo.route_group_id,
        "percentile": slo.percentile,
        "target_ms": slo.target_ms,
        "min_samples": slo.min_samples,
        "diagnostic": slo.diagnostic,
        "n": n,
        "p50_ms": hist.reported_ms(0.50),
        "p95_ms": hist.reported_ms(0.95),
        "p99_ms": hist.reported_ms(0.99),
        "value_ms": value,
        "status": status,
    })
}

#[derive(Debug)]
struct LedgerMinute {
    minute: i64,
    /// One per SLO, in registry order.
    hists: Vec<Histogram>,
    unmatched_write_2xx: u64,
}

/// Every SLO's samples as per-minute histograms, kept for the longest window.
#[derive(Debug)]
pub struct SloLedger {
    config: &'static SpeedConfig,
    minutes: VecDeque<LedgerMinute>,
}

impl Default for SloLedger {
    fn default() -> Self {
        Self::new(&CONFIG)
    }
}

impl SloLedger {
    fn new(config: &'static SpeedConfig) -> Self {
        Self {
            config,
            minutes: VecDeque::new(),
        }
    }

    fn minute(&mut self, now_unix: i64) -> &mut LedgerMinute {
        let minute = now_unix - now_unix.rem_euclid(60);
        if self.minutes.back().is_none_or(|m| m.minute != minute) {
            while self
                .minutes
                .front()
                .is_some_and(|m| m.minute <= minute - RETENTION_S)
            {
                self.minutes.pop_front();
            }
            self.minutes.push_back(LedgerMinute {
                minute,
                hists: vec![Histogram::default(); self.config.slos.len()],
                unmatched_write_2xx: 0,
            });
        }
        self.minutes.back_mut().expect("just pushed")
    }

    fn add(
        &mut self,
        now_unix: i64,
        metric: &str,
        labels: &[(&str, &str)],
        f: impl Fn(&mut Histogram),
    ) {
        let config = self.config;
        let mut slos = config
            .slos
            .iter()
            .enumerate()
            .filter(|(_, slo)| slo.takes(metric, labels))
            .peekable();
        if slos.peek().is_some() {
            let minute = self.minute(now_unix);
            for (i, _) in slos {
                f(&mut minute.hists[i]);
            }
        }
    }

    pub fn observe(&mut self, now_unix: i64, metric: &str, labels: &[(&str, &str)], ms: f64) {
        self.add(now_unix, metric, labels, |h| h.observe_ms(ms));
    }

    /// Add counts already bucketed on `LATENCY_BUCKETS_SECONDS` (catalogd's histograms).
    pub fn add_counts(
        &mut self,
        now_unix: i64,
        metric: &str,
        labels: &[(&str, &str)],
        counts: &[u64],
    ) {
        if counts.iter().any(|&n| n > 0) {
            self.add(now_unix, metric, labels, |h| h.add_counts(counts));
        }
    }

    /// One `/api/` request under its route template. A successful write that
    /// matched no route means the route labels are gone, which the selfcheck flags.
    pub fn observe_request(
        &mut self,
        now_unix: i64,
        method: &str,
        route: &str,
        status: u16,
        ms: f64,
    ) {
        self.observe(now_unix, HTTP_REQUEST_SECONDS, &[("route", route)], ms);
        if route == UNMATCHED_ROUTE
            && (200..300).contains(&status)
            && matches!(method, "POST" | "PUT" | "PATCH")
        {
            self.minute(now_unix).unmatched_write_2xx += 1;
        }
    }

    /// Every SLO over the last `window_s` seconds, in registry order, and the
    /// successful writes no route matched in that span.
    pub fn rows(&self, now_unix: i64, window_s: i64) -> (Vec<Value>, u64) {
        let mut hists = vec![Histogram::default(); self.config.slos.len()];
        let mut unmatched_write_2xx = 0;
        for m in self
            .minutes
            .iter()
            .filter(|m| m.minute > now_unix - window_s)
        {
            for (sum, h) in hists.iter_mut().zip(&m.hists) {
                sum.add_counts(&h.counts);
            }
            unmatched_write_2xx += m.unmatched_write_2xx;
        }
        let rows = self
            .config
            .slos
            .iter()
            .zip(&hists)
            .map(|(slo, h)| slo_row(slo, h))
            .collect();
        (rows, unmatched_write_2xx)
    }

    /// The selfcheck's `speed` block over the last hour: a non-diagnostic SLO
    /// over target with enough samples fails it, and so do successful writes
    /// that matched no route.
    pub fn selfcheck(&self, now_unix: i64) -> Value {
        let (rows, unmatched_write_2xx) = self.rows(now_unix, SELFCHECK_WINDOW_S);
        let judged: Vec<&Value> = self
            .config
            .slos
            .iter()
            .zip(&rows)
            .filter(|(slo, _)| !slo.diagnostic)
            .map(|(_, row)| row)
            .collect();
        let brief = |row: &Value| json!({"id": row["id"], "status": row["status"], "value_ms": row["value_ms"], "target_ms": row["target_ms"], "n": row["n"]});
        let mut failures: Vec<Value> = judged
            .iter()
            .filter(|row| {
                row["status"] == "fail" && row["n"].as_u64() >= Some(SELFCHECK_MIN_SAMPLES)
            })
            .map(|row| brief(row))
            .collect();
        if unmatched_write_2xx >= SELFCHECK_MIN_SAMPLES {
            failures.push(json!({"id": "http_route_labeling", "n": unmatched_write_2xx}));
        }
        json!({
            "ok": failures.is_empty(),
            "available": true,
            "window": "1h",
            "unmatched_write_2xx": unmatched_write_2xx,
            "failures": failures,
            "slos": judged.iter().map(|row| brief(row)).collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLOS: &str = r#"
[[route_group]]
id = "interactive"
title = "Interactive"
prefixes = ["/api/timeline/", "/api/sessions/"]
exclude = ["/api/timeline/sessions/{session_id}/export"]

[[slo]]
id = "hot_api"
title = "Hot API"
metric = "http_request_seconds"
route_group = "interactive"
percentile = 95
target_ms = 250
min_samples = 20

[[slo]]
id = "workspace_push"
title = "Workspace push"
metric = "stream_push_seconds"
labels = { stream = "workspace" }
percentile = 50
target_ms = 100
min_samples = 5

[[slo]]
id = "advisory"
title = "Advisory"
metric = "stream_push_seconds"
labels = { stream = "timeline" }
percentile = 50
target_ms = 1
min_samples = 1
diagnostic = true
"#;

    const NOW: i64 = 1_800_000_000;

    fn ledger() -> SloLedger {
        SloLedger::new(Box::leak(Box::new(parse(SLOS).unwrap())))
    }

    fn row<'a>(rows: &'a [Value], id: &str) -> &'a Value {
        rows.iter().find(|r| r["id"] == id).unwrap()
    }

    fn push(ledger: &mut SloLedger, stream: &str, ms: f64, times: usize) {
        for _ in 0..times {
            ledger.observe(NOW, STREAM_PUSH_SECONDS, &[("stream", stream)], ms);
        }
    }

    fn request(ledger: &mut SloLedger, route: &str, ms: f64, times: usize) {
        for _ in 0..times {
            ledger.observe_request(NOW, "GET", route, 200, ms);
        }
    }

    #[test]
    fn the_embedded_registry_parses_and_names_only_recorded_series() {
        assert!(!CONFIG.slos.is_empty());
        assert!(CONFIG
            .slos
            .iter()
            .all(|slo| METRICS.contains(&slo.metric.as_str())));
    }

    #[test]
    fn a_registry_naming_a_series_the_runtime_does_not_record_is_refused() {
        let text = SLOS.replace(
            "metric = \"stream_push_seconds\"\nlabels = { stream = \"workspace\" }",
            "metric = \"event_age_at_ingest_seconds\"",
        );
        assert!(parse(&text).unwrap_err().contains("records no"));
    }

    #[test]
    fn status_is_pass_under_target_fail_over_it_and_no_data_under_min_samples() {
        let status = |ms: f64, times: usize| {
            let mut l = ledger();
            push(&mut l, "workspace", ms, times);
            row(&l.rows(NOW, 3_600).0, "workspace_push").clone()
        };
        assert_eq!(status(40.0, 5)["status"], "pass");
        assert_eq!(status(900.0, 5)["status"], "fail");
        let thin = status(900.0, 4);
        assert_eq!(thin["status"], "no_data");
        assert_eq!(thin["n"], 4);

        // p95 needs 20 samples before it is a value at all.
        let hot = |times: usize| {
            let mut l = ledger();
            request(&mut l, "/api/timeline/sessions", 900.0, times);
            row(&l.rows(NOW, 3_600).0, "hot_api").clone()
        };
        assert_eq!(hot(19)["value_ms"], Value::Null);
        let slow = hot(20);
        assert_eq!(slow["status"], "fail");
        let value = slow["value_ms"].as_f64().unwrap();
        assert!((700.0..=920.0).contains(&value), "{value}");
    }

    #[test]
    fn a_route_group_takes_its_prefixes_minus_exclusions_and_labels_must_match() {
        let mut l = ledger();
        request(&mut l, "/api/timeline/sessions", 10.0, 1);
        request(&mut l, "/api/sessions/{session_id}/inputs", 10.0, 1);
        request(
            &mut l,
            "/api/timeline/sessions/{session_id}/export",
            10.0,
            1,
        );
        request(&mut l, "/api/agents/runtime/events/batch", 10.0, 1);
        request(&mut l, UNMATCHED_ROUTE, 10.0, 1);
        push(&mut l, "workspace", 10.0, 3);
        push(&mut l, "timeline", 10.0, 1);
        let rows = l.rows(NOW, 3_600).0;
        assert_eq!(row(&rows, "hot_api")["n"], 2);
        assert_eq!(row(&rows, "workspace_push")["n"], 3);
        assert_eq!(row(&rows, "advisory")["n"], 1);
    }

    #[test]
    fn a_window_holds_only_its_own_minutes() {
        let mut l = ledger();
        l.observe(
            NOW - 7_200,
            STREAM_PUSH_SECONDS,
            &[("stream", "workspace")],
            10.0,
        );
        l.observe(
            NOW - 60,
            STREAM_PUSH_SECONDS,
            &[("stream", "workspace")],
            10.0,
        );
        let n = |window_s| row(&l.rows(NOW, window_s).0, "workspace_push")["n"].clone();
        assert_eq!(n(3_600), 1);
        assert_eq!(n(86_400), 2);
    }

    #[test]
    fn the_selfcheck_fails_on_a_judged_slo_and_never_on_a_diagnostic_one() {
        let mut slow = ledger();
        request(&mut slow, "/api/timeline/sessions", 900.0, 20);
        push(&mut slow, "workspace", 900.0, 20);
        push(&mut slow, "timeline", 900.0, 20);
        assert_eq!(row(&slow.rows(NOW, 3_600).0, "advisory")["status"], "fail");
        let verdict = slow.selfcheck(NOW);
        assert_eq!(verdict["ok"], false);
        assert_eq!(verdict["available"], true);
        let ids = |key: &str| -> Vec<String> {
            verdict[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["id"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(ids("failures"), ["hot_api", "workspace_push"]);
        assert_eq!(ids("slos"), ["hot_api", "workspace_push"]);

        let mut fast = ledger();
        request(&mut fast, "/api/timeline/sessions", 0.5, 20);
        push(&mut fast, "workspace", 0.5, 20);
        assert_eq!(fast.selfcheck(NOW)["ok"], true);
        for _ in 0..20 {
            fast.observe_request(NOW, "POST", UNMATCHED_ROUTE, 200, 1.0);
        }
        let unlabelled = fast.selfcheck(NOW);
        assert_eq!(unlabelled["ok"], false);
        assert_eq!(unlabelled["unmatched_write_2xx"], 20);
        assert_eq!(unlabelled["failures"][0]["id"], "http_route_labeling");
    }

    #[test]
    fn catalog_counts_and_raw_samples_land_in_the_same_buckets() {
        let mut counts = vec![0u64; LATENCY_BUCKETS_SECONDS.len() + 1];
        counts[LATENCY_BUCKETS_SECONDS.partition_point(|&b| b < 0.1)] = 20;
        let mut from_counts = Histogram::default();
        from_counts.add_counts(&counts);
        let mut raw = Histogram::default();
        for _ in 0..20 {
            raw.observe_ms(100.0);
        }
        assert_eq!(from_counts.reported_ms(0.95), raw.reported_ms(0.95));
    }
}
