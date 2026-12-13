import { randomUUID } from "crypto";
import type { APIRequestContext } from "@playwright/test";
import { WebSocket } from "ws";
import { test, expect } from "../fixtures";
import { resetDatabase } from "../test-utils";

async function enrollMachine(
  request: APIRequestContext,
  deviceId: string,
): Promise<string> {
  const response = await request.post("/api/devices/tokens", {
    data: { device_id: deviceId },
  });
  expect(response.ok(), `device enrollment failed (${response.status()})`).toBe(true);
  const body = await response.json();
  return body.token;
}

async function connectCatalogMachine(
  backendUrl: string,
  workerId: string,
  deviceId: string,
  token: string,
): Promise<{ close: () => Promise<void> }> {
  const url = `${backendUrl.replace(/^http/, "ws")}/api/agents/control/ws?worker=${encodeURIComponent(workerId)}`;
  const socket = new WebSocket(url, { headers: { "X-Agents-Token": token } });

  await new Promise<void>((resolve, reject) => {
    const timeout = setTimeout(
      () => reject(new Error("machine control websocket timed out")),
      5_000,
    );
    let settled = false;
    socket.on("error", (error) => {
      if (!settled) {
        settled = true;
        clearTimeout(timeout);
        reject(error);
      }
    });
    socket.once("open", () => {
      settled = true;
      clearTimeout(timeout);
      socket.send(
        JSON.stringify({
          type: "hello",
          device_id: deviceId,
          machine_name: deviceId,
          engine_build: "model-controls-e2e",
          supports: [
            "antigravity.turn_start",
            "omp.turn_start",
            "claude.turn_start",
          ],
          provider_readiness: {
            antigravity: { state: "ready" },
            omp: { state: "ready" },
            claude: { state: "ready" },
          },
          provider_models: {
            antigravity: {
              default: {
                model: null,
                label: "Gemini 4 Neon (High)",
                effort: "high",
              },
              models: [
                { model: "gemini-4-neon-low", label: null },
                { model: "gemini-4-neon-medium", label: null },
                { model: "gemini-4-neon-high", label: null },
                { model: "gemini-4-neon-xhigh", label: null },
                { model: "gemini-4-hydrogen-xhigh", label: null },
              ],
            },
            omp: {
              default: {
                model: "cursor/gemini-4-neon",
                label: null,
                upstream_provider: "cursor",
                effort: "high",
              },
              models: [
                {
                  model: "amazon-bedrock/global.openai.gpt-6.2-sol",
                  label: null,
                  upstream_provider: "amazon-bedrock",
                  efforts: ["off", "low", "medium", "high", "xhigh"],
                },
                {
                  model: "cursor/gemini-4-neon",
                  label: null,
                  upstream_provider: "cursor",
                  efforts: ["off", "low", "medium", "high", "xhigh"],
                },
              ],
            },
            claude: {
              default: {
                model: "claude-opus-5-5",
                label: null,
                effort: null,
              },
              models: [
                {
                  model: "opus",
                  label: null,
                  efforts: ["low", "medium", "high", "xhigh", "max"],
                },
                {
                  model: "sonnet",
                  label: null,
                  efforts: ["low", "medium", "high", "xhigh", "max"],
                },
              ],
            },
          },
        }),
      );
      resolve();
    });
  });

  return {
    close: async () => {
      if (socket.readyState === WebSocket.CLOSED) return;
      await new Promise<void>((resolve) => {
        const timeout = setTimeout(resolve, 2_000);
        socket.once("close", () => {
          clearTimeout(timeout);
          resolve();
        });
        socket.close();
      });
    },
  };
}

