import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { renderHook, waitFor } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

const fetchSessionInputs = vi.fn();

vi.mock("@/shared/api/index", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/shared/api/index")>()),
  fetchSessionInputs: (...args: unknown[]) => fetchSessionInputs(...args),
  fetchSessionInput: vi.fn(async () => []),
  fetchSessionLockStatus: vi.fn(async () => null),
}));

import { useSessionInputQueries } from "../useSessionInputQueries";

function options(isSessionExecuting: boolean) {
  return {
    sessionId: "session-1",
    ownsManagedInputs: true,
    isSessionExecuting,
    windowActivity: "focused" as const,
    timelineItems: [],
    pendingManagedLocalInputs: [],
    setPendingManagedLocalInputs: vi.fn(),
    postsInFlightRef: { current: new Set<string>() },
    autoRetryTimersRef: { current: new Map() },
    hostResumeRetryWaitersRef: { current: new Map() },
    setError: vi.fn(),
  };
}

describe("useSessionInputQueries", () => {
  afterEach(() => {
    fetchSessionInputs.mockReset();
  });

  // The real-reply proof of 2026-12-09: the page was open on an idle OMP
  // Console session when another client started a turn. Its receipt list was
  // read empty before that and never read again, and OMP writes a new
  // session's first turn only when it ends, so the prompt showed nowhere while
  // the reply streamed.
  it("reads the receipts again when another client's turn starts the session running", async () => {
    const running = {
      client_request_id: "phone-send",
      intent: "auto",
      status: "delivered",
      text: "PROOFSTART please answer at length",
      created_at: "2026-12-09T23:25:46Z",
      turn: { state: "active", is_fresh: true },
    };
    fetchSessionInputs.mockResolvedValueOnce([]).mockResolvedValue([running]);
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const wrapper = ({ children }: { children: ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { rerender } = renderHook(({ executing }) => useSessionInputQueries(options(executing)), {
      wrapper,
      initialProps: { executing: false },
    });
    await waitFor(() => expect(fetchSessionInputs).toHaveBeenCalledTimes(1));
    expect(client.getQueryData(["session-inputs", "session-1"])).toEqual([]);

    rerender({ executing: true });

    await waitFor(() => expect(client.getQueryData(["session-inputs", "session-1"])).toEqual([running]));
    client.clear();
  });
});
