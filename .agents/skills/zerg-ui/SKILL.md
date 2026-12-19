---
name: zerg-ui
description: Look at a rendered frame of a Longhouse UI change (web fixture captures, iOS simulator shots, SwiftUI previews) and run simlab, the real-pipeline iOS recovery journeys, without a physical phone. Use for any UI change, screenshots, simulator or network-loss experiments, transcript jump bugs, scroll or overlay glitches, and visual regression.
---

# Look at it

A UI change is not done until you have looked at a rendered frame. Tests prove an
element exists, not that "fable 5 1" should read "fable 5.1", that a banner has no
bottom edge over scrolling text, or that a preview rendered blank. `Read` a PNG and
you see it. Say what you saw in the handoff, with the artifact path. When a change
adds a served field, add it to the fixtures so the captured frame shows it.

## Pick the render path

| You changed | Command | Runs on |
|---|---|---|
| SwiftUI view and its states | `make ios-previews` (every `#Preview`, dark and light) | wisp (dispatched) |
| iOS screen on real data | `make sim-deploy SESSION=<id>` then `make sim-shot LABEL=<name>` | bench |
| iOS screen in a fixed state | `make ios-ui-shot TEST=<Suite>/<test>` | wisp (dispatched) |
| iOS ingest and recovery | `make simlab-run`; `simlab.py up/run` on the bench to iterate | wisp (dispatched) |
| iOS transcript jumping while content loads or streams | `make ios-transcript-stability`. Contract and layers: header of `scripts/qa/ios-transcript-stability/scenarios.ts`. Add a scenario in `scripts/qa/ios-transcript-stability/scenarios.ts` for each jump found | here |
| iOS chat opening on real data (video, time to settle, jumps) | `scripts/qa/ios_open_film.py --udid <sim> --session <id>` after `sim.sh deploy` | bench |
| One web page or scene | `make ui-capture PAGE=<page> SCENE=<scene>` (PNG plus accessibility snapshot) | here |
| Every web page and state | `make ui-gallery` (contact sheet at desktop, wide and phone) | here |
| Anything that changes while a web session runs (rows, live line, dock) | `make session-replay` (`FAULTS=all`; `TAPE=<capture>` plays a real session). Then look at the PNGs it writes | here |
| The web page through a real provider's live turn, filmed | `make prove CELLS="web/omp/helm:tool"` (also `:thinking`, `:subagent`, other providers). Look at the `*-film.png` contact sheet, then single frames and `film.json` | cube-proof |
| A sent message on the web (optimistic row to transcript row) | `make web-send-handoff`. Add each new send glitch as a scenario in `scripts/qa/web-send-handoff.ts` with the host and session it came from | here |
| Every menu, popover and dialog | `make ui-sweep` (fails when an overlay lands off-screen, covered or clipped). A control that exists in only one session mode needs a fixture scene | here |

Look at more than one when the change spans surfaces: the simulator shot proves
the data path, the fixture shot proves layout at a known state.

Dispatched targets follow the rules in `zerg-testing` ("iOS lanes"). They download
the run's `artifacts/` tree to
`artifacts/test-isolation/<id>/evidence/<target>/project/`; paths below for those
targets exist only after that download.

## Simulator hygiene

Cleanup rules are in `zerg-testing` ("Proof-run cleanup"). For simulators:

- Record simulator UDIDs and boot state before launching. A simulator you created:
  `xcrun simctl shutdown <udid>`, then `xcrun simctl delete <udid>`, and confirm
  its window closed. Never delete a pre-existing simulator; restore its boot state
  and close only windows you opened. Do not quit Simulator or kill browsers
  globally.
- After an interruption, clean the exact process group first. Do not start a
  replacement while an older `xcodebuild` or app is alive.
- Before handoff, check process names and PIDs and `xcrun simctl list devices`.

## iOS

### simlab (autonomous recovery dogfood)

Use it before asking anyone to reproduce transcript-delivery or reconnect problems
on a phone.

```bash
make simlab-run                                    # dispatched, clean pushed revision
make simlab-run SCENARIOS="interrupted-client-recovery client-network-recovery"
make test-ios-helper                               # harness verdict, cleanup and TCP relay
scripts/ops/bench.sh run 'python3 scripts/qa/simlab.py up --build && python3 scripts/qa/simlab.py run --deploy interrupted-client-recovery; python3 scripts/qa/simlab.py down'
```

