/**
 * Search individual conversation turns.
 *
 * Returns small result cards first and fetches transcript context only when a
 * person opens one. Results link directly to the full session in Timeline.
 */

import { useState } from "react";
import { copySearchText } from "./copySearchText";
import "./recall-panel.css";
import { Link } from "react-router";
import { config } from "@/shared/lib/config";
import { useRecall, useRecallContext } from "@/shared/api/useAgentSessions";
import { useDebouncedValue } from "@/shared/hooks/useDebouncedValue";
import { plural } from "@/shared/lib/plural";
import type { RecallSearchResult, RecallExpandedTurn, RecallFilters } from "@/shared/api/agents";
import { Badge, Input, Spinner, EmptyState } from "@/shared/ui";

interface RecallPanelProps {
  /** Start with the timeline search, then let the two queries diverge. */
  initialQuery?: string;
  /** Pre-filter results to a specific project */
  project?: string;
  /** Pre-filter results to a specific provider */
  provider?: string;
}

function turnLabel(turn: RecallExpandedTurn) {
  // Neutral assistant label: recall spans Claude, Codex, Antigravity, OpenCode,
  // Provider-specific launch hints live in sessionWorkspace/interaction.ts,
  // so don't hardcode a single provider name.
  return turn.role === "user" ? "User" : turn.tool_name || "Assistant";
}

function turnText(turn: RecallExpandedTurn) {
  return turn.content_text + (turn.content_text_truncated ? " [truncated]" : "");
}

function ContextTurn({ turn }: { turn: RecallExpandedTurn }) {
  const roleLabel = turnLabel(turn);
  const roleClass = turn.role === "user" ? "recall-turn--user" : "recall-turn--assistant";
  const matchClass = turn.is_match ? "recall-turn--match" : "";

  return (
    <div className={`recall-turn ${roleClass} ${matchClass}`.trim()}>
      <span className="recall-turn-role">{roleLabel}</span>
      <span className="recall-turn-content">{turnText(turn)}</span>
      <button type="button" className="recall-card-open" aria-label={`Copy ${roleLabel} message`}
        onClick={() => copySearchText(turnText(turn))}>
        Copy
      </button>
    </div>
  );
}

function retrievalProvenance(result: RecallSearchResult): string {
  return result.matched_by.map((lane) => lane === "dense" ? "Semantic" : "Lexical").join(" + ");
}

function RecallCard({ result }: { result: RecallSearchResult }) {
  const [expanded, setExpanded] = useState(false);
  const context = useRecallContext(expanded ? result.ref : null);
  const turns = expanded && context.data?.ref === result.ref ? context.data.turns : [];
  const sessionLink = `/timeline/${result.session_id}`;
  const sourceTitle = [result.project || "Unknown project", result.provider].filter(Boolean).join(" · ");
  const matchedTurn = result.matched_tool_name || result.matched_role;
  const sourceLine = [
    result.started_at,
    matchedTurn,
    `${result.total_events} event${result.total_events === 1 ? "" : "s"}`,
    `Session ${result.session_id.slice(0, 8)}…`,
  ].filter(Boolean).join(" · ");

  return (
    <div
      className="recall-card"
      data-testid="recall-card"
    >
      <div className="recall-card-header">
        <Link
          to={sessionLink}
          className="recall-card-session-link"
          title="Open session"
          {...{ elementtiming: "longhouse-recall-card" }}
        >
          {sourceTitle}
        </Link>
        <Badge variant="neutral">{retrievalProvenance(result)}</Badge>
      </div>
      <div className="recall-card-meta">{sourceLine}</div>
      <div className="recall-card-context">
        {result.snippet ? (
          <div className="recall-card-evidence">{result.snippet}</div>
        ) : (
          <div className="recall-card-evidence recall-card-evidence--unavailable">
            Snippet unavailable: {result.snippet_unavailable_reason || "unknown"}
          </div>
        )}
        {expanded && context.isLoading && (
          <div className="recall-loading"><Spinner size="sm" /><span>Opening result…</span></div>
        )}
        {expanded && context.error && (
          <div className="recall-card-evidence recall-card-evidence--unavailable">Context unavailable.</div>
        )}
        {turns.length > 0 && (
          <div className="recall-turns" role="region" aria-label="Conversation context" tabIndex={0}>
            {turns.map((turn, index) => (
              <ContextTurn key={`${result.ref}-${index}`} turn={turn} />
            ))}
          </div>
        )}
      </div>
      <div className="recall-card-actions">
        <button
          type="button"
          className="recall-card-open"
          aria-expanded={expanded}
          onClick={() => setExpanded((value) => !value)}
        >
          {expanded ? "Hide context" : "Show context"}
        </button>
        {turns.length > 0 && (
          <button type="button" className="recall-card-open"
            onClick={() => copySearchText(turns.map((turn) => `${turnLabel(turn)}: ${turnText(turn)}`).join("\n\n"))}>
            Copy context
          </button>
        )}
        <Link
          to={sessionLink}
          className="recall-card-open"
        >
          Open session →
        </Link>
      </div>
    </div>
  );
}

