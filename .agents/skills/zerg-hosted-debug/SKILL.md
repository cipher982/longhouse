---
name: zerg-hosted-debug
description: Debug a live hosted Longhouse tenant (a hosted Runtime Host): a session's served state, hosted 502s, slow startup, large tenant SQLite or WAL, disk pressure, tenant container health, hosted auth, or control-plane-managed tenants. Not for local `make dev` (use zerg-dev).
---

# Zerg Hosted Debug

For managed-session latency and badge questions start with `managed-session-debug`.
Longhouse history is the product: never prune archived session data as a recovery
shortcut unless the maintainer approves the loss. Data tiers and storage rules are under
"Storage rules" below.

## Where things run

Host names, ssh aliases, tenant names, compose directories and credential routes
are private and live in `control-plane/docs/runbooks/hosted-operations.md`
(including the rule that the dogfood tenant carries no test traffic,
how to get the control-plane admin token, and alpha-tester commands). In this
skill `<runtime-host>` is the ssh alias of the host that runs tenant containers
(`longhouse-<tenant>`, data under `/var/app-data/longhouse/<tenant>`, mounted at
`/data`). The control plane runs on a separate host and drives tenant containers
through the runtime host's host agent. Canary and QA tenants run on the runtime
host too. Its `/tmp` is a small RAM disk, so keep scratch elsewhere, and `rg` is
not installed; use `grep` in remote commands. Read what a host runs from
`curl -sL https://<host>/api/health` (`build.commit`) or `make deploy-status`.

Tenant files in `/data`: `longhouse-live.db` (the live catalog, the authoritative
served-state store and by far the largest file), `longhouse.db` (archive database,
`DATABASE_URL`, the target of `db doctor`, `db optimize` and `migrate`), plus their
`-wal`/`-shm` files and the sealed `archive/` objects. Do not assume the generic VPS
`/var/lib/docker/data/...` layout.

## Start here

```bash
bash scripts/ops/hosted-session-debug.sh --subdomain <tenant> --session <id> --limit 20
bash scripts/ops/hosted-session-debug.sh --subdomain <tenant> --session <id> --logs   # add tenant log tail
bash scripts/ops/hosted-session-debug.sh --subdomain <tenant> --session <id> --json
```

It resolves the tenant through the control plane, opens `longhouse-live.db`
read-only over ssh, summarizes the session's `live_sessions`, `live_runtime_state`,
`live_interaction_requests`, `live_timeline_cards` and client-render observations
(a database without live tables falls back to the legacy tables), and summarizes
WriteSerializer pressure and request counts from tenant logs. It needs
`CONTROL_PLANE_ADMIN_TOKEN` or `ADMIN_TOKEN` (Infisical, see the hosted-operations runbook) and
ssh to the runtime host that holds the tenant (`HOSTED_SESSION_DEBUG_SSH_TARGET`, plus
`HOSTED_SESSION_DEBUG_SSH_OPTS` for a host reached with its own key; the runbook says which host
holds which tenant). It refuses when the tenant's container is not running on that host, because a
tenant that moved leaves a stale copy of its data behind. Pass `--subdomain`
or set `LONGHOUSE_DEFAULT_SUBDOMAIN`. Prefer it over
hand-written `ssh` plus guessed DB paths. Auth helpers are in
`scripts/lib/hosted-instance.sh`.

Read in this order: `live_sessions` (execution owner, transport, revisions);
`live_runtime_state` and the timeline card (phase, active tool, terminal state);
`live_interaction_requests` and client-render observations (what is pending, what
the client painted); WriteSerializer summaries (ingest lag vs provider latency);
full logs last. `session_runtime_state` is legacy evidence, not authority.

## Tenant down, 502 or slow to start

Anchor the incident to an exact runtime image SHA, container name and health result,
never "latest".

```bash
curl -fsS https://<tenant>.longhouse.ai/api/readyz
curl -fsS https://<tenant>.longhouse.ai/api/health          # build.commit
ssh <runtime-host> "docker ps -a --filter name=longhouse-<tenant>"
ssh <runtime-host> "df -h /var/app-data && ls -lh /var/app-data/longhouse/<tenant>/*.db*"
ssh <runtime-host> "docker logs --tail 300 longhouse-<tenant> 2>&1 | grep -E 'Startup step|Database initialization step|Application startup|readyz|ERROR'"
```

Startup logs carry `Startup step complete: initialize_database elapsed_ms=...` and
`Database initialization step complete:` lines for `metadata_create_all`,
`residual_agents_migrations` and `agents_fts`. Use those timings as first evidence
before guessing about locks, FTS, migrations or health checks.

## Hosted auth

A hosted tenant owns its sessions: the control plane is only the sign-in door, so a control-plane
outage stops new sign-ins and nothing else. Every credential is an opaque token (`lhs_` browser or
iOS session, `lhp_` read-only probe, `zdt_` machine) whose hash is a row in the tenant's own
catalog. Reading a symptom: 401 means sign in again (the row is gone or idle past 30 days; no
client retries or refreshes), 503 `catalog_unavailable` means the tenant's own catalog is down, 403
`read_only_credential` means a probe session tried to write, 403 `reauth_required` means the
sign-in is older than 10 minutes. To test the user path as the owner would, mint a probe session
through the tenant's internal route (`POST /api/internal/auth/sessions` with `{"kind":"probe"}`
and the tenant's internal token) and send it as a bearer to `/api/auth/status` (must say
`authenticated: true`), the timeline list and one session detail. `/api/livez` and `/api/readyz`
are local checks and never prove this path; a green health check with failing sign-in is the
failure shape to look for.