- Scenarios are hidden **Shadow** imports, not Console launches; do not use the
  Console session-creation API to register them. They need no physical phone,
  provider credentials or personal transcripts. Do not run two simlab jobs at
  once (shared `current` state and simulator).
- A verdict needs the final synthetic source reply in the server projection and
  a matching client-render acknowledgement; server-only progress cannot pass.
- `simlab up` without `--build` runs the newest binary across the `release` and
  `ci` cargo profiles, which may not match `HEAD`, and a stale engine drops newer
  behavior silently. Compare `longhouse-engine --version` with the commit under
  test, or use `up --build`, before believing a negative result.
- Read `artifacts/simlab/current/summary.json` (on the bench, under
  `/tmp/agents/bench/<job>/`; for a dispatched run, in the native CI artifact
  downloaded under the run's `artifacts/test-isolation/` directory).
  Open the PNGs; a render callback alone does not prove a usable layout. `current`
  is overwritten by the next run, so record conclusions in session notes, not raw
  logs.
- Keep one stable log capture; do not replace a failed follower with a sliding
  OSLog window. Never signal a PID only because an old state file names it.
- Limits: termination is not iOS background suspension, TCP loss is not a cellular
  radio, and synthetic Shadow history does not qualify real provider execution,
  Helm or Console steering, APNs or Live Activities.

### Simulator on real data

```bash
scripts/ops/bench.sh run 'make sim-deploy SESSION=<id> && make sim-shot LABEL=<name>'
```

Use the bench; the laptop only when the bench is unreachable, and say so. The shot
lands in `/tmp/agents/bench/<stamp>/` (on the laptop, `artifacts/sim/`). `SESSION`
is the Longhouse id (`GET /api/agents/sessions/<id>` returns it next to the
provider's id). The app opens at the tail, so a footer from an earlier reply is
above the fold, and nothing scrolls the simulator from the shell; use a fixture
shot for a frame you control.

### Fixture frame with a screenshot

`make ios-ui-shot TEST=SessionChatUITests/testTurnFooterRendersUnderTheProviderReply`.
Write the test like those in
`ios/Tests/LonghouseIOSUITests/SessionChatUITests.swift`: open a chat fixture
(`launchChatFixture` or a named fixture in
`ios/Sources/LonghouseApp/Fixtures/ChatUITestWorkspaceClient.swift`), wait for the
element, then `attachScreenshot(app, named:)`. Fixture tests share one launched
app, so open fixtures through `FixtureApp`, not `XCUIApplication().launch()`. The
merge gate drops these screenshots; `ios-ui-shot` keeps them. Transcript text is
exposed as `staticTexts` (query with `NSPredicate(format: "label CONTAINS %@", ...)`).

### SwiftUI previews

Add a `#Preview` in `*Previews.swift` for each new view, in dark and light when it
uses materials or secondary text. Put the view in the shell it lives in (a
`NavigationStack` with a scrolling body, as `SessionScreenPreview` and
`ProviderChromePreview` do in
`ios/Sources/LonghouseApp/Previews/SessionViewPreviews.swift`); a bare view over the
transparent harness canvas renders as a blank PNG with one divider.

### Transcript rows are HTML

The phone transcript is a `WKWebView` document built from
`web/src/embeds/ios-transcript/` (tested by `make test-frontend`).
`make generate-ios-transcript` rebuilds the checked-in
`ios/Resources/Transcript/transcript.html`; `make validate` fails when it is stale,
so rebuild and commit both together. The reconciler keys each item on
`JSON.stringify(item)` and each item is one root element: put a footer or badge
inside the item's root. The diagnostics line `transcript-benchmark-status` reports
`renders=`, `rows=` and `latest=`; `renders=1 rows=1` after a send means the DOM
never re-rendered, so look there before blaming a style.

### Phone, bench and profiling

- A real phone is for timing and device-only behavior (APNs, Live Activity,
  cellular). A locked phone takes `make phone-deploy` and refuses the launch.
  `scripts/ops/phone.sh` (`console`, `profile`) and `scripts/ops/sim.sh` list their
  commands in their headers. Testers use TestFlight (`zerg-ship`). Never tour
  David's own phone.
- `scripts/ops/bench.sh run <cmd>` runs on wisp and copies `$BENCH_OUT` to
  `/tmp/agents/bench/<stamp>/`.
- `simlab.py up --build --seed-corpus <dir>` ships a directory of real transcripts
  through a real Machine Agent into the scratch host, never David's instance. The
  corpus that lived on the bench was removed (personal transcripts, and the bench now
  runs CI) and not restored; a new one is needed before a realistic tour.
- `scripts/ops/ios_tour.sh` runs the read-only `testLiveDogfoodTour` under
  Instruments, for example `bench.sh run 'python3 scripts/qa/simlab.py up --build
  --seed-corpus ~/bench/corpus/home && scripts/ops/ios_tour.sh; python3
  scripts/qa/simlab.py down'`.
- Simulator Debug profiles find hotspots; judge speed on the phone. Every perf change
  carries a before/after number from the same seeded run: main-thread hang count and
  time, main-thread CPU, inclusive CPU of the touched functions. Simulator hangs are
  mostly not app code (about 5 s per tour sits in SwiftUI layout reflection, about
  10 ms on the phone), so reopen `SessionViewModel`/`SessionView` restructuring only
  with a device trace that shows hangs. Session open on the phone is network-bound
  (tail 417-705 ms, TimelineBuilder 7-8 ms, WebKit render 8-18 ms). Harness lessons
  are in the `ios_tour.sh` header.
- Keep `sim.sh` and `phone.sh` builds at zero compiler warnings (a "nearly matches
  optional requirement" warning once meant WebKit never called a delegate method;
  check with `otool -oV <app>/Longhouse.debug.dylib | grep <selector>`). For
  console noise, filter to `subsystem == "ai.longhouse.ios"` (`sim.sh logs`); most
  yellow and red lines are Apple frameworks.

## Web

Render before reasoning from CSS or a pasted screenshot:

```bash
make ui-capture PAGE=session-detail SCENE=session-detail-stress
make ui-capture PAGE=timeline SCENE=timeline-card-stress VIEWPORT=mobile
make ui-capture PAGE=session-detail SCENE=session-prose-idle VIEWPORT=2000x1200 CSS_VARIANT=terminal   # variants in scripts/ui/css-variants/
make ui-capture ALL=1         # demo data; needs `make dev-demo` (backend on :47300)
```

- Fixture scenes need nothing running (Vite is started and stopped for you) and
  answer API calls from Playwright routes; add new served fields to
  `scripts/ui-fixtures/*.ts`. Scene names are in `scripts/ui/ui-capture.ts`. Output
  goes to `artifacts/ui-capture/<timestamp>/`. The session context drawer is closed
  in captures.
- To measure instead of eyeball, add `PROBE='.a,.b'`: `<page>-probe.json` gives each
  selector's bounding box and key computed styles, which shows an overridden rule.
- `WHEEL_MAP=1` (with `VIEWPORT=1700x900` for the three-column session layout)
  writes `<page>-wheelmap.txt`, a letter per 40px cell naming the scroller a wheel
  event moved, `.` where nothing did. Dead cells beside a scroller (gutters, rails)
  are the bug; over a fixed header or composer they are intended. A scroller
  narrower than its pane leaves dead gutters: make it span the pane and center the
  column with padding.
- Visual regression (CI): `make qa-ui-baseline`, `make qa-ui-baseline-mobile`,
  `make qa-ui-baseline-update` to accept, `SKIP_LLM=1 make qa-visual-compare`.
- Public pages need no identity: use a disposable headless browser (`browser`
  skill). `make qa-remote-scene` writes a frame bundle for a separate vision agent
  to describe.
- Start checks of the live site at https://longhouse.ai/?utm_source=qa or
  https://longhouse.ai/?utm_source=ci in CI. For a direct entry on another page,
  add the same parameter to its URL. This keeps the visit and any signup out
  of public funnel counts even when the browser hides automation.

## How to look

- Compare the PNG with the reference (provider terminal, design note, web version
  of the row).
- Check the words: truncation, number formatting, dates on the wrong day, "done"
  with no time.
- Check edges: anything over scrolling content needs its own bottom edge;
  right-aligned items need the same inset as neighbors.
- Check both themes for anything with materials or secondary text.
- A blank or near-empty PNG is a harness problem, not a pass; fix the preview shell
  or fixture until the frame shows the thing.

## Gotchas

- The shell guard blocks `rm -rf` and `>` into repo paths: write outputs under
  `artifacts/` or `mktemp -d`, and use the Write tool for files.
- Output directories are gitignored; quote the path, do not commit PNGs.