test.describe("Model, route, and reasoning controls", () => {
  test.beforeEach(async ({ request }) => {
    await resetDatabase(request);
  });

  test("split capsule, popover mutual exclusion, route tabs, live SSE sync, effort reset, and reload persistence", async ({
    page,
    context,
    request,
    backendUrl,
    workerId,
  }) => {
    const deviceId = `models-${randomUUID().slice(0, 8)}`;
    const token = await enrollMachine(request, deviceId);
    const machine = await connectCatalogMachine(
      backendUrl,
      workerId,
      deviceId,
      token,
    );
    const tab2 = await context.newPage();

    try {
      await expect
        .poll(async () => {
          const response = await request.get("/api/timeline/machines");
          const body = await response.json();
          return body.machines?.find(
            (item: { device_id: string }) => item.device_id === deviceId,
          )?.control_channel_status;
        })
        .toBe("connected");

      // 1. Antigravity Console session starting on singleton variant gemini-4-hydrogen-xhigh.
      const agyRes = await request.post("/api/sessions/console", {
        data: {
          device_id: deviceId,
          provider: "antigravity",
          cwd: "/workspace/model-controls-e2e",
          project: "model-controls-e2e",
          model: "gemini-4-hydrogen-xhigh",
          launch_surface: "web",
        },
      });
      expect(agyRes.status(), await agyRes.text()).toBe(201);
      const agy = await agyRes.json();

      await page.goto(`/timeline/${agy.session_id}`);
      const modelChip = page.getByTestId("session-model-select");
      const effortChip = page.getByTestId("session-effort");
      await expect(modelChip.locator("summary")).toContainText("gemini-4-hydrogen");
      await expect(effortChip.locator("summary")).toContainText("xhigh");

      // Open a second tab on the same session to verify live SSE fan-out on PATCH /config.
      await tab2.goto(`/timeline/${agy.session_id}`);
      await expect(tab2.getByTestId("session-model-select").locator("summary")).toContainText(
        "gemini-4-hydrogen",
      );
      await expect(tab2.getByTestId("session-effort").locator("summary")).toContainText("xhigh");

      // Popover mutual exclusion: opening Model then Effort closes Model.
      await modelChip.locator("summary").click();
      await expect(modelChip).toHaveAttribute("open", "");
      await effortChip.locator("summary").click();
      await expect(effortChip).toHaveAttribute("open", "");
      await expect(modelChip).not.toHaveAttribute("open", "");

      // Switch to gemini-4-neon -> medium via inline effort pill; verify PATCH /config
      // fans out live to Tab 2 over SSE and persists across reload.
      await modelChip.locator("summary").click();
      const neonRow = modelChip.locator(".model-chip__option", {
        hasText: "gemini-4-neon",
      });
      await expect(neonRow).toBeVisible();
      const patchPromise = page.waitForResponse(
        (res) =>
          res.url().includes(`/sessions/${agy.session_id}/config`) &&
          res.request().method() === "PATCH" &&
          res.status() === 200,
      );
      await neonRow.getByRole("button", { name: "medium" }).click();
      await patchPromise;
      await expect(modelChip.locator("summary")).toContainText("gemini-4-neon");
      await expect(effortChip.locator("summary")).toContainText("medium");
      await expect(tab2.getByTestId("session-model-select").locator("summary")).toContainText(
        "gemini-4-neon",
      );
      await expect(tab2.getByTestId("session-effort").locator("summary")).toContainText("medium");

      await page.reload();
      await expect(
        page.getByTestId("session-model-select").locator("summary"),
      ).toContainText("gemini-4-neon");
      await expect(
        page.getByTestId("session-effort").locator("summary"),
      ).toContainText("medium");

      // 2. OMP multi-provider session: route tabs filter rows, route pill displays, and Effort -> Default clears effort.
      const ompRes = await request.post("/api/sessions/console", {
        data: {
          device_id: deviceId,
          provider: "omp",
          cwd: "/workspace/model-controls-e2e",
          project: "model-controls-e2e",
          model: "amazon-bedrock/global.openai.gpt-6.2-sol",
          effort: "xhigh",
          launch_surface: "web",
        },
      });
      expect(ompRes.status(), await ompRes.text()).toBe(201);
      const omp = await ompRes.json();

      await page.goto(`/timeline/${omp.session_id}`);
      const ompModel = page.getByTestId("session-model-select");
      const ompEffort = page.getByTestId("session-effort");
      await expect(ompModel.locator("summary")).toContainText("bedrock");
      await expect(ompModel.locator("summary")).toContainText(
        "global.openai.gpt-6.2-sol",
      );
      await expect(ompEffort.locator("summary")).toContainText("xhigh");

      // Route filter tabs narrow to cursor only.
      await ompModel.locator("summary").click();
      const cursorTab = ompModel.getByRole("button", { name: "cursor", exact: true });
      await expect(cursorTab).toBeVisible();
      await cursorTab.click();
      await expect(
        ompModel.getByRole("option", { name: /gemini-4-neon/ }),
      ).toBeVisible();
      await expect(
        ompModel.getByRole("option", { name: /global\.openai\.gpt-6\.2-sol/ }),
      ).toHaveCount(0);

      // Clear pinned effort back to CLI default via Effort -> Default and verify persistence across reload.
      // Because OMP's machine config names default effort "high", the chip displays the CLI default ("high")
      // while the server clears selected_effort to null and marks "Default" active in the menu.
      await ompEffort.locator("summary").click();
      const clearPatchPromise = page.waitForResponse(
        (res) =>
          res.url().includes(`/sessions/${omp.session_id}/config`) &&
          res.request().method() === "PATCH" &&
          res.status() === 200,
      );
      await ompEffort.getByRole("button", { name: /^Default/ }).click();
      await clearPatchPromise;

      await page.reload();
      const reloadedOmp = await (
        await request.get(`/api/timeline/sessions/${omp.session_id}`)
      ).json();
      expect(reloadedOmp.selected_effort).toBeNull();
      const reloadedOmpEffort = page.getByTestId("session-effort");
      await expect(reloadedOmpEffort.locator("summary")).toContainText("high");
      await reloadedOmpEffort.locator("summary").click();
      await expect(
        reloadedOmpEffort.getByRole("button", { name: /^Default/ }),
      ).toHaveAttribute("aria-pressed", "true");

      // 3. Claude session with no configured CLI default effort: clearing returns chip to "default".
      const claudeRes = await request.post("/api/sessions/console", {
        data: {
          device_id: deviceId,
          provider: "claude",
          cwd: "/workspace/model-controls-e2e",
          project: "model-controls-e2e",
          model: "opus",
          effort: "max",
          launch_surface: "web",
        },
      });
      expect(claudeRes.status(), await claudeRes.text()).toBe(201);
      const claude = await claudeRes.json();

      await page.goto(`/timeline/${claude.session_id}`);
      const claudeEffort = page.getByTestId("session-effort");
      await expect(claudeEffort.locator("summary")).toContainText("max");
      await claudeEffort.locator("summary").click();
      const claudeClearPatch = page.waitForResponse(
        (res) =>
          res.url().includes(`/sessions/${claude.session_id}/config`) &&
          res.request().method() === "PATCH" &&
          res.status() === 200,
      );
      await claudeEffort.getByRole("button", { name: /^Default/ }).click();
      await claudeClearPatch;

      await page.reload();
      const reloadedClaude = await (
        await request.get(`/api/timeline/sessions/${claude.session_id}`)
      ).json();
      expect(reloadedClaude.selected_effort).toBeNull();
      await expect(
        page.getByTestId("session-effort").locator("summary"),
      ).toContainText("default");
    } finally {
      await tab2.close();
      await machine.close();
    }
  });
});