export function RecallPanel({ project, provider, initialQuery = "" }: RecallPanelProps) {
  const [query, setQuery] = useState(initialQuery);
  const { embeddingsAvailable } = config;
  const [mode, setMode] = useState<"auto" | "lexical" | "semantic">("auto");
  const debouncedQuery = useDebouncedValue(query, 400);

  const filters: RecallFilters = {
    query: debouncedQuery,
    project: project || undefined,
    provider: provider || undefined,
    mode: embeddingsAvailable ? mode : "auto",
    // No explicit range: search all indexed history, matching the panel's
    // own "across all your sessions" copy below.
    max_results: 8,
  };

  const { data, isLoading, error } = useRecall(filters);
  const matches = data?.results ?? [];
  const total = data?.total ?? 0;
  const coverage = data?.coverage;
  const indexedSessions = coverage?.indexed_sessions;
  const expectedSessions = coverage?.expected_sessions;
  // Unknown counts hide progress, not the fact that the index is rebuilding.
  const isRebuilding = coverage?.complete === false;
  const rebuildProgress =
    isRebuilding && indexedSessions != null && expectedSessions != null
      ? `${indexedSessions} of ${plural(expectedSessions, "session")}`
      : null;
  const coverageSummary = isRebuilding
    ? `Search index rebuilding${rebuildProgress ? `: ${rebuildProgress} indexed` : ""}`
    : coverage?.complete
      ? "Index up to date"
      : null;

  return (
    <div className="recall-panel" data-testid="recall-panel">
      <div className="recall-panel-header">
        <h3 className="recall-panel-title">Recall</h3>
        <p className="recall-panel-description">Find a message, read the surrounding conversation and copy the parts you need.</p>
      </div>

      <div className="recall-panel-search">
        <Input
          type="search"
          placeholder="Search for a word or phrase"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          className="recall-search-input"
          data-testid="recall-search-input"
          aria-label="Recall search query"
        />
        {embeddingsAvailable && (
          <div className="recall-mode" role="group" aria-label="Recall retrieval mode">
            {(["auto", "semantic", "lexical"] as const).map((option) => (
              <button
                key={option}
                type="button"
                className={`recall-mode-option${mode === option ? " is-active" : ""}`}
                aria-pressed={mode === option}
                onClick={() => setMode(option)}
              >
                {option === "auto" ? "Best match" : option === "semantic" ? "By meaning" : "Exact words"}
              </button>
            ))}
          </div>
        )}
      </div>

      <div className="recall-panel-results">
        {isLoading && (
          <div className="recall-loading">
            <Spinner size="sm" />
            <span>Searching conversation history…</span>
          </div>
        )}

        {error && (
          <EmptyState
            variant="error"
            title="Recall unavailable"
            description="The search index is not ready yet. Try again in a few minutes."
          />
        )}

        {!isLoading && !error && debouncedQuery && matches.length === 0 && (
          <EmptyState
            title={
              isRebuilding
                ? rebuildProgress
                  ? `No matches yet. The search index is rebuilding (${rebuildProgress}).`
                  : "No matches yet. The search index is rebuilding."
                : "No matches found"
            }
            description={isRebuilding ? undefined : `No conversation turns matched "${debouncedQuery}".`}
          />
        )}

        {!isLoading && !error && !debouncedQuery && (
          <EmptyState
            title="Search your sessions"
            description="Type a query to find relevant conversation turns across all your sessions."
          />
        )}

        {!isLoading && matches.length > 0 && (
          <>
            <div className="recall-results-header" role="status">
              {total} match{total !== 1 ? "es" : ""}
              {project && ` in ${project}`}
              {coverageSummary && ` · ${coverageSummary}`}
            </div>
            <div className="recall-results-list" data-testid="recall-results">
              {matches.map((match) => (
                <RecallCard key={match.ref} result={match} />
              ))}
            </div>
          </>
        )}
      </div>
    </div>
  );
}
