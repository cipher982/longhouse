import { useCallback, useState } from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { ApiError } from "@/shared/api/base";
import { describe, expect, it, beforeEach, vi } from "vitest";
import { SessionChat, type SessionChatTarget } from "../SessionChat";
import { clearComposerDrafts } from "../composerDraft";
import * as inputStorage from "../inputOutboxStorage";
import type { QueuedInputSummary, SessionLockInfo } from "@/shared/api/index";
import type { InputRow } from "@/shared/session/model/inputRows";
import type { TimelineItem } from "@/shared/session/model";
import { makeSessionStateFacts } from "@/shared/test/sessionState";
import { serveDelivery, withDelivery } from "@/shared/test/serverDelivery";
import type { OutboxEntry } from "../../OutboxRow";
import { HOST_LINK_COPY } from "@/shared/hostLink/copy";
import { hostLinkStore } from "@/shared/hostLink/store";

const { requestMock } = vi.hoisted(() => ({
  requestMock: vi.fn(),
}));

const { writeTextMock } = vi.hoisted(() => ({
  writeTextMock: vi.fn(),
}));

vi.mock("@/shared/api/base", () => {
  class ApiError extends Error {
    readonly status: number;
    readonly url: string;
    readonly body: unknown;
    constructor({
      url,
      status,
      body,
    }: {
      url: string;
      status: number;
      body: unknown;
    }) {
      super(`Request failed (${status})`);
      this.name = "ApiError";
      this.status = status;
      this.url = url;
      this.body = body;
    }
  }
  return {
    buildUrl: (path: string) => path,
    // The server fills each receipt's `delivery`; fixtures state the facts.
    request: (...args: unknown[]) => {
      const answer = requestMock(...args);
      return answer instanceof Promise ? answer.then(serveDelivery) : serveDelivery(answer);
    },
    ApiError,
  };
});

vi.mock("../imageCompression", () => ({
  ImageCompressionError: class ImageCompressionError extends Error {},
  compressImageForUpload: vi.fn(async (file: File) => ({
    blob: file,
    byteSize: file.size,
    mimeType: file.type,
  })),
}));

function makeSession(
  overrides: Partial<SessionChatTarget> = {},
): SessionChatTarget {
  return {
    id: "sess-1",
    project: "zerg",
    provider: "claude",
    device_id: null,
    session_state: makeSessionStateFacts({
      access: "live_control",
      interruptAvailable: true,
    }),
    ...overrides,
  };
}

function waitForDuration(milliseconds: number): Promise<void> {
  const { promise, resolve } = Promise.withResolvers<void>();
  setTimeout(resolve, milliseconds);
  return promise;
}

/** The entries SessionChat last reported for the transcript to render. */
function lastOutbox(mock: ReturnType<typeof vi.fn>): OutboxEntry[] {
  const calls = mock.mock.calls;
  return (calls[calls.length - 1]?.[0] ?? []) as OutboxEntry[];
}

function renderSessionChat(
  props: Partial<React.ComponentProps<typeof SessionChat>> = {},
  options: { queryClient?: QueryClient } = {},
) {
  const queryClient =
    options.queryClient ??
    new QueryClient({
      defaultOptions: {
        queries: { retry: false },
      },
    });

  // One stable callback for the life of the render, as SessionDetailPage
  // passes; it forwards to the newest callback a test supplied.
  let forwardOutbox = props.onOutboxChange;
  const onOutboxChange = vi.fn((entries: OutboxEntry[]) => {
    forwardOutbox?.(entries);
  });
  const defaultProps: React.ComponentProps<typeof SessionChat> = {
    session: makeSession(),
    ...props,
    onOutboxChange,
  };

  const renderResult = render(
    <QueryClientProvider client={queryClient}>
      <SessionChat {...defaultProps} />
    </QueryClientProvider>,
  );

  return {
    queryClient,
    ...renderResult,
    onOutboxChange,
    /** The send rows the transcript would show now. */
    outbox: () => lastOutbox(onOutboxChange),
    rerenderSessionChat(
      nextProps: Partial<React.ComponentProps<typeof SessionChat>>,
    ) {
      if (nextProps.onOutboxChange) forwardOutbox = nextProps.onOutboxChange;
      renderResult.rerender(
        <QueryClientProvider client={queryClient}>
          <SessionChat {...defaultProps} {...nextProps} onOutboxChange={onOutboxChange} />
        </QueryClientProvider>,
      );
    },
  };
}

/** The projection's input rows for these receipts: at the tail, unless the server anchored them. */
function inputRowsOf(
  receipts: QueuedInputSummary[],
  placement: { placement: "anchored" | "tail"; after: number } = { placement: "tail", after: -1 },
): InputRow[] {
  return receipts.map((input) => ({ input: withDelivery(input), ...placement }));
}

/** A saved user row as a loaded page holds it. */
function loadedUserRow(id: number, timestamp = "2026-10-07T05:00:00Z"): TimelineItem {
  return {
    kind: "message",
    event: {
      id,
      role: "user",
      content_text: `row ${id}`,
      tool_name: null,
      tool_input_json: null,
      tool_output_text: null,
      tool_call_id: null,
      timestamp,
      in_active_context: true,
      is_head_branch: true,
    },
  };
}

function makeLonghouseUserItem({
  sessionInputId,
  clientRequestId,
  text = "server projected text",
  authoredVia = "longhouse",
}: {
  sessionInputId?: number | null;
  clientRequestId?: string | null;
  text?: string;
  authoredVia?: "longhouse" | "terminal" | null;
}): TimelineItem {
  return {
    kind: "message",
    event: {
      id: 99,
      role: "user",
      content_text: text,
      tool_name: null,
      tool_input_json: null,
      tool_output_text: null,
      tool_call_id: null,
      timestamp: "2026-05-15T20:00:00Z",
      in_active_context: true,
      is_head_branch: true,
      input_origin: authoredVia
        ? {
            authored_via: authoredVia,
            session_input_id: sessionInputId,
            client_request_id: clientRequestId,
          }
        : null,
    },
  };
}

