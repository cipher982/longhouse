import { ConfirmProvider } from "@/shared/ui/confirm";
import { LaunchDraft } from "../LaunchDraft";
import NewSessionPage from "../NewSessionPage";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router";
import { describe, expect, it, beforeEach, vi } from "vitest";
import NewSessionComposer from "../NewSessionComposer";
import { workspaceGitLabel, workspaceRowTitle, workspaceTitle } from "../useLaunchForm";
import type { MachineDirectoryEntry } from "@/shared/api/index";
import { MACHINE_DIRECTORY_QUERY_KEY } from "@/features/machines/useMachines";

const apiMocks = vi.hoisted(() => ({
  createConsoleSession: vi.fn(),
  fetchSessionInput: vi.fn(async (_session: string, _id: string): Promise<unknown> => null),
  postSessionInput: vi.fn(),
  postSessionInputMultipart: vi.fn(),
  fetchWorkspaceSuggestions: vi.fn(),
  fetchMachineModels: vi.fn(),
  refreshMachineModels: vi.fn(),
  probeMachineModel: vi.fn(),
  listMachines: vi.fn(),
  startProviderSignIn: vi.fn(),
  submitProviderSignInCode: vi.fn(),
  cancelProviderSignIn: vi.fn(),
}));

vi.mock("@/shared/api/index", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/shared/api/index")>();
  return {
    ...actual,
    ...apiMocks,
  };

});

vi.mock("@/features/session/chat/imageCompression", () => ({
  ImageCompressionError: class ImageCompressionError extends Error {},
  compressImageForUpload: vi.fn(async (file: File) => ({ blob: file, byteSize: file.size, mimeType: file.type })),
}));

let lastQueryClient: QueryClient;

