---
name: managed-provider-cli
description: Change or investigate how Longhouse launches, observes, steers, or repairs provider CLIs (Claude, Codex, OpenCode, Pi, OMP, Cursor, Antigravity). Use for managed vs unmanaged sessions, `longhouse claude|codex|opencode|pi|omp`, bridge/relay/hook/channel behavior, steer, turn start and follow-up delivery, slash commands or question answers sent from the app, local-health liveness, reattach, provider binary drift, provider CLI version pins, or stale Codex runtime artifacts.
---

# Managed Provider CLI

Longhouse manages session control, not provider binary distribution. The user
installs the provider CLI; Longhouse wraps, observes and steers it. No hidden
fallbacks: a necessary one is explicit in logs or UI, or behind a named operator
path, and never silently swaps a user-owned provider CLI for a Longhouse-owned
runtime.

- Modes (Shadow, Helm, Console): `ARCHITECTURE.md`, "Session modes".
- What each provider supports and how proven it is: its cell in
  `schemas/managed_providers.yml`. Read it before investigating a gap.
- Never run a provider CLI (`claude`, `codex`, `cursor-agent`, `opencode`, `omp`,
  `agy`, ...) on the maintainer's Mac, even with a scratch `HOME`. His Machine
  Agent ships real state from that machine, and keychain-backed CLIs pop blocking
  modals. Use fixture lanes (`make test-*`), the bench
  (`scripts/ops/bench.sh run ...`) or `make prove`. On the bench, a `cursor-agent`
  with a relocated `HOME` needs `AGENT_CLI_CREDENTIAL_STORE=file`.

## Steer, turn start and follow-up

