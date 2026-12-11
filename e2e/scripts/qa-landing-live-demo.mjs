#!/usr/bin/env node
/**
 * QA harness for the landing page's real below-fold steering demo.
 *
 * The hero must remain the autoplay product story. The live sandbox belongs
 * in the separate SteerPlayground section, where a visitor edits the iPhone
 * composer and watches the real Claude Code terminal respond.
 *
 * Usage:
 *   cd e2e && node scripts/qa-landing-live-demo.mjs [url] [--run] [--shots DIR] [--seed=NAME]
 *
 * `--run` executes one instruction in a real sandbox. It spends money and
 * consumes the per-visitor rate limit, so it is off by default.
 */
import { chromium } from "../../scripts/playwright-store-auto.mjs";
import { mkdtemp } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";

const args = process.argv.slice(2);
const url = args.find((arg) => arg.startsWith("http")) ?? "http://localhost:5173/landing";
const qaUrl = new URL(url);
const seed = args.find((arg) => arg.startsWith("--seed="))?.slice("--seed=".length);
qaUrl.searchParams.set("demoSeed", seed || "landing-hero-qa");
const doRun = args.includes("--run");
const shotsFlag = args.indexOf("--shots");
const viewportFilter = args.find((arg) => arg.startsWith("--viewport="))?.split("=")[1];
const VIEWPORTS = [
  { name: "desktop", width: 1440, height: 900 },
  { name: "wide-short", width: 1800, height: 850 },
  { name: "mobile", width: 390, height: 844, isMobile: true },
];
const selectedViewports = viewportFilter
  ? VIEWPORTS.filter((viewport) => viewport.name === viewportFilter)
  : VIEWPORTS;
if (selectedViewports.length === 0) throw new Error(`Unknown viewport: ${viewportFilter}`);

const results = [];
let failures = 0;

function check(name, ok, detail) {
  results.push({ name, ok, detail });
  if (!ok) failures += 1;
  console.log(`${ok ? "PASS" : "FAIL"}  ${name}${detail ? ` - ${detail}` : ""}`);
}

const shotsDir =
  shotsFlag >= 0 ? args[shotsFlag + 1] : await mkdtemp(path.join(tmpdir(), "landing-qa-"));

