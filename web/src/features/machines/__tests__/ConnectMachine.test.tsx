import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { copyToClipboard } from "@/shared/lib/clipboard";
import { MemoryRouter } from "react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import ConnectMachine from "../ConnectMachine";

vi.mock("@/shared/lib/clipboard", () => ({ copyToClipboard: vi.fn() }));

describe("ConnectMachine", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.clearAllMocks();
  });

  it("offers just the workspace address on a phone, with installation details on demand", async () => {
    const user = userEvent.setup();
    vi.stubGlobal("matchMedia", () => ({ matches: true, addEventListener: vi.fn(), removeEventListener: vi.fn() }));
    vi.mocked(copyToClipboard).mockResolvedValue(true);
    render(<MemoryRouter><ConnectMachine /></MemoryRouter>);
    expect(screen.getByTestId("connect-machine-command")).not.toBeVisible();
    await user.click(screen.getByRole("button", { name: "Copy address" }));
    expect(copyToClipboard).toHaveBeenCalledWith(window.location.origin);
    expect(screen.getByText(/Open it in a browser on your computer/)).toBeVisible();
    await user.click(screen.getByText("Show computer setup instructions"));
    expect(screen.getByTestId("connect-machine-command")).toBeVisible();
  });

  it("shares only the origin and leaves copy available when sharing fails", async () => {
    const user = userEvent.setup();
    vi.stubGlobal("matchMedia", () => ({ matches: true, addEventListener: vi.fn(), removeEventListener: vi.fn() }));
    const share = vi.fn().mockRejectedValueOnce(new DOMException("Canceled", "AbortError")).mockRejectedValue(new Error());
    vi.stubGlobal("navigator", { ...navigator, share });
    const original = window.location.href;
    window.history.replaceState(null, "", "/timeline?code=private#private");
    try {
      render(<MemoryRouter><ConnectMachine /></MemoryRouter>);
      const button = screen.getByRole("button", { name: "Share setup link" });
      await user.click(button);
      expect(share).toHaveBeenCalledWith({ title: "Open Longhouse on your computer", url: window.location.origin });
      expect(screen.queryByText(/Sharing is unavailable/)).toBeNull();
      await user.click(button);
      expect(await screen.findByText(/Sharing is unavailable/)).toBeVisible();
      expect(screen.getByRole("button", { name: "Copy address" })).toBeEnabled();
    } finally {
      window.history.replaceState(null, "", original);
    }
  });

  it("keeps the Terminal command primary and offers the Mac app with this address", async () => {
    const user = userEvent.setup();
    render(
      <MemoryRouter>
        <ConnectMachine />
      </MemoryRouter>,
    );

    expect(screen.getByTestId("connect-machine-command")).toHaveTextContent(`LONGHOUSE_URL='${window.location.origin}'`);

    expect(screen.getByText(/enter 2 for new sessions only/i)).toHaveTextContent(/blank answer selects all history/);
    expect(screen.getByText(/without an interactive terminal/)).toBeInTheDocument();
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
    expect(mac.getByText(/let Longhouse control Terminal/)).toHaveTextContent(/run it yourself/);
    expect(mac.getByText(/enter 2 for new sessions only/i)).toHaveTextContent(/blank answer selects all history/);
    expect(mac.getByText(window.location.origin)).toBeInTheDocument();
  });
});
