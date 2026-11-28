import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { TestRouter } from "@/shared/test/test-utils";
import { SpeedReport } from "../SpeedPage";
import { SPEED_FIXTURE } from "./speedFixture";

describe("SpeedReport", () => {
  it("renders tiles, the waterfall, routes, exemplars, vitals and the catalog writer from one report", async () => {
    render(
      <TestRouter>
        <SpeedReport report={SPEED_FIXTURE} />
      </TestRouter>,
    );

    const failing = screen.getByTestId("speed-slo-state_push");
    expect(failing).toHaveClass("speed-tile--fail");
    expect(within(failing).getByText("310 ms")).toBeInTheDocument();
    expect(within(failing).getByText("Over target")).toBeInTheDocument();
    expect(screen.getByTestId("speed-slo-durable_ack")).toHaveTextContent("diagnostic");

    const waterfall = screen.getByTestId("speed-waterfall");
    expect(within(waterfall).getByText("Publish to push")).toBeInTheDocument();
    expect(within(waterfall).getByText("no data")).toBeInTheDocument();

    const routes = screen.getByTestId("speed-routes");
    const firstRoute = () => within(routes).getAllByRole("row")[1];
    expect(firstRoute()).toHaveTextContent("/api/health");
    await userEvent.click(screen.getByRole("button", { name: "By p95" }));
    expect(firstRoute()).toHaveTextContent("/api/timeline/sessions/{session_id}/workspace");
    expect(firstRoute()).toHaveTextContent("2.5%");

    const link = within(screen.getByTestId("speed-exemplars")).getAllByRole("link")[0];
    expect(link).toHaveAttribute("href", "/timeline/11111111-1111-4111-8111-111111111111");

    expect(screen.getByTestId("speed-vitals")).toHaveTextContent("LCP");
    expect(screen.getByTestId("speed-writer")).toHaveTextContent("1 of 128 (peak 17)");
    expect(screen.getByText(/Canary: healthy/)).toBeInTheDocument();
  });

  it("says so when the runtime keeps no ledger", () => {
    render(
      <TestRouter>
        <SpeedReport report={{ ...SPEED_FIXTURE, ledger: { available: false, minutes: 0 } }} />
      </TestRouter>,
    );
    expect(screen.getByRole("status")).toHaveTextContent("keeps no speed ledger");
  });
});
