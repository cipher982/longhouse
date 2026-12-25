import { renderHook } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { agentSessionWorkspaceQueryOptions, useAgentSessionWorkspace } from "../useAgentSessions";

const apiMocks = vi.hoisted(() => ({
  fetchAgentSessions: vi.fn(),
  nudgeEventStreams: vi.fn(),
  fetchAgentSessionWorkspace: vi.fn(),
  fetchAgentFilters: vi.fn(),
  fetchRecall: vi.fn(),
  fetchRecallContext: vi.fn(),
}));

vi.mock("../index", () => apiMocks);

function makeWrapper(queryClient: QueryClient) {
  return function Wrapper({ children }: { children: ReactNode }) {
    return <QueryClientProvider client={queryClient}>{children}</QueryClientProvider>;
  };
}

describe("agentSessionWorkspaceQueryOptions", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("lands a timeline hover prefetch in the entry the session page reads", async () => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const workspace = { session: { id: "session-1" } };
    apiMocks.fetchAgentSessionWorkspace.mockResolvedValue(workspace);

    // SessionsPage prefetches with the same options the session page reads.
    await queryClient.prefetchQuery(agentSessionWorkspaceQueryOptions("session-1"));
    const { result } = renderHook(() => useAgentSessionWorkspace("session-1"), { wrapper: makeWrapper(queryClient) });

    expect(result.current.data).toBe(workspace);
    expect(apiMocks.fetchAgentSessionWorkspace).toHaveBeenCalledTimes(1);
  });
});
