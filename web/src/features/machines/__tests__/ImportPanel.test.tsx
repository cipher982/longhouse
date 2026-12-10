import { render, screen, within } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { ImportStatusResponse, MachineImportStatus } from "@/shared/api/index";
import ImportPanel from "../ImportPanel";

const api = vi.hoisted(() => ({ getImportStatus: vi.fn() }));
vi.mock("@/shared/api/index", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/shared/api/index")>()),
  getImportStatus: api.getImportStatus,
}));

const GB = 1024 ** 3;

function machine(overrides: Partial<MachineImportStatus> = {}): MachineImportStatus {
  return {
    device_id: "cinder",
    machine_name: "cinder",
    state: "running",
    sessions_found: 25_000,
    sessions_shipped: 5_800,
    bytes_total: 8.5 * GB,
    bytes_shipped: 2 * GB,
    bytes_remaining: 6.5 * GB,
    percent: 23.5,
    rate_bytes_per_second: 10 * 1024 ** 2,
    eta_seconds: 3 * 3600,
    last_error: null,
    last_seen_at: new Date().toISOString(),
    report_age_seconds: 20,
    ...overrides,
  };
}

function status(machines: MachineImportStatus[], overrides: Partial<ImportStatusResponse> = {}): ImportStatusResponse {
  return {
    generated_at: new Date().toISOString(),
    active: machines.some((item) => item.state !== "current"),
    machines,
    indexing: { indexed_sessions: 4_000, lagging_sessions: 1_800, complete: false, paused: false },
    ...overrides,
  };
}

function renderPanel(variant: "page" | "inline" = "page") {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <ImportPanel variant={variant} />
    </QueryClientProvider>,
  );
}

