# Runtime data upgrades

Operator steps for upgrades that change stored data on a Runtime Host.

## Render branch counts

Upgrading to generation-wide abandoned-output counts needs an explicit backfill
of existing render history. Prepare a verified cache before the API cutover, and
apply it once the updated catalog writer is running:

```bash
longhouse-server db repair-render-counts --database /data/longhouse-live.db --cache /data/cache/render-counts.jsonl
longhouse-server db repair-render-counts --database /data/longhouse-live.db --cache /data/cache/render-counts.jsonl --apply
```

- Use your installation's catalog database and immutable-object root
  (`--object-root` overrides the Runtime Host setting).
- Preparation reads sealed render files, not raw provider archives. Applying
  uses the catalog writer and needs zero missing current facts. Neither phase
  rewrites source history.
- Keep the cache across container replacement.
- `--limit` samples preparation only and cannot be combined with `--apply`.

Catalog schema fingerprints reject mixed reader and writer versions. When the
writer cannot be upgraded independently, use a maintenance window: start the new
catalog, apply the prepared facts, then start the new API. Run `--apply` again
after the API upgrade to cover objects the old writer created in between.

## Historical indexing convergence

Upload receipts do not show that history is indexed. On the Runtime Host, give
the checker a JSON array of session UUIDs (or objects with `session_id`):

```bash
python -m zerg.cli.historical_convergence \
  --catalog-db /data/longhouse-live.db --search-db /data/search.db \
  --cohort /data/cache/cohort.json --output /data/cache/convergence.json \
  --wait --timeout 600
```

It opens both databases read-only, captures fixed target revisions, and checks
published search fences and active embedding completion. `--wait` fails on
incomplete convergence or timeout. Without it, a zero-exit `pending` result is a
diagnostic snapshot, not a pass. The output keeps counts and failure categories,
never transcript text. From a checkout: `make historical-convergence-check ARGS="..."`.

## Catalog repairs

Run these in the Runtime Host's environment so `catalogd_paths()` uses its
active live-store configuration. They talk to the single catalog writer, not to
SQLite. Both take `dry_run`; preview with `True`, apply with `False`. Repeated
application is idempotent, and neither edits archive transcripts.

```python
import json
from datetime import UTC, datetime
from zerg.catalogd.client import call_catalogd_sync
from zerg.services.catalogd_supervisor import catalogd_paths

report = call_catalogd_sync(
    catalogd_paths()[1],
    "interaction.expire_due.v2",
    params={"now": datetime.now(UTC).isoformat(), "dry_run": True},
    timeout_seconds=60,
)
print(json.dumps(report, indent=2))
```

- `interaction.expire_due.v2` repairs historical no-expiry waits, stale runtime
  pointers, and run and connection rows contradicted by recorded execution
  exits. Add `session_id` to scope it to one session. Run-less legacy exits are
  matched only to an unambiguous owning thread or run that started before the
  exit.
- `storage.cursor.activity.repair.v2` fixes older Cursor imports that used
  ingestion time as session activity. Verify the source clock first with
  `longhouse-engine parse <agent-transcripts/...jsonl>` (it prints
  `last_activity`; a missing source clock is not evidence). Parameters:
  `session_id`, `expected_started_at`, `expected_last_activity_at` (current
  stored values), `source_started_at`, `source_last_activity_at` (verified
  provider values), `now`, `dry_run`, all ISO-8601. Both expected clocks are
  compared before writing, so an older audit cannot overwrite a concurrent
  update.
