"""Which catalog process serves which RPC method.

Kept import-light: the client imports it on every process that talks to
catalogd, and the reader daemon (catalogd/reader.py) imports the whole server.
"""

from __future__ import annotations

# Exactly the methods whose catalogd handler runs on the projector read lane
# (`_run_projector_read_store`): background work by construction, each a pure
# read. A method joins this set only if that is still true of its handler
# (tests_lite/test_catalogd_reader.py checks both directions).
#
# Deliberately absent: storage.session.title.dependency.health.v2 runs on the
# projector lane too, but its 10 s result cache is invalidated by catalogd's
# own title writes, which a separate process cannot see. Its only caller is
# the synchronous health gateway, which talks to catalogd directly anyway.
READER_METHODS = frozenset(
    {
        # Background projector & maintenance reads (bounded 2-worker lane in Rust reader)
        "session.input.queued.list.v2",
        "storage.session.rebuild_inputs.v2",
        "storage.session.rebuild_inputs.page.v2",
        "render.shadow.candidates.v2",
        "render.shadow.summary.v2",
        "storage.session.projector.read.v2",
        "storage.session.title.candidates.v2",
        "storage.telemetry.summary.v2",
        "storage.session.projector.raw_manifest.v2",
        "storage.session.render_objects.list.v2",
        "storage.session.render_objects.ids.v2",
        "storage.session.render_objects.read.v2",
        "storage.session.purge_manifest.v2",
        "storage.session.owned.list.v2",
        "storage.render.unserved.health.v2",
        "storage.churn.health.v2",
        # Control-lane & storage batch/media pure reads (16-worker lane in Rust reader)
        "auth.owner.get.v2",
        "auth.user.get_cp.v2",
        "deployment.read_consistency.v2",
        "storage.source_epoch.manifest.v2",
        "storage.source_resume.read.v2",
        "storage.source_epoch.precheck.v2",
        "storage.raw_object.exists.batch.v2",
        "storage.render.objects.known.batch.v2",
        "storage.media.exists.batch.v2",
        "storage.media.read.v2",
        "storage.session.raw_manifest.v2",
        # Machine, device-list, projector-lag/coverage, canary & session-lookup reads
        "auth.device.list.v2",
        "machine.enrollment.list.v2",
        "machine.presence.policy.v2",
        "machine.sleeps.read.v2",
        "projector.coverage.read.v2",
        "projector.state.list_lag.v2",
        "session.active.list.v2",
        "session.alias.resolve.v2",
        "storage.session.canary.lookup.v2",
        "storage.session.raw_neighborhood.v2",
        # Hot transcript-page & provider-metadata reads
        "storage.session.render_manifest.v2",
        "storage.session.turn_index.v2",
        "session.prefix.resolve.v2",
        "session.provider_facts.list.v2",
        "session.provider_recency.list.v2",
        "session.provider_versions.summary.v2",
        # Auth validate, presence visibility, machine & storage health reads
        "auth.device.validate.v2",
        "machine.health.list.v2",
        "notification.presence.visible.read.v2",
        "storage.health.v2",
        # Hot storage session read/timeline, funnel facts & machine models
        "storage.session.read.v2",
        "storage.session.timeline.list.v2",
        "tenant.funnel.facts.read.v2",
        "machine.models.list.v2",
        # Hot session input receipt, control grant, workspace & continuation lookup reads
        "session.input.receipt.read.v2",
        "session.input.recent.list.v2",
        "control.grant.read.v2",
        "machine.workspace.list.v2",
        "session.continuation.lookup.v2",
        "session.console.turn.starting_for_device.v2",
        # Hot session detail & shadow-state reads
        "session.read.v2",
        "session.read.batch.v2",
        "session.shadow_state.read.v2",
        "session.shadow_state.read.batch.v2",
        "session.shadow_state.health.v2",
        # Hot subagent, current console turn & input activity reads
        "session.subagents.list.v2",
        "session.console.turn.current.v2",
        "session.input.activity.read.v2",
        # Title search & machine activity summary reads
        "session.titles.search.v2",
        "machine.activity.summary.v2",
    }
)
