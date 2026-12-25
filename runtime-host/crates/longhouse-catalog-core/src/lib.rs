#![forbid(unsafe_code)]

//! Pure functional domain core for Longhouse's `catalogd` daemon.
//!
//! Zero SQLite, zero Tokio, zero filesystem or network I/O. Every rule here is
//! deterministic and unit-tested without touching a socket or database.

pub mod control;
pub mod envelope;
pub mod heads;
pub mod health;
pub mod inputs;
pub mod interactions;
pub mod launch;
pub mod models;
pub mod paging;
pub mod provider_facts;
pub mod provider_failure;
pub mod render_projection;
pub mod runtime_events;
pub mod schema_fence;
pub mod session_views;
pub mod state_reducer;
pub mod time;
pub mod timeline;
pub mod title;
pub mod transcript;
pub mod turn_index;
pub mod validation;
pub mod visibility;
pub mod writer_policy;

/// Must stay pinned equal to `zerg.catalogd.schema.CATALOG_SCHEMA_VERSION`.
pub const CATALOG_SCHEMA_VERSION: i64 = 5;

/// Must stay pinned equal to `zerg.catalogd.schema.CATALOG_SCHEMA_GENERATION`.
pub const CATALOG_SCHEMA_GENERATION: &str =
    "8bf909dd0d7a41593e434b76d625fe0574778a23b658dc21de07a7ad2f130c9f";

/// Mirrors `zerg.catalogd.store_mixins._common.ACTIVE_PROJECTORS`.
pub const ACTIVE_PROJECTORS: &[&str] = &[
    "render-v2",
    "semantic-v2",
    "search-v2",
    "embeddings-5090578d9565-256d-p3",
];

/// Providers whose pre-witness history could be given a derived witness.
/// Nothing in the Rust host derives one today (the port dropped the Python
/// derivation), so history shipped before witnesses stays on its laptop render.
pub const DERIVED_WITNESS_PROVIDERS: &[&str] = &["antigravity", "claude", "codex", "omp", "pi"];

/// Mirrors `zerg.provider_contract.internal_sessions.SYNTHETIC_BENCH_PROJECTS`.
pub const SYNTHETIC_BENCH_PROJECTS: &[&str] = &["longhouse-bench"];

/// Mirrors `zerg.provider_contract.session_title.RESUME_SEED_TOKEN`.
pub const RESUME_SEED_TOKEN: &str = "_RESUME_SEED_";

/// Read-only methods routed to catalog readers.
pub const READER_METHODS: &[&str] = &[
    "auth.device.list.v2",
    "auth.device.validate.v2",
    "auth.owner.get.v2",
    "control.grant.read.v2",
    "deployment.read_consistency.v2",
    "launch.recent.list.v2",
    "machine.activity.summary.v2",
    "machine.enrollment.list.v2",
    "machine.health.list.v2",
    "machine.models.list.v2",
    "machine.sleeps.read.v2",
    "machine.workspace.list.v2",
    "notification.apns.device.list.v2",
    "notification.presence.visible.read.v2",
    "projector.coverage.read.v2",
    "projector.state.list_lag.v2",
    "render.shadow.candidates.v2",
    "render.shadow.summary.v2",
    "session.active.list.v2",
    "session.alias.resolve.v2",
    "session.console.turn.current.v2",
    "session.console.turn.starting_for_device.v2",
    "session.continuation.lookup.v2",
    "session.input.activity.read.v2",
    "session.input.origins.list.v2",
    "session.input.queued.list.v2",
    "session.input.receipt.read.v2",
    "session.input.recent.list.v2",
    "session.prefix.resolve.v2",
    "session.provider_facts.list.v2",
    "session.provider_recency.list.v2",
    "session.provider_versions.summary.v2",
    "session.read.batch.v2",
    "session.read.v2",
    "session.shadow_state.health.v2",
    "session.shadow_state.read.batch.v2",
    "session.shadow_state.read.v2",
    "session.subagents.list.v2",
    "session.titles.search.v2",
    "storage.churn.health.v2",
    "storage.health.v2",
    "storage.media.exists.batch.v2",
    "storage.media.read.v2",
    "storage.raw_object.exists.batch.v2",
    "storage.render.objects.known.batch.v2",
    "storage.render.unserved.health.v2",
    "storage.session.canary.lookup.v2",
    "storage.session.owned.list.v2",
    "storage.session.projector.raw_manifest.v2",
    "storage.session.projector.read.v2",
    "storage.session.purge_manifest.v2",
    "storage.session.raw_manifest.v2",
    "storage.session.raw_neighborhood.v2",
    "storage.session.read.v2",
    "storage.session.rebuild_inputs.page.v2",
    "storage.session.rebuild_inputs.v2",
    "storage.session.render_manifest.v2",
    "storage.session.render_objects.ids.v2",
    "storage.session.render_objects.list.v2",
    "storage.session.render_objects.read.v2",
    "storage.session.timeline.list.v2",
    "storage.session.title.candidates.v2",
    "storage.session.turn_index.v2",
    "storage.source_epoch.manifest.v2",
    "storage.source_epoch.precheck.v2",
    "storage.source_resume.read.v2",
    "storage.telemetry.summary.v2",
    "tenant.funnel.facts.read.v2",
];

