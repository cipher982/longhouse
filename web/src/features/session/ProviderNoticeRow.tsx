import { useEffect, useState } from "react";
import { Link, useInRouterContext } from "react-router";
import {
  formatTime,
  isAntigravityAllTasksStopped,
  isRoutineStopNotice,
  summarizeApiError,
  summarizeProviderNotice,
  summarizeTaskNotification,
  summarizeTaskStream,
} from "@/shared/session/model";
import type { AgentEvent } from "@/shared/api/agents";

/**
 * A provider notification (a background job finishing, waiting-on-agents status,
 * or API retry notice) as one collapsed row in the Thinking row's vocabulary.
 */
export function ProviderNoticeRow({
  event,
  isSelected,
  recovered = false,
  subagentSessionId = null,
  stream,
  onContinue,
}: {
  event: AgentEvent;
  isSelected: boolean;
  recovered?: boolean;
  subagentSessionId?: string | null;
  /** Every notice of one background task, when it reported more than once. */
  stream?: readonly AgentEvent[];
  /** Offered on a reply cut off by sleep when it is the last thing in the session. */
  onContinue?: () => void;
}) {
  // Held here so a notice the reader opened stays open when the task's next
  // event arrives and the row becomes a stream. Unclassified provider errors
  // open by default while unrecovered so the provider's actual words are
  // visible instead of buried behind generic "Provider error" advice.
  const defaultExpanded =
    !(stream && stream.length > 0) &&
    !recovered &&
    event.api_error?.failure_class === "other";
  const [expanded, setExpanded] = useState(defaultExpanded);
  if (isAntigravityAllTasksStopped(event.task_notification as Record<string, unknown> | null | undefined)) {
    return (
      <SystemNoticesRow
        members={stream && stream.length > 0 ? stream : [event]}
        isSelected={isSelected}
      />
    );
  }
  if (stream && stream.length > 0) {
    return (
      <TaskStreamRow
        members={stream}
        isSelected={isSelected}
        subagentSessionId={subagentSessionId}
        expanded={expanded}
        setExpanded={setExpanded}
      />
    );
  }
  return (
    <SingleNoticeRow
      event={event}
      isSelected={isSelected}
      recovered={recovered}
      subagentSessionId={subagentSessionId}
      expanded={expanded}
      setExpanded={setExpanded}
      onContinue={onContinue}
    />
  );
}

function SystemNoticesRow({
  members,
  isSelected,
}: {
  members: readonly AgentEvent[];
  isSelected: boolean;
}) {
  const [open, setOpen] = useState(false);
  const first = members[0];
  const last = members[members.length - 1];
  const reasons = Array.from(
    new Set(
      members
        .map((member) => summarizeTaskNotification(member.task_notification ?? {}, member.content_text).title)
        .map((title) => title.replace(/^Background tasks stopped:\s*/i, "").trim())
        .filter(Boolean),
    ),
  );
  const noticeCount = `${members.length} ${members.length === 1 ? "notice" : "notices"}`;
  // The server marks a notice routine when the turn before it finished with
  // nothing running: agy was only restarted between turns, nothing was stopped.
  const routine = members.every((member) => isRoutineStopNotice(member.task_notification));
  const hint = routine
    ? `${noticeCount} · agy restarted between turns, nothing was running`
    : reasons.length > 0
      ? `${noticeCount} · ${reasons.join(", ")}`
      : noticeCount;
  const bodyId = `system-notices-body-${first.id}`;
  return (
    <div
      id={`event-${first.id}`}
      className={`tl-reasoning tl-reasoning--notice tl-system-notices${routine ? " tl-system-notices--routine" : ""}${isSelected ? " is-selected" : ""}${open ? " is-expanded" : ""}`}
      data-testid="session-system-notices"
      data-routine={routine ? "true" : undefined}
      data-row-kind="provider-notification"
    >
      <button
        type="button"
        className="tl-reasoning__head"
        aria-expanded={open}
        aria-controls={bodyId}
        aria-label={`${open ? "Collapse" : "Expand"} system messages, ${hint}`}
        onClick={() => setOpen((value) => !value)}
      >
        <span className={`tl-reasoning__chev${open ? " is-open" : ""}`} aria-hidden="true">›</span>
        <span className="tl-reasoning__label">System messages</span>
        <span className="tl-reasoning__summary">{hint}</span>
        <span className="tl-reasoning__time" title={formatTime(last.timestamp)}>{formatTime(last.timestamp)}</span>
      </button>
      {open ? (
        <div id={bodyId} className="tl-system-notices__body">
          {members.map((member) => {
            const notice = member.task_notification as Record<string, unknown> | null | undefined;
            const title = summarizeTaskNotification(notice ?? {}, member.content_text).title;
            const innerAt = typeof notice?.noticed_at === "string" ? notice.noticed_at : null;
            return (
              <div key={String(member.id)} className="tl-system-notice" data-testid="session-system-notice">
                <div className="tl-system-notice__head">
                  <span className="tl-system-notice__kind">SYSTEM</span>
                  <span className="tl-system-notice__time" title={title}>
                    {innerAt ? `dated ${formatTime(innerAt)}` : formatTime(member.timestamp)}
                  </span>
                  <span className="tl-system-notice__title">{title}</span>
                </div>
                <pre className="tl-reasoning__body tl-reasoning__output" data-testid="session-system-notice-raw">
                  {member.content_text}
                </pre>
                {notice ? (
                  <pre className="tl-system-notice__fact" data-testid="session-system-notice-fact">
                    {JSON.stringify(notice)}
                  </pre>
                ) : null}
              </div>
            );
          })}
        </div>
      ) : null}
    </div>
  );
}

