import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { copyToClipboard } from "@/shared/lib/clipboard";
import { MemoryRouter } from "react-router";
import { describe, expect, it, vi } from "vitest";
import ConnectMachine from "../ConnectMachine";

vi.mock("@/shared/lib/clipboard", () => ({ copyToClipboard: vi.fn() }));

describe("ConnectMachine", () => {
  it("keeps the Terminal command primary and offers the Mac app with this address", async () => {
    const user = userEvent.setup();
    render(
      <MemoryRouter>
        <ConnectMachine />
      </MemoryRouter>,
    );

    expect(screen.getByTestId("connect-machine-command")).toHaveTextContent(`LONGHOUSE_URL='${window.location.origin}'`);

    vi.mocked(copyToClipboard).mockResolvedValueOnce(false).mockResolvedValue(true);
    await user.click(screen.getByRole("button", { name: "Copy command" }));
    expect(copyToClipboard).toHaveBeenCalledWith(screen.getByTestId("connect-machine-command").textContent);
    expect(screen.getByRole("status")).toHaveTextContent("copy it manually");
    await user.click(screen.getByRole("button", { name: "Copy command" }));
    expect(screen.getByRole("status")).toHaveTextContent("press Enter");
    await user.click(screen.getByRole("button", { name: "Mac app" }));
    expect(screen.queryByTestId("connect-machine-command")).toBeNull();
    expect(screen.getByRole("status")).toBeEmptyDOMElement();
    await user.click(screen.getByRole("button", { name: "Copy address" }));
    expect(copyToClipboard).toHaveBeenLastCalledWith(window.location.origin);
    const mac = within(screen.getByTestId("connect-machine-mac-app"));
    expect(mac.getByText(/Apple silicon Mac with macOS 14 or later/)).toBeInTheDocument();
    expect(mac.getByRole("link", { name: "Longhouse app" })).toHaveAttribute(
      "href",
      "https://github.com/cipher982/longhouse/releases/latest/download/Longhouse-macos-arm64.dmg",
    );
    expect(mac.getByText(window.location.origin)).toBeInTheDocument();
  });
});