describe("SessionChat", () => {
  beforeEach(() => {
    hostLinkStore.observeLifecycle({
      state: "serving",
      runtime_epoch: "session-chat-test",
    });
    window.sessionStorage.clear();
    clearComposerDrafts();
    requestMock.mockReset();
    writeTextMock.mockReset();
    writeTextMock.mockResolvedValue(undefined);
    requestMock.mockImplementation((path: string) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });
    Object.defineProperty(globalThis.navigator, "clipboard", {
      configurable: true,
      value: { writeText: writeTextMock },
    });
    Object.defineProperty(window.HTMLElement.prototype, "scrollIntoView", {
      configurable: true,
      value: vi.fn(),
    });
    URL.createObjectURL = vi.fn(() => "blob:test-preview");
    URL.revokeObjectURL = vi.fn();
    window.localStorage.clear();
  });

  it("warns above the composer when the machine reports the provider signed out, and still sends", async () => {
    const posted: string[] = [];
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        const body = JSON.parse(String(init.body ?? "{}")) as { client_request_id?: string; text?: string };
        posted.push(String(body.client_request_id));
        return Promise.resolve({
          outcome: "sent",
          input_id: 1,
          intent: "auto",
          client_request_id: body.client_request_id,
          queued: [],
        });
      }
      if (String(path).includes("/inputs")) return Promise.resolve([]);
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });
    const notice = "Codex on cube-ws needs you to sign in again. Sign in there, or messages will not reach Codex.";
    const user = userEvent.setup();
    const view = renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({ provider: "codex", device_id: "cube-ws", provider_sign_in_notice: notice }),
    });

    expect(screen.getByTestId("session-chat-sign-in-notice")).toHaveTextContent(notice);
    await user.type(screen.getByRole("textbox"), "send anyway");
    await user.click(screen.getByRole("button", { name: /send/i }));
    await waitFor(() => expect(posted).toHaveLength(1));

    view.rerenderSessionChat({ session: makeSession({ provider: "codex", device_id: "cube-ws", provider_sign_in_notice: null }) });
    expect(screen.queryByTestId("session-chat-sign-in-notice")).not.toBeInTheDocument();
  });

  it("shows the Console model chip and sends its selected model", async () => {
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (String(path).endsWith("/machines/cinder/models")) {
        return Promise.resolve({
          device_id: "cinder",
          providers: [{ provider: "codex", default: null, models: [
              { source: "history", model: "gpt-5.6-luna", last_used_at: "2026-09-25T12:00:00Z" },
  ] }],
        });
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        const body = JSON.parse(String(init.body ?? "{}")) as {
          client_request_id?: string;
        };
        return Promise.resolve({
          outcome: "sent",
          input_id: 1,
          intent: "auto",
          client_request_id: body.client_request_id,
          queued: [],
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const user = userEvent.setup();
    renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({
        device_id: "cinder",
        provider: "codex",
        selected_model: "gpt-5.5",
        session_state: makeSessionStateFacts({
          access: "live_control",
          mode: "console",
        }),
      }),
    });

    expect(await screen.findByTestId("session-model-select")).toHaveTextContent(
      "gpt-5.5",
    );
    await user.click(
      screen.getByTestId("session-model-select").querySelector("summary")!,
    );
    await waitFor(() =>
      expect(screen.getByRole("option", { name: /gpt-5\.6-luna/ })).toBeInTheDocument(),
    );
    await user.click(screen.getByRole("option", { name: /gpt-5\.6-luna/ }));
    await user.type(
      screen.getByRole("textbox", { name: "Next instruction" }),
      "Continue with this model",
    );
    await user.click(screen.getByRole("button", { name: /send/i }));

    await waitFor(() => {
      const inputCall = requestMock.mock.calls.find(
        ([path, init]) =>
          String(path).endsWith("/input") &&
          (init as RequestInit | undefined)?.method === "POST",
      );
      expect(inputCall).toBeTruthy();
      expect(JSON.parse(String((inputCall?.[1] as RequestInit).body))).toMatchObject({
        model: "gpt-5.6-luna",
      });
    });
  });

  it("shows the effort the Console session was launched with beside the model", async () => {
    requestMock.mockImplementation((path: string) => {
      if (String(path).endsWith("/lock")) return Promise.resolve({ locked: false, fork_available: false });
      if (String(path).endsWith("/models")) return Promise.resolve({ device_id: "cinder", providers: [] });
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });
    renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({
        device_id: "cinder",
        provider: "claude",
        selected_model: "claude-opus-5-5",
        selected_effort: "xhigh",
        session_state: makeSessionStateFacts({ access: "live_control", mode: "console" }),
      }),
    });
    const modelChip = await screen.findByTestId("session-model-select");
    expect(modelChip.querySelector("summary")).toHaveTextContent("claude-opus-5-5");
    expect(modelChip.querySelector("summary")).toHaveTextContent("xhigh");
    expect(screen.queryByTestId("session-effort")?.tagName).not.toBe("DETAILS");
  });

  it("searches models, corrects a mistyped id, and cautions on an unlisted one", async () => {
    requestMock.mockImplementation((path: string) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (String(path).endsWith("/machines/cinder/models")) {
        return Promise.resolve({
          device_id: "cinder",
          providers: [
            {
              provider: "codex",
              default: null,
              models: [
                { source: "machine", model: "gpt-5.6-luna", label: "GPT-5.6-Luna", device_id: "cinder", last_used_at: null },
                { source: "machine", model: "gpt-6.1-sol", label: "GPT-6.1-Sol", device_id: "cinder", last_used_at: null },
              ],
            },
          ],
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const user = userEvent.setup();
    renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({
        device_id: "cinder",
        provider: "codex",
        selected_model: "gpt-6.1-sol",
        session_state: makeSessionStateFacts({ access: "live_control", mode: "console" }),
      }),
    });

    const chip = await screen.findByTestId("session-model-select");
    await user.click(chip.querySelector("summary")!);
    await waitFor(() => expect(screen.getByRole("option", { name: /GPT-5\.6-Luna/ })).toBeInTheDocument());
    const input = screen.getByTestId("session-model-select-input");

    // Typing filters and never sets the model by itself.
    await user.type(input, "sol");
    expect(screen.queryByRole("option", { name: /GPT-5\.6-Luna/ })).not.toBeInTheDocument();
    expect(chip).toHaveTextContent("GPT-6.1-Sol");

    // A dotted spelling of a listed id is offered as that id, and Enter takes it.
    await user.clear(input);
    await user.type(input, "gpt-5.6.luna");
    expect(screen.getByText("Did you mean")).toBeInTheDocument();
    await user.keyboard("{Enter}");
    expect(chip).toHaveTextContent("GPT-5.6-Luna");
    expect(chip.open).toBe(true);

    // An id no row has is still usable, with a caution, and the chip keeps flagging it.
    await user.type(screen.getByTestId("session-model-select-input"), "gpt-7-preview");
    expect(screen.getByTestId("session-model-select-custom")).toHaveTextContent("Not on cinder's list");
    await user.click(screen.getByTestId("session-model-select-custom"));
    expect(chip).toHaveTextContent("gpt-7-preview");
    expect(chip.querySelector(".model-chip__caution-dot")).not.toBeNull();
  });

  it("continues a quota failure with the reviewed history, new model and original worktree", async () => {
    const user = userEvent.setup();
    const state = makeSessionStateFacts({ access: "live_control", mode: "console" });
    state.run = { lifecycle: "ended", end_reason: "provider_quota_exceeded" };
    const onContinued = vi.fn();
    const sent: Record<string, unknown>[] = [];
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (path.endsWith("/lock")) return Promise.resolve({ locked: false, fork_available: false });
      if (path.endsWith("/models")) return Promise.resolve({ providers: [
        { provider: "codex", models: [{ model: "test-model", label: "Test model" }] },
      ] });
      if (path.endsWith("/continuation-brief")) return Promise.resolve({ text: "Reviewed proposal", digest: "hash", estimated_tokens: 12 });
      if (path.endsWith("/continuations")) {
        sent.push(JSON.parse(String(init?.body)));
        if (sent.length === 1) return Promise.reject(new Error("Timed out"));
        return Promise.resolve({ session_id: "child" });
      }
      return Promise.reject(new Error("Unexpected request " + path));
    });
    renderSessionChat({
      chatMode: "managed_local", onContinued,
      session: makeSession({ device_id: "desk", cwd: "/original", selected_model: "old-model", worktree: { path: "/work" }, session_state: state }),
      continuationTargets: [{
        device_id: "desk", machine_name: "Desk", online: true, is_origin: true, mechanism: "in_place",
        default_cwd: "/original", workspaces: [], provider_available: false, other_providers: ["codex", "pi"],
      }],
    });
    const draft = screen.getByRole("textbox", { name: "Next instruction" });
    await user.type(draft, "Finish the work");
    await user.click(screen.getByTestId("session-agent-recovery"));
    expect(await screen.findByLabelText("First message")).toHaveValue("Finish the work");
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    expect(draft).toHaveValue("Finish the work");
    await user.click(screen.getByTestId("session-agent-chip"));
    await user.click(screen.getByTestId("session-agent-option-codex"));
    expect(screen.getByRole("heading", { name: "Fork to Codex" })).toBeVisible();
    await user.click(await screen.findByText(/Review handoff/));
    expect(screen.getByText("Reviewed proposal")).toBeVisible();
    await user.selectOptions(screen.getByLabelText("Model"), "test-model");
    const submit = screen.getByRole("button", { name: "Fork to Codex" });
    await user.click(submit);
    expect(await screen.findByText("Timed out")).toBeVisible();
    await user.click(submit);
    await waitFor(() => expect(onContinued).toHaveBeenCalledWith("child"));
    expect(sent[0]).toEqual(sent[1]);
    expect(sent[0]).toMatchObject({ target_provider: "codex", target_device_id: "desk", target_cwd: "/work",
      message: "Finish the work", handoff_digest: "hash", model: "test-model" });
  });

  it.each([
    ["an id that is one of a row's effort variants", { recommended_model: "gem-high" }, "gem-high", undefined, "Gem · high"],
    ["a model with its effort beside it", { recommended_model: "plain", recommended_effort: "high" }, "plain", "high", "Plain · high"],
  ])("starts a fork on %s", async (_name, recommended, model, effort, shown) => {
    const user = userEvent.setup();
    const state = makeSessionStateFacts({ access: "live_control", mode: "console" });
    state.run = { lifecycle: "ended", end_reason: "provider_quota_exceeded" };
    const sent: Record<string, unknown>[] = [];
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (path.endsWith("/lock")) return Promise.resolve({ locked: false, fork_available: false });
      if (path.endsWith("/models")) return Promise.resolve({ providers: [{ provider: "codex", ...recommended, models: [
        { model: "gem-low", label: "Gem", source: "machine", efforts: ["low", "high"], effort_variants: { low: "gem-low", high: "gem-high" } },
        { model: "plain", label: "Plain", source: "machine", efforts: ["low", "high"] },
      ] }] });
      if (path.endsWith("/continuation-brief")) return Promise.resolve({ text: "Proposal", digest: "hash", estimated_tokens: 12 });
      if (path.endsWith("/continuations")) {
        sent.push(JSON.parse(String(init?.body)));
        return Promise.resolve({ session_id: "child" });
      }
      return Promise.reject(new Error("Unexpected request " + path));
    });
    renderSessionChat({
      chatMode: "managed_local", onContinued: vi.fn(),
      session: makeSession({ device_id: "desk", cwd: "/work", session_state: state }),
      continuationTargets: [{
        device_id: "desk", machine_name: "Desk", online: true, is_origin: true, mechanism: "in_place",
        default_cwd: "/work", workspaces: [], provider_available: false, other_providers: ["codex"],
      }],
    });
    await user.click(screen.getByTestId("session-agent-recovery"));
    await waitFor(() => expect(screen.getByLabelText("Model")).toHaveDisplayValue(shown));
    const submit = screen.getByRole("button", { name: "Fork to Codex" });
    await waitFor(() => expect(submit).toBeEnabled());
    await user.click(submit);
    await waitFor(() => expect(sent).toHaveLength(1));
    expect(sent[0].model).toBe(model);
    expect(sent[0].effort).toBe(effort);
  });

  it("hides the standalone fork button on healthy live Helm sessions and forks agents from the bottom dropdown", async () => {
    const user = userEvent.setup();
    const state = makeSessionStateFacts({ access: "live_control", mode: "helm" });
    const onContinued = vi.fn();
    requestMock.mockImplementation((path: string) => {
      if (path.endsWith("/lock")) return Promise.resolve({ locked: false, fork_available: false });
      if (path.endsWith("/models")) return Promise.resolve({ providers: [] });
      if (path.endsWith("/continuation-brief")) {
        return Promise.resolve({ text: "Current Helm handoff", digest: "digest-helm", estimated_tokens: 42 });
      }
      return Promise.reject(new Error("Unexpected request " + path));
    });

    renderSessionChat({
      chatMode: "managed_local",
      onContinued,
      session: makeSession({
        provider: "claude",
        device_id: "cinder",
        cwd: "/Users/davidrose/git/zerg",
        capabilities: {
          composer_enabled: true,
          input_mode: "helm",
          can_send_input: true,
          target_machine_name: "cinder",
          target_machine_online: true,
        },
        session_state: state,
      }),
      continuationTargets: [
        {
          device_id: "cinder",
          machine_name: "cinder",
          online: true,
          is_origin: true,
          mechanism: "in_place",
          default_cwd: "/Users/davidrose/git/zerg",
          workspaces: [],
          provider_available: true,
          other_providers: ["codex", "pi"],
        },
      ],
    });

    expect(screen.queryByTestId("session-agent-recovery")).toBeNull();
    // Machine chip only shows machines, never agent options.
    await user.click(screen.getByTestId("session-machine-chip"));
    expect(screen.queryByTestId("session-agent-options")).toBeNull();
    // Dedicated agent chip shows current + forkable agents.
    await user.click(screen.getByTestId("session-agent-chip"));
    expect(screen.queryByTestId("session-machine-popover")).toBeNull();
    expect(screen.getByTestId("session-agent-options")).toHaveTextContent("Claude");
    await user.click(screen.getByTestId("session-agent-option-pi"));
    expect(await screen.findByRole("heading", { name: "Fork to Pi" })).toBeVisible();
    expect(screen.getByLabelText("Agent")).toHaveValue("pi");
  });

  it("offers another model only when the provider said the model was unavailable", async () => {
    requestMock.mockImplementation((path: string) => {
      if (String(path).endsWith("/lock")) return Promise.resolve({ locked: false, fork_available: false });
      if (String(path).endsWith("/machines/cinder/models")) return Promise.resolve({ device_id: "cinder", providers: [] });
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });
    const user = userEvent.setup();
    const failedState = makeSessionStateFacts({ access: "live_control", mode: "console" });
    failedState.presentation = {
      ...failedState.presentation,
      primary: { key: "provider_model_unavailable", label: "Model unavailable", tone: "blocked", observed_at: "2026-12-08T03:20:00Z" },
    };
    renderSessionChat({
      chatMode: "managed_local",
      timelineItems: [
        {
          kind: "message",
          event: { id: 1, role: "user", content_text: "Fix the picker please", timestamp: "2026-12-08T03:19:00Z" },
        } as unknown as TimelineItem,
      ],
      session: makeSession({
        device_id: "cinder",
        provider: "claude",
        selected_model: "claude-opus-5.5",
        session_state: failedState,
      }),
    });

    expect(await screen.findByTestId("session-model-recovery")).toHaveTextContent("Model unavailable.");
    await user.click(screen.getByTestId("session-model-recovery-action"));
    expect(screen.getByRole("textbox", { name: "Next instruction" })).toHaveValue("Fix the picker please");
    expect(screen.getByTestId("session-model-select")).toHaveAttribute("open");
  });

  it("explains when the local provider CLI needs an update and still offers model recovery", async () => {
    requestMock.mockImplementation((path: string) => {
      if (String(path).endsWith("/lock")) return Promise.resolve({ locked: false, fork_available: false });
      if (String(path).endsWith("/machines/cinder/models")) return Promise.resolve({ device_id: "cinder", providers: [] });
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });
    const failedState = makeSessionStateFacts({ access: "live_control", mode: "console" });
    failedState.presentation = {
      ...failedState.presentation,
      primary: { key: "provider_error", label: "CLI update needed", tone: "blocked", observed_at: "2026-12-08T03:20:00Z" },
    };
    failedState.run = {
      ...(failedState.run ?? { state: "ended" as const }),
      end_reason: "provider_update_required",
    };
    renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({
        device_id: "cinder",
        provider: "claude",
        selected_model: "claude-fable-5-2",
        session_state: failedState,
      }),
    });

    const banner = await screen.findByTestId("session-model-recovery");
    expect(banner).toHaveTextContent("CLI update needed.");
    expect(banner).toHaveTextContent("Update Claude on cinder");
    expect(screen.getByTestId("session-model-recovery-action")).toBeInTheDocument();
  });

  it.each([
    ["a crash", { key: "provider_error", label: "Provider crashed", tone: "blocked" }, false],
    ["a generic failed run", { key: "ended", label: "Run failed", tone: "blocked" }, false],
    ["a turn that is running", { key: "provider_model_unavailable", label: "Model unavailable", tone: "blocked" }, true],
  ])("does not blame the model for %s", async (_case, primary, running) => {
    requestMock.mockImplementation((path: string) => {
      if (String(path).endsWith("/machines/cinder/models")) return Promise.resolve({ device_id: "cinder", providers: [] });
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });
    const state = makeSessionStateFacts({
      access: "live_control",
      mode: "console",
      activity: running ? "executing" : "quiescent",
    });
    state.presentation = { ...state.presentation, primary: { ...primary, observed_at: "2026-12-08T03:20:00Z" } };
    renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({ device_id: "cinder", provider: "omp", selected_model: "gemini-4-neon", session_state: state }),
    });

    await screen.findByRole("textbox", { name: "Next instruction" });
    await waitFor(() => expect(screen.queryByTestId("session-model-recovery")).toBeNull());
  });

  it("hydrates a late session model without replacing a user's multipart choice", async () => {
    const user = userEvent.setup();
    let multipartBody: FormData | null = null;
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      const requestPath = String(path);
      if (requestPath.endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (requestPath.endsWith("/machines/cinder/models")) {
        return Promise.resolve({
          device_id: "cinder",
          providers: [{ provider: "codex", default: null, models: [
              { source: "history", model: "gpt-5.6-luna", last_used_at: "2026-09-25T12:00:00Z" },
              { source: "history", model: "gpt-5.5", last_used_at: "2026-09-24T12:00:00Z" },
              { source: "history", model: "gpt-5.4-mini", last_used_at: "2026-09-23T12:00:00Z" },
  ] }],
        });
      }
      if (
        requestPath.endsWith("/inputs-multipart") &&
        init?.method === "POST"
      ) {
        multipartBody = init.body as FormData;
        return Promise.resolve({
          disposition: "accepted",
          outcome: "sent",
          intent: "auto",
          client_request_id: multipartBody.get("client_request_id"),
          queued: [],
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const consoleSession = (selected_model?: string) =>
      makeSession({
        device_id: "cinder",
        provider: "codex",
        origin_kind: "console",
        selected_model,
        capabilities: { attach_images: true },
        session_state: makeSessionStateFacts({
          access: "live_control",
          mode: "console",
        }),
      });
    const view = renderSessionChat({
      chatMode: "managed_local",
      timelineItems: [],
      session: consoleSession(),
    });
    await screen.findByTestId("session-model-select");

    view.rerenderSessionChat({ session: consoleSession("gpt-5.4-mini") });
    await waitFor(() =>
      expect(screen.getByTestId("session-model-select")).toHaveTextContent(
        "gpt-5.4-mini",
      ),
    );
    await user.click(
      screen.getByTestId("session-model-select").querySelector("summary")!,
    );
    await waitFor(() =>
      expect(screen.getByRole("option", { name: /gpt-5\.6-luna/ })).toBeInTheDocument(),
    );
    await user.click(screen.getByRole("option", { name: /gpt-5\.6-luna/ }));

    view.rerenderSessionChat({ session: consoleSession("gpt-5.5") });
    await waitFor(() =>
      expect(screen.getByTestId("session-model-select")).toHaveTextContent(
        "gpt-5.6-luna",
      ),
    );

    const input = view.container.querySelector(
      'input[type="file"]',
    ) as HTMLInputElement | null;
    expect(input).toBeTruthy();
    await user.upload(
      input!,
      new File([new Uint8Array([1, 2, 3])], "reference.png", {
        type: "image/png",
      }),
    );
    await user.type(
      screen.getByRole("textbox", { name: "Next instruction" }),
      "use the chosen model",
    );
    await user.click(screen.getByRole("button", { name: /send/i }));

    await waitFor(() => expect(multipartBody).not.toBeNull());
    expect(multipartBody?.get("model")).toBe("gpt-5.6-luna");
    expect(multipartBody?.get("text")).toBe("use the chosen model");
  });
  it("lets a user stage images while a turn runs and send them into it", async () => {
    const user = userEvent.setup();
    const view = renderSessionChat({
      chatMode: "managed_local",
      canSteerActiveTurn: true,
      canFollowUp: true,
      session: makeSession({
        device_id: "cinder",
        provider: "omp",
        capabilities: { attach_images: true },
        session_state: makeSessionStateFacts({
          activity: "executing",
          access: "live_control",
          interruptAvailable: true,
        }),
      }),
    });
    const input = view.container.querySelector(
      'input[type="file"]',
    ) as HTMLInputElement | null;
    expect(input).toBeTruthy();
    expect(screen.getByRole("button", { name: "Attach images" })).toBeEnabled();
    await user.upload(
      input!,
      new File([new Uint8Array([1, 2, 3])], "reference.png", {
        type: "image/png",
      }),
    );
    await user.type(
      screen.getByRole("textbox", { name: "Next instruction" }),
      "look at this",
    );
    // The image is staged and sendable mid-turn (steer).
    expect(
      await screen.findByRole("button", { name: "Remove reference.png" }),
    ).toBeInTheDocument();
    expect(
      view.container.querySelector('button[type="submit"]'),
    ).toBeEnabled();
  });
  it("expires turn-specific actions without another update while retaining the draft", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-09-10T12:00:00Z"));
    const view = renderSessionChat({
      chatMode: "managed_local",
      canSteerActiveTurn: true,
      canFollowUp: true,
      session: makeSession({
        session_state: makeSessionStateFacts({
          activity: "executing",
          access: "live_control",
          interruptAvailable: true,
          activityValidUntil: "2026-09-10T12:00:01.500Z",
        }),
      }),
    });
    try {
      const draft = screen.getByRole("textbox");
      fireEvent.change(draft, { target: { value: "Keep this instruction" } });
      draft.focus();
      expect(screen.getByRole("button", { name: "Follow up" })).toBeEnabled();
      await act(async () => {
        await vi.advanceTimersByTimeAsync(3_000);
      });
      expect(
        screen.queryByRole("button", { name: "Follow up" }),
      ).not.toBeInTheDocument();
      expect(screen.getByRole("button", { name: "Send" })).toBeEnabled();
      expect(screen.getByRole("textbox")).toBe(draft);
      expect(draft).toHaveValue("Keep this instruction");
      expect(draft).toHaveFocus();
    } finally {
      view.unmount();
      vi.useRealTimers();
    }
  });
  it("retains an editable draft when control is revoked without allowing a send", async () => {
    const user = userEvent.setup();
    const view = renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({
        session_state: makeSessionStateFacts({
          activity: "executing",
          access: "live_control",
          interruptAvailable: true,
        }),
      }),
      canSteerActiveTurn: true,
      canFollowUp: true,
    });
    const draft = screen.getByRole("textbox");
    await user.type(draft, "Preserve this instruction");
    view.rerenderSessionChat({
      composerDisabledReason: "Answer in the terminal first.",
    });
    expect(screen.getByRole("textbox")).toBe(draft);
    expect(draft).toHaveFocus();
    expect(draft).toHaveValue("Preserve this instruction");
    expect(screen.getByRole("button", { name: "Send" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Follow up" })).toBeDisabled();
    view.rerenderSessionChat({ composerDisabledReason: null });
    expect(screen.getByRole("textbox")).toBe(draft);
    expect(draft).toHaveValue("Preserve this instruction");
  });

  it("shows recovery after a live composer becomes unavailable and restores its draft", async () => {
    const user = userEvent.setup();
    const view = renderSessionChat({ chatMode: "managed_local" });
    await user.type(screen.getByRole("textbox"), "Keep this instruction");

    view.rerenderSessionChat({
      composerDisabledReason: "The run ended.",
      composerDisabledAction: <button type="button">Show resume command</button>,
    });

    expect(screen.getByRole("button", { name: "Show resume command" })).toBeEnabled();
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();

    view.rerenderSessionChat({
      composerDisabledReason: null,
      composerDisabledAction: null,
    });

    expect(screen.getByRole("textbox")).toHaveValue("Keep this instruction");
    expect(screen.queryByRole("button", { name: "Show resume command" })).not.toBeInTheDocument();
  });

  it("shows a manual interrupt affordance for stalled managed sessions", async () => {
    const user = userEvent.setup();
    let interruptCalls = 0;
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: true, fork_available: true });
      }
      if (String(path).endsWith("/interrupt-live") && init?.method === "POST") {
        interruptCalls += 1;
        return Promise.resolve({
          interrupt_dispatched: true,
          confirmed_stopped: false,
          session_id: "sess-1",
          exit_code: 0,
          error: null,
          released_lock: true,
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    renderSessionChat({
      chatMode: "managed_local",
      canFollowUp: true,
      session: makeSession({
        session_state: makeSessionStateFacts({
          activity: "stalled",
          access: "live_control",
          interruptAvailable: true,
        }),
      }),
    });

    const recovery = await screen.findByTestId("session-chat-stall-recovery");
    expect(recovery).toHaveTextContent(/managed session appears stalled/i);
    expect(
      screen.queryByText(/queue next auto-sends at the next turn boundary/i),
    ).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: /interrupt/i }));
    await waitFor(() => expect(interruptCalls).toBe(1));
  });

  it("shows an inline Stop button for locked managed-local sessions", async () => {
    const user = userEvent.setup();
    let interruptCalls = 0;
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: true, fork_available: true });
      }
      if (String(path).endsWith("/interrupt-live") && init?.method === "POST") {
        interruptCalls += 1;
        return Promise.resolve({
          interrupt_dispatched: true,
          confirmed_stopped: false,
          session_id: "sess-1",
          exit_code: 0,
          error: null,
          released_lock: true,
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    renderSessionChat({
      chatMode: "managed_local",
    });

    expect(await screen.findByRole("button", { name: /stop/i })).toBeEnabled();
    await user.click(screen.getByRole("button", { name: /stop/i }));
    await waitFor(() => expect(interruptCalls).toBe(1));
  });

  it("routes Console Stop to the turn-scoped interrupt endpoint", async () => {
    const user = userEvent.setup();
    let consoleInterruptCalls = 0;
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (
        String(path).endsWith("/turns/current/interrupt") &&
        init?.method === "POST"
      ) {
        consoleInterruptCalls += 1;
        return Promise.resolve({
          interrupt_dispatched: true,
          session_id: "sess-1",
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({
        provider: "cursor",
        session_state: makeSessionStateFacts({
          activity: "executing",
          access: "live_control",
          mode: "console",
          startTurnAvailable: true,
          sendAvailable: false,
          interruptAvailable: true,
        }),
        capabilities: {
          control_label: "console",
          can_interrupt_active_turn: true,
        } as SessionChatTarget["capabilities"],
      }),
    });

    await user.click(await screen.findByRole("button", { name: /stop/i }));
    await waitFor(() => expect(consoleInterruptCalls).toBe(1));
  });

  it("stops a parked Console invocation's background work from its own line, asking once", async () => {
    const user = userEvent.setup();
    let closeCalls = 0;
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (
        String(path).endsWith("/turns/current/interrupt") &&
        init?.method === "POST"
      ) {
        closeCalls += 1;
        return Promise.resolve({
          interrupt_dispatched: true,
          session_id: "sess-1",
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });
    const now = "2026-10-06T12:00:00Z";
    renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({
        provider: "claude",
        session_state: {
          ...makeSessionStateFacts({
            activity: "quiescent",
            access: "live_control",
            mode: "console",
            startTurnAvailable: true,
            sendAvailable: true,
            interruptAvailable: true,
          }),
          run: {
            id: "parked-run",
            lifecycle: "ended",
            started_at: now,
            ended_at: now,
          },
          delegation: {
            state: "pending",
            count: 2,
            kinds: { monitor: 2 },
            items: [],
            observed_at: now,
            valid_until: new Date(Date.now() + 60_000).toISOString(),
          },
        },
        capabilities: {
          control_label: "console",
          can_interrupt_active_turn: false,
        } as SessionChatTarget["capabilities"],
      }),
    });

    // The composer's Stop is for the turn; there is no turn, so it is gone.
    expect(screen.queryByTestId("session-chat-interrupt")).toBeNull();
    const line = await screen.findByTestId("session-background-work-toggle");
    expect(line).toHaveTextContent("2 monitors running");
    await user.click(line);
    await user.click(screen.getByRole("button", { name: "Stop background work" }));
    expect(closeCalls).toBe(0);
    await user.click(screen.getByTestId("session-background-stop-confirm"));
    await waitFor(() => expect(closeCalls).toBe(1));
  });

  it.each([
    ["only subagents", 60_000, [{ id: "a1", kind: "subagent", status: "running", description: "Audit fixtures" }], false],
    ["a lapsed report of commands", -1_000, [{ id: "s1", kind: "shell", status: "running", description: "Run tests" }], true],
  ])("keeps Stop in the composer when parked work is %s", async (_name, validForMs, items, hasLine) => {
    const user = userEvent.setup();
    const interrupts: string[] = [];
    requestMock.mockImplementation((path: string) => {
      if (String(path).endsWith("/lock")) return Promise.resolve({ locked: false, fork_available: false });
      if (String(path).endsWith("/turns/current/interrupt")) {
        interrupts.push(String(path));
        return Promise.resolve({ interrupt_dispatched: true, session_id: "sess-1" });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });
    const now = new Date().toISOString();
    renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({
        provider: "claude",
        session_state: {
          ...makeSessionStateFacts({
            activity: "quiescent", access: "live_control", mode: "console",
            startTurnAvailable: true, sendAvailable: true, interruptAvailable: true,
          }),
          run: { id: "parked-run", lifecycle: "ended", started_at: now, ended_at: now },
          delegation: {
            state: "pending", count: 1, kinds: {}, blocks_parent: false,
            items,
            observed_at: now, valid_until: new Date(Date.now() + validForMs).toISOString(),
          },
        },
        capabilities: { control_label: "console", can_interrupt_active_turn: false } as SessionChatTarget["capabilities"],
      }),
    });
    // The transcript lists the agent, so no background line holds Stop; a lapsed one offers none.
    expect(Boolean(screen.queryByTestId("session-background-work-toggle"))).toBe(hasLine);
    await user.click(await screen.findByRole("button", { name: "Stop background work" }));
    await waitFor(() => expect(interrupts).toHaveLength(1));
  });

  it("does not mention Stop when a locked session is not interruptible", () => {
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    queryClient.setQueryData<SessionLockInfo | null>(
      ["session-lock", "sess-1"],
      {
        locked: true,
        holder: null,
        time_remaining_seconds: null,
        fork_available: true,
      },
    );

    renderSessionChat({}, { queryClient });

    expect(
      screen.queryByRole("button", { name: /stop/i }),
    ).not.toBeInTheDocument();
  });

  it("keeps the dock visible but shows the blocker it was given, not a hardcoded heading", () => {
    renderSessionChat({
      composerDisabledTitle: "Can't send",
      composerDisabledReason:
        "This session's machine isn't accepting new Codex turns.",
    });

    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Send" }),
    ).not.toBeInTheDocument();
    expect(
      screen.getByTestId("session-chat-disabled-reason"),
    ).toHaveTextContent("Can't send");
    expect(
      screen.getByTestId("session-chat-disabled-reason"),
    ).toHaveTextContent("isn't accepting new Codex turns");
    // The heading used to be the literal string "Control offline" regardless of
    // the blocker, which is how a connected machine got told to reconnect.
    expect(
      screen.getByTestId("session-chat-disabled-reason"),
    ).not.toHaveTextContent("Control offline");
  });

  it("shows a managed-launch hint card for unmanaged sessions", () => {
    renderSessionChat({
      composerDisabledReason:
        "This unmanaged Codex session is read-only in Longhouse.",
      managedLaunchSuggestion: {
        title: "Start the next Codex session through Longhouse",
        body: "This session stays searchable here. Use this command when you want the next Codex session to stay steerable from Longhouse.",
        command: "longhouse codex",
      },
    });

    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Send" }),
    ).not.toBeInTheDocument();
    expect(
      screen.getByTestId("session-chat-managed-launch-hint"),
    ).toHaveTextContent("Start the next Codex session through Longhouse");
    expect(
      screen.getByTestId("session-chat-managed-launch-hint-command"),
    ).toHaveTextContent("longhouse codex");
    expect(
      screen.queryByTestId("session-chat-disabled-reason"),
    ).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: /copy command: longhouse codex/i }),
    ).toHaveTextContent("Copy");
  });

  it("blocks duplicate input until a managed-local ack arrives", async () => {
    const user = userEvent.setup();
    let resolveInput: ((value: unknown) => void) | null = null;
    const inputDeferred = new Promise((resolve) => {
      resolveInput = resolve;
    });
    const queryClient = new QueryClient({
      defaultOptions: {
        queries: { retry: false },
      },
    });
    let lockReads = 0;

    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        lockReads += 1;
        return Promise.resolve(
          lockReads === 1
            ? { locked: false, fork_available: false }
            : {
                locked: true,
                holder: "req-1234",
                time_remaining_seconds: 295,
                fork_available: true,
              },
        );
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        return inputDeferred;
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const view = renderSessionChat({ chatMode: "managed_local" }, { queryClient });

    await user.type(screen.getByRole("textbox"), "Continue locally");
    await user.click(screen.getByRole("button", { name: /send/i }));

    const inputCall = requestMock.mock.calls.find(
      ([path, init]) =>
        String(path).endsWith("/input") &&
        (init as RequestInit | undefined)?.method === "POST",
    );
    expect(inputCall).toBeTruthy();
    const inputPayload = JSON.parse(
      String((inputCall?.[1] as RequestInit).body ?? "{}"),
    );
    expect(inputPayload).toEqual({
      text: "Continue locally",
      intent: "auto",
      client_request_id: expect.stringMatching(/^web-/),
    });
    await waitFor(() => {
      expect(screen.getByRole("textbox")).toBeDisabled();
      expect(screen.getByRole("button", { name: /send/i })).toBeDisabled();
      expect(view.outbox()).toMatchObject([
        { text: "Continue locally", state: "sending" },
      ]);
    });

    resolveInput?.({
      outcome: "sent",
      input_id: 1,
      intent: "auto",
      client_request_id: inputPayload.client_request_id,
      queued: [],
    });

    await waitFor(() => {
      expect(screen.getByRole("textbox")).toBeEnabled();
      expect(screen.getByRole("button", { name: /waiting/i })).toBeDisabled();
    });
    expect(screen.queryByText(/req-1234/i)).not.toBeInTheDocument();
    expect(screen.queryByText(/remaining/i)).not.toBeInTheDocument();
    await user.type(screen.getByRole("textbox"), "Next follow-up{enter}");
    expect(screen.getByRole("textbox")).toHaveValue("Next follow-up");
    const inputPostCount = requestMock.mock.calls.filter(
      ([path, init]) =>
        String(path).endsWith("/input") &&
        (init as RequestInit | undefined)?.method === "POST",
    ).length;
    expect(inputPostCount).toBe(1);
  });

  it("replays the same ID automatically after a runtime-draining refusal with no receipt", async () => {
    const user = userEvent.setup();
    const { ApiError } = await import("@/shared/api/base");
    const requestIds: string[] = [];

    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        const payload = JSON.parse(String(init.body ?? "{}"));
        requestIds.push(payload.client_request_id);
        if (requestIds.length === 1) {
          return Promise.reject(
            new ApiError({
              url: String(path),
              status: 503,
              body: {
                detail: {
                  error_code: "runtime_draining",
                  message: "Runtime is restarting.",
                },
              },
            }),
          );
        }
        return Promise.resolve({
          outcome: "sent",
          input_id: 7,
          intent: payload.intent,
          client_request_id: payload.client_request_id,
          queued: [],
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const view = renderSessionChat({ chatMode: "managed_local", timelineItems: [] });

    await user.type(screen.getByRole("textbox"), "Continue locally");
    await user.click(screen.getByRole("button", { name: /send/i }));

    // A restart is not a failure: the row keeps saying Sending… with no
    // Retry; the same operation is re-sent on its own once the runtime is back.
    await waitFor(() =>
      expect(view.outbox()).toMatchObject([
        { text: "Continue locally", state: "sending" },
      ]),
    );
    expect(view.outbox()[0].actions).toBeUndefined();
    await waitFor(() => expect(requestIds).toHaveLength(2), { timeout: 3_000 });
    expect(requestIds[1]).toBe(requestIds[0]);
    await waitFor(() =>
      expect(view.outbox()).toMatchObject([
        { text: "Continue locally", state: "delivered" },
      ]),
    );
    const stored = JSON.parse(
      window.localStorage.getItem(
        `longhouse:session-input:sess-1:${requestIds[0]}`,
      ) ?? "null",
    );
    expect(stored).toMatchObject({ deliveryConfirmed: true, attachments: [] });
  });
  it("queues a send during an update and sends it under the stored ID when serving resumes", async () => {
    const user = userEvent.setup();
    const postedRequestIds: string[] = [];
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (String(path).includes("/inputs?client_request_id=")) {
        return Promise.resolve([]);
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        const payload = JSON.parse(String(init.body ?? "{}"));
        postedRequestIds.push(payload.client_request_id);
        return Promise.resolve({
          outcome: "sent",
          input_id: 7,
          intent: payload.intent,
          client_request_id: payload.client_request_id,
          queued: [],
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const now = Date.now();
    hostLinkStore.observeLifecycle({
      state: "updating",
      runtime_epoch: "runtime-old",
      attempt_id: "attempt-1",
      expected_back_by: new Date(now + 30_000).toISOString(),
      deadline: new Date(now + 60_000).toISOString(),
      cutoff: new Date(now + 90_000).toISOString(),
    });
    const view = renderSessionChat({ chatMode: "managed_local", timelineItems: [] });

    await user.type(screen.getByRole("textbox"), "wait for the update");
    await user.click(screen.getByRole("button", { name: /send/i }));

    expect(await screen.findByTestId("session-chat-update-queued")).toHaveTextContent(
      HOST_LINK_COPY.sendQueued,
    );
    expect(postedRequestIds).toHaveLength(0);
    const storedKey = Array.from({ length: window.localStorage.length }, (_, index) =>
      window.localStorage.key(index),
    ).find((key) => key?.startsWith("longhouse:session-input:sess-1:"));
    expect(storedKey).toBeTruthy();
    const stored = JSON.parse(window.localStorage.getItem(storedKey!) ?? "null");

    act(() =>
      hostLinkStore.observeLifecycle({
        state: "serving",
        runtime_epoch: "runtime-new",
      }),
    );
    await waitFor(() => expect(postedRequestIds).toEqual([stored.clientRequestId]));
    await waitFor(() =>
      expect(view.outbox()).toMatchObject([
        { text: "wait for the update", state: "delivered" },
      ]),
    );
  });

  it("replays both a restored image and a send queued during recovery once across host wakeups", async () => {
    const user = userEvent.setup();
    const clientRequestId = "resume-image";
    const blob = new Blob([new Uint8Array([7, 8, 9])], { type: "image/png" });
    await inputStorage.persistInputOutbox("sess-1", {
      text: "review image",
      intent: "auto",
      clientRequestId,
      model: "original-model",
      effort: "high",
      attachments: [{ blob, filename: "note.png" }],
    });
    inputStorage.setInputWaitingForHostUpdate("sess-1", clientRequestId, true);
    const stored = await inputStorage.loadInputOutboxes("sess-1");
    const recovery = Promise.withResolvers<typeof stored>();
    hostLinkStore.observeLifecycle({ state: "updating", runtime_epoch: "old" });

    const posts: FormData[] = [];
    const textPosts: string[] = [];
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (path.endsWith("/lock")) return Promise.resolve({ locked: false });
      if (path.includes("/inputs?client_request_id=")) return Promise.resolve([]);
      if (path.endsWith("/input") && init?.method === "POST") {
        const body = JSON.parse(String(init.body));
        textPosts.push(body.text);
        return Promise.resolve({ outcome: "sent", client_request_id: body.client_request_id, queued: [] });
      }
      if (path.endsWith("/inputs-multipart") && init?.method === "POST") {
        posts.push(init.body as FormData);
        return Promise.resolve({ outcome: "sent", client_request_id: clientRequestId, queued: [] });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });
    const load = vi.spyOn(inputStorage, "loadInputOutboxes").mockReturnValueOnce(recovery.promise);
    const view = renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({ provider: "codex", selected_model: "new-model", selected_effort: "low" }),
    });
    load.mockRestore();
    await user.type(screen.getByRole("textbox"), "queued during recovery");
    await user.click(screen.getByRole("button", { name: /send/i }));
    await screen.findByTestId("session-chat-update-queued");
    await act(async () => recovery.resolve(stored));
    expect(view.outbox()).toHaveLength(2);
    expect(textPosts).toHaveLength(0);
    expect(posts).toHaveLength(0);

    act(() => {
      hostLinkStore.observeLifecycle({ state: "serving", runtime_epoch: "new" });
      hostLinkStore.observeLifecycle({ state: "serving", runtime_epoch: "new" });
    });
    await waitFor(() =>
      expect(view.outbox()).toMatchObject([{ state: "delivered" }, { state: "delivered" }]),
    );
    expect(textPosts).toEqual(["queued during recovery"]);
    expect(posts).toHaveLength(1);
    expect(Object.fromEntries(posts[0].entries())).toMatchObject({
      client_request_id: clientRequestId,
      text: "review image",
      intent: "auto",
      model: "original-model",
      effort: "high",
      attachments: { name: "note.png", type: "image/png", size: blob.size },
    });
  });

  it("reserves resumed attachments until persistence completes alongside another send", async () => {
    const user = userEvent.setup();
    const sends: { text: string; clientRequestId: string; attachment: boolean }[] = [];
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (String(path).includes("/inputs?client_request_id=")) {
        return Promise.resolve([]);
      }
      if (String(path).endsWith("/inputs-multipart") && init?.method === "POST") {
        const form = init.body as FormData;
        const clientRequestId = String(form.get("client_request_id"));
        const text = String(form.get("text") ?? "");
        sends.push({ text, clientRequestId, attachment: true });
        return Promise.resolve({
          outcome: "sent",
          input_id: sends.length,
          intent: "auto",
          client_request_id: clientRequestId,
          queued: [],
        });
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        const payload = JSON.parse(String(init.body ?? "{}"));
        sends.push({
          text: payload.text,
          clientRequestId: payload.client_request_id,
          attachment: false,
        });
        return Promise.resolve({
          outcome: "sent",
          input_id: sends.length,
          intent: payload.intent,
          client_request_id: payload.client_request_id,
          queued: [],
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const now = Date.now();
    hostLinkStore.observeLifecycle({
      state: "updating",
      runtime_epoch: "runtime-old",
      attempt_id: "attempt-1",
      expected_back_by: new Date(now + 30_000).toISOString(),
      deadline: new Date(now + 60_000).toISOString(),
      cutoff: new Date(now + 90_000).toISOString(),
    });
    const session = makeSession({
      provider: "codex",
      capabilities: { attach_images: true },
    });
    const view = renderSessionChat({ chatMode: "managed_local", session });

    await user.type(screen.getByRole("textbox"), "resume text first");
    await user.click(screen.getByRole("button", { name: /send/i }));
    await screen.findByTestId("session-chat-update-queued");
    await user.type(screen.getByRole("textbox"), "resume attachment second");
    const fileInput = view.container.querySelector('input[type="file"]');
    if (!(fileInput instanceof HTMLInputElement)) {
      throw new Error("Expected an attachment input");
    }
    await user.upload(
      fileInput,
      new File([new Uint8Array([7, 8, 9])], "note.png", {
        type: "image/png",
      }),
    );
    await user.click(screen.getByRole("button", { name: /send/i }));
    await waitFor(() => {
      const storedInputs = [];
      for (let index = 0; index < window.localStorage.length; index += 1) {
        const key = window.localStorage.key(index);
        if (key?.startsWith("longhouse:session-input:sess-1:")) {
          storedInputs.push(JSON.parse(window.localStorage.getItem(key) ?? "null"));
        }
      }
      expect(storedInputs).toHaveLength(2);
    });
    expect(sends).toHaveLength(0);

    const storedInputs: { text: string; clientRequestId: string }[] = [];
    for (let index = 0; index < window.localStorage.length; index += 1) {
      const key = window.localStorage.key(index);
      if (key?.startsWith("longhouse:session-input:sess-1:")) {
        storedInputs.push(JSON.parse(window.localStorage.getItem(key) ?? "null"));
      }
    }
    let textRequestId: string | undefined;
    let attachmentRequestId: string | undefined;
    for (const stored of storedInputs) {
      if (stored.text === "resume text first") {
        textRequestId = stored.clientRequestId;
      } else if (stored.text === "resume attachment second") {
        attachmentRequestId = stored.clientRequestId;
      }
    }
    expect(textRequestId).toBeTruthy();
    expect(attachmentRequestId).toBeTruthy();

    const databaseReady = Promise.withResolvers<IDBDatabase>();
    const openRequest = window.indexedDB.open("longhouse-input-outbox", 1);
    openRequest.onsuccess = () => {
      const database = openRequest.result;
      databaseReady.resolve(database);
    };
    openRequest.onerror = () => {
      const error = openRequest.error;
      databaseReady.reject(error ?? new Error("IDB open failed"));
    };
    const database = (await databaseReady.promise) as unknown as {
      transaction: (
        storeName: string,
        mode: IDBTransactionMode,
      ) => {
        objectStore: (storeName: string) => {
          put: (value: unknown, key: IDBValidKey) => IDBRequest<unknown>;
          get: (key: IDBValidKey) => IDBRequest<unknown>;
          delete: (key: IDBValidKey) => IDBRequest<undefined>;
        };
      };
    };
    const originalTransaction = database.transaction.bind(database);
    const delayedWrite = Promise.withResolvers<() => void>();
    let delayNextWrite = true;
    database.transaction = function transaction(storeName, mode) {
      const transaction = originalTransaction(storeName, mode);
      return {
        objectStore: function objectStore(name) {
          const store = transaction.objectStore(name);
          return {
            put: function put(value, key) {
              const request = store.put(value, key);
              if (!delayNextWrite) return request;
              delayNextWrite = false;
              return new Proxy(request, {
                get(target, property) {
                  const result = Reflect.get(target, property, target);
                  return typeof result === "function"
                    ? result.bind(target)
                    : result;
                },
                set(target, property, value) {
                  if (property === "onsuccess") {
                    const onSuccess = value as IDBRequest<unknown>["onsuccess"];
                    target.onsuccess = (event) => {
                      const finishAttachmentPersistence = () => {
                        onSuccess?.call(target, event);
                      };
                      delayedWrite.resolve(finishAttachmentPersistence);
                    };
                    return true;
                  }
                  return Reflect.set(target, property, value, target);
                },
              });
            },
            get: store.get,
            delete: store.delete,
          };
        },
      };
    };

    try {
      act(() =>
        hostLinkStore.observeLifecycle({
          state: "serving",
          runtime_epoch: "runtime-new",
        }),
      );
      const releaseAttachmentPersistence = await delayedWrite.promise;
      await waitFor(() =>
        expect(
          view.outbox().find((entry) => entry.text === "resume text first"),
        ).toMatchObject({ state: "delivered" }),
      );
      let attachmentPosts = 0;
      for (const send of sends) {
        if (send.clientRequestId === attachmentRequestId) {
          attachmentPosts += 1;
        }
      }
      expect(attachmentPosts).toBe(0);

      await act(async () => {
        releaseAttachmentPersistence();
        await Promise.resolve();
      });
      await waitFor(() => {
        let matchingAttachmentPosts = 0;
        for (const send of sends) {
          if (send.clientRequestId === attachmentRequestId) {
            matchingAttachmentPosts += 1;
          }
        }
        expect(matchingAttachmentPosts).toBe(1);
      });
      expect(sends).toHaveLength(2);
      let textSend: (typeof sends)[number] | undefined;
      let attachmentSend: (typeof sends)[number] | undefined;
      for (const send of sends) {
        if (send.text === "resume text first") textSend = send;
        if (send.text === "resume attachment second") attachmentSend = send;
      }
      expect(textSend).toMatchObject({
        clientRequestId: textRequestId,
        attachment: false,
      });
      expect(attachmentSend).toMatchObject({
        clientRequestId: attachmentRequestId,
        attachment: true,
      });
    } finally {
      database.transaction = originalTransaction;
      view.unmount();
    }
  });

  it("does not mark a K1 runtime_restarting refusal failed and retries with its ID", async () => {
    const user = userEvent.setup();
    const postedRequestIds: string[] = [];
    const now = Date.now();
    const lifecycle = {
      type: "host.lifecycle" as const,
      state: "updating" as const,
      runtime_epoch: "runtime-old",
      attempt_id: "attempt-1",
      phase: "drain",
      expected_back_by: new Date(now + 30_000).toISOString(),
      deadline: new Date(now + 60_000).toISOString(),
      cutoff: new Date(now + 90_000).toISOString(),
    };
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (String(path).includes("/inputs?client_request_id=")) {
        return Promise.resolve([]);
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        const payload = JSON.parse(String(init.body ?? "{}"));
        postedRequestIds.push(payload.client_request_id);
        if (postedRequestIds.length === 1) {
          const body = {
            code: "runtime_restarting",
            retryable: true,
            runtime_epoch: "runtime-old",
            admission: "draining",
            claim: lifecycle,
          };
          hostLinkStore.observeApiError(503, body);
          return Promise.reject(
            new ApiError({ url: String(path), status: 503, body }),
          );
        }
        return Promise.resolve({
          outcome: "sent",
          input_id: 8,
          intent: payload.intent,
          client_request_id: payload.client_request_id,
          queued: [],
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });
    const firstView = renderSessionChat({ chatMode: "managed_local", timelineItems: [] });

    await user.type(screen.getByRole("textbox"), "restart raced the send");
    await user.click(screen.getByRole("button", { name: /send/i }));

    expect(await screen.findByTestId("session-chat-update-queued")).toHaveTextContent(
      HOST_LINK_COPY.sendQueued,
    );
    expect(postedRequestIds).toHaveLength(1);
    expect(firstView.outbox()).toMatchObject([
      { text: "restart raced the send", state: "sending" },
    ]);
    const requestId = postedRequestIds[0];

    const storedKey = Array.from({ length: window.localStorage.length }, (_, index) =>
      window.localStorage.key(index),
    ).find((key) => key?.startsWith("longhouse:session-input:sess-1:"));
    const stored = JSON.parse(window.localStorage.getItem(storedKey!) ?? "null");
    expect(stored).toMatchObject({
      clientRequestId: requestId,
      waitingForHostUpdate: true,
    });
    firstView.unmount();
    act(() =>
      hostLinkStore.observeLifecycle({
        state: "serving",
        runtime_epoch: "runtime-new",
      }),
    );
    const secondView = renderSessionChat({ chatMode: "managed_local", timelineItems: [] });
    await waitFor(() => expect(postedRequestIds).toHaveLength(2));
    expect(postedRequestIds[1]).toBe(requestId);
    await waitFor(() =>
      expect(secondView.outbox()).toMatchObject([
        { text: "restart raced the send", state: "delivered" },
      ]),
    );
    const delivered = JSON.parse(window.localStorage.getItem(storedKey!) ?? "null");
    expect(delivered).toMatchObject({ deliveryConfirmed: true });
    expect(delivered).not.toHaveProperty("waitingForHostUpdate");
  });
  it("shows a send the server gave up on as No answer with Edit and Hide, never Retry, and keeps reading it slowly", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const user = userEvent.setup({
        advanceTimers: vi.advanceTimersByTime.bind(vi),
      });
      const onOutboxChange = vi.fn();
      const outbox = () =>
        (onOutboxChange.mock.calls.at(-1)?.[0] ?? []) as OutboxEntry[];
      const requestIds: string[] = [];
      const exactReads = new Map<string, number>();
      const receipts = new Map<string, Record<string, unknown>>();
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (String(path).includes("/inputs?client_request_id=")) {
          const clientRequestId =
            new URLSearchParams(String(path).split("?")[1] ?? "").get(
              "client_request_id",
            ) ?? "";
          exactReads.set(clientRequestId, (exactReads.get(clientRequestId) ?? 0) + 1);
          const receipt = receipts.get(clientRequestId);
          return Promise.resolve(receipt ? [receipt] : []);
        }
        if (String(path).endsWith("/input") && init?.method === "POST") {
          const payload = JSON.parse(String(init.body ?? "{}"));
          requestIds.push(payload.client_request_id);
          // The server waited past every budget for the machine's answer and
          // the transcript never showed the message.
          const receipt = {
            id: requestIds.length,
            client_request_id: payload.client_request_id,
            text: payload.text,
            intent: "auto",
            status: "failed",
            last_error: `${requestIds.length === 1 ? "delivery_unknown" : "provider_unknown"}: provider response not confirmed`,
            created_at: null,
          };
          receipts.set(payload.client_request_id, receipt);
          return Promise.resolve({
            disposition: "accepted",
            outcome: "unknown",
            intent: payload.intent,
            client_request_id: payload.client_request_id,
            queued: Array.from(receipts.values()),
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });

      const { container } = renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
      });
      await user.type(screen.getByRole("textbox"), "first unresolved");
      await user.click(screen.getByRole("button", { name: /send/i }));
      await waitFor(() =>
        expect(outbox().map((entry) => entry.text)).toContain("first unresolved"),
      );
      await user.clear(screen.getByRole("textbox"));
      await user.type(screen.getByRole("textbox"), "second unresolved");
      await user.click(screen.getByRole("button", { name: /send/i }));

      await waitFor(() => {
        const entries = outbox();
        expect(entries.map((entry) => entry.text)).toEqual([
          "first unresolved",
          "second unresolved",
        ]);
        for (const entry of entries) {
          expect(entry).toMatchObject({
            state: "unconfirmed",
            detail: "it may still reach the agent",
          });
          // It may have reached the agent: no Retry, and "Hide", not "Discard".
          expect(entry.actions?.map((action) => action.label)).toEqual([
            "Edit",
            "Hide",
          ]);
        }
      });
      expect(requestIds).toHaveLength(2);
      expect(requestIds[0]).not.toBe(requestIds[1]);
      expect(container.querySelector(".session-chat-error")).toBeNull();

      // The exact receipt is still read, but slowly (>= 10 s), not every 2 s.
      // (The POST answer seeded it, so the first read is a poll.)
      const [firstId, secondId] = requestIds;
      const readsBefore = exactReads.get(firstId) ?? 0;
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5_000);
      });
      expect(exactReads.get(firstId) ?? 0).toBe(readsBefore);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(6_000);
      });
      expect(exactReads.get(firstId) ?? 0).toBeGreaterThan(readsBefore);

      // A late echo still settles it as delivered.
      receipts.set(firstId, {
        ...receipts.get(firstId),
        status: "delivered",
        last_error: null,
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(11_000);
      });
      await waitFor(() =>
        expect(
          outbox().find((entry) => entry.clientRequestId === firstId),
        ).toMatchObject({ state: "delivered" }),
      );
      expect(
        outbox().find((entry) => entry.clientRequestId === firstId)?.actions,
      ).toBeUndefined();

      // Hide is the same local dismissal Discard was.
      await act(async () => {
        outbox()
          .find((entry) => entry.clientRequestId === secondId)
          ?.actions?.find((action) => action.label === "Hide")
          ?.onClick();
      });
      await waitFor(() =>
        expect(outbox().map((entry) => entry.clientRequestId)).toEqual([firstId]),
      );
      expect(
        window.localStorage.getItem(`longhouse:session-input:sess-1:${secondId}`),
      ).toBeNull();
      expect(
        JSON.parse(
          window.localStorage.getItem("longhouse:session-input-dismissals:sess-1") ??
            "[]",
        ),
      ).toContain(secondId);
      expect(requestIds).toHaveLength(2);
    } finally {
      vi.useRealTimers();
    }
  });
  it("hydrates the current session outbox on mount and clears it on switch", async () => {
    const clientRequestId = "web-reload-1";
    window.localStorage.setItem(
      `longhouse:session-input:sess-1:${clientRequestId}`,
      JSON.stringify({
        sessionId: "sess-1",
        text: "survive reload",
        intent: "auto",
        clientRequestId,
        attachments: [],
        createdAt: 1,
      }),
    );
    requestMock.mockImplementation((path: string) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const texts = (view: { outbox: () => OutboxEntry[] }) =>
      view.outbox().map((entry) => entry.text);
    const first = renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({ id: "sess-1" }),
    });
    await waitFor(() => expect(texts(first)).toEqual(["survive reload"]));
    first.unmount();

    const second = renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({ id: "sess-1" }),
    });
    await waitFor(() => expect(texts(second)).toEqual(["survive reload"]));
    window.localStorage.setItem(
      "longhouse:session-input:sess-2:web-switch-1",
      JSON.stringify({
        sessionId: "sess-2",
        text: "only for session two",
        intent: "auto",
        clientRequestId: "web-switch-1",
        attachments: [],
        createdAt: 2,
      }),
    );

    second.rerenderSessionChat({
      chatMode: "managed_local",
      session: makeSession({ id: "sess-2" }),
    });
    await waitFor(() =>
      expect(texts(second)).toEqual(["only for session two"]),
    );
    second.unmount();
  });

  it("keeps other stored sends when one attachment payload is missing", async () => {
    window.localStorage.setItem(
      "longhouse:session-input:sess-1:web-lost-images",
      JSON.stringify({
        sessionId: "sess-1",
        text: "images were here",
        intent: "auto",
        clientRequestId: "web-lost-images",
        attachments: [{ filename: "shot.png", type: "image/png", size: 10 }],
        createdAt: 1,
      }),
    );
    window.localStorage.setItem(
      "longhouse:session-input:sess-1:web-text-only",
      JSON.stringify({
        sessionId: "sess-1",
        text: "plain text survives",
        intent: "auto",
        clientRequestId: "web-text-only",
        attachments: [],
        createdAt: 2,
      }),
    );
    requestMock.mockImplementation((path: string) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      // Longhouse has no record of either send.
      if (String(path).includes("/inputs?client_request_id=")) {
        return Promise.resolve([]);
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const view = renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({ id: "sess-1" }),
    });

    const row = (text: string) =>
      view.outbox().find((entry) => entry.text === text);
    // Both become "Not sent" once an exact read finds no record, and the one
    // whose images this browser lost says so.
    await waitFor(
      () => {
        expect(row("plain text survives")).toMatchObject({
          state: "failed",
          detail: "couldn't reach Longhouse",
        });
        expect(row("images were here")).toMatchObject({
          state: "failed",
          detail:
            "couldn't reach Longhouse, and this browser lost its images; send it again with the images",
        });
      },
      { timeout: 4_000 },
    );
    // ...but only the text-only row may offer a same-ID retry; the one whose
    // images this browser lost can only be edited or discarded.
    expect(row("plain text survives")?.actions?.map((a) => a.label)).toEqual([
      "Retry",
      "Edit",
      "Discard",
    ]);
    expect(row("images were here")?.actions?.map((a) => a.label)).toEqual([
      "Edit",
      "Discard",
    ]);
  });

  it("rejects a send whose request ID already belongs to a different payload", async () => {
    const user = userEvent.setup();
    const onOutboxChange = vi.fn();
    let exactLookupCount = 0;
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      const requestPath = String(path);
      if (requestPath.endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (requestPath.includes("/inputs?client_request_id=")) {
        exactLookupCount += 1;
        return Promise.resolve({ id: 7, status: "delivered" });
      }
      if (requestPath.endsWith("/input") && init?.method === "POST") {
        const payload = JSON.parse(String(init.body ?? "{}"));
        return Promise.reject(
          new ApiError({
            url: requestPath,
            status: 409,
            body: {
              detail: {
                error_code: "idempotency_conflict",
                message: "Request ID reused with a different payload.",
                disposition: "accepted",
                delivery_status: "delivered",
                client_request_id: payload.client_request_id,
                live_input_id: "earlier-input",
              },
            },
          }),
        );
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    renderSessionChat({
      chatMode: "managed_local",
      timelineItems: [],
      onOutboxChange,
      session: makeSession({ provider: "codex" }),
    });
    await user.type(screen.getByRole("textbox"), "a different message");
    await user.click(screen.getByRole("button", { name: /send/i }));

    await waitFor(() => {
      const calls = onOutboxChange.mock.calls;
      const entries = (calls[calls.length - 1]?.[0] ?? []) as OutboxEntry[];
      expect(entries[0]).toMatchObject({
        text: "a different message",
        state: "failed",
        detail: expect.stringMatching(/already belongs to a different message/),
      });
    });
    // The earlier input's receipt must not stand in for this one.
    expect(exactLookupCount).toBe(0);
  });

  it("waits on a runtime-draining refusal's receipt as sending, with nothing to press, until it settles", async () => {
    const user = userEvent.setup();
    const { ApiError } = await import("@/shared/api/base");
    const onOutboxChange = vi.fn();
    const outbox = () =>
      (onOutboxChange.mock.calls.at(-1)?.[0] ?? []) as OutboxEntry[];
    const requestIds: string[] = [];
    let receipt: {
      id: number;
      client_request_id: string;
      text: string;
      intent: "auto";
      status: "delivering" | "delivered";
      last_error: string;
      created_at: null;
    } | null = null;
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (String(path).includes("/inputs?client_request_id=")) {
        return Promise.resolve(receipt ? [receipt] : []);
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        const payload = JSON.parse(String(init.body ?? "{}"));
        requestIds.push(payload.client_request_id);
        // The server recorded it before refusing: the receipt is its to settle.
        receipt = {
          id: 77,
          client_request_id: payload.client_request_id,
          text: payload.text,
          intent: "auto",
          status: "delivering",
          last_error: "runtime_draining: runtime is restarting",
          created_at: null,
        };
        return Promise.reject(
          new ApiError({
            url: String(path),
            status: 503,
            body: {
              detail: {
                error_code: "runtime_draining",
                message: "Runtime is restarting.",
              },
            },
          }),
        );
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const { container } = renderSessionChat({
      chatMode: "managed_local",
      timelineItems: [],
      onOutboxChange,
    });
    await user.type(screen.getByRole("textbox"), "retry after restart");
    await user.click(screen.getByRole("button", { name: /send/i }));
    await waitFor(() => expect(requestIds).toHaveLength(1));
    await waitFor(() =>
      expect(outbox()).toMatchObject([
        { text: "retry after restart", state: "saved", detail: null },
      ]),
    );
    expect(outbox()[0].actions).toBeUndefined();
    expect(container.querySelector(".session-chat-error")).toBeNull();
    // Past the first automatic re-send delay: a send with a receipt is not
    // re-sent, and nothing offers Retry.
    await waitForDuration(1_500);
    expect(requestIds).toHaveLength(1);
    expect(outbox()[0]).toMatchObject({ state: "saved" });
    expect(outbox()[0].actions).toBeUndefined();

    receipt = { ...receipt!, status: "delivered", last_error: "" };
    await waitFor(
      () =>
        expect(outbox()).toMatchObject([
          { text: "retry after restart", state: "delivered" },
        ]),
      { timeout: 4_000 },
    );
    expect(requestIds).toHaveLength(1);
  });
  it("rehydrates attachment bytes before a same-ID Retry of a send Longhouse has no record of", async () => {
    const user = userEvent.setup();
    const { ApiError } = await import("@/shared/api/base");
    const requestIds: string[] = [];
    const multipartBodies: FormData[] = [];
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      // The draining runtime refused it before recording anything.
      if (String(path).includes("/inputs?client_request_id=")) {
        return Promise.resolve([]);
      }
      if (
        String(path).endsWith("/inputs-multipart") &&
        init?.method === "POST"
      ) {
        const form = init.body as FormData;
        multipartBodies.push(form);
        const clientRequestId = String(form.get("client_request_id"));
        requestIds.push(clientRequestId);
        if (requestIds.length === 1) {
          return Promise.reject(
            new ApiError({
              url: String(path),
              status: 503,
              body: {
                detail: {
                  error_code: "runtime_draining",
                  message: "Runtime is restarting.",
                },
              },
            }),
          );
        }
        return Promise.resolve({
          outcome: "sent",
          input_id: 82,
          intent: "auto",
          client_request_id: clientRequestId,
          queued: [],
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const session = makeSession({
      provider: "codex",
      capabilities: { attach_images: true },
    });
    const first = renderSessionChat({ chatMode: "managed_local", session });
    const input = first.container.querySelector(
      'input[type="file"]',
    ) as HTMLInputElement | null;
    expect(input).toBeTruthy();
    const bytes = [7, 8, 9];
    await user.upload(
      input!,
      new File([new Uint8Array(bytes)], "note.png", { type: "image/png" }),
    );
    await user.click(screen.getByRole("button", { name: /send/i }));
    // Leave before the automatic re-send fires (its first delay is 1 s); the
    // remount must recover the stored bytes and offer the same-ID retry itself.
    await waitFor(() => expect(requestIds).toHaveLength(1));
    await act(() => waitForDuration(200));
    first.unmount();

    const second = renderSessionChat({ chatMode: "managed_local", session });
    // Nothing is in flight after the remount, and an exact read finds no
    // record: Not sent, with Retry.
    await waitFor(
      () =>
        expect(second.outbox()).toMatchObject([
          { state: "failed", detail: "couldn't reach Longhouse" },
        ]),
      { timeout: 4_000 },
    );
    const retry = second.outbox()[0].actions?.find((a) => a.label === "Retry");
    expect(retry).toBeDefined();
    expect(requestIds).toHaveLength(1);
    act(() => retry!.onClick());
    await waitFor(() => expect(requestIds).toHaveLength(2));
    expect(requestIds[1]).toBe(requestIds[0]);
    const attachment = multipartBodies[1].get("attachments");
    expect(attachment).toBeInstanceOf(File);
    if (!(attachment instanceof File)) throw new Error("Expected attachment file");
    const attachmentBytes = await new Promise<ArrayBuffer>((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(reader.result as ArrayBuffer);
      reader.onerror = () => reject(reader.error);
      reader.readAsArrayBuffer(attachment);
    });
    expect(
      Array.from(new Uint8Array(attachmentBytes)),
    ).toEqual(bytes);
    second.unmount();
  });
  it("keeps an unsent image when the user opens another session and comes back", async () => {
    const user = userEvent.setup();
    const session = makeSession({
      provider: "codex",
      capabilities: { attach_images: true },
    });
    const first = renderSessionChat({ chatMode: "managed_local", session });
    const input = first.container.querySelector('input[type="file"]') as HTMLInputElement | null;
    expect(input).toBeTruthy();
    await user.upload(input!, new File([new Uint8Array([1, 2, 3])], "screenshot.png", { type: "image/png" }));
    await waitFor(() => expect(screen.getByRole("button", { name: /send/i })).toBeEnabled());
    // Opening another session unmounts this composer (it is keyed by session).
    first.unmount();

    renderSessionChat({ chatMode: "managed_local", session });
    // An image alone is enough to send, so Send is live again with no text.
    await waitFor(() => expect(screen.getByRole("button", { name: /send/i })).toBeEnabled());
    expect(screen.getByLabelText("Next instruction")).toHaveValue("");
  });
  it("routes attachment-only sends through multipart with empty text", async () => {
    const user = userEvent.setup();
    let jsonCalls = 0;
    let multipartBody: FormData | null = null;
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (
        String(path).endsWith("/inputs-multipart") &&
        init?.method === "POST"
      ) {
        multipartBody = init.body as FormData;
        return Promise.resolve({
          outcome: "sent",
          input_id: 9,
          intent: "auto",
          client_request_id: (multipartBody as FormData).get(
            "client_request_id",
          ),
          queued: [],
        });
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        jsonCalls += 1;
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const { container, outbox } = renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({
        provider: "codex",
        capabilities: { attach_images: true },
      }),
    });

    const input = container.querySelector(
      'input[type="file"]',
    ) as HTMLInputElement | null;
    expect(input).toBeTruthy();
    const file = new File([new Uint8Array([1, 2, 3])], "shot.png", {
      type: "image/png",
    });
    await user.upload(input!, file);

    expect(await screen.findByAltText("shot.png")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: /send/i }));

    await waitFor(() => expect(multipartBody).not.toBeNull());
    expect(jsonCalls).toBe(0);
    expect(multipartBody?.get("text")).toBe("");
    expect(multipartBody?.get("intent")).toBe("auto");
    expect(multipartBody?.get("attachments")).toBeInstanceOf(File);
    await waitFor(() =>
      expect(outbox()).toMatchObject([
        { text: "", state: "delivered", attachments: [{ filename: "shot.png" }] },
      ]),
    );
  });

  it("requires an explicit click for the first message when configured", async () => {
    const user = userEvent.setup();
    let inputCalls = 0;
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        inputCalls += 1;
        const payload = JSON.parse(String(init.body ?? "{}"));
        return Promise.resolve({
          outcome: "sent",
          input_id: inputCalls,
          intent: "auto",
          client_request_id: payload.client_request_id,
          queued: [],
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    renderSessionChat({
      chatMode: "managed_local",
      requireClickForFirstSend: true,
      keyboardHintText: "Click send to confirm.",
    });

    await user.type(screen.getByRole("textbox"), "Continue locally");
    await user.keyboard("{Enter}");

    expect(
      screen.getByTestId("session-chat-explicit-submit-hint"),
    ).toHaveTextContent("Click send to confirm.");
    expect(inputCalls).toBe(0);

    await user.click(screen.getByRole("button", { name: /send/i }));

    await waitFor(() => expect(inputCalls).toBe(1));
  });

  it("sends auto behind a turn the provider cannot steer and shows it waiting", async () => {
    const user = userEvent.setup();
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    queryClient.setQueryData<SessionLockInfo | null>(
      ["session-lock", "sess-1"],
      {
        locked: true,
        holder: null,
        time_remaining_seconds: null,
        fork_available: true,
      },
    );

    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: true, fork_available: true });
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        const payload = JSON.parse(String(init.body ?? "{}"));
        return Promise.resolve({
          outcome: "queued",
          input_id: 42,
          intent: "auto",
          client_request_id: payload.client_request_id,
          queued: [
            {
              id: 42,
              client_request_id: payload.client_request_id,
              text: "wait for it",
              intent: "auto",
              status: "queued",
              created_at: null,
            },
          ],
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const view = renderSessionChat(
      { chatMode: "managed_local", canFollowUp: true },
      { queryClient },
    );

    expect(screen.getByRole("button", { name: /stop/i })).toBeEnabled();

    await user.type(screen.getByRole("textbox"), "wait for it");
    // The provider cannot steer, so the primary action reads "Follow up"
    // while a turn runs; it still sends `auto` and the server holds it.
    const followUpButton = await screen.findByRole("button", {
      name: /^follow up/i,
    });
    expect(followUpButton).toBeEnabled();
    await user.click(followUpButton);

    // An `auto` receipt waiting at the server is not a follow-up.
    await waitFor(() =>
      expect(view.outbox()).toMatchObject([
        { text: "wait for it", state: "waiting" },
      ]),
    );
    expect(view.outbox()[0].actions?.map((a) => a.label)).toEqual(["Cancel"]);
  });

  it("shows an uncertain Console dispatch as still sending, without the raw error or actions", async () => {
    requestMock.mockImplementation((path: string) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const view = renderSessionChat({
      chatMode: "managed_local",
      canFollowUp: true,
      inputRows: inputRowsOf([
        {
          id: 43,
          text: "survive the reconnect",
          intent: "auto",
          status: "delivering",
          created_at: null,
          last_error: "turn_start_outcome_unknown: Machine control channel disconnected",
        },
      ]),
    });

    // The server still owns it: the row shows Longhouse's tick, not the raw
    // code, and offers nothing to press.
    await waitFor(() =>
      expect(view.outbox()).toMatchObject([
        { text: "survive the reconnect", state: "saved" },
      ]),
    );
    const [entry] = view.outbox();
    expect(entry.detail ?? null).toBeNull();
    expect(entry.actions).toBeUndefined();
  });

  it("shows a persisted Console launch failure on the input instead of a request banner", async () => {
    const user = userEvent.setup();
    const onOutboxChange = vi.fn();
    let failedReceipt:
      | {
          id: null;
          live_input_id: string;
          client_request_id: string;
          text: string;
          intent: "auto";
          status: "failed";
          created_at: null;
          last_error: string;
          last_error_retryable: boolean;
        }
      | null = null;
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      const requestPath = String(path);
      if (requestPath.endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (requestPath.includes("/inputs?client_request_id=")) {
        return Promise.resolve(failedReceipt ? [failedReceipt] : []);
      }
      if (requestPath.endsWith("/input") && init?.method === "POST") {
        const payload = JSON.parse(String(init.body ?? "{}"));
        failedReceipt = {
          id: null,
          live_input_id: "failed-console-input",
          client_request_id: payload.client_request_id,
          text: payload.text,
          intent: "auto",
          status: "failed",
          created_at: null,
          last_error: "cwd_not_found: cwd does not exist: /missing",
          last_error_retryable: true,
        };
        return Promise.reject(
          new ApiError({
            url: requestPath,
            status: 502,
            body: {
              detail: {
                error_code: "cwd_not_found",
                retryable: true,
                message: "cwd does not exist: /missing",
                disposition: "accepted",
                delivery_status: "failed",
                client_request_id: payload.client_request_id,
                live_input_id: "failed-console-input",
              },
            },
          }),
        );
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    renderSessionChat({
      chatMode: "managed_local",
      canFollowUp: true,
      onOutboxChange,
    });

    await user.type(screen.getByRole("textbox"), "launch from missing cwd");
    await user.click(screen.getByRole("button", { name: /send/i }));
    await waitFor(() => {
      const calls = onOutboxChange.mock.calls;
      const entries = (calls[calls.length - 1]?.[0] ?? []) as OutboxEntry[];
      expect(entries[0]).toMatchObject({
        text: "launch from missing cwd",
        state: "failed",
      });
      expect(entries[0].detail).toContain("cwd_not_found");
      expect(entries[0].actions?.map((action) => action.label)).toEqual([
        "Retry",
        "Edit",
        "Discard",
      ]);
    });
    expect(screen.queryByText("Request failed (502)")).not.toBeInTheDocument();
  });

  it("shows delivered inputs the transcript never recorded where the server put them, once", async () => {
    // Bug C: sends from another client (or a steer Claude never wrote down)
    // were invisible on web; an echoed one must not repeat.
    const onOutboxChange = vi.fn();
    const turn = (state: string) => ({ turn_id: `turn-${state}`, state, origin: "user" as const });
    requestMock.mockImplementation((path: string) => {
      const requestPath = String(path);
      if (requestPath.endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    renderSessionChat({
      chatMode: "managed_local",
      onOutboxChange,
      inputRows: inputRowsOf(
        [
          { client_request_id: "ios-steer", text: "TLDR please", intent: "steer", status: "delivered", turn: null, steer_closed_at: "2026-10-07T04:40:00Z", created_at: "2026-10-07T04:35:20Z" },
          { client_request_id: "ios-lost", text: "keep pushing", intent: "auto", status: "delivered", turn: turn("failed"), created_at: "2026-10-07T13:17:33Z" },
          // A copy older than the row that now carries its request id.
          { client_request_id: "ios-echoed", text: "echoed", intent: "auto", status: "delivered", turn: turn("completed"), created_at: "2026-10-07T05:18:54Z" },
          { client_request_id: "wake:1", text: "Background task finished", intent: "auto", status: "delivered", origin: "wake", turn: { ...turn("completed"), origin: "wake" }, created_at: "2026-10-07T05:30:00Z" },
        ],
        { placement: "anchored", after: 0 },
      ),
      timelineItems: [
        {
          kind: "message",
          event: {
            id: 7,
            role: "user",
            content_text: "echoed",
            tool_name: null,
            tool_input_json: null,
            tool_output_text: null,
            tool_call_id: null,
            timestamp: "2026-10-07T05:18:56Z",
            in_active_context: true,
            input_origin: { authored_via: "longhouse", client_request_id: "ios-echoed" },
          },
        },
      ],
    });

    await waitFor(() => {
      const calls = onOutboxChange.mock.calls;
      const entries = (calls[calls.length - 1]?.[0] ?? []) as OutboxEntry[];
      expect(entries).toEqual([
        expect.objectContaining({ text: "TLDR please", state: "unread", placement: "anchored", after: 0 }),
        expect.objectContaining({ text: "keep pushing", state: "failed", placement: "anchored", after: 0 }),
        expect.objectContaining({ text: "Background task finished", origin: "wake", placement: "anchored" }),
      ]);
    });
  });

  it("keeps an accepted terminal Console failure when exact receipt lookup fails", async () => {
    const user = userEvent.setup();
    const onOutboxChange = vi.fn();
    let requestId = "";
    let exactLookupCount = 0;
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      const requestPath = String(path);
      if (requestPath.endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (requestPath.includes("/inputs?client_request_id=")) {
        exactLookupCount += 1;
        return Promise.reject(new Error("Exact receipt lookup unavailable."));
      }
      if (requestPath.endsWith("/input") && init?.method === "POST") {
        const payload = JSON.parse(String(init.body ?? "{}"));
        requestId = payload.client_request_id;
        return Promise.reject(
          new ApiError({
            url: requestPath,
            status: 502,
            body: {
              detail: {
                error_code: "provider_auth_missing",
                retryable: true,
                message: "OMP has no OpenAI credential; run `omp /login` on the selected machine.",
                disposition: "accepted",
                delivery_status: "failed",
                client_request_id: requestId,
                live_input_id: "failed-console-input",
              },
            },
          }),
        );
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    renderSessionChat({
      chatMode: "managed_local",
      timelineItems: [],
      onOutboxChange,
      session: makeSession({ provider: "omp" }),
    });
    await user.type(screen.getByRole("textbox"), "keep the accepted failure");
    await user.click(screen.getByRole("button", { name: /send/i }));

    await waitFor(() => {
      const calls = onOutboxChange.mock.calls;
      const entries = (calls[calls.length - 1]?.[0] ?? []) as OutboxEntry[];
      expect(exactLookupCount).toBe(1);
      expect(entries[0]).toMatchObject({
        text: "keep the accepted failure",
        state: "failed",
        detail: "OMP has no OpenAI credential; run `omp /login` on the selected machine.",
        actions: [
          { label: "Retry" },
          { label: "Edit" },
          { label: "Discard" },
        ],
      });
    });
    expect(
      screen.getByText(
        "OMP has no OpenAI credential; run `omp /login` on the selected machine.",
      ),
    ).toBeInTheDocument();
    expect(requestId).not.toBe("");
  });

  it("loads a durable input failure after the Console session has ended", async () => {
    requestMock.mockImplementation((path: string) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const view = renderSessionChat({
      chatMode: "managed_local",
      canFollowUp: false,
      inputRows: inputRowsOf([
        {
          id: null,
          live_input_id: "ended-console-failure",
          text: "launch from missing cwd",
          intent: "auto",
          status: "failed",
          created_at: null,
          last_error: "cwd_not_found: cwd does not exist: /missing",
          last_error_retryable: true,
        },
      ]),
    });

    await waitFor(() =>
      expect(view.outbox()).toMatchObject([
        {
          text: "launch from missing cwd",
          state: "failed",
          detail: "cwd_not_found: cwd does not exist: /missing",
        },
      ]),
    );
  });

  it("shows Send primary + Follow up secondary when steer capability is on", async () => {
    const user = userEvent.setup();
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    queryClient.setQueryData<SessionLockInfo | null>(
      ["session-lock", "sess-1"],
      {
        locked: true,
        holder: null,
        time_remaining_seconds: null,
        fork_available: true,
      },
    );

    let steerCalls = 0;
    let queueCalls = 0;
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: true, fork_available: true });
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        const payload = JSON.parse(String(init.body ?? "{}"));
        // The button sends `auto`; the server applies it as a steer.
        if (payload.intent === "auto") {
          steerCalls += 1;
          return Promise.resolve({
            outcome: "sent",
            input_id: steerCalls,
            intent: "steer",
            client_request_id: payload.client_request_id,
            queued: [],
          });
        }
        if (payload.intent === "follow_up") {
          queueCalls += 1;
          return Promise.resolve({
            outcome: "queued",
            input_id: 100 + queueCalls,
            intent: "follow_up",
            client_request_id: payload.client_request_id,
            queued: [],
          });
        }
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    renderSessionChat(
      {
        chatMode: "managed_local",
        canFollowUp: true,
        canSteerActiveTurn: true,
      },
      { queryClient },
    );

    await user.type(screen.getByRole("textbox"), "redirect the test");
    expect(screen.getByRole("button", { name: /^send$/i })).toBeEnabled();
    expect(screen.getByRole("button", { name: /^follow up/i })).toBeEnabled();

    await user.click(screen.getByRole("button", { name: /^send$/i }));
    await waitFor(() => expect(steerCalls).toBe(1));
    expect(queueCalls).toBe(0);
  });

  it("uses runtime execution as working state when the lock endpoint is stale false", async () => {
    const user = userEvent.setup();
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    queryClient.setQueryData<SessionLockInfo | null>(
      ["session-lock", "sess-1"],
      {
        locked: false,
        holder: null,
        time_remaining_seconds: null,
        fork_available: false,
      },
    );

    let submittedIntent: string | null = null;
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        const payload = JSON.parse(String(init.body ?? "{}"));
        submittedIntent = payload.intent;
        return Promise.resolve({
          outcome: "sent",
          input_id: 44,
          intent: "steer",
          client_request_id: payload.client_request_id,
          queued: [],
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    renderSessionChat(
      {
        chatMode: "managed_local",
        canFollowUp: true,
        canSteerActiveTurn: true,
        session: makeSession({
          session_state: makeSessionStateFacts({
            activity: "executing",
            access: "live_control",
            interruptAvailable: true,
          }),
        }),
      },
      { queryClient },
    );

    await user.type(screen.getByRole("textbox"), "still working");
    expect(screen.getByRole("button", { name: /^send$/i })).toBeEnabled();
    await user.click(screen.getByRole("button", { name: /^send$/i }));

    // The client never picks the semantic from its own view of the turn.
    await waitFor(() => expect(submittedIntent).toBe("auto"));
  });

  it("marks an accepted steer delivered without waiting for a durable user transcript row", async () => {
    const user = userEvent.setup();
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    queryClient.setQueryData<SessionLockInfo | null>(
      ["session-lock", "sess-1"],
      {
        locked: true,
        holder: null,
        time_remaining_seconds: null,
        fork_available: true,
      },
    );

    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: true, fork_available: true });
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        const payload = JSON.parse(String(init.body ?? "{}"));
        return Promise.resolve({
          outcome: "sent",
          input_id: 45,
          intent: "steer",
          client_request_id: payload.client_request_id,
          queued: [],
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const view = renderSessionChat(
      {
        chatMode: "managed_local",
        canFollowUp: true,
        canSteerActiveTurn: true,
        session: makeSession({
          session_state: makeSessionStateFacts({
            activity: "executing",
            access: "live_control",
            interruptAvailable: true,
          }),
        }),
        timelineItems: [],
      },
      { queryClient },
    );

    await user.type(screen.getByRole("textbox"), "redirect now");
    await user.click(screen.getByRole("button", { name: /^send$/i }));

    await waitFor(() =>
      expect(view.outbox()).toMatchObject([
        { text: "redirect now", state: "delivered" },
      ]),
    );
    expect(screen.getByRole("textbox")).toHaveValue("");
  });

  describe("keyboard actions while a turn is running", () => {
    type Sent = { path: string; intent: string; text: string };
    function setup(locked: boolean) {
      const sent: Sent[] = [];
      const queryClient = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      });
      queryClient.setQueryData<SessionLockInfo | null>(
        ["session-lock", "sess-1"],
        {
          locked,
          holder: null,
          time_remaining_seconds: null,
          fork_available: true,
        },
      );
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        const p = String(path);
        if (p.endsWith("/lock")) {
          return Promise.resolve({ locked, fork_available: true });
        }
        if (init?.method === "POST" && p.endsWith("/input")) {
          const payload = JSON.parse(String(init.body ?? "{}"));
          sent.push({ path: "input", intent: payload.intent, text: payload.text });
          return Promise.resolve({
            outcome: payload.intent === "follow_up" ? "queued" : "sent",
            input_id: sent.length,
            intent: payload.intent,
            client_request_id: payload.client_request_id,
            queued: [],
          });
        }
        if (init?.method === "POST" && p.endsWith("/inputs-multipart")) {
          const form = init.body as FormData;
          const intent = String(form.get("intent"));
          sent.push({
            path: "multipart",
            intent,
            text: String(form.get("text") ?? ""),
          });
          return Promise.resolve({
            outcome: intent === "follow_up" ? "queued" : "sent",
            input_id: sent.length,
            intent,
            client_request_id: String(form.get("client_request_id")),
            queued: [],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const view = renderSessionChat(
        {
          chatMode: "managed_local",
          canFollowUp: true,
          canSteerActiveTurn: true,
          session: makeSession({ capabilities: { attach_images: true } }),
        },
        { queryClient },
      );
      return { sent, view };
    }
    async function attachImage(view: ReturnType<typeof setup>["view"]) {
      const user = userEvent.setup();
      const input = view.container.querySelector(
        'input[type="file"]',
      ) as HTMLInputElement;
      await user.upload(
        input,
        new File([new Uint8Array([1, 2, 3])], "shot.png", { type: "image/png" }),
      );
      await screen.findByAltText("shot.png");
    }

    it("Enter steers the running turn", async () => {
      const user = userEvent.setup();
      const { sent } = setup(true);
      await user.type(screen.getByRole("textbox"), "go left{Enter}");
      await waitFor(() => expect(sent).toHaveLength(1));
      expect(sent[0]).toMatchObject({ path: "input", intent: "auto", text: "go left" });
      await waitFor(() => expect(screen.getByRole("textbox")).toHaveValue(""));
    });

    it("Enter steers with an image attached", async () => {
      const user = userEvent.setup();
      const { sent, view } = setup(true);
      await attachImage(view);
      await user.type(screen.getByRole("textbox"), "see this{Enter}");
      await waitFor(() => expect(sent).toHaveLength(1));
      expect(sent[0]).toMatchObject({ path: "multipart", intent: "auto", text: "see this" });
      await waitFor(() =>
        expect(screen.queryByAltText("shot.png")).not.toBeInTheDocument(),
      );
    });

    it("Tab follows up with the draft and keeps focus handling local", async () => {
      const user = userEvent.setup();
      const { sent } = setup(true);
      await user.type(screen.getByRole("textbox"), "after this");
      await user.tab();
      await waitFor(() => expect(sent).toHaveLength(1));
      expect(sent[0]).toMatchObject({ path: "input", intent: "follow_up", text: "after this" });
    });

    it("Tab follows up with an image attached", async () => {
      const user = userEvent.setup();
      const { sent, view } = setup(true);
      await attachImage(view);
      await user.type(screen.getByRole("textbox"), "later");
      await user.tab();
      await waitFor(() => expect(sent).toHaveLength(1));
      expect(sent[0]).toMatchObject({ path: "multipart", intent: "follow_up", text: "later" });
    });

    it("Tab with an empty draft moves focus and sends nothing", async () => {
      const user = userEvent.setup();
      const { sent } = setup(true);
      const box = screen.getByRole("textbox");
      box.focus();
      await user.tab();
      expect(sent).toHaveLength(0);
      expect(box).not.toHaveFocus();
    });

    it("keeps Follow up secondary, with its Tab hint, while Send stays primary", async () => {
      setup(true);
      const followUp = screen.getByRole("button", { name: "Follow up" });
      expect(followUp).toHaveTextContent("Tab");
      expect(followUp).toHaveAttribute("type", "button");
      expect(followUp).toHaveAttribute("title", "Follow up after this turn (Tab)");
      const send = screen.getByRole("button", { name: "Send" });
      expect(send).toHaveAttribute("type", "submit");
      expect(send).toHaveAttribute(
        "title",
        "Enter steers this into the running turn. Tab follows up after it ends.",
      );
      expect(screen.queryByText(/queue/i)).not.toBeInTheDocument();
    });

    it("Enter at a turn boundary sends as a new turn", async () => {
      const user = userEvent.setup();
      const { sent } = setup(false);
      await user.type(screen.getByRole("textbox"), "next thing{Enter}");
      await waitFor(() => expect(sent).toHaveLength(1));
      expect(sent[0]).toMatchObject({ intent: "auto", text: "next thing" });
    });
  });

  describe("with the outbox in the transcript", () => {
    function mockSendOutcome(
      outcome: "sent" | "queued",
      text: string,
      // The intent the server applied, and whether a turn holds the lock.
      { intent = "auto", lock = { locked: false } }: { intent?: string; lock?: { locked: boolean } } = {},
    ) {
      const serverInputs = new Map<
        string,
        {
          id: number;
          client_request_id: string;
          text: string;
          intent: string;
          status: string;
          created_at: string | null;
          durable_event_id?: string;
        }
      >();
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        const requestPath = String(path);
        if (requestPath.endsWith("/lock")) {
          return Promise.resolve({ locked: lock.locked, fork_available: false });
        }
        if (requestPath.includes("/inputs?client_request_id=")) {
          const clientRequestId = new URLSearchParams(
            requestPath.split("?")[1] ?? "",
          ).get("client_request_id");
          const receipt = clientRequestId
            ? serverInputs.get(clientRequestId)
            : undefined;
          return Promise.resolve(receipt ? [receipt] : []);
        }
        if (requestPath.endsWith("/input") && init?.method === "POST") {
          const payload = JSON.parse(String(init.body ?? "{}"));
          const row = {
            id: 7,
            client_request_id: payload.client_request_id as string,
            text,
            intent,
            status: outcome === "sent" ? "delivered" : "queued",
            created_at: null,
          };
          serverInputs.set(row.client_request_id, row);
          return Promise.resolve({
            disposition: "accepted",
            outcome,
            input_id: 7,
            intent,
            client_request_id: row.client_request_id,
            queued: [row],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      return serverInputs;
    }




    it("hands a settled send the transcript lacks to its served receipt", async () => {
      // Bug C: "updates?" stayed pinned as "Sent" under every later row
      // because only this browser's outbox knew it. Once delivery settles,
      // the server's input row takes over and stands where the server put it.
      const user = userEvent.setup();
      const onOutboxChange = vi.fn();
      let row: QueuedInputSummary | null = null;
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        const requestPath = String(path);
        if (requestPath.endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (requestPath.includes("/inputs?client_request_id=")) {
          return Promise.resolve(row ? [row] : []);
        }
        if (requestPath.endsWith("/input") && init?.method === "POST") {
          const payload = JSON.parse(String(init.body ?? "{}"));
          row = {
            id: 8,
            client_request_id: payload.client_request_id,
            text: "updates?",
            intent: "auto",
            status: "delivered",
            created_at: "2026-10-07T00:46:24Z",
          };
          return Promise.resolve({
            disposition: "accepted",
            outcome: "sent",
            input_id: 8,
            intent: "auto",
            client_request_id: payload.client_request_id,
            queued: [row],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const view = renderSessionChat({ chatMode: "managed_local", timelineItems: [], onOutboxChange });

      await user.type(screen.getByRole("textbox"), "updates?");
      await user.click(screen.getByRole("button", { name: /send/i }));
      // The server has no row for it yet: this page's own row waits at the bottom.
      await waitFor(() => {
        const [entry] = lastOutbox(onOutboxChange);
        expect(entry).toMatchObject({ key: expect.stringMatching(/^pending:/), text: "updates?", state: "delivered" });
        expect(entry.placement).toBeUndefined();
      });
      // The projection brings its input row: the server's record owns it from
      // here, where the server put it.
      view.rerenderSessionChat({
        timelineItems: [loadedUserRow(9, "2026-10-07T00:50:00Z")],
        inputRows: inputRowsOf([row!], { placement: "anchored", after: 0 }),
      });
      await waitFor(() =>
        expect(lastOutbox(onOutboxChange)).toEqual([
          expect.objectContaining({
            key: expect.stringMatching(/^receipt:/),
            text: "updates?",
            state: "delivered",
            placement: "anchored",
            after: 0,
          }),
        ]),
      );
    });

    it("matches a delivered send by client_request_id even if the transcript rewords text", async () => {
      const user = userEvent.setup();
      const onOutboxChange = vi.fn();
      let sentClientRequestId = "";
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        const requestPath = String(path);
        if (requestPath.endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (requestPath.endsWith("/input") && init?.method === "POST") {
          const payload = JSON.parse(String(init.body ?? "{}"));
          sentClientRequestId = payload.client_request_id;
          return Promise.resolve({
            disposition: "accepted",
            outcome: "sent",
            live_input_id: "live-by-id",
            intent: "auto",
            client_request_id: sentClientRequestId,
            queued: [],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const { rerenderSessionChat } = renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
      });

      await user.type(screen.getByRole("textbox"), "by id");
      await user.click(screen.getByRole("button", { name: /send/i }));
      await waitFor(() =>
        expect(lastOutbox(onOutboxChange)).toMatchObject([
          { state: "delivered" },
        ]),
      );

      rerenderSessionChat({
        chatMode: "managed_local",
        onOutboxChange,
        timelineItems: [
          makeLonghouseUserItem({ clientRequestId: sentClientRequestId, text: "reworded" }),
        ],
      });
      await waitFor(() => expect(lastOutbox(onOutboxChange)).toEqual([]));
    });

    async function seedStoredImages(key: string, filename: string) {
      const db = await new Promise<IDBDatabase>((resolve) => {
        const request = window.indexedDB.open("longhouse-input-outbox", 1);
        request.onupgradeneeded = () =>
          request.result.createObjectStore("payloads");
        request.onsuccess = () => resolve(request.result);
      });
      await new Promise<void>((resolve) => {
        const request = db
          .transaction("payloads", "readwrite")
          .objectStore("payloads")
          .put(
            {
              attachments: [
                {
                  filename,
                  blob: new Blob([new Uint8Array([137, 80, 78, 71])], {
                    type: "image/png",
                  }),
                },
              ],
            },
            key,
          );
        request.onsuccess = () => resolve();
      });
    }

    it("recovers stuck sends on reload: no record is Not delivered with Retry, a delivering receipt keeps sending", async () => {
      // David's two rows (2026-11-29): a text send whose 503 left no receipt,
      // and an image send whose receipt write landed after its request gave
      // up, leaving the receipt delivering. On reload the first never reached
      // Longhouse, so it offers a same-ID Retry; the second is the server's
      // to settle, so it waits with nothing to press.
      const onOutboxChange = vi.fn();
      window.localStorage.setItem(
        "longhouse:session-input:sess-1:web-text-503",
        JSON.stringify({
          sessionId: "sess-1",
          text: "turn it fully off, close it out.",
          intent: "auto",
          clientRequestId: "web-text-503",
          model: null,
          attachments: [],
          createdAt: 1,
        }),
      );
      window.localStorage.setItem(
        "longhouse:session-input:sess-1:web-image-503",
        JSON.stringify({
          sessionId: "sess-1",
          text: "something broke sending you a message?",
          intent: "auto",
          clientRequestId: "web-image-503",
          model: null,
          attachments: [{ filename: "image.png", type: "image/png", size: 4 }],
          createdAt: 2,
        }),
      );
      await seedStoredImages(
        "longhouse:session-input:sess-1:web-image-503",
        "image.png",
      );
      const orphan = {
        id: null,
        live_input_id: "orphan-receipt",
        client_request_id: "web-image-503",
        text: "something broke sending you a message?",
        intent: "auto",
        status: "delivering",
        disposition: "accepted",
        delivery_status: "delivering",
        last_error: null,
        created_at: "2026-11-29T15:07:27Z",
        attachments: [],
      };
      requestMock.mockImplementation((path: string) => {
        const requestPath = String(path);
        if (requestPath.endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (requestPath.includes("/inputs?client_request_id=web-image-503")) {
          return Promise.resolve([orphan]);
        }
        if (requestPath.includes("/inputs?client_request_id=")) {
          return Promise.resolve([]);
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
      });

      const byId = (clientRequestId: string) =>
        lastOutbox(onOutboxChange).find(
          (entry) => entry.clientRequestId === clientRequestId,
        );
      await waitFor(
        () => {
          expect(byId("web-text-503")).toMatchObject({
            text: "turn it fully off, close it out.",
            state: "failed",
            detail: "couldn't reach Longhouse",
          });
          expect(byId("web-text-503")?.actions?.map((action) => action.label)).toEqual([
            "Retry",
            "Edit",
            "Discard",
          ]);
        },
        { timeout: 4_000 },
      );
      expect(byId("web-image-503")).toMatchObject({
        text: "something broke sending you a message?",
        state: "saved",
        detail: null,
      });
      expect(byId("web-image-503")?.actions).toBeUndefined();
      expect(
        requestMock.mock.calls.some(([path]) =>
          String(path).includes("client_request_id=web-image-503"),
        ),
      ).toBe(true);

      await act(async () => {
        byId("web-text-503")
          ?.actions?.find((action) => action.label === "Discard")
          ?.onClick();
      });
      await waitFor(() =>
        expect(lastOutbox(onOutboxChange).map((entry) => entry.clientRequestId)).toEqual([
          "web-image-503",
        ]),
      );
      expect(
        window.localStorage.getItem("longhouse:session-input:sess-1:web-text-503"),
      ).toBeNull();
      expect(
        JSON.parse(
          window.localStorage.getItem("longhouse:session-input-dismissals:sess-1") ?? "[]",
        ),
      ).toContain("web-text-503");
      // The image send is still the server's: it keeps waiting.
      expect(byId("web-image-503")).toMatchObject({ state: "saved" });
    });

    function attachImageSession() {
      return makeSession({
        provider: "claude",
        capabilities: { attach_images: true },
      });
    }

    async function sendImage(
      user: ReturnType<typeof userEvent.setup>,
      container: HTMLElement,
      text: string,
    ) {
      const input = container.querySelector(
        'input[type="file"]',
      ) as HTMLInputElement | null;
      expect(input).toBeTruthy();
      await user.upload(
        input!,
        new File([new Uint8Array([137, 80, 78, 71])], "image.png", {
          type: "image/png",
        }),
      );
      expect(await screen.findByAltText("image.png")).toBeInTheDocument();
      await user.type(screen.getByRole("textbox"), text);
      await user.click(screen.getByRole("button", { name: /send/i }));
    }

    it("keeps a multipart send whose receipt write was uncertain as sending, not re-sent, until the server gives up", async () => {
      // The receipt polls are seconds apart: the clock is advanced to them, not waited out.
      vi.useFakeTimers({ shouldAdvanceTime: true });
      try {
        const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime.bind(vi) });
        const onOutboxChange = vi.fn();
        const multipartIds: string[] = [];
        let receipt: Record<string, unknown> | null = null;
        requestMock.mockImplementation((path: string, init?: RequestInit) => {
          const requestPath = String(path);
          if (requestPath.endsWith("/lock")) {
            return Promise.resolve({ locked: false, fork_available: false });
          }
          if (requestPath.endsWith("/inputs-multipart") && init?.method === "POST") {
            const form = init.body as FormData;
            const clientRequestId = String(form.get("client_request_id"));
            multipartIds.push(clientRequestId);
            // The receipt write timed out behind a catalog writer backlog;
            // it committed a moment later, so the receipt now exists and
            // sits in delivering until the server settles it.
            receipt = {
              id: null,
              live_input_id: "late-receipt",
              client_request_id: clientRequestId,
              text: "something broke sending you a message?",
              intent: "auto",
              status: "delivering",
              last_error: null,
              created_at: "2026-11-29T15:07:27Z",
              attachments: [],
            };
            return Promise.reject(
              new ApiError({
                url: requestPath,
                status: 503,
                body: {
                  detail: {
                    error_code: "input_receipt_unknown",
                    message:
                      "The server could not persist this operation; retry with the same client_request_id.",
                    disposition: "unknown",
                    client_request_id: clientRequestId,
                  },
                },
              }),
            );
          }
          if (requestPath.includes("/inputs?client_request_id=")) {
            return Promise.resolve(receipt ? [receipt] : []);
          }
          return Promise.reject(new Error(`Unexpected request: ${path}`));
        });
        const { container } = renderSessionChat({
          chatMode: "managed_local",
          session: attachImageSession(),
          timelineItems: [],
          onOutboxChange,
        });

        await sendImage(user, container, "something broke sending you a message?");

        await waitFor(() => expect(multipartIds).toHaveLength(1));
        await waitFor(() => {
          const [entry] = lastOutbox(onOutboxChange);
          expect(entry).toMatchObject({
            text: "something broke sending you a message?",
            state: "saved",
            detail: null,
          });
          expect(entry.attachments?.map((a) => a.filename)).toEqual(["image.png"]);
          expect(entry.actions).toBeUndefined();
        });
        expect(container.querySelector(".session-chat-error")).toBeNull();
        const sendCall = requestMock.mock.calls.find(([path]) =>
          String(path).endsWith("/inputs-multipart"),
        );
        expect((sendCall?.[1] as RequestInit | undefined)?.signal).toBeInstanceOf(
          AbortSignal,
        );
        // Give the exact-receipt poll (still "delivering") time to answer: the
        // row keeps waiting and nothing re-sends it.
        await act(() => vi.advanceTimersByTimeAsync(2_500));
        expect(lastOutbox(onOutboxChange)[0]).toMatchObject({ state: "saved" });
        expect(lastOutbox(onOutboxChange)[0].actions).toBeUndefined();
        expect(multipartIds).toHaveLength(1);

        // The server gives up waiting for the machine: No answer, with Edit
        // and Hide but no Retry.
        receipt = {
          ...receipt!,
          status: "failed",
          last_error:
            "delivery_unknown: Input dispatch did not complete before the server deadline; check the transcript before resending.",
        };
        await act(() => vi.advanceTimersByTimeAsync(4_000));
        await waitFor(
          () => {
            const [entry] = lastOutbox(onOutboxChange);
            expect(entry).toMatchObject({
              state: "unconfirmed",
              detail: "it may still reach the agent",
            });
            expect(entry.attachments?.map((a) => a.filename)).toEqual(["image.png"]);
            expect(entry.actions?.map((action) => action.label)).toEqual([
              "Edit",
              "Hide",
            ]);
          },
        );
        expect(multipartIds).toHaveLength(1);

        await act(async () => {
          lastOutbox(onOutboxChange)[0]
            .actions?.find((action) => action.label === "Hide")
            ?.onClick();
        });
        await waitFor(() => expect(lastOutbox(onOutboxChange)).toEqual([]));
        expect(
          window.localStorage.getItem(
            `longhouse:session-input:sess-1:${multipartIds[0]}`,
          ),
        ).toBeNull();
      } finally {
        vi.useRealTimers();
      }
    });

    it("shows a POST answering 502 delivery_unknown as sending with nothing to press, and resolves it when the receipt reads delivered", async () => {
      // The incident: the message reached the agent, the server answered
      // delivery_unknown, and the row offered Retry and Discard.
      const user = userEvent.setup();
      const onOutboxChange = vi.fn();
      const postedIds: string[] = [];
      let receipt: Record<string, unknown> | null = null;
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        const requestPath = String(path);
        if (requestPath.endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (requestPath.endsWith("/input") && init?.method === "POST") {
          const payload = JSON.parse(String(init.body ?? "{}"));
          postedIds.push(payload.client_request_id);
          receipt = {
            id: 31,
            client_request_id: payload.client_request_id,
            text: payload.text,
            intent: "auto",
            status: "delivering",
            last_error: "delivery_unknown: the machine has not answered yet",
            created_at: null,
          };
          return Promise.reject(
            new ApiError({
              url: requestPath,
              status: 502,
              body: {
                detail: {
                  error_code: "delivery_unknown",
                  message: "The machine has not confirmed delivery.",
                  disposition: "accepted",
                  delivery_status: "delivering",
                  client_request_id: payload.client_request_id,
                },
              },
            }),
          );
        }
        if (requestPath.includes("/inputs?client_request_id=")) {
          return Promise.resolve(receipt ? [receipt] : []);
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const { container } = renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
      });

      await user.type(screen.getByRole("textbox"), "did this reach you?");
      await user.click(screen.getByRole("button", { name: /send/i }));
      await waitFor(() => expect(postedIds).toHaveLength(1));
      await act(() => waitForDuration(200));
      expect(lastOutbox(onOutboxChange)).toMatchObject([
        { text: "did this reach you?", state: "saved", detail: null },
      ]);
      expect(lastOutbox(onOutboxChange)[0].actions).toBeUndefined();
      expect(container.querySelector(".session-chat-error")).toBeNull();
      expect(screen.queryByText(/not confirmed|not settled/i)).toBeNull();

      // The machine answers: the exact receipt reads delivered.
      receipt = { ...receipt!, status: "delivered", last_error: null };
      await waitFor(
        () =>
          expect(lastOutbox(onOutboxChange)).toMatchObject([
            { text: "did this reach you?", state: "delivered" },
          ]),
        { timeout: 4_000 },
      );
      expect(lastOutbox(onOutboxChange)[0].actions).toBeUndefined();
      expect(postedIds).toHaveLength(1);
      expect(container.querySelector(".session-chat-error")).toBeNull();
    });

    it("keeps a multipart send the network keeps dropping as sending, then offers a same-ID Retry once Longhouse answers with no record", async () => {
      vi.useFakeTimers({ shouldAdvanceTime: true });
      try {
        const user = userEvent.setup({
          advanceTimers: vi.advanceTimersByTime.bind(vi),
        });
        const onOutboxChange = vi.fn();
        const multipartIds: string[] = [];
        let online = false;
        requestMock.mockImplementation((path: string, init?: RequestInit) => {
          const requestPath = String(path);
          if (requestPath.endsWith("/lock")) {
            return Promise.resolve({ locked: false, fork_available: false });
          }
          if (requestPath.endsWith("/inputs-multipart") && init?.method === "POST") {
            const clientRequestId = String(
              (init.body as FormData).get("client_request_id"),
            );
            multipartIds.push(clientRequestId);
            if (!online) return Promise.reject(new TypeError("Failed to fetch"));
            return Promise.resolve({
              disposition: "accepted",
              outcome: "sent",
              input_id: 9,
              intent: "auto",
              client_request_id: clientRequestId,
              queued: [],
            });
          }
          if (requestPath.includes("/inputs?client_request_id=")) {
            // Back online, Longhouse has no record of it.
            if (!online) return Promise.reject(new TypeError("Failed to fetch"));
            return Promise.resolve([]);
          }
          return Promise.reject(new Error(`Unexpected request: ${path}`));
        });
        const { container } = renderSessionChat({
          chatMode: "managed_local",
          session: attachImageSession(),
          timelineItems: [],
          onOutboxChange,
        });

        await sendImage(user, container, "look at this");
        await waitFor(() => expect(multipartIds.length).toBeGreaterThan(0));
        expect(lastOutbox(onOutboxChange)[0]).toMatchObject({
          state: "sending",
          detail: "reconnecting to Longhouse",
        });

        // Ride out the whole automatic same-ID re-send budget
        // (1 + 2 + 4 + 8 + 15 s) and well past it.
        for (let step = 0; step < 6; step += 1) {
          await act(async () => {
            await vi.advanceTimersByTimeAsync(10_000);
          });
        }
        // The first try plus five re-sends, all under one request ID.
        expect(multipartIds).toHaveLength(6);
        expect(new Set(multipartIds).size).toBe(1);
        // Nothing can read its receipt, so it may still have landed: it keeps
        // sending, with nothing to press and no composer error.
        expect(lastOutbox(onOutboxChange)[0]).toMatchObject({
          text: "look at this",
          state: "sending",
        });
        expect(lastOutbox(onOutboxChange)[0].actions).toBeUndefined();
        expect(container.querySelector(".session-chat-error")).toBeNull();

        online = true;
        await act(async () => {
          await vi.advanceTimersByTimeAsync(3_000);
        });
        await waitFor(() => {
          const [entry] = lastOutbox(onOutboxChange);
          expect(entry).toMatchObject({
            state: "failed",
            detail: "couldn't reach Longhouse",
          });
          expect(entry.attachments?.map((a) => a.filename)).toEqual(["image.png"]);
          expect(entry.actions?.map((action) => action.label)).toEqual([
            "Retry",
            "Edit",
            "Discard",
          ]);
        });
        expect(multipartIds).toHaveLength(6);

        await act(async () => {
          lastOutbox(onOutboxChange)[0]
            .actions?.find((action) => action.label === "Retry")
            ?.onClick();
        });
        await waitFor(() => expect(multipartIds).toHaveLength(7));
        expect(multipartIds[6]).toBe(multipartIds[0]);
        await waitFor(() =>
          expect(lastOutbox(onOutboxChange)[0]).toMatchObject({
            text: "look at this",
            state: "delivered",
          }),
        );
      } finally {
        vi.useRealTimers();
      }
    });

    it("keeps a cancelled queued operation editable until explicitly discarded", async () => {
      const user = userEvent.setup();
      const onOutboxChange = vi.fn();
      let cancelled = false;
      let clientRequestId = "";
      const receipt = () => ({
        live_input_id: "live-cancel-7",
        client_request_id: clientRequestId,
        text: "never mind",
        intent: "auto",
        status: cancelled ? "cancelled" : "queued",
        delivery: cancelled ? "cancelled" : "queued",
        last_error: cancelled ? "cancelled by user" : null,
        created_at: null,
      });
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        const requestPath = String(path);
        if (requestPath.endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (requestPath.includes("/inputs?client_request_id=")) {
          return Promise.resolve([receipt()]);
        }
        if (init?.method === "DELETE") {
          cancelled = true;
          return Promise.resolve({ cancelled: true, live_input_id: "live-cancel-7" });
        }
        if (requestPath.endsWith("/input") && init?.method === "POST") {
          const payload = JSON.parse(String(init.body ?? "{}"));
          clientRequestId = payload.client_request_id;
          return Promise.resolve({
            disposition: "accepted",
            outcome: "queued",
            live_input_id: "live-cancel-7",
            intent: "auto",
            client_request_id: clientRequestId,
            queued: [receipt()],
            receipt: receipt(),
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
      });

      await user.type(screen.getByRole("textbox"), "never mind");
      await user.click(screen.getByRole("button", { name: /send/i }));
      await waitFor(() =>
        expect(lastOutbox(onOutboxChange)[0]?.actions?.[0]?.label).toBe(
          "Cancel",
        ),
      );

      lastOutbox(onOutboxChange)[0].actions?.[0].onClick();
      await waitFor(() => {
        const [entry] = lastOutbox(onOutboxChange);
        expect(entry).toMatchObject({ text: "never mind", state: "failed" });
        expect(entry.actions?.map((action) => action.label)).toEqual([
          "Edit",
          "Discard",
        ]);
      });
      expect(cancelled).toBe(true);
      const outboxKey = `longhouse:session-input:sess-1:${clientRequestId}`;
      expect(window.localStorage.getItem(outboxKey)).not.toBeNull();

      lastOutbox(onOutboxChange)[0].actions?.[1]?.onClick();
      await waitFor(() => expect(lastOutbox(onOutboxChange)).toEqual([]));
      expect(window.localStorage.getItem(outboxKey)).toBeNull();
    });

    it("shows the server's plain sentence for a failed receipt, never its stored code", async () => {
      const onOutboxChange = vi.fn();
      requestMock.mockImplementation((path: string) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const receipts = [
        {
          id: 45,
          client_request_id: "server-failed-plain",
          text: "Reply with STEERED",
          intent: "steer",
          status: "failed",
          last_error:
            "steer_failed: Codex Console turn 5677f350 did not take the steer: app-server closed",
          last_error_code: "steer_failed",
          last_error_retryable: true,
          last_error_message:
            "Codex did not take this message. Send it again; if it keeps failing, check the session on its machine.",
          created_at: null,
        },
        // A steer refused because its turn had ended is never a failure of its own.
        {
          id: 46,
          client_request_id: "server-ended-steer",
          text: "too late",
          intent: "steer",
          status: "failed",
          last_error: "turn_ended: Codex Console turn 5677f350 did not take the steer: turn_not_steerable",
          last_error_code: "turn_ended",
          last_error_message: "The turn finished before your message arrived, so it was not added.",
          created_at: null,
        },
      ] as QueuedInputSummary[];

      renderSessionChat({ chatMode: "managed_local", timelineItems: [], onOutboxChange, inputRows: inputRowsOf(receipts) });
      await waitFor(() => {
        const entries = lastOutbox(onOutboxChange);
        expect(entries).toHaveLength(1);
        expect(entries[0]).toMatchObject({
          text: "Reply with STEERED",
          state: "failed",
          detail:
            "Codex did not take this message. Send it again; if it keeps failing, check the session on its machine.",
        });
      });
    });

    it("does not offer Retry for a failure after the agent may have read the message", async () => {
      const onOutboxChange = vi.fn();
      requestMock.mockImplementation((path: string) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });

      renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
        inputRows: inputRowsOf([
          {
            id: 47,
            client_request_id: "server-quota",
            text: "summarise the plan",
            intent: "auto",
            status: "failed",
            last_error: "provider_quota_exceeded: out of credits",
            last_error_code: "provider_quota_exceeded",
            last_error_message: "The provider is out of credits, so this turn stopped.",
            created_at: null,
          },
        ]),
      });
      await waitFor(() => {
        const [entry] = lastOutbox(onOutboxChange);
        expect(entry).toMatchObject({ text: "summarise the plan", state: "failed" });
        expect(entry.actions?.map((action) => action.label)).toEqual(["Discard"]);
      });
    });

    it("retries a failed receipt as a fresh send, images included", async () => {
      const onOutboxChange = vi.fn();
      const oldClientRequestId = "server-failed-retry";
      const imageUrl = `/api/sessions/sess-1/input-attachments/${oldClientRequestId}/0?token=t`;
      const failedReceipt = {
        id: 45,
        live_input_id: "failed-live-retry",
        client_request_id: oldClientRequestId,
        text: "my zeta vpn keeps turning off",
        intent: "auto",
        status: "failed",
        last_error: "provider_auth_required: Cursor needs you to sign in again",
        last_error_code: "provider_auth_required",
        last_error_retryable: true,
        last_error_message:
          "Cursor needs you to sign in again on the machine running this session. Sign in there, then send again.",
        created_at: null,
        attachments: [
          {
            filename: "vpn.png",
            mime_type: "image/png",
            byte_size: 8,
            url: imageUrl,
          },
        ],
      };
      const multipartCalls: FormData[] = [];
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        const requestPath = String(path);
        if (requestPath.endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (requestPath.includes("/inputs?client_request_id=")) {
          const requestedId = new URLSearchParams(
            requestPath.split("?")[1] ?? "",
          ).get("client_request_id");
          return Promise.resolve(
            requestedId === oldClientRequestId ? [failedReceipt] : [],
          );
        }
        if (requestPath.endsWith("/inputs-multipart") && init?.method === "POST") {
          const form = init.body as FormData;
          multipartCalls.push(form);
          return Promise.resolve({
            disposition: "accepted",
            outcome: "sent",
            input_id: 46,
            intent: form.get("intent"),
            client_request_id: form.get("client_request_id"),
            queued: [],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const imageBytes = new Uint8Array([137, 80, 78, 71]);
      const fetchMock = vi.fn(async () => ({
        ok: true,
        blob: async () => new Blob([imageBytes], { type: "image/png" }),
      }));
      vi.stubGlobal("fetch", fetchMock);
      try {
        renderSessionChat({
          chatMode: "managed_local",
          canFollowUp: true,
          timelineItems: [],
          onOutboxChange,
          inputRows: inputRowsOf([failedReceipt as QueuedInputSummary]),
        });
        await waitFor(() => {
          const [entry] = lastOutbox(onOutboxChange);
          expect(entry).toMatchObject({
            text: "my zeta vpn keeps turning off",
            state: "failed",
          });
          expect(entry.actions?.map((action) => action.label)).toEqual([
            "Retry",
            "Discard",
          ]);
        });

        await act(async () => {
          lastOutbox(onOutboxChange)[0].actions
            ?.find((action) => action.label === "Retry")
            ?.onClick();
          await Promise.resolve();
        });
        await waitFor(() => expect(multipartCalls).toHaveLength(1));
        const form = multipartCalls[0];
        expect(form.get("text")).toBe("my zeta vpn keeps turning off");
        expect(form.get("intent")).toBe("auto");
        expect(form.get("client_request_id")).not.toBe(oldClientRequestId);
        const sentImage = form.get("attachments");
        expect(sentImage).toBeInstanceOf(File);
        expect((sentImage as File).name).toBe("vpn.png");
        expect(fetchMock).toHaveBeenCalledWith(imageUrl, {
          credentials: "same-origin",
        });
      } finally {
        vi.unstubAllGlobals();
      }
    });

    it("keeps a dismissed recent failed receipt hidden after remount", async () => {
      const clientRequestId = "server-failed-1";
      const onOutboxChange = vi.fn();
      const failedReceipt = {
        id: 44,
        client_request_id: clientRequestId,
        text: "discard this failed input",
        intent: "auto",
        status: "failed",
        last_error: "provider_launch_failed: process did not start",
        last_error_retryable: true,
        created_at: null,
      };
      requestMock.mockImplementation((path: string) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const inputRows = inputRowsOf([failedReceipt as QueuedInputSummary]);

      const firstView = renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
        inputRows,
      });
      await waitFor(() => {
        const [entry] = lastOutbox(onOutboxChange);
        expect(entry).toMatchObject({
          text: "discard this failed input",
          state: "failed",
        });
        expect(entry.actions?.map((action) => action.label)).toEqual([
          "Retry",
          "Discard",
        ]);
      });

      lastOutbox(onOutboxChange)[0].actions
        ?.find((action) => action.label === "Discard")
        ?.onClick();
      await waitFor(() => expect(lastOutbox(onOutboxChange)).toEqual([]));
      firstView.unmount();

      // The projection still carries it; this browser hid it.
      const secondView = renderSessionChat({ chatMode: "managed_local", timelineItems: [], inputRows });
      await act(() => waitForDuration(50));
      expect(secondView.outbox()).toEqual([]);
    });

    it("restores the stored model when editing a failed operation", async () => {
      const user = userEvent.setup();
      const onOutboxChange = vi.fn();
      const clientRequestId = "failed-edit-model";
      const savedModel = "provider-model-at-send";
      const failedReceipt = {
        id: 31,
        client_request_id: clientRequestId,
        text: "keep this model",
        intent: "auto",
        status: "failed",
        last_error: "provider_launch_failed: provider did not start",
        last_error_code: "provider_launch_failed",
        last_error_retryable: true,
        created_at: null,
      };
      const requestBodies: Record<string, unknown>[] = [];
      window.localStorage.setItem(
        `longhouse:session-input:sess-1:${clientRequestId}`,
        JSON.stringify({
          sessionId: "sess-1",
          text: "keep this model",
          intent: "auto",
          clientRequestId,
          model: savedModel,
          attachments: [],
          createdAt: 1,
        }),
      );
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        const requestPath = String(path);
        if (requestPath.endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (requestPath.includes("/inputs?client_request_id=")) {
          const requestedId = new URLSearchParams(
            requestPath.split("?")[1] ?? "",
          ).get("client_request_id");
          return Promise.resolve(
            requestedId === clientRequestId ? [failedReceipt] : [],
          );
        }
        if (requestPath.endsWith("/input") && init?.method === "POST") {
          const payload = JSON.parse(String(init.body ?? "{}")) as Record<
            string,
            unknown
          >;
          requestBodies.push(payload);
          return Promise.resolve({
            disposition: "accepted",
            outcome: "sent",
            input_id: 32,
            intent: "auto",
            client_request_id: payload.client_request_id,
            queued: [],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });

      const view = renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
        session: makeSession({ selected_model: "current-picker-model" }),
      });
      await waitFor(() =>
        expect(lastOutbox(onOutboxChange)).toMatchObject([
          { text: "keep this model", state: "failed" },
        ]),
      );
      act(() =>
        lastOutbox(onOutboxChange)[0].actions
          ?.find((action) => action.label === "Edit")
          ?.onClick(),
      );
      expect(screen.getByRole("textbox")).toHaveValue("keep this model");
      await user.click(screen.getByRole("button", { name: /send/i }));
      await waitFor(() => expect(requestBodies).toHaveLength(1));
      expect(requestBodies[0].model).toBe(savedModel);
      expect(requestBodies[0].client_request_id).not.toBe(clientRequestId);

      // The projection still carries the old failed receipt: the edit replaced it.
      view.rerenderSessionChat({ inputRows: inputRowsOf([failedReceipt as QueuedInputSummary]) });
      await waitFor(() =>
        expect(lastOutbox(onOutboxChange)).toMatchObject([
          { text: "keep this model", state: "delivered" },
        ]),
      );
      expect(lastOutbox(onOutboxChange)).toHaveLength(1);
    });

    it("replaces the failed operation being edited when Follow up sends", async () => {
      const user = userEvent.setup();
      const onOutboxChange = vi.fn();
      const clientRequestId = "failed-queue-next";
      const text = "queue this instruction";
      const failedReceipt = {
        id: 31,
        live_input_id: "failed-live-queue",
        client_request_id: clientRequestId,
        text,
        intent: "auto",
        status: "failed",
        last_error: "provider_launch_failed: provider did not start",
        last_error_retryable: true,
        created_at: null,
      };
      const requestIds: string[] = [];
      const queryClient = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      });
      queryClient.setQueryData<SessionLockInfo | null>(
        ["session-lock", "sess-1"],
        {
          locked: true,
          holder: null,
          time_remaining_seconds: null,
          fork_available: true,
        },
      );
      const failedKey = `longhouse:session-input:sess-1:${clientRequestId}`;
      window.localStorage.setItem(
        failedKey,
        JSON.stringify({
          sessionId: "sess-1",
          text,
          intent: "auto",
          clientRequestId,
          model: "codex-model-at-send",
          attachments: [],
          createdAt: 1,
        }),
      );
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        const requestPath = String(path);
        if (requestPath.endsWith("/lock")) {
          return Promise.resolve({ locked: true, fork_available: true });
        }
        if (requestPath.includes("/inputs?client_request_id=")) {
          const requestedId = new URLSearchParams(
            requestPath.split("?")[1] ?? "",
          ).get("client_request_id");
          return Promise.resolve(
            requestedId === clientRequestId ? [failedReceipt] : [],
          );
        }
        if (requestPath.endsWith("/input") && init?.method === "POST") {
          const payload = JSON.parse(String(init.body ?? "{}"));
          requestIds.push(payload.client_request_id);
          return Promise.resolve({
            disposition: "accepted",
            outcome: "queued",
            input_id: 32,
            client_request_id: payload.client_request_id,
            intent: "follow_up",
            queued: [
              {
                id: 32,
                client_request_id: payload.client_request_id,
                text: payload.text,
                intent: "follow_up",
                status: "queued",
                created_at: null,
              },
            ],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });

      renderSessionChat({
        chatMode: "managed_local",
        canSteerActiveTurn: true,
        canFollowUp: true,
        timelineItems: [],
        onOutboxChange,
        session: makeSession({ provider: "codex" }),
      }, { queryClient });
      await waitFor(() => {
        const [entry] = lastOutbox(onOutboxChange);
        expect(entry).toMatchObject({ text, state: "failed" });
        expect(entry.actions?.map((action) => action.label)).toEqual([
          "Retry",
          "Edit",
          "Discard",
        ]);
      });

      act(() => {
        lastOutbox(onOutboxChange)[0].actions
          ?.find((action) => action.label === "Edit")
          ?.onClick();
      });
      expect(screen.getByRole("textbox")).toHaveValue(text);
      await user.click(screen.getByRole("button", { name: /^follow up/i }));

      await waitFor(() => expect(requestIds).toHaveLength(1));
      const replacementId = requestIds[0];
      expect(replacementId).not.toBe(clientRequestId);
      expect(window.localStorage.getItem(failedKey)).toBeNull();
      expect(
        window.localStorage.getItem(
          `longhouse:session-input:sess-1:${replacementId}`,
        ),
      ).not.toBeNull();
      await waitFor(() =>
        expect(lastOutbox(onOutboxChange)).toMatchObject([
          { text, state: "follow-up" },
        ]),
      );
      expect(lastOutbox(onOutboxChange)).toHaveLength(1);
    });

    it("sends an edited image with Follow up", async () => {
      const user = userEvent.setup();
      const onOutboxChange = vi.fn();
      const text = "include this image";
      let failedReceipt:
        | {
            id: number;
            live_input_id: string;
            client_request_id: string;
            text: string;
            intent: "auto";
            status: "failed";
            last_error: string;
            created_at: null;
          }
        | null = null;
      let multipartPosts = 0;
      let lastMultipartIntent = "";
      let textPosts = 0;
      let clientRequestId = "";
      let locked = false;
      const queryClient = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      });
      queryClient.setQueryData<SessionLockInfo | null>(
        ["session-lock", "sess-1"],
        {
          locked: false,
          holder: null,
          time_remaining_seconds: null,
          fork_available: true,
        },
      );
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        const requestPath = String(path);
        if (requestPath.endsWith("/lock")) {
          return Promise.resolve({ locked, fork_available: true });
        }
        if (requestPath.includes("/inputs?client_request_id=")) {
          return Promise.resolve(failedReceipt ? [failedReceipt] : []);
        }
        if (
          requestPath.endsWith("/inputs-multipart") &&
          init?.method === "POST"
        ) {
          multipartPosts += 1;
          const form = init.body as FormData;
          lastMultipartIntent = String(form.get("intent"));
          clientRequestId = String(form.get("client_request_id"));
          failedReceipt = {
            id: 44,
            live_input_id: "failed-image-input",
            client_request_id: clientRequestId,
            text: String(form.get("text") ?? ""),
            intent: "auto",
            status: "failed",
            last_error: "provider_launch_failed: provider did not start",
            last_error_retryable: true,
            created_at: null,
          };
          return Promise.reject(
            new ApiError({
              url: requestPath,
              status: 502,
              body: {
                detail: {
                  error_code: "provider_launch_failed",
                  retryable: true,
                  message: "provider did not start",
                  disposition: "accepted",
                  delivery_status: "failed",
                  client_request_id: clientRequestId,
                  live_input_id: "failed-image-input",
                },
              },
            }),
          );
        }
        if (requestPath.endsWith("/input") && init?.method === "POST") {
          textPosts += 1;
          return Promise.resolve({
            disposition: "accepted",
            outcome: "queued",
            intent: "follow_up",
            client_request_id: "unexpected-queue",
            queued: [],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });

      const view = renderSessionChat(
        {
          chatMode: "managed_local",
          canFollowUp: true,
          canSteerActiveTurn: true,
          timelineItems: [],
          onOutboxChange,
          session: makeSession({
            provider: "codex",
            capabilities: { attach_images: true },
          }),
        },
        { queryClient },
      );
      const input = view.container.querySelector(
        'input[type="file"]',
      ) as HTMLInputElement | null;
      expect(input).toBeTruthy();
      await user.upload(
        input!,
        new File([new Uint8Array([1, 2, 3])], "support.png", {
          type: "image/png",
        }),
      );
      await user.type(screen.getByRole("textbox"), text);
      await user.click(screen.getByRole("button", { name: /send/i }));
      await waitFor(() =>
        expect(lastOutbox(onOutboxChange)).toMatchObject([
          { text, state: "failed" },
        ]),
      );

      act(() => {
        lastOutbox(onOutboxChange)[0].actions
          ?.find((action) => action.label === "Edit")
          ?.onClick();
      });
      expect(screen.getByRole("textbox")).toHaveValue(text);
      expect(await screen.findByAltText("support.png")).toBeInTheDocument();
      locked = true;
      await act(async () => {
        queryClient.setQueryData<SessionLockInfo | null>(
          ["session-lock", "sess-1"],
          {
            locked: true,
            holder: null,
            time_remaining_seconds: null,
            fork_available: true,
          },
        );
      });
      await screen.findByRole("button", { name: /^follow up/i });
      await user.click(screen.getByRole("button", { name: /^follow up/i }));

      await waitFor(() => expect(multipartPosts).toBe(2));
      expect(lastMultipartIntent).toBe("follow_up");
      expect(textPosts).toBe(0);
    });

    it("reports an auto send the server holds as waiting, with a cancel action", async () => {
      const user = userEvent.setup();
      const onOutboxChange = vi.fn();
      mockSendOutcome("queued", "after this");
      renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
      });

      await user.type(screen.getByRole("textbox"), "after this");
      await user.click(screen.getByRole("button", { name: /send/i }));

      // Parked behind an older input, not a follow-up the user chose.
      await waitFor(() => {
        const [entry] = lastOutbox(onOutboxChange);
        expect(entry).toMatchObject({ text: "after this", state: "waiting" });
        expect(entry.actions?.map((action) => action.label)).toEqual([
          "Cancel",
        ]);
      });
    });

    it("reports a follow-up receipt as following up after this turn", async () => {
      const user = userEvent.setup();
      const onOutboxChange = vi.fn();
      mockSendOutcome("queued", "after this", { intent: "follow_up" });
      renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
      });

      await user.type(screen.getByRole("textbox"), "after this");
      await user.click(screen.getByRole("button", { name: /send/i }));

      await waitFor(() => {
        const [entry] = lastOutbox(onOutboxChange);
        expect(entry).toMatchObject({ text: "after this", state: "follow-up" });
        expect(entry.actions?.map((action) => action.label)).toEqual([
          "Cancel",
        ]);
      });
    });

    it("keeps a delivered steer waiting at the tail until the echo says the agent read it", async () => {
      const user = userEvent.setup();
      const onOutboxChange = vi.fn();
      const serverInputs = mockSendOutcome("sent", "go left", {
        intent: "steer",
        lock: { locked: true },
      });
      const queryClient = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      });
      queryClient.setQueryData<SessionLockInfo | null>(
        ["session-lock", "sess-1"],
        { locked: true, holder: null, time_remaining_seconds: null, fork_available: false },
      );
      const view = renderSessionChat(
        {
          chatMode: "managed_local",
          canSteerActiveTurn: true,
          timelineItems: [],
          onOutboxChange,
        },
        { queryClient },
      );
      try {
        await user.type(screen.getByRole("textbox"), "go left");
        await user.click(screen.getByRole("button", { name: /^send$/i }));
        await waitFor(() =>
          expect(lastOutbox(onOutboxChange)).toMatchObject([
            // Below the running turn's work before the server has placed it.
            { text: "go left", state: "steering", placement: "tail" },
          ]),
        );

        // The projection brings the steer's input row. The provider has it;
        // the agent has not read it, so nothing about the row changes.
        const [steer] = [...serverInputs.values()];
        view.rerenderSessionChat({
          inputRows: inputRowsOf([{ ...steer, created_at: new Date().toISOString() } as QueuedInputSummary], {
            placement: "tail",
            after: -1,
          }),
        });
        await waitFor(() =>
          expect(lastOutbox(onOutboxChange)).toMatchObject([
            { text: "go left", state: "steering", placement: "tail", after: -1 },
          ]),
        );

        // The provider wrote it down: the server serves its transcript row in
        // place of its input row, and the outbox leaves it to that row.
        view.rerenderSessionChat({
          inputRows: [],
          timelineItems: [makeLonghouseUserItem({ clientRequestId: steer.client_request_id, text: "go left" })],
        });
        await waitFor(() => expect(lastOutbox(onOutboxChange)).toEqual([]));
      } finally {
        view.unmount();
        queryClient.clear();
      }
    });
    it("retains Console input bytes until the exact turn completes", async () => {
      const user = userEvent.setup();
      const onOutboxChange = vi.fn();
      let exactState = "starting";
      let clientRequestId = "";
      const receipt = () => ({
        id: null,
        live_input_id: "turn-1",
        client_request_id: clientRequestId,
        text: "keep this Console turn",
        intent: "auto",
        status: "delivered",
        turn: {
          turn_id: "turn-1",
          run_id: "run-1",
          state: exactState,
          is_fresh: true,
        },
        created_at: null,
      });
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        const requestPath = String(path);
        if (requestPath.endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (requestPath.includes("/inputs?client_request_id=")) {
          return Promise.resolve([receipt()]);
        }
        if (requestPath.endsWith("/input") && init?.method === "POST") {
          const payload = JSON.parse(String(init.body ?? "{}"));
          clientRequestId = payload.client_request_id;
          return Promise.resolve({
            disposition: "accepted",
            outcome: "sent",
            input_id: null,
            live_input_id: "turn-1",
            intent: "auto",
            client_request_id: clientRequestId,
            turn: { turn_id: "turn-1", run_id: "run-1", state: "starting", is_fresh: true },
            queued: [],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });

      const view = renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
      });
      await user.type(screen.getByRole("textbox"), "keep this Console turn");
      await user.click(screen.getByRole("button", { name: /send/i }));
      await waitFor(() =>
        expect(lastOutbox(onOutboxChange)).toMatchObject([
          { state: "delivered", text: "keep this Console turn" },
        ]),
      );
      const outboxKey = `longhouse:session-input:sess-1:${clientRequestId}`;
      expect(window.localStorage.getItem(outboxKey)).not.toBeNull();

      exactState = "completed";
      await act(async () => {
        await view.queryClient.invalidateQueries({
          queryKey: ["session-input", "sess-1", clientRequestId],
        });
      });
      await waitFor(() => {
        expect(JSON.parse(window.localStorage.getItem(outboxKey) ?? "null")).toMatchObject({
          deliveryConfirmed: true,
          attachments: [],
        });
        expect(lastOutbox(onOutboxChange)).toMatchObject([
          { state: "delivered", text: "keep this Console turn" },
        ]);
      });
    });

    it("preserves wake origin on server-owned transcript rows", async () => {
      const onOutboxChange = vi.fn();
      const wakeText = "Background task finished: the branch is ready";
      requestMock.mockImplementation((path: string) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });

      const listedReceipts = [
        {
          id: 81,
          live_input_id: "wake-input-1",
          client_request_id: "wake:invocation-1:1",
          // The receipt records its own origin (the server backfilled old rows).
          origin: "wake",
          text: wakeText,
          intent: "auto",
          status: "delivered",
          turn: {
            turn_id: "wake-turn-1",
            run_id: "wake-run-1",
            state: "active",
            origin: "wake",
            is_fresh: true,
          },
          created_at: "2026-04-15T16:11:55Z",
        },
      ] as QueuedInputSummary[];
      const view = renderSessionChat({
        inputRows: inputRowsOf(listedReceipts),
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
        session: makeSession(),
      });
      try {
        await waitFor(() =>
          expect(lastOutbox(onOutboxChange)).toMatchObject([
            { origin: "wake", text: wakeText, state: "delivered" },
          ]),
        );
      } finally {
        view.unmount();
        view.queryClient.clear();
      }
    });

    it("follows a remote Console turn from the projection's input row, never polling for it", async () => {
      const onOutboxChange = vi.fn();
      const receipt = (status: "delivering" | "delivered", state: string): QueuedInputSummary => ({
        id: 71,
        client_request_id: "remote-console-turn",
        text: "",
        intent: "auto",
        status,
        turn: { turn_id: "remote-turn-1", run_id: "remote-run-1", state, is_fresh: true },
        created_at: null,
        attachments: [{ filename: "reference.png", mime_type: "image/png", byte_size: 123, url: "" }],
      });
      requestMock.mockImplementation((path: string) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const view = renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
        session: makeSession({ provider: "codex" }),
        inputRows: inputRowsOf([receipt("delivering", "active")], { placement: "anchored", after: 4 }),
      });
      try {
        await waitFor(() =>
          expect(lastOutbox(onOutboxChange)).toMatchObject([
            {
              state: "saved",
              starting: true,
              placement: "anchored",
              after: 4,
              attachments: [{ filename: "reference.png", mimeType: "image/png", byteSize: 123 }],
            },
          ]),
        );
        // A console_turn wake moved the row; the page reads nothing itself.
        view.rerenderSessionChat({
          inputRows: inputRowsOf([receipt("delivered", "completed")], { placement: "anchored", after: 4 }),
        });
        await waitFor(() => expect(lastOutbox(onOutboxChange)).toMatchObject([{ state: "delivered" }]));
        expect(lastOutbox(onOutboxChange)[0].starting).toBeFalsy();
        expect(requestMock.mock.calls.every(([path]) => String(path).endsWith("/lock"))).toBe(true);
      } finally {
        view.unmount();
        view.queryClient.clear();
      }
    });

    it("shows a remote stale Console receipt as no signal, still sending with nothing to press, without polling", async () => {
      const onOutboxChange = vi.fn();
      requestMock.mockImplementation((path: string) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const listedReceipts = [
        {
          id: 71,
          client_request_id: "stale-console-turn",
          text: "stale remote input",
          intent: "auto",
          status: "delivered",
          turn: {
            turn_id: "stale-turn-1",
            run_id: "stale-run-1",
            state: "active",
            is_fresh: false,
          },
          created_at: null,
          attachments: [],
        },
        {
          id: 72,
          client_request_id: "stale-console-delivering",
          text: "stale undelivered input",
          intent: "auto",
          status: "delivering",
          turn: {
            turn_id: "stale-turn-2",
            run_id: "stale-run-2",
            state: "starting",
            is_fresh: false,
          },
          created_at: null,
          attachments: [],
        },
      ] as QueuedInputSummary[];

      const queryClient = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      });
      const view = renderSessionChat(
        {
          chatMode: "managed_local",
          timelineItems: [],
          onOutboxChange,
          session: makeSession({ provider: "codex" }),
          inputRows: inputRowsOf(listedReceipts),
        },
        { queryClient },
      );
      const noSignal =
        "no recent signal from its machine, so its status is unknown";
      const stateByText = () =>
        Object.fromEntries(
          lastOutbox(onOutboxChange).map((entry) => [entry.text, entry]),
        );
      try {
        // The agent took the first message, so it stays delivered; the
        // undelivered one is still the server's, so it waits as saved.
        // Neither claims a failure or offers an action.
        await waitFor(() =>
          expect(stateByText()).toMatchObject({
            "stale remote input": { state: "delivered", detail: noSignal },
            "stale undelivered input": { state: "saved", detail: noSignal },
          }),
        );
        expect(stateByText()["stale remote input"]?.actions).toBeUndefined();
        expect(stateByText()["stale undelivered input"]?.actions).toBeUndefined();
        await waitForDuration(2_100);
        expect(requestMock.mock.calls.every(([path]) => String(path).endsWith("/lock"))).toBe(true);
        expect(stateByText()["stale remote input"]?.state).toBe("delivered");
        expect(stateByText()["stale undelivered input"]?.state).toBe("saved");
      } finally {
        view.unmount();
        queryClient.clear();
      }
    });

    it("never shows a transcript-linked receipt in the outbox, whatever its turn says", async () => {
      const onOutboxChange = vi.fn();
      // A run-end that never arrived leaves turns active or queued and stale;
      // the server links the transcript event for delivering receipts too.
      const linked = (id: number, status: string, state: string) => ({
        id,
        client_request_id: `linked-${id}`,
        text: `answered input ${id}`,
        intent: "auto",
        status,
        durable_event_id: String(id),
        turn: { turn_id: `turn-${id}`, run_id: `run-${id}`, state, is_fresh: false },
        created_at: null,
        attachments: [],
      });
      requestMock.mockImplementation((path: string) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const queryClient = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      });
      // The server leaves these out; a stale copy is still never drawn.
      const view = renderSessionChat(
        {
          chatMode: "managed_local",
          timelineItems: [loadedUserRow(72), loadedUserRow(73), loadedUserRow(74)],
          onOutboxChange,
          session: makeSession({ provider: "codex" }),
          inputRows: inputRowsOf([
            linked(72, "delivered", "active"),
            linked(73, "delivered", "queued"),
            linked(74, "delivering", "active"),
          ] as QueuedInputSummary[]),
        },
        { queryClient },
      );
      try {
        await waitForDuration(300);
        expect(lastOutbox(onOutboxChange)).toEqual([]);
      } finally {
        view.unmount();
        queryClient.clear();
      }
    });

    it("settles this browser's send once its linked transcript row is loaded, even if the turn never ends", async () => {
      const onOutboxChange = vi.fn();
      let linked = false;
      let clientRequestId = "";
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (String(path).includes("/inputs?client_request_id=")) {
          return Promise.resolve([
            {
              id: 81,
              client_request_id: clientRequestId,
              text: "start the turn",
              intent: "auto",
              status: "delivered",
              ...(linked ? { durable_event_id: "81" } : {}),
              turn: {
                turn_id: "turn-81",
                run_id: "run-81",
                state: "active",
                is_fresh: !linked,
              },
              created_at: null,
            },
          ]);
        }
        if (String(path).endsWith("/input") && init?.method === "POST") {
          clientRequestId = JSON.parse(String(init.body ?? "{}")).client_request_id;
          return Promise.resolve({
            disposition: "accepted",
            outcome: "sent",
            input_id: 81,
            intent: "auto",
            client_request_id: clientRequestId,
            turn: { turn_id: "turn-81", run_id: "run-81", state: "active", is_fresh: true },
            queued: [],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const view = renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
      });
      fireEvent.change(screen.getByRole("textbox"), {
        target: { value: "start the turn" },
      });
      fireEvent.click(screen.getByRole("button", { name: /send/i }));
      await waitFor(() => {
        expect(lastOutbox(onOutboxChange)).toMatchObject([
          { state: "delivered", text: "start the turn" },
        ]);
      });

      // The server linked the message to a transcript row this page has not
      // read yet: its row stays, so the message never blanks.
      linked = true;
      await act(async () => {
        await view.queryClient.invalidateQueries({
          queryKey: ["session-input", "sess-1", clientRequestId],
        });
      });
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 50));
      });
      expect(lastOutbox(onOutboxChange)).toMatchObject([{ text: "start the turn" }]);
      // The row is loaded; the run-end never arrived, so the turn reads
      // active and stale. That is not "Not confirmed": the server's
      // transcript row owns it from here, and this page lets its own row go.
      view.rerenderSessionChat({
        timelineItems: [makeLonghouseUserItem({ clientRequestId, text: "start the turn" })],
      });
      await waitFor(() => {
        expect(lastOutbox(onOutboxChange)).toEqual([]);
      });
      expect(
        window.localStorage.getItem(`longhouse:session-input:sess-1:${clientRequestId}`),
      ).toBeNull();
    });

    it("reports no outbox row for a transcript-linked failed or delivery-unknown receipt", async () => {
      requestMock.mockImplementation((path: string) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const queryClient = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      });
      const listedReceipts = [
        {
          id: 73,
          client_request_id: "linked-delivering",
          text: "linked while delivering",
          intent: "auto",
          status: "delivering",
          last_error: "provider_delivery_unknown: lost the ack",
          durable_event_id: "73",
          turn: { turn_id: "t1", run_id: "r1", state: "active", is_fresh: false },
          created_at: null,
          attachments: [],
        },
        {
          id: 74,
          client_request_id: "linked-failed",
          text: "linked then failed",
          intent: "auto",
          status: "failed",
          last_error: "provider exited",
          durable_event_id: "74",
          turn: { turn_id: "t2", run_id: "r2", state: "failed", is_fresh: false },
          created_at: null,
          attachments: [],
        },
      ] as QueuedInputSummary[];
      const view = renderSessionChat(
        {
          inputRows: inputRowsOf(listedReceipts),
          chatMode: "managed_local",
          timelineItems: [loadedUserRow(73), loadedUserRow(74)],
          session: makeSession({ provider: "codex" }),
        },
        { queryClient },
      );
      try {
        await act(() => waitForDuration(300));
        expect(view.onOutboxChange).toHaveBeenCalled();
        expect(view.outbox()).toEqual([]);
      } finally {
        view.unmount();
        queryClient.clear();
      }
    });

    it("keeps a delivered Helm summary until transcript echo across reload", async () => {
      const user = userEvent.setup();
      const onOutboxChange = vi.fn();
      let multipartBody: FormData | null = null;
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        const requestPath = String(path);
        if (requestPath.endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (requestPath.includes("/inputs?client_request_id=")) {
          return Promise.resolve([]);
        }
        if (
          requestPath.endsWith("/inputs-multipart") &&
          init?.method === "POST"
        ) {
          multipartBody = init.body as FormData;
          return Promise.resolve({
            disposition: "accepted",
            outcome: "sent",
            input_id: 44,
            intent: "auto",
            client_request_id: (multipartBody as FormData).get(
              "client_request_id",
            ),
            queued: [],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const session = makeSession({
        origin_kind: "console",
        provider: "codex",
        capabilities: { attach_images: true },
        session_state: makeSessionStateFacts({
          access: "live_control",
          mode: "console",
        }),
      });
      const first = renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
        session,
      });
      const input = first.container.querySelector(
        'input[type="file"]',
      ) as HTMLInputElement | null;
      expect(input).toBeTruthy();
      await user.upload(
        input!,
        new File([new Uint8Array([1, 2, 3])], "reference.png", {
          type: "image/png",
        }),
      );
      await user.type(
        screen.getByRole("textbox", { name: "Next instruction" }),
        "no transcript echo yet",
      );
      await user.click(screen.getByRole("button", { name: /send/i }));
      await waitFor(() =>
        expect(lastOutbox(onOutboxChange)).toMatchObject([
          {
            state: "delivered",
            text: "no transcript echo yet",
            attachments: [
              { filename: "reference.png", mimeType: "image/png", byteSize: 3 },
            ],
          },
        ]),
      );

      const clientRequestId = String(multipartBody?.get("client_request_id"));
      const key = `longhouse:session-input:sess-1:${clientRequestId}`;
      const stored = JSON.parse(window.localStorage.getItem(key) ?? "null");
      expect(stored).toMatchObject({
        deliveryConfirmed: true,
        attachments: [{ filename: "reference.png", type: "image/png", size: 3 }],
      });

      const databaseOpen = Promise.withResolvers<IDBDatabase>();
      const openRequest = window.indexedDB.open("longhouse-input-outbox", 1);
      openRequest.onsuccess = () => databaseOpen.resolve(openRequest.result);
      openRequest.onerror = () =>
        databaseOpen.reject(openRequest.error ?? new Error("IDB open failed"));
      const database = await databaseOpen.promise;
      const payloadRead = Promise.withResolvers<unknown>();
      const payloadRequest = database
        .transaction("payloads", "readonly")
        .objectStore("payloads")
        .get(key);
      payloadRequest.onsuccess = () => payloadRead.resolve(payloadRequest.result);
      payloadRequest.onerror = () =>
        payloadRead.reject(payloadRequest.error ?? new Error("IDB read failed"));
      expect(await payloadRead.promise).toBeUndefined();
      if (typeof database.close === "function") database.close();
      await waitForDuration(2_100);
      expect(lastOutbox(onOutboxChange)[0]?.state).toBe("delivered");
      first.unmount();

      const reopened = renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
        session,
      });
      await waitFor(() =>
        expect(lastOutbox(onOutboxChange)).toMatchObject([
          {
            state: "delivered",
            text: "no transcript echo yet",
            attachments: [
              { filename: "reference.png", mimeType: "image/png", byteSize: 3 },
            ],
          },
        ]),
      );
      expect(window.localStorage.getItem(key)).not.toBeNull();
      // The projection brings the echo, stamped with the send's request id:
      // the transcript row replaces this page's row and its stored copy.
      reopened.rerenderSessionChat({
        timelineItems: [makeLonghouseUserItem({ clientRequestId, text: "no transcript echo yet" })],
      });
      await waitFor(() => {
        expect(lastOutbox(onOutboxChange)).toEqual([]);
        expect(window.localStorage.getItem(key)).toBeNull();
      });
      reopened.unmount();
    });

    it("keeps an active Console send owned by the turn and settles later by exact ID", async () => {
      const onOutboxChange = vi.fn();
      let exactState = "active";
      let clientRequestId = "";
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (String(path).includes("/inputs?client_request_id=")) {
          return Promise.resolve([
            {
              id: null,
              live_input_id: "turn-active",
              client_request_id: clientRequestId,
              text: "keep bytes",
              intent: "auto",
              status: "delivered",
              turn: {
                turn_id: "turn-active",
                run_id: "run-active",
                state: exactState,
                is_fresh: true,
              },
              created_at: null,
            },
          ]);
        }
        if (String(path).endsWith("/input") && init?.method === "POST") {
          const payload = JSON.parse(String(init.body ?? "{}"));
          clientRequestId = payload.client_request_id;
          return Promise.resolve({
            disposition: "accepted",
            outcome: "sent",
            input_id: null,
            intent: "auto",
            client_request_id: clientRequestId,
            turn: {
              turn_id: "turn-active",
              run_id: "run-active",
              state: "active",
              is_fresh: true,
            },
            queued: [],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const view = renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
      });
      fireEvent.change(screen.getByRole("textbox"), {
        target: { value: "keep bytes" },
      });
      fireEvent.click(screen.getByRole("button", { name: /send/i }));
      await waitFor(() => {
        expect(lastOutbox(onOutboxChange)).toMatchObject([
          { state: "delivered", text: "keep bytes" },
        ]);
      });
      expect(
        window.localStorage.getItem(
          `longhouse:session-input:sess-1:${clientRequestId}`,
        ),
      ).not.toBeNull();

      exactState = "failed";
      await act(async () => {
        await view.queryClient.invalidateQueries({
          queryKey: ["session-input", "sess-1", clientRequestId],
        });
      });
      await waitFor(() => {
        expect(lastOutbox(onOutboxChange)).toMatchObject([
          { state: "failed", text: "keep bytes" },
        ]);
      });
      // The receipt says delivered and only the turn failed: it may have
      // reached the agent, so no Retry.
      expect(lastOutbox(onOutboxChange)[0].actions?.map((a) => a.label)).toEqual([
        "Edit",
        "Discard",
      ]);
    });

    it("keeps a same-text identity-less transcript row from clearing another operation", async () => {
      const onOutboxChange = vi.fn();
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (String(path).endsWith("/input") && init?.method === "POST") {
          const payload = JSON.parse(String(init.body ?? "{}"));
          return Promise.resolve({
            disposition: "accepted",
            outcome: "sent",
            input_id: 91,
            intent: "auto",
            client_request_id: payload.client_request_id,
            queued: [],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const view = renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
      });
      fireEvent.change(screen.getByRole("textbox"), {
        target: { value: "same operation text" },
      });
      fireEvent.click(screen.getByRole("button", { name: /send/i }));
      await waitFor(() =>
        expect(lastOutbox(onOutboxChange)).toMatchObject([{ state: "delivered" }]),
      );
      view.rerenderSessionChat({
        chatMode: "managed_local",
        timelineItems: [
          makeLonghouseUserItem({
            text: "same operation text",
            authoredVia: null,
          }),
        ],
        onOutboxChange,
      });
      expect(lastOutbox(onOutboxChange)).toHaveLength(1);
    });

    it("settles a remotely cancelled queued Console turn by exact ID and keeps Edit bytes", async () => {
      const user = userEvent.setup();
      const onOutboxChange = vi.fn();
      let exactState = "queued";
      let clientRequestId = "";
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (String(path).includes("/inputs?client_request_id=")) {
          return Promise.resolve([
            {
              id: null,
              live_input_id: "queued-turn",
              client_request_id: clientRequestId,
              text: "cancel remotely",
              intent: "auto",
              status: exactState === "cancelled" ? "cancelled" : "queued",
              turn: {
                turn_id: "queued-turn",
                run_id: "queued-run",
                state: exactState,
                is_fresh: true,
              },
              created_at: null,
            },
          ]);
        }
        if (init?.method === "DELETE") {
          exactState = "cancelled";
          return Promise.resolve({ cancelled: true, live_input_id: "queued-turn" });
        }
        if (String(path).endsWith("/input") && init?.method === "POST") {
          const payload = JSON.parse(String(init.body ?? "{}"));
          clientRequestId = payload.client_request_id;
          return Promise.resolve({
            disposition: "accepted",
            outcome: "queued",
            input_id: null,
            intent: "auto",
            client_request_id: clientRequestId,
            turn: {
              turn_id: "queued-turn",
              run_id: "queued-run",
              state: "queued",
              is_fresh: true,
            },
            queued: [],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      const view = renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
      });
      await user.type(screen.getByRole("textbox"), "cancel remotely");
      await user.click(screen.getByRole("button", { name: /send/i }));
      await waitFor(() =>
        expect(lastOutbox(onOutboxChange)[0]?.actions?.[0]?.label).toBe("Cancel"),
      );
      await act(async () => {
        lastOutbox(onOutboxChange)[0].actions?.[0]?.onClick();
        await Promise.resolve();
      });
      await act(async () => {
        await view.queryClient.invalidateQueries({
          queryKey: ["session-input", "sess-1", clientRequestId],
        });
      });
      await waitFor(() =>
        expect(lastOutbox(onOutboxChange)[0]).toMatchObject({
          state: "failed",
          text: "cancel remotely",
        }),
      );
      expect(lastOutbox(onOutboxChange)[0].actions?.map((a) => a.label)).toEqual([
        "Edit",
        "Discard",
      ]);
      expect(
        window.localStorage.getItem(
          `longhouse:session-input:sess-1:${clientRequestId}`,
        ),
      ).not.toBeNull();
    });

    it("retries a legacy model-less record Longhouse has no record of without applying the current picker model", async () => {
      const onOutboxChange = vi.fn();
      const clientRequestId = "legacy-no-model";
      const requestBodies: Record<string, unknown>[] = [];
      window.localStorage.setItem(
        `longhouse:session-input:sess-1:${clientRequestId}`,
        JSON.stringify({
          sessionId: "sess-1",
          text: "legacy request",
          intent: "auto",
          clientRequestId,
          attachments: [],
          createdAt: 1,
        }),
      );
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (String(path).includes("/inputs?client_request_id=")) {
          return Promise.resolve([]);
        }
        if (String(path).endsWith("/input") && init?.method === "POST") {
          const payload = JSON.parse(String(init.body ?? "{}")) as Record<
            string,
            unknown
          >;
          requestBodies.push(payload);
          return Promise.resolve({
            disposition: "unknown",
            outcome: "unknown",
            intent: "auto",
            client_request_id: payload.client_request_id,
            queued: [],
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });
      renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
        session: makeSession({ selected_model: "current-picker-model" }),
      });
      await waitFor(
        () => {
          expect(lastOutbox(onOutboxChange)[0]).toMatchObject({
            text: "legacy request",
            state: "failed",
            detail: "couldn't reach Longhouse",
          });
          expect(lastOutbox(onOutboxChange)[0]?.actions?.map((a) => a.label)).toEqual([
            "Retry",
            "Edit",
            "Discard",
          ]);
        },
        { timeout: 4_000 },
      );
      lastOutbox(onOutboxChange)[0]
        .actions?.find((action) => action.label === "Retry")
        ?.onClick();
      await waitFor(() => expect(requestBodies).toHaveLength(1));
      expect(requestBodies[0]).toMatchObject({ client_request_id: clientRequestId });
      expect(requestBodies[0]).not.toHaveProperty("model");
    });

    it("does not inject the session picker model when auto-retrying a transient send failure", async () => {
      const user = userEvent.setup();
      const onOutboxChange = vi.fn();
      const requestBodies: Array<Record<string, unknown>> = [];
      let attempts = 0;
      requestMock.mockImplementation((path: string, init?: RequestInit) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        if (String(path).includes("/inputs?client_request_id=")) {
          return Promise.resolve([]);
        }
        if (String(path).endsWith("/input") && init?.method === "POST") {
          const payload = JSON.parse(String(init.body ?? "{}")) as Record<string, unknown>;
          requestBodies.push(payload);
          attempts += 1;
          if (attempts === 1) {
            return Promise.reject(Object.assign(new Error("503"), { status: 503 }));
          }
          return Promise.resolve({
            disposition: "accepted",
            outcome: "sent",
            live_input_id: "live-steer-retry",
            intent: "steer",
            client_request_id: payload.client_request_id,
            queued: [],
            receipt: {
              live_input_id: "live-steer-retry",
              client_request_id: payload.client_request_id,
              text: "hows it going",
              intent: "steer",
              status: "delivered",
              delivery: "delivered",
            },
          });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });

      renderSessionChat({
        chatMode: "managed_local",
        timelineItems: [],
        onOutboxChange,
        canFollowUp: true,
        canSteerActiveTurn: true,
        session: makeSession({
          selected_model: "gpt-6.3-astra",
          capabilities: {
            composer_enabled: true,
            input_mode: "live_send",
            target_machine_name: "laptop",
            target_machine_online: true,
            can_follow_up: true,
            can_steer_active_turn: true,
          },
          session_state: makeSessionStateFacts({
            access: "live_control",
            mode: "console",
            activity: "executing",
          }),
        }),
      });

      await user.type(screen.getByRole("textbox"), "hows it going");
      await user.click(screen.getByRole("button", { name: /send/i }));

      await waitFor(() => expect(requestBodies).toHaveLength(2), { timeout: 4_000 });
      expect(requestBodies[0]).not.toHaveProperty("model");
      expect(requestBodies[1]).not.toHaveProperty("model");
      expect(requestBodies[1]).not.toHaveProperty("effort");
    });
    it("stabilizes outbox notifications when the parent stores them", async () => {
      requestMock.mockImplementation((path: string) => {
        if (String(path).endsWith("/lock")) {
          return Promise.resolve({ locked: false, fork_available: false });
        }
        return Promise.reject(new Error(`Unexpected request: ${path}`));
      });

      const queryClient = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      });
      function OutboxParent() {
        const [entries, setEntries] = useState<OutboxEntry[]>([]);
        const onOutboxChange = useCallback(
          (next: OutboxEntry[]) => setEntries(next),
          [],
        );
        return (
          <QueryClientProvider client={queryClient}>
            <SessionChat
              session={makeSession()}
              chatMode="managed_local"
              onOutboxChange={onOutboxChange}
            />
            <output data-testid="session-outbox-count">{entries.length}</output>
          </QueryClientProvider>
        );
      }

      render(<OutboxParent />);
      await waitFor(() => expect(requestMock).toHaveBeenCalled());
      expect(screen.getByTestId("session-outbox-count")).toHaveTextContent("0");
    });
  });
});

describe("SessionChat composer status", () => {
  beforeEach(() => {
    window.sessionStorage.clear();
  });

  function composerHead() {
    return screen.getByTestId("session-chat-composer-head");
  }

  function lockedClient() {
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    queryClient.setQueryData<SessionLockInfo | null>(["session-lock", "sess-1"], {
      locked: true,
      holder: null,
      time_remaining_seconds: null,
      fork_available: true,
    });
    return queryClient;
  }

  it("leaves the step to the transcript's live line", () => {
    const now = Date.now();
    renderSessionChat(
      {
        session: makeSession({
          session_state: makeSessionStateFacts({
            access: "live_control",
            interruptAvailable: true,
            activity: "thinking",
            // A finished tool leaves its name behind; the served label wins.
            tool: "Bash",
            observedAt: new Date(now - 60_000).toISOString(),
            activityValidUntil: new Date(now + 60_000).toISOString(),
          }),
        }),
      },
      { queryClient: lockedClient() },
    );

    expect(screen.getByTestId("session-status-now")).toHaveTextContent(/^Turn/);
    expect(composerHead()).not.toHaveTextContent(/Bash|Thinking/);
  });

  it("shows a blocked loop without attributing the whole turn to its wait", () => {
    const now = Date.now();
    const observedAt = new Date(now - 5_000).toISOString();
    const validUntil = new Date(now + 60_000).toISOString();
    const facts = makeSessionStateFacts({
      access: "live_control",
      activity: "thinking",
      observedAt,
      activityValidUntil: validUntil,
    });
    facts.presentation.primary = {
      key: "delegated_work", tone: "active", label: "Waiting on 2 commands", observed_at: observedAt,
    };
    facts.delegation = {
      state: "pending", count: 2, kinds: { shell: 2 }, blocks_parent: true,
      observed_at: observedAt, valid_until: validUntil,
    };
    renderSessionChat({
      session: makeSession({
        session_state: { ...facts, turn: { started_at: new Date(now - 2_448_000).toISOString(), active_call_count: 0 } },
      }),
    }, { queryClient: lockedClient() });

    expect(composerHead()).toHaveTextContent("Waiting on 2 commands");
    expect(screen.queryByTestId("session-chat-composer-turn-clock")).toBeNull();
  });

  it("keeps the NOW line when the composer is unavailable, since the header no longer says what runs", () => {
    const now = Date.now();
    renderSessionChat({
      session: makeSession({
        session_state: makeSessionStateFacts({
          access: "live_control",
          activity: "executing",
          tool: "Bash",
          observedAt: new Date(now - 5_000).toISOString(),
          activityValidUntil: new Date(now + 60_000).toISOString(),
        }),
      }),
      composerDisabledReason: "This session is observed from its terminal.",
      composerDisabledTitle: "Observing",
    }, { queryClient: lockedClient() });

    expect(screen.getByTestId("session-status-now")).toBeInTheDocument();
  });

  it("says an offline host retracts a work claim on the NOW line", () => {
    const now = Date.now();
    const facts = makeSessionStateFacts({
      access: "live_control",
      activity: "thinking",
      observedAt: new Date(now - 5_000).toISOString(),
      activityValidUntil: new Date(now + 60_000).toISOString(),
    });
    facts.host.state = "offline";
    renderSessionChat({ session: makeSession({ session_state: facts }) }, { queryClient: lockedClient() });

    expect(screen.getByTestId("session-status-now")).toHaveTextContent("Activity uncertain");
  });

  it("says a wait on background work once: the headline counts it, the trigger adds Show", () => {
    const now = Date.now();
    const observedAt = new Date(now - 5_000).toISOString();
    const validUntil = new Date(now + 60_000).toISOString();
    const facts = makeSessionStateFacts({
      access: "live_control",
      activity: "thinking",
      observedAt,
      activityValidUntil: validUntil,
    });
    facts.presentation.primary = {
      key: "delegated_work", tone: "active", label: "Waiting on 2 commands · 1 task", observed_at: observedAt,
    };
    facts.delegation = {
      state: "pending", count: 3, kinds: { shell: 2, task: 1 }, blocks_parent: true,
      summary: "2 commands, 1 task running",
      observed_at: observedAt, valid_until: validUntil,
      items: [
        { id: "sh-1", kind: "shell", status: "running", description: "Fetch the bridge runs", started_at: new Date(now - 905_000).toISOString() },
        { id: "sh-2", kind: "shell", status: "running", description: "Replay the sweep", started_at: new Date(now - 300_000).toISOString() },
        { id: "task-1", kind: "task", status: "running", description: "Survey the papers", started_at: new Date(now - 200_000).toISOString() },
      ],
    };
    renderSessionChat({
      session: makeSession({ session_state: facts }),
    }, { queryClient: lockedClient() });

    const nowLine = screen.getByTestId("session-status-now");
    expect(composerHead()).toHaveTextContent("Waiting on 2 commands · 1 task");
    expect(screen.getByTestId("session-status-now-longest")).toHaveTextContent("longest 15m 5s");
    expect(nowLine).not.toHaveTextContent("2 commands, 1 task running");
    expect(within(nowLine).getByTestId("session-background-work-toggle")).toHaveTextContent(/^Show$/);
  });

  it("does not revive a failed run from a late stream frame", () => {
    const now = Date.now();
    const state = makeSessionStateFacts({ access: "live_control", mode: "console", observedAt: new Date(now - 5000).toISOString() });
    state.presentation = {
      ...state.presentation,
      primary: { key: "ended", label: "Run failed", tone: "blocked", observed_at: new Date(now).toISOString() },
    };
    renderSessionChat({
      session: makeSession({ session_state: state }),
      streamThinkingAt: new Date(now - 1000).toISOString(),
    }, { queryClient: lockedClient() });

    expect(composerHead()).toHaveTextContent("Run failed");
  });

  it("never names the running call, and counts the turn from the served start", async () => {
    const now = Date.now();
    const facts = makeSessionStateFacts({
      access: "live_control",
      interruptAvailable: true,
      activity: "executing",
      tool: "Bash",
      observedAt: new Date(now - 5_000).toISOString(),
      activityValidUntil: new Date(now + 60_000).toISOString(),
    });
    const lead = {
      tool_call_id: "call-1",
      tool: "Bash",
      status: "Running a command",
      headline: "Run the driving unit tests",
      started_at: new Date(now - 5_000).toISOString(),
    };
    const turnStartedAt = new Date(now - 125_000).toISOString();
    const primary = (label: string) => ({ key: "executing", label, main_label: "Working", tone: "running", observed_at: null });
    const { rerender, queryClient, onOutboxChange } = renderSessionChat(
      {
        session: makeSession({
          session_state: {
            ...facts,
            presentation: { ...facts.presentation, primary: primary("Running a command · 2 subagents") },
            turn: { started_at: turnStartedAt, active_call_count: 1, lead_call: lead },
          },
        }),
        // The loaded thread knows nothing about this turn; the server does.
        timelineItems: [],
      },
      { queryClient: lockedClient() },
    );

    expect(composerHead()).toHaveTextContent(/^2m [45]s$/);

    // A burst too: the live line counts the calls.
    rerender(
      <QueryClientProvider client={queryClient}>
        <SessionChat
          onOutboxChange={onOutboxChange}
          session={makeSession({
            session_state: {
              ...facts,
              presentation: {
                ...facts.presentation,
                primary: primary("3 calls running"),
              },
              turn: { started_at: turnStartedAt, active_call_count: 3, lead_call: lead },
            },
          })}
          timelineItems={[]}
        />
      </QueryClientProvider>,
    );
    expect(composerHead()).toHaveTextContent(/^2m [45]s$/);
  });

  it("names a working state the live line has no word for", () => {
    const now = Date.now();
    const facts = makeSessionStateFacts({
      access: "live_control", activity: "thinking", observedAt: new Date(now).toISOString(), activityValidUntil: new Date(now + 60_000).toISOString(),
    });
    const primary = { key: "retrying", label: "Retrying", main_label: "Retrying", tone: "thinking", observed_at: null };
    renderSessionChat({ session: makeSession({ session_state: { ...facts, presentation: { ...facts.presentation, primary } } }) }, { queryClient: lockedClient() });
    expect(composerHead()).toHaveTextContent("Retrying");
  });

  it("keeps the status line at rest, so nothing the agent does moves the dock", () => {
    const lastResultAt = "2026-10-06T02:21:00Z";
    renderSessionChat({
      session: makeSession({
        session_state: makeSessionStateFacts({
          access: "live_control",
          activity: "quiescent",
          lastResultAt,
          observedAt: lastResultAt,
        }),
      }),
      composerHeaderAccessory: <span data-testid="evidence-accessory" />,
    });

    expect(screen.getByTestId("session-chat-composer-head")).toHaveTextContent(/Idle since/);
    const input = screen.getByLabelText("Next instruction");
    expect(input).toHaveAttribute("placeholder", "Message to continue");
    expect(screen.getByTestId("session-status-strip")).toContainElement(screen.getByTestId("evidence-accessory"));
    expect(screen.queryByTestId("session-chat-composer-toolbar")).not.toBeInTheDocument();
  });

  function consoleAtRest() {
    const lastResultAt = "2026-10-06T02:21:00Z";
    return makeSession({
      session_state: makeSessionStateFacts({
        access: "live_control",
        mode: "console",
        activity: "quiescent",
        lastResultAt,
        observedAt: lastResultAt,
      }),
    });
  }

  it("keeps a console dock's status above the composer, and the evidence icon beside the model", () => {
    renderSessionChat({
      session: consoleAtRest(),
      composerHeaderAccessory: <span data-testid="evidence-accessory" />,
    });

    const toolbar = screen.getByTestId("session-chat-composer-toolbar");
    const head = screen.getByTestId("session-chat-composer-head");
    expect(head).toHaveTextContent(/Idle since/);
    // Status is not a control: it never sits in the composer's toolbar.
    expect(toolbar).not.toContainElement(head);
    expect(screen.getByTestId("session-status-strip")).toContainElement(head);
    expect(toolbar).toContainElement(screen.getByTestId("session-model-select"));
    // The evidence icon follows the model, not the status text.
    expect(head).not.toContainElement(screen.getByTestId("evidence-accessory"));
    expect(toolbar).toContainElement(screen.getByTestId("evidence-accessory"));
  });

  it("keeps a console dock's status above the composer at phone width, with the evidence icon in the toolbar", () => {
    const original = window.matchMedia;
    window.matchMedia = ((query: string) => ({
      matches: query.includes("max-width: 767px"),
      media: query,
      onchange: null,
      addEventListener: () => {},
      removeEventListener: () => {},
      addListener: () => {},
      removeListener: () => {},
      dispatchEvent: () => false,
    })) as typeof window.matchMedia;
    try {
      renderSessionChat({
        session: consoleAtRest(),
        composerHeaderAccessory: <span data-testid="evidence-accessory" />,
      });
      const head = screen.getByTestId("session-chat-composer-head");
      expect(screen.getByTestId("session-chat-composer-toolbar")).not.toContainElement(head);
      expect(screen.getByTestId("session-chat-composer-toolbar")).toContainElement(screen.getByTestId("evidence-accessory"));
    } finally {
      window.matchMedia = original;
    }
  });

  it("keeps the caller's placeholder on a closed session that still takes input", () => {
    renderSessionChat({
      session: makeSession({
        session_state: makeSessionStateFacts({
          access: "live_control",
          activity: "quiescent",
          closed: true,
          lastResultAt: "2026-10-06T02:21:00Z",
        }),
      }),
      composerPlaceholder: "Message the ended run",
    });

    const input = screen.getByLabelText("Next instruction");
    expect(input).toBeEnabled();
    expect(input).toHaveAttribute("placeholder", "Message the ended run");
  });

  it("demotes an expired work claim instead of repeating the cached label", () => {
    const now = Date.now();
    renderSessionChat(
      {
        session: makeSession({
          session_state: makeSessionStateFacts({
            access: "live_control",
            interruptAvailable: true,
            activity: "executing",
            observedAt: new Date(now - 600_000).toISOString(),
            activityValidUntil: new Date(now - 60_000).toISOString(),
          }),
        }),
      },
      { queryClient: lockedClient() },
    );

    expect(composerHead()).toHaveTextContent("Activity uncertain");
    expect(composerHead()).not.toHaveTextContent("Using Shell");
  });

  it("says a stale background report once, on the background line, with the report's own time", () => {
    const now = Date.now();
    const reportAt = new Date(now - 45 * 60_000).toISOString();
    const facts = makeSessionStateFacts({
      access: "live_control",
      activity: "unknown",
      observedAt: new Date(now - 2 * 60_000).toISOString(),
    });
    facts.presentation.primary = {
      key: "no_recent_activity",
      tone: "quiet",
      label: "Last observed: 2 commands running (1 left by a finished agent)",
      observed_at: reportAt,
    };
    facts.presentation.signal = { state: "unknown", valid_until: null };
    facts.delegation = {
      state: "unknown",
      count: 2,
      kinds: { shell: 2 },
      items: [
        { id: "bwhj8exnh", kind: "shell", status: "running", description: "Poll the deploy" },
        { id: "b2rtflt7z", kind: "shell", status: "running", description: "Wait", parent_agent_id: "af72" },
      ],
      recent_items: [],
      summary: "Last observed: 2 commands running (1 left by a finished agent)",
      observed_at: reportAt,
      valid_until: new Date(now - 15 * 60_000).toISOString(),
      source: "claude_hook",
    } as never;

    renderSessionChat({ session: makeSession({ session_state: facts }) }, { queryClient: lockedClient() });

    expect(screen.queryByTestId("session-status-now")).toBeNull();
    expect(screen.getByTestId("session-background-work-summary")).toHaveTextContent(
      /^Last observed: 2 commands running \(1 left by a finished agent\) · no update since/,
    );
  });

  it("omits the composer clock without a turn anchor and suppresses it during delegated work", async () => {
    const now = Date.now();
    const { rerender, onOutboxChange } = renderSessionChat(
      {
        session: makeSession({
          session_state: makeSessionStateFacts({
            access: "live_control",
            interruptAvailable: true,
            activity: "thinking",
            observedAt: new Date(now - 65_000).toISOString(),
            activityValidUntil: new Date(now + 60_000).toISOString(),
          }),
        }),
      },
      { queryClient: lockedClient() },
    );

    expect(composerHead()).toHaveTextContent("Working");
    expect(composerHead()).not.toHaveTextContent("1m 5s");

    const delegatedFacts = makeSessionStateFacts({
      access: "live_control",
      interruptAvailable: true,
      activity: "thinking",
      observedAt: new Date(now - 5_000).toISOString(),
      activityValidUntil: new Date(now + 60_000).toISOString(),
    });
    delegatedFacts.presentation.primary = {
      key: "delegated_work",
      tone: "live",
      label: "Background · 1 command",
      observed_at: new Date(now - 5_000).toISOString(),
      valid_until: new Date(now + 60_000).toISOString(),
    };
    delegatedFacts.delegation = {
      state: "active",
      count: 1,
      kinds: { bash: 1 },
      items: null,
      recent_items: [],
      observed_at: new Date(now - 5_000).toISOString(),
      valid_until: new Date(now + 60_000).toISOString(),
      source: "native",
    };

    rerender(
      <QueryClientProvider client={lockedClient()}>
        <SessionChat
          onOutboxChange={onOutboxChange}
          session={makeSession({ session_state: delegatedFacts })}
          chatMode="managed_local"
          timelineItems={[
            {
              kind: "user",
              id: 1,
              eventId: 1,
              timestamp: new Date(now - 30_000).toISOString(),
              content: "Run probe",
            } as never,
          ]}
        />
      </QueryClientProvider>,
    );

    await waitFor(() =>
      expect(screen.getByTestId("session-background-work-toggle")).toHaveTextContent("1 command running"),
    { timeout: 2_000 });
    expect(screen.queryByTestId("session-chat-composer-turn-clock")).toBeNull();
    expect(screen.queryByTestId("session-status-now")).toBeNull();
  });

  it("flashes the composer leaf on real activityFeed frames, quiets on aggregate delegation, and cancels on unmount", async () => {
    const { SessionActivityFeed } = await import("../../sessionActivityFeed");
    const now = Date.now();
    const feed = new SessionActivityFeed();

    const { container, rerender, unmount, onOutboxChange } = renderSessionChat(
      {
        session: makeSession({
          session_state: makeSessionStateFacts({
            access: "live_control",
            interruptAvailable: true,
            activity: "thinking",
            observedAt: new Date(now - 5_000).toISOString(),
            activityValidUntil: new Date(now + 60_000).toISOString(),
          }),
        }),
        activityFeed: feed,
      },
      { queryClient: lockedClient() },
    );

    const leaf = container.querySelector(
      ".session-chat-composer__leaf",
    ) as HTMLSpanElement;
    expect(leaf).not.toBeNull();
    expect(leaf.style.opacity).toBe("0.22");

    const cancelMock = vi.fn();
    const animateMock = vi.fn(() => ({ cancel: cancelMock }));
    leaf.animate = animateMock as unknown as typeof leaf.animate;

    feed.push("state");
    expect(animateMock).not.toHaveBeenCalled();

    feed.push("tool_start");
    expect(animateMock).toHaveBeenCalledTimes(1);

    // A stream of frames (OMP posts reply text every 50-200 ms) flashes once
    // per beat, not once per frame: a flash per frame strobed.
    const clock = vi.spyOn(performance, "now");
    const base = performance.now();
    for (let i = 1; i <= 10; i++) {
      clock.mockReturnValue(base + i * 100);
      feed.push("tool_start");
    }
    expect(animateMock).toHaveBeenCalledTimes(2);
    clock.mockRestore();

    const delegatedFacts = makeSessionStateFacts({
      access: "live_control",
      interruptAvailable: true,
      activity: "thinking",
      observedAt: new Date(now - 5_000).toISOString(),
      activityValidUntil: new Date(now + 60_000).toISOString(),
    });
    delegatedFacts.presentation.primary = {
      key: "delegated_work",
      tone: "live",
      label: "Background · 1 command",
      observed_at: new Date(now - 5_000).toISOString(),
      valid_until: new Date(now + 60_000).toISOString(),
    };
    delegatedFacts.delegation = {
      state: "active",
      count: 1,
      kinds: { bash: 1 },
      items: null,
      recent_items: [],
      observed_at: new Date(now - 5_000).toISOString(),
      valid_until: new Date(now + 60_000).toISOString(),
      source: "native",
    };

    rerender(
      <QueryClientProvider client={lockedClient()}>
        <SessionChat
          onOutboxChange={onOutboxChange}
          session={makeSession({ session_state: delegatedFacts })}
          chatMode="managed_local"
          activityFeed={feed}
        />
      </QueryClientProvider>,
    );

    expect(leaf.style.opacity).toBe("0");
    expect(cancelMock).toHaveBeenCalledTimes(1);

    unmount();
  });

  it("shows background work on its own line beside a running main loop, without repeating it in the main status", () => {
    const now = Date.now();
    const activeFacts = makeSessionStateFacts({
      access: "live_control",
      interruptAvailable: true,
      activity: "executing",
      tool: "Bash",
      observedAt: new Date(now - 5_000).toISOString(),
      activityValidUntil: new Date(now + 60_000).toISOString(),
    });
    activeFacts.delegation = {
      state: "pending",
      count: 2,
      kinds: { agent: 1, monitor: 1 },
      items: [
        {
          id: "agent-a1",
          kind: "agent",
          status: "waiting",
          agent_type: "general-purpose",
          description: "Waiting on terminal-truth",
          started_at: new Date(now - 60_000).toISOString(),
          session_id: "sess-sub-1",
          native_progress: { status: "waiting", tokens: 194_200, last_intent: "Polling bench", step_label: "Polling bench" },
        },
        {
          id: "mon-1",
          kind: "monitor",
          status: "running",
          description: "Watch canary ring",
        },
      ],
      recent_items: [],
      observed_at: new Date(now - 5_000).toISOString(),
      valid_until: new Date(now + 60_000).toISOString(),
      source: "native",
    };

    renderSessionChat(
      {
        session: makeSession({
          session_state: activeFacts,
          pending_background_agent_count: 1,
        }),
      },
      { queryClient: lockedClient() },
    );

    const toggle = screen.getByTestId("session-background-work-toggle");
    expect(toggle).toHaveTextContent("1 monitor running");
    // The transcript lists the agents under its last line.
    expect(toggle).not.toHaveTextContent("agent");
    expect(composerHead()).not.toHaveTextContent("monitor");

    fireEvent.click(toggle);
    const list = screen.getByTestId("session-background-work-list");
    expect(list).toHaveTextContent("Watch canary ring");
    expect(list).not.toHaveTextContent("terminal-truth");
  });

  it("lists background commands one line each and keeps the placeholder plain", () => {
    const now = Date.now();
    const delegatedFacts = makeSessionStateFacts({
      access: "live_control",
      activity: "quiescent",
      observedAt: new Date(now - 5_000).toISOString(),
      activityValidUntil: new Date(now + 60_000).toISOString(),
    });
    delegatedFacts.presentation.signal = { state: "quiet", valid_until: new Date(now + 60_000).toISOString() };
    delegatedFacts.presentation.primary = {
      key: "delegated_work",
      label: "Background · 2 commands",
      tone: "idle",
      observed_at: new Date(now - 5_000).toISOString(),
    };
    delegatedFacts.delegation = {
      state: "pending",
      valid_until: new Date(now + 60_000).toISOString(),
      count: 2,
      kinds: { shell: 2 },
      items: [
        {
          id: "sh-1",
          kind: "shell",
          status: "running",
          description: "Wait for the zero-gain control run to finish on the bench",
          started_at: new Date(now - 90_000).toISOString(),
        },
        {
          id: "sh-2",
          kind: "shell",
          status: "running",
          description: "Wait for the second teacher search to converge cleanly",
          started_at: new Date(now - 60_000).toISOString(),
        },
      ],
    };

    renderSessionChat(
      {
        session: makeSession({
          ended_at: null,
          session_state: delegatedFacts,
        }),
      },
      { queryClient: lockedClient() },
    );

    const textarea = screen.getByLabelText("Next instruction");
    expect(textarea).toHaveAttribute("placeholder", "Message to continue");

    fireEvent.click(screen.getByTestId("session-background-work-toggle"));
    const rows = screen.getAllByTestId("session-background-work-item");
    expect(rows).toHaveLength(2);
    expect(rows[0]).toHaveAttribute("data-task-kind", "command");
    expect(rows[0]).toHaveTextContent("Wait for the zero-gain control run to finish on the bench");
    expect(within(rows[0]).queryByRole("link")).toBeNull();
  });

  it("keeps unconfirmed and failed receipts mounted with Copy when live control disconnects", async () => {
    const onOutboxChange = vi.fn();
    writeTextMock.mockResolvedValue(undefined);
    requestMock.mockImplementation((path: string) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const disconnectedFacts = makeSessionStateFacts({
      access: "reattach",
      activity: "unknown",
    });
    disconnectedFacts.control.connection = "disconnected";
    disconnectedFacts.control.ownership = "owned";

    const listedReceipts = [
          {
      id: null,
      live_input_id: "swept-receipt-1",
      client_request_id: "web-swept-1",
      text: "sure lets do it. review the plan before running it",
      intent: "auto",
      status: "failed",
      disposition: "accepted",
      delivery_status: "failed",
      last_error:
        "delivery_unknown: Input dispatch did not complete before the server deadline; check the transcript before resending.",
      created_at: "2026-11-16T22:50:49Z",
      attachments: [],
          },
          {
      id: null,
      live_input_id: "failed-receipt-2",
      client_request_id: "web-failed-2",
      text: "follow-up after disconnect",
      intent: "auto",
      status: "failed",
      disposition: "accepted",
      delivery_status: "failed",
      last_error: "control channel disconnected",
      created_at: "2026-11-16T22:51:10Z",
      attachments: [],
          },
    ] as QueuedInputSummary[];
    const view = renderSessionChat({
      inputRows: inputRowsOf(listedReceipts),
      chatMode: "managed_local",
      timelineItems: [],
      onOutboxChange,
    });

    await waitFor(() => {
      const entries = (onOutboxChange.mock.calls.at(-1)?.[0] ?? []) as OutboxEntry[];
      expect(entries).toHaveLength(2);
    });

    // Drop chatMode when the session's live control path disconnects: owned
    // receipts must stay visible in the transcript outbox and offer Copy.
    view.rerenderSessionChat({
      chatMode: undefined,
      composerDisabledTitle: "Control unavailable",
      composerDisabledReason: "Longhouse's control path to this session is closed.",
      timelineItems: [],
      onOutboxChange,
      session: makeSession({
        provider: "antigravity",
        session_state: disconnectedFacts,
      }),
    });

    await waitFor(() => {
      const entries = (onOutboxChange.mock.calls.at(-1)?.[0] ?? []) as OutboxEntry[];
      expect(entries).toHaveLength(2);
      const unconfirmed = entries.find((entry) => entry.clientRequestId === "web-swept-1");
      const failed = entries.find((entry) => entry.clientRequestId === "web-failed-2");
      expect(unconfirmed).toMatchObject({
        state: "unconfirmed",
        text: "sure lets do it. review the plan before running it",
        detail: "it may still reach the agent",
      });
      // It may have reached the agent: no Retry, and Hide rather than Discard.
      expect(unconfirmed?.actions?.map((a) => a.label)).toEqual(["Copy", "Hide"]);
      expect(failed).toMatchObject({
        state: "failed",
        text: "follow-up after disconnect",
      });
      expect(failed?.actions?.map((a) => a.label)).toEqual([
        "Copy",
        "Discard",
      ]);
    });

    const latestEntries = (onOutboxChange.mock.calls.at(-1)?.[0] ?? []) as OutboxEntry[];
    const unconfirmed = latestEntries.find((entry) => entry.clientRequestId === "web-swept-1");
    await act(async () => {
      unconfirmed?.actions?.find((action) => action.label === "Copy")?.onClick();
    });
    expect(writeTextMock).toHaveBeenCalledWith(
      "sure lets do it. review the plan before running it",
    );

    // Hide is the same local dismissal as Discard.
    await act(async () => {
      unconfirmed?.actions?.find((action) => action.label === "Hide")?.onClick();
    });
    await waitFor(() => {
      const entries = (onOutboxChange.mock.calls.at(-1)?.[0] ?? []) as OutboxEntry[];
      expect(entries.map((entry) => entry.clientRequestId)).toEqual(["web-failed-2"]);
    });
    expect(
      JSON.parse(
        window.localStorage.getItem("longhouse:session-input-dismissals:sess-1") ?? "[]",
      ),
    ).toContain("web-swept-1");
  });

  it("shows a machine chip popover and confirms once before escalating an ended terminal run", async () => {
    window.localStorage.removeItem("longhouse.skipHeadlessApprovalConfirm");
    const user = userEvent.setup();
    const sentPayloads: string[] = [];
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) {
        return Promise.resolve({ locked: false, fork_available: false });
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        sentPayloads.push(String(init.body ?? ""));
        return Promise.resolve({
          outcome: "sent",
          input_id: 99,
          intent: "auto",
          client_request_id: "web-confirm-1",
          queued: [],
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const onOpenResume = vi.fn();
    const onOpenBranch = vi.fn();
    const endedHelm = makeSession({
      id: "sess-ended-helm",
      provider: "antigravity",
      device_id: "cinder",
      cwd: "/Users/davidrose/git/me",
      capabilities: {
        composer_enabled: true,
        input_mode: "console",
        can_start_turn: true,
        can_send_input: true,
        target_machine_name: "cinder",
        target_machine_online: true,
        continuation_escalates_approval: true,
      },
      session_state: {
        ...makeSession().session_state,
        mode: "helm",
        run: {
          id: "run-ended-1",
          lifecycle: "ended",
          started_at: "2026-12-05T10:00:00Z",
          ended_at: "2026-12-05T10:41:00Z",
          end_reason: "user_closed",
        },
        control: {
          ownership: "owned",
          connection: "disconnected",
          actions: {
            start_turn: { state: "available" },
            send_input: { state: "unavailable", reason: "run_ended" },
            interrupt: { state: "unavailable", reason: "run_ended" },
            terminate: { state: "unavailable", reason: "run_ended" },
            reattach: { state: "unavailable", reason: "run_ended" },
            resume: { state: "available" },
            branch: { state: "available" },
          },
        },
      },
    });

    renderSessionChat({
      chatMode: "managed_local",
      session: endedHelm,
      onOpenResume,
      onOpenBranch,
    });

    // No prose notice; structured static machine chip opens popover with Resume and Branch.
    expect(screen.queryByTestId("session-composer-notice")).toBeNull();
    const machineChip = screen.getByTestId("session-machine-chip");
    expect(machineChip).toHaveTextContent("cinder");
    await user.click(machineChip);
    const popover = screen.getByTestId("session-machine-popover");
    expect(popover).toHaveTextContent("/Users/davidrose/git/me");
    await user.click(screen.getByTestId("session-machine-popover-branch"));
    expect(onOpenBranch).toHaveBeenCalledTimes(1);

    // First send shows inline confirmation without sending yet.
    const textbox = screen.getByRole("textbox", { name: "Next instruction" });
    await user.type(textbox, "check Flying Blue dates");
    await user.click(screen.getByRole("button", { name: /send/i }));
    expect(sentPayloads).toHaveLength(0);
    const confirmCard = screen.getByTestId("session-approval-confirm");
    expect(confirmCard).toHaveTextContent("Run on cinder without approval prompts?");
    expect(confirmCard).toHaveTextContent("the agent can edit files and run commands without asking you");
    expect(textbox).toHaveValue("check Flying Blue dates");

    // Checking "Don't ask again" and confirming sends the drafted prompt and stores the preference.
    await user.click(screen.getByTestId("session-approval-confirm-remember"));
    await user.click(screen.getByTestId("session-approval-confirm-send"));
    await waitFor(() => expect(sentPayloads).toHaveLength(1));
    expect(window.localStorage.getItem("longhouse.skipHeadlessApprovalConfirm")).toBe("1");
    expect(screen.queryByTestId("session-approval-confirm")).toBeNull();
  });

  it("lets the user switch to another online machine from the chip or offline notice and creates a linked continuation", async () => {
    const user = userEvent.setup();
    const continuedPayloads: Array<{ path: string; body: Record<string, unknown> }> = [];
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (path === "/sessions/sess-offline-origin/continuations" && init?.method === "POST") {
        const body = JSON.parse(String(init.body ?? "{}")) as Record<string, unknown>;
        continuedPayloads.push({ path, body });
        return Promise.resolve({
          session_id: "sess-child-workstation",
          thread_id: "thread-child-1",
          turn_id: "turn-child-1",
          run_id: "run-child-1",
          state: "active",
          created: true,
          mechanism: "handoff_brief",
          target_device_id: "workstation",
          target_machine_name: "workstation",
          target_cwd: "/home/example/git/app",
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const onContinued = vi.fn();
    const offlineOriginSession = makeSession({
      id: "sess-offline-origin",
      provider: "antigravity",
      device_id: "laptop",
      cwd: "/Users/example/git/app",
      capabilities: {
        composer_enabled: false,
        input_mode: "offline",
        target_machine_name: "laptop",
        target_machine_online: false,
      },
    });

    const targets = [
      {
        device_id: "laptop",
        machine_name: "laptop",
        online: false,
        is_origin: true,
        mechanism: "in_place" as const,
        default_cwd: "/Users/example/git/app",
        workspaces: ["/Users/example/git/app"],
        provider_available: false,
        unavailable_reason: "Machine is offline",
      },
      {
        device_id: "workstation",
        machine_name: "workstation",
        online: true,
        is_origin: false,
        mechanism: "handoff_brief" as const,
        default_cwd: "/home/example/git/app",
        workspaces: ["/home/example/git/app", "/home/example/git/longhouse"],
        provider_available: true,
        unavailable_reason: null,
      },
    ];

    // A machine that dropped a moment ago may still be working: nothing to offer yet.
    const reconnecting = makeSessionStateFacts({ access: "live_control", mode: "console" });
    reconnecting.host.state = "reconnecting";
    const { unmount } = renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({ ...offlineOriginSession, session_state: reconnecting }),
      composerDisabledReason: "Longhouse just lost its connection to this machine.",
      continuationTargets: targets,
      onContinued,
    });
    expect(screen.getByTestId("session-chat-disabled-reason")).toBeInTheDocument();
    expect(screen.queryByTestId("session-continue-on-workstation")).toBeNull();
    unmount();

    renderSessionChat({
      chatMode: "managed_local",
      session: offlineOriginSession,
      composerDisabledReason: "laptop is offline",
      continuationTargets: targets,
      onContinued,
    });

    // Offline origin offers one-click "Continue on workstation".
    const continueBtn = screen.getByTestId("session-continue-on-workstation");
    await user.click(continueBtn);

    // Composer unlocks on workstation with honest relocation banner.
    const banner = screen.getByTestId("session-continuation-banner");
    expect(banner).toHaveTextContent("Continues on workstation");
    expect(banner).toHaveTextContent("/home/example/git/app");
    expect(banner).toHaveTextContent("new chat with summary");
    expect(screen.getByTestId("session-machine-chip")).toHaveTextContent("workstation");

    // User can change folder in the machine popover before sending.
    await user.click(screen.getByTestId("session-machine-chip"));
    const cwdInput = screen.getByTestId("session-continuation-cwd-input");
    await user.clear(cwdInput);
    await user.type(cwdInput, "/home/example/git/longhouse");
    await user.click(screen.getByTestId("session-machine-chip"));

    const textbox = screen.getByRole("textbox", { name: "Next instruction" });
    await user.type(textbox, "Pick up the refactor here");
    await user.click(screen.getByRole("button", { name: /continue/i }));

    await waitFor(() => expect(continuedPayloads).toHaveLength(1));
    expect(continuedPayloads[0].body).toMatchObject({
      allow_handoff_brief: true,
      target_device_id: "workstation",
      target_cwd: "/home/example/git/longhouse",
      message: "Pick up the refactor here",
      launch_surface: "web",
    });
    expect(typeof continuedPayloads[0].body.client_request_id).toBe("string");
    expect(onContinued).toHaveBeenCalledWith("sess-child-workstation");
  });

  it("blocks origin Tab/Follow-up, intercepts Enter in folder input, resets offline origin cleanly, and clears origin model on relocation", async () => {
    const user = userEvent.setup();
    const sentPaths: Array<{ path: string; body: Record<string, unknown> }> = [];
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (path.endsWith("/continuations") && init?.method === "POST") {
        const body = JSON.parse(String(init.body ?? "{}")) as Record<string, unknown>;
        sentPaths.push({ path, body });
        return Promise.resolve({
          session_id: "sess-child-2",
          thread_id: "thread-child-2",
          turn_id: "turn-child-2",
          run_id: "run-child-2",
          state: "active",
          created: true,
          mechanism: "native_fork",
          target_device_id: "workstation",
          target_machine_name: "workstation",
          target_cwd: "/home/example/git/app",
        });
      }
      if (path.endsWith("/input") && init?.method === "POST") {
        sentPaths.push({ path, body: JSON.parse(String(init.body ?? "{}")) as Record<string, unknown> });
        return Promise.resolve({ status: "queued" });
      }
      if (path.includes("/lock")) {
        return Promise.resolve({ locked: true });
      }
      return Promise.resolve([]);
    });

    const targets = [
      {
        device_id: "laptop",
        machine_name: "laptop",
        online: true,
        is_origin: true,
        mechanism: "in_place" as const,
        default_cwd: "/Users/example/git/app",
        workspaces: ["/Users/example/git/app"],
        provider_available: true,
        unavailable_reason: null,
      },
      {
        device_id: "workstation",
        machine_name: "workstation",
        online: true,
        is_origin: false,
        mechanism: "native_fork" as const,
        default_cwd: "/home/example/git/app",
        workspaces: ["/home/example/git/app"],
        provider_available: true,
        unavailable_reason: null,
      },
    ];

    const activeOriginSession = makeSession({
      id: "sess-running-origin",
      provider: "claude",
      device_id: "laptop",
      cwd: "/Users/example/git/app",
      selected_model: "claude-opus-origin-only",
      capabilities: {
        composer_enabled: true,
        input_mode: "live_send",
        target_machine_name: "laptop",
        target_machine_online: true,
        can_follow_up: true,
        can_steer_active_turn: true,
      },
      session_state: {
        ...makeSession().session_state,
        mode: "console",
        activity: {
          state: "executing",
          observed_at: new Date().toISOString(),
          valid_until: new Date(Date.now() + 60_000).toISOString(),
          raw_kind: "tool_call",
        },
      },
    });

    const firstRender = renderSessionChat({
      chatMode: "managed_local",
      session: activeOriginSession,
      canFollowUp: true,
      canSteerActiveTurn: true,
      continuationTargets: targets,
    });

    // While on origin during an executing turn, Follow up button is visible.
    expect(screen.getByRole("button", { name: "Follow up" })).toBeTruthy();

    // Relocate to workstation requires explicit confirmation first; Escape cancels confirmation without closing the popover.
    await user.click(screen.getByTestId("session-machine-chip"));
    await user.click(screen.getByTestId("session-machine-option-workstation"));
    expect(screen.getByTestId("session-machine-confirm")).toHaveTextContent("Continue on workstation?");
    expect(screen.getByTestId("session-machine-confirm-cancel")).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(screen.queryByTestId("session-machine-confirm")).toBeNull();
    expect(screen.getByTestId("session-machine-popover")).toBeVisible();
    await user.click(screen.getByTestId("session-machine-option-workstation"));
    await user.click(screen.getByTestId("session-machine-confirm-cancel"));
    expect(screen.queryByTestId("session-continuation-banner")).toBeNull();
    await user.click(screen.getByTestId("session-machine-option-workstation"));
    await user.click(screen.getByTestId("session-machine-confirm-submit"));

    // Follow up button must disappear and banner must note origin is running.
    expect(screen.queryByRole("button", { name: "Follow up" })).toBeNull();
    expect(screen.getByTestId("session-continuation-banner")).toHaveTextContent(
      "origin running (forks current state)",
    );

    // Pressing Enter inside the folder input must close popover WITHOUT submitting.
    await user.click(screen.getByTestId("session-machine-chip"));
    const cwdInput = screen.getByTestId("session-continuation-cwd-input");
    await user.type(cwdInput, "{Enter}");
    expect(screen.queryByTestId("session-machine-popover")).toBeNull();
    expect(sentPaths).toHaveLength(0);

    // Pressing Tab in textarea must NOT dispatch a follow-up to origin.
    const textbox = screen.getByRole("textbox", { name: "Next instruction" });
    await user.type(textbox, "Run tests on workstation");
    await user.keyboard("{Tab}");
    expect(sentPaths).toHaveLength(0);

    // Submitting sends to /continuations without carrying over origin's model.
    await user.click(screen.getByRole("button", { name: /continue/i }));
    await waitFor(() => expect(sentPaths).toHaveLength(1));
    expect(sentPaths[0].path).toBe("/sessions/sess-running-origin/continuations");
    expect(sentPaths[0].body.model).toBeUndefined();

    firstRender.unmount();

    // Offline origin: clicking Continue on workstation then Reset must restore
    // the offline unavailable card with Continue on workstation (not latch a broken dock).
    const offlineSession = makeSession({
      id: "sess-offline-reset",
      provider: "antigravity",
      device_id: "laptop",
      cwd: "/Users/example/git/app",
      capabilities: {
        composer_enabled: false,
        input_mode: "offline",
        target_machine_name: "laptop",
        target_machine_online: false,
      },
    });
    renderSessionChat({
      chatMode: "managed_local",
      session: offlineSession,
      composerDisabledReason: "laptop is offline",
      continuationTargets: [
        { ...targets[0], online: false, provider_available: false, unavailable_reason: "Machine is offline" },
        targets[1],
      ],
    });

    await user.click(screen.getByTestId("session-continue-on-workstation"));
    expect(screen.getByTestId("session-continuation-banner")).toBeTruthy();
    await user.click(screen.getByTestId("session-continuation-reset"));
    expect(screen.getByTestId("session-continue-on-workstation")).toBeTruthy();
  });

  it("stays locked relocated when target goes offline and prompts headless approval on ask-mode relocation", async () => {
    const user = userEvent.setup();
    const sentPaths: Array<{ path: string; body: Record<string, unknown> }> = [];
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (path.endsWith("/continuations") && init?.method === "POST") {
        sentPaths.push({ path, body: JSON.parse(String(init.body ?? "{}")) as Record<string, unknown> });
        return Promise.resolve({
          session_id: "sess-child-approved",
          thread_id: "thread-child-approved",
          turn_id: "turn-child-approved",
          run_id: "run-child-approved",
          state: "active",
          created: true,
          mechanism: "native_fork",
          target_device_id: "workstation",
          target_machine_name: "workstation",
          target_cwd: "/home/example/git/app",
        });
      }
      if (path.endsWith("/input") && init?.method === "POST") {
        sentPaths.push({ path, body: JSON.parse(String(init.body ?? "{}")) as Record<string, unknown> });
        return Promise.resolve({ status: "sent" });
      }
      return Promise.resolve([]);
    });

    const onlineTargets = [
      {
        device_id: "laptop",
        machine_name: "laptop",
        online: true,
        is_origin: true,
        mechanism: "in_place" as const,
        default_cwd: "/Users/example/git/app",
        workspaces: ["/Users/example/git/app"],
        provider_available: true,
        unavailable_reason: null,
      },
      {
        device_id: "workstation",
        machine_name: "workstation",
        online: true,
        is_origin: false,
        mechanism: "native_fork" as const,
        default_cwd: "/home/example/git/app",
        workspaces: ["/home/example/git/app"],
        provider_available: true,
        unavailable_reason: null,
      },
    ];
    const offlineWorkstationTargets = [
      onlineTargets[0],
      {
        ...onlineTargets[1],
        online: false,
        provider_available: false,
        unavailable_reason: "Machine is offline",
      },
    ];

    const askModeSession = makeSession({
      id: "sess-ask-mode-relocate",
      provider: "claude",
      device_id: "laptop",
      cwd: "/Users/example/git/app",
      capabilities: {
        composer_enabled: true,
        input_mode: "live_send",
        target_machine_name: "laptop",
        target_machine_online: true,
        continuation_escalates_approval: true,
      },
    });
    window.localStorage.removeItem("longhouse.skipHeadlessApprovalConfirm");

    const view = renderSessionChat({
      chatMode: "managed_local",
      session: askModeSession,
      continuationTargets: onlineTargets,
    });

    // Pick workstation (confirming the fork), then workstation drops offline on a target refresh.
    await user.click(screen.getByTestId("session-machine-chip"));
    await user.click(screen.getByTestId("session-machine-option-workstation"));
    await user.click(screen.getByTestId("session-machine-confirm-submit"));

    view.rerender(
      <QueryClientProvider client={view.queryClient}>
        <SessionChat
          chatMode="managed_local"
          session={askModeSession}
          continuationTargets={offlineWorkstationTargets}
          onOutboxChange={() => {}}
        />
      </QueryClientProvider>,
    );

    // Must stay relocated with Continue disabled (NEVER silently fall back to origin!).
    expect(screen.getByTestId("session-continuation-banner")).toHaveTextContent(
      "workstation unavailable (Machine is offline). Pick another machine or Reset.",
    );
    const textbox = screen.getByRole("textbox", { name: "Next instruction" });
    await user.type(textbox, "Run migration");
    const continueBtn = screen.getByRole("button", { name: /continue/i });
    expect(continueBtn).toBeDisabled();
    expect(sentPaths).toHaveLength(0);

    // Workstation comes back online: ask-mode session must prompt headless approval naming workstation.
    view.rerender(
      <QueryClientProvider client={view.queryClient}>
        <SessionChat
          chatMode="managed_local"
          session={askModeSession}
          continuationTargets={onlineTargets}
          onOutboxChange={() => {}}
        />
      </QueryClientProvider>,
    );
    await user.click(screen.getByRole("button", { name: /continue/i }));
    const confirmCard = screen.getByTestId("session-approval-confirm");
    expect(confirmCard).toHaveTextContent("Run on workstation without approval prompts?");
    expect(sentPaths).toHaveLength(0);

    await user.click(screen.getByTestId("session-approval-confirm-send"));
    await waitFor(() => expect(sentPaths).toHaveLength(1));
    expect(sentPaths[0].path).toBe("/sessions/sess-ask-mode-relocate/continuations");
  });

  it("defers model and effort changes locally until Send, sends explicit null on Default reset, and never snaps back to usage_latest", async () => {
    const configPatches: Array<{ path: string; body: Record<string, unknown> }> = [];
    const postedInputs: Array<{ path: string; body: Record<string, unknown> }> = [];
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) return Promise.resolve({ locked: false, fork_available: false });
      if (String(path).endsWith("/machines/workbench/models")) {
        return Promise.resolve({
          device_id: "workbench",
          providers: [
            {
              provider: "claude",
              multi_provider: false,
              default: null,
              default_efforts: ["low", "medium", "high", "xhigh", "max"],
              default_effort: null,
              models: [
                {
                  source: "machine",
                  device_id: "workbench",
                  last_used_at: null,
                  model: "opus",
                  label: "opus",
                  efforts: ["low", "medium", "high", "xhigh", "max"],
                  default_effort: null,
                },
                {
                  source: "machine",
                  device_id: "workbench",
                  last_used_at: null,
                  model: "sonnet",
                  label: "sonnet",
                  efforts: ["low", "medium", "high", "xhigh", "max"],
                  default_effort: null,
                },
              ],
            },
          ],
        });
      }
      if (String(path).endsWith("/config") && init?.method === "PATCH") {
        const parsed = JSON.parse(String(init.body ?? "{}")) as Record<string, unknown>;
        configPatches.push({ path: String(path), body: parsed });
        return Promise.resolve({
          session_id: "sess-config-sync",
          selected_model: "model" in parsed ? (parsed.model as string | null) : "opus",
          selected_effort: "effort" in parsed ? (parsed.effort as string | null) : null,
        });
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        const parsed = JSON.parse(String(init.body ?? "{}")) as Record<string, unknown>;
        postedInputs.push({ path: String(path), body: parsed });
        return Promise.resolve({
          outcome: "sent",
          client_request_id: parsed.client_request_id,
          intent: parsed.intent ?? "auto",
          queued: [],
        });
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const user = userEvent.setup();
    const baseSession = makeSession({
      id: "sess-config-sync",
      device_id: "workbench",
      provider: "claude",
      selected_model: "opus",
      selected_effort: "high",
      usage_latest: {
        model: "opus",
        effort: "high",
        context_tokens: 12000,
      },
      session_state: makeSessionStateFacts({ access: "live_control", mode: "console" }),
    });
    const view = renderSessionChat({
      chatMode: "managed_local",
      session: baseSession,
    });

    const picker = (await screen.findByTestId("session-model-select")) as HTMLDetailsElement;
    await user.click(picker.querySelector("summary")!);
    const reasoning = await screen.findByTestId("session-effort");
    await user.click(within(reasoning).getByRole("button", { name: "low" }));

    // Changing the dropdown must NOT fire PATCH /config before the user clicks Send.
    await new Promise((resolve) => setTimeout(resolve, 25));
    expect(configPatches).toHaveLength(0);
    expect(screen.getByTestId("session-model-select").querySelector("summary")).toHaveTextContent("low");

    // Unsent local selection must not be overwritten by server re-renders before Send.
    view.rerender(
      <QueryClientProvider client={view.queryClient}>
        <SessionChat
          chatMode="managed_local"
          session={{ ...baseSession, selected_model: "opus", selected_effort: "high" }}
          onOutboxChange={() => {}}
        />
      </QueryClientProvider>,
    );
    expect(screen.getByTestId("session-model-select").querySelector("summary")).toHaveTextContent("low");

    // Clicking Send carries the explicit effort on POST /input (and still zero PATCH /config).
    await user.type(screen.getByLabelText("Next instruction"), "switch effort now");
    await user.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() => expect(postedInputs).toHaveLength(1));
    expect(postedInputs[0].path).toBe("/sessions/sess-config-sync/input");
    expect(postedInputs[0].body.effort).toBe("low");
    expect(configPatches).toHaveLength(0);

    // After send is accepted, server-authoritative session props update this tab cleanly.
    view.rerender(
      <QueryClientProvider client={view.queryClient}>
        <SessionChat
          chatMode="managed_local"
          session={{ ...baseSession, selected_model: "sonnet", selected_effort: "xhigh" }}
          onOutboxChange={() => {}}
        />
      </QueryClientProvider>,
    );
    await waitFor(() => {
      expect(screen.getByTestId("session-model-select").querySelector("summary")).toHaveTextContent("sonnet");
      expect(screen.getByTestId("session-model-select").querySelector("summary")).toHaveTextContent("xhigh");
    });

    // Clearing effort back to Default stays local until Send, sends explicit `effort: null`,
    // and never snaps back to usage_latest.effort ("high").
    const refreshedPicker = screen.getByTestId("session-model-select") as HTMLDetailsElement;
    if (!refreshedPicker.open) await user.click(refreshedPicker.querySelector("summary")!);
    await user.click(within(screen.getByTestId("session-effort")).getByRole("button", { name: "Default" }));
    await new Promise((resolve) => setTimeout(resolve, 25));
    expect(configPatches).toHaveLength(0);

    await user.type(screen.getByLabelText("Next instruction"), "back to default effort");
    await user.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() => expect(postedInputs).toHaveLength(2));
    expect(postedInputs[1].body).toHaveProperty("effort", null);
    expect(configPatches).toHaveLength(0);

    view.rerender(
      <QueryClientProvider client={view.queryClient}>
        <SessionChat
          chatMode="managed_local"
          session={{ ...baseSession, selected_model: "sonnet", selected_effort: null }}
          onOutboxChange={() => {}}
        />
      </QueryClientProvider>,
    );
    await waitFor(() => {
      expect(screen.getByTestId("session-model-select").querySelector("summary")).toHaveTextContent("default");
    });
  });

  it("does not leak an unsent effort or model pick into an automatic same-ID resend", async () => {
    const postedInputs: Array<Record<string, unknown>> = [];
    let attempt = 0;
    requestMock.mockImplementation((path: string, init?: RequestInit) => {
      if (String(path).endsWith("/lock")) return Promise.resolve({ locked: false, fork_available: false });
      if (String(path).endsWith("/machines/workbench/models")) {
        return Promise.resolve({
          device_id: "workbench",
          providers: [
            {
              provider: "claude",
              multi_provider: false,
              default: null,
              default_efforts: ["low", "medium", "high"],
              default_effort: null,
              models: [
                {
                  source: "machine",
                  device_id: "workbench",
                  last_used_at: null,
                  model: "opus",
                  label: "opus",
                  efforts: ["low", "medium", "high"],
                  default_effort: null,
                },
              ],
            },
          ],
        });
      }
      if (String(path).endsWith("/input") && init?.method === "POST") {
        const parsed = JSON.parse(String(init.body ?? "{}")) as Record<string, unknown>;
        postedInputs.push(parsed);
        attempt += 1;
        if (attempt === 1) {
          return Promise.reject(Object.assign(new Error("Service Unavailable"), { status: 503 }));
        }
        return Promise.resolve({
          outcome: "sent",
          client_request_id: parsed.client_request_id,
          intent: parsed.intent ?? "auto",
          queued: [],
        });
      }
      if (String(path).includes("/inputs?")) {
        return Promise.resolve([]);
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    });

    const user = userEvent.setup();
    renderSessionChat({
      chatMode: "managed_local",
      session: makeSession({
        id: "sess-resend-no-leak",
        device_id: "workbench",
        provider: "claude",
        selected_model: "opus",
        selected_effort: "high",
        session_state: makeSessionStateFacts({ access: "live_control", mode: "console" }),
      }),
    });

    // Send "first" without touching the picker: first POST fails 503 and schedules a same-ID resend.
    await user.type(screen.getByLabelText("Next instruction"), "first");
    await user.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() => expect(postedInputs).toHaveLength(1));
    expect(postedInputs[0]).not.toHaveProperty("model");
    expect(postedInputs[0]).not.toHaveProperty("effort");

    // Pick effort "low" while the automatic resend is pending, without clicking Send.
    const picker = (await screen.findByTestId("session-model-select")) as HTMLDetailsElement;
    await user.click(picker.querySelector("summary")!);
    const reasoning = await screen.findByTestId("session-effort");
    await user.click(within(reasoning).getByRole("button", { name: "low" }));

    // Automatic resend fires with the SAME client_request_id and must NOT carry the unsent "low" pick.
    await waitFor(() => expect(postedInputs).toHaveLength(2), { timeout: 5000 });
    expect(postedInputs[1].client_request_id).toBe(postedInputs[0].client_request_id);
    expect(postedInputs[1]).not.toHaveProperty("model");
    expect(postedInputs[1]).not.toHaveProperty("effort");

    // A subsequent explicit Send DOES carry the chosen effort "low".
    await user.type(screen.getByLabelText("Next instruction"), "second");
    await user.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() => expect(postedInputs).toHaveLength(3));
    expect(postedInputs[2].effort).toBe("low");
  });
});
