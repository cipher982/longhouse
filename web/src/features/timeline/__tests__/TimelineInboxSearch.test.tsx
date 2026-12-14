import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { copyToClipboard } from "@/shared/lib/clipboard";
import { toast } from "react-hot-toast";
import { fireEvent, waitFor, render, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { describe, expect, it, vi } from "vitest";
import type { TimelineSessionCard } from "@/shared/api/agents";
import { makeSessionStateFacts } from "@/shared/test/sessionState";

vi.mock("@/shared/lib/clipboard", () => ({ copyToClipboard: vi.fn() }));

vi.mock("@/app/routeChunks", () => ({
  preloadSessionDetailPage: () => {},
  useIdlePreloadSessionDetailPage: () => {},
}));
vi.mock("@/features/session/rail/useSessionFollow", () => ({
  useSessionFollow: () => {},
}));

import { TimelineInbox } from "../TimelineInbox";

const NOW = Date.parse("2026-05-19T16:00:00Z");

function card(
  id: string,
  { minutesAgo, project, open = false }: { minutesAgo: number; project: string; open?: boolean },
): TimelineSessionCard {
  const at = new Date(NOW - minutesAgo * 60_000).toISOString();
  const facts = makeSessionStateFacts({ activity: open ? "thinking" : "quiescent", observedAt: at });
  return {
    thread_id: `thread-${id}`,
    head: {
      id,
      provider: "claude",
      project,
      device_id: "cinder",
      started_at: at,
      last_activity_at: at,
      timeline_title: `Session ${id}`,
      user_messages: 3,
      assistant_messages: 4,
      tool_calls: 9,
      session_state: facts,
    },
  } as unknown as TimelineSessionCard;
}

function renderInbox(sessions: TimelineSessionCard[], highlightQuery?: string) {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <MemoryRouter>
        <TimelineInbox
          sessions={sessions}
          onSessionClick={() => {}}
          relativeNowMs={NOW}
          highlightQuery={highlightQuery}
        />
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

describe("TimelineInbox search results", () => {
  // Server relevance order: an old match in one project ranks first, a live
  // session second, a recent match in another project third.
  const ranked = [
    card("best", { minutesAgo: 600, project: "alpha" }),
    card("live", { minutesAgo: 1, project: "beta", open: true }),
    card("weak", { minutesAgo: 5, project: "gamma" }),
  ];

  it("keeps the server's ranking instead of tiering results into Open and project groups", () => {
    renderInbox(ranked, "deploy");
    const results = screen.getByTestId("timeline-search-results");
    const ids = within(results)
      .getAllByTestId("session-row")
      .map((row) => row.getAttribute("data-session-id"));
    expect(ids).toEqual(["best", "live", "weak"]);
    expect(screen.queryByText("Open")).toBeNull();
    expect(screen.queryByText("History")).toBeNull();
  });

  it("copies only the excerpt or a deep link without navigating the row", async () => {
    const hit = card("sample", { minutesAgo: 10, project: "alpha" });
    Object.assign(hit.head, { match_snippet: "First\ndeploy now", match_event_id: 73, match_role: "assistant" });
    const success = vi.spyOn(toast, "success").mockReturnValue("");
    const error = vi.spyOn(toast, "error").mockReturnValue("");
    vi.mocked(copyToClipboard).mockResolvedValueOnce(true).mockResolvedValueOnce(false);
    renderInbox([hit, ranked[1]], "deploy");
    expect(screen.queryByText("Copy excerpt")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /Preview match/ }));
    expect(screen.getByText("alpha · claude · assistant")).toBeVisible();
    fireEvent.click(screen.getByText("Copy excerpt"));
    expect(copyToClipboard).toHaveBeenCalledWith("First\ndeploy now");
    await waitFor(() => expect(success).toHaveBeenCalledOnce());
    fireEvent.click(screen.getByText("Copy match link"));
    expect(copyToClipboard).toHaveBeenCalledWith(window.location.origin + "/timeline/sample?event_id=73");
    await waitFor(() => expect(error).toHaveBeenCalledOnce());
    fireEvent.click(screen.getByRole("button", { name: /Close preview/ }));
    expect(screen.queryByText("Copy excerpt")).toBeNull();
    vi.restoreAllMocks();
  });

  it("still tiers the plain timeline when nothing is being searched", () => {
    renderInbox(ranked);
    expect(screen.queryByTestId("timeline-search-results")).toBeNull();
    expect(screen.getByText("History")).toBeTruthy();
  });
});
