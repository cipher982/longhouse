---
name: zerg-hosted-debug
description: Debug a live hosted Longhouse tenant (a hosted Runtime Host): a session's served state, hosted 502s, slow startup, large tenant SQLite or WAL, disk pressure, server container health, hosted auth, or control-plane-managed tenants. Not for local `make dev` (use zerg-dev).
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
skill `<runtime-host>` is the ssh alias of a host that runs Longhouse servers.

One server process holds many tenants. A server is a container `longhouse-server-<server>`
(`canary`, `dogfood` for David alone, `customers`); the tenant's `server` field in the control
plane (`GET /api/instances`) says which one. A tenant is a directory: `<root>/<server>/<tenant>` on
the host (the `data_path` field), `/data/<tenant>` in the container. The server follows
`<root>/.servers/<server>/tenants.json`, which the host agent writes: a tenant added, changed,
suspended or removed never restarts it, and one tenant that cannot open answers 503 on its own
hostname while the others serve. The control plane runs on another host and drives servers through
each runtime host's host agent. Read what a server runs from `curl -sL https://<tenant>/api/health`
(`build.commit`), `make deploy-status` or `GET /api/servers`.

Tenant files: `longhouse-live.db` (the live catalog, the authoritative served-state store),
`search.db`, `longhouse.db` (small, the legacy archive database), their `-wal`/`-shm` files, and the
sealed raw history under `objects-v2/`. The container has no Python, `sqlite3` or `rg`: read databases from
the host, read-only.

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
WriteSerializer pressure and request counts from the server's logs (shared by its tenants). It needs
`CONTROL_PLANE_ADMIN_TOKEN` or `ADMIN_TOKEN` (Infisical, see the hosted-operations runbook) and
ssh to the runtime host that holds the tenant (`HOSTED_SESSION_DEBUG_SSH_TARGET`, plus
`HOSTED_SESSION_DEBUG_SSH_OPTS` for a host reached with its own key; the runbook says which host
holds which server). It refuses when the tenant's server does not run on that host. Pass `--subdomain`
or set `LONGHOUSE_DEFAULT_SUBDOMAIN`. Prefer it over
hand-written `ssh` plus guessed DB paths. Auth helpers are in
`scripts/lib/hosted-instance.sh`.

Read in this order: `live_sessions` (execution owner, transport, revisions);
`live_runtime_state` and the timeline card (phase, active tool, terminal state);
`live_interaction_requests` and client-render observations (what is pending, what
the client painted); WriteSerializer summaries (ingest lag vs provider latency);
full logs last. `session_runtime_state` is legacy evidence, not authority.

## Tenant down, 502 or slow to start

First decide whether it is one tenant or its whole server: `/api/readyz` on another tenant's
hostname, or the container's own health. Anchor the incident to an exact image digest, server and
health result, never "latest".

```bash
curl -fsS https://<tenant>.longhouse.ai/api/readyz          # 503 still opening or cannot open, 421 not on this server
curl -fsS https://<tenant>.longhouse.ai/api/health          # build.commit
ssh <runtime-host> "docker ps -a --filter name=longhouse-server-"
ssh <runtime-host> "docker logs --tail 300 longhouse-server-<server> 2>&1 | grep <tenant>"
ssh <runtime-host> "df -h <root> && ls -lh <root>/<server>/<tenant>/*.db*"
```

A failed deployment puts the old image back by itself; `GET /api/servers/<server>/deployments` holds
each one's outcome and error. The control plane restarts a server that stays unready for three
minutes, at most every half hour, and alerts.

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

A server's memory limit is a cgroup limit that counts page cache, shared by its tenants. A large SQLite
working set under a limit near its anonymous size thrashes the cache: look for `memory.max` events
and `workingset_refault_file` growing in its cgroup `memory.stat` while IO pressure stays low. Size
the limit from the working set (`memory_bytes`, applied by the next deployment). Separately, a catalog on copy-on-write btrfs fragments heavily
(millions of extents for a 12 GB file); reading it in order is a random read per extent
(about 4-5 MB/s), so anything that reads a whole database while the tenant is stopped or busy
(hashing, copying) is slow. Never use the `autodefrag` mount option on that volume.

## Database maintenance

`longhouse-server db doctor` checks a tenant's databases (`quick_check`, `integrity_check`, sizes, row
counts); `db optimize` refreshes the planner statistics and truncates the WAL, and does not shrink the
file. Name the tenant's directory, which the container does not default to:

```bash
ssh <runtime-host> "docker exec -e LONGHOUSE_DATA_DIR=/data/<tenant> longhouse-server-<server> longhouse-server db doctor --json"
```

## Guardrails

- No `DELETE` on historical archive tables as recovery.
- No live `VACUUM` on a large tenant DB without an offline plan, space check, backup
  and rollback path.
- No broad startup backfills.
- Change nothing on the runtime host from a diagnosis session beyond the commands above; deploys
  go through the Release workflow (`zerg-ship`).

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
  collector failure never turns a successful deployment into a rollback.
- Backup success means the expected live databases and blob roots are in a fresh, restorable
  snapshot; exit code zero is not enough. Large SQLite scratch goes on the tenant-data
  filesystem, never `/tmp`. To prove a restore without disk space, stream the snapshot object
  through `sha256sum`.
- Rollback authority is an immutable image digest, never a mutable tag.
- Do not move Docker's data root onto the tenant-data volume (disposable images would compete
  with SQLite staging), and do not treat a bigger disk as the fix for unbounded retention.
