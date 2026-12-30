// Each scenario plays one kind of content change against the transcript and
// reports numbers. A check fails the run when its value is over its budget.
//
// The contract these scenarios hold (iOS transcript stability):
//  1. The row being read does not move unless the reader moved it or sent a
//     message (which goes to the bottom). Any content change (stream token,
//     tool output, image, older history, grouping, keyboard, control card
//     resize) leaves the anchor row within 1 pt; above 2 pt is a failure.
//  2. Pinned stays pinned: after every render call returns, no sampled frame
//     shows a gap above 2 pt between the last row and the viewport bottom.
//  3. Open is calm: no reflow after first paint except appending at the live
//     edge, and the final position is the tail.
//  4. Updates keep UI state: open disclosures, horizontal scroll in code blocks
//     and tables, text selection, and row DOM identity above the changed
//     region (so images are not re-decoded). See ui_state_survives_update.
//  5. Nothing is drawn while the page moves (finger, momentum, bounce,
//     scroll-to-top): `scrollY` trails the real offset then, so a correction
//     would move the reader. Native holds payloads until it rests.
//  6. Work is one row from its first step (stackSteps.ts); nothing folds or
//     unfolds around the reader.
//  7. One JS owner of scroll position (scroll.ts); media boxes are reserved so
//     images never change height on load.
//  8. Update cost p95 at 20 Hz streaming <= 16.7 ms (advisory, stream_update_cost).
// A passing screenshot is never the only proof. These scenarios run the shipped
// transcript.html in Playwright WebKit at 390x640 with a per-frame sampler.
// Layers: this is L1 (same engine family as WKWebView, not the same version);
// L2 is WebTranscriptViewportLockTests (the simulator's own WebKit, drift read
// from the native scroll view); L3 is StabilityTourUITests on seeded real data;
// L4 is a vision model reading frames, and a repeating finding becomes a metric
// here. L1 alone missed the iOS 27 double correction, hence L2.
//
// Baseline that justified the keyed in-place reconcile (old whole-innerHTML
// renderer, 2026-11-08): late images above with no declared size drifted the
// anchor 523 pt; a tool row below the fold receiving 40 lines drifted 606 pt;
// pinned late images left a 298 pt gap for a frame; code scroll, selection and
// row identity were all lost across an unrelated update; stream update p95 was
// 21 ms at 120 rows (now 7-9 ms). The negative controls (declared-size images,
// append while scrolled up) passed on the old renderer, so the harness
// discriminates.
//
// Known gaps: an anchor row straddling the top edge that itself grows pushes
// rows below it (the anchor is the topmost visible row); attached thumbs have
// no reserved box; anchors are picked only 150-450 pt from the top. Inside an
// open work row the anchor is the innermost keyed row at the top edge: a call
// above the reader changing height moved the reader 585 pt before
// (reflow_inside_open_work).
// Cleanup: the harness closes its browsers and contexts in `finally`.
import { assistantItem, conversation, streamingBody, toolItem, userItem, type Frame, type Harness, type Item } from "./lib.ts";

export interface Check {
  name: string;
  value: number;
  budget: number;
  unit: string;
  pass: boolean;
  /** Advisory checks are reported but never fail the run. */
  advisory?: boolean;
}

export interface Scenario {
  name: string;
  about: string;
  run(h: Harness): Promise<Check[]>;
}

const le = (name: string, value: number, budget: number, unit: string, advisory = false): Check => ({
  name,
  value: Math.round(value * 100) / 100,
  budget,
  unit,
  pass: value <= budget,
  advisory,
});

/**
 * Largest movement of the anchor row that the reader did not cause: where it
 * is minus where it started minus what they dragged. Infinity when it vanished.
 */
export function drift(frames: Frame[], top0: number): number {
  let worst = 0;
  for (const frame of frames) {
    if (frame.top === null) return Infinity;
    worst = Math.max(worst, Math.abs(frame.top - (top0 - frame.user)));
  }
  return worst;
}

export const maxGap = (frames: Frame[]): number => frames.reduce((worst, f) => Math.max(worst, Math.abs(f.gap)), 0);

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

function withLastAssistantBody(items: Item[], body: string): Item[] {
  const copy = items.map((item) => ({ ...item }));
  for (let i = copy.length - 1; i >= 0; i--) {
    if (copy[i].role === "assistant") {
      copy[i].body = `TOK_STREAM\n\n${body}`;
      break;
    }
  }
  return copy;
}

/** Calls sit inside their work row; open every one, so the calls are on the page. */
async function openWork(h: { page: { evaluate(fn: () => void): Promise<void> }; settle(frames: number): Promise<unknown> }) {
  await h.page.evaluate(() => {
    for (const d of document.querySelectorAll("details.steps")) (d as HTMLDetailsElement).open = true;
  });
  await h.settle(2);
}

