import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import ModelPicker from "../ModelPicker";

const fetchMachineModelsMock = vi.fn();

vi.mock("@/shared/api/index", () => ({
  fetchMachineModels: (...args: unknown[]) => fetchMachineModelsMock(...args),
}));

function renderPicker(props: { value?: string; onChange?: (model: string) => void } = {}) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const onChange = props.onChange ?? vi.fn();
  const utils = render(
    <QueryClientProvider client={client}>
      <ModelPicker
        deviceId="cinder"
        provider="omp"
        value={props.value ?? ""}
        onChange={onChange}
        testId="test-model-picker"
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
});
