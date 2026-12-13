import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import ModelPicker from "../ModelPicker";

const fetchMachineModelsMock = vi.fn();

vi.mock("@/shared/api/index", () => ({
  fetchMachineModels: (...args: unknown[]) => fetchMachineModelsMock(...args),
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

  it("filters multi-provider rows by route pill and selects model + effort in one click via inline pills", async () => {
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
          default_efforts: ["low", "medium", "high", "xhigh"],
          default_effort: "medium",
          models: [
            {
              source: "history",
              device_id: "cinder",
              last_used_at: null,
              model: "amazon-bedrock/global.openai.gpt-6.2-sol",
              label: "global.openai.gpt-6.2-sol",
              upstream_provider: "bedrock",
              efforts: ["low", "medium", "high", "xhigh"],
              default_effort: "high",
            },
            {
              source: "history",
              device_id: "cinder",
              last_used_at: null,
              model: "cursor/gemini-4-neon",
              label: "gemini-4-neon",
              upstream_provider: "cursor",
              efforts: ["low", "medium", "high"],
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
      value: "amazon-bedrock/global.openai.gpt-6.2-sol",
      effort: "high",
      onChange,
      onEffortChange,
    });

    const picker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    await user.click(picker.querySelector("summary")!);
    // Route filter pills appear for bedrock & cursor.
    const cursorFilter = await within(picker).findByRole("button", { name: "cursor" });
    await user.click(cursorFilter);
    const listbox = within(picker).getByRole("listbox", { name: "Models" });
    expect(within(listbox).queryByText("global.openai.gpt-6.2-sol")).toBeNull();
    expect(within(listbox).getByText("gemini-4-neon")).toBeInTheDocument();

    // Clicking an inline effort pill selects both model and effort in one click.
    await user.click(within(listbox).getByRole("button", { name: "low" }));
    expect(onChange).toHaveBeenCalledWith("cursor/gemini-4-neon");
    expect(onEffortChange).toHaveBeenCalledWith("low");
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

    const effortChip = (await screen.findByTestId("test-effort-picker")) as HTMLDetailsElement;
    expect(effortChip.querySelector("summary")).toHaveTextContent("high");
    await user.click(effortChip.querySelector("summary")!);
    await user.click(within(effortChip).getByRole("button", { name: /^low/ }));
    expect(onChange).toHaveBeenCalledWith("gemini-4-neon-low");
    expect(onEffortChange).toHaveBeenCalledWith(null);
  });

  it("closes Model popover when asynchronously mounted Effort popover opens", async () => {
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

    // Effort chip does not exist before catalog resolves (antigravity has no fallback efforts).
    expect(screen.queryByTestId("test-effort-picker")).toBeNull();

    resolveCatalog({
      device_id: "workbench",
      providers: [
        {
          provider: "antigravity",
          multi_provider: false,
          default: { model: null, label: "Gemini 4 Neon", effort: "high" },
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

    const picker = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    const effortChip = (await screen.findByTestId("test-effort-picker")) as HTMLDetailsElement;
    await user.click(picker.querySelector("summary")!);
    expect(picker.open).toBe(true);
    await user.click(effortChip.querySelector("summary")!);
    expect(effortChip.open).toBe(true);
    expect(picker.open).toBe(false);
  });

  it("renders singleton variant effort and matches label-only Antigravity default", async () => {
    fetchMachineModelsMock.mockResolvedValue({
      device_id: "workbench",
      providers: [
        {
          provider: "antigravity",
          multi_provider: false,
          default: { model: null, label: "Gemini 4 Neon", effort: "high" },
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

    const effortChip = (await screen.findByTestId("test-effort-picker")) as HTMLDetailsElement;
    expect(effortChip.querySelector("summary")).toHaveTextContent("xhigh");

    // Switching to Default on label-only Antigravity default still exposes neon's efforts and swaps wire id cleanly.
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
    const defaultEffortChip = (await screen.findByTestId("test-effort-picker")) as HTMLDetailsElement;
    expect(defaultEffortChip.querySelector("summary")).toHaveTextContent("high");
    await user.click(defaultEffortChip.querySelector("summary")!);
    await user.click(within(defaultEffortChip).getByRole("button", { name: /^xhigh/ }));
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
    await screen.findByTestId("test-effort-picker");
    expect(picker.querySelector(".model-chip__caution-dot")).toBeNull();

    await user.click(picker.querySelector("summary")!);
    const defaultBtn = await within(picker).findByRole("option", { name: /Default/i });
    await user.click(defaultBtn);
    expect(onChange).toHaveBeenCalledWith("");
    expect(onEffortChange).toHaveBeenCalledWith(null);
  });

  it("offers Default in the Effort menu to clear pinned effort and suppresses multi-word custom ids", async () => {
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

    const effortChip = (await screen.findByTestId("test-effort-picker")) as HTMLDetailsElement;
    await user.click(effortChip.querySelector("summary")!);
    const defaultEffortBtn = within(effortChip).getByRole("button", { name: /Default/i });
    await user.click(defaultEffortBtn);
    expect(onEffortChange).toHaveBeenCalledWith(null);

    // Inline effort pills are keyboard-reachable buttons (not tabIndex=-1).
    const modelChip = screen.getByTestId("test-model-picker") as HTMLDetailsElement;
    await user.click(modelChip.querySelector("summary")!);
    const inlineHigh = within(modelChip).getByRole("button", { name: "high" });
    expect(inlineHigh).not.toHaveAttribute("tabindex", "-1");

    // Multi-word search phrase that matches a row does not offer a bogus custom model id.
    const input = screen.getByTestId("test-model-picker-input");
    await user.type(input, "opus ");
    expect(screen.queryByTestId("test-model-picker-custom")).not.toBeInTheDocument();
  });
});
