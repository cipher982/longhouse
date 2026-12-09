import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useTimelineSessionStream } from "../useTimelineSessionStream";
import { pendingTimelineArrivalsForTest, resetTimelinePaintBeaconForTest } from "../timelinePaintBeacon";
import type { AgentSessionFilters, TimelineSessionCard, TimelineSessionsListResponse } from "@/shared/api/agents";

class MockEventSource {
  static instances: MockEventSource[] = [];

  url: string;
  options: EventSourceInit | undefined;
  close = vi.fn();

  constructor(url: string, options?: EventSourceInit) {
    this.url = url;
    this.options = options;
    MockEventSource.instances.push(this);
  }

  addEventListener = vi.fn();
}

function Harness({
  filters,
  options,
}: {
  filters: AgentSessionFilters;
  options: { enabled?: boolean; skipInitialReplay?: boolean; paintView?: "rail" | "timeline" };
}) {
  useTimelineSessionStream(filters, options);
  return null;
}

function renderStream(
  filters: AgentSessionFilters,
  options: { enabled?: boolean; skipInitialReplay?: boolean; paintView?: "rail" | "timeline" },
) {
  const queryClient = new QueryClient();
  return {
    queryClient,
    view: render(
      <QueryClientProvider client={queryClient}>
        <Harness filters={filters} options={options} />
      </QueryClientProvider>,
    ),
  };
}

