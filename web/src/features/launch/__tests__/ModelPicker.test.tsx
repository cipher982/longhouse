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
});