export const scenarios: Scenario[] = [
  {
    name: "stream_scrolled_up",
    about: "Reader is 2500 px up; the live message streams in at the bottom. The row they read must not move.",
    async run(h) {
      const base = conversation(30);
      await h.render(base, true);
      await h.scrollAway(2500);
      const token = await h.pickAnchor();
      const top0 = (await h.snap(token)).top!;
      await h.startSampling(token);
      for (let step = 0; step < 14; step++) {
        await h.render(withLastAssistantBody(base, streamingBody(step)), false);
        await h.settle(2);
      }
      const frames = await h.stopSampling();
      return [le("anchor drift", drift(frames, top0), 1, "pt")];
    },
  },
  {
    name: "stream_pinned",
    about: "Pinned at the bottom while the last message streams (code fence, list, table). The last line stays at the bottom edge every frame.",
    async run(h) {
      const base = conversation(30);
      await h.render(base, true);
      await h.settle(3);
      await h.startSampling("TOK_STREAM");
      for (let step = 0; step < 14; step++) {
        await h.render(withLastAssistantBody(base, streamingBody(step)), true);
        await h.settle(1);
      }
      await h.settle(3);
      return [le("max gap from bottom", maxGap(await h.stopSampling()), 1, "pt")];
    },
  },
  {
    name: "late_images_above_nodims",
    about: "Reader drags toward older messages through rows with images of undeclared size; images load above the row they read. That row must not move.",
    async run(h) {
      await h.render(conversation(30, { mediaEvery: 2, media: "nodims" }), true);
      await h.scrollAway(3400);
      const token = await h.pickAnchor();
      const top0 = (await h.snap(token)).top!;
      await h.startSampling(token);
      for (let step = 0; step < 24; step++) {
        await h.dragBy(-90);
        await sleep(110);
      }
      await sleep(600);
      return [le("anchor drift", drift(await h.stopSampling(), top0), 1, "pt")];
    },
  },
  {
    name: "late_images_above_dims",
    about: "Same drag with the server's width and height declared (the good case).",
    async run(h) {
      await h.render(conversation(30, { mediaEvery: 2, media: "dims" }), true);
      await h.scrollAway(3400);
      const token = await h.pickAnchor();
      const top0 = (await h.snap(token)).top!;
      await h.startSampling(token);
      for (let step = 0; step < 24; step++) {
        await h.dragBy(-90);
        await sleep(110);
      }
      await sleep(600);
      return [le("anchor drift", drift(await h.stopSampling(), top0), 1, "pt")];
    },
  },
  {
    name: "late_images_pinned",
    about: "Pinned at the bottom while images in the last rows load. The reader stays at the bottom.",
    async run(h) {
      const items = conversation(30);
      for (const i of [26, 27, 28, 29]) items[i * 2 + 1] = assistantItem(i, { media: "nodims" });
      await h.startSampling("TOK_A29");
      await h.render(items, true);
      await sleep(1800);
      return [le("max gap from bottom", maxGap(await h.stopSampling()), 1, "pt")];
    },
  },
  {
    name: "prepend_older_history",
    about: "Reader is 120 px from the top of the loaded tail; 50 older exchanges arrive above. Their row must not move.",
    async run(h) {
      await h.render(conversation(50, { from: 50 }), true);
      await h.scrollAway(120);
      const token = await h.pickAnchor();
      const top0 = (await h.snap(token)).top!;
      await h.startSampling(token);
      await h.render(conversation(100), false);
      await h.settle(4);
      const frames = await h.stopSampling();
      return [le("anchor drift", drift(frames, top0), 1, "pt")];
    },
  },
  {
    name: "prepend_while_pinned",
    about: "Pinned at the bottom when older history arrives above (open sequence). The reader stays at the bottom.",
    async run(h) {
      await h.render(conversation(20, { from: 40 }), true);
      await h.settle(3);
      await h.startSampling("TOK_A59");
      await h.render(conversation(60), true);
      await h.settle(4);
      return [le("max gap from bottom", maxGap(await h.stopSampling()), 1, "pt")];
    },
  },
  {
    name: "open_tool_receives_output",
    about: "A tool row the reader opened receives its output while they read below it. The row they read must not move.",
    async run(h) {
      const build = (state: "running" | "done"): Item[] => {
        const out: Item[] = [];
        for (let i = 0; i < 30; i++) {
          out.push(userItem(i), assistantItem(i, { code: false, paragraphs: 1 }));
          if (i === 4) out.push(toolItem(4, state, 40));
        }
        return out;
      };
      await h.render(build("running"), true);
      await openWork(h);
      await h.page.evaluate(() => {
        for (const d of document.querySelectorAll("details.tool")) (d as HTMLDetailsElement).open = true;
      });
      await h.settle(2);
      // Scroll so the open tool is above the viewport and rows after it are read.
      const toolBottom = await h.page.evaluate(() => {
        const d = document.querySelector("details.tool")!;
        return d.getBoundingClientRect().bottom + window.scrollY;
      });
      await h.scrollAway(toolBottom + 40);
      const token = await h.pickAnchor();
      const top0 = (await h.snap(token)).top!;
      await h.startSampling(token);
      await h.render(build("done"), false);
      await h.settle(3);
      const frames = await h.stopSampling();
      return [le("anchor drift", drift(frames, top0), 1, "pt")];
    },
  },
  {
    name: "ui_state_survives_update",
    about: "Scrolled code block, open disclosure, text selection and untouched row nodes survive an unrelated update.",
    async run(h) {
      const build = (extra: number): Item[] => {
        const out: Item[] = [];
        for (let i = 0; i < 8; i++) {
          out.push(userItem(i), assistantItem(i, { paragraphs: 1 }));
          if (i === 2) out.push(toolItem(2, "done", 10));
        }
        for (let k = 0; k < extra; k++) out.push(assistantItem(100 + k, { paragraphs: 1 }));
        return out;
      };
      await h.render(build(0), false);
      await h.scrollAway(0);
      await openWork(h);
      await h.page.evaluate(() => {
        const root = document.getElementById("root")!;
        const pre = root.querySelector("pre") as HTMLElement;
        pre.scrollLeft = 120;
        (root.querySelector("details.tool") as HTMLDetailsElement).open = true;
        const para = root.querySelector(".message-content p")!;
        const range = document.createRange();
        range.selectNodeContents(para);
        getSelection()!.removeAllRanges();
        getSelection()!.addRange(range);
        (window as any).__mark = {
          selection: getSelection()!.toString(),
          row: root.children[0],
        };
        (root.children[0] as any).__mark = true;
      });
      await h.render(build(1), false);
      await h.settle(2);
      const result = await h.page.evaluate(() => {
        const root = document.getElementById("root")!;
        return {
          scrollLeft: (root.querySelector("pre") as HTMLElement).scrollLeft,
          open: (root.querySelector("details.tool") as HTMLDetailsElement).open,
          selection: getSelection()!.toString() === (window as any).__mark.selection && getSelection()!.toString().length > 0,
          identity: (root.children[0] as any).__mark === true,
        };
      });
      const lost = (ok: boolean) => (ok ? 0 : 1);
      return [
        le("code block scroll lost", lost(result.scrollLeft === 120), 0, "bool"),
        le("open disclosure lost", lost(result.open), 0, "bool"),
        le("selection lost", lost(result.selection), 0, "bool"),
        le("row node replaced", lost(result.identity), 0, "bool"),
      ];
    },
  },
  {
    name: "keyboard_resize_pinned",
    about: "The viewport shrinks (keyboard) and grows back while pinned. The last line stays at the bottom edge.",
    async run(h) {
      await h.render(conversation(30), true);
      await h.settle(3);
      await h.startSampling("TOK_A29");
      await h.page.setViewportSize({ width: 390, height: 330 });
      await h.settle(4);
      const during = (await h.snap("TOK_A29")).gap;
      await h.page.setViewportSize({ width: 390, height: 640 });
      await h.settle(4);
      const frames = await h.stopSampling();
      return [le("gap with keyboard up", Math.abs(during), 1, "pt"), le("max gap, whole sequence (settled frames)", maxGap(frames.slice(-3)), 1, "pt")];
    },
  },
  {
    name: "expand_row_in_view",
    about: "Reader expands a collapsed message in view. The row's top does not move; it grows downward.",
    async run(h) {
      const items = conversation(10);
      items[7] = { ...items[7], collapsed: true, fullBody: `${items[7].body}\n\n${"More text that was cut. ".repeat(80)}` };
      await h.render(items, true);
      await h.scrollAway(0);
      await h.page.evaluate(() => {
        const button = document.querySelector("[data-expand-index]") as HTMLElement;
        button.scrollIntoView({ block: "center" });
      });
      await h.settle(2);
      const token = await h.page.evaluate(() => {
        const button = document.querySelector("[data-expand-index]")!;
        return button.closest("#root > *")!.textContent!.match(/TOK_A\d+/)![0];
      });
      const top0 = (await h.snap(token)).top!;
      await h.startSampling(token);
      await h.page.evaluate(() => (document.querySelector("[data-expand-index]") as HTMLElement).click());
      await h.settle(3);
      return [le("row top drift", drift(await h.stopSampling(), top0), 1, "pt")];
    },
  },
  {
    name: "stream_while_dragging",
    about: "The reader drags toward older messages while the live message streams at 20 Hz. The row they read moves only with their finger.",
    async run(h) {
      const base = conversation(40, { mediaEvery: 3, media: "dims" });
      await h.render(base, true);
      await h.scrollAway(4200);
      const token = await h.pickAnchor();
      const top0 = (await h.snap(token)).top!;
      await h.startSampling(token);
      for (let step = 0; step < 40; step++) {
        await h.dragBy(-35);
        await h.render(withLastAssistantBody(base, streamingBody(step)), false);
        await sleep(50);
      }
      await h.settle(3);
      return [le("anchor drift", drift(await h.stopSampling(), top0), 1, "pt")];
    },
  },
  {
    name: "burst_updates_one_frame",
    about: "Five renders land in one frame (a catch-up after the app resumes). Pinned stays pinned; a reader stays put.",
    async run(h) {
      const base = conversation(30);
      await h.render(base, true);
      await h.settle(2);
      await h.startSampling("TOK_STREAM");
      for (let step = 0; step < 5; step++) await h.render(withLastAssistantBody(base, streamingBody(step * 2)), true);
      await h.settle(3);
      const pinnedGap = maxGap(await h.stopSampling());
      await h.scrollAway(2600);
      const token = await h.pickAnchor();
      const top0 = (await h.snap(token)).top!;
      await h.startSampling(token);
      for (let step = 0; step < 5; step++) await h.render(withLastAssistantBody(base, streamingBody(step * 2 + 1)), false);
      await h.settle(3);
      return [le("pinned gap", pinnedGap, 1, "pt"), le("reader anchor drift", drift(await h.stopSampling(), top0), 1, "pt")];
    },
  },
  {
    name: "error_banner_while_reading",
    about: "A refresh-failed banner appears above the transcript while the reader is mid-history. Their row must not move.",
    async run(h) {
      const base = conversation(30);
      await h.render(base, true);
      await h.scrollAway(2600);
      const token = await h.pickAnchor();
      const top0 = (await h.snap(token)).top!;
      await h.startSampling(token);
      await h.render(base, false, "Refresh failed: the server did not answer");
      await h.settle(3);
      const shown = await h.page.evaluate(() => !!document.querySelector("#root > .error"));
      await h.render(base, false, null);
      await h.settle(3);
      return [le("anchor drift", drift(await h.stopSampling(), top0), 1, "pt"), le("banner missing", shown ? 0 : 1, 0, "bool")];
    },
  },
  {
    name: "width_change_reading",
    about: "The viewport widens (rotation, split view) and text reflows. The row at the top of the screen stays at the top.",
    async run(h) {
      await h.render(conversation(30), true);
      await h.scrollAway(2600);
      // The topmost visible row is the page's anchor; rows below it move when it reflows.
      const token = await h.pickTopAnchor();
      const top0 = (await h.snap(token)).top!;
      await h.startSampling(token);
      await h.page.setViewportSize({ width: 844, height: 390 });
      await h.settle(4);
      await h.page.setViewportSize({ width: 390, height: 640 });
      await h.settle(4);
      return [le("anchor drift", drift(await h.stopSampling(), top0), 1.5, "pt")];
    },
  },
  {
    name: "lite_body_arrives_above",
    about: "A cut tool row above the reader gets its full body (a re-render with the open row's output grown). The reader's row stays put.",
    async run(h) {
      const build = (lines: number): Item[] => {
        const out: Item[] = [];
        for (let i = 0; i < 25; i++) {
          out.push(userItem(i), assistantItem(i, { code: false, paragraphs: 1 }));
          if (i === 3) out.push({ ...toolItem(3, "done", lines), bodyCursors: ["c1"], bodyState: lines > 3 ? null : "preview" });
        }
        return out;
      };
      await h.render(build(3), true);
      await openWork(h);
      await h.page.evaluate(() => ((document.querySelector("details.tool") as HTMLDetailsElement).open = true));
      await h.settle(2);
      const bottom = await h.page.evaluate(() => document.querySelector("details.tool")!.getBoundingClientRect().bottom + scrollY);
      await h.scrollAway(bottom + 60);
      const token = await h.pickAnchor();
      const top0 = (await h.snap(token)).top!;
      await h.startSampling(token);
      await h.render(build(60), false);
      await h.settle(3);
      return [le("anchor drift", drift(await h.stopSampling(), top0), 1, "pt")];
    },
  },
  {
    name: "reflow_above_reader",
    about: "A long row above the reader is rewritten to one line (the web's reflow fault: a 229 px row folded). The row they read must not move.",
    async run(h) {
      const build = (folded: boolean): Item[] =>
        conversation(30).map((item) => (item.id === "a6" && folded ? { ...item, body: "TOK_A6 Folded to one line." } : item));
      await h.render(build(false), true);
      const below = await h.page.evaluate(() => {
        const row = [...document.getElementById("root")!.children].find((e) => e.textContent!.includes("TOK_A6"))!;
        return row.getBoundingClientRect().bottom + scrollY;
      });
      await h.scrollAway(below + 400);
      const token = await h.pickAnchor();
      const top0 = (await h.snap(token)).top!;
      await h.startSampling(token);
      await h.render(build(true), false);
      await h.settle(3);
      return [le("anchor drift", drift(await h.stopSampling(), top0), 1, "pt")];
    },
  },
  {
    name: "reflow_inside_open_work",
    about:
      "The reader is inside an open work row of 20 calls, reading call 12; call 4 above it, in the same row, has its 40-line output cut to one line. Call 12 must not move.",
    async run(h) {
      const build = (cut: boolean): Item[] => {
        const out: Item[] = [userItem(0), assistantItem(0)];
        for (let k = 1; k <= 20; k++) out.push(toolItem(k, "done", k === 4 ? (cut ? 1 : 40) : 3));
        return [...out, ...conversation(10, { from: 1 })];
      };
      await h.render(build(false), true);
      await openWork(h);
      await h.page.evaluate(() => {
        for (const d of document.querySelectorAll("details.tool")) (d as HTMLDetailsElement).open = true;
      });
      await h.settle(2);
      // The innermost element naming the call: the row a reader inside the work row reads.
      const callTop = () =>
        h.page.evaluate(() => {
          const calls = [...document.querySelectorAll("details.tool")].filter((d) => d.textContent!.includes("TOK_T12 "));
          const call = calls[calls.length - 1];
          return call ? call.getBoundingClientRect().top : null;
        });
      const docTop = await h.page.evaluate(() => {
        const calls = [...document.querySelectorAll("details.tool")].filter((d) => d.textContent!.includes("TOK_T12 "));
        return calls[calls.length - 1].getBoundingClientRect().top + scrollY;
      });
      await h.scrollAway(docTop - 200);
      const top0 = (await callTop())!;
      await h.render(build(true), false);
      await h.settle(3);
      const top1 = await callTop();
      return [le("call 12 drift", top1 === null ? Infinity : Math.abs(top1 - top0), 1, "pt")];
    },
  },
  {
    name: "stream_update_cost",
    about:
      "Synchronous cost of one update (decode, DOM, forced layout) on a 120-row transcript. Advisory: machine-dependent, and paint is excluded because headless WebKit paces frames at 130-400 ms even for an empty page.",
    async run(h) {
      const base = conversation(60);
      await h.render(base, true);
      const costs: number[] = [];
      for (let step = 0; step < 40; step++) {
        const items = withLastAssistantBody(base, streamingBody(step));
        const b64 = Buffer.from(JSON.stringify({ errorMessage: null, items })).toString("base64");
        costs.push(
          await h.page.evaluate(
            ([b, q]) => {
              const t0 = performance.now();
              (window as any).renderTranscript(b, true, q, "x");
              document.body.offsetHeight;
              return performance.now() - t0;
            },
            [b64, 10_000 + step] as const,
          ),
        );
        await sleep(30);
      }
      costs.sort((a, b) => a - b);
      return [le("p95 sync update", costs[Math.floor(costs.length * 0.95)], 16.7, "ms", true)];
    },
  },
  {
    name: "return_after_reply_cached_then_fresh",
    about:
      "Reader sends a message, leaves, and returns: cached snapshot paints first with only the sent message, then the fresh tail arrives with tool steps and a long reply. Must land on the sent message at ~12 pt from top instead of jumping to the bottom.",
    async run(h) {
      const ev = (id: number, role: string, sec: number, extra: Record<string, unknown> = {}) => ({
        kind: "event",
        session_id: "s-return",
        timestamp: new Date(Date.parse("2026-12-21T15:00:00Z") + sec * 1000).toISOString(),
        event: {
          id,
          role,
          timestamp: new Date(Date.parse("2026-12-21T15:00:00Z") + sec * 1000).toISOString(),
          in_active_context: true,
          content_text: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          ...extra,
        },
      });
      const history: Record<string, unknown>[] = [];
      for (let i = 0; i < 12; i++) {
        history.push(ev(i * 2 + 1, "user", i * 10, { content_text: `Earlier prompt ${i}` }));
        history.push(ev(i * 2 + 2, "assistant", i * 10 + 5, { content_text: `Earlier reply ${i}. Enough text to scroll off screen.` }));
      }
      const sent = ev(100, "user", 200, { content_text: "SENT_RETURN_TOKEN explain the root cause." });
      const firstView = [...history, sent];
      const m1 = await h.renderProjection(firstView, true, {
        sessionKey: "s-return",
        reset: true,
        memory: null,
        initialUnread: false,
        isRunning: false,
      });
      await h.settle(2);

      // Reopen on the cached snapshot (no reply yet): must stay armed.
      const mCached = await h.renderProjection(firstView, true, {
        sessionKey: "s-return",
        reset: true,
        memory: m1.reading_memory,
        initialUnread: false,
        isRunning: false,
      });
      await h.settle(2);

      // Fresh tail lands with 4 tool steps (collapsed) + long final answer.
      const replyText = Array.from(
        { length: 28 },
        (_, i) => `Paragraph ${i + 1}: detailed analysis of the scroll return rule.`,
      ).join("\n\n");
      const freshTail = [
        ...firstView,
        ev(101, "assistant", 205, { tool_name: "Bash", tool_call_id: "c1", tool_call_state: "completed", tool_input_json: { command: "git log -n 5" } }),
        ev(102, "tool", 206, { tool_call_id: "c1", tool_output_text: "ok", tool_call_state: "completed" }),
        ev(103, "assistant", 207, { tool_name: "Bash", tool_call_id: "c2", tool_call_state: "completed", tool_input_json: { command: "bun test" } }),
        ev(104, "tool", 208, { tool_call_id: "c2", tool_output_text: "ok", tool_call_state: "completed" }),
        ev(105, "assistant", 215, { content_text: replyText, message_phase: "final_answer" }),
      ];
      const mFresh = await h.renderProjection(freshTail, true);
      await h.settle(3);
      const sentTop = await h.page.evaluate(() => {
        const el = [...document.querySelectorAll(".row.message.user")].find((n) => n.textContent?.includes("SENT_RETURN_TOKEN"));
        return el ? el.getBoundingClientRect().top : null;
      });
      return [
        le("cached wait stayed armed (0=yes)", mCached.reading_memory === null ? 0 : 1, 0, "bool"),
        le("fresh render unpinned (0=yes)", mFresh.stick_to_bottom ? 1 : 0, 0, "bool"),
        le("sent message offset from top", sentTop === null ? 9999 : Math.abs(sentTop - 12), 2, "pt"),
      ];
    },
  },
  {
    name: "return_after_long_commentary_and_tools",
    about:
      "When commentary and work push the final_answer past the context band, returning lands at the top of final_answer instead of commentary or bottom.",
    async run(h) {
      const ev = (id: number, role: string, sec: number, extra: Record<string, unknown> = {}) => ({
        kind: "event",
        session_id: "s-final",
        timestamp: new Date(Date.parse("2026-12-21T16:00:00Z") + sec * 1000).toISOString(),
        event: {
          id,
          role,
          timestamp: new Date(Date.parse("2026-12-21T16:00:00Z") + sec * 1000).toISOString(),
          in_active_context: true,
          content_text: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          ...extra,
        },
      });
      const prompt = ev(1, "user", 1, { content_text: "Audit the whole subsystem." });
      const m1 = await h.renderProjection([prompt], true, {
        sessionKey: "s-final",
        reset: true,
        memory: null,
        initialUnread: false,
        isRunning: false,
      });
      const longCommentary = Array.from(
        { length: 20 },
        (_, i) => `Commentary ${i + 1}: checking module ${i + 1} for scroll ownership.`,
      ).join("\n\n");
      const longFinal = Array.from(
        { length: 28 },
        (_, i) => `Final paragraph ${i + 1}: the shared model now drives both clients.`,
      ).join("\n\n");
      const m2 = await h.renderProjection(
        [
          prompt,
          ev(2, "assistant", 5, { content_text: longCommentary, message_phase: "commentary" }),
          ev(3, "assistant", 6, { tool_name: "Bash", tool_call_id: "f1", tool_call_state: "completed", tool_input_json: { command: "make check" } }),
          ev(4, "tool", 7, { tool_call_id: "f1", tool_output_text: "ok", tool_call_state: "completed" }),
          ev(5, "assistant", 15, { content_text: `FINAL_ANSWER_TOKEN\n\n${longFinal}`, message_phase: "final_answer" }),
        ],
        true,
        {
          sessionKey: "s-final",
          reset: true,
          memory: m1.reading_memory,
          initialUnread: false,
          isRunning: false,
        },
      );
      await h.settle(3);
      const finalTop = await h.page.evaluate(() => {
        const el = [...document.querySelectorAll(".row.message.assistant")].find((n) => n.textContent?.includes("FINAL_ANSWER_TOKEN"));
        return el ? el.getBoundingClientRect().top : null;
      });
      return [
        le("unpinned after landing (0=yes)", m2.stick_to_bottom ? 1 : 0, 0, "bool"),
        le("final_answer offset from top", finalTop === null ? 9999 : Math.abs(finalTop - 12), 2, "pt"),
      ];
    },
  },
  {
    name: "return_cold_unread",
    about:
      "Cold-opening a finished unread session with a tall final answer lands at the top of the answer instead of its sign-off.",
    async run(h) {
      const ev = (id: number, role: string, sec: number, extra: Record<string, unknown> = {}) => ({
        kind: "event",
        session_id: "s-cold",
        timestamp: new Date(Date.parse("2026-12-21T17:00:00Z") + sec * 1000).toISOString(),
        event: {
          id,
          role,
          timestamp: new Date(Date.parse("2026-12-21T17:00:00Z") + sec * 1000).toISOString(),
          in_active_context: true,
          content_text: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          ...extra,
        },
      });
      const prompt = ev(1, "user", 1, { content_text: Array.from({ length: 18 }, (_, i) => `Prompt line ${i + 1}.`).join("\n\n") });
      const answer = ev(2, "assistant", 10, {
        content_text: `COLD_UNREAD_TOP\n\n${Array.from({ length: 28 }, (_, i) => `Answer line ${i + 1}.`).join("\n\n")}`,
        message_phase: "final_answer",
      });
      const m = await h.renderProjection([prompt, answer], true, {
        sessionKey: "s-cold",
        reset: true,
        memory: null,
        initialUnread: true,
        isRunning: false,
      });
      await h.settle(3);
      const top = await h.page.evaluate(() => {
        const el = [...document.querySelectorAll(".row.message.assistant")].find((n) => n.textContent?.includes("COLD_UNREAD_TOP"));
        return el ? el.getBoundingClientRect().top : null;
      });
      return [
        le("unpinned on cold unread (0=yes)", m.stick_to_bottom ? 1 : 0, 0, "bool"),
        le("answer top offset", top === null ? 9999 : Math.abs(top - 12), 2, "pt"),
      ];
    },
  },
  {
    name: "return_paused_mid_read",
    about:
      "Returning to a session where the reader stopped mid-history restores that exact row without flashing to the tail.",
    async run(h) {
      const ev = (id: number, role: string, sec: number, extra: Record<string, unknown> = {}) => ({
        kind: "event",
        session_id: "s-paused",
        timestamp: new Date(Date.parse("2026-12-21T18:00:00Z") + sec * 1000).toISOString(),
        event: {
          id,
          role,
          timestamp: new Date(Date.parse("2026-12-21T18:00:00Z") + sec * 1000).toISOString(),
          in_active_context: true,
          content_text: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          ...extra,
        },
      });
      const items: Record<string, unknown>[] = [];
      for (let i = 1; i <= 30; i++) {
        items.push(ev(i * 2 - 1, "user", i * 10, { content_text: `Prompt ${i}` }));
        items.push(ev(i * 2, "assistant", i * 10 + 5, { content_text: `MID_READ_${i}\n\nParagraph one.\n\nParagraph two.` }));
      }
      await h.renderProjection(items, true, { sessionKey: "s-paused", reset: true, memory: null, initialUnread: false, isRunning: false });
      await h.scrollAway(900);
      const before = await h.page.evaluate(() => (window as any).readingMemory());
      const mReturn = await h.renderProjection(items, true, {
        sessionKey: "s-paused",
        reset: true,
        memory: before,
        initialUnread: false,
        isRunning: false,
      });
      await h.settle(3);
      const after = await h.page.evaluate(() => (window as any).readingMemory());
      const driftPt =
        before.rowId === after.rowId ? Math.abs((after.rowOffset ?? 0) - (before.rowOffset ?? 0)) : 9999;
      return [
        le("kept unpinned (0=yes)", mReturn.stick_to_bottom ? 1 : 0, 0, "bool"),
        le("restored row drift", driftPt, 2, "pt"),
      ];
    },
  },
  {
    name: "return_scroll_to_end_advances_seen_through",
    about:
      "After landing at an answer and scrolling to the bottom, readingMemory must advance seenThrough so reopening with nothing new stays at the tail.",
    async run(h) {
      const ev = (id: number, role: string, sec: number, extra: Record<string, unknown> = {}) => ({
        kind: "event",
        session_id: "s-end",
        timestamp: new Date(Date.parse("2026-12-21T19:00:00Z") + sec * 1000).toISOString(),
        event: {
          id,
          role,
          timestamp: new Date(Date.parse("2026-12-21T19:00:00Z") + sec * 1000).toISOString(),
          in_active_context: true,
          content_text: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          ...extra,
        },
      });
      const prompt = ev(1, "user", 1, { content_text: "Explain everything." });
      const m1 = await h.renderProjection([prompt], true, { sessionKey: "s-end", reset: true, memory: null, initialUnread: false, isRunning: false });
      const reply = ev(2, "assistant", 20, {
        content_text: Array.from({ length: 28 }, (_, i) => `Reply paragraph ${i + 1}.`).join("\n\n"),
        message_phase: "final_answer",
      });
      await h.renderProjection([prompt, reply], true, { sessionKey: "s-end", reset: true, memory: m1.reading_memory, initialUnread: false, isRunning: false });
      await h.pin();
      const saved = await h.page.evaluate(() => (window as any).readingMemory());
      const mReopen = await h.renderProjection([prompt, reply], true, { sessionKey: "s-end", reset: true, memory: saved, initialUnread: false, isRunning: false });
      await h.settle(2);
      const gap = await h.page.evaluate(() => Math.max(0, document.documentElement.scrollHeight - window.innerHeight - window.scrollY));
      return [
        le("seenThrough advanced (0=yes)", saved?.seenThrough === Date.parse("2026-12-21T19:00:20Z") ? 0 : 1, 0, "bool"),
        le("reopened pinned (0=yes)", mReopen.stick_to_bottom ? 0 : 1, 0, "bool"),
        le("gap from bottom", gap, 2, "pt"),
      ];
    },
  },
  {
    name: "return_missing_row_expires_to_tail",
    about:
      "If a saved mid-read row never loads before RETURN_WINDOW_MS expires, the document falls back to the tail instead of stranding at offset 0.",
    async run(h) {
      const ev = (id: number, role: string, sec: number, extra: Record<string, unknown> = {}) => ({
        kind: "event",
        session_id: "s-miss",
        timestamp: new Date(Date.parse("2026-12-21T20:00:00Z") + sec * 1000).toISOString(),
        event: {
          id,
          role,
          timestamp: new Date(Date.parse("2026-12-21T20:00:00Z") + sec * 1000).toISOString(),
          in_active_context: true,
          content_text: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          ...extra,
        },
      });
      const items: Record<string, unknown>[] = [];
      for (let i = 1; i <= 20; i++) {
        items.push(ev(i * 2 - 1, "user", i * 10, { content_text: `Prompt ${i}` }));
        items.push(ev(i * 2, "assistant", i * 10 + 5, { content_text: `Reply ${i} with enough lines to scroll.` }));
      }
      await h.page.evaluate(() => {
        const real = Date.now;
        (window as any).__fakeNow = real();
        Date.now = () => (window as any).__fakeNow;
      });
      try {
        const m1 = await h.renderProjection(items, true, {
          sessionKey: "s-miss",
          reset: true,
          memory: { atBottom: false, seenThrough: Date.parse("2026-12-21T20:03:25Z"), rowId: "prose:99999", rowOffset: 0 },
          initialUnread: false,
          isRunning: false,
        });
        await h.page.evaluate(() => { (window as any).__fakeNow += 9_000; });
        const m2 = await h.renderProjection(items, true);
        await h.settle(2);
        const gap = await h.page.evaluate(() => Math.max(0, document.documentElement.scrollHeight - window.innerHeight - window.scrollY));
        return [
          le("initially unpinned while waiting (0=yes)", m1.stick_to_bottom ? 1 : 0, 0, "bool"),
          le("re-pinned on expiry (0=yes)", m2.stick_to_bottom ? 0 : 1, 0, "bool"),
          le("gap from bottom after expiry", gap, 2, "pt"),
        ];
      } finally {
        await h.page.evaluate(() => delete (window as any).__fakeNow);
      }
    },
  },
  {
    name: "return_late_facts_after_rows",
    about:
      "Server unread facts arriving via applyReturnContext after dated rows already painted still land on the tall final answer.",
    async run(h) {
      const ev = (id: number, role: string, sec: number, extra: Record<string, unknown> = {}) => ({
        kind: "event",
        session_id: "s-late",
        timestamp: new Date(Date.parse("2026-12-21T21:00:00Z") + sec * 1000).toISOString(),
        event: {
          id,
          role,
          timestamp: new Date(Date.parse("2026-12-21T21:00:00Z") + sec * 1000).toISOString(),
          in_active_context: true,
          content_text: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          ...extra,
        },
      });
      const prompt = ev(1, "user", 1, { content_text: Array.from({ length: 16 }, (_, i) => `Prompt line ${i + 1}.`).join("\n\n") });
      const reply = ev(2, "assistant", 10, {
        content_text: `LATE_FACTS_TOP\n\n${Array.from({ length: 28 }, (_, i) => `Reply line ${i + 1}.`).join("\n\n")}`,
        message_phase: "final_answer",
      });
      await h.renderProjection([prompt, reply], true, { sessionKey: "s-late", reset: true, memory: null, initialUnread: false, activityState: "quiescent", activeCallCount: 0 });
      const applied = await h.page.evaluate(() => (window as any).applyReturnContext({ sessionKey: "s-late", initialUnread: true, activityState: "quiescent", activeCallCount: 0 }));
      await h.settle(3);
      const top = await h.page.evaluate(() => {
        const el = [...document.querySelectorAll(".row.message.assistant")].find((n) => n.textContent?.includes("LATE_FACTS_TOP"));
        return el ? el.getBoundingClientRect().top : null;
      });
      return [
        le("unpinned after late facts (0=yes)", applied.stick_to_bottom ? 1 : 0, 0, "bool"),
        le("answer top offset", top === null ? 9999 : Math.abs(top - 12), 2, "pt"),
      ];
    },
  },
  {
    name: "return_after_sending_elsewhere",
    about:
      "The reader left this phone on an old turn, then sent more messages from another device. Reopening draws the cached rows, then the fresh ones, and must land on the last message they sent, whether they left at the tail or partway up. Until 2026-12-30 it landed on the turn they had left weeks before.",
    async run(h) {
      const start = Date.parse("2026-12-21T22:00:00Z");
      const ev = (id: number, role: string, content_text: string) => {
        const timestamp = new Date(start + id * 60_000).toISOString();
        return {
          kind: "event",
          session_id: "s-elsewhere",
          timestamp,
          event: { id, role, timestamp, in_active_context: true, content_text, tool_input_json: null, tool_output_text: null, tool_call_id: null },
        };
      };
      // Taller than the screen, so the last message can reach the top of it.
      const lines = (n: number) => Array.from({ length: 28 }, (_, i) => `Turn ${n} line ${i + 1}.`).join("\n\n");
      const turn = (n: number) => [ev(n * 2, "user", `PROMPT_${n}_TOKEN`), ev(n * 2 + 1, "assistant", lines(n))];
      const cached = [1, 2, 3].flatMap(turn);
      const fresh = [...cached, ...[4, 5, 6, 7, 8].flatMap(turn)];
      const topOf = (token: string) =>
        h.page.evaluate((t) => {
          const el = [...document.querySelectorAll(".row.message.user")].find((n) => n.textContent?.includes(t));
          return el ? el.getBoundingClientRect().top : null;
        }, token);
      const open = { sessionKey: "s-elsewhere", reset: true, initialUnread: false, activityState: "quiescent", activeCallCount: 0 };
      const checks: Check[] = [];
      for (const left of ["at the tail", "partway up"]) {
        await h.renderProjection(cached, true, { ...open, memory: null });
        if (left === "partway up") await h.scrollAway(700);
        const memory = await h.page.evaluate(() => (window as any).readingMemory());
        const old = await h.renderProjection(cached, true, { ...open, memory });
        await h.settle(2);
        await h.renderProjection(fresh, old.stick_to_bottom, { sessionKey: "s-elsewhere", settled: true, initialUnread: false });
        await h.settle(3);
        const top = await topOf("PROMPT_8_TOKEN");
        checks.push(le(`last sent message offset, left ${left}`, top === null ? 9999 : Math.abs(top - 12), 2, "pt"));
        // Landed: a later update of a settled page leaves the reader there.
        await h.renderProjection([...fresh, ev(18, "assistant", "A late note.")], false);
        await h.settle(2);
        const after = await topOf("PROMPT_8_TOKEN");
        checks.push(le(`moved by a later update, left ${left}`, top === null || after === null ? 9999 : Math.abs(after - top), 2, "pt"));
      }
      return checks;
    },
  },
  {
    name: "return_live_update_after_settled_reopen",
    about:
      "After reopening with settled=true and nothing new, return disarms immediately so a subsequent live message stays pinned to the bottom.",
    async run(h) {
      const ev = (id: number, role: string, sec: number, extra: Record<string, unknown> = {}) => ({
        kind: "event",
        session_id: "s-live-after",
        timestamp: new Date(Date.parse("2026-12-21T23:00:00Z") + sec * 1000).toISOString(),
        event: {
          id,
          role,
          timestamp: new Date(Date.parse("2026-12-21T23:00:00Z") + sec * 1000).toISOString(),
          in_active_context: true,
          content_text: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          ...extra,
        },
      });
      const base: Record<string, unknown>[] = [];
      for (let i = 0; i < 20; i++) {
        base.push(ev(i * 2 + 1, "user", i * 10, { content_text: `Prompt ${i}` }));
        base.push(ev(i * 2 + 2, "assistant", i * 10 + 5, { content_text: `Reply ${i} with enough lines to scroll.` }));
      }
      const m1 = await h.renderProjection(base, true, {
        sessionKey: "s-live-after",
        reset: true,
        settled: true,
        memory: null,
        initialUnread: false,
        activityState: "quiescent",
        activeCallCount: 0,
      });
      // Reopen on the same settled transcript: must disarm immediately.
      const mReopen = await h.renderProjection(base, true, {
        sessionKey: "s-live-after",
        reset: true,
        settled: true,
        memory: m1.reading_memory,
        initialUnread: false,
        activityState: "quiescent",
        activeCallCount: 0,
      });
      // Live update arrives shortly after: must stay pinned to the bottom.
      const mLive = await h.renderProjection(
        [...base, ev(999, "assistant", 500, { content_text: "LIVE_UPDATE_AFTER_SETTLED" })],
        true,
      );
      await h.settle(2);
      const gap = await h.page.evaluate(() => Math.max(0, document.documentElement.scrollHeight - window.innerHeight - window.scrollY));
      return [
        le("disarmed on settled reopen (0=yes)", mReopen.reading_memory !== null ? 0 : 1, 0, "bool"),
        le("stayed pinned on live update (0=yes)", mLive.stick_to_bottom ? 0 : 1, 0, "bool"),
        le("gap from bottom", gap, 2, "pt"),
      ];
    },
  },
  {
    name: "live_line_steps",
    about: "The line that closes the transcript goes from rest through thinking, a command, several and writing at one height, at the bottom.",
    async run(h) {
      const now = Date.now();
      let id = 0;
      const ev = (role: string, agoS: number, extra: Record<string, unknown>) => {
        const timestamp = new Date(now - agoS * 1000).toISOString();
        return {
          kind: "event",
          session_id: "s-line",
          timestamp,
          event: { id: ++id, role, timestamp, in_active_context: true, content_text: null, tool_input_json: null, tool_output_text: null, tool_call_id: null, ...extra },
        };
      };
      const command = (call: string, agoS: number, text: string, target: string, extra: Record<string, unknown> = {}) =>
        ev("assistant", agoS, { tool_name: "Bash", tool_call_id: call, tool_call_state: "running", tool_target: target, tool_intent: text, tool_intent_source: "authored", tool_input_json: { command: target, ...(extra.input as object) } });
      const history = Array.from({ length: 10 }, (_, i) => [
        ev("user", 4_000 - i * 10, { content_text: `Earlier prompt ${i}` }),
        ev("assistant", 3_995 - i * 10, { content_text: `Earlier reply ${i}. Enough text to fill the screen above the line.` }),
      ]).flat();
      const ask = ev("user", 600, { content_text: "Mount the drive on its own." });
      const pool = command("c1", 392, "Allow the single-drive pool to mount, then restart its services", "ssh -o ConnectTimeout=15 cube 'sudo systemctl start mnt-storage.mount'", { input: { timeout_ms: 400_000 } });
      const work = { working: true, waiting: false, turnStartedAt: ask.timestamp };
      const steps: Array<[Record<string, unknown>[], Record<string, unknown>]> = [
        [[...history, ask], { ...work, working: false }],
        [[...history, ask], work],
        [[...history, ask, pool], work],
        [[...history, ask, pool, command("c2", 20, "Watch the logs", "journalctl -f")], work],
        [[...history, ask, ev("assistant", 3, { content_text: "The drive is mounted", event_origin: "live_provisional" })], work],
        [[...history, ask, ev("assistant", 3, { content_text: "The drive is mounted." })], { ...work, working: false }],
      ];
      const heights: number[] = [];
      let gap = 0;
      let missing = 0;
      for (const [items, state] of steps) {
        await h.renderProjection(items, true, null, state);
        await h.settle(3);
        const at = await h.page.evaluate(() => {
          const line = document.querySelector('[data-testid="session-live-line"]');
          return { height: line?.getBoundingClientRect().height ?? null, gap: Math.max(0, document.documentElement.scrollHeight - window.innerHeight - window.scrollY) };
        });
        if (at.height === null) missing += 1;
        else heights.push(at.height);
        gap = Math.max(gap, at.gap);
      }
      // The picture this scenario leaves: a long command, opened.
      await h.renderProjection(steps[2][0], true, null, work);
      await h.page.click('[data-testid="session-live-line"] summary');
      await h.settle(3);
      return [
        le("steps with no line", missing, 0, "steps"),
        le("line height change", Math.max(...heights) - Math.min(...heights), 0.5, "pt"),
        le("gap from bottom", gap, 2, "pt"),
      ];
    },
  },
  {
    name: "sent_message_moves_above_reply",
    about: "A message sent while the agent works waits under a reply that streams; its saved row goes in above the reply, which holds still and then grows into the space the message left.",
    async run(h) {
      const now = Date.now();
      const at = (agoS: number) => new Date(now - agoS * 1000).toISOString();
      let id = 0;
      const ev = (role: string, agoS: number, content_text: string, extra: Record<string, unknown> = {}) => ({
        kind: "event",
        session_id: "s-steer",
        timestamp: at(agoS),
        event: { id: ++id, role, timestamp: at(agoS), in_active_context: true, content_text, tool_input_json: null, tool_output_text: null, tool_call_id: null, ...extra },
      });
      const history = Array.from({ length: 10 }, (_, i) => [
        ev("user", 4_000 - i * 10, `Earlier prompt ${i}`),
        ev("assistant", 3_995 - i * 10, `Earlier reply ${i}. Enough text to fill the screen above the line.`),
      ]).flat();
      const ask = ev("user", 600, "Read the config, then the tests.");
      const text = "Also check that the fixtures are current, and say which of them were regenerated after the last schema change.";
      const crid = "steer-1";
      const input = { kind: "input", session_id: "s-steer", timestamp: at(20), placement: "tail", input: { client_request_id: crid, text, intent: "steer", status: "delivered", created_at: at(20) } };
      const overlay = [{ row: { id: "submitted:1", kind: "submitted", role: "user", body: text, status: "working waitingForAgent" }, inputId: crid, createdAtMs: now - 20_000, phase: "working" }];
      const saved = ev("user", 10, text, { input_origin: { authored_via: "longhouse", origin: "user", client_request_id: crid, session_input_id: null } });
      const words = "TOK_LIVE The fixtures are current: each one was regenerated after the last schema change. ";
      const reply = (times: number) => ({ ...ev("assistant", 5, words.repeat(times), { event_origin: "live_provisional" }), timestamp: at(5) });
      const work = { working: true, waiting: false, turnStartedAt: ask.timestamp };
      const before = [...history, ask];
      const steps: Array<[Record<string, unknown>[], unknown[]]> = [
        [[...before, input], overlay],
        [[...before, reply(1), input], overlay],
        [[...before, saved, reply(1)], []],
        [[...before, saved, reply(2)], []],
        [[...before, saved, reply(8)], []],
      ];
      const tops: number[] = [];
      let gap = 0;
      let blank = 0;
      for (const [items, sends] of steps) {
        await h.renderProjection(items, true, null, work, sends);
        await h.settle(3);
        const seen = await h.page.evaluate(() => {
          const root = document.getElementById("root")!;
          const row = [...root.children].find((el) => el.textContent!.includes("TOK_LIVE"));
          return {
            top: row?.getBoundingClientRect().top ?? null,
            gap: Math.max(0, document.documentElement.scrollHeight - window.innerHeight - window.scrollY),
            blank: parseFloat(document.querySelector<HTMLElement>('[data-testid="session-live-line"]')!.style.marginTop) || 0,
          };
        });
        if (seen.top !== null) tops.push(seen.top);
        gap = Math.max(gap, seen.gap);
        blank = seen.blank;
      }
      // Another session opens in the same document while space is held. Its rows can carry the same ids.
      const spaceHeld = () => h.page.evaluate(() => parseFloat(document.querySelector<HTMLElement>('[data-testid="session-live-line"]')!.style.marginTop) || 0);
      for (const [items, sends] of steps.slice(1, 3)) await h.renderProjection(items, true, null, work, sends);
      const heldBefore = await spaceHeld();
      const other = [saved, ...before].map((item, i) => ({ ...item, session_id: "s-other", event: { ...item.event, id: i + 1, content_text: `Row ${i}` } }));
      await h.renderProjection(other, true, { sessionKey: "s-other", reset: true, settled: true }, work);
      const heldAfter = await spaceHeld();
      const pushed = tops.slice(1).reduce((worst, top, i) => Math.max(worst, top - tops[i]), 0);
      return [
        le("renders without the reply", 4 - tops.length, 0, "steps"),
        le("reply pushed down", pushed, 1, "pt"),
        le("gap from bottom", gap, 2, "pt"),
        le("space left once the reply grew", blank, 0, "pt"),
        le("no space held before the switch (0=held)", heldBefore > 0 ? 0 : 1, 0, "bool"),
        le("space carried into another session", heldAfter, 0, "pt"),
      ];
    },
  },
  {
    name: "live_agents",
    about: "Agents think, call tools, report and finish on their branches under the live line while the parent writes; nothing on the page moves back down. Then a crowd: one line each.",
    async run(h) {
      const now = Date.now();
      let id = 0;
      const ev = (session: string, role: string, agoS: number, extra: Record<string, unknown>) => {
        const timestamp = new Date(now - agoS * 1_000).toISOString();
        id += 1;
        return { kind: "event", session_id: session, timestamp, event: { id, role, timestamp, in_active_context: true, ...extra } };
      };
      const history = Array.from({ length: 12 }, (_, i) => [
        ev("s", "user", 4_000 - i * 10, { content_text: `Earlier prompt ${i}` }),
        ev("s", "assistant", 3_995 - i * 10, { content_text: `Earlier reply ${i}. Enough text to fill the screen above the line.` }),
      ]).flat();
      const ask = ev("s", "user", 900, { content_text: "TOK_ASK The release is on Friday. What can we get done in parallel?" });
      const agent = (n: number, over: Record<string, unknown> = {}) => ({
        key: `task:${n}`,
        sessionId: `child-${n}`,
        title: ["Importer test writer", "Search index auditor", "Changelog drafter"][n] ?? `Reviewer ${n} of a long list of files`,
        depth: 0,
        status: "running",
        calls: 3 + n,
        startedAt: new Date(now - (890 - n * 7) * 1_000).toISOString(),
        ...over,
      });
      const back = (n: number) => agent(n, { status: "finished", durationMs: 700_000 });
      const thought = (n: number, text: string) => ev(`child-${n}`, "system", 60, { interaction_kind: "provider_reasoning", item: { kind: "reasoning", visibility: "full" }, content_text: text });
      const call = (n: number, what: string, state = "completed") =>
        ev(`child-${n}`, "assistant", 9, { tool_name: "Bash", tool_input_json: { command: "make check", description: what }, tool_call_id: `call-${id}`, tool_call_state: state, tool_intent: what, tool_intent_source: "authored" });
      const answer = (n: number, text: string) => ev(`child-${n}`, "assistant", 5, { content_text: text });
      const say = (text: string) => ev("s", "assistant", 4, { content_text: text });

      const tails: Record<string, unknown[]> = {};
      const parent = [...history, ask];
      let gap = 0;
      let pushed = 0;
      let wide = 0;
      let blank = 0;
      let before = new Map<string, number>();
      const show = async (agents: unknown[], over: Record<string, unknown> = {}) => {
        const work = { working: false, waiting: true, turnStartedAt: ask.timestamp, tasks: [], agents, ...over };
        await h.renderProjection(parent, true, null, work, [], tails);
        await h.settle(3);
        const seen = await h.page.evaluate(() => {
          const line = document.querySelector<HTMLElement>('[data-testid="session-live-line"]')!;
          const last = line.previousElementSibling!.getBoundingClientRect();
          const rows = [...document.getElementById("root")!.children].filter((row) => row !== line && row.getBoundingClientRect().bottom > 0);
          const shown = [...line.querySelectorAll(".live-agents:not([data-rested]) > .agent")].at(-1);
          return {
            gap: Math.max(0, document.documentElement.scrollHeight - window.innerHeight - window.scrollY),
            wide: document.documentElement.scrollWidth - window.innerWidth,
            blank: (line.querySelector(".live-agents[data-rested]") || !shown ? window.innerHeight - last.bottom : 0) / window.innerHeight,
            tops: rows.map((row) => [row.textContent!.slice(0, 60), row.getBoundingClientRect().top] as const),
          };
        });
        gap = Math.max(gap, seen.gap);
        wide = Math.max(wide, seen.wide);
        blank = Math.max(blank, seen.blank);
        for (const [text, top] of seen.tops) pushed = Math.max(pushed, top - (before.get(text) ?? top));
        before = new Map(seen.tops);
      };

      await show([], { working: true, waiting: false });
      parent.push(say("TOK_START I started three agents."));
      await show([agent(0), agent(1), agent(2)]);
      tails["child-0"] = [thought(0, "The CSV path has tests for quoting but none for a byte order mark. I will write that case first, then the empty file.")];
      tails["child-1"] = [call(1, "Find every caller of the index")];
      await show([agent(0), agent(1), agent(2)]);
      for (let step = 0; step < 4; step++) {
        for (const n of [0, 1, 2]) (tails[`child-${n}`] ??= []).push(call(n, `Step ${step} of agent ${n}`, step === 3 ? "running" : "completed"));
        await show([agent(0), agent(1), agent(2)]);
      }
      if (h.shots) await h.screenshot(`${h.shots}/live_agents.working.png`);
      tails["child-2"].push(answer(2, "The draft has 14 entries in three groups. Two commits have no description, so they are listed as open questions."));
      await show([agent(0, { waitingOn: { shell: 1 } }), agent(1), back(2)]);
      if (h.shots) await h.screenshot(`${h.shots}/live_agents.one_back.png`);
      parent.push(say("The changelog draft is in. Waiting for the other two."));
      await show([agent(0), agent(1), back(2)]);
      await show([agent(0), back(1), back(2)]);
      // One leaves the roster without a word.
      await show([agent(0), back(2)]);
      await show([back(0), back(1), back(2)], { working: true, waiting: false });
      const words = "All three parts are in. The importer has its two missing tests and the suite passes. ";
      for (const times of [1, 3, 6]) {
        parent.splice(parent.length - (times === 1 ? 0 : 1), times === 1 ? 0 : 1, say(`TOK_DONE ${words.repeat(times)}`));
        await show([back(0), back(1), back(2)], { working: true, waiting: false });
      }
      await show([], { working: false, waiting: false });
      if (h.shots) await h.screenshot(`${h.shots}/live_agents.rested.png`);

      const many = Array.from({ length: 12 }, (_, i) => agent(i, i > 9 ? { status: "finished" } : { step: `Read file ${i} of the long list this agent was handed` }));
      before = new Map();
      await show(many);
      const crowd = await h.page.evaluate(() => {
        const rows = [...document.querySelectorAll(".live-agent")];
        return { rows: rows.length, short: Math.min(...rows.map((row) => row.getBoundingClientRect().height)) };
      });
      await h.page.evaluate(() => document.querySelector<HTMLElement>("[data-show-agents]")!.click());
      const all = await h.page.evaluate(() => document.querySelectorAll(".live-agent").length);
      if (h.shots) await h.screenshot(`${h.shots}/live_agents.all.png`);
      await show(many);
      return [
        le("text pushed down", pushed, 1, "pt"),
        le("gap from bottom", gap, 2, "pt"),
        le("sideways overflow", wide, 0, "pt"),
        le("blank share of the view once over", blank, 0.45, "of view"),
        le("rows of a crowd of twelve", crowd.rows, 7, "rows"),
        le("rows missing once asked for all", 12 - all, 0, "rows"),
        le("tap height missing", Math.max(0, 44 - crowd.short), 0.5, "pt"),
      ];
    },
  },
];
