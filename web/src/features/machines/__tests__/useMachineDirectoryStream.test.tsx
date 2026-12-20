import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { MachineDirectoryEntry, MachineDirectoryResponse } from "@/shared/api/index";
import type * as ApiIndex from "@/shared/api/index";
import { useMachineDirectory, useMachineDirectoryStream, useMachineSummaries } from "../useMachines";

const api = vi.hoisted(() => ({ listMachines: vi.fn(), listMachineSummaries: vi.fn() }));

vi.mock("@/shared/api/index", async (importOriginal) => ({
  ...(await importOriginal<typeof ApiIndex>()),
  listMachines: api.listMachines,
  listMachineSummaries: api.listMachineSummaries,
}));

class MockEventSource {
  static instances: MockEventSource[] = [];
  static readonly CLOSED = 2;
  readyState = 1;
  url: string;
  listeners = new Map<string, EventListener[]>();
  close = vi.fn();

  constructor(url: string) {
    this.url = url;
    MockEventSource.instances.push(this);
  }

  addEventListener(type: string, listener: EventListener) {
    this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener]);
  }

  emit(type: string, payload: unknown) {
    for (const listener of this.listeners.get(type) ?? []) {
      listener({ data: JSON.stringify(payload) } as MessageEvent);
    }
  }
}

function machine(online: boolean): MachineDirectoryEntry {
  return {
    device_id: "cinder",
    machine_name: "cinder",
    online,
    control_channel_status: online ? "connected" : "disconnected",
    launch: online
      ? { providers: [{ provider: "codex" }], default_provider: "codex", blocked_by: null, unavailable_providers: [] }
      : { providers: [], default_provider: null, blocked_by: "control_down", unavailable_providers: [] },
    status: online ? { tone: "live", label: "Ready", hint: null, quiet: false } : { tone: "off", label: "Offline", hint: null, quiet: false },
  } as MachineDirectoryEntry;
}

function directory(online: boolean): MachineDirectoryResponse {
  return { machines: [machine(online)] };
}

function Probe({ streaming }: { streaming: boolean }) {
  const { data } = useMachineDirectory();
  useMachineSummaries();
  useMachineDirectoryStream({ enabled: streaming });
  return <p>{data ? data.machines.map((entry) => `${entry.machine_name}: ${entry.online ? "online" : "offline"}`).join(", ") : "loading"}</p>;
}

function renderProbe() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const view = render(
    <QueryClientProvider client={client}>
      <Probe streaming />
    </QueryClientProvider>,
  );
  const rerender = (streaming: boolean) =>
    view.rerender(
      <QueryClientProvider client={client}>
        <Probe streaming={streaming} />
      </QueryClientProvider>,
    );
  return { client, rerender };
}

function machineStream(): MockEventSource {
  const stream = MockEventSource.instances.find((source) => source.url.includes("/timeline/machines/stream"));
  if (!stream) throw new Error("expected a machine directory stream");
  return stream;
}

describe("useMachineDirectoryStream", () => {
  beforeEach(() => {
    MockEventSource.instances = [];
    vi.stubGlobal("EventSource", MockEventSource as unknown as typeof EventSource);
    api.listMachines.mockReset();
    api.listMachines.mockResolvedValue(directory(false));
    api.listMachineSummaries.mockReset();
    api.listMachineSummaries.mockResolvedValue({ machines: [] });
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("writes a pushed directory into the shared cache without refetching it", async () => {
    renderProbe();
    expect(await screen.findByText("cinder: offline")).toBeTruthy();
    await waitFor(() => expect(api.listMachineSummaries).toHaveBeenCalledTimes(1));

    act(() => machineStream().emit("machines", directory(true)));

    expect(await screen.findByText("cinder: online")).toBeTruthy();
    expect(api.listMachines).toHaveBeenCalledTimes(1);
    // The Machines pages read summaries; a directory change refreshes them.
    await waitFor(() => expect(api.listMachineSummaries).toHaveBeenCalledTimes(2));
  });

  it("leaves summaries alone when the pushed directory matches the cache", async () => {
    renderProbe();
    expect(await screen.findByText("cinder: offline")).toBeTruthy();
    await waitFor(() => expect(api.listMachineSummaries).toHaveBeenCalledTimes(1));

    // Only last_seen_at moved (a heartbeat): the cache takes it, summaries stay.
    const heartbeat = directory(false);
    heartbeat.machines[0].last_seen_at = "2026-11-28T12:00:10Z";
    act(() => machineStream().emit("machines", heartbeat));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });

    expect(api.listMachineSummaries).toHaveBeenCalledTimes(1);
    expect(api.listMachines).toHaveBeenCalledTimes(1);
  });

  it("closes while disabled and reconnects for a fresh snapshot", async () => {
    const { rerender } = renderProbe();
    expect(await screen.findByText("cinder: offline")).toBeTruthy();
    const first = machineStream();

    rerender(false);
    expect(first.close).toHaveBeenCalled();

    rerender(true);
    const second = MockEventSource.instances.at(-1)!;
    expect(second).not.toBe(first);
    act(() => second.emit("machines", directory(true)));
    expect(await screen.findByText("cinder: online")).toBeTruthy();
    expect(api.listMachines).toHaveBeenCalledTimes(1);
  });

  it.each(["session_remove", "session_upsert"])("refreshes when the first event closes an existing session (%s)", async (event) => {
    renderProbe();
    await waitFor(() => expect(api.listMachineSummaries).toHaveBeenCalledTimes(1));
    const stream = MockEventSource.instances.find((source) => source.url.includes("/timeline/sessions/stream"));
    if (!stream) throw new Error("expected the session list stream");
    act(() => stream.emit(event, event === "session_remove" ? { thread_id: "s1" } : {
      session: { thread_id: "s1", head: { id: "s1", session_state: { working_set: "closed" } } },
    }));
    await waitFor(() => expect(api.listMachineSummaries).toHaveBeenCalledTimes(2), { timeout: 3000 });
  });

  it("refreshes summaries when a session enters or leaves Live now, not on other card changes", async () => {
    renderProbe();
    expect(await screen.findByText("cinder: offline")).toBeTruthy();
    await waitFor(() => expect(api.listMachineSummaries).toHaveBeenCalledTimes(1));
    const sessions = MockEventSource.instances.find((source) => source.url.includes("/timeline/sessions/stream"));
    if (!sessions) throw new Error("expected the session list stream");
    const card = (workingSet: string, activity: string) => ({
      session: { thread_id: "s1", head: { id: "s1", session_state: { working_set: workingSet, activity: { state: activity } } } },
    });

    act(() => sessions.emit("session_upsert", card("open", "executing")));
    await waitFor(() => expect(api.listMachineSummaries).toHaveBeenCalledTimes(2), { timeout: 3000 });

    // Same live state again (a transcript preview moved): no refresh.
    act(() => sessions.emit("session_upsert", card("open", "executing")));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 1200));
    });
    expect(api.listMachineSummaries).toHaveBeenCalledTimes(2);

    act(() => sessions.emit("session_remove", { thread_id: "s1" }));
    await waitFor(() => expect(api.listMachineSummaries).toHaveBeenCalledTimes(3), { timeout: 3000 });
    expect(api.listMachines).toHaveBeenCalledTimes(1);
  });
});
