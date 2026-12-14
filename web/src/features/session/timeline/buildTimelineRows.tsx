import { Fragment, type ReactNode } from "react";
import type { AgentEvent, AgentEventId } from "@/shared/api/agents";
import type { TimelineItem, ToolInteraction } from "@/shared/session/model";
import {
  foldWork,
  getFailurePreview,
  isToolInteractionFailed,
  timelineItemContainsSelection,
  timelineItemIdentity,
  type FoldedItem,
  type WorkStretch,
} from "@/shared/session/model";
import { parseUTC } from "@/shared/lib/dateUtils";
import { OutboxRow, type OutboxEntry } from "../OutboxRow";
import { ProviderNoticeRow } from "../ProviderNoticeRow";
import { ReasoningRow } from "../ReasoningRow";
import type { TimelineLiveness } from "../RunningCallRow";
import { WorkRow } from "../WorkRow";
import {
  isTier3MechanicalItem,
  outboxEntryIdentity,
  outboxTimeMs,
  resolveTaskNotificationSubagentId,
  sendKey,
  tier3ItemLabel,
  timelineItemRowId,
  timelineItemTimeMs,
  turnEndForGroup,
  turnEndForInteraction,
} from "./timelineHelpers";
import { MessageRow } from "./TimelineMessageRow";
import { classifyOwnerText } from "@/shared/session/slashCommands";
import { ActionRow, CompactionRow, SeamRow, TurnEndRow, type GoalEndSummary } from "./TimelineStructuralRows";
import { ActivityChip, ToolRow } from "./TimelineToolRows";

interface BuildTimelineRowsOptions {
  filteredItems: TimelineItem[];
  foldsWork: boolean;
  livePreviewStart: number;
  placedOutbox: OutboxEntry[];
  tailOutbox: OutboxEntry[];
  previewPrecedesSend: (item: TimelineItem, entry: OutboxEntry) => boolean;
  savedReplyPrecedesSend: (item: TimelineItem, entry: OutboxEntry) => boolean;
  tailPosition: (entry: OutboxEntry) => number;
  messageRowKey: (event: AgentEvent) => string | number;
  foldIdentity: (item: TimelineItem) => string;
  lastProgressIndex: number;
  selectedKey: string | null;
  onSelectKey: (key: string) => void;
  expandedTools: Set<string>;
  expandedGroups: Set<string>;
  toggleTool: (key: string) => void;
  toggleGroup: (key: string) => void;
  renderMedia: boolean;
  provider: string | null;
  liveness: TimelineLiveness | null;
  subagentByTaskKey: ReadonlyMap<string, string>;
  /** Sends "continue" through the composer; absent when the session cannot take a message. */
  onContinue?: () => void;
  /** The cut-off notice that is still the session's last word, if any. */
  continueEventId?: AgentEventId | null;
  narration: {
    trail: ReadonlySet<string>;
    thoughtTimes: ReadonlyMap<string, string>;
  };
}

/**
 * Every row in one array: a send moving from the tail into the durable
 * rows keeps its key, so React moves its DOM node instead of remounting it.
 *
 * Saved and live rows fold together: a live call or thought joins the work
 * row of the saved work before it. A send on its way splits them where it
 * stands among the live rows, so the work it started reads below it.
 */
