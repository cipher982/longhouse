---
name: provider-fidelity
description: Work on whether a provider's transcript reaches the served timeline intact. Load for provider transcript normalization, reasoning or thinking blocks, commentary vs final answer, turn end, tool intent, transcript shape census, the provider parity matrix, or managed_providers.yml dispositions, and before proposing a new census, matrix or coverage tracker.
---

# Provider fidelity

Longhouse's promise is that a managed session shows what the provider's own
terminal showed. The instruments for checking that already exist. Look here
before building a census, a feature matrix or a coverage report.

**Current state is not in this file.** Run the command; read the owner.

## Where each question is answered

| Question | Look at |
|---|---|
| Which transcript signals does each provider give us, which do we ingest, which are served? | `make provider-parity` (`scripts/ops/provider_parity.py`); validated by `make validate-managed-provider-contracts` |
| Does provider X support operation Y (launch, steer, resume, a signal)? What is its disposition and canary? | `schemas/managed_providers.yml` (`transcript_signals`, `transcript_signal_surfaces`, per-operation `disposition`) |
| Did a provider update start writing a record shape nobody classified? | `scripts/qa/transcript_census.py` and the append-only catalog `schemas/transcript_shapes/` (one JSON per provider) |
| Is real usage on a host writing a shape the catalog does not classify? | `unrecognized_shapes` in `GET /api/agents/ingest-health` (`runtime-host/crates/longhouse-runtime/src/shape_canary.rs`, a port of the census shapers held to it by `schemas/transcript-shape-vectors.json`); the private Sauron job `longhouse-shape-canary` pages on it |
| How much of a provider's transcript content reaches the served timeline? | `make provider-fidelity-coverage` (`ARGS="--all-live"`), `make fidelity-coverage-gate`; metrics and incident in the header of `scripts/ops/managed_profiler/transcript_coverage.py` |
| Where does the engine keep or drop a transcript record (thinking, commentary, tool calls, turn end)? | `engine/src/pipeline/parser.rs` (`extract_assistant_events` and the per-provider extractors); signal cells in `managed_providers.yml` `transcript_signals` |
| Where does the live reply text stop compared with the terminal? | `make terminal-truth` (harness `server/zerg/qa/terminal_truth.py`; the CI lane's header, `.github/actions/terminal-truth/action.yml`, holds the contract). Rules in "Live reply text" below |
| How are tool calls tiered, translated and collapsed? | `config/tool-tiers.json`, `web/src/shared/session/model/timelineModel.ts` |

## How to work

1. Name the signal and the provider, then find its row in `make provider-parity`
   output. The three stages are upstream support, ingest and surface.
2. A change to what a provider supports is a change to
   `schemas/managed_providers.yml` first; generated contracts follow
   (`make validate-managed-provider-contracts`).
3. A new record shape is classified in `schemas/transcript_shapes/`, not
   silently skipped in the parser. Add the golden fixture the signal's
   `surface_proof` or `.facts.expected.json` names.
4. Prove a parser change with `make test-engine TEST=<filter>`, then
   `make provider-parity` for the stage it moves. Live provider proofs run on
   the bench, never a provider CLI on this Mac (`managed-provider-cli` says why).

## Mistakes already made

- A fresh agent proposed building a census and a feature matrix. Both exist
  (rows 1 and 3 above). Read the table before writing a plan.
- Treating "the parser skips it" as a bug in the parser. First check whether the
  signal is declared `upstream_absent` or `not_implemented` in
  `managed_providers.yml`; the disposition is the intended behavior.

## Rules that are easy to break

- **Signal contract.** `transcript_signals` per provider cover upstream support and
  ingest; `transcript_signal_surfaces` (provider-neutral) says whether catalogd, the
  API and Web/iOS render it (`implemented`, `not_implemented`, `internal_only`) and
  must cite a `surface_proof` file or an `owner_action`. Every provider with
  `turn.usage` implemented declares `native | derived | absent` per usage field.
  A signal `trigger` is load-bearing: a single-turn run never produces a recap,
  compaction, absorbed queue entry or interrupt; `none_reliable` means fixture only.
- **The catalog fingerprints the full nested discriminator path** (Claude
  `system.subtype`, `attachment.type`, `content[].type`; Codex `event_msg.payload.type`,
  `item_completed.item.type`, `response_item.payload.type`). A top-level fingerprint
  folds every Codex `event_msg` into one shape. The golden corpus must have no
  unclassified shape. Claude Code is a bun-compiled binary: `strings` finds signal
  literals, but literals over-approximate, so only a live transcript confirms.
- **Turn structure is measured, not guessed.** The model's stop signal is not the
  harness turn end (200 local Claude sessions: 6,405 `end_turn` messages against 6,189
  `system/turn_duration` records). Codex writes `phase: commentary | final_answer`;
  Claude, Pi and OMP carry it in the stop reason. Reasoning visibility is a harness
  choice (same model: text thinking under OMP, signature-only under Claude Code).
  Never infer phase from text, guess Claude `context_window` from a slug shared by
  200k and 1M variants, or render withheld reasoning as if it had text.
- **Delegation is its own fact family, not activity.** A hook carrying `agent_id` never
  writes parent presence (suppress, never retarget). `unknown` is the default;
  `none` means the registry was read and empty. Only an explicit registry replaces
  the head; expiry means unknown, never completed. Live membership is never inferred
  from lineage, archive timestamps or process existence. Cursor has no lineage key:
  never invent a child id. OMP `bg_N` handles are task ids, not session ids.
- **No per-page catalog read for facts.** Two extra list reads made catalogd's read
  lane reject requests; facts ride the coalesced session read.
- **When a check needs a real model.** Only when the thing proven lives on the
  provider's side of the wire (CLI auth, a release changing what it writes). Whether
  Longhouse launches, delivers input to, ships and serves a provider is proved with the
  real provider binary and a scripted model endpoint: Terminal Truth on every push,
  `make prove` for one cell. Whether a model obeys a steer is not Longhouse's concern.
  A provider with a server-side model loop (Cursor) has `not_measurable` harness cells.
  Verifier files (`server/zerg/qa/**`, `server/zerg/provider_contract/**`) and subject
  files go in separate commits (`scripts/ci/separation_of_duties.py`).

## Live reply text (Terminal Truth rules)

- Providers write their transcript or session file only at message, item or step end, so files are the durable
  record, never the live signal. Live text comes from each provider's stream (Codex bridge, Claude mod `turn.step`,
  Antigravity conversation DB, Pi/OMP/OpenCode events). Claude's `MessageDisplay` hook was rejected: registering it
  makes Claude's own TUI hold unterminated text until the block ends.
