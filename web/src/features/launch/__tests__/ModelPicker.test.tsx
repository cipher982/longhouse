import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import ModelPicker from "../ModelPicker";

const fetchMachineModelsMock = vi.fn();
const refreshMachineModelsMock = vi.fn();
const probeMachineModelMock = vi.fn();
const updateModelPreferencesMock = vi.fn();

vi.mock("@/shared/api/index", () => ({
  fetchMachineModels: (...args: unknown[]) => fetchMachineModelsMock(...args),
  refreshMachineModels: (...args: unknown[]) => refreshMachineModelsMock(...args),
  probeMachineModel: (...args: unknown[]) => probeMachineModelMock(...args),
  updateModelPreferences: (...args: unknown[]) => updateModelPreferencesMock(...args),
}));

function renderPicker(
  props: {
    provider?: string;
    value?: string;
    onChange?: (model: string) => void;
    effort?: string | null;
    onEffortChange?: (effort: string | null) => void;
  } = {},
) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const onChange = props.onChange ?? vi.fn();
  const utils = render(
    <QueryClientProvider client={client}>
      <ModelPicker
        deviceId="cinder"
        provider={props.provider ?? "omp"}
        value={props.value ?? ""}
        onChange={onChange}
        effort={props.effort}
        onEffortChange={props.onEffortChange}
        testId="test-model-picker"
        effortTestId="test-effort-picker"
      />
    </QueryClientProvider>,
  );
  return { ...utils, onChange };
}

