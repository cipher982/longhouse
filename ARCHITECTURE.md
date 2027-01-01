# Architecture

How Longhouse fits together, what its nouns mean, and where code lives. The
product thesis and invariants are in [`VISION.md`](VISION.md).

## Components

| Component | What it is | Runs on |
|---|---|---|
| Machine Agent | Rust engine (`longhouse-engine`). Drains the hook output provider CLIs write, ships session events to the Runtime Host with durable retry, reports on its one control connection | each machine where you work |
| Runtime Host | Pure-Rust `longhouse-server serve` (`runtime-host/`): Axum HTTP/WebSocket API, in-process `catalogd` and `searchd`, `NormalizerPool`, `HostEmbedder`, bundled web UI, SQLite state | an always-on box (VPS, homelab, Mac mini), or hosted |

On a laptop both run together as a trial, and stop when the laptop sleeps.
Durability comes from where you put the Runtime Host.

```
  dev laptop ─┐
              ├─ Machine Agent ◀─events / commands─▶ Runtime Host ◀─▶ web / CLI / iOS
  dev box ────┘                                  (SQLite, durable)
       │
       └─ installed provider clients own execution, auth, tools, and billing
```

## Design rules

These add to the product invariants in `VISION.md`.

- **`/api/agents/*` is the machine surface.** Browser, CLI, and iOS sit on the
  same primitives; none is a separate source of truth.
- **Normalize control, not provider execution.** Longhouse exposes one session
  and capability model. The installed provider client keeps its agent loop,
  authentication, billing and tools.
- **Rely on `session.capabilities`, not a session type.** Some sessions have
  live control, some need host reattach, some are search-only.
- **Two lanes.** The live lane answers what is happening now and must feel
  terminal-fast. The durable lane answers what provably happened and must be
  ordered and replayable.
- **Observations never compete with control.** Runtime events and presence have
  a per-device quota. Launch and input use control admission. Heartbeats and
  machine presence use liveness admission. Batches carrying bindings,
  interactions, wakes or execution ends use lifecycle admission with cooldowns.
  A malformed runtime body spends observation quota, never lifecycle quota.
- **A Runtime Host restart is a plain stop and start.** Writes are open from
  boot. On SIGTERM the server closes write admission at once (`runtime.admission`
  in `/api/health` becomes `draining`, the host lifecycle published to clients
  becomes `updating`, new writes get the typed 503 `runtime_restarting`) and
  lets writes already admitted finish. The host agent that deploys it only
  stops, starts and probes; the server has no deploy-time routes or handoff
  state. Contract: `schemas/host_link.yml`.
- **OMP coordination belongs to the main managed session.** Native subagents
  report blockers and results through OMP's parent channel and cannot send as
  their parent. Child lifecycle events leave the parent's turn identity
  unchanged, and child switch or branch operations stay provider-owned.
- **iOS opens a session in two lanes** over the same server facts. The primary
  lane fetches identity and native controls so the title, runtime state and
  composer do not wait for the transcript. The transcript lane hydrates the
  recent tail and renders it in WebKit. A cached snapshot is instant paint
  only; the first accepted server tail is authoritative.

## Session modes

Mode is a property of the session's current (or latest) execution run, not an
immutable birth stamp. A managed conversation can alternate between Helm runs
and Console runs over its lifetime while keeping one session, one primary
thread, one native provider conversation, and at most one execution owner at a
time (enforced by catalogd admission and the machine-wide
`engine/src/conversation_lock.rs` lock). This section is the canonical
definition; other docs link here and do not redefine it.

- **Shadow** - unmanaged, observe-only. The Machine Agent found a session it
  did not launch (for example a bare `claude` run). It is searchable and
  sometimes partly live. Longhouse cannot steer the original terminal.
  After exiting it, open the import and send a message to continue in
  Console. The original machine must be connected and have the native
  conversation and working folder. The first send binds the existing
  conversation to a primary thread and keeps its session ID and history.
- **Helm** - managed, interactive, remote-steerable. A human starts or resumes
  it from a physical terminal with `longhouse claude`, `longhouse codex`, or
  another provider wrapper. Longhouse keeps the provider's normal TUI and owns
  its control path. Once the terminal run exists, web and iOS may steer it;
  they never originate a headless Helm run. The provider process may persist
  while the TUI stays open. When the terminal exits (`run.lifecycle == ended`),
  the conversation remains in History and its composer stays usable to continue
  headlessly via Console on the same machine.