- Capture everything, collapse by default: reply, thinking, tool arguments and running tool output are all captured
  at the engine and host; what a client shows is a presentation choice. Do not drop a signal because a view does not
  show it yet.
- A terminal mirror (relaying PTY bytes to xterm.js) was tried and parked: a PTY has one size, so a phone-width resize
  resizes the owner's terminal; 165 columns at 390 px is unreadable or cut off; a late joiner after an alternate
  screen sees a blank screen. Terminal capture has one job, the reference screen inside the harness. No screen
  recording or OCR.
- Provider limits (say "not live for this provider", do not show a late item as live): Claude tool output while
  running, Antigravity foreground command output, Claude Helm subagent text, Antigravity Console thinking, OpenCode
  subagent text, Codex Console subagent text. `--forward-subagent-text` on Claude Console was tried and reverted:
  child messages still arrive whole at the child's end.
- Cursor cannot use the scripted model (its model loop is server-side), so it is not in the Terminal Truth cells.
- Harness checks itself with `make terminal-truth-selfcheck` (a fake TUI with a redrawn spinner; a stub lane that
  serves everything at stream end must be reported late). The state lane reads an idle baseline first
  (`observer_dirty`) and reports `observer_blind`, never "absent", if it never read the workspace.
- A first harness version read only the first listed session and wrongly called the live lane dead: Helm creates a
  managed session beside the file-discovered one, so every lane reads every session of the cell.
