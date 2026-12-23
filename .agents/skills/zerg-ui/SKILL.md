---
name: zerg-ui
description: Look at a rendered frame of a Longhouse UI change (web fixture captures, iOS simulator shots, SwiftUI previews) and run simlab, the real-pipeline iOS recovery journeys, without a physical phone. Use for any UI change, screenshots, simulator or network-loss experiments, transcript jump bugs, scroll or overlay glitches, and visual regression.
---

# Look at it

A UI change is not done until you have looked at a rendered frame. Say what you saw in the
handoff, with the artifact path. When a change adds a served field, add it to the fixtures.

## Pick the render path

| You changed | Command |
|---|---|
| SwiftUI view and its states | `make ios-previews` (every `#Preview`, dark and light) |
| iOS screen in a fixed state | `make ios-ui-shot TEST=<Suite>/<test>` |
| iOS screen on real data | `scripts/ops/bench.sh run 'make sim-deploy SESSION=<id> && make sim-shot LABEL=<name>'` |
| iOS ingest and recovery | `make simlab-run` |
| iOS transcript jumping while content loads or streams | `make ios-transcript-stability`; add each jump found to `scripts/qa/ios-transcript-stability/scenarios.ts` |
| iOS chat opening on real data | `scripts/qa/ios_open_film.py --udid <sim> --session <id>` after `sim.sh deploy` |
| One web page or scene | `make ui-capture PAGE=<page> SCENE=<scene>` |
| Every web page and state | `make ui-gallery` |
| Anything that changes while a web session runs | `make session-replay` (`FAULTS=all`; `TAPE=<capture>` plays a real session) |
| The web page through a real provider turn | `make prove CELLS="web/omp/helm:tool"` |
| A sent message on the web | `make web-send-handoff`; add each new glitch to `scripts/qa/web-send-handoff.ts` |
| Every menu, popover and dialog | `make ui-sweep` |

A change that spans surfaces needs more than one: the simulator proves the data path, a
fixture proves layout. Dispatched iOS targets need a clean, pushed revision and download
their output to `artifacts/test-isolation/<id>/evidence/<target>/project/`.

## How to look

- Compare with the reference: provider terminal, design note, or the web version of the row.
- Words: truncation, number formatting, dates on the wrong day.
- Edges: anything over scrolling content needs its own bottom edge; right-aligned items need
  the same inset as their neighbors.
- Both themes, for anything with materials or secondary text.
- A blank PNG is a harness problem, not a pass.

## iOS

**Fixture shots.** Model the test on `SessionChatUITests.swift`: open a chat fixture through
`FixtureApp` (not `XCUIApplication().launch()`; tests share one app), wait for the element,
then `attachScreenshot(app, named:)`. Transcript text is exposed as `staticTexts`.

**Previews.** Add a `#Preview` in `*Previews.swift` inside the shell the view lives in (see
`SessionScreenPreview`). A bare view renders as a blank PNG.

**Transcript rows are HTML**, built from `web/src/embeds/ios-transcript/`. After a change run
`make generate-ios-transcript` and commit `transcript.html` with it. The reconciler keys each
item on its JSON, and each item is one root element, so badges and footers go inside it. If
`transcript-benchmark-status` still says `renders=1` after a send, the DOM never re-rendered;
look there before blaming a style.

**Simulators.** Record UDIDs and boot state first. Shut down and delete only simulators you
created, restore the others, and never start a second run while an older `xcodebuild` is alive.
A failed `xcodebuild` test can hang after printing its result; read the log, then kill it.

**Profiling.** Judge speed on a phone (`scripts/ops/phone.sh profile`), not in a Debug
simulator, and give before and after numbers from the same seeded run. Session open on the
phone is network-bound. `scripts/ops/ios_tour.sh` has the harness lessons in its header.
Keep builds free of compiler warnings: "nearly matches optional requirement" once meant a
WebKit delegate method was never called. Never tour David's own phone.

### simlab

Use it before asking anyone to reproduce delivery or reconnect problems on a phone.

```bash
make simlab-run SCENARIOS="interrupted-client-recovery client-network-recovery"
scripts/ops/bench.sh run 'python3 scripts/qa/simlab.py up --build && python3 scripts/qa/simlab.py run --deploy interrupted-client-recovery; python3 scripts/qa/simlab.py down'
```

- Pass `--build`: without it a stale engine can run and drop newer behavior silently.
- One job at a time. Read `summary.json` and open the PNGs; `artifacts/simlab/current` is
  overwritten by the next run.
- It proves neither background suspension, a cellular radio, push, Live Activities, nor real
  provider execution.

## Web

- Fixture scenes need nothing running. Scene names are in `scripts/ui/ui-capture.ts`; output
  goes to `artifacts/ui-capture/<timestamp>/`. Add new served fields to
  `scripts/ui-fixtures/*.ts`.
- Options: `VIEWPORT=mobile` or `2000x1200`, `CSS_VARIANT=<name>`, `ALL=1` (needs
  `make dev-demo`).
- `PROBE='.a,.b'` writes each selector's box and computed styles, which shows an overridden
  rule.
- `WHEEL_MAP=1` maps which scroller each cell moves. Dead cells beside a scroller are the bug:
  make it span the pane and center the column with padding.
- Visual regression: `SKIP_LLM=1 make qa-visual-compare`; `make qa-ui-baseline-update` accepts.
- Open the live site with `?utm_source=qa` (`ci` in CI) so the visit stays out of public
  funnel counts.