- **Console** - managed, headless, UI-dispatched. Web or iOS sends turn-scoped
  work through the Machine Agent on a new conversation, a supported import,
  or a conversation whose Helm run ended. Each Console run carries
  `launch_origin = console_turn`, runs in the provider's most permissive
  permission mode (`engine/src/console_permission.rs` is the one table), and
  exits when work drains while state persists to disk. Helm adds no permission
  flag of its own: it passes through the user's own flags and settings, and
  Console turns never overwrite the session's Helm permission record. Shadow
  only observes. When idle with no parked Console background work, a
  Helm-originated conversation can still be resumed back into a terminal via
  `longhouse <provider> --resume`.

"Unmanaged" means Shadow and "managed" means Helm or Console. The two
vocabularies answer different questions: can Longhouse steer this at all, and
exactly how.

`schemas/managed_providers.yml` is the authority for what each provider
supports. The modes map to its fields as follows.

| Mode | Manifest and code fields |
| --- | --- |
| Shadow | discovered or unmanaged import; no `launch_*` capability |
| Helm | `launch_local`, plus adapter-proven live controls such as `steer_active_turn` and `send_input` |
| Console | `turn_start` |

A persistent no-terminal process is not a fourth mode and not a valid Helm launch.

## Glossary

- **Provider CLI** - an upstream binary you install yourself (`claude`, `codex`,
  `opencode`, Antigravity). It keeps its authentication, account entitlement,
  agent loop and tools. Longhouse launches it through a control path and does
  not vendor, pin, proxy or update it.
- **Wall** - live overview of current sessions across machines. It is a query
  (`GET /api/agents/sessions/wall`) and the browser view over it, not a CLI command.
- **Run** - one provider process, from launch to exit (`live_session_runs`). A
  Helm run holds many turns; a Console run usually holds one.
- **Turn** - the agent's work on one input, from that input to the agent's final
  reply. `turn.end`, `turn.duration`, `last_turn` and the served `turn` object
  are turn-level. Harnesses disagree here (the Claude Agent SDK and the OpenAI
  Agents SDK count one model call as a turn; Codex, Cursor and ACP count what
  Longhouse does), so code says `step` for the smaller unit, never `turn`.
- **Step** - one model request and the tool calls it asks for, inside a turn.
  `step.usage` (model, context size), `step.thinking` and `step.api_error` are
  step-level facts. Antigravity, OpenCode and the Vercel AI SDK use the same word.
- **Steer point** - where a message sent into a running turn enters it: the next
  tool boundary for Claude, the next model request for Antigravity. Each
  provider's steer point is in the `managed-provider-cli` skill and
  `schemas/managed_providers.yml`. A turn boundary
  is different: the turn has ended and the agent is idle.
- **Send, steer, follow up** - Send is the user's action (the composer button;
  intent `auto`). The server applies it as a steer into a running turn (at the
  next steer point) or starts a turn when the agent is idle. Follow up (intent
  `follow_up`) is the rare explicit choice to wait until the turn ends and then
  start the next one.
- **Recall** - semantic and full-text retrieval over past sessions.
- **Tail** - stream a session's recent events.
- **Peers** - other machines and agents reporting into the same Runtime Host.
- **Provider fact** - something the provider's own terminal shows that sits on a
  transcript line the transcript view never renders: turn duration, away recap,
  the provider's session title, and each step's model and context usage. The Machine Agent
  parses these beside the transcript and ships them with the bytes that carry
  them. The Runtime Host keeps one row per source line and projects them as
  `turn_end`, `last_turn`, `recap` and `usage_latest`. Each provider's signals
  are declared under `transcript_signals` in `schemas/managed_providers.yml`.
  `schemas/transcript_shapes/` is the append-only catalog of every transcript
  line shape seen per provider version, and `scripts/qa/transcript_census.py`
  fails on a shape nobody has classified. The Runtime Host classifies every
  record it ingests the same way and lists the shapes the catalog does not
  know under `unrecognized_shapes` in `GET /api/agents/ingest-health`
  (`runtime-host/crates/longhouse-runtime/src/shape_canary.rs`).

## Code map

Every backticked path in this section must exist; `make validate` checks them
(`scripts/ci/check-codemap-paths.py`). Folder-level layout is left to the tree
itself (`ls`, `rg --files`); this section keeps only what a listing cannot show:
which paths are generated and where one concept lives across server, web and iOS.

### Top level

