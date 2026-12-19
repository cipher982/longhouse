import { useEffect, useState } from "react";
import type { ActivityGroup, ToolInteraction } from "@/shared/session/model";
import {
  formatActivitySummary,
  formatEditStat,
  getActivityGroupTiming,
  getEditStat,
  getFailurePreview,
  getInteractionDisplayInfo,
  getLiveToolOutputPreview,
  getToolDuration,
  getToolExitCode,
  getToolInputRecord,
  getToolIntentLabel,
  getToolOutputPreview,
  getToolSummary,
  getToolTargetText,
  getToolTier,
  isAgentLaunchInteraction,
  isAgentToolInteraction,
  isEditInteraction,
  isOutsideActiveContext,
  isToolIntentAuthored,
  isToolInteractionDropped,
  isToolInteractionFailed,
  isToolInteractionRunning,
  splitExplorationOverflow,
} from "@/shared/session/model";
import { useToolBodyPrefetch } from "../liteBodies";
import { RowHead, TargetAside } from "../RowHead";
import { RunningCallRow, useTimelineLiveness } from "../RunningCallRow";
import { isAskUserQuestion, nonEmptyText, normalizeTranscriptQuestions } from "./timelineHelpers";
import { SubagentNode, ToolDetail, ToolOutputPreview } from "./TimelineToolDetail";

