import { useLayoutEffect, useMemo, useRef } from "react";
import type { AgentEvent } from "@/shared/api/agents";
import type { TimelineItem } from "@/shared/session/model";
import { isLivePreviewTimelineItem, timelineItemIdentity } from "@/shared/session/model";
import { parseUTC } from "@/shared/lib/dateUtils";
import type { OutboxEntry } from "../OutboxRow";
import { anchoredIndex, type TranscriptOrder } from "@/shared/session/model/inputRows";
import {
  type EventFilter,
  FIRST_SIGHT_LIMIT,
  livePreviewSignature,
  outboxEntryIdentity,
  PREVIEW_CLOCK_SKEW_MS,
  REPLY_HANDOFF_WINDOW,
  sendKey,
  timelineItemTimeMs,
} from "./timelineHelpers";

const EMPTY_OUTBOX: OutboxEntry[] = [];
const isAnchored = (entry: OutboxEntry) => entry.placement === "anchored";
/** Words with no whitespace: a saved reply may break lines where its live text did not. */
const bareText = (text: string | null | undefined) => (text ?? "").replace(/\s+/g, "");

export function useTimelineOutboxPlacement({
  items,
  filteredItems,
  outbox,
  transcriptOrder,
  eventFilter,
  debouncedSearch,
}: {
  items: TimelineItem[];
  filteredItems: TimelineItem[];
  outbox: OutboxEntry[];
  /** Each loaded transcript row's place in the server's order, for anchored inputs. */
  transcriptOrder: TranscriptOrder;
  eventFilter: EventFilter;
  debouncedSearch: string;
}) {
  // Pending sends belong to the unfiltered tail; a search or kind filter is
  // reading history, not watching the conversation continue.
  const visibleOutbox =
    eventFilter === "all" && !debouncedSearch.trim() ? outbox : EMPTY_OUTBOX;

  // The live preview is the provider answering now: rows the server has not
  // saved yet, so it places nothing among them. A send it answers stands
  // above it; the rest wait below.
  let livePreviewStart = filteredItems.length;
  while (
    livePreviewStart > 0 &&
    isLivePreviewTimelineItem(filteredItems[livePreviewStart - 1])
  ) {
    livePreviewStart -= 1;
  }
  const hasLivePreview = livePreviewStart < filteredItems.length;

  // One send, one row. A send's row and its transcript echo share the React
  // key `send:<client_request_id>`, and in the render where the loaded rows
  // show the echo the outbox row is dropped. The echo is the row the server
  // stamped with the send's request id; nothing else, no words and no clock,
  // ties a row to a send.
  const echoedSendKeys = useMemo(
    () =>
      new Set(
        filteredItems.flatMap((item) =>
          item.kind === "message" &&
          item.event.role === "user" &&
          item.event.is_head_branch !== false &&
          item.event.input_origin?.client_request_id
            ? [sendKey(item.event.input_origin.client_request_id)]
            : [],
        ),
      ),
    [filteredItems],
  );
  const isShownSend = (entry: OutboxEntry) =>
    !entry.clientRequestId || !echoedSendKeys.has(sendKey(entry.clientRequestId));

  // A live preview from the *previous* turn (e.g. an open question or reply
  // whose durable event has not landed yet) can still sit at the tail when the
  // user submits their next message. Track which live preview rows were already
  // committed before a send first appeared so that send stays below them
  // instead of jumping above the message it is replying to.
  const committedPreviewSignaturesRef = useRef<Set<string> | null>(null);
  const preExistingPreviewsBySendRef = useRef(new Map<string, Set<string>>());
  const livePreviewItems = hasLivePreview ? filteredItems.slice(livePreviewStart) : [];
  const allLivePreviewSignatures = useMemo(
    () => items.filter(isLivePreviewTimelineItem).map(livePreviewSignature),
    [items],
  );
  useLayoutEffect(() => {
    committedPreviewSignaturesRef.current = new Set(allLivePreviewSignatures);
  }, [allLivePreviewSignatures]);

  const preExistingMap = preExistingPreviewsBySendRef.current;
  while (preExistingMap.size > FIRST_SIGHT_LIMIT) {
    preExistingMap.delete(preExistingMap.keys().next().value!);
  }
  const priorCommittedPreviews = committedPreviewSignaturesRef.current;
  for (const entry of outbox) {
    const id = outboxEntryIdentity(entry);
    if (!preExistingMap.has(id)) {
      preExistingMap.set(id, new Set(priorCommittedPreviews ?? []));
    }
  }

  // Sends the server has not placed among the saved rows wait at the tail.
  const tailOutbox = visibleOutbox.filter((entry) => !isAnchored(entry) && isShownSend(entry));
  // A saved reply takes over the row its live text was drawn in.
  const replyKeyByEventRef = useRef(new Map<string, string | number>());
  // Whether a live row stands above a send the server has no row for yet.
  const previewPrecedesSend = (item: TimelineItem, entry: OutboxEntry): boolean => {
    // A live thought sorts below every saved row, the send's echo included
    // (withLive), so a send stands above it from the start and never moves.
    if (item.kind === "reasoning") return false;
    // The send's clock (this page's or the server's) can be skewed from the
    // machine's, so both comparisons keep a tolerance.
    const sendMs = parseUTC(entry.sentAt ?? "").getTime();
    const itemMs = timelineItemTimeMs(item);
    // A live preview already on screen when the user clicked Send belongs above
    // that send even under minor clock skew. On reload, however, SSE live
    // replays can commit before the projection brings the input rows, so
    // first-sight order must not override a preview from well after the send.
    if (preExistingPreviewsBySendRef.current.get(outboxEntryIdentity(entry))?.has(livePreviewSignature(item))) {
      if (!Number.isFinite(sendMs) || !Number.isFinite(itemMs)) return true;
      return !(itemMs > sendMs + PREVIEW_CLOCK_SKEW_MS);
    }
    return itemMs < sendMs - PREVIEW_CLOCK_SKEW_MS;
  };
  const shownRepliesRef = useRef(new Map<string | number, string>());
  useMemo(() => {
    const live = new Set(livePreviewItems.flatMap((item) => (item.kind === "message" ? [item.event.id] : [])));
    for (const item of filteredItems.slice(-REPLY_HANDOFF_WINDOW)) {
      if (item.kind !== "message" || item.event.role !== "assistant" || isLivePreviewTimelineItem(item)) continue;
      const id = String(item.event.id);
      if (replyKeyByEventRef.current.has(id)) continue;
      const saved = bareText(item.event.content_text);
      for (const [key, text] of shownRepliesRef.current) {
        if (live.has(key) || !text || !saved.startsWith(text)) continue;
        replyKeyByEventRef.current.set(id, key);
        shownRepliesRef.current.delete(key);
        break;
      }
    }
    for (const item of livePreviewItems) {
      if (item.kind === "message") {
        shownRepliesRef.current.set(item.event.id, bareText(item.event.content_text));
      }
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps -- livePreviewItems is filteredItems' tail
  }, [filteredItems]);

  // How many live rows stand above a tail send. One the server put at the
  // tail (queued, failed) and one that waits or failed stay below every row, as
  // does a steer the agent has not read: work above it was done without it; a send the server has no row for yet, which the
  // provider may be answering, stands below the last live row that came before
  // it, and so below everything above that one, a thought included.
  const tailPosition = (entry: OutboxEntry): number => {
    const answered =
      entry.state === "sending" ||
      entry.state === "saved" ||
      entry.state === "offline" ||
      entry.state === "delivered" ||
      entry.state === "unconfirmed";
    if (!answered || entry.placement === "tail") return livePreviewItems.length;
    return livePreviewItems.reduce((below, item, index) => (previewPrecedesSend(item, entry) ? index + 1 : below), 0);
  };

  // Anchored inputs, in the server's order. They are user messages, so the
  // messages filter keeps them too; a text search reads transcript rows only.
  const placedSource =
    (eventFilter === "all" || eventFilter === "messages") && !debouncedSearch.trim()
      ? outbox
      : EMPTY_OUTBOX;
  const placedOutbox = placedSource.filter((entry) => isAnchored(entry) && isShownSend(entry));
  // Where an anchored input stands, as the index of the row it goes before:
  // after the saved row the server named, above every live row.
  const placedIndex = (entry: OutboxEntry): number =>
    anchoredIndex(entry.after ?? -1, filteredItems, livePreviewStart, transcriptOrder);

  // A work row is keyed by the row before it, by that row's React key: a send
  // and its saved echo share one, as do a live reply and its saved row, so
  // the work row keeps its node when the turn is saved.
  const messageRowKey = (event: AgentEvent): string | number => {
    if (event.role === "assistant") return replyKeyByEventRef.current.get(String(event.id)) ?? event.id;
    if (event.role !== "user" || event.is_head_branch === false) return event.id;
    const requestId = event.input_origin?.client_request_id;
    return requestId ? sendKey(requestId) : event.id;
  };

  const foldIdentity = (item: TimelineItem): string =>
    item.kind === "message" ? `row:${messageRowKey(item.event)}` : timelineItemIdentity(item);

  return {
    visibleOutbox,
    placedOutbox,
    placedIndex,
    tailOutbox,
    livePreviewStart,
    tailPosition,
    messageRowKey,
    foldIdentity,
  };
}