| Path | What |
| --- | --- |
| `runtime-host/` | Pure-Rust Runtime Host (`longhouse-server`): `HostContext` / `TenantContext` (`runtime-host/crates/longhouse-runtime/src/context.rs`), CLI (`runtime-host/crates/longhouse-runtime/src/cli.rs`), in-process `catalogd` (`runtime-host/crates/longhouse-catalogd/src/lib.rs`) and `searchd` (`runtime-host/crates/longhouse-searchd/src/lib.rs`), `NormalizerPool` (`runtime-host/crates/longhouse-runtime/src/normalizer_pool.rs`), `HostEmbedder` (`runtime-host/crates/longhouse-runtime/src/embedder.rs`), and shared state contract (`runtime-host/crates/longhouse-core/src/state_contract.rs`) |
| `server/` | Python QA producers (`server/zerg/qa/`), provider contract modules (`server/zerg/provider_contract/`), contract JSON/generated copies, and integration test harness (`server/tests_lite/`) |
| `web/` | React/TypeScript UI bundled into the Runtime Host, plus the iOS transcript document source |
| `engine/` | Rust Machine Agent (`longhouse-engine`) and the native `longhouse` CLI (`engine/src/longhouse.rs`) |
| `ios/` | SwiftUI iOS app, widget and Live Activity (read/steer client) |
| `desktop/` | macOS menu bar app, the control center for this Mac's install: connect, sync status, repair, local history search (Swift package `desktop/LonghouseMenuBarHarness/`) |
| `schemas/` | Source-of-truth contracts: `schemas/openapi.json`, `schemas/routes.json`, `schemas/managed_providers.yml`, `schemas/session_state_contract.yml`, WS protocol, transcript shapes |
| `config/` | Checked-in config: `config/models.json`, `config/tool-tiers.json`, `config/provider-brands.json`, fixtures |
| `tests/fixtures/` | Cross-client fixtures that server, web and iOS tests all read |
| `e2e/` | Playwright end-to-end suites and probes |
| `scripts/` | Make-target entrypoints: build, ci, dev, generate, ops, qa, release, ui |
| `docs/` | Public docs, runbooks, contracts, `docs/generated/` artifacts |
| `docker/` | Runtime and test images, local observability stack |
| `video/` | Remotion product videos |
| `eval/` | Recall evaluation harness |
| `.agents/skills/` | Repo agent skills |
| `.github/` | Workflows, path filters, composite actions |

### Generated files

Never edit these by hand. `make validate` fails when one is stale.

| Output | Source | Written by |
| --- | --- | --- |
| `web/src/generated/openapi-types.ts`, `ios/Sources/Shared/Generated/SessionAPI.generated.swift` | `schemas/openapi.json` | `make generate-sdk` (`scripts/generate/ios_api_models.py`) |
| `web/src/generated/ws-messages.ts`, `server/zerg/generated/ws_messages.py` | `schemas/ws-protocol-asyncapi.yml` | `make regen-ws` (`scripts/generate/generate-ws-types-modern.py`) |
| `web/src/generated/provider-brands.ts`, `server/zerg/generated/provider_brands.py`, `ios/Sources/Shared/Generated/ProviderBrands.generated.swift`, `desktop/LonghouseMenuBarHarness/Sources/LonghouseMenuBarCore/ProviderBrands.generated.swift` | `config/provider-brands.json`, `schemas/managed_providers.yml` (managed provider ids) | `make generate-provider-brands` (`scripts/generate/provider_brands.py`) |
| `web/src/generated/provider-capabilities.ts` | `schemas/managed_providers.yml` | `make generate-provider-capabilities` (`scripts/generate/provider_capabilities_ts.py`) |
| `web/src/shared/session/model/toolTiers.generated.ts` | `config/tool-tiers.json` | `scripts/generate/tool_tiers.py` (`make validate-tool-tiers` checks) |
| `server/zerg/config/managed_provider_contracts.json` | `schemas/managed_providers.yml` | `scripts/generate/generate_managed_provider_contracts.py --write` |
| `engine/src/managed_provider_contracts.generated.json` (engine copy, no source digests) | `schemas/managed_providers.yml` | `scripts/generate/generate_managed_provider_contracts.py --write` |
| `engine/src/managed_phase_contract.rs`, `web/src/generated/presence-states.ts` | `server/zerg/config/managed_phase_contract.json` | `make generate-phase-contract` |
| `engine/src/managed_identity_contract.rs` | `schemas/managed_providers.yml` | `make generate-managed-identity` |
| `docs/generated/provider_census.json` | tracked source files | `make generate-provider-census` |
| `ios/Resources/Transcript/transcript.html` | `web/src/embeds/ios-transcript/` | `make generate-ios-transcript` (`web/scripts/build-ios-transcript.mjs`) |
| `web/src/features/marketing/remote-scene/generated/` | recorded scene | `web/scripts/generate-remote-scene.ts` |

`scripts/generate/generate_session_state_contract.py` generates nothing; it
checks that the session-state contract version is the same in the schema, the
Rust projector (`runtime-host/crates/longhouse-core/src/state_contract.rs` and
`runtime-host/crates/longhouse-core/src/state_projector.rs`), OpenAPI, and both
clients.

