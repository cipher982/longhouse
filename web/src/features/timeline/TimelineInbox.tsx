/**
 * TimelineInbox — two-section inbox-style timeline render.
 *
 * Two tiers: Open (attached Helm/Shadow terminals, active work, and Console
 * sessions not yet marked Done) and History (everything else, grouped by
 * project). Unread Console results stay in place inside Open with an inline
 * email-style indicator (bold title + dot).
 *
 * Drag-and-drop runs in a single DndContext:
 *   - Reorder rows within Open (shelf:<threadId>)
 *   - Drag a settled Open Console row onto the History drop zone to mark Done
 *   - Reorder project groups and rows within History
 */

import { useCallback, useEffect, useId, useMemo, useState } from "react";
import {
  DndContext,
  PointerSensor,
  useDroppable,
  useSensor,
  useSensors,
  closestCenter,
  type DragEndEvent,
  type DragStartEvent,
} from "@dnd-kit/core";
import {
  SortableContext,
  arrayMove,
  useSortable,
  verticalListSortingStrategy,
} from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { useIdlePreloadSessionDetailPage } from "@/app/routeChunks";
import { useSessionFollow } from "@/features/session/rail/useSessionFollow";

import { type TimelineSessionCard } from "@/shared/api/agents";
import { buildInboxLayout, canMarkSessionDone, type InboxRepoGroup } from "./timelineInboxModel";
import {
  applyOrder,
  readInboxOrder,
  writeInboxOrder,
  type InboxOrderState,
} from "./inboxOrder";
import { SearchHit } from "./SearchHit";
import { SessionRow } from "./SessionRow";
import { useMarkSessionDone } from "./useMarkSessionDone";
import { HearthProvider } from "@/shared/instruments/hearth/Hearth";
import { isSessionClosed } from "@/shared/session/sessionRuntime";

const POINTER_ACTIVATION_DISTANCE = 5;
const HISTORY_DROP_ID = "history-drop";

export interface TimelineInboxProps {
  sessions: TimelineSessionCard[];
  onSessionClick: (thread: TimelineSessionCard) => void;
  onSessionPrefetch?: (thread: TimelineSessionCard) => void;
  allowHoverPrefetch?: () => boolean;
  relativeNowMs: number;
  highlightQuery?: string;
  revalidating?: boolean;
}