## Slow tenant that is not CPU-bound

A tenant's memory limit is a cgroup limit that counts page cache. A tenant with a large SQLite
working set under a limit near its anonymous size thrashes the cache: look for `memory.max` events
and `workingset_refault_file` growing in its cgroup `memory.stat` while IO pressure stays low. Size
the limit from the working set. Separately, a catalog on copy-on-write btrfs fragments heavily
(millions of extents for a 12 GB file); reading it in order is a random read per extent
(about 4-5 MB/s), so anything that reads a whole database while the tenant is stopped or busy
(hashing, copying) is slow. Never use the `autodefrag` mount option on that volume.

## DB doctor and optimize

`longhouse-server` is on PATH in the runtime image. (An image from before the
2026-10-07 entry-point fix has a dead shebang, exit 127; use `python -m zerg.cli.main`.)
Run inside the container, or, when it cannot stay up, in a throwaway container with
the data mounted (use the incident's runtime image SHA where possible):

```bash
ssh <runtime-host> "docker exec longhouse-<tenant> longhouse-server db doctor --json"
ssh <runtime-host> "docker run --rm -v /var/app-data/longhouse/<tenant>:/data \
  -e DATABASE_URL=sqlite:////data/longhouse.db <image> longhouse-server db doctor --json"
```

Fields that matter: `db_bytes`, `wal_bytes`, `disk_free_bytes`/`disk_free_ratio`,
`db_page_size`/`db_page_count`, `db_freelist_count`/`db_freelist_bytes` (reclaimable
by an offline compact), `backup_bytes`/`backup_file_count`/`backup_scan_truncated`
(the scan is capped), `schema.sqlite_stat1_estimated_rows`,
`schema.raw_json_pending_indexes`.

`--deep` runs only indexed backlog counts. `--deep --identity-counts` can scan large
archive tables; use it sparingly.

`db optimize --json` (same two invocation forms) runs `PRAGMA optimize` when
`sqlite_stat1` is missing or stale. It may improve planning; it does not shrink the
file and is not compaction.

## Heavy migrations

Startup schema convergence stays lightweight; historical rewrites are explicit
operator commands. Plan first, apply only after reviewing the plan:

```bash
longhouse-server migrate --database-url sqlite:////data/longhouse.db --no-schema-converge --json   # heavy migrations only
longhouse-server migrate --database-url sqlite:////data/longhouse.db --schema-converge --json      # with lightweight convergence
longhouse-server migrate --database-url sqlite:////data/longhouse.db --apply --json
```

Render branch-count upgrade (`db repair-render-counts`): procedure and maintenance
window rules are in `docs/runbooks/runtime-data-upgrades.md`. On a tenant run it in
the container, keep the cache on the data mount, and never infer readiness from
process health (the API must stop returning `branch_projection_pending`).

## Guardrails

- No `DELETE` on historical archive tables as recovery.
- No live `VACUUM` on a large tenant DB without an offline plan, space check, backup
  and rollback path.
- No broad startup backfills. Startup may create tables, add columns, create indexes
  and verify FTS.
- Change nothing on the runtime host from a diagnosis session beyond the commands above; deploys
  and deploys go through the Release workflow (`zerg-ship`).

## Storage rules

A Runtime Host has two filesystems with independent capacity signals: boot (OS, Docker
images, logs, caches) and tenant data (SQLite, archives, media, backup staging). Disposable
boot state may be reclaimed automatically; tenant data may not.

Data tiers:

- Source: user transcripts, the only copy of something unregenerable. Never deleted.
- Facts: small SQLite rows. Backed up and restore-tested.
- Reconstruction base: what makes the rest safely deletable (a build store). Backed up.
- Ephemeral: workspaces, caches, staging. Capped, destroyed at terminal state, never backed up.

Derived work never competes with source work, and backup or replication never blocks
publication or the control path. A machine's backfill is source work that still yields to live
commits (the `history` writer lane).

- Local disk is the only live tier for SQLite, search indexes and content-addressed objects.
  Remote storage holds backups only: no remote raw authority, no cold-read cache, no tiering.
  Do not start tiering until measured projected use of the data filesystem passes 60% or
  restore time becomes the binding constraint.
- Deleting junk is not tiering and needs no threshold: bytes nothing serves and nothing needs
  to rebuild history (retired render objects, files no catalog row names, dead stores) are
  removed when found (`longhouse-server db reclaim-retired-render`). Raw history is never
  junk: retired raw stays until a record-level proof shows every record lives on elsewhere.
- Automated capacity recovery never deletes tenant SQLite, archive chunks, object stores,
  media or named Docker volumes: no `docker system prune --volumes`, no wildcard deletes of
  tenant paths. Image collection is host-local.
- Capacity gates fail closed before a large pull, build, migration or backup stage. A
  collector failure never turns a successful tenant rollout into a rollback.
- Backup success means the expected live databases and blob roots are in a fresh, restorable
  snapshot; exit code zero is not enough. Large SQLite scratch goes on the tenant-data
  filesystem, never `/tmp`. To prove a restore without disk space, stream the snapshot object
  through `sha256sum`.
- Rollback authority is an immutable image digest, never a mutable tag.
- Do not move Docker's data root onto the tenant-data volume (disposable images would compete
  with SQLite staging), and do not treat a bigger disk as the fix for unbounded retention.