function ActionCard({
  interaction,
  rowId,
  expanded,
  isSelected,
  onSelect,
  onToggleExpand,
  renderMedia,
  trail = false,
  suppressOutputPreview = false,
}: {
  interaction: ToolInteraction;
  rowId: string;
  expanded: boolean;
  isSelected: boolean;
  onSelect: () => void;
  onToggleExpand: () => void;
  renderMedia: boolean;
  trail?: boolean;
  suppressOutputPreview?: boolean;
}) {
  const info = getInteractionDisplayInfo(interaction);
  const intent = getToolIntentLabel(interaction);
  // A purpose the agent wrote reads as prose and names the step on its own;
  // a target built from the arguments keeps the tool's name and mono face.
  const purpose = intent !== null && isToolIntentAuthored(interaction);
  const summary = getToolSummary(interaction);
  const exitCode = getToolExitCode(interaction);
  const duration = getToolDuration(interaction.callEvent, interaction.resultEvent);
  const dropped = isToolInteractionDropped(interaction);
  const pending = isToolInteractionRunning(interaction);
  const isAgent = isAgentToolInteraction(interaction);
  const launchesAgent = isAgent || isAgentLaunchInteraction(interaction);
  const inputRecord = getToolInputRecord(interaction.callEvent?.tool_input_json);
  const agentType = launchesAgent
    ? (inputRecord?.subagent_type as string | undefined)
    : undefined;
  const outside =
    isOutsideActiveContext(interaction.callEvent) || isOutsideActiveContext(interaction.resultEvent);

  // One predicate drives exclusion from grouping, styling, the chip, and the
  // preview. Keying styling off `exitCode` alone let structured failures render
  // as successes even though grouping had already rejected them.
  const failed = isToolInteractionFailed(interaction);
  const failurePreview = getFailurePreview(interaction);
  // A trailing call or one unpacked from a multi-call work run never opens its
  // own output preview: the row stays scannable and the full output is one click
  // away. Failures always keep their preview.
  const outputPreview = failed || trail || suppressOutputPreview ? null : getToolOutputPreview(interaction);
  // Only edits get a diff stat: a non-edit input that happens to carry a path
  // must keep its normal summary.
  const editLabel = isEditInteraction(interaction) ? formatEditStat(getEditStat(interaction)) : null;
  const statusTone = dropped ? "error" : pending ? "pending" : failed ? "error" : "ok";
  const statusClass = pending
    ? " tl-action--pending"
    : dropped
      ? " tl-action--dropped"
      : failed
        ? " tl-action--error"
        : "";

  const detailId = `${rowId}-detail`;
  const bodyPrefetch = useToolBodyPrefetch(interaction);

  return (
    <div
      id={rowId}
      data-testid="session-timeline-row"
      data-row-kind="tool"
      data-tool-tier="action"
      data-status={statusTone}
      className={`tl-action${statusClass}${isSelected ? " is-selected" : ""}${expanded ? " is-expanded" : ""}${isAgent ? " tl-action--agent" : ""}${trail ? " tl-trail" : ""}${purpose ? " tl-action--purpose" : ""}`}
    >
      <RowHead
        className="tl-action__head"
        {...bodyPrefetch}
        onActivate={() => {
          onSelect();
          onToggleExpand();
        }}
        aria-expanded={expanded}
        aria-controls={detailId}
        aria-label={purpose && intent ? `${agentType || info.displayName}: ${intent}` : undefined}
      >
        <span className="tl-action__icon" style={{ color: info.color }}>{info.icon}</span>
        {(trail && intent) || (purpose && !launchesAgent) ? null : (
          <span
            className="tl-action__name"
            {...{ elementtiming: "longhouse-session-timeline-row" }}
          >
            {agentType || info.displayName}
          </span>
        )}
        {info.mcpNamespace ? <span className="tl-action__ns">{info.mcpNamespace}</span> : null}
        <span className="tl-action__summary" title={purpose ? undefined : (getToolTargetText(interaction) ?? undefined)}>
          {intent ? (
            intent
          ) : editLabel ? (
            <span className="tl-action__edit-stat" data-testid="tool-edit-stat">{editLabel}</span>
          ) : (
            summary || (dropped ? "dropped" : pending ? "running…" : failed ? "failed" : "")
          )}
        </span>
        {purpose ? <TargetAside target={getToolTargetText(interaction)} text={intent} /> : null}
        <span className="tl-action__meta">
          {intent && editLabel ? (
            <span className="tl-action__edit-stat" data-testid="tool-edit-stat">{editLabel}</span>
          ) : null}
          {failed ? (
            <span className="tl-chip tl-chip--error">
              {exitCode != null && exitCode !== 0 ? `exit ${exitCode}` : "failed"}
            </span>
          ) : null}
          {pending ? <span className="tl-chip tl-chip--pending">running</span> : null}
          {dropped ? <span className="tl-chip tl-chip--warning">dropped</span> : null}
          {outside ? <span className="tl-chip tl-chip--warning">outside</span> : null}
          {duration ? <span className="tl-action__time">{duration}</span> : null}
          <span className={`tl-action__chev${expanded ? " is-open" : ""}`} aria-hidden="true">›</span>
        </span>
      </RowHead>
      {!expanded && failurePreview ? <ToolOutputPreview text={failurePreview} failed pending={pending} /> : null}
      {!expanded && !failurePreview && outputPreview ? <ToolOutputPreview text={outputPreview} pending={pending} /> : null}
      <SubagentNode interaction={interaction} />
      {expanded ? (
        <div id={detailId}>
          <ToolDetail interaction={interaction} renderMedia={renderMedia} />
        </div>
      ) : null}
    </div>
  );
}

