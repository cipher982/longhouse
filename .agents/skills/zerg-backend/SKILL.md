---
name: zerg-backend
description: Edit the Longhouse server, the Rust Runtime Host under runtime-host/ (routes, catalogd tables and migrations, session state, auth, OpenAPI and generated SDK). Use before adding an API route, a column or table, a high-frequency write path, or code that reads served session state, so the conventions the code does not announce are in hand.
---

# Longhouse backend conventions

Facts the code answers (limits, minimum versions, defaults) are not repeated
here; read the code. These are the conventions that are easy to break without a
test noticing at once.

- **Routes:** the server is the Rust `longhouse-runtime` crate. Handlers live
  in `routes_*.rs` modules, each exposing a `router()` that `build_router` in
  `main.rs` merges. `/api/agents/*` is the canonical machine surface; the browser
  and MCP are clients of it. Add the route to `native_rust_routes()` in
  `route_inventory.rs` and to `schemas/routes.json`: a `cargo test` there fails
  on a served route missing from the JSON, or a JSON route not served.
  `make validate-web-api-routes` checks the web client only calls routes in that JSON.
- **Generated code:** `schemas/openapi.json` is edited by hand; I found nothing that
  derives it from the handlers. `make generate-sdk` builds
  `web/src/generated/openapi-types.ts` and the iOS DTOs from it, and
  `make validate-sdk` fails on drift. Never edit the generated files; change the
  schema and regenerate in the same change.
- **Catalog tables:** `longhouse-catalogd/src/schema.rs` owns the SQLite schema
  (`SCHEMA_TABLES`, declared indexes). Startup adds a missing nullable column or
  one with a default by itself (`apply_safe_additive_columns`). Anything else
  (NOT NULL without a default, primary key or unique columns, renames, drops,
  rebuilds, backfills) fails startup until it has a numbered `migrate_vN_*`
  step in `migrate_catalog_schema` and a bump of `CATALOG_SCHEMA_VERSION` (in
  `longhouse-catalog-core/src/lib.rs`, next to `CATALOG_SCHEMA_GENERATION`; the
  fence in `schema_fence.rs` refuses a mismatched binary). A backfill that runs
  once uses a `*_GENERATION` marker. Heavy historical rewrites are explicit
  operator commands (`zerg-hosted-debug`, "Heavy migrations"), never startup work.
- **Writes:** catalogd has one writer thread (`writer_runtime.rs`, exclusive
  `catalogd.lock`) and every write runs in `with_write_tx` as `BEGIN IMMEDIATE`.
  Callers queue into one of four lanes (interactive, primary, history, derived)
  with depth limits, in `longhouse-catalog-core/src/writer_policy.rs`; its long
  header comment records what was measured and ruled out, so read it before
  tuning. Heartbeat, presence, ingest and runtime writes go through it. A new
  catalog method needs a `dispatch_*.rs` arm and a `store_*.rs` function; a
  read-only one also goes into the sorted `READER_METHODS` list.
- **Served state:** session state (idle, working, needs input) and command
  authority come from catalogd fact snapshots projected by
  `runtime-host/crates/longhouse-core/src/state_projector.rs`; the contract's
  semantics (independent axes, reducer invariants, access label rules) are in
  `schemas/session_state_contract.yml`. A projection never feeds another
  projection or writes back as evidence. In local-health, `control_path`, `liveness_model` and `state`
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
- **Config:** `config/models.json` owns model and embedding config; the runtime
  reads it in `embedder.rs` and `routes_utility/config.rs` (`MODELS_CONFIG_PATH`
  overrides the path).
- **Auth:** browser callers resolve through `authenticate_user` in
  `routes_auth.rs` (cookie `longhouse_session` on plain-HTTP local,
  `__Host-lh_session` over HTTPS). Machine callers send `X-Agents-Token` and
  resolve in `agent_auth.rs` (`verify_agents_caller`, rate limited per token).
  A `probe` credential (`lhp_` prefix) is read-only (`auth::probe_read_only`).
  `--auth-disabled` / `AUTH_DISABLED=1` turns auth off, for loopback dev only.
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