export function TimelineInbox({
  sessions,
  onSessionClick,
  onSessionPrefetch,
  allowHoverPrefetch,
  relativeNowMs,
  highlightQuery,
  revalidating = false,
}: TimelineInboxProps) {
  const inboxId = useId();
  const openHeadingId = `${inboxId}-open-heading`;
  const historyHeadingId = `${inboxId}-history-heading`;
  const [order, setOrder] = useState<InboxOrderState>(() => readInboxOrder());
  const [activeDragId, setActiveDragId] = useState<string | null>(null);
  const { markDone } = useMarkSessionDone();

  useEffect(() => {
    writeInboxOrder(order);
  }, [order]);

  const layout = useMemo(
    () => buildInboxLayout(sessions, order, relativeNowMs),
    [sessions, order, relativeNowMs],
  );

  // A first click lands on one of the first rows. Keep their transcripts
  // current in the background (same follower and guards as the session
  // rail), and preload the session page's code, so that click paints the
  // session as it is now, from cache.
  const followedSessionIds = useMemo(
    () => [...layout.shelf, ...layout.history.flatMap((group) => group.sessions)].map((card) => card.head.id),
    [layout],
  );
  // Search results replace the list in place; keep following the list.
  const searching = (highlightQuery ?? "").trim().length > 0;
  useSessionFollow(followedSessionIds, null, { hold: searching });
  useIdlePreloadSessionDetailPage();

  const moveShelf = useCallback(
    (from: number, to: number) => {
      if (from === to) return;
      const visibleIds = layout.shelf.map((s) => s.thread_id);
      const reorderedVisible = arrayMove(visibleIds, from, to);
      setOrder((prev) => ({
        ...prev,
        shelfOrder: applyOrder(
          prev.shelfOrder.length ? prev.shelfOrder : visibleIds,
          reorderedVisible,
        ),
      }));
    },
    [layout.shelf],
  );

  const moveRepo = useCallback(
    (from: number, to: number) => {
      if (from === to) return;
      const fromGroup = layout.history[from];
      const toGroup = layout.history[to];
      // Automation groups are pinned below project history and are not
      // reorderable. A project can still move among the other project groups.
      if (!fromGroup || !toGroup || fromGroup.kind === "automation" || toGroup.kind === "automation") {
        return;
      }
      const visibleRepos = layout.history.map((g) => g.repo);
      const reorderedVisible = arrayMove(visibleRepos, from, to);
      setOrder((prev) => ({
        ...prev,
        repoOrder: applyOrder(prev.repoOrder.length ? prev.repoOrder : visibleRepos, reorderedVisible),
      }));
    },
    [layout.history],
  );

  const moveSession = useCallback(
    (repo: string, from: number, to: number) => {
      if (from === to) return;
      const repoGroup = layout.history.find((g) => g.repo === repo);
      if (!repoGroup) return;
      const visibleIds = repoGroup.sessions.map((s) => s.thread_id);
      const reorderedVisible = arrayMove(visibleIds, from, to);
      setOrder((prev) => ({
        ...prev,
        sessionOrder: {
          ...prev.sessionOrder,
          [repo]: applyOrder(prev.sessionOrder[repo]?.length ? prev.sessionOrder[repo] : visibleIds, reorderedVisible),
        },
      }));
    },
    [layout.history],
  );

  const handleMarkDone = useCallback(
    (thread: TimelineSessionCard) => {
      void markDone(thread.head.id, thread.head.session_state.last_result_at ?? null, { version: thread.head.preference_version });
    },
    [markDone],
  );

  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: POINTER_ACTIVATION_DISTANCE } }),
  );

  const shelfIds = useMemo(() => layout.shelf.map((s) => `shelf:${s.thread_id}`), [layout.shelf]);
  const repoIds = useMemo(() => layout.history.map((g) => `repo:history:${g.repo}`), [layout.history]);

  const draggedShelfCard = useMemo(() => {
    if (!activeDragId?.startsWith("shelf:")) return null;
    const threadId = activeDragId.slice("shelf:".length);
    return layout.shelf.find((card) => card.thread_id === threadId) ?? null;
  }, [activeDragId, layout.shelf]);

  const draggingClosableConsole = draggedShelfCard != null && canMarkSessionDone(draggedShelfCard);

  const handleDragStart = useCallback((event: DragStartEvent) => {
    setActiveDragId(String(event.active.id));
  }, []);

  const handleDragCancel = useCallback(() => {
    setActiveDragId(null);
  }, []);

  const handleDragEnd = useCallback(
    (event: DragEndEvent) => {
      const { active, over } = event;
      setActiveDragId(null);
      if (!over || active.id === over.id) return;

      const activeId = String(active.id);
      const overId = String(over.id);

      if (activeId.startsWith("shelf:")) {
        if (overId === HISTORY_DROP_ID) {
          const threadId = activeId.slice("shelf:".length);
          const card = layout.shelf.find((c) => c.thread_id === threadId);
          if (card && canMarkSessionDone(card)) {
            handleMarkDone(card);
          }
          return;
        }
        if (overId.startsWith("shelf:")) {
          const from = shelfIds.indexOf(activeId);
          const to = shelfIds.indexOf(overId);
          if (from >= 0 && to >= 0) moveShelf(from, to);
        }
        return;
      }

      if (activeId.startsWith("repo:history:") && overId.startsWith("repo:history:")) {
        const from = repoIds.indexOf(activeId);
        const to = repoIds.indexOf(overId);
        if (from >= 0 && to >= 0) moveRepo(from, to);
        return;
      }

      if (activeId.startsWith("session:") && overId.startsWith("session:")) {
        const activeRest = activeId.slice("session:".length);
        const overRest = overId.slice("session:".length);
        const activeSep = activeRest.lastIndexOf(":");
        const overSep = overRest.lastIndexOf(":");
        if (activeSep <= 0 || overSep <= 0) return;
        const activeRepo = activeRest.slice(0, activeSep);
        const overRepo = overRest.slice(0, overSep);
        if (activeRepo !== overRepo) return;
        const repoGroup = layout.history.find((g) => g.repo === activeRepo);
        if (!repoGroup) return;
        const ids = repoGroup.sessions.map((s) => `session:${activeRepo}:${s.thread_id}`);
        const from = ids.indexOf(activeId);
        const to = ids.indexOf(overId);
        if (from >= 0 && to >= 0) moveSession(activeRepo, from, to);
      }
    },
    [handleMarkDone, layout.history, layout.shelf, moveRepo, moveSession, moveShelf, repoIds, shelfIds],
  );

  // A search answer is ranked by the server (relevance, or recency when the
  // user picks it). Tiering it into Open / History by project would bury the
  // best match under weaker ones, so results render flat, in server order, as
  // the iOS search list does.
  if (searching && highlightQuery) {
    if (sessions.length === 0) return null;
    return (
      <HearthProvider revalidating={revalidating}>
        <div className="inbox" data-testid="timeline-inbox">
          <section
            className="inbox-tier inbox-tier--history"
            data-testid="timeline-search-results"
            aria-labelledby={historyHeadingId}
          >
            <div className="inbox-history-divider">
              <h2 id={historyHeadingId} className="inbox-history-divider-label">Results</h2>
              <span className="inbox-history-divider-count">{sessions.length}</span>
            </div>
            <div key={highlightQuery} className="inbox-repo-rows">
              {sessions.map((thread) => (
                <SearchHit key={thread.thread_id} thread={thread} query={highlightQuery}>
                  <SessionRow
                    thread={thread}
                    closed={isSessionClosed(thread.head)}
                    onClick={() => onSessionClick(thread)}
                    onPrefetch={onSessionPrefetch ? () => onSessionPrefetch(thread) : undefined}
                    allowHoverPrefetch={allowHoverPrefetch}
                    relativeNowMs={relativeNowMs}
                    highlightQuery={highlightQuery}
                    onMarkDone={handleMarkDone}
                  />
                </SearchHit>
              ))}
            </div>
          </section>
        </div>
      </HearthProvider>
    );
  }

  if (layout.shelf.length === 0 && layout.history.length === 0) {
    return null;
  }

  const showHistorySection = layout.history.length > 0 || draggingClosableConsole;

  return (
    <HearthProvider revalidating={revalidating}>
      <DndContext
        sensors={sensors}
        collisionDetection={closestCenter}
        onDragStart={handleDragStart}
        onDragEnd={handleDragEnd}
        onDragCancel={handleDragCancel}
      >
        <div className="inbox" data-testid="timeline-inbox">
          {layout.shelf.length > 0 ? (
            <section className="inbox-tier inbox-tier--shelf" aria-labelledby={openHeadingId}>
              <div className="inbox-live-divider">
                <h2 id={openHeadingId} className="inbox-live-divider-label">Open</h2>
                <span className="inbox-live-divider-count">{layout.shelf.length}</span>
              </div>
              <div className="inbox-section inbox-section--shelf" data-testid="timeline-shelf">
                <SortableContext items={shelfIds} strategy={verticalListSortingStrategy}>
                  <div className="inbox-repo-rows">
                    {layout.shelf.map((thread) => (
                      <SortableSessionRow
                        key={thread.thread_id}
                        id={`shelf:${thread.thread_id}`}
                        thread={thread}
                        closed={false}
                        onSessionClick={onSessionClick}
                        onSessionPrefetch={onSessionPrefetch}
                        allowHoverPrefetch={allowHoverPrefetch}
                        relativeNowMs={relativeNowMs}
                        highlightQuery={highlightQuery}
                        onMarkDone={handleMarkDone}
                      />
                    ))}
                  </div>
                </SortableContext>
              </div>
            </section>
          ) : null}

          {showHistorySection ? (
            <section className="inbox-tier inbox-tier--history" aria-labelledby={historyHeadingId}>
              <div className="inbox-history-divider">
                <h2 id={historyHeadingId} className="inbox-history-divider-label">History</h2>
                <span className="inbox-history-divider-count">{layout.historyCount}</span>
              </div>
              {draggingClosableConsole ? <HistoryDropZone /> : null}
              {layout.history.length > 0 ? (
                <div className="inbox-section inbox-section--history">
                  <SortableContext items={repoIds} strategy={verticalListSortingStrategy}>
                    {layout.history.map((group) => (
                      <SortableRepoBlock
                        key={`history:${group.repo}`}
                        id={`repo:history:${group.repo}`}
                        group={group}
                        tier="history"
                        onSessionClick={onSessionClick}
                        onSessionPrefetch={onSessionPrefetch}
                        allowHoverPrefetch={allowHoverPrefetch}
                        relativeNowMs={relativeNowMs}
                        highlightQuery={highlightQuery}
                        onMarkDone={handleMarkDone}
                      />
                    ))}
                  </SortableContext>
                </div>
              ) : null}
            </section>
          ) : null}
        </div>
      </DndContext>
    </HearthProvider>
  );
}

