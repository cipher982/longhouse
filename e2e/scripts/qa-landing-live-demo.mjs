#!/usr/bin/env node
/**
 * QA harness for the landing page's real below-fold steering demo.
 *
 * The search example plays automatically. Only the separate sandbox can
 * start a real session, and only after a visitor opens it.
 *
 * Usage:
 *   cd e2e && node scripts/qa-landing-live-demo.mjs [url] [--offline] [--run] [--shots DIR] [--seed=NAME]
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
// Mark the very first live pageview, even when the browser hides WebDriver.
const liveSite = qaUrl.hostname === "longhouse.ai";
if (liveSite) {
  const ci = process.env.CI === "true" || process.env.CI === "1" || qaUrl.searchParams.get("utm_source") === "ci";
  qaUrl.searchParams.set("utm_source", ci ? "ci" : "qa");
}
const seed = args.find((arg) => arg.startsWith("--seed="))?.slice("--seed=".length);
qaUrl.searchParams.set("demoSeed", seed || "landing-hero-qa");
const offline = args.includes("--offline");
const doRun = args.includes("--run");
const shotsFlag = args.indexOf("--shots");
const viewportFilter = args.find((arg) => arg.startsWith("--viewport="))?.split("=")[1];
const VIEWPORTS = [
  { name: "desktop", width: 1440, height: 900 },
  { name: "wide-short", width: 1800, height: 850 },
  { name: "mobile", width: 390, height: 844, isMobile: true },
  ...(offline ? [{ name: "tablet", width: 768, height: 1024, isMobile: true }] : []),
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

// Read actual ink changes in the two small overlays. A CSS flag alone
// would still pass if the timer kept drawing under the static image.
async function checkCabin(page, name) {
  const cabin = page.locator(".cabin");
  const changes = () => cabin.evaluate(async (root) => {
    const layers = Array.from(root.querySelectorAll("canvas"));
    const before = layers.map((layer) => layer.toDataURL());
    await new Promise((resolve) => setTimeout(resolve, 410));
    return layers.filter((layer, index) => layer.toDataURL() !== before[index]).length;
  });

  check(`${name}: offscreen sky is idle`, (await changes()) === 0);
  await cabin.scrollIntoViewIfNeeded();
  await page.locator(".cabin-birds").waitFor({ state: "visible" });
  check(`${name}: birds and smoke both move`, (await changes()) === 2);

  await page.evaluate(() => {
    Object.defineProperty(document, "hidden", { configurable: true, value: true });
    document.dispatchEvent(new Event("visibilitychange"));
  });
  try {
    check(`${name}: hidden tab stops drawing`, (await changes()) === 0);
  } finally {
    await page.evaluate(() => {
      delete document.hidden;
      document.dispatchEvent(new Event("visibilitychange"));
    });
  }

  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.locator(".cabin-birds").waitFor({ state: "hidden" });
  check(`${name}: reduced motion restores the still print`,
    await cabin.locator("img").isVisible() && await cabin.locator(".cabin-smoke").isHidden() && (await changes()) === 0);
  await page.emulateMedia({ reducedMotion: "no-preference" });
  await page.locator(".cabin-birds").waitFor({ state: "visible" });
  check(`${name}: sky resumes`, (await changes()) === 2);
}

async function openDemo(page, viewport, demoLink) {
  if (viewport.isMobile) await demoLink.tap();
  else await demoLink.click();

  const state = page.locator(".steer-playground .phone-session-state");
  await state.waitFor({ state: "visible", timeout: 15000 });
  await page.waitForFunction(
    () => !document.querySelector(".steer-playground .phone-session-state")?.textContent?.includes("Idle"),
    null, { timeout: 5000 },
  );
  const sendBox = await page.locator(".steer-playground .phone-session-send").boundingBox();
  check(`${viewport.name}: one gesture brings Send into view`, sendBox &&
    sendBox.y >= 0 && sendBox.y + sendBox.height <= viewport.height &&
    (!viewport.isMobile || Math.min(sendBox.width, sendBox.height) >= 44));
  return state;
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
      let sandboxAttempts = 0;
      if (offline) {
        await page.route("**/api/session", async (route) => {
          sandboxAttempts++;
          await route.fulfill({ status: 429, headers: { "Access-Control-Allow-Origin": "*" } });
        });
      }
      // Exercise the real cold-load seam. Without a delay, a warm local cache
      // can hide a broken Suspense fallback that visitors still see in prod.
      await page.route(/\/HeroDemo(?:-[^/]+)?\.(?:js|tsx)(?:\?.*)?$/, async (route) => {
        await new Promise((resolve) => setTimeout(resolve, 700));
        await route.continue();
      });
      await page.goto(qaUrl.toString(), { waitUntil: "domcontentloaded" });

      // During hydration React hides the prerendered copy while Suspense
      // paints the visible placeholder. Measure the one a visitor sees.
      const firstPaintState = await page.waitForFunction(() => {
        const visible = Array.from(document.querySelectorAll(".field-recording .hero-demo-fallback"))
          .filter((element) => element.getBoundingClientRect().width > 0 && getComputedStyle(element).visibility === "visible");
        if (visible.length !== 1) return null;
        const [fallback] = visible;
        const terminals = fallback.querySelectorAll(".hero-demo-terminal");
        const titles = fallback.querySelectorAll(".hero-demo-terminal-title");
        const rect = fallback.getBoundingClientRect();
        return {
          terminals: terminals.length,
          titles: titles.length,
          width: Math.round(rect.width),
          height: Math.round(rect.height),
        };
      }, undefined, { timeout: 5000 }).then((handle) => handle.jsonValue()).catch(() => null);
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

      const hero = page.locator(".field-recording .hero-demo[data-hero-chapter]");
      await hero.waitFor({ state: "visible", timeout: 20000 });
      await page
        .waitForFunction(
          () => (document.querySelector(".field-recording .hero-stage")?.getBoundingClientRect().height ?? 0) >= 180,
          null,
          { timeout: 10000 },
        )
        .catch(() => {});
      await page.evaluate(() => document.fonts.ready);
      if (liveSite) {
        const marker = await page.evaluate(() => window.longhouseTraffic?.("event", {}).tag);
        check(`${viewport.name}: excluded from public analytics`, marker === qaUrl.searchParams.get("utm_source"));
      }
      const illustration = page.locator(".landing-hero .cabin img");
      await illustration.evaluate((image) => image.decode());
      check(`${viewport.name}: illustration loaded`, await illustration.evaluate((image) => image.naturalWidth > 0));
      check(`${viewport.name}: sections fit viewport`, await page.evaluate(() =>
        Array.from(document.querySelectorAll(".landing-section-inner")).every((el) => el.scrollWidth <= el.clientWidth + 20)));
      const button = await page.locator(".hero-cta").boundingBox();
      const explainer = page.getByRole("link", { name: "How it works" });
      const demoLink = page.getByRole("link", { name: "Try live demo with Claude Code" });
      const stepsBox = await explainer.boundingBox();
      const artwork = await illustration.boundingBox();
      check(`${viewport.name}: signup, setup link and cabin visible on arrival`,
        button && stepsBox && artwork && [button, stepsBox, artwork].every((box) => box.y + box.height <= viewport.height));
      await page.screenshot({ path: path.join(shotsDir, `${viewport.name}-hero.png`) });
      const labels = page.locator(".hero-agent > span:last-child");
      check(`${viewport.name}: every agent name is readable on arrival`,
        await labels.count() === await page.locator(".landing-provider-rail").count() &&
        await labels.evaluateAll((names) => names.length > 0 && names.every((el) => {
          const r = el.getBoundingClientRect();
          return r.width > 0 && r.height > 0 && r.left >= 0 && r.right <= innerWidth && r.bottom <= innerHeight;
        })));
      await explainer.click();
      check(`${viewport.name}: setup opens without starting a sandbox`,
        await page.locator("#execution:target").count() === 1 && await page.locator("#live-demo[open]").count() === 0);
      const commands = await page.locator(".field-commands").innerText();
      check(`${viewport.name}: shows the commands to start a session`,
        commands.includes("longhouse claude") && commands.includes("longhouse codex"));
      const setup = page.locator(".field-steps summary");
      await setup.click();
      check(`${viewport.name}: setup links to signup`,
        await page.locator('.field-steps a[href="https://longhouse.ai/signup"]').isVisible());
      await setup.click();
      const archive = page.locator("#sessions");
      await archive.scrollIntoViewIfNeeded();
      check(`${viewport.name}: search demo has no interactive controls`,
        await archive.locator("input, button, details, a").count() === 0);
      const agents = new Set();
      for (const word of ["flaky", "cart.ts", "git bisect", "flaky"]) {
        const result = await page.waitForFunction((expected) => {
          const root = document.querySelector("#sessions");
          const marks = root.querySelectorAll("li mark");
          if (root.querySelector(".sample-query").textContent !== expected ||
              marks.length !== 3 || !Array.from(marks).every((mark) => mark.textContent === expected) ||
              root.querySelectorAll("li svg").length !== 3) return false;
          return Array.from(root.querySelectorAll("li b"), (el) => el.textContent);
        }, word, { timeout: 8000 });
        for (const name of await result.jsonValue()) agents.add(name);
        await result.dispose();
      }
      check(`${viewport.name}: automatic search loop shows all seven agents`, agents.size === 7);
      await page.screenshot({ path: path.join(shotsDir, `${viewport.name}-search.png`) });

      // Leave one row visible as the first letter gives way to the offscreen still.
      const drift = await page.waitForFunction(async () => {
        const figure = document.querySelector("#sessions figure");
        if (figure.querySelector(".sample-query").textContent !== "f") return false;
        const lastRow = figure.querySelector("li:last-child");
        window.scrollBy({ top: lastRow.getBoundingClientRect().top - 8, behavior: "instant" });
        const top = window.scrollY;
        let shift = 0;
        for (let i = 0; i < 12; i++) {
          await new Promise((resolve) => requestAnimationFrame(resolve));
          shift = Math.max(shift, Math.abs(window.scrollY - top));
        }
        return { shift, mode: figure.querySelector(".sample-query").dataset.mode };
      }, undefined, { timeout: 8000 });
      const { shift, mode } = await drift.jsonValue();
      await drift.dispose();
      check(`${viewport.name}: stopping the search keeps the page in place`, shift < 1 && mode === "still",
        `${shift}px shift`);
      await page.locator("#execution").scrollIntoViewIfNeeded();
      await page.screenshot({ path: path.join(shotsDir, `${viewport.name}-steps.png`) });
      await hero.scrollIntoViewIfNeeded();
      await page.screenshot({ path: path.join(shotsDir, `${viewport.name}-recording.png`) });

      if (viewport.name !== "wide-short") {
        const heroTabs = page.locator(".field-recording .hero-demo-dot");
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
        await page.locator(".field-recording .hero-stage-terminal").waitFor({ timeout: 20000 });
        await page.waitForTimeout(300);
        const handoff = await page.evaluate(() => {
          const bubble = document.querySelector(".field-recording .hero-phone-user")?.textContent ?? "";
          const terminal = document.querySelector(".field-recording .hero-stage-terminal")?.textContent ?? "";
          const squash = (value) => value.replace(/\s+/g, "");
          return { bubble, reached: Boolean(bubble) && squash(terminal).includes(squash(bubble)) };
        });
        check(
          `${viewport.name}: phone follow-up lands in the recorded terminal`,
          handoff.reached,
          handoff.bubble || "no follow-up bubble",
        );
        await hero.scrollIntoViewIfNeeded();
        await page.screenshot({
          path: path.join(shotsDir, `${viewport.name}-hero-handoff.png`),
        });
      }

      await page.getByText("View screenshots of the web app").click();
      await page.getByRole("tab", { name: "Search" }).click();
      const shot = page.locator(".app-screenshot-content img");
      await shot.scrollIntoViewIfNeeded();
      await shot.evaluate((image) => image.decode());
      check(`${viewport.name}: web app search screenshot loads`,
        await shot.evaluate((image) => image.currentSrc.includes("search-preview") && image.naturalWidth > 0));
      await page.getByText("View screenshots of the web app").click();
      await page.locator("#providers").scrollIntoViewIfNeeded();
      await page.screenshot({ path: path.join(shotsDir, `${viewport.name}-providers.png`) });
      await page.locator("#pricing").scrollIntoViewIfNeeded();
      await page.screenshot({ path: path.join(shotsDir, `${viewport.name}-hosting.png`) });
      await page.getByText("What does Longhouse import?").click();
      check(`${viewport.name}: import defaults disclosed`, await page.getByText(/installer defaults to all history/).isVisible());
      await page.locator(".landing-footer").scrollIntoViewIfNeeded();
      await page.screenshot({ path: path.join(shotsDir, `${viewport.name}-footer.png`) });
      await page.getByText("Watch a session continue from another room").click();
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

      check(`${viewport.name}: sandbox waits for visitor`, (await page.locator(".steer-playground").count()) === 0);
      if (offline) {
        check(`${viewport.name}: no sandbox request before opening`, sandboxAttempts === 0);
        await checkCabin(page, viewport.name);
        await openDemo(page, viewport, demoLink);
        const recording = page.getByRole("link", { name: "Watch the recorded session" });
        await recording.waitFor({ state: "visible", timeout: 5000 });
        await recording.click();
        check(`${viewport.name}: busy demo links back to the recording`,
          await page.locator(".field-recording").evaluate((el) => el.matches(":target")));
        check(`${viewport.name}: one session request and no automatic retries`, sandboxAttempts === 1);
        continue;
      }
      // Subscribe before the opening tap. A warm sandbox can clear the command between polls.
      const playground = page.locator(".steer-playground");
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
      const state = await openDemo(page, viewport, demoLink);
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
