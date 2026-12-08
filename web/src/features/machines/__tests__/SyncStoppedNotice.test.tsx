import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { MachineSummary } from "@/shared/api/index";
import type * as ApiIndex from "@/shared/api/index";
import { TestRouter } from "@/shared/test/test-utils";
import SyncStoppedNotice from "../SyncStoppedNotice";

const api = vi.hoisted(() => ({ listMachineSummaries: vi.fn(), listMachines: vi.fn() }));

vi.mock("@/shared/api/index", async (importOriginal) => ({
  ...(await importOriginal<typeof ApiIndex>()),
  listMachineSummaries: api.listMachineSummaries,
  listMachines: api.listMachines,
}));

const HINT =
  "New sessions on wsl-box are not syncing. Start sync there: longhouse machine repair --repair-service, or keep longhouse-engine connect running where there is no systemd";

function machine(online: boolean) {
  return { device_id: "wsl-box", machine_name: "wsl-box", online, launch: { providers: [] } };
}

function stoppedSummary(): MachineSummary {
  return {
    machine: machine(false),
    activity: { sessions_started: 2 },
    sync: null,
    status: { tone: "attention", label: "Sync not running", hint: HINT, quiet: false },
  } as unknown as MachineSummary;
}

function renderNotice() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <TestRouter initialEntries={["/timeline"]}>
        <SyncStoppedNotice />
      </TestRouter>
    </QueryClientProvider>,
  );
}

describe("SyncStoppedNotice", () => {
  beforeEach(() => {
    api.listMachineSummaries.mockReset().mockResolvedValue({ machines: [stoppedSummary()], runtime_host_version: "0.1.95" });
    api.listMachines.mockReset();
  });

  it("tells the Timeline that sync stopped on a machine, with the command to start it", async () => {
    api.listMachines.mockResolvedValue({ machines: [machine(false)] });
    renderNotice();

    const notice = await screen.findByTestId("timeline-sync-stopped-wsl-box");
    expect(notice).toHaveTextContent(`${HINT}. Machine details`);
    expect(screen.getByRole("link", { name: "Machine details" })).toHaveAttribute("href", "/machines/wsl-box");
  });

  it("reads nothing more while a machine is connected", async () => {
    api.listMachines.mockResolvedValue({ machines: [machine(true)] });
    renderNotice();

    await vi.waitFor(() => expect(api.listMachines).toHaveBeenCalled());
    expect(api.listMachineSummaries).not.toHaveBeenCalled();
    expect(screen.queryByTestId("timeline-sync-stopped-wsl-box")).toBeNull();
  });
});
