import { Fragment, type ReactNode } from "react";
import type { AgentEvent, AgentEventId } from "@/shared/api/agents";
import type { TimelineItem, ToolInteraction } from "@/shared/session/model";
import {
  foldWork,
  getFailurePreview,
  isToolInteractionFailed,
  LIVE_LINE_ID,
  splitExplorationOverflow,
  stretchWithout,
  timelineItemContainsSelection,
  timelineItemIdentity,
  type FoldedItem,
  type LiveStep,
  type WorkStretch,
} from "@/shared/session/model";
import { parseUTC } from "@/shared/lib/dateUtils";
import { OutboxRow, type OutboxEntry } from "../OutboxRow";
import { ProviderNoticeRow } from "../ProviderNoticeRow";
import { ReasoningRow } from "../ReasoningRow";
import { LiveLine } from "../LiveLine";
import type { RosterWorker } from "../subagentRoster";
import type { TimelineLiveness } from "../RunningCallRow";
import { WorkRow } from "../WorkRow";
import {
  computeLastAssistantReplyIndex,
  isTerminalApiError,
  isTier3MechanicalItem,
  outboxEntryIdentity,
  resolveTaskNotificationSubagentId,
  sendKey,
  tier3ItemLabel,
  timelineItemRowId,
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
  /** Anchored inputs, in the server's order. */
  placedOutbox: OutboxEntry[];
  /** The index of the row an anchored input goes before. */
  placedIndex: (entry: OutboxEntry) => number;
  tailOutbox: OutboxEntry[];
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
  /** What the agent is on right now; undefined where no line closes the transcript. */
  live: LiveStep | null | undefined;
  /** Whether a send at the end stands under the live line. */
  isBelowLine: (entry: OutboxEntry) => boolean;
  /** Calls whose command still runs in the background, by key. */
  background: ReadonlySet<string>;
  subagentByTaskKey: ReadonlyMap<string, string>;
  /** Subagents at work, for the live line. */
  workers: readonly RosterWorker[];
  turnStartMs: number | null;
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
/**
 * Max rows shown directly when a work stretch opens before folding older rows
 * behind a single "Show N earlier" button (never a nested group chip).
 */
const WORK_OVERFLOW_VISIBLE = 16;

export function buildTimelineRows({
  filteredItems,
  foldsWork,
  livePreviewStart,
  placedOutbox,
  placedIndex,
  tailOutbox,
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
  live,
  isBelowLine,
  background,
  subagentByTaskKey,
  workers,
  turnStartMs,
  onContinue,
  continueEventId = null,
  narration,
}: BuildTimelineRowsOptions): { rows: ReactNode[]; rowIdByItem: Map<string, string>; selectedWorkKey: string | null } {
  const rowIdByItem = new Map<string, string>();
  let selectedWorkKey: string | null = null;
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
          timestamp: entry.sentAt ?? "",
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

  const lastAssistantReplyIndex = computeLastAssistantReplyIndex(filteredItems);

  function renderTimelineItem(
    item: TimelineItem,
    itemIndex: number,
    /** The call whose turn footer its work row already draws. */
    footed: ToolInteraction | null = null,
  ): ReactNode {
    const itemApiError = "event" in item ? item.event.api_error : null;
    const apiErrorRecovered = itemApiError && isTerminalApiError(itemApiError)
      ? itemIndex < lastAssistantReplyIndex
      : itemIndex < lastProgressIndex;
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

  function renderToolInteractionRow(
    interaction: ToolInteraction,
    footed: ToolInteraction | null,
    options: { trail: boolean; suppressOutputPreview?: boolean },
  ): ReactNode {
    const selectionKey = `tool:${interaction.key}`;
    return (
      <Fragment key={interaction.key}>
        <ToolRow
          interaction={interaction}
          rowId={`event-${interaction.anchorId}`}
          expanded={expandedTools.has(interaction.key)}
          isSelected={selectedKey === selectionKey}
          onSelect={() => onSelectKey(selectionKey)}
          onToggleExpand={() => toggleTool(interaction.key)}
          renderMedia={renderMedia}
          trail={options.trail}
          suppressOutputPreview={options.suppressOutputPreview}
        />
        {interaction === footed ? null : (
          <TurnEndRow turnEnd={turnEndForInteraction(interaction)} />
        )}
      </Fragment>
    );
  }

  function renderWork(stretch: WorkStretch, start: number, tail: boolean): ReactNode {
    if (selectedWorkKey === null && stretch.items.some((item) => timelineItemContainsSelection(item, selectedKey))) {
      selectedWorkKey = stretch.key;
    }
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
    // WorkRow is already the grouping layer: unpack activity_group runs into
    // their individual tool rows so expanding work takes 2 levels, not 3.
    type WorkChild = {
      node: ReactNode;
      matchesSelection: boolean;
      isToolExpanded: boolean;
    };
    const workChildren: WorkChild[] = [];
    for (const item of failedFirst) {
      if (item.kind === "activity_group") {
        const groupTrail = narration.trail.has(timelineItemIdentity(item));
        const groupSelected = selectedKey === `group:${item.group.key}`;
        for (const interaction of item.group.interactions) {
          workChildren.push({
            node: renderToolInteractionRow(interaction, last, {
              trail: groupTrail,
              suppressOutputPreview: true,
            }),
            matchesSelection: groupSelected || selectedKey === `tool:${interaction.key}`,
            isToolExpanded: expandedTools.has(interaction.key),
          });
        }
      } else {
        workChildren.push({
          node: renderTimelineItem(item, bodies.get(item)!, last),
          matchesSelection: timelineItemContainsSelection(item, selectedKey),
          isToolExpanded: item.kind === "tool" && expandedTools.has(item.interaction.key),
        });
      }
    }
    const { earlier, latest } = splitExplorationOverflow(workChildren, WORK_OVERFLOW_VISIBLE);
    const forceShowEarlier = earlier.some((entry) => entry.matchesSelection || entry.isToolExpanded);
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
          expanded={expandedGroups.has(stretch.key)}
          onToggle={() => toggleGroup(stretch.key)}
          failurePreview={stoppedOnFailure ? getFailurePreview(last) : null}
          tail={tail}
          background={background}
          earlierCount={earlier.length}
          earlier={earlier.length > 0 ? earlier.map((entry) => entry.node) : null}
          forceShowEarlier={forceShowEarlier}
        >
          {latest.map((entry) => entry.node)}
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

  // Where each send stands, as the index of the row it goes before: an
  // anchored input where the server put it, a tail send among the live rows
  // (tailPosition) or below them.
  const splits = new Map<number, OutboxEntry[]>();
  const put = (at: number, entry: OutboxEntry) => {
    const sends = splits.get(at);
    if (sends) sends.push(entry);
    else splits.set(at, [entry]);
  };
  for (const entry of placedOutbox) put(placedIndex(entry), entry);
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

  const liveCalls: ReadonlySet<string> = new Set(live?.kind === "tool" ? live.calls.map((call) => call.key) : []);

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
      const done = stretchWithout(entry.stretch, liveCalls);
      for (const workItem of entry.stretch.items) rowIdByItem.set(timelineItemIdentity(workItem), LIVE_LINE_ID);
      for (const workItem of done?.items ?? []) rowIdByItem.set(timelineItemIdentity(workItem), rowId);
      if (done) rows.push(renderWork(done, entry.index, entry === tailStretch));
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
  // The line closes what the agent does: a send made at rest starts the work
  // on it, and one made while the agent works waits under it to be read.
  const lastSends = splits.get(filteredItems.length) ?? [];
  const line =
    live === undefined || !liveness ? null : <LiveLine key={LIVE_LINE_ID} step={live} liveness={liveness} provider={provider} agents={workers} turnStartMs={turnStartMs} />;
  for (const send of lastSends) if (!isBelowLine(send)) rows.push(renderOutboxEntry(send));
  if (line) rows.push(line);
  for (const send of lastSends) if (isBelowLine(send)) rows.push(renderOutboxEntry(send));
  return { rows, rowIdByItem, selectedWorkKey };
}
