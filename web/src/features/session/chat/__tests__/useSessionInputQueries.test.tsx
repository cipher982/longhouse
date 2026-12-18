import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { renderHook, waitFor } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { QueuedInputSummary } from "@/shared/api/sessionChat";
import type { InputRow } from "@/shared/session/model/inputRows";
import type { PendingManagedLocalInput } from "../inputOutboxStorage";

const fetchSessionInput = vi.fn();
const fetchSessionLockStatus = vi.fn(async () => null);

vi.mock("@/shared/api/index", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/shared/api/index")>()),
  fetchSessionInput: (...args: unknown[]) => fetchSessionInput(...args),
  fetchSessionLockStatus: (...args: unknown[]) => fetchSessionLockStatus(...args),
}));

import { useSessionInputQueries } from "../useSessionInputQueries";

function receipt(clientRequestId: string, overrides: Partial<QueuedInputSummary> = {}): QueuedInputSummary {
  return {
    client_request_id: clientRequestId,
    text: `text ${clientRequestId}`,
    intent: "follow_up",
    status: "queued",
    created_at: "2026-12-16T10:00:00Z",
    ...overrides,
  };
}

function tailRow(input: QueuedInputSummary): InputRow {
  return { input, placement: "tail", after: 3 };
}

function pending(clientRequestId: string): PendingManagedLocalInput {
  return {
    text: "check the logs",
    clientRequestId,
    sentAt: "2026-12-16T10:00:00Z",
    intent: "auto",
    attachments: [],
    phase: "unknown",
  };
}

function options(
  inputRows: InputRow[],
  pendingManagedLocalInputs: PendingManagedLocalInput[] = [],
  overrides: Partial<Parameters<typeof useSessionInputQueries>[0]> = {},
) {
  return {
    sessionId: "session-1",
    ownsManagedInputs: true,
    isHelmSession: false,
    isSessionExecuting: false,
    windowActivity: "focused" as const,
    timelineItems: [],
    inputRows,
    pendingManagedLocalInputs,
    setPendingManagedLocalInputs: vi.fn(),
    postsInFlightRef: { current: new Set<string>() },
    autoRetryTimersRef: { current: new Map() },
    hostResumeRetryWaitersRef: { current: new Map() },
    setError: vi.fn(),
    ...overrides,
  };
}

function wrapperFor(client: QueryClient) {
  return ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  );
}

describe("useSessionInputQueries", () => {
  afterEach(() => {
    fetchSessionInput.mockReset();
    fetchSessionLockStatus.mockClear();
  });

  it("fetches /lock only for Helm sessions, not Console sessions", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const { rerender } = renderHook(
      ({ isHelmSession }) => useSessionInputQueries(options([], [], { isHelmSession })),
      {
        wrapper: wrapperFor(client),
        initialProps: { isHelmSession: false },
      },
    );

    await new Promise((r) => setTimeout(r, 25));
    expect(fetchSessionLockStatus).not.toHaveBeenCalled();

    rerender({ isHelmSession: true });
    await waitFor(() => expect(fetchSessionLockStatus).toHaveBeenCalledWith("session-1"));
  });

  it("reads a pending send's receipt by request id only until the projection carries its row", async () => {
    const own = receipt("web-own", { status: "delivering", intent: "auto" });
    fetchSessionInput.mockResolvedValue(own);
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const { result, rerender } = renderHook(({ rows }) => useSessionInputQueries(options(rows, [pending("web-own")])), {
      wrapper: wrapperFor(client),
      initialProps: { rows: [] as InputRow[] },
    });
    await waitFor(() => expect(result.current.exactReceipts.get("web-own")).toEqual(own));
    expect(fetchSessionInput).toHaveBeenCalledWith("session-1", "web-own");

    // The projection's row is the record from here: the page's own copy steps aside.
    rerender({ rows: [tailRow(own)] });
    expect(result.current.exactReceipts.has("web-own")).toBe(false);
    client.clear();
  });

  it("never reads a send the projection already carries", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const own = receipt("web-own", { status: "delivering", intent: "auto" });
    renderHook(() => useSessionInputQueries(options([tailRow(own)], [pending("web-own")])), {
      wrapper: wrapperFor(client),
    });
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(fetchSessionInput).not.toHaveBeenCalled();
    client.clear();
  });

  it("counts waiting follow-ups from the projection's input rows, never wakes", () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const four = ["a", "b", "c", "d"].map((id) => tailRow(receipt(id)));
    const { result, rerender } = renderHook(({ rows }) => useSessionInputQueries(options(rows)), {
      wrapper: wrapperFor(client),
      initialProps: { rows: [...four, tailRow(receipt("wake-1", { origin: "wake" }))] },
    });
    expect(result.current.followUpsFull).toBe(false);
    rerender({ rows: [...four, tailRow(receipt("e"))] });
    expect(result.current.followUpsFull).toBe(true);
    client.clear();
  });
});
