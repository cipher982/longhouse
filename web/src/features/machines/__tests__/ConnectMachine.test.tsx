import { render, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { describe, expect, it } from "vitest";
import ConnectMachine from "../ConnectMachine";

describe("ConnectMachine", () => {
  it("keeps the Terminal command primary and offers the Mac app with this address", () => {
    render(
      <MemoryRouter>
        <ConnectMachine />
      </MemoryRouter>,
    );

    expect(screen.getByTestId("connect-machine-command")).toHaveTextContent(`LONGHOUSE_URL='${window.location.origin}'`);

    const mac = within(screen.getByTestId("connect-machine-mac-app"));
    expect(mac.getByText(/Apple silicon Mac with macOS 14 or later/)).toBeInTheDocument();
    expect(mac.getByRole("link", { name: "Longhouse app" })).toHaveAttribute(
      "href",
      "https://github.com/cipher982/longhouse/releases/latest/download/Longhouse-macos-arm64.dmg",
    );
    expect(mac.getByText(window.location.origin)).toBeInTheDocument();
  });
});