describe("useTimelineSessionStream", () => {
  beforeEach(() => {
    MockEventSource.instances = [];
    vi.stubGlobal("EventSource", MockEventSource as unknown as typeof EventSource);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("does not reconnect when only the one-shot initial replay flag changes", () => {
    const filters = { project: "zerg", provider: "codex", days_back: 14, limit: 50 };
    const { queryClient, view } = renderStream(filters, { enabled: true, skipInitialReplay: true });

    expect(MockEventSource.instances).toHaveLength(1);
    expect(MockEventSource.instances[0].url).toContain("skip_initial_replay=true");

    view.rerender(
      <QueryClientProvider client={queryClient}>
        <Harness filters={filters} options={{ enabled: true, skipInitialReplay: false }} />
      </QueryClientProvider>,
    );

    expect(MockEventSource.instances).toHaveLength(1);
    expect(MockEventSource.instances[0].close).not.toHaveBeenCalled();
  });

  it("keeps older open sessions pinned above the history limit on SSE upserts", () => {
    const filters = { limit: 2 };
    const { queryClient } = renderStream(filters, { enabled: true });

    const makeCard = (id: string, anchor: string, open: boolean): TimelineSessionCard =>
      ({
        thread_id: id,
        head: {
          id,
          started_at: anchor,
          last_activity_at: anchor,
          ended_at: anchor,
          session_state: {
            working_set: open ? "open" : "history",
            unread: open,
            disposition: { state: "open", reason: null },
            activity: { state: "quiescent" },
            presentation: { primary: null, signal: "idle" },
          },
        },
      }) as unknown as TimelineSessionCard;

    queryClient.setQueryData<TimelineSessionsListResponse>(["agent-sessions", filters], {
      sessions: [
        makeCard("older-open", "2026-11-20T10:00:00Z", true),
        makeCard("recent-1", "2026-11-25T10:00:00Z", false),
      ],
      total: 2,
      has_real_sessions: true,
    });

    const source = MockEventSource.instances[0];
    const upsertCall = source.addEventListener.mock.calls.find(([name]) => name === "session_upsert");
    expect(upsertCall).toBeDefined();
    const handler = upsertCall![1] as (event: MessageEvent) => void;
    handler(
      new MessageEvent("session_upsert", {
        data: JSON.stringify({
          session: makeCard("recent-2", "2026-11-25T11:00:00Z", false),
          total: 3,
          has_real_sessions: true,
        }),
      }),
    );

    const updated = queryClient.getQueryData<TimelineSessionsListResponse>(["agent-sessions", filters]);
    expect(updated?.sessions.map((s) => s.thread_id)).toEqual(["older-open", "recent-2"]);
  });

  it("notes a paint arrival only for a frame that changed the cached list", () => {
    resetTimelinePaintBeaconForTest();
    const filters = { limit: 10 };
    const { queryClient } = renderStream(filters, { enabled: true, paintView: "rail" });
    const card = {
      thread_id: "t-1",
      head: { id: "s-1", started_at: "2026-11-25T10:00:00Z", last_activity_at: "2026-11-25T10:00:00Z", session_state: { working_set: "history", unread: false, disposition: { state: "open", reason: null } } },
    } as unknown as TimelineSessionCard;
    const upsert = MockEventSource.instances[0].addEventListener.mock.calls.find(([name]) => name === "session_upsert")![1] as (
      event: MessageEvent,
    ) => void;
    const send = (session: TimelineSessionCard) =>
      upsert(new MessageEvent("session_upsert", { data: JSON.stringify({ session, total: 1, has_real_sessions: true }) }));

    send(card); // nothing cached yet: the view shows nothing new
    expect(pendingTimelineArrivalsForTest("rail")).toBe(0);

    queryClient.setQueryData<TimelineSessionsListResponse>(["agent-sessions", filters], { sessions: [card], total: 1, has_real_sessions: true });
    send(card); // the same card again: structural sharing keeps the list, no commit will follow
    expect(pendingTimelineArrivalsForTest("rail")).toBe(0);

    send({ ...card, head: { ...card.head, last_activity_at: "2026-11-25T10:05:00Z" } } as TimelineSessionCard);
    expect(pendingTimelineArrivalsForTest("rail")).toBe(1);
    resetTimelinePaintBeaconForTest();
  });

  it("refuses older commit_seq upserts so timeline rows never step backwards", () => {
    const filters = { limit: 10 };
    const { queryClient } = renderStream(filters, { enabled: true });
    const newer = {
      thread_id: "t-1",
      head: {
        id: "s-1",
        started_at: "2026-11-25T10:00:00Z",
        last_activity_at: "2026-11-25T10:05:00Z",
        session_state: { commit_seq: 50, working_set: "open", unread: false, disposition: { state: "open", reason: null } },
      },
    } as unknown as TimelineSessionCard;
    const stale = {
      thread_id: "t-1",
      head: {
        id: "s-1",
        started_at: "2026-11-25T10:00:00Z",
        last_activity_at: "2026-11-25T10:01:00Z",
        session_state: { commit_seq: 42, working_set: "history", unread: false, disposition: { state: "open", reason: null } },
      },
    } as unknown as TimelineSessionCard;
    queryClient.setQueryData<TimelineSessionsListResponse>(["agent-sessions", filters], {
      sessions: [newer],
      total: 1,
      has_real_sessions: true,
    });
    const upsert = MockEventSource.instances[0].addEventListener.mock.calls.find(([name]) => name === "session_upsert")![1] as (
      event: MessageEvent,
    ) => void;
    upsert(new MessageEvent("session_upsert", { data: JSON.stringify({ session: stale, total: 1, has_real_sessions: true }) }));
    const held = queryClient.getQueryData<TimelineSessionsListResponse>(["agent-sessions", filters]);
    expect(held?.sessions[0].head.session_state?.commit_seq).toBe(50);
  });

  it("never shows fewer sessions in the total than rows: a frame without a total counts a row it adds or removes", () => {
    // A frame from a targeted read carries no total; the list kept its old one
    // and read "Showing 5 of 4 sessions" (2026-12-09).
    const filters = { limit: 50 };
    const { queryClient } = renderStream(filters, { enabled: true });
    const card = (id: string, anchor: string) =>
      ({
        thread_id: id,
        head: { id, started_at: anchor, last_activity_at: anchor, session_state: { working_set: "history", unread: false, disposition: { state: "open", reason: null } } },
      }) as unknown as TimelineSessionCard;
    queryClient.setQueryData<TimelineSessionsListResponse>(["agent-sessions", filters], {
      sessions: ["a", "b", "c", "d"].map((id, index) => card(id, `2026-12-09T10:0${index}:00Z`)),
      total: 4,
      has_real_sessions: true,
    });
    const listener = (name: string) =>
      MockEventSource.instances[0].addEventListener.mock.calls.find(([event]) => event === name)![1] as (event: MessageEvent) => void;
    const read = () => queryClient.getQueryData<TimelineSessionsListResponse>(["agent-sessions", filters])!;

    listener("session_upsert")(new MessageEvent("session_upsert", { data: JSON.stringify({ session: card("e", "2026-12-09T11:00:00Z") }) }));
    expect(read().sessions).toHaveLength(5);
    expect(read().total).toBe(5);

    // An update to a row the list already holds is not a new session.
    listener("session_upsert")(new MessageEvent("session_upsert", { data: JSON.stringify({ session: card("e", "2026-12-09T11:05:00Z") }) }));
    expect(read().total).toBe(5);

    listener("session_remove")(new MessageEvent("session_remove", { data: JSON.stringify({ thread_id: "a" }) }));
    expect(read().sessions).toHaveLength(4);
    expect(read().total).toBe(4);

    // A stale total from the server still never reads below the rows shown.
    listener("session_upsert")(new MessageEvent("session_upsert", { data: JSON.stringify({ session: card("f", "2026-12-09T12:00:00Z"), total: 4 }) }));
    expect(read().sessions).toHaveLength(5);
    expect(read().total).toBe(5);
  });
});
