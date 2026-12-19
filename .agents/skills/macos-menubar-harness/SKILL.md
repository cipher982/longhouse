---
name: macos-menubar-harness
description: Iterate on the Longhouse macOS menu bar app (this Mac's control center) with a stable fixture, test and PNG loop on the wisp bench.
---

# Longhouse macOS Menu Bar Harness

Use this when working on Longhouse.app, the menu bar control center, or its shared SwiftUI panel.

## What the app is

Longhouse.app is the control center for **this Mac's** Longhouse install. It
answers: is this Mac connected and syncing, and if not, what fixes it? It does:

- onboarding: connect this Mac (sign-in in Terminal) and search the Mac's local
  agent history before or without an account;
- monitoring: one status line, uploads, history import;
- repair: one card naming what is wrong and the one button that fixes it.

It does **not** list sessions, show other machines or replace the web app. The
web tab already flags sessions that need the user (tab title, favicon, app
badge), and the Machines page covers other machines.

The rules live in code: `ControlCenterModel.make` in
`Sources/LonghouseMenuBarCore/ControlCenterModel.swift` is the whole
presentation policy (tones, copy, which engine reasons earn a card and which
button), and `ControlCenterTests.swift` pins it per fixture. The engine owns
health (`longhouse local-health --json`); the app only words it.

## Commands

`make menubar-harness` is a native target: from a developer machine it dispatches to
the wisp bench runner (a clean, pushed revision and an authenticated `gh`,
as in the `zerg-ui` skill) and copies the run's evidence back over ssh. These
five modes are all there is; `scripts/qa/menubar-harness.sh` refuses to run
outside the bench VM.

```bash
make menubar-harness MODE=test             # build + Swift tests (the default)
make menubar-harness MODE=render-fixtures  # every fixture to a PNG, dark and light
make menubar-harness MODE=render-trust-states
make menubar-harness MODE=smoke            # boot both app shells and run every action log-only
make menubar-harness MODE=xcuitest         # generate the Xcode wrapper and run macOS XCUITests
make test-install                          # installer smoke (use when changing install path, launchd wiring or menu bar packaging)
```

Renders are offscreen (the Snapshot product draws the panel into a bitmap). The
bench runner is a launch daemon outside wisp's logged-in GUI session, so apps it
starts cannot open windows: window captures there time out with the app owning
zero windows, and `xcuitest` builds the UI tests but cannot start them
("Failed to establish communication with the test runner"). The offscreen
render shows layout, copy and tone; the Liquid Glass material only shows in the
real app.

On an installed Mac (no window, works over ssh, never runs a provider CLI):

```bash
/Applications/Longhouse.app/Contents/MacOS/Longhouse --output /tmp/panel.png   # this Mac's panel, now
log show --last 1h --predicate 'subsystem == "ai.longhouse.desktop"' --info     # "Panel: <tone>: <title>" per change
```

## Artifacts

Each run writes `artifacts/menubar-harness/<run-id>/` inside the VM. The dispatcher
downloads the VM's `artifacts/` tree to
`artifacts/test-isolation/<id>/evidence/menubar-harness/project/` (CI keeps it one
day), so the files below are under `.../project/menubar-harness/<run-id>/`. Typical files:
- `<fixture>-dark.png` and `<fixture>-light.png` per fixture in
  `desktop/LonghouseMenuBarHarness/Fixtures/` (`healthy`, `importing-history`,
  `setup-required`, `not-running`, `disk-low`, `cant-reach-server`,
  `upload-blocked`, `offline`, `updating`, `unrecognized-reason`)
- `trust-never-loaded-dark.png`, `-light.png` (the panel when the status command fails)
- `window-smoke-actions.jsonl`, `menubar-smoke-actions.jsonl`
- `xcuitest.log`, `LonghouseMenuBarWindowHost.xcresult`

## Source Layout

```text
desktop/LonghouseMenuBarHarness/
  Fixtures/                       local-health readings, one per panel state
  Sources/LonghouseMenuBarCore/
    HealthSnapshot.swift          the part of local-health the app reads
    HealthSource.swift            runs `longhouse local-health --json` or reads a fixture
    ControlCenterModel.swift      reading -> what the panel and icon say (pure)
    StatusStore.swift             polls: 5 s while open or something is wrong, 30 s otherwise
    PanelActions.swift            connect, repair, details, logs, diagnostics, ...
    ControlCenterView.swift       the panel
    LocalHistory*.swift           local search of Claude Code and Codex history
  Sources/LonghouseMenuBarHarnessMenuBar/   Longhouse.app (status item + panel)
  Sources/LonghouseMenuBarHarnessApp/       the panel in a window, for smoke and XCUITest
  Sources/LonghouseMenuBarHarnessSnapshot/  offscreen PNG render of a fixture or one live reading
  XcodeHarness/                   generated-on-demand Xcode wrapper for XCUITest
```

## Rules

- Copy states what is true now ("Uploads up to date · last upload 12s ago"),
  never intent or filler. Name the server and the Mac; never say "native",
  "engine", "transport" or "projection" to the user.
- The icon carries a dot only when the user has something to do (attention or
  problem). Offline, a server update, a history import and a Mac that is not
  set up yet are not problems.
- At most one card, with at most one primary button. A reason the app has no
  words for falls back to "Longhouse needs attention" with the engine's own
  summary and Show details (Terminal running `longhouse local-health`).
- A failing status command is never shown as health: after one failure past
  90 s without a good reading the panel says it cannot read this Mac.
- The app makes no network requests; Open Longhouse hands the URL to the browser.
- Add a fixture and a `ControlCenterTests` case for every new state, render the
  fixtures and look at the full-frame PNGs before touching the installed app.
  "Rendered successfully" and image dimensions are not proof.
- Reinstall `Longhouse.app` only after the PNGs look right (`make dogfood-refresh HERE=1`
  for a working tree before it lands; plain `make dogfood-refresh` installs `origin/main`).
- Treat the Xcode wrapper as generated harness infrastructure; regenerate it via
  the script instead of hand-editing `.xcodeproj` files.