describe("ImportPanel", () => {
  beforeEach(() => api.getImportStatus.mockReset());

  it("points a first import on the timeline at the iPhone app, and not the Machines page", async () => {
    api.getImportStatus.mockResolvedValue(status([machine()]));
    const { unmount } = renderPanel("inline");
    const line = await screen.findByTestId("import-phone-app");
    expect(within(line).getByRole("link", { name: "iPhone app" })).toHaveAttribute("href", expect.stringContaining("testflight.apple.com/join/"));
    unmount();
    renderPanel("page");
    await screen.findByTestId("import-panel");
    expect(screen.queryByTestId("import-phone-app")).not.toBeInTheDocument();
  });

  it("says search indexing is paused when the workspace is nearly out of storage", async () => {
    api.getImportStatus.mockResolvedValue(
      status([machine()], { indexing: { indexed_sessions: 4_000, lagging_sessions: 1_800, complete: false, paused: true } }),
    );
    renderPanel();
    expect(await screen.findByText(/Search indexing is paused because this workspace is nearly out of storage/)).toBeInTheDocument();
    expect(screen.queryByText(/Search is catching up/)).not.toBeInTheDocument();
  });

  it("shows sessions found and shipped, bytes left, the time left and search catching up", async () => {
    api.getImportStatus.mockResolvedValue(status([machine()]));
    renderPanel();
    const row = await screen.findByTestId("import-machine-cinder");
    expect(within(row).getByText("5,800 of 25,000 sessions")).toBeInTheDocument();
    expect(within(row).getByText("6.5 GB to go · about 3 hours left")).toBeInTheDocument();
    expect(within(row).getByRole("progressbar", { name: "Import from cinder" })).toHaveAttribute("aria-valuenow", "23.5");
    expect(screen.getByText("Search is catching up: 4,000 of 5,800 sessions searchable.")).toBeInTheDocument();
    expect(screen.getByText(/newest sessions are already here/)).toBeInTheDocument();
  });

  it("says a sleeping laptop will resume, instead of looking stuck", async () => {
    api.getImportStatus.mockResolvedValue(
      status([machine({ state: "waiting_for_machine", eta_seconds: null, rate_bytes_per_second: null, last_seen_at: new Date(Date.now() - 3 * 3600_000).toISOString() })]),
    );
    renderPanel();
    const row = await screen.findByTestId("import-machine-cinder");
    expect(row).toHaveAttribute("data-state", "waiting_for_machine");
    expect(row).toHaveTextContent("cinder is asleep or offline. The import picks up where it stopped when it is back. Last heard from 3 hours ago.");
    expect(row).not.toHaveTextContent("left");
  });

  it("says sync is not running on the server's own machine instead of calling it asleep", async () => {
    api.getImportStatus.mockResolvedValue(
      status([
        machine({
          state: "waiting_for_machine",
          last_error: "sync_not_running",
          eta_seconds: null,
          rate_bytes_per_second: null,
          last_seen_at: new Date(Date.now() - 3 * 60_000).toISOString(),
        }),
      ]),
    );
    renderPanel();
    const row = await screen.findByTestId("import-machine-cinder");
    expect(row).toHaveTextContent(
      "Sync is not running on cinder. The import picks up where it stopped once the Machine Agent runs again. Last heard from 3 minutes ago.",
    );
    expect(row).not.toHaveTextContent("asleep");
  });

  it("estimates quietly until a rate is known", async () => {
    api.getImportStatus.mockResolvedValue(status([machine({ eta_seconds: null, rate_bytes_per_second: null })]));
    renderPanel();
    expect(await screen.findByText("6.5 GB to go · Estimating the time left")).toBeInTheDocument();
  });

  it("names a blocked file and its reason", async () => {
    api.getImportStatus.mockResolvedValue(status([machine({ state: "blocked", last_error: "source_unreadable" })]));
    renderPanel();
    expect(await screen.findByText("A history file on cinder could not be read. (source_unreadable)")).toBeInTheDocument();
  });

  it("says the server is older than the engine instead of blaming a file", async () => {
    api.getImportStatus.mockResolvedValue(status([machine({ state: "blocked", last_error: "server_older_than_engine" })]));
    renderPanel();
    expect(
      await screen.findByText(
        "This Longhouse server is older than the Longhouse on cinder, so it refused the uploads. The import resumes once the server is updated.",
      ),
    ).toBeInTheDocument();
  });

  it("renders nothing once every machine is current", async () => {
    api.getImportStatus.mockResolvedValue(status([machine({ state: "current", percent: 100 })], { active: false }));
    const { container } = renderPanel();
    await vi.waitFor(() => expect(api.getImportStatus).toHaveBeenCalled());
    expect(container).toBeEmptyDOMElement();
  });

  it("says older history stays on the machine once the import budget is spent", async () => {
    api.getImportStatus.mockResolvedValue(
      status([machine({ state: "limit_reached", bytes_remaining: 9 * GB, rate_bytes_per_second: null, eta_seconds: null })]),
    );
    renderPanel();
    const row = await screen.findByTestId("import-machine-cinder");
    expect(within(row).getByText(/The other 9\.0 GB of older history stays on cinder/)).toBeTruthy();
    expect(screen.getByText("Your newest history is imported")).toBeTruthy();
    expect(screen.queryByText(/left/)).toBeNull();
  });

  it("stays out of the timeline once the import budget is spent", async () => {
    api.getImportStatus.mockResolvedValue(status([machine({ state: "limit_reached", bytes_remaining: 9 * GB })]));
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(
      <QueryClientProvider client={client}>
        <ImportPanel variant="inline" />
      </QueryClientProvider>,
    );
    await vi.waitFor(() => expect(api.getImportStatus).toHaveBeenCalled());
    expect(screen.queryByTestId("import-panel")).toBeNull();
  });

  it("says Finishing up instead of 0 B to go and never renders shipped above found", async () => {
    api.getImportStatus.mockResolvedValue(
      status([
        machine({
          sessions_found: 10_443,
          sessions_shipped: 20_463,
          bytes_remaining: 0,
          percent: 99.9,
          eta_seconds: null,
          rate_bytes_per_second: null,
        }),
      ]),
    );
    renderPanel();
    const row = await screen.findByTestId("import-machine-cinder");
    expect(within(row).getByText("10,443 of 10,443 sessions")).toBeInTheDocument();
    expect(within(row).getByText("Finishing up")).toBeInTheDocument();
    expect(row).not.toHaveTextContent("0 B to go");
    expect(row).not.toHaveTextContent("Estimating");
  });

  it("keeps the timeline quiet during tiny live-turn tail chatter on an already-synced machine", async () => {
    api.getImportStatus.mockResolvedValue(
      status([
        machine({
          device_id: "cube-ws",
          machine_name: "cube-ws",
          bytes_shipped: 1.7 * GB,
          bytes_total: 1.7 * GB + 84_000,
          bytes_remaining: 84_000,
          percent: 99.9,
          eta_seconds: null,
          rate_bytes_per_second: null,
        }),
      ]),
    );
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(
      <QueryClientProvider client={client}>
        <ImportPanel variant="inline" />
      </QueryClientProvider>,
    );
    await vi.waitFor(() => expect(api.getImportStatus).toHaveBeenCalled());
    expect(screen.queryByTestId("import-panel")).toBeNull();
  });
});
