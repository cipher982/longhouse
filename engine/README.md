# engine

The Rust Machine Agent. It builds two binaries: `longhouse-engine`
(`src/main.rs`: discovers provider transcripts, ships them from per-source
storage-v2 cursors with retry, heartbeats, runs the control channel) and the
native `longhouse` CLI (`src/longhouse.rs`: auth, local health, machine repair
and scope, uninstall, and managed provider launches such as `longhouse codex`).
Where it sits in the system: [`ARCHITECTURE.md`](../ARCHITECTURE.md).

- `src/daemon/mod.rs` holds `run`: setup, the `DaemonState` it builds, and one
  `select!` that dispatches each ready event to a `DaemonState::on_*` handler in
  a sibling module.
- Provider modules are named by provider (`codex_*`, `claude_*`, `cursor_*`,
  `opencode_*`, `pi_*`, `omp_*`, `antigravity_*`); `managed_*` is the
  provider-neutral managed-session layer. Grok Build has no modules of its own:
  it writes Cursor's store format, so `cursor_store.rs` reads both.
- `src/managed_phase_contract.rs`, `src/managed_identity_contract.rs` and
  `src/*.generated.json` are generated; never edit them (ARCHITECTURE.md,
  "Generated files").
- `~/.longhouse/agent/engine-status.json` is the local projection that
  `longhouse local-health` and the Desktop App read; the full machine evidence
  goes to the Runtime Host in the heartbeat, never to this file.

- `longhouse local-health` degrades with `runtime_events_backlogged` when an
  observed runtime event is at least 60 s old; Sauron (outside this repo) polls
  `GET /api/agents/machines/health` once a minute and alerts at the same age.

Behavior (timings, budgets, ownership rules) is documented next to the code that
implements it. Steady-state cost is measured nightly by the perf lane
(`scripts/ci/perf-soak.py`).

Test: `make test-engine`. Install locally: `make install-engine`.
