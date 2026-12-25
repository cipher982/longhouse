/**
 * ⌘K session switcher: type to filter the
 * rail's recent sessions immediately and search full Longhouse history
 * (lexical + semantic hybrid) on the server, ↑/↓ to move, ↵ to open. The
 * preview reads the same workspace cache entry the session page uses, so a
 * session the rail has already warmed previews instantly; one it has not is
 * fetched once the highlight rests on it, not for every row an arrow key
 * passes over.
 */
import {
  Fragment,
  useEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import ReactMarkdown from "react-markdown";
import {
  FilePreviewSessionContext,
  MARKDOWN_INLINE_COMPONENTS,
  MARKDOWN_PLUGINS,
  markdownUrlTransform,
} from "../MarkdownBody";
import type {
  AgentSessionFilters,
  TimelineSessionCard,
} from "@/shared/api/agents";
import { useAgentSessions } from "@/shared/api/useAgentSessions";
import { heldTranscript, syncTranscript, transcriptQuery } from "@/shared/transcript/sync";
import type { TranscriptWindow } from "@/shared/transcript/window";
import { useDebouncedValue } from "@/shared/hooks/useDebouncedValue";
import { useEscapeKey } from "@/shared/hooks/useEscapeKey";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";
import { SearchIcon } from "@/shared/ui/icons";
import { RailDot } from "./RailDot";
import type { RailActiveSession, RailRow } from "./sessionRailContext";
import { cleanPromptPreview } from "@/shared/session/promptPreview";

const PREVIEW_CHARS = 600;
const SWITCHER_SEARCH_DEBOUNCE_MS = 250;
const SWITCHER_SEARCH_LIMIT = 20;

type SwitcherRow = RailRow & {
  fromArchiveSearch?: boolean;
  matchSnippet?: string | null;
};

const FENCE_LINE = /^\s*(```|~~~)/;

/** Cut long markdown at a paragraph, else a line, else a hard cut, and mark
 * the cut with "…". If the kept lines leave a code fence open (same fence
 * test as the transcript's truncateMarkdown), the cut moves back to before
 * that fence; when the fence is the first line, it is closed instead so the
 * preview keeps its text without rendering a runaway code block. */
export function trimPreviewMarkdown(text: string, max = PREVIEW_CHARS): string {
  if (text.length <= max) return text;
  const head = text.slice(0, max);
  const block = head.lastIndexOf("\n\n");
  const line = head.lastIndexOf("\n");
  const cut = block > max / 3 ? head.slice(0, block) : line > max / 3 ? head.slice(0, line) : head;
  const lines = cut.split("\n");
  let openFence = -1;
  lines.forEach((candidate, index) => {
    if (FENCE_LINE.test(candidate)) openFence = openFence === -1 ? index : -1;
  });
  if (openFence > 0) return `${lines.slice(0, openFence).join("\n").trimEnd()}…`;
  if (openFence === 0) return `${cut.trimEnd()}\n…\n${lines[0].trim().slice(0, 3)}`;
  return `${cut.trimEnd()}…`;
}

function PreviewMarkdown({ text }: { text: string }) {
  return (
    <ReactMarkdown
      remarkPlugins={MARKDOWN_PLUGINS}
      components={MARKDOWN_INLINE_COMPONENTS}
      urlTransform={markdownUrlTransform}
    >
      {text}
    </ReactMarkdown>
  );
}

/** Every whitespace-separated term must appear in the title, machine or provider. */
export function filterSwitcherRows<T extends Pick<RailActiveSession, "title" | "host" | "provider">>(
  rows: readonly T[],
  query: string,
): T[] {
  const terms = query.toLowerCase().split(/\s+/).filter(Boolean);
  if (terms.length === 0) return [...rows];
  return rows.filter((row) => {
    const haystack = [row.title, row.host, row.provider].filter(Boolean).join(" ").toLowerCase();
    return terms.every((term) => haystack.includes(term));
  });
}

/** The newest ask and the newest reply, from a cached workspace page, and
 * whether the ask came after the reply (it is still waiting for one). */
export function previewFromTranscript(transcript: TranscriptWindow | undefined) {
  const items = transcript?.rows.map((row) => row.item) ?? [];
  let ask: string | null = null;
  let reply: string | null = null;
  let askIsNewer = false;
  for (let index = items.length - 1; index >= 0 && (ask == null || reply == null); index -= 1) {
    const event = items[index].event;
    const text = event?.content_text?.trim();
    if (!event || !text || event.tool_name) continue;
    if (event.role === "assistant" && reply == null) reply = trimPreviewMarkdown(text);
    if (event.role === "user" && ask == null) {
      const typed = cleanPromptPreview(text);
      if (!typed) continue;
      ask = trimPreviewMarkdown(typed);
      askIsNewer = reply == null;
    }
  }
  return { ask, reply, askIsNewer };
}

/** The highlighted session's transcript: whatever the cache already holds at
 * once, and a fetch only after the highlight has rested for a moment. */
function useSwitcherPreview(sessionId: string) {
  const queryClient = useQueryClient();
  const settledId = useDebouncedValue(sessionId, 250);
  const options = transcriptQuery(queryClient, sessionId);
  const settled = settledId === sessionId;
  const query = useQuery({ ...options, enabled: settled });
  // What is held may be from the last time it was open.
  useEffect(() => {
    if (settled) syncTranscript(queryClient, sessionId).catch(() => undefined);
  }, [settled, sessionId, queryClient]);
  const cached = heldTranscript(queryClient, sessionId);
  return { data: query.data ?? cached, loading: !cached && query.data == null };
}

function SwitcherPreview({ row }: { row: SwitcherRow }) {
  const { data, loading } = useSwitcherPreview(row.id);
  const { ask, reply, askIsNewer } = previewFromTranscript(data);
  const snippet = row.matchSnippet?.trim() || null;
  const askBlock = ask ? (
    <div className="session-switcher__ask">
      <span>{askIsNewer ? "Newest ask, no reply yet" : "Last ask"}</span>
      <div className="session-switcher__md">
        <FilePreviewSessionContext.Provider value={row.id}>
          <PreviewMarkdown text={ask} />
        </FilePreviewSessionContext.Provider>
      </div>
    </div>
  ) : null;
  return (
    <div className="session-switcher__preview" data-testid="session-switcher-preview">
      <h3>{row.title}</h3>
      <div className="session-switcher__meta">
        {[row.provider, row.host, row.stateText].filter(Boolean).join(" · ")}
      </div>
      {snippet ? (
        <div className="session-switcher__match" data-testid="session-switcher-match">
          <span className="session-switcher__label">Match</span>
          <p>{snippet}</p>
        </div>
      ) : null}
      {askIsNewer ? askBlock : null}
      {reply ? (
        <>
          {askIsNewer ? <p className="session-switcher__label">Earlier reply</p> : null}
          <div className="session-switcher__reply session-switcher__md" data-testid="session-switcher-reply">
            <FilePreviewSessionContext.Provider value={row.id}>
              <PreviewMarkdown text={reply} />
            </FilePreviewSessionContext.Provider>
          </div>
        </>
      ) : loading ? (
        <p className="session-switcher__empty">Loading…</p>
      ) : askIsNewer ? null : (
        <p className="session-switcher__empty">No reply yet.</p>
      )}
      {askIsNewer ? null : askBlock}
    </div>
  );
}

export function SessionSwitcher({
  rows,
  activeSessionId,
  cardToRow,
  shortcutLabel,
  onOpen,
  onClose,
}: {
  rows: readonly RailRow[];
  activeSessionId: string | null;
  cardToRow: (card: TimelineSessionCard) => RailRow;
  shortcutLabel: string;
  onOpen: (sessionId: string) => void;
  onClose: () => void;
}) {
  const [query, setQuery] = useState("");
  const [highlight, setHighlight] = useState(0);
  const trimmedQuery = query.trim();
  const debouncedQuery = useDebouncedValue(trimmedQuery, SWITCHER_SEARCH_DEBOUNCE_MS);
  const searchFilters = useMemo<AgentSessionFilters>(
    () => ({
      query: debouncedQuery || undefined,
      limit: SWITCHER_SEARCH_LIMIT,
      sort: "relevance",
    }),
    [debouncedQuery],
  );
  const remoteSearch = useAgentSessions(searchFilters, {
    enabled: debouncedQuery.length > 0,
  });
  const remoteReady =
    trimmedQuery.length > 0 &&
    debouncedQuery === trimmedQuery &&
    !remoteSearch.isPlaceholderData;
  const searching =
    trimmedQuery.length > 0 &&
    (trimmedQuery !== debouncedQuery || remoteSearch.isFetching);

  const { localMatches, remoteMatches, matches } = useMemo(() => {
    const localBase = filterSwitcherRows(rows, query);
    if (!remoteReady || !remoteSearch.data?.sessions?.length) {
      return {
        localMatches: localBase as SwitcherRow[],
        remoteMatches: [] as SwitcherRow[],
        matches: localBase as SwitcherRow[],
      };
    }
    const snippetById = new Map<string, string>();
    for (const card of remoteSearch.data.sessions) {
      if (card.head.match_snippet) snippetById.set(card.head.id, card.head.match_snippet);
    }
    const localWithSnippets: SwitcherRow[] = localBase.map((row) => {
      const matchSnippet = snippetById.get(row.id);
      return matchSnippet ? { ...row, matchSnippet } : row;
    });
    const localIds = new Set(localWithSnippets.map((row) => row.id));
    const remoteOnly: SwitcherRow[] = [];
    for (const card of remoteSearch.data.sessions) {
      if (localIds.has(card.head.id)) continue;
      localIds.add(card.head.id);
      remoteOnly.push({
        ...cardToRow(card),
        fromArchiveSearch: true,
        matchSnippet: card.head.match_snippet ?? null,
      });
    }
    return {
      localMatches: localWithSnippets,
      remoteMatches: remoteOnly,
      matches: [...localWithSnippets, ...remoteOnly],
    };
  }, [rows, query, remoteReady, remoteSearch.data, cardToRow]);

  const selected = matches[Math.min(highlight, Math.max(0, matches.length - 1))] ?? null;
  const inputRef = useRef<HTMLInputElement>(null);
  useEscapeKey(onClose, true);

  // The keyboard selection never leaves the visible list.
  useEffect(() => {
    if (!selected) return;
    document.getElementById(`session-switcher-${selected.id}`)?.scrollIntoView?.({ block: "nearest" });
  }, [selected]);

  const onKeyDown = (event: ReactKeyboardEvent<HTMLInputElement>) => {
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const step = event.key === "ArrowDown" ? 1 : -1;
      setHighlight((index) => Math.min(Math.max(0, index + step), Math.max(0, matches.length - 1)));
    } else if (event.key === "Enter" && selected) {
      event.preventDefault();
      onOpen(selected.id);
    }
  };

  return (
    <div
      className="session-switcher__scrim"
      data-testid="session-switcher"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div
        className="session-switcher"
        role="dialog"
        aria-modal="true"
        aria-label="Switch session"
        onKeyDown={(event) => {
          // The filter field is the dialog's one stop; Tab never leaves it.
          if (event.key === "Tab") {
            event.preventDefault();
            inputRef.current?.focus();
          }
        }}
      >
        <label className="session-switcher__query">
          <SearchIcon width={15} height={15} />
          <input
            ref={inputRef}
            autoFocus
            value={query}
            placeholder="Search all sessions…"
            aria-label="Filter sessions"
            onChange={(event) => {
              setQuery(event.target.value);
              setHighlight(0);
            }}
            onKeyDown={onKeyDown}
            role="combobox"
            aria-expanded="true"
            aria-controls="session-switcher-list"
            aria-activedescendant={selected ? `session-switcher-${selected.id}` : undefined}
          />
          <span className="session-switcher__keys">↑↓ move · ↵ open · esc close · {shortcutLabel}</span>
        </label>
        <ol className="session-switcher__list" id="session-switcher-list" role="listbox">
          {matches.length === 0 ? (
            <li className="session-switcher__empty" role={searching || remoteSearch.isError ? "status" : undefined}>
              {searching
                ? "Searching all sessions…"
                : remoteSearch.isError
                  ? "Could not search older sessions."
                  : "No session matches."}
            </li>
          ) : null}
          {matches.map((row, index) => (
            <Fragment key={row.id}>
              {localMatches.length > 0 && remoteMatches.length > 0 && index === localMatches.length ? (
                <li className="session-switcher__section" role="presentation">
                  All sessions
                </li>
              ) : null}
              <li role="presentation">
                <button
                  type="button"
                  id={`session-switcher-${row.id}`}
                  role="option"
                  aria-selected={row.id === selected?.id}
                  className={`session-rail__row session-rail__row--switcher${row.id === selected?.id ? " is-active" : ""}`}
                  data-testid="session-switcher-row"
                  data-source={row.fromArchiveSearch ? "archive" : "rail"}
                  onMouseEnter={() => setHighlight(index)}
                  onClick={() => onOpen(row.id)}
                >
                  <span className="session-rail__glyph">
                    {row.provider ? <ProviderGlyph provider={row.provider} size={14} /> : null}
                  </span>
                  <span className="session-rail__title">{row.title}</span>
                  <span className="session-rail__host">{row.id === activeSessionId ? "open" : row.host}</span>
                  <span className="hearth-lamp session-rail__status" data-state={row.lamp}>
                    <RailDot state={row.lamp} />
                    <span className="hearth-lamp__label">{row.stateText}</span>
                  </span>
                </button>
              </li>
            </Fragment>
          ))}
          {matches.length > 0 && searching ? (
            <li className="session-switcher__status" role="status">
              Searching all sessions…
            </li>
          ) : null}
          {matches.length > 0 && !searching && remoteSearch.isError ? (
            <li className="session-switcher__status" role="status">
              Could not search older sessions.
            </li>
          ) : null}
        </ol>
        {selected ? <SwitcherPreview row={selected} /> : <div className="session-switcher__preview" />}
      </div>
    </div>
  );
}