function renderModal(props: Partial<React.ComponentProps<typeof NewSessionComposer>> = {}) {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  lastQueryClient = queryClient;
  const defaultProps: React.ComponentProps<typeof NewSessionComposer> = {
    onLaunched: vi.fn(),
    ...props,
  };
  return render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter>
        <NewSessionComposer {...defaultProps} />
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

function machine(overrides: Partial<MachineDirectoryEntry> = {}): MachineDirectoryEntry {
  const online = overrides.online ?? true;
  const controlChannelStatus: MachineDirectoryEntry["control_channel_status"] = online ? "connected" : "disconnected";
  const operations = overrides.control_operations_by_provider ?? (online ? { codex: ["turn_start"] } : {});
  const providerOptions = Object.entries(operations)
    .filter(([, providerOperations]) => providerOperations.includes("turn_start"))
    .map(([provider]) => ({ provider }));
  const launchBlockedBy = providerOptions.length > 0 ? null : online ? "no_launch_support" : "control_down";
  const blockedBy = overrides.launch?.blocked_by ?? launchBlockedBy;
  // The directory-only status the server serves (machine_status.py).
  const status: MachineDirectoryEntry["status"] = !online
    ? { tone: "off", label: "Offline" }
    : blockedBy === "no_launch_support"
      ? { tone: "attention", label: "Can't start sessions" }
      : { tone: "live", label: "Ready" };
  return {
    status,
    device_id: "cinder",
    machine_name: "cinder",
    online,
    control_channel_status: controlChannelStatus,
    supports: online ? ["codex.turn_start"] : [],
    control_operations_by_provider: operations,
    last_seen_at: null,
    engine_build: null,
    launch: overrides.launch ?? {
      blocked_by: launchBlockedBy,
      providers: providerOptions,
      default_provider:
        providerOptions.find((option) => option.provider === "codex")?.provider ??
        providerOptions[0]?.provider ??
        null,
    },
    ...overrides,
  };
}

const MODEL_PROVIDERS = ["claude", "codex", "opencode", "cursor", "antigravity", "pi", "omp"];
type ModelsEntry = {
  device_id: string;
  provider?: string;
  default?: unknown;
  recommended_model?: string;
  recommended_effort?: string;
  models: unknown[];
};
function providerModels(provider: string, entry: ModelsEntry) {
  const { default: cliDefault = null, recommended_model = null, recommended_effort = null, models } = entry;
  return { provider, default: cliDefault, recommended_model, recommended_effort, models };
}
/** Every provider gets this entry, as the old per-provider mock answered any provider. */
function modelsResponse(entry: ModelsEntry) {
  return {
    device_id: entry.device_id,
    providers: MODEL_PROVIDERS.map((provider) => providerModels(provider, entry)),
  };
}
function modelsByProvider(deviceId: string, perProvider: (provider: string) => ModelsEntry) {
  return {
    device_id: deviceId,
    providers: MODEL_PROVIDERS.map((provider) => providerModels(provider, perProvider(provider))),
  };
}

describe("NewSessionComposer", () => {
  beforeEach(() => {
    window.localStorage.clear();
    window.sessionStorage.clear();
    URL.createObjectURL = vi.fn(() => "blob:test-preview");
    URL.revokeObjectURL = vi.fn();
    apiMocks.createConsoleSession.mockReset();
    apiMocks.postSessionInput.mockReset();
    apiMocks.postSessionInputMultipart.mockReset();
    apiMocks.fetchWorkspaceSuggestions.mockResolvedValue({
      device_id: "cinder",
      workspaces: [],
    });
    apiMocks.fetchMachineModels.mockResolvedValue(modelsResponse({
      device_id: "cinder",
      provider: "codex",
      models: [],
    }));
  });

  it("shows an empty state when no machines are enrolled", async () => {
    apiMocks.listMachines.mockResolvedValue({ machines: [] });

    renderModal();

    expect(await screen.findByTestId("launch-no-machines")).toBeInTheDocument();
    // The install command is the one the Devices page offers, never a retired verb.
    const command = screen.getByTestId("connect-machine-command").textContent ?? "";
    expect(command).toContain("curl -fsSL https://get.longhouse.ai/install.sh");
    expect(command).not.toContain("longhouse connect");
  });

  it("shows offline-only state when no launchable machines are available", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "cinder",
          machine_name: "cinder",
          online: false,
          control_channel_status: "disconnected",
        }),
        machine({
          device_id: "old-ci-1",
          machine_name: "old-ci-1",
          online: false,
          control_channel_status: "disconnected",
        }),
        machine({
          device_id: "old-ci-2",
          machine_name: "old-ci-2",
          online: false,
          control_channel_status: "disconnected",
        }),
        machine({
          device_id: "old-ci-3",
          machine_name: "old-ci-3",
          online: false,
          control_channel_status: "disconnected",
        }),
      ],
    });
    renderModal();
    expect(await screen.findByTestId("launch-no-launchable")).toBeInTheDocument();
    expect(screen.getByText("No machines ready to launch")).toBeInTheDocument();
    expect(screen.getByText("old-ci-3")).toBeInTheDocument();
    expect(screen.getAllByText("Offline")).toHaveLength(4);
    expect(screen.queryByText(/does not advertise codex\.launch/)).not.toBeInTheDocument();
  });

  it("shows connected machines blocked by missing Console turn support", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "old-engine",
          machine_name: "old-engine",
          online: true,
          supports: ["codex.send"],
          control_operations_by_provider: {},
          launch: { blocked_by: "no_launch_support", providers: [], default_provider: null },
        }),
      ],
    });
    renderModal();
    expect(await screen.findByTestId("launch-no-launchable")).toBeInTheDocument();
    expect(screen.getByText(/old-engine/)).toBeInTheDocument();
    expect(screen.getByText("Can't start sessions")).toBeInTheDocument();
  });

  it("shows connected machines with unproven provider operations as not launchable", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "antigravity-host",
          machine_name: "antigravity-host",
          online: true,
          supports: ["antigravity.send"],
          control_operations_by_provider: {},
          launch: { blocked_by: "no_launch_support", providers: [], default_provider: null },
        }),
      ],
    });
    renderModal();
    expect(await screen.findByTestId("launch-no-launchable")).toBeInTheDocument();
    expect(screen.getByText(/antigravity-host/)).toBeInTheDocument();
    expect(screen.getByText("Can't start sessions")).toBeInTheDocument();
  });

  it("supports keyboard navigation and closes the machine chooser on Escape", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({ device_id: "cinder", machine_name: "cinder" }),
        machine({ device_id: "cube", machine_name: "cube" }),
      ],
    });
    const user = userEvent.setup();
    renderModal();

    const picker = await screen.findByTestId("launch-machine-select");
    await user.click(picker.querySelector("summary")!);
    const cinder = screen.getByRole("option", { name: /cinder Ready/ });
    const cube = screen.getByRole("option", { name: /cube Ready/ });
    cinder.focus();
    await user.keyboard("{ArrowDown}");
    expect(cube).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(picker).not.toHaveAttribute("open");
    expect(picker.querySelector("summary")).toHaveFocus();
  });

  it("keeps offline machines visible below ready machines without build hashes", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({ device_id: "cinder", machine_name: "cinder", engine_build: "abc123" }),
        machine({
          device_id: "cube",
          machine_name: "cube",
          online: false,
          control_channel_status: "disconnected",
        }),
      ],
    });

    renderModal();

    const picker = await screen.findByTestId("launch-machine-select");
    expect(picker).toHaveTextContent("Available");
    expect(picker).toHaveTextContent("cinder");
    expect(picker).toHaveTextContent("Ready");
    expect(picker).toHaveTextContent("Unavailable");
    expect(picker).toHaveTextContent("cube");
    expect(picker).toHaveTextContent("Offline");
    expect(picker).not.toHaveTextContent("abc123");
  });

  it("does not expose task or process-lifetime controls", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({ device_id: "cinder", machine_name: "cinder" }),
        machine({ device_id: "cube", machine_name: "cube" }),
      ],
    });
    const user = userEvent.setup();
    renderModal();

    await screen.findByTestId("launch-machine-select");
    await user.click(screen.getByRole("option", { name: /cube Ready/ }));

    expect(screen.queryByText("Task")).not.toBeInTheDocument();
    expect(screen.queryByText("Keep session open")).not.toBeInTheDocument();
    expect(screen.getByRole("option", { name: /cube Ready/ })).toHaveAttribute("aria-selected", "true");
  });

  it("creates an empty Console session and invokes onLaunched with the session id", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "cinder",
          machine_name: "cinder",
          online: true,
          control_channel_status: "connected",
          supports: ["codex.turn_start"],
          control_operations_by_provider: { codex: ["turn_start"] },
          last_seen_at: "2026-05-12T13:00:00Z",
          engine_build: "abc",
        }),
      ],
    });
    apiMocks.createConsoleSession.mockResolvedValue({
      session_id: "new-session-id",
      thread_id: "new-thread-id",
      created: true,
    });

    const onLaunched = vi.fn();
    const user = userEvent.setup();
    renderModal({ onLaunched });

    const cwdInput = await screen.findByTestId("launch-cwd-input");
    await user.type(cwdInput, "/Users/me/repo");
    expect(screen.getByTestId("launch-advanced-runtime")).not.toHaveAttribute("open");
    expect(screen.getByTestId("launch-submit")).toBeEnabled();
    expect(screen.getByTestId("launch-submit")).toHaveAccessibleDescription(/run commands and change files.*without asking/);
    await user.click(screen.getByTestId("launch-submit"));

    await waitFor(() => expect(onLaunched).toHaveBeenCalledWith("new-session-id"));
    expect(apiMocks.createConsoleSession).toHaveBeenCalledWith(
      expect.objectContaining({
        device_id: "cinder",
        provider: "codex",
        cwd: "/Users/me/repo",
        launch_surface: "web",
      }),
    );
    expect(apiMocks.createConsoleSession.mock.calls[0][0]).not.toHaveProperty("model");
  });

  it("renders recent models and sends a selected model", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [machine({ device_id: "cinder", machine_name: "cinder" })],
    });
    apiMocks.fetchMachineModels.mockResolvedValue(modelsResponse({
      device_id: "cinder",
      provider: "codex",
      models: [
        { source: "history", model: "gpt-5.6-luna", last_used_at: "2026-09-25T12:00:00Z" },
        { source: "history", model: "gpt-5.5", last_used_at: "2026-09-24T12:00:00Z" },
      ],
    }));
    apiMocks.createConsoleSession.mockResolvedValue({
      session_id: "model-session-id",
      thread_id: "model-thread-id",
      created: true,
    });

    const user = userEvent.setup();
    renderModal();

    const modelPicker = await screen.findByTestId("launch-model-select");
    await user.click(modelPicker.querySelector("summary")!);
    expect(screen.getByRole("option", { name: /gpt-5\.6-luna/ })).toBeInTheDocument();
    expect(screen.getByText("Recent")).toBeInTheDocument();
    expect(screen.getByRole("option", { name: /gpt-5\.5/ })).toBeInTheDocument();
    await user.click(screen.getByRole("option", { name: /gpt-5\.6-luna/ }));

    await user.type(screen.getByTestId("launch-cwd-input"), "/Users/me/repo");
    await user.click(screen.getByTestId("launch-submit"));

    await waitFor(() =>
      expect(apiMocks.createConsoleSession).toHaveBeenCalledWith(
        expect.objectContaining({ model: "gpt-5.6-luna" }),
      ),
    );
  });

  it("launches OpenCode when the machine advertises turn-start parity", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          control_operations_by_provider: {
            codex: ["turn_start"],
            opencode: ["turn_start", "turn_interrupt"],
          },
          supports: ["codex.turn_start", "opencode.turn_start", "opencode.turn_interrupt"],
          launch: {
            blocked_by: null,
            providers: [{ provider: "codex" }, { provider: "opencode" }],
            default_provider: "codex",
          },
        }),
      ],
    });
    apiMocks.createConsoleSession.mockResolvedValue({
      session_id: "opencode-session-id",
      thread_id: "opencode-thread-id",
      created: true,
    });
    const user = userEvent.setup();
    renderModal();

    const picker = await screen.findByTestId("launch-provider-select");
    await user.click(picker.querySelector("summary")!);
    await user.click(screen.getByRole("button", { name: "OpenCode" }));
    await user.type(screen.getByTestId("launch-cwd-input"), "/Users/me/opencode-project");
    await user.click(screen.getByTestId("launch-submit"));

    await waitFor(() =>
      expect(apiMocks.createConsoleSession).toHaveBeenCalledWith(
        expect.objectContaining({
          provider: "opencode",
          cwd: "/Users/me/opencode-project",
        }),
      ),
    );
  });

  it("offers an agent it cannot sign in from here with what to do, and Start waits", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "workbench",
          machine_name: "workbench",
          control_operations_by_provider: { claude: ["turn_start"], omp: ["turn_start"] },
          supports: ["claude.turn_start", "omp.turn_start"],
          launch: {
            blocked_by: null,
            providers: [{ provider: "omp" }],
            default_provider: "omp",
            unavailable_providers: [
              { provider: "claude", reason: "not_authenticated", remediation: "Run `claude login` on this machine" },
            ],
          },
        }),
      ],
    });
    const user = userEvent.setup();
    renderModal();

    const row = await screen.findByTestId("launch-provider-claude");
    expect(row).toHaveTextContent("Run `claude login` on this machine");
    await user.click(row);
    expect(screen.getByTestId("launch-unavailable-provider-claude")).toHaveTextContent("Run `claude login`");
    expect(screen.queryByRole("button", { name: "Sign in" })).toBeNull();
    expect(screen.getByTestId("launch-submit")).toBeDisabled();
  });

  it("opens on a machine whose only agent is signed out, ready to sign in", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "workbench",
          machine_name: "workbench",
          supports: ["claude.turn_start", "claude.sign_in"],
          launch: {
            blocked_by: "providers_not_ready",
            providers: [],
            default_provider: null,
            unavailable_providers: [{ provider: "claude", reason: "not_authenticated", remediation: "Signed out on this machine" }],
          },
        }),
      ],
    });
    renderModal();
    expect(await screen.findByTestId("launch-signin-claude")).toBeEnabled();
    expect(screen.getByTestId("launch-submit")).toBeDisabled();
    expect(apiMocks.startProviderSignIn).not.toHaveBeenCalled();
  });

  it("offers a new sign-in for an agent refused last time, and still starts it", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "workbench",
          machine_name: "workbench",
          supports: ["claude.turn_start", "claude.sign_in"],
          launch: {
            blocked_by: null,
            providers: [{ provider: "claude" }],
            default_provider: "claude",
            unavailable_providers: [{ provider: "claude", reason: "auth_failed", remediation: "Login refused last time" }],
          },
        }),
      ],
    });
    renderModal();
    expect(await screen.findByTestId("launch-unavailable-provider-claude")).toHaveTextContent("Login refused last time");
    expect(screen.getByTestId("launch-signin-claude")).toBeEnabled();
    await waitFor(() => expect(screen.getByTestId("launch-submit")).toBeEnabled());
  });

  it("signs in an agent picked from the agent menu, then starts with it", async () => {
    const workbench = (launch: Partial<MachineDirectoryEntry["launch"]>) =>
      machine({
        device_id: "workbench",
        machine_name: "workbench",
        control_operations_by_provider: { claude: ["turn_start"], codex: ["turn_start"], omp: ["turn_start"] },
        supports: ["claude.turn_start", "codex.turn_start", "omp.turn_start", "claude.sign_in", "codex.sign_in"],
        launch,
      });
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        workbench({
          blocked_by: null,
          providers: [{ provider: "omp" }],
          default_provider: "omp",
          unavailable_providers: [
            { provider: "claude", reason: "not_authenticated", remediation: "Sign in to claude on this machine" },
            { provider: "codex", reason: "not_authenticated", remediation: "Sign in to codex on this machine" },
          ],
        }),
      ],
    });
    apiMocks.startProviderSignIn.mockImplementation(async (_device: string, provider: string) =>
      provider === "codex"
        ? {
            attempt_id: "a-codex",
            provider: "codex",
            flow: "device_code",
            verification_url: "https://auth.openai.com/codex/device",
            user_code: "VWSN-8F9KZ",
            prerequisite: "Enable device code authorization in ChatGPT > Settings > Security first.",
            expires_in_secs: 900,
          }
        : {
            attempt_id: "a-claude",
            provider: "claude",
            flow: "paste_code",
            verification_url: "https://claude.com/cai/oauth/authorize?x=1",
            user_code: null,
            prerequisite: null,
            expires_in_secs: 900,
          },
    );
    apiMocks.submitProviderSignInCode.mockResolvedValue(undefined);
    const user = userEvent.setup();
    renderModal();

    await user.click(await screen.findByTestId("launch-provider-codex"));
    const codexPanel = await screen.findByTestId("launch-signin-panel-codex");
    expect(codexPanel).toHaveTextContent("VWSN-8F9KZ");
    expect(codexPanel).toHaveTextContent("Enable device code authorization");
    expect(apiMocks.startProviderSignIn).toHaveBeenCalledWith("workbench", "codex");

    await user.click(screen.getByTestId("launch-provider-claude"));
    expect(screen.queryByTestId("launch-signin-panel-codex")).toBeNull();
    await user.type(await screen.findByLabelText("Claude sign-in code"), "abc#def");
    await user.click(screen.getByRole("button", { name: "Submit" }));
    await waitFor(() => expect(apiMocks.submitProviderSignInCode).toHaveBeenCalledWith("workbench", "a-claude", "abc#def"));

    // Longhouse restarting drops every machine for a moment. The sign-in stays.
    apiMocks.listMachines.mockResolvedValue({ machines: [workbench({ blocked_by: "control_down", providers: [], default_provider: null, unavailable_providers: [] })] });
    await act(() => lastQueryClient.invalidateQueries());
    await screen.findByTestId("launch-waiting");
    expect(screen.getByTestId("launch-signin-panel-claude")).toBeInTheDocument();

    // Signed in: the machine reports Claude, and the session starts on it.
    apiMocks.listMachines.mockResolvedValue({ machines: [workbench({ blocked_by: null, providers: [{ provider: "omp" }, { provider: "claude" }], default_provider: "omp", unavailable_providers: [] })] });
    await act(() => lastQueryClient.invalidateQueries());
    await waitFor(() => expect(screen.queryByTestId("launch-signin-panel-claude")).toBeNull());
    expect(screen.getByLabelText("Agent: Claude")).toBeInTheDocument();
  });

  it("waits for a sign-in that only needs approving, with no code to paste", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "workbench",
          machine_name: "workbench",
          control_operations_by_provider: { cursor: ["turn_start"], omp: ["turn_start"] },
          supports: ["cursor.turn_start", "omp.turn_start", "cursor.sign_in"],
          launch: {
            blocked_by: null,
            providers: [{ provider: "omp" }],
            default_provider: "omp",
            unavailable_providers: [
              { provider: "cursor", reason: "not_authenticated", remediation: "Sign in to Cursor on this machine" },
            ],
          },
        }),
      ],
    });
    apiMocks.startProviderSignIn.mockResolvedValue({
      attempt_id: "a-cursor", provider: "cursor", flow: "approve", verification_url: "https://cursor.com/login",
      user_code: null, prerequisite: null, expires_in_secs: 900,
    });
    const user = userEvent.setup();
    renderModal();
    await user.click(await screen.findByTestId("launch-provider-cursor"));
    const panel = await screen.findByTestId("launch-signin-panel-cursor");
    expect(panel).toHaveTextContent("Waiting for workbench to confirm the sign-in");
    expect(within(panel).queryByRole("textbox")).toBeNull();
  });

  it("prefills the top-ranked workspace and lets you pick another by label", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [machine({ device_id: "cinder", machine_name: "cinder", online: true })],
    });
    apiMocks.fetchWorkspaceSuggestions.mockResolvedValue({
      device_id: "cinder",
      workspaces: [
        {
          path: "/Users/example/git/zerg",
          label: "~/git/zerg",
          git_repo: "git@github.com:cipher982/zerg.git",
          git_branch: "main",
          score: 320,
          last_used_at: "2026-06-03T00:00:00Z",
          session_count: 33,
        },
        {
          path: "/Users/example",
          label: "~",
          git_repo: null,
          git_branch: null,
          score: 90,
          last_used_at: "2026-06-02T00:00:00Z",
          session_count: 4,
        },
      ],
    });

    const user = userEvent.setup();
    renderModal();

    const cwdInput = await screen.findByTestId("launch-cwd-input");
    await waitFor(() => expect(cwdInput).toHaveValue("/Users/example/git/zerg"));

    await user.click(screen.getByRole("button", { name: /^~$/ }));
    expect(cwdInput).toHaveValue("/Users/example");
  });

  it("keeps immediate launch failures in the pane instead of navigating", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "cinder",
          machine_name: "cinder",
          online: true,
        }),
      ],
    });
    apiMocks.createConsoleSession.mockRejectedValue(new Error("Check the workspace path: cwd must be absolute"));

    const onLaunched = vi.fn();
    const user = userEvent.setup();
    renderModal({ onLaunched });

    const cwdInput = await screen.findByTestId("launch-cwd-input");
    await user.type(cwdInput, "/Users/example/git/zerg");
    await user.click(screen.getByTestId("launch-submit"));

    expect(await screen.findByTestId("launch-error")).toHaveTextContent("Launch failed");
    expect(onLaunched).not.toHaveBeenCalled();
  });

  it("sends the prompt as the new session's first message, then opens it", async () => {
    apiMocks.listMachines.mockResolvedValue({ machines: [machine()] });
    apiMocks.createConsoleSession.mockResolvedValue({ session_id: "s-1", thread_id: "t-1", created: true });
    apiMocks.postSessionInput.mockResolvedValue({ disposition: "accepted", outcome: "sent", intent: "auto", queued: [] });
    const onLaunched = vi.fn();
    const user = userEvent.setup();
    renderModal({ onLaunched });

    await user.type(await screen.findByTestId("launch-cwd-input"), "/Users/me/repo");
    await user.type(screen.getByTestId("launch-prompt"), "Fix the flaky reconnect test");
    await user.click(screen.getByTestId("launch-submit"));

    await waitFor(() => expect(onLaunched).toHaveBeenCalledWith("s-1"));
    expect(apiMocks.postSessionInput).toHaveBeenCalledWith(
      "s-1",
      expect.objectContaining({ text: "Fix the flaky reconnect test", intent: "auto" }),
    );
    expect(apiMocks.createConsoleSession.mock.invocationCallOrder[0]).toBeLessThan(
      apiMocks.postSessionInput.mock.invocationCallOrder[0],
    );
  });

  it("treats Enter in the prompt as a newline; only Start starts the session", async () => {
    apiMocks.listMachines.mockResolvedValue({ machines: [machine()] });
    apiMocks.createConsoleSession.mockResolvedValue({ session_id: "s-4", thread_id: "t-4", created: true });
    const onLaunched = vi.fn();
    const user = userEvent.setup();
    renderModal({ onLaunched });

    await user.type(await screen.findByTestId("launch-cwd-input"), "/Users/me/repo");
    const prompt = screen.getByTestId("launch-prompt");
    await user.type(prompt, "First line{Enter}second line");
    await user.type(prompt, "{Meta>}{Enter}{/Meta}{Control>}{Enter}{/Control}{Shift>}{Enter}{/Shift}");

    expect((prompt as HTMLTextAreaElement).value).toMatch(/^First line\nsecond line\n/);
    expect(apiMocks.createConsoleSession).not.toHaveBeenCalled();

    await user.click(screen.getByTestId("launch-submit"));
    await waitFor(() => expect(onLaunched).toHaveBeenCalledWith("s-4"));
  });

  it("closes the chip on Enter in a chip field instead of starting the session", async () => {
    apiMocks.listMachines.mockResolvedValue({ machines: [machine()] });
    apiMocks.createConsoleSession.mockResolvedValue({ session_id: "s-3", thread_id: "t-3", created: true });
    const onLaunched = vi.fn();
    const user = userEvent.setup();
    renderModal({ onLaunched });

    const cwdInput = await screen.findByTestId("launch-cwd-input");
    await user.type(screen.getByTestId("launch-prompt"), "Half-written prompt");
    const workspaceChip = cwdInput.closest("details")!;
    workspaceChip.open = true;
    await user.type(cwdInput, "/Users/me/repo{Enter}");

    expect(cwdInput).toHaveValue("/Users/me/repo");
    expect(workspaceChip).not.toHaveAttribute("open");
    expect(screen.getByTestId("launch-prompt")).toHaveFocus();
    expect(apiMocks.createConsoleSession).not.toHaveBeenCalled();

    const nameChip = screen.getByTestId("launch-advanced-runtime") as HTMLDetailsElement;
    nameChip.open = true;
    await user.type(screen.getByTestId("launch-display-name"), "refactor{Enter}");
    expect(nameChip).not.toHaveAttribute("open");
    expect(apiMocks.createConsoleSession).not.toHaveBeenCalled();
    expect(onLaunched).not.toHaveBeenCalled();
  });

  it("shows Claude's reasoning effort before Start, sends the chosen level and starts there next time", async () => {
    const claudeMachine = machine({
      control_operations_by_provider: { claude: ["turn_start"] },
      supports: ["claude.turn_start"],
    });
    apiMocks.listMachines.mockResolvedValue({ machines: [claudeMachine] });
    apiMocks.createConsoleSession.mockResolvedValue({ session_id: "s-e", thread_id: "t-e", created: true });
    const onLaunched = vi.fn();
    const user = userEvent.setup();
    const first = renderModal({ onLaunched });

    await user.type(await screen.findByTestId("launch-cwd-input"), "/Users/me/repo");
    const picker = (await screen.findByTestId("launch-model-select")) as HTMLDetailsElement;
    await user.click(picker.querySelector("summary")!);
    expect(picker.querySelector("summary")).toHaveTextContent("default");
    const reasoning = await screen.findByTestId("launch-effort-select");
    await user.click(within(reasoning).getByRole("button", { name: "xhigh" }));
    expect(picker.querySelector("summary")).toHaveTextContent("xhigh");
    await user.click(within(reasoning).getByRole("button", { name: "Done" }));
    await user.click(screen.getByTestId("launch-submit"));

    await waitFor(() => expect(onLaunched).toHaveBeenCalledWith("s-e"));
    expect(apiMocks.createConsoleSession).toHaveBeenCalledWith(
      expect.objectContaining({ provider: "claude", effort: "xhigh" }),
    );

    // The browser remembers nothing: the server saw the launch and answers with it.
    first.unmount();
    expect(window.localStorage.getItem("longhouse:launch:effort")).toBeNull();
    window.localStorage.clear();
    apiMocks.fetchMachineModels.mockResolvedValue(modelsResponse({
      device_id: "cinder", recommended_model: "claude-opus-5-6", recommended_effort: "xhigh", models: [],
    }));
    renderModal();
    const reopened = (await screen.findByTestId("launch-model-select")) as HTMLDetailsElement;
    await waitFor(() => expect(reopened.querySelector("summary")).toHaveTextContent("xhigh"));
  });

  it("offers no effort for an agent Longhouse cannot set one on", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          launch: {
            blocked_by: null,
            providers: [{ provider: "cursor" }],
            default_provider: "cursor",
            unavailable_providers: [],
          },
        }),
      ],
    });
    apiMocks.createConsoleSession.mockResolvedValue({ session_id: "s-c", thread_id: "t-c", created: true });
    const onLaunched = vi.fn();
    const user = userEvent.setup();
    renderModal({ onLaunched });

    await user.type(await screen.findByTestId("launch-cwd-input"), "/Users/me/repo");
    expect(screen.queryByTestId("launch-effort-select")).toBeNull();
    await user.click(screen.getByTestId("launch-submit"));
    await waitFor(() => expect(onLaunched).toHaveBeenCalledWith("s-c"));
    expect(apiMocks.createConsoleSession.mock.calls[0][0]).not.toHaveProperty("effort");
  });

  it("starts an idle session without sending anything when the prompt is empty", async () => {
    apiMocks.listMachines.mockResolvedValue({ machines: [machine()] });
    apiMocks.createConsoleSession.mockResolvedValue({ session_id: "s-2", thread_id: "t-2", created: true });
    const onLaunched = vi.fn();
    const user = userEvent.setup();
    renderModal({ onLaunched });

    await user.type(await screen.findByTestId("launch-cwd-input"), "/Users/me/repo");
    await user.click(screen.getByTestId("launch-submit"));

    await waitFor(() => expect(onLaunched).toHaveBeenCalledWith("s-2"));
    expect(apiMocks.postSessionInput).not.toHaveBeenCalled();
  });

  it("reuses both create IDs and the original input on an uncertain retry", async () => {
    apiMocks.listMachines.mockResolvedValue({ machines: [machine()] });
    apiMocks.createConsoleSession.mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValue({ session_id: "s-retry", thread_id: "t-retry", created: false });
    apiMocks.postSessionInput.mockRejectedValueOnce(new Error("timeout")).mockResolvedValue({});
    const onLaunched = vi.fn();
    const user = userEvent.setup();
    const firstRender = renderModal({ onLaunched });
    await user.type(await screen.findByTestId("launch-cwd-input"), "/repo");
    await user.type(screen.getByTestId("launch-prompt"), "run");
    await user.click(screen.getByTestId("launch-submit"));
    await screen.findByTestId("launch-error");
    firstRender.unmount();
    renderModal({ onLaunched });
    await user.type(await screen.findByTestId("launch-cwd-input"), "/repo");
    await user.type(screen.getByTestId("launch-prompt"), "run");
    expect(apiMocks.createConsoleSession).toHaveBeenCalledTimes(1);
    await user.click(screen.getByTestId("launch-submit"));
    await user.click(await screen.findByRole("button", { name: "Retry" }));
    await waitFor(() => expect(onLaunched).toHaveBeenCalledWith("s-retry"));
    const [first, second] = apiMocks.createConsoleSession.mock.calls;
    expect(first[0].session_id).toMatch(/^[0-9a-f-]{36}$/);
    expect(first[0].thread_id).toMatch(/^[0-9a-f-]{36}$/);
    expect(first).toEqual(second);
    expect(apiMocks.createConsoleSession).toHaveBeenCalledTimes(2);
    expect(apiMocks.postSessionInput.mock.calls[0]).toEqual(apiMocks.postSessionInput.mock.calls[1]);
  });

  it("recovers an accepted first input when only the acknowledgement was lost", async () => {
    apiMocks.listMachines.mockResolvedValue({ machines: [machine()] });
    apiMocks.createConsoleSession.mockResolvedValue({ session_id: "s-ok" });
    apiMocks.postSessionInput.mockRejectedValueOnce(new Error("timeout"));
    apiMocks.fetchSessionInput.mockImplementationOnce(async (_, id) => ({ client_request_id: id, status: "queued" }));
    const onLaunched = vi.fn();
    const user = userEvent.setup();
    renderModal({ onLaunched });
    await user.type(await screen.findByTestId("launch-cwd-input"), "/repo");
    await user.type(screen.getByTestId("launch-prompt"), "run");
    await user.click(screen.getByTestId("launch-submit"));
    await waitFor(() => expect(onLaunched).toHaveBeenCalledWith("s-ok"));
    expect(apiMocks.postSessionInput).toHaveBeenCalledTimes(1);
  });

  it("keeps the prompt and links the session when only the first message fails", async () => {
    apiMocks.listMachines.mockResolvedValue({ machines: [machine()] });
    apiMocks.createConsoleSession.mockResolvedValue({ session_id: "s-3", thread_id: "t-3", created: true });
    apiMocks.postSessionInput.mockRejectedValue(new Error("network"));
    const onLaunched = vi.fn();
    const user = userEvent.setup();
    renderModal({ onLaunched });

    await user.type(await screen.findByTestId("launch-cwd-input"), "/Users/me/repo");
    await user.type(screen.getByTestId("launch-prompt"), "Run the suite");
    await user.click(screen.getByTestId("launch-submit"));

    const failure = await screen.findByTestId("launch-first-input-error");
    expect(failure).toHaveTextContent("The session started");
    expect(screen.getByRole("link", { name: "Open the session" })).toHaveAttribute("href", "/timeline/s-3");
    expect(screen.getByTestId("launch-prompt")).toHaveValue("Run the suite");
    expect(screen.getByTestId("launch-submit")).toBeDisabled();
    expect(onLaunched).not.toHaveBeenCalled();

    // Editing anything the launch sends means a new launch: usable again.
    await user.type(screen.getByTestId("launch-prompt"), " again");
    expect(screen.queryByTestId("launch-first-input-error")).toBeNull();
    expect(screen.getByTestId("launch-submit")).toBeEnabled();
  });

  it("clears a failed first message when the session name or manual path changes", async () => {
    apiMocks.listMachines.mockResolvedValue({ machines: [machine()] });
    apiMocks.createConsoleSession.mockResolvedValue({ session_id: "s-5", thread_id: "t-5", created: true });
    apiMocks.postSessionInput.mockRejectedValue(new Error("network"));
    const user = userEvent.setup();
    renderModal();

    await user.type(await screen.findByTestId("launch-cwd-input"), "/Users/me/repo");
    await user.type(screen.getByTestId("launch-prompt"), "Run the suite");
    await user.click(screen.getByTestId("launch-submit"));
    await screen.findByTestId("launch-first-input-error");

    await user.type(screen.getByTestId("launch-display-name"), "retry");
    expect(screen.queryByTestId("launch-first-input-error")).toBeNull();
    expect(screen.getByTestId("launch-submit")).toBeEnabled();

    await user.click(screen.getByTestId("launch-submit"));
    await screen.findByTestId("launch-first-input-error");
    await user.type(screen.getByTestId("launch-cwd-input"), "/sub");
    expect(screen.queryByTestId("launch-first-input-error")).toBeNull();
  });

  describe("starting choices", () => {
    const both = (defaultProvider: string, isDefault = false) => ({
      control_operations_by_provider: { codex: ["turn_start"], opencode: ["turn_start"] },
      launch: {
        blocked_by: null,
        providers: [{ provider: "codex" }, { provider: "opencode" }],
        default_provider: defaultProvider,
        is_default: isDefault,
      },
    });
    const fleet = (defaultId: string, defaultProvider = "opencode") => ({
      machines: ["laptop", "build-box", "workbench"].map((id) =>
        machine({ device_id: id, machine_name: id, ...both(defaultProvider, id === defaultId) }),
      ),
    });
    const chip = (name: string) => screen.getByTestId(`launch-${name}-select`).querySelector("summary");

    beforeEach(() => {
      apiMocks.listMachines.mockResolvedValue(fleet("workbench"));
      apiMocks.fetchWorkspaceSuggestions.mockImplementation(async (dev: string) => ({
        device_id: dev,
        workspaces: [{ path: `/Users/me/${dev}`, label: `~/${dev}`, git_repo: null, git_branch: null, score: 1, last_used_at: null, session_count: 1 }],
      }));
      apiMocks.fetchMachineModels.mockImplementation(async (dev: string) => modelsByProvider(dev, (prov) => ({
        device_id: dev,
        recommended_model: prov === "opencode" ? "glm-5.3" : "gpt-6.3-astra",
        recommended_effort: prov === "codex" ? "high" : undefined,
        models: [],
      })));
    });

    it("starts on the server's machine, agent, folder and model, whatever this browser did last", async () => {
      window.localStorage.setItem(
        "longhouse:launch:last",
        JSON.stringify({ deviceId: "build-box", cwd: "/old", selection: { provider: "codex", model: "gpt-5.5", effort: "low" } }),
      );
      apiMocks.createConsoleSession.mockResolvedValue({ session_id: "s-4", thread_id: "t-4", created: true });
      const user = userEvent.setup();
      renderModal();

      await waitFor(() => expect(screen.getByTestId("launch-cwd-input")).toHaveValue("/Users/me/workbench"));
      expect(screen.getByRole("option", { name: /workbench Ready/ })).toHaveAttribute("aria-selected", "true");
      await waitFor(() => expect(chip("model")).toHaveTextContent("glm-5.3"));
      await user.click(screen.getByTestId("launch-submit"));
      await waitFor(() =>
        expect(apiMocks.createConsoleSession).toHaveBeenCalledWith(
          expect.objectContaining({ device_id: "workbench", provider: "opencode", model: "glm-5.3", cwd: "/Users/me/workbench" }),
        ),
      );
    });

    it("replaces a stale cached model with the server's current one", async () => {
      window.localStorage.setItem("longhouse.machineModels.v3:workbench", JSON.stringify({
        savedAt: Date.now() - 86_400_000,
        data: modelsResponse({ device_id: "workbench", recommended_model: "old-model", models: [] }),
      }));
      renderModal();
      await waitFor(() => expect(chip("model")).toHaveTextContent("glm-5.3"));
    });

    it("lets the Machines page's choice win over the server's machine", async () => {
      renderModal({ initialDeviceId: "laptop" });
      await waitFor(() => expect(screen.getByTestId("launch-cwd-input")).toHaveValue("/Users/me/laptop"));
      expect(chip("machine")).toHaveTextContent("laptop");
    });

    it("follows the server while untouched, and holds still once there is a draft", async () => {
      const user = userEvent.setup();
      renderModal();
      await waitFor(() => expect(chip("machine")).toHaveTextContent("workbench"));

      const push = (directory: ReturnType<typeof fleet>) =>
        act(() => lastQueryClient.setQueryData(MACHINE_DIRECTORY_QUERY_KEY, directory));
      push(fleet("laptop", "codex"));
      await waitFor(() => expect(chip("machine")).toHaveTextContent("laptop"));
      expect(chip("provider")).toHaveTextContent("Codex");
      await waitFor(() => expect(screen.getByTestId("launch-cwd-input")).toHaveValue("/Users/me/laptop"));

      await user.type(screen.getByTestId("launch-prompt"), "Fix it");
      push(fleet("build-box", "opencode"));
      expect(chip("machine")).toHaveTextContent("laptop");
      expect(chip("provider")).toHaveTextContent("Codex");
      expect(screen.getByTestId("launch-cwd-input")).toHaveValue("/Users/me/laptop");
    });

    it("keeps the model a draft started on when the server's answer changes", async () => {
      const user = userEvent.setup();
      renderModal();
      await waitFor(() => expect(chip("model")).toHaveTextContent("glm-5.3"));
      const push = (model: string) =>
        act(() => lastQueryClient.setQueryData(["machine-models", "workbench"], modelsResponse({
          device_id: "workbench", recommended_model: model, models: [],
        })));
      push("glm-6");
      await waitFor(() => expect(chip("model")).toHaveTextContent("glm-6"));
      await user.type(screen.getByTestId("launch-prompt"), "Fix it");
      push("glm-7");
      expect(chip("model")).toHaveTextContent("glm-6");
    });

    it("waits for the server's model before Start, even with a cached one on screen", async () => {
      window.localStorage.setItem("longhouse.machineModels.v3:workbench", JSON.stringify({
        savedAt: Date.now() - 86_400_000,
        data: modelsResponse({ device_id: "workbench", recommended_model: "old-model", models: [] }),
      }));
      let answer: (value: unknown) => void = () => {};
      apiMocks.fetchMachineModels.mockReturnValue(new Promise((resolve) => { answer = resolve; }));
      const user = userEvent.setup();
      renderModal();
      await waitFor(() => expect(screen.getByTestId("launch-cwd-input")).toHaveValue("/Users/me/workbench"));
      await user.type(screen.getByTestId("launch-prompt"), "Fix it");
      expect(chip("model")).toHaveTextContent("old-model");
      expect(screen.getByTestId("launch-submit")).toBeDisabled();

      await act(async () => answer(modelsResponse({ device_id: "workbench", recommended_model: "new-model", models: [] })));
      await waitFor(() => expect(chip("model")).toHaveTextContent("new-model"));
      expect(screen.getByTestId("launch-submit")).toBeEnabled();
    });

    it("still starts when the model list cannot be read", async () => {
      apiMocks.fetchMachineModels.mockRejectedValue(new Error("down"));
      renderModal();
      await waitFor(() => expect(screen.getByTestId("launch-submit")).toBeEnabled());
    });

    it.each([
      ["a machine that does not list it", false, ["workbench"], "glm-5.3"],
      ["a machine that lists it", false, ["workbench", "laptop"], "Hand pick"],
      ["any machine when its id names the account that pays", true, ["workbench", "laptop"], "glm-5.3"],
    ])("moves a model picked by hand to %s only if it can run there", async (_name, multi, listedOn, expected) => {
      apiMocks.fetchMachineModels.mockImplementation(async (dev: string) => {
        const body = modelsResponse({
          device_id: dev,
          recommended_model: "glm-5.3",
          models: [
            { source: "machine", model: "glm-5.3", label: "glm-5.3", device_id: dev, last_used_at: null },
            ...(listedOn.includes(dev)
              ? [{ source: "machine", model: "hand-pick", label: "Hand pick", device_id: dev, last_used_at: null }]
              : []),
          ],
        });
        return { ...body, providers: body.providers.map((entry) => ({ ...entry, multi_provider: multi })) };
      });
      const user = userEvent.setup();
      renderModal();
      await waitFor(() => expect(chip("model")).toHaveTextContent("glm-5.3"));
      await user.click(chip("model")!);
      await user.click(await screen.findByRole("option", { name: /Hand pick/ }));
      expect(chip("model")).toHaveTextContent("Hand pick");

      await user.click(screen.getByRole("option", { name: /laptop/ }));
      await waitFor(() => expect(chip("model")).toHaveTextContent(expected));
      // Going back finds the pick where it was made.
      await user.click(screen.getByRole("option", { name: /workbench/ }));
      await waitFor(() => expect(chip("model")).toHaveTextContent("Hand pick"));
    });

    it("says when it starts somewhere else because the usual machine is offline", async () => {
      const directory = fleet("build-box");
      const standIn = directory.machines[1];
      standIn.launch = { ...standIn.launch, instead_of: "sleeper" };
      apiMocks.listMachines.mockResolvedValue({
        machines: [...directory.machines, machine({ device_id: "sleeper", machine_name: "sleeper", online: false })],
      });
      const user = userEvent.setup();
      renderModal();
      expect(await screen.findByTestId("launch-stand-in")).toHaveTextContent("sleeper is offline, using build-box.");
      await user.click(screen.getByRole("option", { name: /laptop/ }));
      expect(screen.queryByTestId("launch-stand-in")).toBeNull();
    });

    it("says a machine has listed no models instead of naming one", async () => {
      apiMocks.fetchMachineModels.mockResolvedValue(modelsResponse({
        device_id: "workbench",
        models: [{ source: "history", model: "glm-5.3", label: "glm-5.3", device_id: "laptop", last_used_at: "2026-12-02T12:00:00Z" }],
      }));
      const user = userEvent.setup();
      renderModal();
      await waitFor(() => expect(chip("model")).toHaveTextContent("Default model"));
      await user.click(chip("model")!);
      expect(await screen.findByText(/workbench hasn't listed OpenCode models yet/)).toBeInTheDocument();
      expect(screen.getByRole("option", { name: /^Default/ })).toBeInTheDocument();
    });
  });

  it("prices the bet by saying how long a machine has actually been up", async () => {
    // Handing work to a machine is a bet it will still be there when the turn
    // finishes. A box up for days and one that connected forty seconds ago are
    // different bets, and "Ready" alone hid that.
    const threeHoursAgo = new Date(Date.now() - 3 * 60 * 60 * 1000).toISOString();
    apiMocks.listMachines.mockResolvedValue({
      machines: [machine({ device_id: "cube", machine_name: "cube", connected_since: threeHoursAgo })],
    });
    renderModal();
    expect(await screen.findByText("Ready · online 3h")).toBeInTheDocument();
  });

  it("flags a machine that only just connected instead of calling it settled", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "flaky",
          machine_name: "flaky",
          connected_since: new Date(Date.now() - 5_000).toISOString(),
        }),
      ],
    });
    renderModal();
    expect(await screen.findByText("Ready · just connected")).toBeInTheDocument();
  });

  it("says only Ready when the engine reports no connection time", async () => {
    // An older engine serves no connected_since. Inventing an uptime from
    // absence would be worse than staying quiet.
    apiMocks.listMachines.mockResolvedValue({
      machines: [machine({ device_id: "cube", machine_name: "cube" })],
    });
    renderModal();
    expect(await screen.findAllByText("Ready")).not.toHaveLength(0);
  });

  it("shows the server's status and hint for a machine that cannot launch, as iOS and the Machines page do", async () => {
    // The words are decided once on the server (machine_status.py). The picker
    // used to derive its own ("Console launch unavailable", a remediation
    // sentence) and disagreed with the phone about the same machine.
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "cube",
          machine_name: "cube",
          online: true,
          control_operations_by_provider: {},
          launch: { blocked_by: "no_launch_support", providers: [], default_provider: null },
          provider_readiness: {
            claude: { state: "not_authenticated", remediation: "Sign in to claude on this machine" },
          },
          status: { tone: "attention", label: "Claude signed out", hint: "Sign in to claude on this machine" },
        }),
      ],
    });
    renderModal();
    expect(await screen.findByText("Claude signed out · Sign in to claude on this machine")).toBeInTheDocument();
    expect(screen.queryByText("Console launch unavailable")).not.toBeInTheDocument();
  });

  it("does not surface a provider probe detail the server left out", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "cube",
          machine_name: "cube",
          online: true,
          control_operations_by_provider: {},
          launch: { blocked_by: "no_launch_support", providers: [], default_provider: null },
          provider_readiness: {
            antigravity: { state: "unknown", detail: "the agy CLI has no auth/login/status subcommand" },
          },
        }),
      ],
    });
    renderModal();
    expect(await screen.findByText("Can't start sessions")).toBeInTheDocument();
    expect(screen.queryByText(/agy CLI/)).not.toBeInTheDocument();
  });

  it("tells an offline machine's last contact apart within the same day", async () => {
    // "Last seen today" covered one minute ago through twenty-three hours ago
    // identically, which is exactly the range that decides whether waiting is
    // worth it. A laptop closed over lunch is not a laptop shut since
    // yesterday.
    const minutesAgo = (count: number) => new Date(Date.now() - count * 60_000).toISOString();
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "recent",
          machine_name: "recent",
          online: false,
          control_channel_status: "disconnected",
          supports: [],
          control_operations_by_provider: {},
          last_seen_at: minutesAgo(30),
          launch: { blocked_by: "control_down", providers: [], default_provider: null },
        }),
        machine({
          device_id: "stale",
          machine_name: "stale",
          online: false,
          control_channel_status: "disconnected",
          supports: [],
          control_operations_by_provider: {},
          last_seen_at: minutesAgo(11 * 60),
          launch: { blocked_by: "control_down", providers: [], default_provider: null },
        }),
      ],
    });

    renderModal({});

    expect(await screen.findByText("Offline · Last seen 30 minutes ago")).toBeInTheDocument();
    expect(screen.getByText("Offline · Last seen 11 hours ago")).toBeInTheDocument();
    expect(screen.queryByText("Offline · Last seen today")).not.toBeInTheDocument();
  });

  it("starts on the machine's named default, lists the machine's models, then history", async () => {
    const user = userEvent.setup();
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "cube-ws",
          machine_name: "cube-ws",
          online: true,
          supports: ["claude.turn_start"],
          control_operations_by_provider: { claude: ["turn_start"] },
        }),
        machine({
          device_id: "cinder",
          machine_name: "cinder",
          online: true,
          supports: ["claude.turn_start"],
          control_operations_by_provider: { claude: ["turn_start"] },
        }),
      ],
    });
    apiMocks.fetchWorkspaceSuggestions.mockResolvedValue({
      device_id: "cube-ws",
      workspaces: [
        {
          path: "/home/david/git/me",
          label: "~/git/me",
          git_repo: "https://github.com/cipher982/me.git",
          git_branch: "main",
          score: 100,
          last_used_at: new Date().toISOString(),
          session_count: 1,
          device_id: "cube-ws",
        },
        {
          path: "/home/david/git/zerg/longhouse",
          label: "~/git/zerg/longhouse",
          git_repo: "https://github.com/cipher982/longhouse.git",
          git_branch: "main",
          score: 90,
          last_used_at: new Date().toISOString(),
          session_count: 5,
          device_id: "cube-ws",
        },
      ],
    });
    apiMocks.fetchMachineModels.mockResolvedValue(modelsResponse({
      device_id: "cube-ws",
      provider: "claude",
      default: { model: "claude-opus-5-5", label: "opus 5.5" },
      models: [
        { source: "machine", model: "opus", label: "opus", device_id: "cube-ws", last_used_at: null },
        { source: "machine", model: "sonnet", label: "sonnet", device_id: "cube-ws", last_used_at: null },
        {
          source: "history",
          model: "claude-fable-5-2",
          label: "fable 5.2",
          device_id: "cinder",
          last_used_at: new Date().toISOString(),
        },
      ],
    }));
    apiMocks.createConsoleSession.mockResolvedValue({
      session_id: "default-session-id",
      thread_id: "default-thread-id",
      created: true,
    });

    renderModal({ initialDeviceId: "cube-ws" });

    // The directory is the row title; git context goes on the second line.
    expect(await screen.findByText("~/git/zerg/longhouse")).toBeInTheDocument();
    expect(screen.getByText("me · main")).toBeInTheDocument();
    expect(screen.getByText("longhouse · main")).toBeInTheDocument();

    // The chip names the CLI's own default instead of asking for a choice.
    const modelChip = screen.getByTestId("launch-model-select");
    await waitFor(() => expect(modelChip.querySelector("summary")).toHaveTextContent("opus 5.5"));
    await user.click(modelChip.querySelector("summary")!);
    expect(screen.getByRole("option", { name: /^Default opus 5\.5/ })).toHaveAttribute("aria-selected", "true");
    expect(screen.getByText("Claude on cube-ws")).toBeInTheDocument();
    expect(screen.getByRole("option", { name: /^sonnet/ })).toBeInTheDocument();
    expect(screen.getByText("Recent")).toBeInTheDocument();
    expect(screen.getByText("More models")).toBeInTheDocument();
    expect(screen.getByRole("option", { name: /fable 5\.2/ })).toHaveTextContent("on cinder");
    expect(screen.getByTestId("launch-model-select-input")).toHaveAttribute("placeholder", "Search or enter a model id");

    // Default sends no model: the CLI's config decides, as the row says.
    await user.click(screen.getByRole("option", { name: /^Default opus 5\.5/ }));
    await user.click(screen.getByTestId("launch-submit"));
    await waitFor(() => expect(apiMocks.createConsoleSession).toHaveBeenCalled());
    expect(apiMocks.createConsoleSession.mock.calls[0][0]).not.toHaveProperty("model");
  });

  it("names the machine a model ran on when it was another one", async () => {
    const user = userEvent.setup();
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "cube-ws",
          machine_name: "cube-ws",
          online: true,
          supports: ["claude.turn_start"],
          control_operations_by_provider: { claude: ["turn_start"] },
        }),
        machine({
          device_id: "cinder",
          machine_name: "cinder",
          online: true,
          supports: ["claude.turn_start"],
          control_operations_by_provider: { claude: ["turn_start"] },
        }),
      ],
    });
    apiMocks.fetchMachineModels.mockResolvedValue(modelsResponse({
      device_id: "cube-ws",
      provider: "claude",
      models: [
        {
          source: "history",
          model: "claude-opus-5-5",
          label: "opus 5.5",
          last_used_at: new Date().toISOString(),
          device_id: "cinder",
        },
      ],
    }));

    renderModal({ initialDeviceId: "cube-ws" });

    const modelChip = await screen.findByTestId("launch-model-select");
    await user.click(modelChip.querySelector("summary")!);
    expect(await screen.findByText(/on cinder/)).toBeInTheDocument();
    expect(screen.getByTestId("launch-model-select-input")).toHaveAttribute("placeholder", "Search or enter a model id");
  });

  it("preserves agent, model, and matching repo when switching machines, and remembers model per agent", async () => {
    const user = userEvent.setup();
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "cinder",
          machine_name: "cinder",
          online: true,
          supports: ["codex.turn_start", "claude.turn_start"],
          control_operations_by_provider: { codex: ["turn_start"], claude: ["turn_start"] },
        }),
        machine({
          device_id: "cube-ws",
          machine_name: "cube-ws",
          online: true,
          supports: ["codex.turn_start", "claude.turn_start"],
          control_operations_by_provider: { codex: ["turn_start"], claude: ["turn_start"] },
        }),
      ],
    });
    apiMocks.fetchWorkspaceSuggestions.mockImplementation(async (dev: string) => ({
      device_id: dev,
      workspaces:
        dev === "cinder"
          ? [
              {
                path: "/Users/david/git/me",
                label: "~/git/me",
                git_repo: "https://github.com/cipher982/me.git",
                git_branch: "main",
                score: 100,
                last_used_at: new Date().toISOString(),
                session_count: 3,
              },
              {
                path: "/Users/david/git/zerg/longhouse",
                label: "~/git/zerg/longhouse",
                git_repo: "https://github.com/cipher982/longhouse.git",
                git_branch: "main",
                score: 80,
                last_used_at: new Date().toISOString(),
                session_count: 2,
              },
            ]
          : [
              {
                path: "/home/david/git/me",
                label: "~/git/me",
                git_repo: "https://github.com/cipher982/me.git",
                git_branch: "main",
                score: 100,
                last_used_at: new Date().toISOString(),
                session_count: 3,
              },
              {
                path: "/home/david/git/zerg/longhouse",
                label: "~/git/zerg/longhouse",
                git_repo: "git@github.com:cipher982/longhouse.git",
                git_branch: "main",
                score: 50,
                last_used_at: new Date().toISOString(),
                session_count: 1,
              },
            ],
    }));
    apiMocks.fetchMachineModels.mockImplementation(async (dev: string) => modelsByProvider(dev, (prov) => ({
      device_id: dev,
      provider: prov,
      recommended_model: prov === "claude" ? undefined : "gpt-6.1-sol",
      models:
        prov === "claude"
          ? [{ source: "machine", model: "claude-opus-5-5", label: "opus 5.5", last_used_at: new Date().toISOString(), device_id: dev }]
          : [{ source: "machine", model: "gpt-6.1-sol", label: "gpt 6.1 sol", last_used_at: new Date().toISOString(), device_id: dev }],
    })));

    renderModal({ initialDeviceId: "cinder" });

    // Pick workspace longhouse on cinder, switch agent to Claude, pick opus 5.5.
    const workspaceButton = await screen.findByRole("button", { name: /^~\/git\/zerg\/longhouse/ });
    await user.click(workspaceButton);
    const providerChip = screen.getByTestId("launch-provider-select");
    await user.click(providerChip.querySelector("summary")!);
    await user.click(screen.getByRole("button", { name: /^Claude$/i }));
    const modelChip = screen.getByTestId("launch-model-select");
    await user.click(modelChip.querySelector("summary")!);
    await user.click(await screen.findByRole("option", { name: /opus 5\.5/i }));
    await user.click(within(await screen.findByTestId("launch-effort-select")).getByRole("button", { name: "Done" }));

    // Switch to cube-ws -> Claude + opus 5.5 stay selected, and longhouse matches by git_repo.
    const machineChip = screen.getByTestId("launch-machine-select");
    await user.click(machineChip.querySelector("summary")!);
    await user.click(screen.getByRole("option", { name: /cube-ws/i }));

    expect(screen.getByTestId("launch-provider-select").querySelector("summary")).toHaveTextContent("Claude");
    await waitFor(() =>
      expect(screen.getByTestId("launch-model-select").querySelector("summary")).toHaveTextContent("opus 5.5"),
    );
    await waitFor(() => {
      expect(screen.getByTestId("launch-cwd-input")).toHaveValue("/home/david/git/zerg/longhouse");
    });

    // Switch to Codex (its newest model) then back to Claude -> Claude remembers opus 5.5.
    await user.click(providerChip.querySelector("summary")!);
    await user.click(screen.getByRole("button", { name: /^Codex$/i }));
    await waitFor(() =>
      expect(screen.getByTestId("launch-model-select").querySelector("summary")).toHaveTextContent("gpt 6.1 sol"),
    );
    await user.click(providerChip.querySelector("summary")!);
    await user.click(screen.getByRole("button", { name: /^Claude$/i }));
    expect(screen.getByTestId("launch-model-select").querySelector("summary")).toHaveTextContent("opus 5.5");

    // Clearing "Other path" stays empty instead of snapping back to top workspace.
    const cwdInput = screen.getByTestId("launch-cwd-input");
    await user.clear(cwdInput);
    expect(cwdInput).toHaveValue("");
  });
  it("names the recommended model instead of offering a blind Default", async () => {
    apiMocks.listMachines.mockResolvedValue({ machines: [machine()] });
    apiMocks.fetchMachineModels.mockResolvedValue(modelsResponse({
      device_id: "cinder",
      provider: "codex",
      recommended_model: "gpt-6.1-sol",
      models: [
        { source: "history", model: "gpt-6.1-sol", label: "gpt 6.1 sol", last_used_at: "2026-12-02T12:00:00Z" },
        { source: "history", model: "gpt-5.5", last_used_at: "2026-10-02T12:00:00Z" },
      ],
    }));
    apiMocks.createConsoleSession.mockResolvedValue({ session_id: "s-9", thread_id: "t-9", created: true });
    const user = userEvent.setup();
    renderModal();

    const modelChip = await screen.findByTestId("launch-model-select");
    await waitFor(() => expect(modelChip.querySelector("summary")).toHaveTextContent("gpt 6.1 sol"));
    await user.click(modelChip.querySelector("summary")!);
    expect(screen.queryByRole("option", { name: /^Default/ })).not.toBeInTheDocument();

    await user.type(screen.getByTestId("launch-cwd-input"), "/Users/me/repo");
    await user.click(screen.getByTestId("launch-submit"));
    await waitFor(() =>
      expect(apiMocks.createConsoleSession).toHaveBeenCalledWith(expect.objectContaining({ model: "gpt-6.1-sol" })),
    );
  });

  it("keeps the chosen agent across a machine that cannot run it and back", async () => {
    const both = {
      control_operations_by_provider: { claude: ["turn_start"], codex: ["turn_start"] },
      launch: { blocked_by: null, providers: [{ provider: "claude" }, { provider: "codex" }], default_provider: "codex" },
    };
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({ device_id: "cinder", machine_name: "cinder", ...both }),
        machine({ device_id: "cube", machine_name: "cube" }),
      ],
    });
    const user = userEvent.setup();
    renderModal({ initialDeviceId: "cinder" });

    const providerChip = await screen.findByTestId("launch-provider-select");
    await user.click(providerChip.querySelector("summary")!);
    await user.click(screen.getByRole("button", { name: /^Claude$/i }));

    const machineChip = screen.getByTestId("launch-machine-select");
    await user.click(machineChip.querySelector("summary")!);
    await user.click(screen.getByRole("option", { name: /cube/i }));
    expect(screen.getByText("Codex")).toBeInTheDocument();

    await user.click(machineChip.querySelector("summary")!);
    await user.click(screen.getByRole("option", { name: /cinder/i }));
    expect(screen.getByTestId("launch-provider-select").querySelector("summary")).toHaveTextContent("Claude");
  });

  it("keeps the draft across route unmounts until confirmed discard", async () => {
    apiMocks.listMachines.mockResolvedValue({ machines: [machine()] });
    const client = new QueryClient();
    const shell = (open: boolean) => (
      <QueryClientProvider client={client}>
        <MemoryRouter><ConfirmProvider><LaunchDraft>{open && <NewSessionPage />}</LaunchDraft></ConfirmProvider></MemoryRouter>
      </QueryClientProvider>
    );
    const page = render(shell(true));
    fireEvent.change(await screen.findByTestId("launch-cwd-input"), { target: { value: "/tmp/project" } });
    const prompt = screen.getByTestId("launch-prompt");
    fireEvent.change(prompt, { target: { value: "first\nsecond" } });
    const shot = new File(["image"], "shot.png", { type: "image/png" });
    fireEvent.paste(prompt, {
      clipboardData: { items: [{ kind: "file", type: "image/png", getAsFile: () => shot }] },
    });
    page.rerender(shell(false));
    expect(screen.queryByTestId("launch-prompt")).toBeNull();
    page.rerender(shell(true));
    expect(await screen.findByRole("img", { name: "shot.png" })).toBeInTheDocument();
    expect(screen.getByTestId("launch-prompt")).toHaveValue("first\nsecond");
    expect(screen.getByTestId("launch-cwd-input")).toHaveValue("/tmp/project");
    const user = userEvent.setup();
    await user.click(screen.getByText("Discard draft"));
    await user.click(screen.getByText("Keep editing"));
    expect(screen.getByTestId("launch-prompt")).toHaveValue("first\nsecond");
    await user.click(screen.getByText("Discard draft"));
    await user.click(screen.getByText("Discard"));
    expect(screen.getByTestId("launch-prompt")).toHaveValue("");
    expect(screen.queryByRole("img", { name: "shot.png" })).toBeNull();
  });

  it("starts in the machine's home, and stays home on another machine", async () => {
    apiMocks.listMachines.mockResolvedValue({ machines: [machine(), machine({device_id: "other", machine_name: "other"})] });
    apiMocks.fetchWorkspaceSuggestions.mockImplementation(async (id: string) => ({
      device_id: id,
      workspaces: [{ path: "~", label: "Home" }, { path: `/Users/user/${id}`, label: `~/${id}` }],
    }));
    renderModal();
    const summary = screen.findByTestId("launch-workspace-select").then((chip) => chip.querySelector("summary"));
    await waitFor(async () => expect(await summary).toHaveTextContent(/Home$/));
    fireEvent.click(screen.getByTestId("launch-machine-select").querySelector("summary")!);
    fireEvent.click(screen.getByRole("option", { name: /other/i }));
    await screen.findByText("~/other");
    expect(screen.getByTestId("launch-cwd-input")).toHaveValue("");
    expect(await summary).toHaveTextContent(/Home$/);
    await waitFor(() => expect(screen.getByTestId("launch-submit")).toBeEnabled());
  });

  it("keeps folder choices and manual paths on the selected machine", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [machine({ device_id: "laptop", machine_name: "laptop" }), machine({ device_id: "server", machine_name: "server" })],
    });
    apiMocks.fetchWorkspaceSuggestions.mockImplementation(async (id: string) => ({
      device_id: id,
      workspaces: [{ path: "~", label: "Home" }],
      elsewhere: id === "server" ? [{ path: "/Users/me/git/work", label: "~/git/work", device_id: "laptop" }] : [],
    }));
    renderModal();
    fireEvent.click((await screen.findByTestId("launch-machine-select")).querySelector("summary")!);
    fireEvent.click(screen.getByRole("option", { name: /server/i }));
    const picker = screen.getByTestId("launch-workspace-select");
    fireEvent.click(picker.querySelector("summary")!);
    await within(picker).findByRole("button", { name: "Home" });
    expect(picker).not.toHaveTextContent("~/git/work");
    fireEvent.change(screen.getByTestId("launch-workspace-search"), { target: { value: "work" } });
    expect(picker).toHaveTextContent("No matching workspaces");
    fireEvent.change(screen.getByTestId("launch-cwd-input"), { target: { value: "~/git/work" } });
    expect(screen.getByTestId("launch-machine-select").querySelector("summary")).toHaveTextContent("server");
    expect(screen.getByTestId("launch-cwd-input")).toHaveValue("~/git/work");
  });

  it.each([true, false])("matches home-relative paths without guessing another folder (match %s)", async (match) => {
    apiMocks.listMachines.mockResolvedValue({ machines: [machine(), machine({device_id: "other", machine_name: "other"})] });
    apiMocks.fetchWorkspaceSuggestions.mockImplementation(async (id: string) => ({
      device_id: id,
      workspaces: (id === "other" ? ["/tmp/unrelated", ...(match ? ["/home/user/project"] : [])] : ["/Users/user/project"])
        .map(path => ({path, label: path})),
    }));
    renderModal();
    await waitFor(() => expect(screen.getByTestId("launch-cwd-input")).toHaveValue("/Users/user/project"));
    fireEvent.click(screen.getByTestId("launch-machine-select").querySelector("summary")!);
    fireEvent.click(screen.getByRole("option", { name: /other/i }));
    await screen.findByText(/unrelated/);
    expect(screen.getByTestId("launch-cwd-input")).toHaveValue(match ? "/home/user/project" : "");
    if (!match) {
      const summary = screen.getByTestId("launch-workspace-select").querySelector("summary");
      expect(summary).toHaveTextContent(/^Choose folder$/);
      expect(summary).toHaveAttribute("title", "Previous folder: /Users/user/project");
      expect(screen.getByTestId("launch-submit")).toBeDisabled();
    }
  });

  it("sends a pasted screenshot with the first message", async () => {
    apiMocks.listMachines.mockResolvedValue({ machines: [machine()] });
    apiMocks.createConsoleSession.mockResolvedValue({ session_id: "s-img", thread_id: "t-img", created: true });
    let deliver!: () => void;
    apiMocks.postSessionInputMultipart.mockReturnValue(new Promise<void>((resolve) => { deliver = resolve; }));
    const onLaunched = vi.fn();
    const user = userEvent.setup();
    renderModal({ onLaunched });

    await user.type(await screen.findByTestId("launch-cwd-input"), "/Users/me/repo");
    const prompt = screen.getByTestId("launch-prompt");
    await user.type(prompt, "What is wrong here?");
    const shot = new File([new Uint8Array([137, 80, 78, 71])], "shot.png", { type: "image/png" });
    fireEvent.paste(prompt, {
      clipboardData: { items: [{ kind: "file", type: "image/png", getAsFile: () => shot }] },
    });
    expect(await screen.findByRole("img", { name: "shot.png" })).toBeInTheDocument();

    await user.click(screen.getByTestId("launch-submit"));
    expect(await screen.findByText("Uploading…")).toBeInTheDocument();
    const key = ["agent-session-workspace", "s-img"];
    expect(lastQueryClient.getQueryState(key)).toBeDefined();
    expect(onLaunched).not.toHaveBeenCalled();
    deliver();
    await waitFor(() => expect(onLaunched).toHaveBeenCalledWith("s-img"));
    expect(apiMocks.postSessionInput).not.toHaveBeenCalled();
    expect(apiMocks.postSessionInputMultipart).toHaveBeenCalledWith(
      "s-img",
      expect.objectContaining({
        text: "What is wrong here?",
        attachments: [expect.objectContaining({ filename: "shot.png" })],
      }),
    );
  });
  it("keeps the draft on screen while every machine drops out, and waits to start", async () => {
    apiMocks.listMachines.mockResolvedValue({ machines: [machine()] });
    const user = userEvent.setup();
    renderModal();

    await user.type(await screen.findByTestId("launch-cwd-input"), "/Users/me/repo");
    await user.type(screen.getByTestId("launch-prompt"), "Half-written task");

    // A deploy: the stream reports the machine offline for a few seconds.
    const offline = { machines: [machine({ online: false, control_channel_status: "disconnected" })] };
    apiMocks.listMachines.mockResolvedValue(offline);
    act(() => {
      lastQueryClient.setQueryData(MACHINE_DIRECTORY_QUERY_KEY, offline);
    });
    await screen.findByTestId("launch-waiting");
    expect(screen.getByTestId("launch-prompt")).toHaveValue("Half-written task");
    expect(screen.queryByTestId("launch-no-launchable")).not.toBeInTheDocument();
    expect(screen.getByTestId("launch-waiting")).toHaveTextContent("Waiting for an available machine…");
    expect(screen.getByTestId("launch-submit")).toBeDisabled();
    expect(screen.getByTestId("launch-machine-select").querySelector("summary")).toHaveTextContent("cinder");

    apiMocks.listMachines.mockResolvedValue({ machines: [machine()] });
    act(() => {
      lastQueryClient.setQueryData(MACHINE_DIRECTORY_QUERY_KEY, { machines: [machine()] });
    });
    await waitFor(() => expect(screen.queryByTestId("launch-waiting")).not.toBeInTheDocument());
    expect(screen.getByTestId("launch-submit")).toBeEnabled();
  });

  it("opens Codex on the server's recommended_model instead of a stale config.toml default", async () => {
    apiMocks.listMachines.mockResolvedValue({
      machines: [
        machine({
          device_id: "cube-ws",
          machine_name: "cube-ws",
          control_operations_by_provider: { codex: ["turn_start"] },
          supports: ["codex.turn_start"],
        }),
      ],
    });
    apiMocks.fetchMachineModels.mockResolvedValue({
      device_id: "cube-ws",
      providers: [
        {
          provider: "codex",
          default: { model: "gpt-5.6-luna", label: "GPT-5.6-Luna", effort: "xhigh" },
          recommended_model: "gpt-6.3-astra",
          recommended_effort: "xhigh",
          models: [
            {
              source: "machine",
              device_id: "cube-ws",
              last_used_at: "2026-12-19T12:00:00Z",
              model: "gpt-6.3-astra",
              label: "GPT-6.3-Astra",
              tier: "primary",
              efforts: ["low", "medium", "high", "xhigh"],
              default_effort: "medium",
            },
            {
              source: "machine",
              device_id: "cube-ws",
              last_used_at: null,
              model: "gpt-5.6-luna",
              label: "GPT-5.6-Luna",
              tier: "legacy",
              efforts: ["low", "medium", "high", "xhigh"],
              default_effort: "medium",
            },
          ],
        },
      ],
    });
    renderModal();
    const picker = (await screen.findByTestId("launch-model-select")) as HTMLDetailsElement;
    await waitFor(() => expect(picker.querySelector("summary")).toHaveTextContent("GPT-6.3-Astra"));
    expect(picker.querySelector("summary")).toHaveTextContent("xhigh");
  });
});

describe("workspace labels", () => {
  it("titles the chip with the path, keeping the end of a long one", () => {
    expect(workspaceTitle("")).toBe("Choose a workspace");
    expect(workspaceTitle("/Users/example/git/g55")).toBe("~/git/g55");
    expect(workspaceTitle("/home/example/git/g55/software/driving")).toBe("…/software/driving");
  });

  it("compacts deep workspace row titles while keeping short paths verbatim", () => {
    expect(workspaceRowTitle("~")).toBe("~");
    expect(workspaceRowTitle("~/git/zerg/longhouse")).toBe("~/git/zerg/longhouse");
    expect(workspaceRowTitle("/Volumes/devcache/wt/longhouse-session-qualification")).toBe(
      "…/wt/longhouse-session-qualification",
    );
  });

  it("names the repo and branch from the remote URL", () => {
    expect(workspaceGitLabel({ git_repo: "git@github.com:cipher982/g55.git", git_branch: "main" })).toBe("g55 · main");
    expect(workspaceGitLabel({ git_repo: "https://github.com/cipher982/g55/", git_branch: null })).toBe("g55");
    expect(workspaceGitLabel({ git_repo: null, git_branch: "main" })).toBeNull();
  });
});
