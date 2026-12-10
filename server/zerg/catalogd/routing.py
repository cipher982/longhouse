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
    }
)