export function buildTimelineRows({
  filteredItems,
  foldsWork,
  livePreviewStart,
  placedOutbox,
  tailOutbox,
  previewPrecedesSend,
  savedReplyPrecedesSend,
  tailPosition,
  messageRowKey,
  foldIdentity,
  lastProgressIndex,
  selectedKey,
  onSelectKey,
  expandedTools,
  expandedGroups,
  toggleTool,
  toggleGroup,
  renderMedia,
  provider,
  liveness,
  subagentByTaskKey,
  onContinue,
  continueEventId = null,
  narration,
}: BuildTimelineRowsOptions): { rows: ReactNode[]; rowIdByItem: Map<string, string> } {
  const rowIdByItem = new Map<string, string>();
  // Pair each goal-end reply with the preceding `/goal` message in the loaded
  // window so the divider can report elapsed time and turns.
  const goalEndSummaryByEventId = new Map<AgentEventId, GoalEndSummary>();
  {
    let activeGoalStartMs: number | null = null;
    let activeGoalTurns = 0;
    for (const item of filteredItems) {
      if (item.kind !== "message") continue;
      const ev = item.event;
      if (ev.role === "user") {
        const isConfirmedGoal =
          ev.item?.command?.name === "goal" && ev.item.command.recognized !== false;
        const parsed = ev.content_text ? classifyOwnerText(ev.content_text) : null;
        if (isConfirmedGoal || (ev.item?.command == null && parsed?.kind === "command" && parsed.name === "goal")) {
          const ts = parseUTC(ev.item?.provider_time ?? ev.timestamp).getTime();
          activeGoalStartMs = Number.isFinite(ts) ? ts : null;
          activeGoalTurns = 0;
        }
      } else if (ev.role === "assistant" && activeGoalStartMs !== null) {
        activeGoalTurns += 1;
        if (ev.item?.goal_end) {
          const endMs = parseUTC(ev.timestamp).getTime();
          const durationSeconds =
            Number.isFinite(endMs) && endMs >= activeGoalStartMs
              ? Math.round((endMs - activeGoalStartMs) / 1000)
              : null;
          goalEndSummaryByEventId.set(ev.id, {
            durationSeconds,
            turns: activeGoalTurns,
          });
          activeGoalStartMs = null;
          activeGoalTurns = 0;
        }
      }
    }
  }

  function renderOutboxEntry(entry: OutboxEntry): ReactNode {
    if (entry.origin === "wake" || entry.origin === "longhouse") {
      return <OutboxRow key={entry.key} entry={entry} />;
    }
    const key = entry.clientRequestId ? sendKey(entry.clientRequestId) : entry.key;
    return (
      <MessageRow
        key={key}
        event={{
          id: key,
          role: "user",
          content_text: entry.text,
          tool_name: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          timestamp: entry.at ?? entry.sentAt ?? "",
          input_origin: {
            authored_via: "longhouse",
            client_request_id: entry.clientRequestId ?? null,
          },
        }}
        renderMedia={false}
        provider={provider}
        send={entry}
      />
    );
  }

  function renderTimelineItem(
    item: TimelineItem,
    itemIndex: number,
    /** The call whose turn footer its work row already draws. */
    footed: ToolInteraction | null = null,
  ): ReactNode {
    const apiErrorRecovered = itemIndex < lastProgressIndex;
    if (item.kind === "seam") {
      return <SeamRow key={item.seam.key} seam={item.seam} />;
    }
    if (item.kind === "action") {
      return <ActionRow key={item.action.key} action={item.action} />;
    }
    if (item.kind === "compaction") {
      return <CompactionRow key={item.event.id} event={item.event} parts={item.parts} />;
    }
    if (item.kind === "reasoning") {
      return (
        <ReasoningRow
          key={item.event.id}
          event={item.event}
          isSelected={timelineItemContainsSelection(item, selectedKey)}
          time={narration.thoughtTimes.get(timelineItemIdentity(item)) ?? null}
        />
      );
    }
    if (item.kind === "provider_notification") {
      const subagentSessionId = item.event.task_notification
        ? resolveTaskNotificationSubagentId(item.event.task_notification, subagentByTaskKey)
        : null;
      return (
        <ProviderNoticeRow
          key={item.event.id}
          event={item.event}
          isSelected={timelineItemContainsSelection(item, selectedKey)}
          recovered={apiErrorRecovered}
          subagentSessionId={subagentSessionId}
          stream={item.stream}
          // Continue only while the cut-off is still the last thing that
          // happened in the whole session (not just the filtered view).
          onContinue={
            item.event.id === continueEventId && tailOutbox.length === 0 && placedOutbox.length === 0 ? onContinue : undefined
          }
        />
      );
    }
    if (item.kind === "message") {
      if (
        item.event.role === "user" &&
        item.event.input_origin?.origin === "wake"
      ) {
        return (
          <ProviderNoticeRow
            key={item.event.id}
            event={item.event}
            isSelected={timelineItemContainsSelection(item, selectedKey)}
            recovered={apiErrorRecovered}
          />
        );
      }

      const key = messageRowKey(item.event);
      return (
        <MessageRow
          key={key}
          event={item.event}
          renderMedia={renderMedia}
          provider={provider}
          viaLonghouse={typeof key === "string" && key.startsWith("send:")}
          apiErrorRecovered={apiErrorRecovered}
          goalEndSummary={goalEndSummaryByEventId.get(item.event.id) ?? null}
        />
      );
    }
    if (item.kind === "tool") {
      const selectionKey = `tool:${item.interaction.key}`;
      return (
        <Fragment key={item.interaction.key}>
          <ToolRow
            interaction={item.interaction}
            rowId={`event-${item.interaction.anchorId}`}
            expanded={expandedTools.has(item.interaction.key)}
            isSelected={selectedKey === selectionKey}
            onSelect={() => onSelectKey(selectionKey)}
            onToggleExpand={() => toggleTool(item.interaction.key)}
            renderMedia={renderMedia}
            trail={narration.trail.has(timelineItemIdentity(item))}
          />
          {item.interaction === footed ? null : (
            <TurnEndRow turnEnd={turnEndForInteraction(item.interaction)} />
          )}
        </Fragment>
      );
    }

    const groupKey = `group:${item.group.key}`;
    return (
      <Fragment key={item.group.key}>
        <ActivityChip
          group={item.group}
          rowId={`event-${item.group.anchorId}`}
          expanded={expandedGroups.has(item.group.key)}
          isSelected={timelineItemContainsSelection(item, selectedKey)}
          expandedInteractionKeys={expandedTools}
          onSelect={() => onSelectKey(groupKey)}
          onToggleExpand={() => toggleGroup(item.group.key)}
          onToggleInteraction={(k) => toggleTool(k)}
          renderMedia={renderMedia}
          trail={narration.trail.has(timelineItemIdentity(item))}
        />
        {footed && item.group.interactions.includes(footed) ? null : (
          <TurnEndRow turnEnd={turnEndForGroup(item.group)} />
        )}
      </Fragment>
    );
  }

  function renderWork(stretch: WorkStretch, start: number, tail: boolean): ReactNode {
    const selected = stretch.items.some((item) => timelineItemContainsSelection(item, selectedKey));
    const last = stretch.calls[stretch.calls.length - 1];
    // A failure's output is shown when the work stopped on it: nothing was
    // said after, and the session came to rest since.
    const restedAt = liveness?.facts?.activity?.state === "quiescent" ? liveness.facts.activity.observed_at : null;
    const stoppedOnFailure =
      last &&
      isToolInteractionFailed(last) &&
      start + stretch.items.length >= filteredItems.length &&
      restedAt != null &&
      parseUTC(restedAt).getTime() >= parseUTC(last.resultEvent?.timestamp ?? last.timestamp).getTime();
    const bodies = new Map(stretch.items.map((item, offset) => [item, start + offset]));
    const failedFirst = [...stretch.items].sort(
      (a, b) => Number(b.kind === "tool" && isToolInteractionFailed(b.interaction)) - Number(a.kind === "tool" && isToolInteractionFailed(a.interaction)),
    );
    const tailEvent = stretch.items[stretch.items.length - 1];
    const workTurnEnd =
      stretch.calls.length > 0
        ? turnEndForInteraction(last)
        : tailEvent && "event" in tailEvent
          ? tailEvent.event.turn_end
          : null;
    return (
      <Fragment key={stretch.key}>
        <WorkRow
          stretch={stretch}
          rowId={stretch.key.replace(/[^\w-]/g, "-")}
          expanded={selected || expandedGroups.has(stretch.key)}
          onToggle={() => toggleGroup(stretch.key)}
          failurePreview={stoppedOnFailure ? getFailurePreview(last) : null}
          tail={tail}
        >
          {failedFirst.map((item) => renderTimelineItem(item, bodies.get(item)!, last))}
        </WorkRow>
        <TurnEndRow turnEnd={workTurnEnd} />
      </Fragment>
    );
  }

  const rows: ReactNode[] = [];
  let tier3Run: Array<{ item: TimelineItem; index: number }> = [];

  const flushTier3Run = () => {
    if (tier3Run.length === 0) return;
    if (tier3Run.length === 1) {
      const only = tier3Run[0];
      rows.push(renderTimelineItem(only.item, only.index));
    } else {
      const labels = Array.from(
        new Set(
          tier3Run
            .map(({ item }) => tier3ItemLabel(item))
            .filter((label): label is string => Boolean(label)),
        ),
      );
      const firstKey = timelineItemIdentity(tier3Run[0].item);
      const lastKey = timelineItemIdentity(tier3Run[tier3Run.length - 1].item);
      const clusterId = `tier3:${firstKey}:${lastKey}`.replace(/[^\w-]/g, "-");
      for (const { item } of tier3Run) rowIdByItem.set(timelineItemIdentity(item), clusterId);
      rows.push(
        <details key={`tier3:${firstKey}:${lastKey}`} id={clusterId} className="tl-tier3-cluster" data-testid="session-tier3-cluster">
          <summary className="tl-tier3-cluster__summary">
            <span className="tl-tier3-cluster__count">{tier3Run.length} system events</span>
            {labels.length > 0 ? <span className="tl-tier3-cluster__parts">{labels.join(", ")}</span> : null}
          </summary>
          <div className="tl-tier3-cluster__items">
            {tier3Run.map(({ item, index }) => renderTimelineItem(item, index))}
          </div>
        </details>,
      );
    }
    tier3Run = [];
  };

  // Where each send stands, as the index of the row it goes before. A settled
  // send stands among the rows by time, live ones included: placed above
  // all live rows, a send sat over replies that came before it whenever the
  // saved rows lag the live ones. A send on its way stands among the live
  // rows (tailPosition).
  const splits = new Map<number, OutboxEntry[]>();
  const put = (at: number, entry: OutboxEntry) => {
    const sends = splits.get(at);
    if (sends) sends.push(entry);
    else splits.set(at, [entry]);
  };
  // A live row is judged as a tail send judges it (previewPrecedesSend), so
  // a send keeps its place when it settles: a provider's stamp a moment
  // older than the server's receipt does not lift the work above the send
  // that started it. A saved reply that took over a live row the send came
  // after keeps that row's place too.
  const before = (entry: OutboxEntry, i: number) =>
    i >= livePreviewStart
      ? !previewPrecedesSend(filteredItems[i], entry)
      : outboxTimeMs(entry) < timelineItemTimeMs(filteredItems[i]) && !savedReplyPrecedesSend(filteredItems[i], entry);
  let next = 0;
  for (let i = 0; i < filteredItems.length && next < placedOutbox.length; i++) {
    while (next < placedOutbox.length && before(placedOutbox[next], i)) put(i, placedOutbox[next++]);
  }
  while (next < placedOutbox.length) put(filteredItems.length, placedOutbox[next++]);
  for (const entry of tailOutbox) put(livePreviewStart + tailPosition(entry), entry);

  const breaks = new Map<number, string>();
  for (const [index, sends] of splits) breaks.set(index, `row:${outboxEntryIdentity(sends[sends.length - 1])}`);
  const folded: FoldedItem[] = foldsWork
    ? foldWork(filteredItems, {
        breaks,
        identity: foldIdentity,
        isMechanical: (item, index) => isTier3MechanicalItem(item, index, lastProgressIndex),
      })
    : filteredItems.map((item, index) => ({ kind: "item", item, index }));
  const tailEntry = folded.at(-1) ?? null;
  const tailStretch = tailEntry?.kind === "work" ? tailEntry : null;

  for (const entry of folded) {
    const item = entry.kind === "work" ? entry.stretch.items[0] : entry.item;
    const idx = entry.index;
    const sends = splits.get(idx);
    if (sends) {
      flushTier3Run();
      for (const send of sends) rows.push(renderOutboxEntry(send));
    }
    if (entry.kind === "work") {
      flushTier3Run();
      const rowId = entry.stretch.key.replace(/[^\w-]/g, "-");
      for (const workItem of entry.stretch.items) rowIdByItem.set(timelineItemIdentity(workItem), rowId);
      rows.push(renderWork(entry.stretch, entry.index, entry === tailStretch));
    } else if (isTier3MechanicalItem(item, idx, lastProgressIndex)) {
      tier3Run.push({ item, index: idx });
    } else {
      flushTier3Run();
      const rowId = timelineItemRowId(item);
      if (rowId) rowIdByItem.set(timelineItemIdentity(item), rowId);
      rows.push(renderTimelineItem(item, idx));
    }
  }
  flushTier3Run();
  // Every break starts a folded entry, so only sends after the last row are left.
  for (const send of splits.get(filteredItems.length) ?? []) rows.push(renderOutboxEntry(send));
  return { rows, rowIdByItem };
}
