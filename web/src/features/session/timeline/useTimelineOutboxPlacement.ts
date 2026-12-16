import { useLayoutEffect, useMemo, useRef } from "react";
import type { AgentEvent } from "@/shared/api/agents";
import type { TimelineItem } from "@/shared/session/model";
import { isLivePreviewTimelineItem, timelineItemIdentity } from "@/shared/session/model";
import { parseUTC } from "@/shared/lib/dateUtils";
import type { OutboxEntry } from "../OutboxRow";
import {
  type EventFilter,
  FIRST_SIGHT_LIMIT,
  livePreviewSignature,
  outboxEntryIdentity,
  outboxTimeMs,
  PREVIEW_CLOCK_SKEW_MS,
  REPLY_HANDOFF_WINDOW,
  sendKey,
  timelineItemTimeMs,
} from "./timelineHelpers";

const EMPTY_OUTBOX: OutboxEntry[] = [];
/** Words with no whitespace: a saved reply may break lines where its live text did not. */
const bareText = (text: string | null | undefined) => (text ?? "").replace(/\s+/g, "");

export function useTimelineOutboxPlacement({
  items,
  filteredItems,
  outbox,
  eventFilter,
  debouncedSearch,
  hasPreviousPage,
}: {
  items: TimelineItem[];
  filteredItems: TimelineItem[];
  outbox: OutboxEntry[];
  eventFilter: EventFilter;
  debouncedSearch: string;
  hasPreviousPage: boolean;
}) {
  // Pending sends belong to the unfiltered tail; a search or kind filter is
  // reading history, not watching the conversation continue.
  const visibleOutbox =
    eventFilter === "all" && !debouncedSearch.trim() ? outbox : EMPTY_OUTBOX;

  // The live preview is the provider answering now, so a send the Runtime
  // Host already delivered came before it: render those above the preview
  // rows instead of leaving the ask under its own reply until ingest lands.
  // Sends still in flight, queued or failed stay at the tail.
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
  // ties a row to a send (the chat drops the rest, see transcriptShowsSend).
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

  // The live preview is the provider answering now, so a send it answers came
  // before it: sending, steering, delivered and unconfirmed sends render above the preview
  // rows, where the transcript echo will land, unless the preview was already
  // on screen before this send or is older than the send (previous turn's
  // reply or question). Follow-ups and waiting sends wait at the server and failed ones
  // sit by the composer, so those stay at the tail.
  const tailOutbox = visibleOutbox.filter((entry) => !entry.at && isShownSend(entry));
  // A saved reply takes over the row its live text was drawn in.
  const replyKeyByEventRef = useRef(new Map<string, string | number>());
  /** When each live reply's first frame was observed (transcript/machine clock). */
  const replyLiveMsRef = useRef(new Map<string | number, number>());
  const previewPrecedesSend = (item: TimelineItem, entry: OutboxEntry): boolean => {
    // A live thought sorts below every saved row, the send's echo included
    // (withLive), so a send stands above it from the start and never moves.
    if (item.kind === "reasoning") return false;
    // Only a transcript-clock anchor shares the preview's clock. A server
    // clock receipt can be skewed from the machine, so keep its tolerance.
    const transcriptAnchored = entry.transcriptAnchor === true;
    const sendMs = parseUTC((entry.at ?? entry.sentAt) ?? "").getTime();
    const itemMs = timelineItemTimeMs(item);
    // A live preview already on screen when the user clicked Send belongs above
    // that send even under minor clock skew. On reload, however, SSE live
    // replays can commit before GET /inputs returns historical receipts, so
    // first-sight order must not override a preview from after the send: a
    // transcript-clock receipt shares the preview's clock, so anything newer is
    // its reply.
    if (preExistingPreviewsBySendRef.current.get(outboxEntryIdentity(entry))?.has(livePreviewSignature(item))) {
      if (!Number.isFinite(sendMs) || !Number.isFinite(itemMs)) return true;
      return transcriptAnchored ? itemMs <= sendMs : !(itemMs > sendMs + PREVIEW_CLOCK_SKEW_MS);
    }
    return transcriptAnchored ? itemMs < sendMs : itemMs < sendMs - PREVIEW_CLOCK_SKEW_MS;
  };
  // ...and so does its place above a send: the live reply started before the send, though the provider
  // stamps the saved reply when it finished, after the send. Placed by that stamp, a steer sent mid-reply
  // hopped above the reply when the reply was saved, and back below when the steer's own row landed.
  const savedReplyPrecedesSend = (item: TimelineItem, entry: OutboxEntry): boolean => {
    if (item.kind !== "message" || isLivePreviewTimelineItem(item)) return false;
    const liveKey = replyKeyByEventRef.current.get(String(item.event.id));
    if (liveKey === undefined) return false;
    const seen = preExistingPreviewsBySendRef.current.get(outboxEntryIdentity(entry));
    if (![...(seen ?? [])].some((signature) => signature.startsWith(`message:${liveKey}@`))) return false;
    const liveMs = replyLiveMsRef.current.get(liveKey);
    const sendMs = parseUTC((entry.at ?? entry.sentAt) ?? "").getTime();
    if (liveMs === undefined || !Number.isFinite(sendMs) || !Number.isFinite(liveMs)) return true;
    // Compare the live reply's start, not the saved row's completion stamp:
    // a reload must not lift the reply this send started above its own send.
    return entry.transcriptAnchor === true
      ? liveMs <= sendMs
      : !(liveMs > sendMs + PREVIEW_CLOCK_SKEW_MS);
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
        replyLiveMsRef.current.set(item.event.id, timelineItemTimeMs(item));
      }
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps -- livePreviewItems is filteredItems' tail
  }, [filteredItems]);

  // How many live rows stand above a tail send: the replies it follows, or all
  // of them while it waits.
  const tailPosition = (entry: OutboxEntry): number => {
    const answered =
      entry.state === "sending" ||
      entry.state === "saved" ||
      entry.state === "offline" ||
      entry.state === "steering" ||
      entry.state === "delivered" ||
      entry.state === "unconfirmed";
    if (!answered) return livePreviewItems.length;
    const at = livePreviewItems.findIndex((item) => !previewPrecedesSend(item, entry));
    return at < 0 ? livePreviewItems.length : at;
  };

  // A settled input the transcript does not show stands at the time it was
  // sent. One older than the loaded page waits for that page: placing it at
  // the top would claim it came before everything loaded.
  const firstDurableMs = livePreviewStart > 0 ? timelineItemTimeMs(filteredItems[0]) : Number.NaN;
  // They are user messages, so the messages filter keeps them too; a text
  // search reads transcript rows only.
  const placedSource =
    (eventFilter === "all" || eventFilter === "messages") && !debouncedSearch.trim()
      ? outbox
      : EMPTY_OUTBOX;
  const placedOutbox = placedSource
    .filter(isShownSend)
    .filter((entry) => {
      const at = outboxTimeMs(entry);
      if (!Number.isFinite(at)) return false;
      return !hasPreviousPage || !Number.isFinite(firstDurableMs) || at >= firstDurableMs;
    })
    .sort((a, b) => outboxTimeMs(a) - outboxTimeMs(b));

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
    tailOutbox,
    livePreviewStart,
    previewPrecedesSend,
    savedReplyPrecedesSend,
    tailPosition,
    messageRowKey,
    foldIdentity,
  };
}
