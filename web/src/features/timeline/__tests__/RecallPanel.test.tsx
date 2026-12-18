import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { copyToClipboard } from "@/shared/lib/clipboard";
import { RecallPanel } from "../RecallPanel";

vi.mock("@/shared/lib/clipboard", () => ({ copyToClipboard: vi.fn(async () => true) }));

const hookMocks = vi.hoisted(() => ({
  embeddingsAvailable: true,
  useRecall: vi.fn(),
  useRecallContext: vi.fn(),
  useDebouncedValue: vi.fn(),
}));

vi.mock("@/shared/lib/config", () => ({ config: hookMocks }));

vi.mock("@/shared/api/useAgentSessions", () => ({
  useRecall: hookMocks.useRecall,
  useRecallContext: hookMocks.useRecallContext,
}));

vi.mock("@/shared/hooks/useDebouncedValue", () => ({
  useDebouncedValue: hookMocks.useDebouncedValue,
}));

describe("RecallPanel", () => {
  beforeEach(() => {
    hookMocks.embeddingsAvailable = true;
    hookMocks.useDebouncedValue.mockReturnValue("migration");
    hookMocks.useRecallContext.mockImplementation((ref: string | null) => ({
      data: ref ? {
        ref,
        session_id: "11111111-1111-4111-8111-111111111111",
        turns: [{ role: "assistant", content_text: "The full migration context.", is_match: true }],
        total_events: 42,
        content_byte_budget: 6000,
        content_bytes_returned: 27,
        max_content_bytes_applied: 1200,
        evidence_status: "complete",
        evidence_reason: null,
      } : undefined,
      isLoading: false,
      error: null,
    }));
    hookMocks.useRecall.mockReturnValue({
      data: {
        total: 1,
        lanes: ["lexical", "dense"],
        degraded: [],
        coverage: {
          complete: true,
          lagging_sessions: 0,
          unpublished_sessions: 0,
          oldest_lag_seconds: null,
        },
        results: [
          {
            ref: `rr1_${"A".repeat(55)}`,
            session_id: "11111111-1111-4111-8111-111111111111",
            project: "longhouse",
            provider: "codex",
            started_at: "2026-08-02T00:00:00Z",
            snippet: "The migration completed successfully.",
            snippet_unavailable_reason: null,
            matched_by: ["lexical", "dense"],
          },
        ],
      },
      isLoading: false,
      error: null,
    });
  });

  it("starts with the timeline query and keeps independent edits", async () => {
    const user = userEvent.setup();
    const panel = (query: string) => <MemoryRouter><RecallPanel initialQuery={query} /></MemoryRouter>;
    const { rerender } = render(panel("migration"));
    const input = screen.getByTestId("recall-search-input");
    expect(input).toHaveValue("migration");
    await user.type(input, " error");
    rerender(panel("new search"));
    expect(input).toHaveValue("migration error");
  });

  it("renders compact source cards without fetching context", () => {
    render(
      <MemoryRouter>
        <RecallPanel />
      </MemoryRouter>,
    );

    expect(screen.getByText("Lexical + Semantic")).toBeInTheDocument();
    expect(screen.getByText("longhouse · codex")).toBeInTheDocument();
    expect(screen.getByText("The migration completed successfully.")).toBeInTheDocument();
    expect(screen.getByText(/Index up to date/)).toBeInTheDocument();
    expect(hookMocks.useRecallContext).toHaveBeenCalledWith(null);
    expect(screen.queryByText("The full migration context.")).not.toBeInTheDocument();
  });

  it("copies only expanded turns with their roles and marks incomplete text", async () => {
    hookMocks.useRecallContext.mockImplementation((ref) => ({
      data: { ref, turns: [
        { role: "user", content_text: "Did it work?" },
        { role: "assistant", tool_name: "Shell", content_text: "first\nsecond", content_text_truncated: true },
      ] },
    }));
    const user = userEvent.setup();
    render(<MemoryRouter><RecallPanel /></MemoryRouter>);
    expect(screen.queryByText("Copy context")).toBeNull();
    await user.click(screen.getByText("Show context"));
    expect(screen.getByText(/truncated/)).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Copy Shell message" }));
    expect(copyToClipboard).toHaveBeenLastCalledWith("first\nsecond [truncated]");
    await user.click(screen.getByText("Copy context"));
    expect(copyToClipboard).toHaveBeenCalledWith("User: Did it work?\n\nShell: first\nsecond [truncated]");
    await user.click(screen.getByText("Hide context"));
    expect(screen.queryByText("Copy context")).toBeNull();
  });

  it("shows lexical rebuild coverage for recall hits", () => {
    const current = hookMocks.useRecall();
    hookMocks.useRecall.mockReturnValue({
      ...current,
      data: {
        ...current.data,
        coverage: {
          ...current.data.coverage,
          complete: false,
          lagging_sessions: 1,
          indexed_sessions: 8,
          expected_sessions: 9,
          oldest_lag_seconds: 1,
        },
      },
    });

    render(
      <MemoryRouter>
        <RecallPanel />
      </MemoryRouter>,
    );

    expect(screen.getByRole("status")).toHaveTextContent("Search index rebuilding: 8 of 9 sessions indexed");
    expect(screen.queryByText(/Index up to date/)).not.toBeInTheDocument();
  });

  it("shows lexical rebuild coverage for recall misses and hides it when complete", () => {
    const current = hookMocks.useRecall();
    hookMocks.useRecall.mockReturnValue({
      ...current,
      data: {
        ...current.data,
        total: 0,
        results: [],
        coverage: {
          ...current.data.coverage,
          complete: false,
          lagging_sessions: 2,
          indexed_sessions: 8,
          expected_sessions: 10,
          oldest_lag_seconds: 1,
        },
      },
    });

    const { unmount } = render(
      <MemoryRouter>
        <RecallPanel />
      </MemoryRouter>,
    );
    expect(screen.getByText("No matches yet. The search index is rebuilding (8 of 10 sessions).")).toBeInTheDocument();
    unmount();

    hookMocks.useRecall.mockReturnValue({
      ...current,
      data: {
        ...current.data,
        coverage: {
          ...current.data.coverage,
          complete: true,
          lagging_sessions: 0,
          indexed_sessions: 10,
          expected_sessions: 10,
          oldest_lag_seconds: null,
        },
      },
    });
    render(
      <MemoryRouter>
        <RecallPanel />
      </MemoryRouter>,
    );
    expect(screen.queryByText(/Search index rebuilding:/)).not.toBeInTheDocument();
  });

  it.each([
    { unknown: "indexed", counts: { indexed_sessions: null, expected_sessions: 9 } },
    { unknown: "expected", counts: { indexed_sessions: 8, expected_sessions: null } },
    { unknown: "both", counts: { indexed_sessions: null, expected_sessions: null } },
  ])("keeps the rebuilding status when the $unknown count is unknown", ({ counts }) => {
    const current = hookMocks.useRecall();
    const rebuilding = {
      ...current.data.coverage,
      complete: false,
      lagging_sessions: 1,
      oldest_lag_seconds: 1,
      ...counts,
    };
    hookMocks.useRecall.mockReturnValue({
      ...current,
      data: { ...current.data, coverage: rebuilding },
    });

    const { unmount } = render(
      <MemoryRouter>
        <RecallPanel />
      </MemoryRouter>,
    );
    expect(screen.getByRole("status")).toHaveTextContent(/1 match.*Search index rebuilding/);
    expect(screen.getByTestId("recall-panel")).not.toHaveTextContent(/null| of \d+ sessions? indexed/);
    unmount();

    hookMocks.useRecall.mockReturnValue({
      ...current,
      data: { ...current.data, total: 0, results: [], coverage: rebuilding },
    });
    render(
      <MemoryRouter>
        <RecallPanel />
      </MemoryRouter>,
    );
    expect(screen.getByText("No matches yet. The search index is rebuilding.")).toBeInTheDocument();
    expect(screen.queryByText("No matches found")).not.toBeInTheDocument();
    expect(screen.getByTestId("recall-panel")).not.toHaveTextContent(/null| of \d+ sessions?/);
  });

  it("opens context for only the selected result", async () => {
    const user = userEvent.setup();
    render(
      <MemoryRouter>
        <RecallPanel />
      </MemoryRouter>,
    );

    await user.click(screen.getByRole("button", { name: "Show context" }));

    expect(hookMocks.useRecallContext).toHaveBeenLastCalledWith(`rr1_${"A".repeat(55)}`);
    expect(screen.getByText("The full migration context.")).toBeInTheDocument();
  });

  it("keeps search available without offering disabled modes", () => {
    hookMocks.embeddingsAvailable = false;
    hookMocks.useRecall.mockReturnValue({ data: undefined, isLoading: false });
    render(<MemoryRouter><RecallPanel /></MemoryRouter>);
    expect(screen.getByTestId("recall-search-input")).toBeInTheDocument();
    expect(screen.queryByRole("group", { name: "Recall retrieval mode" })).toBeNull();
    expect(hookMocks.useRecall).toHaveBeenLastCalledWith(expect.objectContaining({ mode: "auto" }));
  });

  it("requests only the explicitly selected retrieval mode", async () => {
    const user = userEvent.setup();
    render(
      <MemoryRouter>
        <RecallPanel />
      </MemoryRouter>,
    );

    expect(hookMocks.useRecall).toHaveBeenLastCalledWith(expect.objectContaining({ mode: "auto" }));
    await user.click(screen.getByRole("button", { name: "Exact words" }));

    expect(hookMocks.useRecall).toHaveBeenLastCalledWith(expect.objectContaining({ mode: "lexical" }));
  });
});