### Where to look for X

| Topic | Server | Web | iOS |
| --- | --- | --- | --- |
| Status wording ("Thinking", "Running a command", "Waiting on 2 subagents · 1 command") | `runtime-host/crates/longhouse-core/src/state_contract.rs` and `runtime-host/crates/longhouse-core/src/state_projector.rs` author it from the canonical tool `status` phrases in `config/tool-tiers.json` | `web/src/shared/session/sessionStatus.ts` (freshness gate, served label) | `ios/Sources/Shared/Models/TimelineSignal.swift`, `ios/Sources/Shared/Models/SessionRuntimeCopy.swift`, `ios/Sources/LonghouseApp/Session/Runtime/SessionRuntimeDock.swift`, `ios/Sources/Shared/LiveActivity/` |
| Transcript rendering | `runtime-host/crates/longhouse-catalog-core/src/transcript/mod.rs` | `web/src/features/session/TimelinePane.tsx` over `web/src/shared/session/model/timelineModel.ts` | `ios/Sources/LonghouseApp/Session/Transcript/WebTranscriptView.swift` sends served events (payload in `WebTranscriptPayloadBuilder.swift`, bridge and scroll in `WebTranscriptCoordinator.swift`) to the document from `web/src/embeds/ios-transcript/`, which groups them with `web/src/shared/session/model/presentTranscript.ts` |
| Session titles | `runtime-host/crates/longhouse-runtime/src/routes_workspace/projection.rs`, `runtime-host/crates/longhouse-catalog-core/src/title.rs`; engine `engine/src/state/session_title.rs` | `web/src/shared/session/sessionLabels.ts` | `ios/Sources/Shared/Models/SessionSummary.swift` (`driftTitle`), `ios/Sources/Shared/Models/SessionDetail.swift` (`displayTitle`) |
| Model/context line ("opus 5 · high · 501k ctx") | `runtime-host/crates/longhouse-catalog-core/src/provider_facts.rs` and `runtime-host/crates/longhouse-runtime/src/transcript_render.rs` author `usage_latest.label` from the newest `step.usage` fact; clients render it verbatim | header identity line in `web/src/features/session/SessionDetailPage.tsx`; `ReadoutRail.tsx` draws the fill bar only when a window is reported | context percent in `SessionNavigationHeader` (`ios/Sources/LonghouseApp/Session/SessionView.swift`), the rest in `ios/Sources/LonghouseApp/Session/SessionDetailsSheet.swift` |
| Timeline stream | `runtime-host/crates/longhouse-runtime/src/routes_streams.rs`, `runtime-host/crates/longhouse-runtime/src/control_channel.rs` | `web/src/features/timeline/useTimelineSessionStream.ts` | `ios/Sources/Shared/Streams/TimelineSessionsStream.swift` |
| Launch | `runtime-host/crates/longhouse-runtime/src/control_dispatch.rs`; engine `engine/src/managed_launch_lifecycle.rs` | `web/src/features/launch/` | `ios/Sources/LonghouseApp/Launch/` |
| Hearth (row flame) | none: reads served facts | `web/src/shared/instruments/hearth/` (`signals.ts` maps facts to flame) | `ios/Sources/LonghouseApp/DesignSystem/EmberChrome.swift` (background light only) |
| Provider support | `schemas/managed_providers.yml` | `web/src/generated/provider-capabilities.ts` | none |
| Plaintext-http rule (which Runtime Host addresses native clients may reach without https: loopback, Tailscale, an opted-in LAN address) | `runtime-host/crates/longhouse-runtime/src/routes_utility/mod.rs`; engine `engine/src/plaintext_http.rs`; shared cases `schemas/plaintext-http-vectors.json` | none | `ios/Sources/Shared/Auth/PlaintextHTTP.swift` |
| Import scope (which local history a Machine Agent may ship) and uninstall | `runtime-host/crates/longhouse-runtime/src/cli.rs` (`onboard`), `runtime-host/crates/longhouse-runtime/src/routes_auth.rs` (device token revocation); engine `engine/src/import_scope.rs` and `engine/src/machine_scope.rs` enforce the scope, `engine/src/machine_uninstall.rs` implements `longhouse uninstall` | `web/src/features/machines/` (revoke a machine) | none |

## Read next

- [`VISION.md`](VISION.md): product thesis and invariants
- [`docs/README.md`](docs/README.md): public docs and runbooks
- [`docs/contracts/truth-plane.md`](docs/contracts/truth-plane.md): truth-plane contract
- [`engine/README.md`](engine/README.md), [`web/README.md`](web/README.md), [`ios/README.md`](ios/README.md): build and test commands per component
