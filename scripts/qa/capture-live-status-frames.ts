#!/usr/bin/env bun
/** Exercise the real-renderer design lab, not the hosted session.
 * Start make live-status-lab, then:
 * make capture-live-status-frames CAPTURE=/private/session.json
 * Output is private (real transcript screenshots/video); never commit it.
 */
import { chromium } from "../playwright-store-auto.mjs";
import assert from "node:assert/strict";
import { mkdir, writeFile } from "node:fs/promises";
import { resolve } from "node:path";
import type { Page } from "playwright";

const args = process.argv.slice(2);
function option(name: string, fallback = ""): string {
  const index = args.indexOf(name);
  return index < 0 ? fallback : (args[index + 1] ?? fallback);
}
const capture = resolve(option("--capture"));
if (!option("--capture"))
  throw new Error(
    "--capture is required (private JSON from make capture-live-status)",
  );
const url = option("--url", "http://127.0.0.1:47213/live-status-lab.html");
const surface = option("--surface", "ledger");
const output = resolve(
  option(
    "--output",
    `artifacts/live-status-lab/frames-${new Date().toISOString().replace(/[:.]/g, "-")}`,
  ),
);
await mkdir(output, { recursive: true });
const browser = await chromium.launch({ headless: true });
const errors: string[] = [];
const evidence: Array<Record<string, unknown>> = [];
const attemptedApiRequests: string[] = [];

async function settle(page: Page) {
  await page.waitForFunction(
    () =>
      !document
        .getAnimations()
        .some(
          (animation) =>
            animation.playState === "running" &&
            animation.effect instanceof KeyframeEffect &&
            animation.effect.target instanceof Element &&
            animation.effect.target.closest(".lab-composer"),
        ),
  );
}

async function controls(page: Page, open: boolean) {
  await page
    .getByTestId("lab-controls-disclosure")
    .evaluate((element, value) => {
      if (window.matchMedia("(max-width: 600px)").matches)
        (element as HTMLDetailsElement).open = value;
    }, open);
}
async function seek(page: Page, scene: string, time: number) {
  await controls(page, true);
  await page.getByLabel("Scenario", { exact: true }).selectOption(scene);
  await page
    .getByLabel("Replay time", { exact: true })
    .evaluate((element, value) => {
      const setter = Object.getOwnPropertyDescriptor(
        HTMLInputElement.prototype,
        "value",
      )!.set!;
      setter.call(element, String(value));
      element.dispatchEvent(new Event("input", { bubbles: true }));
      element.dispatchEvent(new Event("change", { bubbles: true }));
    }, time);
  await page.waitForFunction(
    ({ scene, time }) => {
      const app = document.querySelector(".lab-app");
      return (
        app?.getAttribute("data-scene") === scene &&
        Number(app?.getAttribute("data-time-ms")) === time
      );
    },
    { scene, time },
  );
  await controls(page, false);
  await page.evaluate(() => {
    if (document.activeElement instanceof HTMLElement)
      document.activeElement.blur();
  });
  await page.evaluate(() => {
    const { promise, resolve } = Promise.withResolvers<void>();
    requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
    return promise;
  });
}
async function snapshot(page: Page, name: string, scene: string, time: number) {
  await seek(page, scene, time);
  await settle(page);
  const ribbon = page.getByTestId("live-work-ribbon");
  const observation = await ribbon.innerText();
  const work = await ribbon.getAttribute("data-work-motion");
  const overflow = await page.evaluate(
    () => document.documentElement.scrollWidth > innerWidth + 1,
  );
  assert.equal(overflow, false, `${name}: horizontal page overflow`);
  const layout = await page.evaluate(() => ({
    composerHeight: document
      .querySelector(".lab-composer")!
      .getBoundingClientRect().height,
    transcriptHeight: document
      .querySelector(".timeline-events")!
      .getBoundingClientRect().height,
  }));
  await page.screenshot({ path: `${output}/${name}.png`, fullPage: false });
  evidence.push({
    name,
    scene,
    time,
    work,
    observation,
    horizontalOverflow: overflow,
    ...layout,
  });
  return { work, observation, ...layout };
}

