import { randomUUID } from "crypto";
import type { APIRequestContext, Page } from "@playwright/test";
import { WebSocket } from "ws";
import { test, expect } from "../fixtures";
import { resetDatabase } from "../test-utils";

type MachineCommand = {
  type: "command";
  command_id: string;
  session_id: string;
  command_type: string;
  payload: Record<string, unknown>;
};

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
): Promise<{ commands: MachineCommand[]; close: () => Promise<void> }> {
  const url = `${backendUrl.replace(/^http/, "ws")}/api/agents/control/ws?worker=${encodeURIComponent(workerId)}`;
  const socket = new WebSocket(url, { headers: { "X-Agents-Token": token } });
  const commands: MachineCommand[] = [];

  socket.on("message", (data) => {
    const message = JSON.parse(data.toString());
    if (message.type !== "command") return;
    commands.push(message as MachineCommand);
    socket.send(
      JSON.stringify({
        type: "command_result",
        command_id: message.command_id,
        ok: true,
        result: { accepted: true },
      }),
    );
  });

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
    commands,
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

async function readSession(request: APIRequestContext, sessionId: string) {
  const response = await request.get(`/api/timeline/sessions/${sessionId}`);
  expect(response.ok(), await response.text()).toBe(true);
  return response.json();
}

// A picker change is local until Send, so Send is what carries it to the
// server and on to the machine.
async function sendTurn(
  page: Page,
  machine: { commands: MachineCommand[] },
  sessionId: string,
): Promise<Record<string, unknown>> {
  await page.keyboard.press("Escape");
  await expect(page.getByRole("dialog", { name: "Model" })).toBeHidden();
  const composer = page.getByRole("textbox", { name: "Next instruction" });
  await composer.fill("go");
  await composer.press("Enter");
  const turnStart = () =>
    machine.commands.find(
      (command) =>
        command.command_type === "session.turn.start" &&
        command.session_id === sessionId,
    );
  await expect.poll(() => turnStart()?.session_id).toBe(sessionId);
  return turnStart()!.payload;
}

test.describe("Model, route, and reasoning controls", () => {
  test.beforeEach(async ({ request }) => {
    await resetDatabase(request);
  });

  test("combined capsule, recency order, reasoning control, live SSE sync, effort reset, and reload persistence", async ({
    browser,
    page,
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
    // Each app tab holds three SSE streams (sessions, machines, workspace).
    // Two pages in one browser saturate HTTP/1.1's six-connection-per-origin
    // pool against the Vite preview proxy, so the second tab gets its own
    // connection pool. SSE fan-out still crosses both browser clients.
    const tab2Context = await browser.newContext();
    const tab2 = await tab2Context.newPage();
    const configWrites: string[] = [];
    page.on("request", (req) => {
      if (req.method() === "PATCH" && req.url().endsWith("/config")) {
        configWrites.push(req.url());
      }
    });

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
      await expect(modelChip.locator("summary")).toContainText("gemini-4-hydrogen");
      await expect(modelChip.locator("summary")).toContainText("xhigh");

      // Open a second tab on the same session to verify live SSE fan-out of a sent pick.
      await tab2.goto(`/timeline/${agy.session_id}`);
      await expect(tab2.getByTestId("session-model-select").locator("summary")).toContainText(
        "gemini-4-hydrogen",
      );
      await expect(tab2.getByTestId("session-model-select").locator("summary")).toContainText("xhigh");

      // One combined capsule reveals the model dialog and the reasoning control.
      await modelChip.locator("summary").click();
      await expect(modelChip).toHaveAttribute("open", "");
      const modelDialog = page.getByRole("dialog", { name: "Model" });
      await expect(modelDialog).toBeVisible();
      const reasoning = page.getByTestId("session-effort");
      await expect(reasoning).toBeVisible();

      // Switch to gemini-4-neon, then medium in the reasoning control. The pick stays in
      // this composer until Send, which fans it out to Tab 2 over SSE and persists it.
      const neonRow = modelDialog.locator(".model-chip__option", {
        hasText: "gemini-4-neon",
      });
      await expect(neonRow).toBeVisible();
      await neonRow.locator(".model-chip__option-main").click();
      // Modal stays open so reasoning can be adjusted immediately (matches iOS).
      await expect(modelDialog).toBeVisible();
      await expect(modelChip.locator("summary")).toContainText("gemini-4-neon");
      const effortSlider = reasoning.getByRole("slider", { name: /Reasoning effort for/ });
      await expect(effortSlider).toBeVisible();
      await reasoning.getByRole("button", { name: "medium", exact: true }).click();
      await expect(effortSlider).toHaveAttribute("aria-valuetext", "medium");
      await expect(
        reasoning.getByRole("button", { name: "medium", exact: true }),
      ).toHaveAttribute("aria-pressed", "true");
      await expect(modelChip.locator("summary")).toContainText("medium");
      expect((await readSession(request, agy.session_id)).selected_model).toBe(
        "gemini-4-hydrogen-xhigh",
      );
      await expect(tab2.getByTestId("session-model-select").locator("summary")).toContainText(
        "gemini-4-hydrogen",
      );

      // Pin gemini-4-neon and verify the pin persists across reload via user preferences.
      const pinPut = page.waitForResponse(
        (res) =>
          res.url().includes("/api/timeline/model-preferences") &&
          res.request().method() === "PUT" &&
          res.status() === 200,
      );
      const pinNeonRow = modelDialog.locator(".model-chip__option", {
        hasText: "gemini-4-neon",
      });
      await pinNeonRow.locator(".model-chip__option-pin").click();
      await pinPut;

      expect((await sendTurn(page, machine, agy.session_id)).model).toBe(
        "gemini-4-neon-medium",
      );
      await expect(tab2.getByTestId("session-model-select").locator("summary")).toContainText(
        "gemini-4-neon",
      );
      await expect(tab2.getByTestId("session-model-select").locator("summary")).toContainText("medium");

      await page.reload();
      await expect(
        page.getByTestId("session-model-select").locator("summary"),
      ).toContainText("gemini-4-neon");
      await expect(
        page.getByTestId("session-model-select").locator("summary"),
      ).toContainText("medium");
      await page.getByTestId("session-model-select").locator("summary").click();
      await expect(
        page
          .getByRole("dialog", { name: "Model" })
          .locator(".model-chip__option", { hasText: "gemini-4-neon" })
          .locator(".model-chip__option-pin"),
      ).toHaveAttribute("aria-pressed", "true");

      // 2. OMP multi-provider session: one list shows every route, and Default clears effort.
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
      await expect(ompModel.locator("summary")).toContainText("bedrock");
      await expect(ompModel.locator("summary")).toContainText(
        "global.openai.gpt-6.2-sol",
      );
      await expect(ompModel.locator("summary")).toContainText("xhigh");

      // No route tabs: both upstream routes are visible in the same list.
      await ompModel.locator("summary").click();
      const ompDialog = page.getByRole("dialog", { name: "Model" });
      await expect(
        ompDialog.getByRole("option", { name: /^gemini-4-neon\b/ }),
      ).toBeVisible();
      await expect(
        ompDialog.getByRole("option", { name: /global\.openai\.gpt-6\.2-sol/ }),
      ).toBeVisible();

      // Clear pinned effort back to CLI default via the reasoning control, Send, and verify persistence across reload.
      // Because OMP's machine config names default effort "high", the capsule displays "high" while the
      // server clears selected_effort to null and marks Default active in the picker.
      const ompReasoning = page.getByTestId("session-effort");
      await ompReasoning.getByRole("button", { name: "Default" }).click();
      expect((await readSession(request, omp.session_id)).selected_effort).toBe("xhigh");
      expect((await sendTurn(page, machine, omp.session_id)).effort).toBeUndefined();

      await page.reload();
      const reloadedOmp = await (
        await request.get(`/api/timeline/sessions/${omp.session_id}`)
      ).json();
      expect(reloadedOmp.selected_effort).toBeNull();
      const reloadedOmpModel = page.getByTestId("session-model-select");
      await expect(reloadedOmpModel.locator("summary")).toContainText("high");
      await reloadedOmpModel.locator("summary").click();
      await expect(
        page.getByTestId("session-effort").getByRole("button", { name: "Default" }),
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
      const claudeModel = page.getByTestId("session-model-select");
      await expect(claudeModel.locator("summary")).toContainText("max");
      await claudeModel.locator("summary").click();
      await page.getByTestId("session-effort").getByRole("button", { name: "Default" }).click();
      expect((await readSession(request, claude.session_id)).selected_effort).toBe("max");
      expect((await sendTurn(page, machine, claude.session_id)).effort).toBeUndefined();

      await page.reload();
      const reloadedClaude = await (
        await request.get(`/api/timeline/sessions/${claude.session_id}`)
      ).json();
      expect(reloadedClaude.selected_effort).toBeNull();
      await expect(
        page.getByTestId("session-model-select").locator("summary"),
      ).toContainText("default");
      expect(configWrites).toEqual([]);
    } finally {
      await tab2Context.close();
      await machine.close();
    }
  });
});