function HistoryDropZone() {
  const { setNodeRef, isOver } = useDroppable({ id: HISTORY_DROP_ID });
  return (
    <div
      ref={setNodeRef}
      className={`inbox-history-dropzone${isOver ? " is-over" : ""}`}
      data-testid="timeline-history-dropzone"
      role="region"
      aria-label="Drop here to mark session Done"
    >
      Drop here to mark Done
    </div>
  );
}

interface SortableRepoBlockProps {
  id: string;
  group: InboxRepoGroup;
  tier: "history";
  onSessionClick: (thread: TimelineSessionCard) => void;
  onSessionPrefetch?: (thread: TimelineSessionCard) => void;
  allowHoverPrefetch?: () => boolean;
  relativeNowMs: number;
  highlightQuery?: string;
  onMarkDone: (thread: TimelineSessionCard) => void;
}

function SortableRepoBlock({
  id,
  group,
  tier,
  onSessionClick,
  onSessionPrefetch,
  allowHoverPrefetch,
  relativeNowMs,
  highlightQuery,
  onMarkDone,
}: SortableRepoBlockProps) {
  const reorderable = group.kind !== "automation";
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({
    id,
    disabled: !reorderable,
  });

  const style: React.CSSProperties = {
    transform: CSS.Transform.toString(transform),
    transition,
  };

  const sessionIds = group.sessions.map((s) => `session:${group.repo}:${s.thread_id}`);

  return (
    <section
      ref={setNodeRef}
      className="inbox-repo"
      data-tier={tier}
      data-repo={group.repo}
      data-kind={group.kind}
      data-reorderable={reorderable ? "true" : "false"}
      data-dragging={isDragging ? "true" : undefined}
      aria-label={`${group.label} sessions`}
      style={style}
    >
      <header
        className="inbox-repo-header"
        {...(reorderable ? attributes : {})}
        {...(reorderable ? listeners : {})}
      >
        <div className="inbox-repo-heading">
          <h3 className="inbox-repo-name">{group.label}</h3>
          {group.description ? (
            <span className="inbox-repo-description">{group.description}</span>
          ) : null}
        </div>
        <span className="inbox-repo-count">{group.sessions.length}</span>
      </header>
      <SortableContext items={sessionIds} strategy={verticalListSortingStrategy}>
        <div className="inbox-repo-rows">
          {group.sessions.map((thread) => (
            <SortableSessionRow
              key={thread.thread_id}
              id={`session:${group.repo}:${thread.thread_id}`}
              thread={thread}
              closed={isSessionClosed(thread.head)}
              onSessionClick={onSessionClick}
              onSessionPrefetch={onSessionPrefetch}
              allowHoverPrefetch={allowHoverPrefetch}
              relativeNowMs={relativeNowMs}
              highlightQuery={highlightQuery}
              onMarkDone={onMarkDone}
            />
          ))}
        </div>
      </SortableContext>
    </section>
  );
}