function ContextLine({
  interaction,
  rowId,
  expanded,
  isSelected,
  onSelect,
  onToggleExpand,
  renderMedia,
  trail = false,
}: {
  interaction: ToolInteraction;
  rowId: string;
  expanded: boolean;
  isSelected: boolean;
  onSelect: () => void;
  onToggleExpand: () => void;
  renderMedia: boolean;
  trail?: boolean;
}) {
  const info = getInteractionDisplayInfo(interaction);
  const summary = getToolSummary(interaction);
  // An authored purpose reads as prose on a context row too (OMP writes one
  // on its reads and searches); the literal target stays on hover.
  const purpose = isToolIntentAuthored(interaction);
  const target = getToolTargetText(interaction);
  const duration = getToolDuration(interaction.callEvent, interaction.resultEvent);
  const dropped = isToolInteractionDropped(interaction);
  const pending = isToolInteractionRunning(interaction);
  // A failed read or search keeps its context-row size but carries the same
  // error chip an action card does, so a failure never reads as a success.
  const failed = !dropped && !pending && isToolInteractionFailed(interaction);
  const statusTone = dropped || failed ? "error" : pending ? "pending" : "ok";
  const statusClass = pending
    ? " tl-context--pending"
    : dropped
      ? " tl-context--dropped"
      : failed
        ? " tl-context--error"
        : "";

  const detailId = `${rowId}-detail`;
  const bodyPrefetch = useToolBodyPrefetch(interaction);
  return (
    <div
      id={rowId}
      data-testid="session-timeline-row"
      data-row-kind="tool"
      data-tool-tier="context"
      data-status={statusTone}
      className={`tl-context${statusClass}${isSelected ? " is-selected" : ""}${expanded ? " is-expanded" : ""}${trail ? " tl-trail" : ""}${purpose ? " tl-context--purpose" : ""}`}
    >
      <RowHead
        className="tl-context__head"
        {...bodyPrefetch}
        onActivate={() => {
          onSelect();
          onToggleExpand();
        }}
        aria-expanded={expanded}
        aria-controls={detailId}
      >
        <span
          className="tl-context__label"
          style={{ color: info.color }}
          {...{ elementtiming: "longhouse-session-timeline-row" }}
        >
          {info.displayName}
        </span>
        <span className="tl-context__summary" title={purpose ? undefined : (target ?? undefined)}>
          {summary || (dropped ? "dropped" : pending ? "running…" : failed ? "failed" : "")}
        </span>
        {purpose ? <TargetAside target={target} text={summary} /> : null}
        <span className="tl-context__meta">
          {failed ? <span className="tl-chip tl-chip--error">failed</span> : null}
          {pending ? <span className="tl-chip tl-chip--pending">running</span> : null}
          {dropped ? <span className="tl-chip tl-chip--warning">dropped</span> : null}
          {duration ? <span className="tl-context__time">{duration}</span> : null}
          <span className={`tl-context__chev${expanded ? " is-open" : ""}`} aria-hidden="true">›</span>
        </span>
      </RowHead>
      {expanded ? (
        <div id={detailId}>
          <ToolDetail interaction={interaction} renderMedia={renderMedia} />
        </div>
      ) : null}
    </div>
  );
}

/** The first call's own words for what it was doing, with a count of the rest. */
function firstIntentLabel(interactions: ToolInteraction[]): string | null {
  const calls = interactions.filter((interaction) => !isEditInteraction(interaction));
  const first = calls.map(getToolIntentLabel).find((intent): intent is string => Boolean(intent));
  if (!first) return null;
  const rest = calls.length - 1;
  return rest > 0 ? `${first} +${rest}` : first;
}