describe("ModelPicker", () => {
  beforeEach(() => {
    window.localStorage.clear();
    fetchMachineModelsMock.mockReset();
    refreshMachineModelsMock.mockReset();
    probeMachineModelMock.mockReset();
    updateModelPreferencesMock.mockReset();
    updateModelPreferencesMock.mockResolvedValue({ provider: "omp", pinned: [] });
    fetchMachineModelsMock.mockResolvedValue({
      device_id: "cinder",
      providers: [
        {
          provider: "omp",
          default: null,
          models: [
            { source: "machine", model: "global.openai.gpt-6.2-astra", label: "GPT-6.2 Astra" },
            { source: "machine", model: "global.openai.gpt-6.2-sol", label: "GPT-6.2 Sol" },
          ],
        },
      ],
    });
  });

  it("loads a listed model id into the search box when its edit button is clicked so the version can be tweaked", async () => {
    const user = userEvent.setup();
    const { onChange } = renderPicker();

    const picker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    await user.click(picker.querySelector("summary")!);
    const editBtn = await screen.findByRole("button", { name: "Edit global.openai.gpt-6.2-astra" });
    await user.click(editBtn);

    expect(picker.open).toBe(true);
    expect(onChange).not.toHaveBeenCalled();

    const input = screen.getByTestId("test-model-picker-input") as HTMLInputElement;
    expect(input.value).toBe("global.openai.gpt-6.2-astra");

    await user.clear(input);
    await user.type(input, "global.openai.gpt-6.3-astra{Enter}");

    expect(onChange).toHaveBeenCalledWith("global.openai.gpt-6.3-astra");
    expect(picker.open).toBe(false);
  });

  it("uses the full route from history when Enter selects a partial match", async () => {
    const model = "amazon-bedrock/global.openai.gpt-6.3-astra";
    fetchMachineModelsMock.mockResolvedValue({
      providers: [{
        provider: "omp",
        multi_provider: true,
        models: [{ source: "history", model, label: "global.openai.gpt-6.3-astra", upstream_provider: "bedrock" }],
      }],
    });
    const user = userEvent.setup();
    const { onChange } = renderPicker();
    await user.click(screen.getByTestId("test-model-picker").querySelector("summary")!);
    await screen.findByRole("option", { name: /astra/i });
    await user.type(screen.getByTestId("test-model-picker-input"), "astra");
    expect(screen.queryByTestId("test-model-picker-custom")).toBeNull();
    await user.keyboard("{Enter}");
    expect(onChange).toHaveBeenCalledWith(model);
  });

  it("populates the search box with the active model id on Tab", async () => {
    const user = userEvent.setup();
    const { onChange } = renderPicker();

    const picker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    await user.click(picker.querySelector("summary")!);
    await screen.findByRole("option", { name: /global\.openai\.gpt-6\.2-astra/ });

    const input = screen.getByTestId("test-model-picker-input") as HTMLInputElement;
    await user.type(input, "astra");
    await user.keyboard("{Tab}");

    expect(input.value).toBe("global.openai.gpt-6.2-astra");
    expect(picker.open).toBe(true);
    expect(onChange).not.toHaveBeenCalled();
  });

  it("allows editing the currently selected unlisted model id in place", async () => {
    const user = userEvent.setup();
    renderPicker({ value: "global.openai.gpt-6.3-astra" });

    const picker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    await user.click(picker.querySelector("summary")!);
    const editBtn = await screen.findByRole("button", { name: "Edit global.openai.gpt-6.3-astra" });
    await user.click(editBtn);

    const input = screen.getByTestId("test-model-picker-input") as HTMLInputElement;
    expect(input.value).toBe("global.openai.gpt-6.3-astra");
    expect(picker.open).toBe(true);
  });

  it("ranks recently used models first and keeps reasoning inside the picker", async () => {
    fetchMachineModelsMock.mockResolvedValue({
      device_id: "cinder",
      providers: [
        {
          provider: "omp",
          multi_provider: true,
          default: {
            model: "cursor/gemini-4-neon",
            label: "gemini-4-neon",
            upstream_provider: "cursor",
            effort: "high",
          },
          default_efforts: ["off", "low", "medium", "high", "xhigh"],
          default_effort: "high",
          models: [
            {
              source: "machine",
              device_id: "cinder",
              last_used_at: null,
              model: "global.openai.gpt-5.6-luna",
              label: "GPT-5.6 Luna",
              upstream_provider: "opencode-go",
              efforts: ["off", "low", "medium", "high", "xhigh"],
              default_effort: "medium",
            },
            {
              source: "machine",
              device_id: "cinder",
              last_used_at: "2026-12-14T10:00:00Z",
              model: "amazon-bedrock/global.openai.gpt-6.3-astra",
              label: "GPT-6.3 Astra",
              upstream_provider: "bedrock",
              efforts: ["off", "low", "medium", "high", "xhigh"],
              default_effort: "medium",
            },
            {
              source: "history",
              device_id: "cinder",
              last_used_at: "2026-12-13T10:00:00Z",
              model: "cursor/gemini-4-neon",
              label: "Gemini 4 Neon",
              upstream_provider: "cursor",
              efforts: ["off", "low", "medium", "high", "xhigh"],
              default_effort: "high",
            },
          ],
        },
      ],
    });
    const user = userEvent.setup();
    const onChange = vi.fn();
    const onEffortChange = vi.fn();
    renderPicker({
      value: "amazon-bedrock/global.openai.gpt-6.3-astra",
      effort: "high",
      onChange,
      onEffortChange,
    });

    const picker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    await waitFor(() => expect(picker.querySelector("summary")).toHaveTextContent("GPT-6.3 Astra"));
    expect(picker.querySelector("summary")).toHaveTextContent("high");
    await user.click(picker.querySelector("summary")!);

    const dialog = await screen.findByTestId("test-model-picker-dialog");
    const listbox = within(dialog).getByRole("listbox", { name: "Models" });
    expect(within(listbox).getAllByRole("option").slice(0, 3).map((option) => option.textContent)).toEqual([
      expect.stringContaining("GPT-6.3 Astra"),
      expect.stringContaining("Gemini 4 Neon"),
      expect.stringContaining("GPT-5.6 Luna"),
    ]);
    expect(within(listbox).getByText("Recent")).toBeInTheDocument();
    expect(within(listbox).getByText("More models")).toBeInTheDocument();

    const reasoning = screen.getByTestId("test-effort-picker");
    expect(within(reasoning).getByRole("slider", { name: /Reasoning effort for GPT-6\.3 Astra/ })).toHaveValue("3");
    await user.click(within(reasoning).getByRole("button", { name: "low" }));
    expect(onEffortChange).toHaveBeenCalledWith("low");

    await user.click(within(listbox).getByRole("option", { name: /GPT-5\.6 Luna/ }));
    expect(onChange).toHaveBeenCalledWith("global.openai.gpt-5.6-luna");
    expect(picker.open).toBe(true);
    await user.click(within(reasoning).getByRole("button", { name: "Done" }));
    expect(picker.open).toBe(false);
  });

  it("maps variant-effort harnesses (Antigravity/Cursor) back to concrete variant model ids", async () => {
    fetchMachineModelsMock.mockResolvedValue({
      device_id: "cinder",
      providers: [
        {
          provider: "antigravity",
          multi_provider: false,
          default: null,
          default_efforts: [],
          default_effort: null,
          models: [
            {
              source: "machine",
              device_id: "cinder",
              last_used_at: null,
              model: "gemini-4-neon-high",
              label: "gemini 4 neon",
              upstream_provider: null,
              efforts: ["low", "high"],
              default_effort: "high",
              effort_variants: {
                low: "gemini-4-neon-low",
                high: "gemini-4-neon-high",
              },
            },
          ],
        },
      ],
    });
    const user = userEvent.setup();
    const onChange = vi.fn();
    const onEffortChange = vi.fn();
    renderPicker({
      provider: "antigravity",
      value: "gemini-4-neon-high",
      effort: null,
      onChange,
      onEffortChange,
    });

    const picker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    await waitFor(() => expect(picker.querySelector("summary")).toHaveTextContent("gemini 4 neon"));
    expect(picker.querySelector("summary")).toHaveTextContent("high");
    await user.click(picker.querySelector("summary")!);
    const reasoning = await screen.findByTestId("test-effort-picker");
    await user.click(within(reasoning).getByRole("button", { name: "low" }));
    expect(onChange).toHaveBeenCalledWith("gemini-4-neon-low");
    expect(onEffortChange).toHaveBeenCalledWith(null);
    expect(picker.open).toBe(true);
  });

  it("shows reasoning inside the picker once the async catalog resolves", async () => {
    let resolveCatalog!: (value: unknown) => void;
    fetchMachineModelsMock.mockReturnValue(
      new Promise((resolve) => {
        resolveCatalog = resolve;
      }),
    );
    const user = userEvent.setup();
    renderPicker({
      provider: "antigravity",
      value: "gemini-4-neon-high",
      effort: null,
      onChange: vi.fn(),
      onEffortChange: vi.fn(),
    });

    const picker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    await user.click(picker.querySelector("summary")!);
    // Antigravity has no fallback efforts, so the reasoning control waits for its catalog.
    expect(screen.queryByTestId("test-effort-picker")).toBeNull();
    expect(picker.open).toBe(true);

    resolveCatalog({
      device_id: "workbench",
      providers: [
        {
          provider: "antigravity",
          multi_provider: false,
          default: { model: "gemini-4-neon-high", label: "Gemini 4 Neon", effort: "high" },
          default_efforts: [],
          default_effort: null,
          models: [
            {
              source: "history",
              device_id: "workbench",
              last_used_at: null,
              model: "gemini-4-neon-high",
              label: "gemini-4-neon",
              upstream_provider: null,
              efforts: ["medium", "high", "xhigh"],
              default_effort: "high",
              effort_variants: {
                medium: "gemini-4-neon-medium",
                high: "gemini-4-neon-high",
                xhigh: "gemini-4-neon-xhigh",
              },
            },
          ],
        },
      ],
    });

    const reasoning = await screen.findByTestId("test-effort-picker");
    expect(within(reasoning).getByRole("button", { name: "medium" })).toBeInTheDocument();
    expect(within(reasoning).getByRole("button", { name: "high" })).toBeInTheDocument();
    expect(within(reasoning).getByRole("button", { name: "xhigh" })).toBeInTheDocument();
    expect(picker.open).toBe(true);
    expect(screen.queryByTestId("test-effort-picker")?.tagName).toBe("DIV");
  });

  it("renders singleton variant effort and finds the default by id when its name differs from the row", async () => {
    fetchMachineModelsMock.mockResolvedValue({
      device_id: "workbench",
      providers: [
        {
          provider: "antigravity",
          multi_provider: false,
          default: { model: "gemini-4-neon-high", label: "Gemini Neon", effort: "high" },
          default_efforts: [],
          default_effort: null,
          models: [
            {
              source: "history",
              device_id: "workbench",
              last_used_at: null,
              model: "gemini-4-hydrogen-xhigh",
              label: "gemini-4-hydrogen",
              upstream_provider: null,
              efforts: ["xhigh"],
              default_effort: "xhigh",
              effort_variants: { xhigh: "gemini-4-hydrogen-xhigh" },
            },
            {
              source: "history",
              device_id: "workbench",
              last_used_at: null,
              model: "gemini-4-neon-high",
              label: "gemini-4-neon",
              upstream_provider: null,
              efforts: ["medium", "high", "xhigh"],
              default_effort: "high",
              effort_variants: {
                medium: "gemini-4-neon-medium",
                high: "gemini-4-neon-high",
                xhigh: "gemini-4-neon-xhigh",
              },
            },
          ],
        },
      ],
    });
    const user = userEvent.setup();
    const onChange = vi.fn();
    const onEffortChange = vi.fn();
    const { rerender } = renderPicker({
      provider: "antigravity",
      value: "gemini-4-hydrogen-xhigh",
      effort: null,
      onChange,
      onEffortChange,
    });

    const picker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    await waitFor(() => expect(picker.querySelector("summary")).toHaveTextContent("gemini-4-hydrogen"));
    expect(picker.querySelector("summary")).toHaveTextContent("xhigh");

    // Switching to Default still exposes neon's efforts and swaps wire id cleanly.
    rerender(
      <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
        <ModelPicker
          deviceId="workbench"
          provider="antigravity"
          providerLabel="Antigravity"
          value=""
          effort={null}
          onChange={onChange}
          onEffortChange={onEffortChange}
          testId="test-model-picker"
          effortTestId="test-effort-picker"
        />
      </QueryClientProvider>,
    );
    const defaultPicker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    await waitFor(() => expect(defaultPicker.querySelector("summary")).toHaveTextContent("Gemini Neon"));
    expect(defaultPicker.querySelector("summary")).toHaveTextContent("high");
    await user.click(defaultPicker.querySelector("summary")!);
    const reasoning = await screen.findByTestId("test-effort-picker");
    await user.click(within(reasoning).getByRole("button", { name: "xhigh" }));
    expect(onChange).toHaveBeenCalledWith("gemini-4-neon-xhigh");
    expect(onEffortChange).toHaveBeenCalledWith(null);
  });

  it("returning to Default on OMP clears effort instead of forcing off", async () => {
    fetchMachineModelsMock.mockResolvedValue({
      device_id: "workbench",
      providers: [
        {
          provider: "omp",
          multi_provider: true,
          default: { model: "cursor/gemini-4-neon", label: "gemini-4-neon", upstream_provider: "cursor", effort: null },
          default_efforts: ["off", "minimal", "low", "medium", "high", "xhigh", "max", "auto"],
          default_effort: null,
          models: [
            {
              source: "history",
              device_id: "workbench",
              last_used_at: null,
              model: "amazon-bedrock/global.openai.gpt-6.2-sol",
              label: "global.openai.gpt-6.2-sol",
              upstream_provider: "bedrock",
              efforts: ["off", "low", "medium", "high"],
              default_effort: null,
            },
          ],
        },
      ],
    });
    const user = userEvent.setup();
    const onChange = vi.fn();
    const onEffortChange = vi.fn();
    renderPicker({
      provider: "omp",
      value: "global.openai.gpt-6.2-sol",
      effort: "high",
      onChange,
      onEffortChange,
    });

    const picker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    // Unprefixed session model matches prefixed OMP row without caution dot.
    await waitFor(() => expect(picker.querySelector("summary")).toHaveTextContent("global.openai.gpt-6.2-sol"));
    expect(picker.querySelector(".model-chip__caution-dot")).toBeNull();

    await user.click(picker.querySelector("summary")!);
    const dialog = await screen.findByTestId("test-model-picker-dialog");
    const defaultBtn = await within(dialog).findByRole("option", { name: /Default/i });
    await user.click(defaultBtn);
    expect(onChange).toHaveBeenCalledWith("");
    expect(onEffortChange).toHaveBeenCalledWith(null);
  });

  it("offers Default beside the detent reasoning slider for 3+ tiers and suppresses multi-word custom ids", async () => {
    fetchMachineModelsMock.mockResolvedValue({
      device_id: "workbench",
      providers: [
        {
          provider: "claude",
          multi_provider: false,
          default: { model: "claude-opus-5-5", label: "claude-opus-5-5", upstream_provider: null, effort: null },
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
          ],
        },
      ],
    });
    const user = userEvent.setup();
    const onEffortChange = vi.fn();
    renderPicker({
      provider: "claude",
      value: "opus",
      effort: "xhigh",
      onEffortChange,
    });

    const modelChip = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    expect(modelChip.querySelector("summary")).toHaveTextContent("xhigh");
    await user.click(modelChip.querySelector("summary")!);
    const reasoning = await screen.findByTestId("test-effort-picker");
    expect(within(reasoning).getByRole("slider", { name: /Reasoning effort for opus/ })).toHaveValue("3");
    expect(within(reasoning).getByRole("button", { name: "xhigh" })).toHaveAttribute("aria-pressed", "true");
    await user.click(within(reasoning).getByRole("button", { name: "Default" }));
    expect(onEffortChange).toHaveBeenCalledWith(null);

    // Multi-word search phrase that matches a row does not offer a bogus custom model id.
    const input = screen.getByTestId("test-model-picker-input");
    await user.type(input, "opus ");
    expect(screen.queryByTestId("test-model-picker-custom")).not.toBeInTheDocument();
  });

  it("supports live catalog refresh, pinning favorites, and isolated custom-model testing with suggestions", async () => {
    fetchMachineModelsMock.mockResolvedValue({
      device_id: "cube-ws",
      providers: [
        {
          provider: "antigravity",
          cli_version: "1.6.1",
          supports_refresh: true,
          supports_probe: true,
          default: { model: "gemini-4-neon-high", label: "Gemini 4 Neon", effort: "high" },
          pinned_models: [],
          models: [
            {
              source: "machine",
              device_id: "cube-ws",
              last_used_at: null,
              model: "gemini-4-neon-high",
              label: "Gemini Neon",
              tier: "primary",
              efforts: ["low", "medium", "high", "xhigh"],
              default_effort: "high",
              effort_variants: {
                low: "gemini-4-neon-low",
                medium: "gemini-4-neon-medium",
                high: "gemini-4-neon-high",
                xhigh: "gemini-4-neon-xhigh",
              },
              pinned: false,
              is_new: false,
            },
          ],
        },
      ],
    });
    refreshMachineModelsMock.mockResolvedValue({
      device_id: "cube-ws",
      refreshed_providers: ["antigravity"],
      newly_discovered: ["gemini-helium-high"],
      errors: [],
      providers: [
        {
          provider: "antigravity",
          cli_version: "1.6.1",
          supports_refresh: true,
          supports_probe: true,
          default: { model: "gemini-4-neon-high", label: "Gemini 4 Neon", effort: "high" },
          pinned_models: [],
          models: [
            {
              source: "machine",
              device_id: "cube-ws",
              last_used_at: null,
              model: "gemini-4-neon-high",
              label: "Gemini Neon",
              tier: "primary",
              efforts: ["high", "xhigh"],
              default_effort: "high",
              effort_variants: { high: "gemini-4-neon-high", xhigh: "gemini-4-neon-xhigh" },
            },
            {
              source: "machine",
              device_id: "cube-ws",
              last_used_at: null,
              model: "gemini-helium-high",
              label: "Gemini Helium",
              tier: "primary",
              is_new: true,
              efforts: ["high", "xhigh"],
              default_effort: "high",
              effort_variants: { high: "gemini-helium-high", xhigh: "gemini-helium-xhigh" },
            },
          ],
        },
      ],
    });
    probeMachineModelMock.mockResolvedValue({
      ok: false,
      status: "rejected",
      latency_ms: 420,
      resolved_model: null,
      message: "Unknown model ID: gemini-4-helium. Did you mean gemini-helium-high?",
      detail: "Checked 23 live models from antigravity",
      suggested_models: ["gemini-helium-high"],
    });
    updateModelPreferencesMock.mockResolvedValue({ provider: "antigravity", pinned: ["gemini-helium"] });

    const user = userEvent.setup();
    const onChange = vi.fn();
    renderPicker({ provider: "antigravity", value: "", onChange });

    const picker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    await user.click(picker.querySelector("summary")!);
    const dialog = await screen.findByTestId("test-model-picker-dialog");
    expect(within(dialog).getByText("v1.6.1")).toBeInTheDocument();

    // Refresh pulls Gemini Helium with New badge.
    await user.click(screen.getByTestId("test-model-picker-refresh"));
    await waitFor(() => expect(screen.getByTestId("test-model-picker-refresh-status")).toHaveTextContent("1 new model found"));
    expect(within(dialog).getByText("Gemini Helium")).toBeInTheDocument();
    expect(within(dialog).getByText("New")).toBeInTheDocument();

    // Pin Gemini Helium -> moves to Pinned section and persists.
    const pinBtn = within(dialog).getByRole("button", { name: "Pin gemini-helium-high" });
    await user.click(pinBtn);
    await waitFor(() =>
      expect(updateModelPreferencesMock).toHaveBeenCalledWith({
        provider: "antigravity",
        pinned: ["gemini-helium"],
      }),
    );
    expect(within(dialog).getByText("Pinned")).toBeInTheDocument();

    // Type a wrong custom model id -> click Test -> renders rejected verdict + clickable suggestion.
    const input = screen.getByTestId("test-model-picker-input");
    await user.type(input, "gemini-4-helium");
    await user.click(screen.getByTestId("test-model-picker-probe"));
    const verdict = await screen.findByTestId("test-model-picker-probe-result");
    expect(verdict).toHaveTextContent("Rejected");
    expect(verdict).toHaveTextContent("Unknown model ID: gemini-4-helium");
    await user.click(within(verdict).getByRole("button", { name: "gemini-helium-high" }));
    expect(onChange).toHaveBeenCalledWith("gemini-helium-high");
  });

  it("announces default on an unset slider, commits stop 0 via tick click, and handles direct range changes", async () => {
    fetchMachineModelsMock.mockResolvedValue({
      device_id: "workbench",
      providers: [
        {
          provider: "claude",
          multi_provider: false,
          default: { model: "opus", label: "Opus 5.5", effort: null },
          default_efforts: ["low", "medium", "high", "xhigh", "max"],
          default_effort: null,
          models: [
            {
              source: "machine",
              device_id: "workbench",
              last_used_at: null,
              model: "opus",
              label: "Opus 5.5",
              efforts: ["low", "medium", "high", "xhigh", "max"],
              default_effort: null,
            },
          ],
        },
      ],
    });
    const user = userEvent.setup();
    const onEffortChange = vi.fn();
    renderPicker({ provider: "claude", value: "opus", effort: null, onEffortChange });

    const picker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    await user.click(picker.querySelector("summary")!);
    const slider = await screen.findByTestId("test-model-picker-slider");
    expect(slider).toHaveAttribute("aria-valuetext", "default");
    expect(slider).toHaveClass("is-unset");

    fireEvent.change(slider, { target: { value: "3" } });
    expect(onEffortChange).toHaveBeenCalledWith("xhigh");

    const reasoning = screen.getByTestId("test-effort-picker");
    await user.click(within(reasoning).getByRole("button", { name: "low" }));
    expect(onEffortChange).toHaveBeenCalledWith("low");
  });

  it("closes the modal when picking a row with no reasoning efforts and compacts 7+ stop labels", async () => {
    fetchMachineModelsMock.mockResolvedValue({
      device_id: "workbench",
      providers: [
        {
          provider: "opencode",
          multi_provider: false,
          default: null,
          default_efforts: [],
          default_effort: null,
          models: [
            {
              source: "machine",
              device_id: "workbench",
              last_used_at: null,
              model: "no-effort-model",
              label: "No Effort Model",
            },
          ],
        },
        {
          provider: "codex",
          multi_provider: false,
          default: { model: "gpt-6.3-astra", label: "GPT-6.3-Astra", effort: "medium" },
          default_efforts: ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
          default_effort: "medium",
          models: [
            {
              source: "machine",
              device_id: "workbench",
              last_used_at: null,
              model: "gpt-6.3-astra",
              label: "GPT-6.3-Astra",
              efforts: ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
              default_effort: "medium",
            },
          ],
        },
      ],
    });
    const user = userEvent.setup();
    const onChange = vi.fn();
    const { unmount } = renderPicker({
      provider: "opencode",
      value: "",
      onChange,
      onEffortChange: vi.fn(),
    });

    const opencodePicker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    await user.click(opencodePicker.querySelector("summary")!);
    await user.click(await screen.findByRole("option", { name: /No Effort Model/ }));
    expect(onChange).toHaveBeenCalledWith("no-effort-model");
    expect(opencodePicker.open).toBe(false);
    unmount();

    renderPicker({
      provider: "codex",
      value: "gpt-6.3-astra",
      effort: "high",
      onEffortChange: vi.fn(),
    });
    const codexPicker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    await user.click(codexPicker.querySelector("summary")!);
    const reasoning = await screen.findByTestId("test-effort-picker");
    expect(within(reasoning).getByRole("button", { name: "minimal" })).toHaveTextContent("min");
    expect(within(reasoning).getByRole("button", { name: "medium" })).toHaveTextContent("med");
  });
});