interface SortableSessionRowProps {
  id: string;
  thread: TimelineSessionCard;
  closed: boolean;
  onSessionClick: (thread: TimelineSessionCard) => void;
  onSessionPrefetch?: (thread: TimelineSessionCard) => void;
  allowHoverPrefetch?: () => boolean;
  relativeNowMs: number;
  highlightQuery?: string;
  onMarkDone: (thread: TimelineSessionCard) => void;
}

function SortableSessionRow({
  id,
  thread,
  closed,
  onSessionClick,
  onSessionPrefetch,
  allowHoverPrefetch,
  relativeNowMs,
  highlightQuery,
  onMarkDone,
}: SortableSessionRowProps) {
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({ id });

  const style: React.CSSProperties = {
    transform: CSS.Transform.toString(transform),
    transition,
  };

  return (
    <SessionRow
      forwardedRef={setNodeRef}
      thread={thread}
      onClick={() => onSessionClick(thread)}
      onPrefetch={onSessionPrefetch ? () => onSessionPrefetch(thread) : undefined}
      allowHoverPrefetch={allowHoverPrefetch}
      relativeNowMs={relativeNowMs}
      highlightQuery={highlightQuery}
      closed={closed}
      onMarkDone={onMarkDone}
      dragging={isDragging}
      style={style}
      sortableAttributes={attributes}
      sortableListeners={listeners}
    />
  );
}