/// Background projector/maintenance methods that share the bounded 2-worker
/// projector permit pool so they never starve interactive/control reads.
pub const PROJECTOR_READER_METHODS: &[&str] = &[
    "render.shadow.candidates.v2",
    "render.shadow.summary.v2",
    "session.input.queued.list.v2",
    "storage.churn.health.v2",
    "storage.render.unserved.health.v2",
    "storage.session.owned.list.v2",
    "storage.session.projector.raw_manifest.v2",
    "storage.session.projector.read.v2",
    "storage.session.purge_manifest.v2",
    "storage.session.rebuild_inputs.page.v2",
    "storage.session.rebuild_inputs.v2",
    "storage.session.render_objects.ids.v2",
    "storage.session.render_objects.list.v2",
    "storage.session.render_objects.read.v2",
    "storage.session.title.candidates.v2",
    "storage.telemetry.summary.v2",
];

/// Returns true if `method` is served by the read-only `catalogd --reader` lane.
pub fn is_reader_method(method: &str) -> bool {
    READER_METHODS.binary_search(&method).is_ok()
}

/// Returns true if `method` is a background projector read (bounded to 2 permits).
pub fn is_projector_reader_method(method: &str) -> bool {
    PROJECTOR_READER_METHODS.binary_search(&method).is_ok()
}

/// Returns true if `projector` is currently active (not a retired generation).
pub fn is_active_projector(projector: &str) -> bool {
    ACTIVE_PROJECTORS.contains(&projector)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_methods_are_sorted_and_complete() {
        assert_eq!(READER_METHODS.len(), 68);
        for window in READER_METHODS.windows(2) {
            assert!(
                window[0] < window[1],
                "READER_METHODS must stay sorted: {} >= {}",
                window[0],
                window[1]
            );
        }
        assert_eq!(PROJECTOR_READER_METHODS.len(), 16);
        for window in PROJECTOR_READER_METHODS.windows(2) {
            assert!(
                window[0] < window[1],
                "PROJECTOR_READER_METHODS must stay sorted: {} >= {}",
                window[0],
                window[1]
            );
        }
        for &m in PROJECTOR_READER_METHODS {
            assert!(is_reader_method(m));
            assert!(is_projector_reader_method(m));
        }
        assert!(is_reader_method("auth.owner.get.v2"));
        assert!(!is_projector_reader_method("auth.owner.get.v2"));
        assert!(!is_reader_method("ping.v2"));
        assert!(!is_reader_method("storage.session.delete.v2"));
    }
}
