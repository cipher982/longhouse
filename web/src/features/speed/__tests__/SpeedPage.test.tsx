import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { TestRouter } from "@/shared/test/test-utils";
import { SpeedReport } from "../SpeedPage";
import { SPEED_FIXTURE } from "./speedFixture";

describe("SpeedReport", () => {
  it("renders tiles, both paths, catalog load, grouped routes, exemplars, vitals and the writer from one report", async () => {
    render(
      <TestRouter>
        <SpeedReport report={SPEED_FIXTURE} />
      </TestRouter>,
    );

    const failing = screen.getByTestId("speed-slo-state_push");
    expect(failing).toHaveClass("speed-tile--fail");
    expect(within(failing).getByText("803 ms")).toBeInTheDocument();
    expect(within(failing).getByText("Over target")).toBeInTheDocument();
    expect(screen.getByTestId("speed-slo-durable_ack")).toHaveTextContent("diagnostic");

    const write = screen.getByTestId("speed-write-path");
    expect(within(write).getByText("Catalog writer exec")).toBeInTheDocument();
    expect(within(write).getByText("worst of 1 machine, last hour")).toBeInTheDocument();
    const read = screen.getByTestId("speed-read-path");
    expect(within(read).getByText("Timeline catalog read")).toBeInTheDocument();
    expect(within(read).getByText("Publish to push")).toBeInTheDocument();

    // The background load is on the page: the busiest catalog method first, the timeline read marked.
    expect(screen.getByTestId("speed-catalog-summary")).toHaveTextContent("35.8 s per minute");
    const rpcs = screen.getByTestId("speed-catalog-rpcs");
    expect(within(rpcs).getAllByRole("row")[1]).toHaveTextContent("storage.session.title.candidates.v2");
    expect(within(rpcs).getByText("timeline read")).toBeInTheDocument();
    expect(screen.getByTestId("speed-event-loop")).toHaveTextContent("214 stalls over 112 ms");

    const interactive = screen.getByTestId("speed-routes-interactive");
    const machine = screen.getByTestId("speed-routes-other");
    expect(within(interactive).queryByText(/agents\/sessions/)).toBeNull();
    const firstMachineRoute = () => within(machine).getAllByRole("row")[1];
    expect(firstMachineRoute()).toHaveTextContent("/api/agents/sessions/{session_id}/events");
    await userEvent.click(screen.getByRole("button", { name: "By p95" }));
    expect(firstMachineRoute()).toHaveTextContent("/api/agents/storage/v2/envelopes");

    const link = within(screen.getByTestId("speed-exemplars")).getAllByRole("link")[0];
    expect(link).toHaveAttribute("href", "/timeline/11111111-1111-4111-8111-111111111111");

    const lcp = within(screen.getByTestId("speed-vitals")).getByText("LCP").closest("tr")!;
    expect(lcp).toHaveTextContent("n 4");
    expect(screen.getByTestId("speed-writer")).toHaveTextContent("0 of 128 (peak 8)");
    expect(within(screen.getByTestId("speed-writer-labels")).getAllByRole("row")[1]).toHaveTextContent("apply_runtime_batch");
    expect(screen.getByText(/Canary: healthy/)).toBeInTheDocument();
  });

  it("says so when the runtime keeps no ledger", () => {
    render(
      <TestRouter>
        <SpeedReport report={{ ...SPEED_FIXTURE, ledger: { available: false, minutes: 0, window_minutes: 0 } }} />
      </TestRouter>,
    );
    expect(screen.getByRole("status")).toHaveTextContent("keeps no speed ledger");
  });
});