const browser = await chromium.launch();
try {
  for (const viewport of selectedViewports) {
    const context = await browser.newContext({
      viewport: { width: viewport.width, height: viewport.height },
      isMobile: Boolean(viewport.isMobile),
      hasTouch: Boolean(viewport.isMobile),
    });
    const page = await context.newPage();
    try {
      // Exercise the real cold-load seam. Without a delay, a warm local cache
      // can hide a broken Suspense fallback that visitors still see in prod.
      await page.route(/\/HeroDemo(?:-[^/]+)?\.(?:js|tsx)(?:\?.*)?$/, async (route) => {
        await new Promise((resolve) => setTimeout(resolve, 700));
        await route.continue();
      });
      await page.goto(qaUrl.toString(), { waitUntil: "domcontentloaded" });

      const firstPaint = page.locator(".landing-hero .hero-demo-fallback");
      await firstPaint.waitFor({ state: "visible", timeout: 5000 }).catch(() => {});
      const firstPaintState = await page.evaluate(() => {
        const fallback = document.querySelector(".landing-hero .hero-demo-fallback");
        if (!fallback) return null;
        const terminals = fallback.querySelectorAll(".hero-demo-terminal");
        const titles = fallback.querySelectorAll(".hero-demo-terminal-title");
        const rect = fallback.getBoundingClientRect();
        return {
          terminals: terminals.length,
          titles: titles.length,
          width: Math.round(rect.width),
          height: Math.round(rect.height),
        };
      });
      check(
        `${viewport.name}: cold load paints the terminal deck`,
        Boolean(
          firstPaintState &&
          firstPaintState.terminals === 3 &&
          firstPaintState.titles === 3 &&
          firstPaintState.width >= 300 &&
          firstPaintState.height >= 180
        ),
        firstPaintState
          ? `${firstPaintState.terminals} terminals, ${firstPaintState.width}×${firstPaintState.height}`
          : "fallback not painted",
      );
      await page.screenshot({
        path: path.join(shotsDir, `${viewport.name}-hero-first-paint.png`),
      });

      const hero = page.locator(".landing-hero .hero-demo");
      await hero.waitFor({ state: "visible", timeout: 20000 });
      await page
        .waitForFunction(
          () => (document.querySelector(".landing-hero .hero-stage")?.getBoundingClientRect().height ?? 0) >= 180,
          null,
          { timeout: 10000 },
        )
        .catch(() => {});
      const heroPaint = await page.evaluate(() => {
        const demo = document.querySelector(".landing-hero .hero-demo");
        const stage = document.querySelector(".landing-hero .hero-stage");
        if (!demo || !stage) return null;
        const demoRect = demo.getBoundingClientRect();
        const stageRect = stage.getBoundingClientRect();
        const bottomOf = (selector) => {
          const element = document.querySelector(selector);
          return element ? Math.round(element.getBoundingClientRect().bottom + window.scrollY) : null;
        };
        return {
          demoWidth: Math.round(demoRect.width),
          stageHeight: Math.round(stageRect.height),
          stageTop: Math.round(stageRect.top + window.scrollY),
          ctaBottom: bottomOf(".landing-hero .hero-cta"),
          stepsBottom: bottomOf(".landing-hero .hero-steps"),
        };
      });
      check(
        `${viewport.name}: autoplay demo remains in the hero`,
        Boolean(heroPaint && heroPaint.demoWidth >= 300 && heroPaint.stageHeight >= 180),
        heroPaint ? `${heroPaint.demoWidth}px wide, ${heroPaint.stageHeight}px tall` : "not painted",
      );
      check(
        `${viewport.name}: signup button is above the fold`,
        Boolean(heroPaint?.ctaBottom && heroPaint.ctaBottom <= viewport.height),
        heroPaint ? `button bottom at y=${heroPaint.ctaBottom} of ${viewport.height}` : "not painted",
      );
      if (viewport.isMobile) {
        // Phones read top to bottom: button, the three steps, then the demo.
        check(
          `${viewport.name}: demo follows the how-it-works steps`,
          Boolean(heroPaint?.stepsBottom && heroPaint.stageTop >= heroPaint.stepsBottom),
          heroPaint ? `steps end at y=${heroPaint.stepsBottom}, stage top at y=${heroPaint.stageTop}` : "not painted",
        );
      } else {
        check(
          `${viewport.name}: demo and how-it-works steps start above the fold`,
          Boolean(heroPaint && heroPaint.stageTop <= viewport.height - 200 && heroPaint.stepsBottom <= viewport.height),
          heroPaint
            ? `stage top at y=${heroPaint.stageTop}, steps end at y=${heroPaint.stepsBottom} of ${viewport.height}`
            : "not painted",
        );
      }
      check(
        `${viewport.name}: hero has no live-demo toggle`,
        (await page.locator(".landing-hero .hero-demo-modeswitch").count()) === 0,
      );
      await page.screenshot({ path: path.join(shotsDir, `${viewport.name}-hero.png`) });

      if (viewport.name !== "wide-short") {
        const heroTabs = page.locator(".landing-hero .hero-demo-dot");
        await heroTabs.nth(2).click();
        check(
          `${viewport.name}: third dot seeks to the handoff`,
          (await hero.getAttribute("data-hero-chapter")) === "handoff",
        );
        // Causality is checked on a frozen frame: in real time the recorded
        // terminal scrolls the pasted follow-up away within a second.
        const replaySec = Number(await hero.getAttribute("data-handoff-replay-sec"));
        const frozen = new URL(page.url());
        frozen.searchParams.set("demoT", String(replaySec + 0.4));
        await page.goto(frozen.toString(), { waitUntil: "domcontentloaded" });
        await page.locator(".landing-hero .hero-stage-terminal").waitFor({ timeout: 20000 });
        await page.waitForTimeout(300);
        const handoff = await page.evaluate(() => {
          const bubble = document.querySelector(".landing-hero .hero-phone-user")?.textContent ?? "";
          const terminal = document.querySelector(".landing-hero .hero-stage-terminal")?.textContent ?? "";
          const squash = (value) => value.replace(/\s+/g, "");
          return { bubble, reached: Boolean(bubble) && squash(terminal).includes(squash(bubble)) };
        });
        check(
          `${viewport.name}: phone follow-up lands in the recorded terminal`,
          handoff.reached,
          handoff.bubble || "no follow-up bubble",
        );
        await page.screenshot({
          path: path.join(shotsDir, `${viewport.name}-hero-handoff.png`),
        });
      }

      const remoteScene = page.locator(".landing-remote-scene .remote-scene-stage");
      await remoteScene.waitFor({ state: "visible", timeout: 20000 });
      await remoteScene.scrollIntoViewIfNeeded();
      await page.waitForFunction(
        () => Number(document.querySelector(".landing-remote-scene [data-scene-frame]")?.getAttribute("data-scene-frame") ?? 0) > 4,
        null,
        { timeout: 10000 },
      );
      const remoteSceneSize = await remoteScene.evaluate((element) => {
        const rect = element.getBoundingClientRect();
        return { width: Math.round(rect.width), height: Math.round(rect.height) };
      });
      check(
        `${viewport.name}: ASCII remote-work scene replaces the old control diagram`,
        (await page.locator(".thesis-control-flow").count()) === 0 &&
          remoteSceneSize.width >= 300 && remoteSceneSize.height >= 200,
        `${remoteSceneSize.width}×${remoteSceneSize.height}`,
      );
      await page.screenshot({
        path: path.join(shotsDir, `${viewport.name}-remote-scene.png`),
      });

      const playground = page.locator(".steer-playground");
      await playground.scrollIntoViewIfNeeded();
      await page.evaluate(() => {
        window.__landingQaSawShortCommand = false;
        const inspect = () => {
          const text = (document.querySelector(".steer-playground .xterm-rows")?.textContent ?? "")
            .replace(/\s+/g, "");
          if (text.includes("claude--dangerously-skip-permissions")) {
            window.__landingQaSawShortCommand = true;
          }
        };
        const observer = new MutationObserver(inspect);
        observer.observe(document.body, { childList: true, characterData: true, subtree: true });
        window.__landingQaCommandObserver = observer;
        inspect();
      });
      const showedCommand = page
        .waitForFunction(
          () => window.__landingQaSawShortCommand === true,
          null,
          { timeout: 90000 },
        )
        .then(() => true)
        .catch(() => false);
      // Subscribe before pointer intent starts the terminal. On a warm mobile
      // sandbox the launch line can be visible for less than one poll cycle.
      await playground.hover();

      const state = page.locator(".steer-playground .phone-session-state");
      await state.waitFor({ state: "visible", timeout: 15000 });
      await page
        .waitForFunction(
          () => /ready|unavailable/i.test(
            document.querySelector(".steer-playground .phone-session-state")?.textContent ?? "",
          ),
          null,
          { timeout: 90000 },
        )
        .catch(() => {});
      const stateText = (await state.innerText()).trim();
      check(`${viewport.name}: sandbox reaches ready`, /ready/i.test(stateText), stateText);

      const input = page.getByRole("textbox", { name: "Message to live session" });
      check(`${viewport.name}: phone composer is editable`, await input.isEditable());

      // xterm intentionally pauses its renderer while it is offscreen. Bring
      // the terminal into view before asserting its DOM-rendered rows.
      await page.locator(".steer-live-terminal").scrollIntoViewIfNeeded();
      await page.waitForTimeout(300);
      const rows =
        (await page.locator(".steer-playground .xterm-rows").innerText().catch(() => "")) || "";
      check(`${viewport.name}: no su/job-control noise`, !/su -p demo|job control/.test(rows));
      check(`${viewport.name}: shows the short claude command`, await showedCommand);
      await page.evaluate(() => window.__landingQaCommandObserver?.disconnect());

      const fill = await page.evaluate(() => {
        const pane = document.querySelector(".steer-playground .hero-live-terminal");
        const screen = document.querySelector(".steer-playground .xterm-screen");
        if (!pane || !screen) return 0;
        return Math.round(
          (100 * screen.getBoundingClientRect().width) / pane.getBoundingClientRect().width,
        );
      });
      check(`${viewport.name}: terminal fills the frame`, fill >= 90, `${fill}%`);

      const phone = page.locator(".steer-playground .phone-frame");
      await phone.scrollIntoViewIfNeeded();
      await page.waitForTimeout(300);
      const sendFold = await page.evaluate(() => {
        const send = document.querySelector(".steer-playground .phone-session-send");
        if (!send) return null;
        return { bottom: Math.round(send.getBoundingClientRect().bottom), vh: window.innerHeight };
      });
      check(
        `${viewport.name}: phone send control above the fold`,
        Boolean(sendFold) && sendFold.bottom <= sendFold.vh,
        sendFold ? `y=${sendFold.bottom} of ${sendFold.vh}` : "no send control",
      );

      const overflow = await page.evaluate(
        () => document.documentElement.scrollWidth <= window.innerWidth,
      );
      check(`${viewport.name}: no horizontal overflow`, overflow);

      if (doRun && viewport.name === "desktop") {
        const send = page.getByRole("button", { name: "Send" });
        await send.click();
        check(
          `${viewport.name}: sent prompt clears from composer`,
          (await input.inputValue()) === "",
          JSON.stringify(await input.inputValue()),
        );
        await page
          .waitForFunction(
            () => /complete|unavailable/i.test(
              document.querySelector(".steer-playground .phone-session-state")?.textContent ?? "",
            ),
            null,
            { timeout: 120000 },
          )
          .catch(() => {});
        const finalText = (await state.innerText()).trim();
        check(`${viewport.name}: instruction completes`, /complete/i.test(finalText), finalText);
        await page
          .waitForFunction(
            () =>
              document.querySelectorAll(".steer-playground .phone-session-tool").length >= 2 &&
              document.querySelectorAll(
                ".steer-playground .phone-session-message-assistant",
              ).length >= 1,
            null,
            { timeout: 10000 },
          )
          .catch(() => {});
        const phoneTranscript = await page.evaluate(() => ({
          tools: document.querySelectorAll(".steer-playground .phone-session-tool").length,
          assistant: document.querySelectorAll(
            ".steer-playground .phone-session-message-assistant",
          ).length,
          text: document.querySelector(".steer-playground .phone-session-transcript")?.textContent ?? "",
        }));
        check(
          `${viewport.name}: Claude tool calls stream to phone`,
          phoneTranscript.tools >= 2,
          `${phoneTranscript.tools} tool rows`,
        );
        check(
          `${viewport.name}: Claude response streams to phone`,
          phoneTranscript.assistant >= 1,
          `${phoneTranscript.assistant} assistant messages`,
        );
        check(
          `${viewport.name}: phone contains no synthetic completion copy`,
          !/Claude finished the live task/i.test(phoneTranscript.text),
        );
      }

      await playground.scrollIntoViewIfNeeded();
      await page.screenshot({ path: path.join(shotsDir, `${viewport.name}.png`) });
      if (viewport.name === "mobile") {
        await page.locator(".steer-live-terminal").scrollIntoViewIfNeeded();
        await page.screenshot({ path: path.join(shotsDir, "mobile-terminal.png") });
      }
    } finally {
      await context.close();
    }
  }
} finally {
  await browser.close();
}

console.log(`\nscreenshots: ${shotsDir}`);
console.log(`${results.length - failures}/${results.length} checks passed`);
process.exit(failures === 0 ? 0 : 1);