The sender picks the intent. The target's phase decides only when the message
lands, never whether it survives. Vocabulary (turn, step, steer point): the
`ARCHITECTURE.md` glossary. Neither path may report an acknowledgement as a
delivery: on 2026-09-28 a mid-turn OMP send was answered with `deliverAs:
"followUp"` (a queue in the provider's memory), finalized `delivered`, and lost
when the provider exited, three times, with no way for the sender to tell.

| Intent | Delivery | Receipt |
|---|---|---|
| `auto` (Send: the app's button, the CLI default) | the server decides on arrival: a running turn takes it as a steer at the next steer point; an idle target starts a turn with it. A steer refused because the turn already ended (`turn_ended`) starts the next turn at once, as a send; any other refused steer waits for the turn boundary (Helm) or starts a turn (Console). Never fails | response `intent` names what was applied |
| `steer` | enters the running turn at its next steer point | `delivered`, or `409 steer_requires_active_turn` (`retry_with_intent: follow_up`) when no turn is running |
| `follow_up` (rare, secondary) | durable, ordered, waits for the running turn to end and starts the next one | `queued`, then `delivered` |

- Clients never choose between steer and follow-up from their own view of the
  turn: that view can be stale (a weak phone signal is enough), and on
  2026-11-29 it silently turned a steer into a queued message. The app's button
  always sends `auto`; only the explicit "Follow up" action sends `follow_up`.
- Longhouse does not use a provider's own in-memory follow-up queue (OMP/Pi
  `deliverAs: "followUp"`): it dies with the turn. A Longhouse follow-up is
  durable in Longhouse.
- Steer never queues and never silently becomes a turn start. Steerable means
  activity `thinking` or `executing` (`STEERABLE_ACTIVITY_STATES`), the one set
  the composer, the capability and the router gate share; a Console turn also
  needs `<provider>.turn_steer`. Turn start is committed to the input queue and
  dispatched only at an observed turn boundary with nothing older queued.
- A slash command waits for the boundary (it may start a turn) unless the
  provider runs it mid-turn (`slash_commands.runs_mid_turn` in
  `managed_providers.yml`, Codex `/goal clear`): that one goes at once and takes
  no turn lock, because holding it behind the goal turn it meant to stop held
  `/goal clear` for the whole turn (2026-12-17). Steering any other slash command
  is `409 steer_refused_command`.
- Peer (directed) input to a running steerable target is a steer, keeping the
  attributed envelope. A definite steer refusal falls back to a follow-up; an
  unknown outcome is never resent. Peer input to OMP used to wait for a turn
  boundary and expired (83 expired against 35 delivered in 14 days) because OMP
  turns run for hours.
- The ordering decision and the direct dispatch hold the same per-session lock
  the queue drain takes, for OMP and Pi too. Without it a newer message
  overtook a receipt the drain had claimed, and two direct sends both saw an
  empty queue. The provider owns when text lands; Longhouse owns the order.
- A requeued receipt's next attempt uses a new command id
  (`<receipt>:retry-<attempts>`): a refused attempt is a finished command to the
  engine and catalogd, so the same id would answer `operation_finished` and drop
  the message. Only definite non-deliveries are requeued.
- Clients show the server's `delivery` phase and never derive it. Web and iOS
  once derived it separately and disagreed (a Console turn with no recent signal
  read "saved" on web and polled forever on iOS, 2026-12-17).
- `delivered` means the provider has the input, not that the model saw it.
  Confirm with `longhouse-server tail <id>`.
- Agent-to-agent messages use the coordination tools (`send`, `inbox`, `reply`).
  In a Helm session they answer `registration_pending` until launch registration
  recovers, then work without a restart; if the launcher exited first (detached
  launch) they stay pending until relaunch. OMP gets its credential through its
  extension; Cursor only when authority exists at launch.
- `longhouse-server continue <session_id> <text>` (`auto`; `--steer` or `--follow-up` to force one) sends with
  the owner's device credential, so the target reads it as the owner typing.
  Inside a managed session, `continue` to another target is refused unless
  `--as-owner` says the words are the owner's.

## Provider rules and traps

### Claude (`longhouse claude`)

- Owner sends, slash commands and AskUserQuestion answers go through the Longhouse
  Claude Code mod (`engine/assets/claude-mod`, `--plugin-dir`, Claude Code
  2.1.287+); peer envelopes and steers never do. Without the mod, sends use the
  channel and questions stay terminal-only. Every send result names its path
  (`owner_input_path`, `owner_input_reason`); the mod's `route.json` and
  `ledger.jsonl` are in `~/.claude/channels/longhouse/sessions/<session>.owner-input/`.
- While a question is open, an owner send or steer is its free-text answer
  (`answered_open_question`).
- Never SIGINT a Claude Helm process: Claude Code treats it as shutdown.
  Interrupt goes through the mod (`$.turn.abort`) or, without it, the
  `<session>.interrupt.json` file beside the channel state. Terminate is SIGTERM
  then SIGKILL on the recorded pid.
- Claude's banner always prints `server:longhouse-channel · no MCP server
  configured with that name`. That is cosmetic (the channel is a private MCP
  server passed with `--mcp-config`). Prove liveness with
  `longhouse-engine claude-channel inspect --session-id <id>` and a real
  `claude-channel send`.
- Pass hook tokens through process env, never in shell commands or PTY launch logs.
- Liveness comes from process scanning
  (`server/zerg/services/local_health/process.py`); there is no bridge daemon,
  state file or flock sidecar to look for.
- Bedrock Claude needs a local binary patch for channels: the local-only skill
  `private-claude-bedrock-channels` (not in git).

### Codex (`longhouse codex`)

- Uses the user's stock `codex` from PATH. `--codex-bin` / `LONGHOUSE_CODEX_BIN`
  are debug overrides only.
- The device token reaches the bridge through `LONGHOUSE_CODEX_BRIDGE_TOKEN`;
  bridge argv must never contain it.
- The coordination MCP comes from process-scoped `-c mcp_servers.longhouse.*`
  overrides. Launch must never edit the user's `~/.codex/config.toml`.
- Approvals are `provider_local` (Codex owns its approval UI). There is no
  `remote_approve` until a remote permission transport exists.
- `launch_mode=detached_ui` is an internal no-attach posture, not a product mode
  or a remote Helm grant; never infer Helm provenance from it.
- A wrapper-observed `codex --remote` exit or terminal signal ends Helm ownership
  and stops the bridge and app-server. A missing TUI without that evidence (for
  example after SIGKILL) is degradation evidence, not permission to guess.
- Do not ship a Codex runtime payload, install `longhouse-codex`, recreate
  `~/.longhouse/runtimes/codex`, download Codex release assets, or patch a fork.
  Install/repair code may conservatively remove old artifacts.

### OpenCode, Pi, OMP

- OpenCode: advertise `opencode.*` control only when stock `opencode` is on PATH.
  Hook tokens never go in the state file
  (`~/.claude/managed-local/opencode-server/`) or the server log.
- Pi: nothing global is installed or rewritten (the extension is process-scoped
  `-e`). Pi rewrites its process title, so judge liveness by recorded PID/birth
  identity and authenticated channel evidence, not argv. Quiescence is
  `agent_settled`, never `agent_end`.
- Pi sets `requires_longhouse_cli`: the Machine Agent advertises no `pi.*` control
  unless `longhouse` is on its own PATH, and every app input to a Pi session then
  stays queued with "does not advertise this capability". A harness that starts
  its own engine must put the CLI there (`start_transcript_shipper` does, from
  `args.longhouse_cli`).
- OMP is a distinct provider, not a Pi alias. Keep OMP's Pi-style `PI_*`
  variables for the stock binary, but Longhouse's own discovery and launch roots
  use `LONGHOUSE_OMP_*` or an explicit `--session-dir`. Never dual-ingest a shared
  Pi/OMP archive.
- OMP's `agent_end` without `isTerminal`/`willContinue` is terminal;
  `willContinue: true` is continuation. Do not copy Pi's `agent_settled` semantics.
- OMP Console has no remote approval or auto-approval fallbacks.
- OMP Console caps OMP's own retry at 3 retries from 2 s (Pi's defaults) in
  its `--config` overlay (`CONSOLE_LAUNCH_CONFIG_OVERLAY`). OMP's default (10
  from 500 ms) held a turn on a dead connection for over eight minutes while
  the next Longhouse turn queued behind it. Helm keeps the user's setting.
- OMP Console RPC stdin: write nothing until OMP prints its `ready` frame. Stock
  OMP's stdin reader wedges permanently if a byte is pending at startup and a
  large frame follows; the process stays idle and never acknowledges
  (`engine/src/console_rpc.rs` bounds it). Reproduce on the bench only.
- Pi and OMP: bind exact native identity, workspace and source file before
  claiming ownership; cold Resume refuses a live prior owner.
- OMP Helm refuses slash commands from the app: OMP's extension API cannot
  submit a command as typed (19.2 removed `ctx.ui.setEditorComponent`).
- If OMP does not load the Longhouse extension within 30 s (a provider update
  that breaks it), the launcher never kills OMP: it settles the launch as
  aborted, closes its channel, releases its claim so Shadow records the
  transcript, and on exit prints OMP's own log line saying why
  (`engine/tests/omp_helm_startup.rs`).
- A Longhouse extension imports only `node:` built-ins and the provider's
  package root; OMP refuses the whole file over one moved internal path,
  dynamic imports included (`engine/assets/extension-imports.test.ts`).

### Cursor, Antigravity and future CLIs

- Do not infer one provider's liveness or control model from another.
- Cursor: `cursor_acp` and `cursor_exec` are read aliases for archived sessions
  only, not live modes.
- Antigravity Console ownership comes from stock stream-json
  `init.conversation_id`, not result timing or log text. A pending identity must
  not let its transcript become an unrelated Shadow session.
- Antigravity's hook inbox is claimed only at model invocations (its steer
  point), so a turn start on an idle session is typed into the TUI by the
  launcher (claim receipt `hook_event: IdleWake`); input for a running turn goes
  through the hook. The launcher's exit event is what
  ends the served run after a terminate.
- Antigravity's source is `.system_generated/logs/transcript_full.jsonl`. The
  shorter `transcript.jsonl` truncates tool output; never ingest both or prefer it.

## Slash commands from the app

A slash command from the app runs as if typed in the provider's terminal;
`//text` is a message that starts with a slash. `engine/src/slash_input.rs` holds
the refusal rules for every provider, and each provider's `slash_commands` block in
`schemas/managed_providers.yml` holds its pickers, refusals and test cases.

- A command waits for the turn boundary, since it may start a turn of its
  own, unless the provider runs it inside a running turn without one
  (`slash_commands.runs_mid_turn`, per mode or for both; Codex `/goal clear`).
  That control is delivered at once in any turn state, Helm through the
  bridge, Console over the running turn's own connection, and a steer of it is
  a Send. A steer of any other command is refused (`steer_refused_command`).
  Entry grammar: `name` (any arguments), `name *` (needs arguments),
  `name args` (exactly). The engine test
  `runs_mid_turn_is_every_command_that_never_starts_a_turn` holds the Codex
  list equal to `codex_slash.rs`; the Runtime Host reads the list from the
  generated contract. Add a provider only after its Terminal Truth
  `mid_turn` case shows the provider's own reply saying the command ran while
  a turn was held (the Claude mod's `$.command.run` queues until idle).
- The provider's answer to a command (`{name, ran, turn_started}`) is stored on
  its receipt (`command`) on every path: the direct send, the queue drain, a
  Console steer (all through `session.input.finish.v2`) and a Codex Console
  turn that starts with a command (the run's `prompt_delivered` signal carries
  it). Clients read it from the receipt, never from a page's memory.
- Proof: `make prove CELLS="claude/helm:slash_command"` (also
  `codex/console:slash_command`; the Codex cells send `/goal clear` into a
  held turn).
- Cursor cells (`cursor/console`, `cursor/helm:steer`, `cursor/helm:slash_command`)
  run a fake `cursor-agent` (`server/zerg/qa/fake_cursor/cursor-agent`) on the
  scripted model. It copies real Cursor's print stream, TUI queue and steer, hooks
  and store, so it proves Longhouse's side, not Cursor's. `make prove CELLS="cursor/helm:slash_command" ARGS=--real-cursor`
  runs the real CLI signed in under `~/.cache/longhouse-prove/real-cursor-home` on
  cube-proof (`HOME=<it> cursor-agent login` once). It bills that Cursor account,
  so it is never in CI.

## Workflows

### Version or binary drift

1. Compare `command -v <provider>` and `<provider> --version` with the process
   attached to the managed session. For Codex, check whether `LONGHOUSE_CODEX_BIN`
   or `--codex-bin` forces a non-PATH binary.
2. Legacy artifacts (`~/.local/bin/longhouse-codex`, `~/.longhouse/runtimes/codex`)
   are removed by the cleanup in `local_runtime_installer.py`, not by hand.
3. In local health, provider release-status warnings are advisory; proof failures
   and version-probe failures still warn; red release blockers stay hard.
4. Provider CLI versions have no single owner: cinder runs the vendors'
   self-updating installers, `cube-ws` runs Nix pins
   (`~/git/me/domains/mytech/workspace/nix/`), and `make prove` on `cube-proof`
   uses the Terminal Truth CI pins (`scripts/ci/terminal-truth-providers.toml`).

### Codex bridge failures

1. Read `~/.codex/log/codex-tui.log`, the bridge `.json` state and `.log` under
   `~/.longhouse/managed-local/codex-bridge/`, and the thread's rollout JSONL
   before trusting `last_turn_status`.
2. Check app-server `readyz` and whether the relay URL was logged.
3. Repro `longhouse-engine codex-bridge start` with `--isolation-root <tmp-dir>`.
   With lower-level flags set both `--state-root` and `--longhouse-home`;
   `--state-root` alone is rejected.
4. `No active thread is available.` during fresh remote-TUI startup is normal until
   the TUI's `thread/started`. Check state, thread id, readyz and rollout progress
   first.
5. Never kill by `ps | grep codex app-server`. Take the ids from the state file and
   stop with `longhouse-engine codex-bridge stop --session-id ...`.

### Changing managed provider code

| Area | Where |
|---|---|
| Native launchers (`launch_managed_<provider>`) | `engine/src/longhouse.rs` |
| Codex bridge, WS relay | `engine/src/codex_bridge.rs`, `engine/src/codex_ws_relay.rs` |
| Installer and cleanup | `server/zerg/services/local_runtime_installer.py` |
| Local health and liveness | `server/zerg/services/local_health/` |
| Served state wording and facts | `server/zerg/services/session_state_contract.py`, `server/zerg/services/session_state_facts_projector.py` |
| Phase ledger | `engine/src/state/session_phase.rs` |

Tests: `make test-engine` for launcher, bridge and relay;
`make test TEST=tests_lite/test_local_runtime_installer.py` for the installer. To
put a change on this Mac, see `zerg-ship` ("Local dogfood refresh").

## Resume, crash recovery and branches

- A provider run ending does not end the Longhouse session or thread. Clean exit
  and crash take the same Resume (`session.launch.local.resume.v2`, one
  provider-neutral transaction); a crash only adds first-cause evidence and
  prominent copy. Resume keeps `(session_id, thread_id)` and makes a new run.
  Reattach reconnects to a still-live run and starts no process. Never label
  one as the other. A run that may be alive but cannot be inspected (host
  expired, failed inventory, sleeping machine) offers neither.
- Never auto-restart a provider or replay uncertain input: the last action may
  have had side effects. Input delivering to a run that died settles `failed`
  with `delivery_unknown`. Text typed in a stock TUI is the provider's, so if it
  is absent from provider evidence the UI says "not recorded", never "saved".
- Web and iOS never start a Helm provider process. `resume-intent` re-checks
  eligibility and returns the terminal command and machine; it persists
  nothing. A remote headless Helm launch was rejected because it would silently
  change session mode.
- Rejected for Codex: intercepting the TUI's private WebSocket to capture local
  keystrokes (a second provider client with replay ambiguity), and plain
  `codex --remote` for cold Resume (it can create a fresh thread). The stock TUI
  owns `thread/resume`; the bridge waits for the pinned thread in
  `thread/loaded/list` and fails explicitly rather than racing a second resume.
- A branch forks at the provider, never resumes the parent's thread (the
  provider-session alias index is unique, and Codex resume appends to the
  parent's rollout). Fork is its own capability (`fork_thread` in
  `schemas/managed_providers.yml`); `can_resume` never implies it. Claude has
  `--resume <id> --fork-session` and cross-device continuation uses it, but
  same-machine Claude branching is not enabled.

## Keeping automation off the timeline

One searchable timeline; purity comes from the producer, never from guessing.
An unmanaged transcript in a monitored provider root is a human session and
shows up (day-one import of a new user's history depends on it). Never hide
sessions by prompt text, age or length.

- Background daemons, watchdogs, cron jobs and canaries must not write
  transcripts into monitored roots. Isolate the provider's state: Claude
  `--no-session-persistence` or scratch output (never export a bare
  `CLAUDE_CONFIG_DIR` without credentials: Claude keys its Keychain login on
  that directory); Codex run-scoped `CODEX_HOME` plus an explicit API key or
  scoped `auth.json`; OpenCode run-scoped `XDG_DATA_HOME`; Antigravity has no
  state-root override, so its real-send proofs need an unwatched worker.
- A harness that wants a run recorded creates it through
  `POST /api/agents/sessions` with `launch_actor="automation"` and
  `launch_surface="ci"` or `"test"`; the server keeps it off the default
  timeline.
- An agent launcher that runs a provider CLI in the user's real home writes
  a launch label for providers that keep a transcript (Claude, Antigravity,
  Cursor); see `engine/src/launch_label.rs`. Codex and Pi/OMP runs suppress
  their transcript instead.
- Structural provenance may hide a session (scratch path markers,
  `is_subagent`, `origin_kind`, environment); see `evaluate_origin_visibility`
  in `runtime-host/crates/longhouse-catalog-core/src/visibility.rs`.

## Naming

- `detached-ui` is an implementation name, not a mode. `one-shot` or `batch`
  means prompt-and-exit.
- Keep `live`, `reattachable`, `phase-known` and `running` separate, and keep
  `control_path`, `liveness_model` and `state` separate in local-health JSON.
- Do not name constants or paths as if Longhouse owns a provider binary.

## Provider checks

Terminal Truth (`.github/actions/terminal-truth`) runs the real CLIs against the
scripted model on every push. `.github/workflows/provider-nightly.yml` tests every
provider's newest release every night (Terminal Truth, the census, one real
cheap-model turn) and moves each pin only when that provider's own checks pass
(`scripts/ci/provider_bump.py`). There are no manual holds: a failing release
stays visible, is retested nightly, keeps the `bump` job red with a "Provider
drift" annotation, and Sauron's `longhouse-provider-drift` job emails it. Fix the
break, and the next nightly moves the pin. Other gates: `longhouse-concepts`.
Rules behind that: Longhouse never takes down the user's provider process (if its
part fails, the provider keeps running and Longhouse steps down; OMP Helm's missed
extension check-in aborts the launch, releases the claim and prints OMP's own
reason, `engine/tests/omp_helm_startup.rs`); a lost capability is refused with a
reason, never a crash; Helm extensions import only `node:` built-ins and the
provider's package root (`engine/assets/extension-imports.test.ts`).

`make provider-parity` prints every provider's features in four honest states:
`impl` (built and checked), `gap` (not built), `n/a` (the provider lacks the API
it needs) and `off` (policy). A refused feature says whose gap it is
(`refused_because`); an `upstream_absent` one names an `upstream_watch`, the
provider API it waits on as last reviewed. The nightly's `live` job probes each
new release for it (`scripts/ci/provider_api_watch.py`) and stays red with a
"Provider watch" annotation, emailed by the same Sauron job, until someone builds
the feature or records the new API as reviewed. A watch with no probe is not
allowed without `unwatched_because`.

- A check needs a real model only for the provider's side of the wire: its auth
  and endpoint, and what its real responses write (the census). Everything
  Longhouse does with a provider is proven against the scripted model
  (`control-plane/docs/specs/provider-proof-distill.md`).
- Report provider work in two milestones: implementation (code and focused tests)
  and dogfood (real Shadow, Helm and Console receipts). Live proof does not block
  product code unless the deliverable claims certification.
- Verifier and subject never import each other (`server/zerg/qa/**` vs the rest of
  `server/zerg/`) except edges in `scripts/ci/verifier-boundary.allow`, a list that
  only shrinks (`make validate-verifier-boundary`).