export function ActivityChip({
  group,
  rowId,
  expanded,
  isSelected,
  expandedInteractionKeys,
  onSelect,
  onToggleExpand,
  onToggleInteraction,
  renderMedia,
  trail = false,
}: {
  group: ActivityGroup;
  rowId: string;
  expanded: boolean;
  isSelected: boolean;
  /** Full expanded set — grouped children are multi-open, like standalone rows. */
  expandedInteractionKeys: Set<string>;
  onSelect: () => void;
  onToggleExpand: () => void;
  onToggleInteraction: (key: string) => void;
  renderMedia: boolean;
  trail?: boolean;
}) {
  const [showEarlier, setShowEarlier] = useState(false);
  const summary = formatActivitySummary(group.interactions) || "Activity";
  // Trailing a thought, the line leads with what the agent said it was doing
  // (OMP `i`, Claude Bash `description`) and keeps the mechanics as the dim
  // tail. Edits are pulled onto their own lines: a file change is the work
  // product and stays legible without a click.
  const intent = trail ? firstIntentLabel(group.interactions) : null;
  const edits = trail ? group.interactions.filter(isEditInteraction) : [];
  const mechanics = trail
    ? formatActivitySummary(group.interactions.filter((interaction) => !isEditInteraction(interaction)))
    : "";
  const timing = getActivityGroupTiming(group);
  const { earlier, latest } = splitExplorationOverflow(group.interactions);
  const visibleInteractions = showEarlier ? group.interactions : latest;

  useEffect(() => {
    if (!expanded) setShowEarlier(false);
  }, [expanded]);

  useEffect(() => {
    if (expandedInteractionKeys.size === 0) return;
    if (earlier.some((interaction) => expandedInteractionKeys.has(interaction.key))) {
      setShowEarlier(true);
    }
  }, [earlier, expandedInteractionKeys]);

  return (
    <div
      id={rowId}
      data-testid="session-timeline-row"
      data-row-kind="activity-group"
      className={`tl-noise${isSelected ? " is-selected" : ""}${expanded ? " is-expanded" : ""}${trail ? " tl-trail" : ""}`}
    >
      <RowHead
        className="tl-noise__head"
        onActivate={() => {
          onSelect();
          onToggleExpand();
        }}
        aria-expanded={expanded}
        aria-controls={`${rowId}-list`}
      >
        {trail ? <span className="tl-trail__glyph" aria-hidden="true">$</span> : null}
        <span
          className="tl-noise__summary"
          {...{ elementtiming: "longhouse-session-timeline-row" }}
        >
          {trail ? (intent ?? (mechanics || summary)) : summary}
        </span>
        {trail && intent && mechanics ? <span className="tl-trail__mechanics">{mechanics}</span> : null}
        <span className="tl-noise__time">{trail ? (timing.duration ?? "") : (timing.duration ?? timing.time)}</span>
        <span className={`tl-noise__chev${expanded ? " is-open" : ""}`} aria-hidden="true">›</span>
      </RowHead>
      {!expanded && edits.length > 0 ? (
        <div className="tl-trail__edits" data-testid="trail-edits">
          {edits.map((interaction) => {
            const stat = getEditStat(interaction);
            return (
              <div key={interaction.key} className="tl-trail__edit">
                <span className="tl-trail__glyph" aria-hidden="true">✎</span>
                <span className="tl-trail__edit-path">{stat.fileName ?? getToolSummary(interaction)}</span>
                {stat.hasStat ? (
                  <span className="tl-trail__edit-stat">+{stat.added} −{stat.removed}</span>
                ) : null}
              </div>
            );
          })}
        </div>
      ) : null}
      {expanded ? (
        <div className="tl-noise__list" id={`${rowId}-list`}>
          {!showEarlier && earlier.length > 0 ? (
            <button
              type="button"
              className="tl-noise__earlier"
              onClick={() => setShowEarlier(true)}
            >
              Show {earlier.length} earlier
            </button>
          ) : null}
          {visibleInteractions.map((interaction) => {
            const info = getInteractionDisplayInfo(interaction);
            const intent = getToolIntentLabel(interaction);
            const sum = getToolSummary(interaction);
            const isOpen = expandedInteractionKeys.has(interaction.key);
            // Distinct per-child IDs so focus, deep links, and keyboard nav can
            // address one diff instead of the whole group.
            const childId = `${rowId}-child-${interaction.key}`;
            const childDetailId = `${childId}-detail`;
            const editLabel = isEditInteraction(interaction)
              ? formatEditStat(getEditStat(interaction))
              : null;
            return (
              <div
                key={interaction.key}
                id={childId}
                className={`tl-noise__item${isOpen ? " is-expanded" : ""}`}
              >
                <button
                  type="button"
                  className="tl-noise__item-head"
                  onClick={() => onToggleInteraction(interaction.key)}
                  aria-expanded={isOpen}
                  aria-controls={childDetailId}
                >
                  <span className="tl-noise__item-label" style={{ color: info.color }}>
                    {info.displayName}
                  </span>
                  <span className="tl-noise__item-summary">{intent || editLabel || sum || "-"}</span>
                </button>
                {isOpen ? (
                  <div id={childDetailId}>
                    <ToolDetail interaction={interaction} renderMedia={renderMedia} />
                  </div>
                ) : null}
              </div>
            );
          })}
        </div>
      ) : null}
    </div>
  );
}

// Claude Code wraps an AskUserQuestion result in fixed boilerplate. The card
// has to say what the user chose, not repeat the wrapper, so strip the two
// known sentences and keep whatever the provider put between them.
const QUESTION_ANSWER_PREFIX = "Your questions have been answered:";
const QUESTION_ANSWER_SUFFIX = "You can now continue with these answers in mind.";