async function recordMorph(
  page: Page,
  scene: string,
  start: number,
  end: number,
  name: string,
) {
  const draft = page.getByRole("textbox", { name: "Draft message" });
  const draftText = "Keep this draft through every shape change.";
  await draft.fill(draftText);
  await seek(page, scene, start);
  await settle(page);
  await controls(page, true);
  await page.getByRole("button", { name: "Play replay", exact: true }).click();
  await controls(page, false);
  await draft.focus();
  const geometry = await page.evaluate(
    async ({ end, start }) => {
      const samples = [];
      const deadline = performance.now() + end - start + 5000;
      while (performance.now() < deadline) {
        const app = document.querySelector(".lab-app")!;
        const ribbon = document.querySelector(".session-ledger")!;
        const box = ribbon.getBoundingClientRect();
        const input = document
          .querySelector("#lab-draft")!
          .getBoundingClientRect();
        const pseudo = getComputedStyle(ribbon, "::before");
        const insetTop = Number.parseFloat(pseudo.top) || 0;
        const insetBottom = Number.parseFloat(pseudo.bottom) || 0;
        const time = Number(app.getAttribute("data-time-ms"));
        samples.push({
          time,
          width: box.width,
          height: box.height,
          visualTop: box.top + insetTop,
          visualHeight: box.height - insetTop - insetBottom,
          copyOpacity: getComputedStyle(
            document.querySelector(".session-ledger__context-inner")!,
          ).opacity,
          draftX: input.x,
          draftY: input.y,
          draftWidth: input.width,
          draftHeight: input.height,
          motion: ribbon.getAttribute("data-work-motion"),
          animations: document
            .getAnimations()
            .filter(
              (animation) =>
                animation.playState === "running" &&
                animation.effect instanceof KeyframeEffect &&
                animation.effect.target instanceof Element &&
                animation.effect.target.closest(".lab-composer"),
            ).length,
        });
        if (time >= end) return samples;
        const { promise, resolve } = Promise.withResolvers<void>();
        setTimeout(resolve, 50);
        await promise;
      }
      throw new Error("Replay did not reach the requested transition");
    },
    { end, start },
  );
  await controls(page, true);
  await page.getByRole("button", { name: "Pause replay", exact: true }).click();
  await controls(page, false);
  await settle(page);
  const uncertain = geometry.filter((sample) =>
    scene === "reconnect"
      ? sample.time >= 5000 && sample.time < 18000
      : sample.time >=
        (scene === "attention" ? 6000 : scene === "finished" ? 10000 : 12000),
  );
  assert.ok(
    uncertain.length && uncertain.every((sample) => sample.motion === "off"),
    "Truth loss, approval, and completion must stop work motion immediately",
  );
  assert.ok(
    geometry.every(
      (sample) =>
        Math.abs(sample.draftY - geometry[0].draftY) < 1 &&
        sample.draftX === geometry[0].draftX &&
        sample.draftWidth === geometry[0].draftWidth &&
        sample.draftHeight === geometry[0].draftHeight,
    ),
    "Automatic shapes must preserve the active draft rectangle",
  );
  assert.equal(
    await draft.inputValue(),
    draftText,
    "Morphing must retain the draft",
  );
  if (name.includes("reduced"))
    assert.ok(
      geometry.every((sample) => sample.animations === 0),
      "System reduced motion must disable shape and text animation",
    );
  await writeFile(
    `${output}/${name}-geometry.json`,
    JSON.stringify(geometry, null, 2),
  );
  await page.screenshot({ path: `${output}/${name}.png` });
  evidence.push({
    name,
    samples: geometry.length,
    draftRetained: true,
    fixedDraft: true,
  });
}
try {
  for (const size of [
    { name: "desktop", width: 1440, height: 1000 },
    { name: "mobile", width: 390, height: 844 },
    { name: "compact-large", width: 320, height: 740 },
  ]) {
    const context = await browser.newContext({
      viewport: size,
      deviceScaleFactor: 1,
      reducedMotion: "no-preference",
      ...(size.name === "desktop"
        ? {
            recordVideo: {
              dir: `${output}/video`,
              size: { width: 1440, height: 1000 },
            },
          }
        : {}),
    });
    try {
      const page = await context.newPage();
      page.on("pageerror", (error) => errors.push(error.message));
      // Every candidate consumes the same capture and evidence scenarios.
      await context.route("**/*", (route) => {
        const request = route.request();
        const parsed = new URL(request.url());
        if (
          (parsed.protocol === "http:" || parsed.protocol === "https:") &&
          parsed.origin !== new URL(url).origin
        )
          return route.abort();
        if (request.url().includes("/api/")) {
          attemptedApiRequests.push(`${request.method()} ${parsed.pathname}`);
          return route.abort();
        }
        return route.continue();
      });
      await page.goto(url);
      await controls(page, true);
      await page.getByLabel("Surface", { exact: true }).selectOption(surface);
      await page.locator("#capture-file").setInputFiles(capture);
      await page.getByTestId("lab-ready").waitFor();
      if (size.name === "compact-large") {
        await controls(page, true);
        await page.getByLabel("Larger text", { exact: true }).check();
      }
      const active = await snapshot(
        page,
        `${size.name}-working`,
        "working",
        4000,
      );
      assert.equal(
        active.work,
        "active",
        "Fresh simulated work should animate",
      );
      const draft = page.getByRole("textbox", { name: "Draft message" });
      const restingComposer = await page.locator(".lab-composer").boundingBox();
      assert.ok(
        restingComposer && restingComposer.height <= 120,
        "The resting activity and composer must leave room for the transcript",
      );
      await draft.focus();
      const editingComposer = await page.locator(".lab-composer").boundingBox();
      assert.ok(
        editingComposer && editingComposer.height > restingComposer.height,
        "The composer must expand for editing",
      );
      await draft.fill("Keep this draft.\nWait for my next instruction.");
      await page.screenshot({ path: `${output}/${size.name}-editing.png` });
      const disclosure = page
        .getByTestId("live-work-ribbon")
        .locator("summary");
      await disclosure.click();
      await settle(page);
      const editingDraft = await draft.boundingBox();
      assert.ok(
        editingDraft && editingDraft.y + editingDraft.height <= size.height,
        "Expanded evidence must leave the active draft onscreen",
      );
      await page.screenshot({
        path: `${output}/${size.name}-editing-details.png`,
      });
      await disclosure.click();
      await settle(page);
      assert.equal(
        await draft.inputValue(),
        "Keep this draft.\nWait for my next instruction.",
      );
      await draft.fill("");
      await draft.press("Shift+Tab");
      const restoredComposer = await page
        .locator(".lab-composer")
        .boundingBox();
      assert.equal(
        restoredComposer?.height,
        restingComposer.height,
        "An empty blurred draft must return to its compact size",
      );
      evidence.push({
        name: `${size.name}-composer-interaction`,
        restingHeight: restingComposer.height,
        editingHeight: editingComposer.height,
        draftRetained: true,
      });
      const quiet = await snapshot(
        page,
        `${size.name}-healthy-silence`,
        "quiet",
        22000,
      );
      assert.equal(
        quiet.work,
        "active",
        "Silence must not invent inactivity while evidence is valid",
      );
      const expired = await snapshot(
        page,
        `${size.name}-expired`,
        "expiry",
        12050,
      );
      assert.equal(
        expired.work,
        "off",
        "Expired work authority must stop work motion",
      );
      assert.match(expired.observation, /unconfirmed/i);
      const offline = await snapshot(
        page,
        `${size.name}-disconnected`,
        "reconnect",
        5050,
      );
      assert.equal(offline.work, "off");
      assert.match(offline.observation, /reconnecting/i);
      const replay = await snapshot(
        page,
        `${size.name}-replaying`,
        "reconnect",
        14500,
      );
      assert.equal(replay.work, "off", "Old data replay must not animate work");
      const originalMark = page.locator('[data-receipt-id="receipt-4400"]');
      if (await originalMark.count()) {
        assert.equal(
          await originalMark.getAttribute("data-replay"),
          "false",
          "Reconnect must not rewrite earlier receipt provenance",
        );
      }
      const replayMark = page.locator('[data-receipt-id="receipt-12200"]');
      if (await replayMark.count())
        assert.equal(await replayMark.getAttribute("data-replay"), "true");
      const restored = await snapshot(
        page,
        `${size.name}-restored`,
        "reconnect",
        20500,
      );
      assert.equal(restored.work, "active");
      await snapshot(page, `${size.name}-machine-unreachable`, "machine", 9000);
      await snapshot(page, `${size.name}-foreground-check`, "return", 3000);
      await snapshot(page, `${size.name}-approval`, "attention", 8000);
      if (surface !== "dock") {
        await draft.fill("Keep this draft while approval is pending.");
        const beforeChoice = await draft.boundingBox();
        await page
          .getByRole("button", { name: "Allow once", exact: true })
          .click();
        assert.equal(
          await page
            .getByRole("button", { name: "Allow once", exact: true })
            .isDisabled(),
          true,
          "A local pending choice must not dispatch repeatedly",
        );
        assert.equal(
          await page
            .getByTestId("live-work-ribbon")
            .getAttribute("data-work-motion"),
          "off",
          "A local preview choice must not invent resumed work",
        );
        const afterChoice = await draft.boundingBox();
        assert.deepEqual(
          afterChoice,
          beforeChoice,
          "A pending approval response must not move the draft",
        );
        await page.screenshot({
          path: `${output}/${size.name}-approval-local-choice.png`,
        });
        await draft.fill("");
        await draft.press("Shift+Tab");
      }
      const finishedNotice = await snapshot(
        page,
        `${size.name}-finished`,
        "finished",
        12000,
      );
      const finishedRest = await snapshot(
        page,
        `${size.name}-finished-settled`,
        "finished",
        20000,
      );
      if (surface !== "dock")
        assert.ok(
          finishedRest.composerHeight < finishedNotice.composerHeight,
          "Completion must return its extra space after the notice dwell",
        );
      const recorded = await snapshot(
        page,
        `${size.name}-recorded`,
        "recorded",
        0,
      );
      assert.equal(
        recorded.work,
        "off",
        "Recording never claims a live connection",
      );
      await controls(page, true);
      await page.getByLabel("Reduce live motion", { exact: true }).check();
      const reduced = await snapshot(
        page,
        `${size.name}-reduced-motion`,
        "working",
        4000,
      );
      assert.equal(reduced.work, "off");
      await seek(page, "working", 7000);
      const stableMark = page.locator('[data-receipt-id="receipt-650"]');
      const beforeMotion = await stableMark.boundingBox();
      assert.ok(
        beforeMotion,
        "Capture needs at least one replayable transcript item",
      );
      await seek(page, "working", 9000);
      const afterMotion = await stableMark.boundingBox();
      assert.ok(afterMotion);
      assert.equal(
        afterMotion.x,
        beforeMotion.x,
        "Reduced-motion receipt positions must remain stationary",
      );
      await page.screenshot({
        path: `${output}/${size.name}-reduced-stationary.png`,
      });
      evidence.push({
        name: `${size.name}-reduced-stationary`,
        sameReceiptX: afterMotion.x,
        passed: true,
      });
      await controls(page, true);
      await page.getByLabel("Reduce live motion", { exact: true }).uncheck();
      await page.emulateMedia({ reducedMotion: "reduce" });
      const systemReduced = await snapshot(
        page,
        `${size.name}-system-reduced`,
        "working",
        4000,
      );
      assert.equal(
        systemReduced.work,
        "off",
        "System motion preference must override a previous unchecked lab preference",
      );
      await page.emulateMedia({ reducedMotion: "no-preference" });
      await controls(page, true);
      await page.getByLabel("Theme", { exact: true }).selectOption("light");
      await snapshot(page, `${size.name}-light`, "working", 4000);
      await page.getByTestId("live-work-ribbon").locator("summary").click();
      await settle(page);
      await page.screenshot({
        path: `${output}/${size.name}-observation-details.png`,
      });
      const expandedDraft = await page
        .getByRole("textbox", { name: "Draft message" })
        .boundingBox();
      assert.ok(
        expandedDraft && expandedDraft.y + expandedDraft.height <= size.height,
        "Observation details must not push the composer offscreen",
      );
      await page.getByTestId("live-work-ribbon").locator("summary").click();
      await controls(page, true);
      await page.getByLabel("Theme", { exact: true }).selectOption("dark");
      await page.getByLabel("Reduce live motion", { exact: true }).uncheck();
      for (const journey of [
        { scene: "expiry", start: 10500, end: 13000 },
        { scene: "attention", start: 4500, end: 7000 },
        { scene: "finished", start: 9500, end: 14500 },
      ]) {
        await recordMorph(
          page,
          journey.scene,
          journey.start,
          journey.end,
          `${size.name}-${journey.scene}-morph`,
        );
      }
      if (size.name === "desktop")
        await recordMorph(
          page,
          "reconnect",
          3000,
          22500,
          `${size.name}-reconnect-morph`,
        );
      await page.emulateMedia({ reducedMotion: "reduce" });
      await recordMorph(
        page,
        "expiry",
        10500,
        13000,
        `${size.name}-reduced-expiry-morph`,
      );
    } finally {
      await context.close();
    }
  }
  assert.deepEqual(errors, [], "Browser runtime errors");
  assert.deepEqual(
    attemptedApiRequests,
    [],
    "The local design lab must not attempt session API requests",
  );
} finally {
  await browser.close();
  await writeFile(
    `${output}/manifest.json`,
    JSON.stringify(
      {
        capture,
        surface,
        url,
        createdAt: new Date().toISOString(),
        evidence,
        errors,
        attemptedApiRequests,
      },
      null,
      2,
    ),
  );
}
console.log(
  JSON.stringify({ output, frames: evidence.length, errors }, null, 2),
);
