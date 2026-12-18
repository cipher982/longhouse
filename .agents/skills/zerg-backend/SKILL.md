---
name: zerg-backend
description: Edit Longhouse server code under server/zerg (routes, models, catalog and session state, migrations, auth, generated SDK). Use before adding an API route, a column or table, a high-frequency write path, or code that reads served session state, so the conventions the code does not announce are in hand.
---

# Longhouse backend conventions

Facts the code answers (limits, minimum versions, defaults) are not repeated
here; read the code. These are the conventions that are easy to break without a
test noticing at once.

- **Routes:** every `/api/*` route lives on `api_app`, not `app`. `/api/agents/*`
  is the canonical machine surface; the browser and MCP are clients of it.
- **Generated code:** never edit `server/zerg/generated/` or
  `web/src/generated/`; run `make generate-sdk`. A new route or response field
  fails `make validate-sdk` until you regenerate, so regenerate in the same change.
- **Models:** agent infrastructure models use `AgentsBase`, not `Base`.
  High-frequency presence, heartbeat, ingest and runtime writes go
  through `WriteSerializer` or catalogd's single writer.
- **Schema changes:** a plain nullable or `server_default` column auto-adds at
  startup. Defaults, backfills, indexes, renames, drops and rebuilds need a
  migration. Heavy historical rewrites are explicit operator commands
  (`zerg-hosted-debug`, "Heavy migrations"), never startup work.
- **Served state:** session state (idle, working, needs input) and command
  authority come from catalogd fact snapshots projected by
  `runtime-host/crates/longhouse-core/src/state_projector.rs`; the contract's
  semantics (independent axes, reducer invariants, access label rules) are in
  `schemas/session_state_contract.yml`. A projection never feeds another
  projection or writes back as evidence. `session_runtime_state` is legacy evidence,
  not authority. In local-health, `control_path`, `liveness_model` and `state`
  are independent, and an ordinary provider `needs_user` is Idle unless an
  explicit structured interaction exists.
- **Evidence, not inference:** a run row records an attempt. Liveness, readiness,
  control and run lifecycle are independent; missing or expired evidence reads
  as unknown, never as ended, idle or disconnected. Age says when a claim
  expires, never that an execution ended: `ended_at` needs terminal evidence
  (exact process exit) or an explicit replacement of the owner. Resume,
  reattach and "is it running" read the claim horizon (control lease, runtime
  phase freshness, process identity on the same boot, launch contract
  `valid_until`), not `ended_at IS NULL`.
- **No silent fallbacks or mode switches:** behavior and capability gates are
  explicit.
- **Config:** `config/models.json` owns model and embedding config.
- **Auth:** off in dev (`AUTH_DISABLED=1`). Browser auth uses the
  `longhouse_session` cookie; `/api/agents/*` uses `X-Agents-Token`.
- **Data movement:** every transfer path keeps bandwidth x RTT in flight and
  compresses what compresses; stop-and-wait or an uncompressed stream is a
  defect. Measure wire throughput before and after. Goal is time to a useful
  timeline, not just time to fully imported: measure first timeline and
  recent sessions readable as well as full import (`make import-bench`, on a
  throttled and a fast link). Do not request-count storage-v2 writes (see
  `verify_agents_caller_without_rate_limit`).
- **Limits:** before raising a cap, timeout, grace period or budget, measure what
  grew and why, and write down the arithmetic for the new value and its margin.
- **Core database:** SQLite is the only one. Hosted account, billing and
  provisioning live in the control plane.

Tests for the backend: `zerg-testing`. Existing systems before you build a new
one: `longhouse-concepts`.

Deterministic ratchets (`make validate-backend-boundaries`, backed by
`scripts/ci/check_backend_boundaries.py` and `scripts/ci/backend-boundaries.allow`)
enforce five of these invariants automatically: layer import boundaries
(`models/` -> no `services`/`routers`, `catalogd/` and `searchd/` -> no `routers`,
no new `services/` -> `routers`), no new `.commit()` in `routers/`, no new
`session_runtime_state` references, no `/api/*` routes on root `app`, and
`AgentsBase` inheritance for agent infrastructure models.