function questionAnswerText(resultText: string): string {
  let text = resultText.trim();
  if (text.startsWith(QUESTION_ANSWER_PREFIX)) {
    text = text.slice(QUESTION_ANSWER_PREFIX.length).trim();
  }
  if (text.endsWith(QUESTION_ANSWER_SUFFIX)) {
    text = text.slice(0, -QUESTION_ANSWER_SUFFIX.length).trim();
  }
  return text;
}

function AskUserQuestionRow({ interaction, rowId }: { interaction: ToolInteraction; rowId: string }) {
  const rawInput = getToolInputRecord(interaction.callEvent?.tool_input_json);
  const questions = normalizeTranscriptQuestions(rawInput);
  const title = questions[0]?.header || "Question";
  const resultText = nonEmptyText(interaction.resultEvent?.tool_output_text);
  const answered = resultText != null;
  const status = answered ? "answered" : "waiting";
  const answer = resultText ? questionAnswerText(resultText) : null;

  return (
    <article
      id={rowId}
      data-testid="session-question-row"
      data-row-kind="question"
      data-status={status}
      className="tl-question"
    >
      <div className="tl-question__head">
        <span className="tl-question__eyebrow">{answered ? "Answered" : "Needs answer"}</span>
        <h3>{title}</h3>
        <p>{answered ? "Answered in the original session." : "Answer this in the terminal."}</p>
      </div>
      {answer ? (
        <div className="tl-question__answer" data-testid="session-question-answer">
          <span className="tl-question__answer-text">{answer}</span>
        </div>
      ) : null}
      {questions.length > 0 ? (
        <div className="tl-question__items">
          {questions.map((question) => (
            <section key={question.id} className="tl-question__item">
              {question.header && question.header !== title ? (
                <div className="tl-question__header">{question.header}</div>
              ) : null}
              <div className="tl-question__text">{question.question}</div>
              {question.options.length > 0 ? (
                <div className="tl-question__options" aria-label="Answer options">
                  {question.options.map((option, index) => (
                    <div
                      key={`${question.id}-${option.label}-${index}`}
                      className={`tl-question__option${resultText?.includes(option.label) ? " is-selected" : ""}`}
                      aria-disabled="true"
                    >
                      <span className="tl-question__option-label">{option.label}</span>
                      {option.description ? (
                        <span className="tl-question__option-description">{option.description}</span>
                      ) : null}
                    </div>
                  ))}
                </div>
              ) : null}
            </section>
          ))}
        </div>
      ) : (
        <div className="tl-question__text">Waiting for your answer.</div>
      )}
    </article>
  );
}

export function ToolRow(props: {
  interaction: ToolInteraction;
  rowId: string;
  expanded: boolean;
  isSelected: boolean;
  onSelect: () => void;
  onToggleExpand: () => void;
  renderMedia: boolean;
  /** Trails a thought: one dim line, no output preview unless it failed. */
  trail?: boolean;
  /** Unpacked inside a work stretch: stay one line until clicked (failures keep previews). */
  suppressOutputPreview?: boolean;
}) {
  const { liveness } = useTimelineLiveness();
  if (liveness && isToolInteractionRunning(props.interaction) && !isAskUserQuestion(props.interaction)) {
    // Outside a narrated step a settled call shows its output in a fixed well;
    // the running call fills the same well, so the result lands in place.
    const live = props.trail ? null : getLiveToolOutputPreview(props.interaction);
    return (
      <RunningCallRow
        {...props}
        detail={<ToolDetail interaction={props.interaction} renderMedia={props.renderMedia} />}
        preview={live ? <ToolOutputPreview text={live} pending /> : null}
      />
    );
  }
  if (isAskUserQuestion(props.interaction)) {
    return <AskUserQuestionRow interaction={props.interaction} rowId={props.rowId} />;
  }
  const tier = getToolTier(props.interaction);
  if (tier === "context" || tier === "noise") {
    // A solo noise tool renders identically to a context line — one row
    // is already compact, no need for the chip/expand wrapper.
    return <ContextLine {...props} />;
  }
  return <ActionCard {...props} />;
}