function timeRange(first: string, last: string): string {
  const from = formatTime(first);
  const to = formatTime(last);
  return from === to ? from : `${from}–${to}`;
}

/**
 * One background task's notices as one row: a Monitor that fired 33 times
 * reads "Monitor · name · 33 events · 17:48–18:01" with its newest line
 * under it, and opens to every event. A link to any of its events opens it.
 */
function TaskStreamRow({
  members,
  isSelected,
  subagentSessionId,
  expanded,
  setExpanded,
}: {
  members: readonly AgentEvent[];
  isSelected: boolean;
  subagentSessionId: string | null;
  expanded: boolean;
  setExpanded: (open: boolean | ((open: boolean) => boolean)) => void;
}) {
  const [openEntries, setOpenEntries] = useState<ReadonlySet<string>>(new Set());
  const inRouter = useInRouterContext();
  useEffect(() => {
    if (isSelected) setExpanded(true);
  }, [isSelected, setExpanded]);
  const first = members[0];
  const stream = summarizeTaskStream(members);
  const bodyId = `task-stream-body-${first.id}`;
  const statusClass = stream.status ? ` is-status-${stream.status}` : "";
  const countLabel = `${stream.count} ${stream.count === 1 ? "event" : "events"}`;
  const toggleEntry = (id: string) =>
    setOpenEntries((current) => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  return (
    <div
      id={`event-${first.id}`}
      className={`tl-reasoning tl-reasoning--notice tl-task-notice tl-task-stream${statusClass}${isSelected ? " is-selected" : ""}${expanded ? " is-expanded" : ""}`}
      data-testid="session-task-stream"
      data-row-kind="provider-notification"
    >
      <div className="tl-task-notice__row">
        <button
          type="button"
          className="tl-reasoning__head"
          aria-expanded={expanded}
          aria-controls={bodyId}
          aria-label={`${expanded ? "Collapse" : "Expand"} ${stream.label}, ${countLabel}`}
          onClick={() => setExpanded((value) => !value)}
        >
          <span className={`tl-reasoning__chev${expanded ? " is-open" : ""}`} aria-hidden="true">›</span>
          <span className="tl-task-notice__dot" aria-hidden="true" />
          {stream.kind ? <span className="tl-task-stream__kind">{stream.kind}</span> : null}
          <span className="tl-reasoning__label">{stream.label}</span>
          <span className="tl-task-notice__meta">{countLabel}</span>
          <span className="tl-reasoning__time" title={`${formatTime(stream.firstAt)} to ${formatTime(stream.lastAt)}`}>
            {timeRange(stream.firstAt, stream.lastAt)}
          </span>
        </button>
        {subagentSessionId ? (
          inRouter ? (
            <Link
              className="tl-task-notice__open-link"
              to={`/timeline/${subagentSessionId}`}
              title="Open subagent session"
              aria-label="Open subagent session"
            >
              ↗
            </Link>
          ) : (
            <a
              className="tl-task-notice__open-link"
              href={`/timeline/${subagentSessionId}`}
              title="Open subagent session"
              aria-label="Open subagent session"
            >
              ↗
            </a>
          )
        ) : null}
      </div>
      {stream.latest ? (
        <div className="tl-task-stream__latest" data-testid="session-task-stream-latest">
          {stream.latest}
        </div>
      ) : null}
      {expanded ? (
        <ol id={bodyId} className="tl-task-stream__events" data-testid="session-task-stream-events">
          {stream.entries.map((entry) => {
            const open = openEntries.has(entry.id);
            return (
              <li key={entry.id} id={`task-stream-entry-${entry.id}`} className="tl-task-stream__event">
                <span className="tl-task-stream__time">{formatTime(entry.timestamp)}</span>
                {entry.body ? (
                  <button
                    type="button"
                    className="tl-task-stream__line tl-task-stream__line--more"
                    aria-expanded={open}
                    onClick={() => toggleEntry(entry.id)}
                  >
                    {entry.line}
                  </button>
                ) : (
                  <span className="tl-task-stream__line">{entry.line}</span>
                )}
                {entry.repeat > 1 ? <span className="tl-task-stream__repeat">×{entry.repeat}</span> : null}
                {entry.body && open ? <pre className="tl-task-stream__body">{entry.body}</pre> : null}
              </li>
            );
          })}
        </ol>
      ) : null}
    </div>
  );
}

function SingleNoticeRow({
  event,
  isSelected,
  recovered,
  subagentSessionId,
  expanded,
  setExpanded,
  onContinue,
}: {
  event: AgentEvent;
  isSelected: boolean;
  recovered: boolean;
  subagentSessionId: string | null;
  expanded: boolean;
  setExpanded: (open: boolean | ((open: boolean) => boolean)) => void;
  onContinue?: () => void;
}) {
  const inRouter = useInRouterContext();

  if (event.machine_sleep) {
    const { machine, slept_at: sleptAt, woke_at: wokeAt } = event.machine_sleep;
    const minutes = Math.max(1, Math.round((Date.parse(wokeAt) - Date.parse(sleptAt)) / 60_000));
    const hours = Math.floor(minutes / 60);
    const duration =
      hours === 0 ? `${minutes} min` : minutes % 60 === 0 ? `${hours} h` : `${hours} h ${minutes % 60} min`;
    return (
      <div
        id={`event-${event.id}`}
        className={`tl-reasoning tl-reasoning--notice tl-machine-sleep${isSelected ? " is-selected" : ""}`}
        data-testid="session-machine-sleep"
        data-row-kind="provider-notification"
      >
        <div className="tl-reasoning__head">
          <span className="tl-reasoning__chev" aria-hidden="true">☾</span>
          <span className="tl-reasoning__label">
            {machine?.trim() || "The machine"} was asleep {timeRange(sleptAt, wokeAt)}
          </span>
          <span className="tl-reasoning__summary">{duration}</span>
        </div>
      </div>
    );
  }

  if (event.waiting_background_agents != null && event.waiting_background_agents > 0) {
    const count = event.waiting_background_agents;
    const label = `Waiting for ${count} background ${count === 1 ? "agent" : "agents"} to finish`;
    return (
      <div
        id={`event-${event.id}`}
        className={`tl-reasoning tl-reasoning--notice tl-waiting-agents${isSelected ? " is-selected" : ""}`}
        data-testid="session-waiting-background-agents"
        data-row-kind="provider-notification"
      >
        <div className="tl-reasoning__head">
          <span className="tl-task-notice__dot tl-task-notice__dot--waiting" aria-hidden="true" />
          <span className="tl-reasoning__label">{label}</span>
          <span className="tl-reasoning__summary" />
          <span className="tl-reasoning__time" title={formatTime(event.timestamp)}>{formatTime(event.timestamp)}</span>
        </div>
      </div>
    );
  }

  if (event.task_notification) {
    const summary = summarizeTaskNotification(event.task_notification, event.content_text);
    const bodyId = `provider-notice-body-${event.id}`;
    const hasResult = summary.result !== null;
    const statusClass = summary.status ? ` is-status-${summary.status}` : "";
    const className = `tl-reasoning tl-reasoning--notice tl-task-notice${statusClass}${isSelected ? " is-selected" : ""}${expanded ? " is-expanded" : ""}`;
    const time = <span className="tl-reasoning__time" title={formatTime(event.timestamp)}>{formatTime(event.timestamp)}</span>;
    const openLink = subagentSessionId ? (
      inRouter ? (
        <Link
          className="tl-task-notice__open-link"
          to={`/timeline/${subagentSessionId}`}
          title="Open subagent session"
          aria-label="Open subagent session"
          data-testid="session-task-notification-open"
        >
          ↗
        </Link>
      ) : (
        <a
          className="tl-task-notice__open-link"
          href={`/timeline/${subagentSessionId}`}
          title="Open subagent session"
          aria-label="Open subagent session"
          data-testid="session-task-notification-open"
        >
          ↗
        </a>
      )
    ) : null;

    const head = hasResult ? (
      <button
        type="button"
        className="tl-reasoning__head"
        aria-expanded={expanded}
        aria-controls={bodyId}
        aria-label={`${expanded ? "Collapse" : "Expand"} ${summary.title}`}
        onClick={() => setExpanded((value) => !value)}
      >
        <span className={`tl-reasoning__chev${expanded ? " is-open" : ""}`} aria-hidden="true">›</span>
        <span className="tl-task-notice__dot" aria-hidden="true" />
        {summary.kind ? <span className="tl-task-stream__kind">{summary.kind}</span> : null}
        <span className="tl-reasoning__label">{summary.title}</span>
        {summary.meta ? <span className="tl-task-notice__meta">{summary.meta}</span> : null}
        {summary.note ? <span className="tl-task-notice__note">{summary.note}</span> : null}
        {time}
      </button>
    ) : (
      <div className="tl-reasoning__head">
        <span className="tl-task-notice__dot" aria-hidden="true" />
        {summary.kind ? <span className="tl-task-stream__kind">{summary.kind}</span> : null}
        <span className="tl-reasoning__label">{summary.title}</span>
        {summary.meta ? <span className="tl-task-notice__meta">{summary.meta}</span> : null}
        {summary.note ? <span className="tl-task-notice__note">{summary.note}</span> : null}
        {time}
      </div>
    );

    return (
      <div
        id={`event-${event.id}`}
        className={className}
        data-testid="session-task-notification"
        data-row-kind="provider-notification"
      >
        {openLink ? (
          <div className="tl-task-notice__row">
            {head}
            {openLink}
          </div>
        ) : (
          head
        )}
        {summary.entries.length > 1 ? (
          <ul className="tl-task-notice__entries">
            {summary.entries.map((entry, idx) => (
              <li key={`${entry.taskId ?? "item"}-${idx}`} className="tl-task-notice__entry">
                <span className="tl-task-notice__entry-summary">{entry.summary}</span>
                {entry.meta ? <span className="tl-task-notice__entry-meta">{entry.meta}</span> : null}
                {entry.note ? <span className="tl-task-notice__entry-note">{entry.note}</span> : null}
              </li>
            ))}
          </ul>
        ) : null}
        {expanded && summary.result !== null ? (
          <pre
            id={bodyId}
            className="tl-reasoning__body tl-reasoning__output tl-task-notice__result"
            data-testid="session-task-notification-result"
          >
            {summary.result}
          </pre>
        ) : null}
      </div>
    );
  }

  if (event.api_error) {
    const apiNotice = summarizeApiError(event.api_error, event.content_text);
    const bodyId = `provider-notice-body-${event.id}`;
    const hasDetails = apiNotice.detail !== null;
    const className = `tl-reasoning tl-reasoning--notice tl-api-error${recovered ? " tl-api-error--recovered" : ""}${isSelected ? " is-selected" : ""}${expanded ? " is-expanded" : ""}`;
    // A reply cut off by sleep shows when it was cut, not when the provider
    // wrote the error down after waking.
    const shownAt = apiNotice.cutOffAt ?? event.timestamp;
    const time = <span className="tl-reasoning__time" title={formatTime(shownAt)}>{formatTime(shownAt)}</span>;

    return (
      <div
        id={`event-${event.id}`}
        className={className}
        data-testid="session-api-error-notice"
        data-row-kind="provider-notification"
      >
        {hasDetails ? (
          <button
            type="button"
            className="tl-reasoning__head"
            aria-expanded={expanded}
            aria-controls={bodyId}
            aria-label={`${expanded ? "Collapse" : "Expand"} ${apiNotice.title}`}
            onClick={() => setExpanded((value) => !value)}
          >
            <span className={`tl-reasoning__chev${expanded ? " is-open" : ""}`} aria-hidden="true">›</span>
            {apiNotice.badge ? <span className="tl-api-error__badge">{apiNotice.badge}</span> : null}
            <span className="tl-reasoning__label">{apiNotice.title}</span>
            {time}
          </button>
        ) : (
          <div className="tl-reasoning__head">
            <span className="tl-reasoning__chev" aria-hidden="true">{recovered ? "↻" : "!"}</span>
            {apiNotice.badge ? <span className="tl-api-error__badge">{apiNotice.badge}</span> : null}
            <span className="tl-reasoning__label">{apiNotice.title}</span>
            {time}
          </div>
        )}
        {apiNotice.sentence !== null || (onContinue && apiNotice.failureClass === "machine_slept") ? (
          <div className="tl-api-error__advice" data-testid="session-api-error-advice">
            {apiNotice.sentence !== null ? <span className="tl-api-error__sentence">{apiNotice.sentence}</span> : null}
            {onContinue && apiNotice.failureClass === "machine_slept" ? (
              <button
                type="button"
                className="tl-api-error__action"
                data-testid="session-api-error-continue"
                onClick={onContinue}
              >
                Continue
              </button>
            ) : null}
          </div>
        ) : null}
        {expanded && apiNotice.detail !== null ? (
          <pre id={bodyId} className="tl-reasoning__body tl-reasoning__output" data-testid="session-api-error-detail">
            {apiNotice.detail}
          </pre>
        ) : null}
      </div>
    );
  }

  const { title, hint, body } = summarizeProviderNotice(event.content_text);
  const bodyId = `provider-notice-body-${event.id}`;
  const className = `tl-reasoning tl-reasoning--notice${isSelected ? " is-selected" : ""}${expanded ? " is-expanded" : ""}`;
  const time = <span className="tl-reasoning__time" title={formatTime(event.timestamp)}>{formatTime(event.timestamp)}</span>;

  return (
    <div
      id={`event-${event.id}`}
      className={className}
      data-testid="session-provider-notification"
      data-row-kind="provider-notification"
    >
      {body === null ? (
        <div className="tl-reasoning__head">
          <span className="tl-reasoning__chev" aria-hidden="true">•</span>
          <span className="tl-reasoning__label">{title}</span>
          <span className="tl-reasoning__summary" />
          {time}
        </div>
      ) : (
        <button
          type="button"
          className="tl-reasoning__head"
          aria-expanded={expanded}
          aria-controls={bodyId}
          aria-label={`${expanded ? "Collapse" : "Expand"} ${title}`}
          onClick={() => setExpanded((value) => !value)}
        >
          <span className={`tl-reasoning__chev${expanded ? " is-open" : ""}`} aria-hidden="true">›</span>
          <span className="tl-reasoning__label">{title}</span>
          <span className="tl-reasoning__summary">{expanded ? null : hint}</span>
          {time}
        </button>
      )}
      {expanded && body !== null ? (
        <pre id={bodyId} className="tl-reasoning__body tl-reasoning__output" data-testid="session-provider-notification-body">
          {body}
        </pre>
      ) : null}
    </div>
  );
}
