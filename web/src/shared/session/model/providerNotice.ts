/**
 * A provider notification is a system row the provider itself displays: a
 * background job finishing (OMP/Pi `custom_message`, Claude task notification).
 * Its served text is a header line followed by the job's own output, which
 * can run to 2000 characters. The transcript shows it as one collapsed row,
 * same shape as the Thinking row: the header as the label, the first line of
 * output as the hint, the full text behind a tap.
 *
 * The web timeline and the iOS transcript document both call this, so the two
 * clients cannot disagree about what a notice says.
 */

const TITLE_MAX_CHARS = 120;
const HINT_MAX_CHARS = 90;
/** The server's elision marker between a long output's header and its tail. */
const ELISION_LINE = "…";

export interface ProviderNoticeSummary {
  /** The row label: the header line, without its closing period. */
  title: string;
  /** First line of output plus how many more follow; null for a bare header. */
  hint: string | null;
  /** What expanding reveals, verbatim; null when the title already says it all. */
  body: string | null;
}

const XML_ENTITY_RE = /&(amp|lt|gt|quot|apos|#\d+|#x[0-9a-fA-F]+);/g;
const XML_NAMED_ENTITIES: Record<string, string> = {
  amp: "&",
  lt: "<",
  gt: ">",
  quot: '"',
  apos: "'",
};

/**
 * Single-pass XML entity decode for display-layer summary text (fixes already-
 * stored historical facts that were ingested before parser-side decoding).
 * Never run on verbatim `<pre>` output bodies.
 */
export function decodeXmlEntities(text: string): string {
  if (!text.includes("&")) return text;
  return text.replace(XML_ENTITY_RE, (full, token: string) => {
    if (token in XML_NAMED_ENTITIES) return XML_NAMED_ENTITIES[token];
    const code = token.startsWith("#x") || token.startsWith("#X")
      ? Number.parseInt(token.slice(2), 16)
      : Number.parseInt(token.slice(1), 10);
    if (!Number.isFinite(code) || code <= 0 || code > 0x10ffff || (code >= 0xd800 && code <= 0xdfff)) return full;
    try {
      return String.fromCodePoint(code);
    } catch {
      return full;
    }
  });
}

function ellipsize(text: string, maxChars: number): string {
  return text.length <= maxChars ? text : `${text.slice(0, maxChars).trimEnd()}…`;
}

/** Middle truncation preserves trailing identifiers (e.g. GitHub run IDs, filenames). */
function middleEllipsize(text: string, maxChars: number): string {
  if (text.length <= maxChars) return text;
  const keep = Math.max(8, maxChars - 1);
  const tail = Math.min(28, Math.floor(keep * 0.35));
  const head = keep - tail;
  return `${text.slice(0, head).trimEnd()}…${text.slice(text.length - tail).trimStart()}`;
}

function cleanText(text: string): string {
  return decodeXmlEntities(text).trim().replace(/\s+/g, " ");
}

export function summarizeProviderNotice(text: string | null | undefined): ProviderNoticeSummary {
  const lines = (text ?? "").replace(/\r\n?/g, "\n").trimEnd().split("\n");
  const headerIndex = lines.findIndex((line) => line.trim().length > 0);
  if (headerIndex === -1) return { title: "Provider update", hint: null, body: null };

  const header = lines[headerIndex].trim().replace(/\.$/, "");
  if (header.length > TITLE_MAX_CHARS) {
    return { title: ellipsize(header, TITLE_MAX_CHARS), hint: null, body: lines.slice(headerIndex).join("\n").trimEnd() };
  }

  const rest = lines.slice(headerIndex + 1);
  const output = rest.filter((line) => line.trim().length > 0);
  if (output.every((line) => line.trim() === ELISION_LINE)) return { title: header, hint: null, body: null };

  // The server slices a long output's tail by characters, so the line right
  // after its elision marker starts mid-line: a fragment, not a preview.
  const elided = output[0].trim() === ELISION_LINE;
  const preview = output.filter((line) => line.trim() !== ELISION_LINE).slice(elided ? 1 : 0);
  const more = preview.length - 1;
  const first = preview.length > 0 ? ellipsize(preview[0].trim(), HINT_MAX_CHARS) : null;
  return {
    title: header,
    hint: first !== null && more > 0 ? `${first} … ${more} more line${more === 1 ? "" : "s"}` : first,
    body: rest.join("\n").replace(/^(?:[ \t]*\n)+/, "").trimEnd(),
  };
}

export interface CompactionNoticeSummary {
  title: string;
  detail: string | null;
}

function formatCompactTokenCount(rawCount: string): string {
  const value = Number(rawCount);
  if (!Number.isFinite(value) || value <= 0) return `${rawCount} tokens`;
  if (value >= 1000) return `${(value / 1000).toFixed(1).replace(/\.0$/, "")}k tokens`;
  return `${Math.round(value)} tokens`;
}

export function summarizeCompactionNotice(text: string | null | undefined): CompactionNoticeSummary {
  const trimmed = (text ?? "").trim();
  if (!trimmed || trimmed === "Conversation compacted") {
    return { title: "Context compacted", detail: null };
  }
  const microMatch = trimmed.match(/^(?:Context microcompacted|Microcompacted(?:\s+[^[]+?)?)\s*(?:\[(.+)\])?$/i);
  if (microMatch) {
    const tokens: string[] = [];
    for (const part of (microMatch[1] ?? "").split(/\s+/)) {
      const [key, rawValue] = part.split("=", 2);
      if (!rawValue) continue;
      if (key === "trigger") {
        tokens.push(rawValue.charAt(0).toUpperCase() + rawValue.slice(1));
      } else if (key === "tokens_saved" || key === "tokensSaved") {
        tokens.push(`${formatCompactTokenCount(rawValue).replace(/\s+tokens$/, "")} saved`);
      } else if (key === "pre_tokens") {
        tokens.push(formatCompactTokenCount(rawValue));
      } else if (key === "duration_ms") {
        tokens.push(`${rawValue}ms`);
      } else {
        tokens.push(`${key}=${rawValue}`);
      }
    }
    return { title: "Context microcompacted", detail: tokens.length > 0 ? tokens.join(" · ") : null };
  }

  const bracketMatch = trimmed.match(/^Conversation compacted\s+\[(.+)\]$/i);
  if (bracketMatch) {
    const tokens: string[] = [];
    for (const part of bracketMatch[1].split(/\s+/)) {
      const [key, rawValue] = part.split("=", 2);
      if (!rawValue) continue;
      if (key === "trigger") {
        tokens.push(rawValue.charAt(0).toUpperCase() + rawValue.slice(1));
      } else if (key === "pre_tokens") {
        tokens.push(formatCompactTokenCount(rawValue));
      } else if (key === "duration_ms") {
        tokens.push(`${rawValue}ms`);
      } else {
        tokens.push(`${key}=${rawValue}`);
      }
    }
    return { title: "Context compacted", detail: tokens.length > 0 ? tokens.join(" · ") : null };
  }

  const firstLine = trimmed
    .replace(/\r\n?/g, "\n")
    .split("\n")
    .map((line) => line.trim())
    .find((line) => line.length > 0);
  return {
    title: "Context compacted",
    detail: firstLine ? ellipsize(firstLine, TITLE_MAX_CHARS) : null,
  };
}

export type TaskNotificationEntrySummary = {
  taskId: string | null;
  kind: string | null;
  status: string | null;
  summary: string;
  meta: string | null;
  note: string | null;
  result: string | null;
};

export type TaskNotificationSummary = {
  title: string;
  kind: string | null;
  status: string | null;
  meta: string | null;
  note: string | null;
  result: string | null;
  entries: TaskNotificationEntrySummary[];
};

export type ApiErrorSummary = {
  title: string;
  badge: string | null;
  /** What happened and what to do, served with a request the provider gave up on. */
  sentence: string | null;
  detail: string | null;
  /** The served failure class ("machine_slept", "quota", ...), when there is one. */
  failureClass: string | null;
  /** When the reply was actually cut off, if that differs from when the error was written. */
  cutOffAt: string | null;
};

function formatCompactTokenUnit(tokens: number): string {
  const safe = Math.max(0, Math.round(tokens));
  if (safe >= 1_000_000) {
    const m = safe / 1_000_000;
    return `${m >= 10 ? Math.round(m) : m.toFixed(1)}M`;
  }
  if (safe >= 1_000) {
    const k = safe / 1_000;
    if (k >= 100) return `${Math.round(k)}k`;
    const r = k.toFixed(1);
    return r.endsWith(".0") ? `${r.slice(0, -2)}k` : `${r}k`;
  }
  return String(safe);
}

function formatDurationCompact(durationMs: number): string {
  const total = Math.max(0, Math.floor(durationMs / 1000));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const seconds = total % 60;
  if (hours > 0) return minutes > 0 ? `${hours}h ${minutes}m` : `${hours}h`;
  if (minutes > 0) return seconds > 0 ? `${minutes}m ${seconds}s` : `${minutes}m`;
  return `${seconds}s`;
}

/** Antigravity's background-task notices, joined to `task-N` by the parser. */
const ANTIGRAVITY_TASK_NOTICE_SOURCE = "antigravity_task_notice";

/**
 * Antigravity's summary is the job's own description, not a sentence about
 * the job, so the title says which task and what happened: "task-22740
 * cancelled: Launch the training run". A `schedule` timer has no task worth
 * naming; it reads "Timer fired: <prompt>". The served content text is the
 * raw system message (conversation-id sender and all), never a fallback.
 */
function antigravityTaskTitle(taskId: string | null, status: string | null, summary: string): string {
  if (status === "fired") return summary ? `Timer fired: ${summary}` : "Timer fired";
  const head = [taskId ?? "Background task", status].filter(Boolean).join(" ");
  return summary ? `${head}: ${summary}` : head;
}

const BACKGROUND_COMMAND_SUMMARY_RE =
  /^Background command "(.+)"\s+(completed|failed|killed|stopped|cancelled|canceled|timed out)(?:\s+\(exit code (-?\d+)\))?$/i;

function compactBackgroundCommand(command: string): string {
  const cleaned = command.trim().replace(/\s+/g, " ");
  // Common polling loop pattern: `until ... gh run view <id> ...`
  const ghRunMatch = cleaned.match(/\bgh\s+run\s+(?:view|watch)\s+(\d+)/);
  if (ghRunMatch && /^(?:until|while|for)\b/.test(cleaned)) {
    return `Poll gh run ${ghRunMatch[1]}`;
  }
  return middleEllipsize(cleaned, 84);
}

function buildTaskNotificationEntrySummary(
  entry: Record<string, unknown>,
  fallbackText?: string | null,
): TaskNotificationEntrySummary {
  const taskId = typeof entry.task_id === "string" && entry.task_id.trim() ? entry.task_id.trim() : null;
  const status = typeof entry.status === "string" && entry.status.trim() ? entry.status.trim() : null;
  const rawSummary = typeof entry.summary === "string" ? cleanText(entry.summary) : "";
  const rawFallback = typeof fallbackText === "string" ? cleanText(fallbackText).split("\n")[0] ?? "" : "";
  const baseSummary =
    entry.source === ANTIGRAVITY_TASK_NOTICE_SOURCE
      ? antigravityTaskTitle(taskId, status, rawSummary)
      : rawSummary ||
        rawFallback ||
        (status ? `Background task ${status}` : "Background task update");
  const note = typeof entry.note === "string" && cleanText(entry.note) ? cleanText(entry.note) : null;
  // A Monitor event's text is its output: what expanding the row shows.
  let result =
    typeof entry.result === "string" && entry.result.trim()
      ? entry.result.trim()
      : taskEventText(entry);

  const rawKind = typeof entry.stream_kind === "string" ? entry.stream_kind.trim().toLowerCase() : "";
  let kind: string | null = rawKind ? (STREAM_KINDS[rawKind] ?? null) : null;
  let summary = baseSummary;
  const metaParts: string[] = [];

  const cmdMatch = BACKGROUND_COMMAND_SUMMARY_RE.exec(baseSummary);
  if (cmdMatch) {
    const rawCommand = cmdMatch[1].trim();
    const exitCode = cmdMatch[3];
    kind = "Command";
    summary = compactBackgroundCommand(rawCommand);
    if (exitCode !== undefined) {
      metaParts.push(`exit ${exitCode}`);
    } else if (cmdMatch[2]) {
      metaParts.push(cmdMatch[2].toLowerCase());
    }
    if (!result && rawCommand.length > summary.length) {
      result = rawCommand;
    }
  } else if (!kind) {
    const inferred = streamFromSummary(baseSummary);
    if (inferred) kind = STREAM_KINDS[inferred[0]] ?? null;
  }

  if (typeof entry.duration_ms === "number" && Number.isFinite(entry.duration_ms) && entry.duration_ms >= 0) {
    metaParts.push(formatDurationCompact(entry.duration_ms));
  }
  const tokenCount =
    typeof entry.subagent_tokens === "number" && Number.isFinite(entry.subagent_tokens)
      ? entry.subagent_tokens
      : typeof entry.total_tokens === "number" && Number.isFinite(entry.total_tokens)
        ? entry.total_tokens
        : null;
  if (tokenCount != null && tokenCount > 0) {
    metaParts.push(`${formatCompactTokenUnit(tokenCount)} tokens`);
  }
  if (typeof entry.tool_uses === "number" && Number.isFinite(entry.tool_uses) && entry.tool_uses > 0) {
    metaParts.push(`${entry.tool_uses} ${entry.tool_uses === 1 ? "tool use" : "tool uses"}`);
  }

  return {
    taskId,
    kind,
    status,
    summary,
    meta: metaParts.length > 0 ? metaParts.join(" · ") : null,
    note,
    result,
  };
}

export function summarizeTaskNotification(
  payload: Record<string, unknown>,
  contentText?: string | null,
): TaskNotificationSummary {
  const rawEntries: Record<string, unknown>[] = [payload];
  if (Array.isArray(payload.additional_items)) {
    for (const extra of payload.additional_items) {
      if (extra && typeof extra === "object") {
        rawEntries.push(extra as Record<string, unknown>);
      }
    }
  }
  const entries = rawEntries.map((entry, idx) =>
    buildTaskNotificationEntrySummary(entry, idx === 0 ? contentText : null),
  );
  const first = entries[0];
  if (entries.length === 1) {
    return {
      title: first.summary,
      kind: first.kind,
      status: first.status,
      meta: first.meta,
      note: first.note,
      result: first.result,
      entries,
    };
  }
  const results = entries
    .map((entry) => (entry.result ? `${entry.summary}\n${entry.result}` : null))
    .filter((value): value is string => value !== null);
  return {
    title: `${entries.length} background tasks updated`,
    kind: null,
    status: first.status,
    meta: entries
      .map((entry) => entry.meta)
      .filter((value): value is string => value !== null)
      .slice(0, 2)
      .join(" | ") || null,
    note: entries.map((entry) => entry.note).find((value): value is string => value !== null) ?? null,
    result: results.length > 0 ? results.join("\n\n---\n\n") : null,
    entries,
  };
}

export function summarizeApiError(
  payload: Record<string, unknown>,
  contentText?: string | null,
): ApiErrorSummary {
  const attempt = typeof payload.retry_attempt === "number" ? payload.retry_attempt : null;
  const maxRetries = typeof payload.max_retries === "number" ? payload.max_retries : null;
  const statusCode = typeof payload.status_code === "number" ? payload.status_code : null;
  const retryInMs = typeof payload.retry_in_ms === "number" ? payload.retry_in_ms : null;

  let badge: string | null = null;
  if (attempt != null && maxRetries != null) {
    badge = `retry ${attempt}/${maxRetries}`;
  } else if (attempt != null) {
    badge = `retry ${attempt}`;
  }
  if (statusCode != null) {
    badge = badge ? `${badge} · HTTP ${statusCode}` : `HTTP ${statusCode}`;
  }
  if (retryInMs != null && retryInMs > 0) {
    badge = badge ? `${badge} · in ${formatDurationCompact(retryInMs)}` : `retry in ${formatDurationCompact(retryInMs)}`;
  }

  const rawError =
    (typeof payload.error === "string" && payload.error.trim()) ||
    (typeof payload.details === "string" && payload.details.trim()) ||
    (typeof contentText === "string" && contentText.trim()) ||
    "Provider API error";

  const detail =
    typeof payload.details === "string" &&
    payload.details.trim() &&
    typeof payload.error === "string" &&
    payload.details.trim() !== payload.error.trim()
      ? payload.details.trim()
      : null;

  // A request the provider gave up on carries what kind of failure it was
  // ("Usage limit reached"), served beside the provider's own words.
  const headline = typeof payload.headline === "string" ? payload.headline.trim() : "";
  const sentence = typeof payload.sentence === "string" && payload.sentence.trim() ? payload.sentence.trim() : null;
  const failureClass = typeof payload.failure_class === "string" ? payload.failure_class : null;
  const cutOffAt = typeof payload.cut_off_at === "string" && payload.cut_off_at ? payload.cut_off_at : null;
  if (headline && sentence) {
    // The served description says what happened; the provider's words are the detail.
    return {
      title: ellipsize(cleanText(headline), TITLE_MAX_CHARS),
      badge,
      sentence,
      detail: detail ? `${rawError}\n\n${detail}` : rawError,
      failureClass,
      cutOffAt,
    };
  }
  const title = headline && !rawError.startsWith(headline) ? `${headline}: ${rawError}` : rawError;

  return {
    title: ellipsize(cleanText(title), TITLE_MAX_CHARS),
    badge,
    sentence: null,
    detail,
    failureClass,
    cutOffAt,
  };
}

/** A Monitor event's own text (`<event>`), trailing space trimmed; null when it has none. */
function taskEventText(entry: Record<string, unknown>): string | null {
  return typeof entry.event === "string" && entry.event.trim() ? entry.event.replace(/\s+$/, "") : null;
}

function lastLine(text: string): string {
  const lines = text.split("\n").map((line) => line.trim()).filter((line) => line.length > 0);
  return lines[lines.length - 1] ?? "";
}

/** The fields of a served event a task stream reads. */
export interface TaskStreamMember {
  id: string | number;
  timestamp: string;
  task_notification?: { [key: string]: unknown } | null;
  content_text?: string | null;
}

export interface TaskStreamEntry {
  /** The first event of a run of identical ones. */
  id: string;
  timestamp: string;
  /** One line: an event's last line (a traceback's error), else the notice's title. */
  line: string;
  /** The whole text when it runs past one line; null otherwise. */
  body: string | null;
  /** How many identical events in a row this entry stands for. */
  repeat: number;
}

export interface TaskStreamSummary {
  /** "Monitor", "Command", "Agent", or null when the parser named no kind. */
  kind: string | null;
  label: string;
  count: number;
  firstAt: string;
  lastAt: string;
  /** The newest event's line, shown under the label. */
  latest: string | null;
  /** The task's end, when one arrived: completed, failed, killed, expired. */
  status: string | null;
  failed: number;
  entries: TaskStreamEntry[];
}

const STREAM_KINDS: Record<string, string> = { monitor: "Monitor", shell: "Command", agent: "Agent" };

// Claude's fixed summary phrasing, for notices parsed before the engine named
// the task itself (engine-parser-v7; stored facts are never re-parsed).
const SUMMARY_STREAMS: ReadonlyArray<[RegExp, string]> = [
  [/^Monitor event: "(.+)"$/s, "monitor"],
  [/^Monitor "(.+)" /s, "monitor"],
  [/^Background command "(.+)" /s, "shell"],
  [/^Agent "(.+)" /s, "agent"],
];

function streamFromSummary(summary: unknown): [string, string] | null {
  if (typeof summary !== "string") return null;
  for (const [pattern, kind] of SUMMARY_STREAMS) {
    const match = pattern.exec(summary.trim());
    if (match?.[1]?.trim()) return [kind, match[1].trim()];
  }
  return null;
}

/**
 * One background task's notices as one row: its name, how many events, when,
 * and the newest line, with every event behind a tap. Identical events in a
 * row read as one entry with a count. The web row and the iOS transcript both
 * call this.
 */
export function summarizeTaskStream(members: readonly TaskStreamMember[]): TaskStreamSummary {
  // A record can batch several events of the task: each is its own entry.
  const expanded = members.flatMap((member) => {
    const notice = member.task_notification ?? {};
    const extra = Array.isArray(notice.additional_items)
      ? notice.additional_items.filter((item): item is Record<string, unknown> => Boolean(item) && typeof item === "object")
      : [];
    return [
      { id: String(member.id), timestamp: member.timestamp, content_text: member.content_text, notice },
      ...extra.map((item, index) => ({ id: `${member.id}:${index + 1}`, timestamp: member.timestamp, content_text: null, notice: item })),
    ];
  });
  const omitted = members.reduce((sum, member) => {
    const value = member.task_notification?.omitted_items;
    return sum + (typeof value === "number" && value > 0 ? value : 0);
  }, 0);
  const notices = expanded.map((entry) => entry.notice);
  const named = notices.find((notice) => typeof notice.stream_label === "string" && notice.stream_label.trim());
  const first = buildTaskNotificationEntrySummary(notices[0] ?? {}, members[0]?.content_text);
  const parsed = named ? null : notices.map((notice) => streamFromSummary(notice.summary)).find(Boolean) ?? null;
  const kindKey = typeof named?.stream_kind === "string" ? named.stream_kind : parsed?.[0];
  const kind = kindKey ? (STREAM_KINDS[kindKey] ?? null) : null;
  const rawLabel = typeof named?.stream_label === "string" ? decodeXmlEntities(named.stream_label).trim() : (parsed?.[1] ? decodeXmlEntities(parsed[1]) : first.summary);
  const label = kindKey === "shell" ? compactBackgroundCommand(rawLabel) : rawLabel;

  const entries: TaskStreamEntry[] = [];
  let status: string | null = null;
  let failed = 0;
  expanded.forEach((member) => {
    const notice = member.notice;
    const noticeStatus = typeof notice.status === "string" && notice.status.trim() ? notice.status.trim() : null;
    if (noticeStatus) status = noticeStatus;
    if (noticeStatus === "failed") failed += 1;
    const event = taskEventText(notice);
    let line: string;
    let body: string | null;
    if (event) {
      // A Monitor event: its newest line reads in the list, the whole text on tap.
      line = lastLine(event) || event;
      body = event.includes("\n") ? event : null;
    } else {
      // A task's own notice (a command or agent ending): its summary, with its
      // note and output on tap.
      const entry = buildTaskNotificationEntrySummary(notice, member.content_text);
      line = entry.kind === "Command" && entry.meta ? `${entry.summary} (${entry.meta})` : entry.summary;
      body = [entry.note, entry.result].filter((part): part is string => Boolean(part)).join("\n\n") || null;
    }
    const previous = entries[entries.length - 1];
    if (previous && previous.line === line && previous.body === body) {
      previous.repeat += 1;
      return;
    }
    entries.push({ id: member.id, timestamp: member.timestamp, line, body, repeat: 1 });
  });
  return {
    kind,
    label,
    count: expanded.length + omitted,
    firstAt: members[0]?.timestamp ?? "",
    lastAt: members[members.length - 1]?.timestamp ?? "",
    // A stored Monitor notice without its event text says only the name the
    // head already shows; nothing new to put under it.
    latest:
      entries.length > 0 && !/^Monitor event: "/.test(entries[entries.length - 1].line)
        ? entries[entries.length - 1].line
        : null,
    status,
    failed,
    entries,
  };
}
