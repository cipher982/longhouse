import { copyFileSync, mkdirSync } from "node:fs";
import type { Browser } from "playwright";
import { chromium } from "../../scripts/playwright-store-auto.mjs";
import { ensureFrontend } from "../../scripts/ui/frontend";
import { installSceneMocks, PAGE_DEFINITIONS } from "../../scripts/ui/ui-capture";
import { SESSION_DETAIL_STRESS_NOW, makeEvent, projectionEvent } from "../../scripts/ui-fixtures/sessionDetailStress";
import { screen, webStage, type Session, type WebStage } from "./session";
import { HANDOFF } from "../src/demo/story";

export async function screens(out: string, session?: Session, native?: string, webRelay = false) {
  mkdirSync(out, { recursive: true, mode: 0o700 });
  const url = "http://localhost:" + (20000 + (process.pid % 30000));
  const stop = await ensureFrontend(url);
  try {
    const browser: Browser = await chromium.launch();
    try {
      let send: { x: number; y: number } | undefined;
      async function visit(name: "timeline" | "detail" | "request" | WebStage) {
        const timeline = name === "timeline";
        const web = name === "compose" || name === "sent" || name === "reply";
        const viewport = web ? { width: 425, height: 480 } : { width: 1152, height: 648 };
        const ctx = await browser.newContext({
          viewport,
          deviceScaleFactor: 2,
          timezoneId: "America/Los_Angeles",
          locale: "en-US",
          reducedMotion: "reduce",
          serviceWorkers: "block",
        });
        await ctx.route("**/*", (route) => {
          const target = new URL(route.request().url());
          return target.origin === url && !target.pathname.startsWith("/api/") ? route.continue() : route.abort();
        });
        await installSceneMocks(ctx, timeline ? "landing" : "landing-session", url, "running", {
          beforeFollowUp: true,
          session: web ? webStage(name) : screen(session, name === "request"),
        });
        if (!timeline) {
          // The detail fixture has no machine directory. The deferred nav
          // request must get the same empty directory on slow captures.
          await ctx.route("**/api/timeline/machines", (route) => route.fulfill({ json: { machines: [] } }));
          await ctx.route("**/api/timeline/machines/stream", (route) => route.fulfill({ status: 204 }));
        }
        const page = await ctx.newPage();
        await page.addInitScript(
          ({ now, timeline }) => {
            Date.now = () => Date.parse(now);
            if (timeline) Object.defineProperty(window, "EventSource", { value: undefined });
          },
          { now: SESSION_DETAIL_STRESS_NOW, timeline },
        );
        await page.goto(url + PAGE_DEFINITIONS[timeline ? "timeline" : "session-detail"].path);
        async function take(label: string) {
          await page.evaluate(() => document.fonts.ready);
          if (await page.getByTestId("nav-status").filter({ hasText: "unavailable" }).count())
            throw Error("Machine directory unavailable in " + label);
          const content = await page.locator("body").innerText();
          if (!session && /\/Users\/(?!you\b)|@|\b(?:stress|fixture|example)\b/i.test(content))
            throw Error("Unexpected identifying text in " + label);
          await page.screenshot({ path: out + "/" + label + ".png", animations: "disabled" });
        }
        if (timeline) {
          await page.locator(".inbox-row").first().waitFor();
          await page.getByText("Fix the inventory count", { exact: false }).first().waitFor();
          await take("timeline");
          await page.getByPlaceholder("Search sessions").fill("flaky");
          const preview = page.locator(".inbox-hit-toggle").first();
          await preview.waitFor();
          await take("hits");
          await preview.click();
          await page.locator(".inbox-hit-preview").waitFor();
          await take("search");
        } else {
          await page
            .getByText(session ? "Session replay" : name === "compose" ? "all three tests pass" : HANDOFF.prompt, {
              exact: false,
            })
            .first()
            .waitFor();
          await page.waitForFunction(() => document.body.innerText.length > 120);
          await page.waitForLoadState("networkidle");
          if (name === "compose") {
            await page.getByPlaceholder("Message").fill(HANDOFF.prompt, { timeout: 4000 });
            const button = page.getByRole("button", { name: "Send", exact: true });
            await button.hover({ timeout: 4000 });
            const box = await button.boundingBox();
            if (!box || !(await button.isEnabled())) throw Error("Web Send is unavailable");
            send = { x: (box.x + box.width / 2) / viewport.width, y: (box.y + box.height / 2) / viewport.height };
          }
          await take(name);
        }
        await ctx.close();
      }
      await visit(session ? "request" : "timeline");
      await visit("detail");
      if (webRelay && !session) {
        await visit("compose");
        await visit("sent");
        await visit("reply");
      }
      if (native && !session) {
        for (const theme of ["light", "dark", "checkout"])
          for (const n of [3, 4, 5]) {
            const path = "/" + theme + "-" + n + ".png";
            copyFileSync(native + path, out + path);
          }
      } else {
        // Render the same projection in the shipping iOS transcript document.
        // Private material stays on this machine, even without a Mac.
        const { documentHtml } = await import("../../scripts/qa/ios-transcript-stability/lib");
        for (const theme of ["dark", "light", "checkout"] as const) {
          if (session && theme === "checkout") continue;
          const colorScheme = theme === "dark" ? "dark" : "light";
          const page = await browser.newPage({ colorScheme, viewport: { width: 402, height: 660 }, deviceScaleFactor: 3 });
          await page.route("**/*", (route) => route.abort());
          await page.setContent(documentHtml());
          for (const n of [3, 4, 5]) {
            const { session: header, projection } = screen(session, n === 3);
            const items = session ? projection.items : projection.items.slice(0, [10, 11, 14][n - 3]);
            if (!session && n === 5) {
              items.push(
                projectionEvent(
                  makeEvent(15, "assistant", SESSION_DETAIL_STRESS_NOW, {
                    content_text: "Added test_count_items_empty. All four inventory tests pass.",
                  }),
                  header.id,
                ),
              );
            }
            if (theme === "checkout") {
              const conversation = [
                "Why does the checkout test fail about one run in ten?",
                "Two tests share a cached cart. I’ll give each test a fresh cart.",
                "The checkout test passed 10 runs in a row.",
                "Try 100 runs in random order.",
                "100 runs passed. No shared carts and no failures.",
              ];
              items.length = 0;
              for (const [i, text] of conversation.slice(0, n).entries()) {
                items.push(
                  projectionEvent(
                    makeEvent(i + 1, i === 0 || i === 3 ? "user" : "assistant", SESSION_DETAIL_STRESS_NOW, {
                      content_text: text,
                    }),
                    header.id,
                  ),
                );
              }
            }
            const encoded = Buffer.from(JSON.stringify({ projection: { items, provider: header.provider } })).toString(
              "base64",
            );
            await page.evaluate(
              async ([payload, index]) => {
                const client = window as any;
                client.renderTranscript(payload, true, index, "snapshot");
                await client.waitForTranscriptFrame(index);
              },
              [encoded, n] as const,
            );
            await page.locator(".row").first().waitFor();
            await page.screenshot({ path: out + "/" + theme + "-" + n + ".png" });
          }
        }
      }
      return send;
    } finally {
      await browser.close();
    }
  } finally {
    await stop();
  }
}
