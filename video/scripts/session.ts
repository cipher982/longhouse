import { readFileSync } from "node:fs";
import { buildLandingSessionFixture } from "../../scripts/ui-fixtures/landingShowcase";
import { buildSessionToneFixture, makeEvent, projectionEvent } from "../../scripts/ui-fixtures/sessionDetailStress";

type Message = { role: "user" | "assistant"; text: string };

// Keep only conversational text. Never import instructions, tool results,
// attachments, shell output, provider metadata, or hidden reasoning.
export function readSession(file: string) {
  const messages: Message[] = [];
  let provider = "";
  function add(role: string, content: unknown) {
    if (role !== "user" && role !== "assistant") return;
    const text = (
      Array.isArray(content)
        ? content
            .filter((part) => ["text", "input_text", "output_text"].includes(part?.type))
            .map((part) => part.text)
            .join("\n")
        : typeof content === "string"
          ? content
          : ""
    ).trim();
    if (
      !text ||
      /^<(?:environment_context|system-reminder|local-command|command-|permissions instructions|user_instructions)|^# AGENTS\.md instructions/.test(
        text,
      )
    )
      return;
    messages.push({ role, text });
  }
  const raw = readFileSync(file, "utf8").trim();
  // Longhouse chat replay export, or a single Claude Code / Codex rollout.
  const data = file.endsWith(".jsonl") ? null : JSON.parse(raw);
  if (data?.events) {
    provider = data.metadata?.provider;
    for (const row of data.events) add(row.role, row.contentText);
  } else {
    for (const line of raw.split("\n")) {
      const row = JSON.parse(line);
      if (row.type === "response_item" && row.payload?.type === "message") {
        provider = "codex";
        add(row.payload.role, row.payload.content);
      } else if (["user", "assistant"].includes(row.type) && row.message && !row.isMeta && !row.isSidechain) {
        provider = "claude";
        add(row.message.role, row.message.content);
      }
    }
  }
  if (!provider || !/^[a-z0-9_-]+$/i.test(provider)) throw Error("Missing session provider");
  // End on the most recent answered request, even in a still-open log.
  const end = messages.findLastIndex((m) => m.role === "assistant");
  const start = messages.slice(0, end).findLastIndex((m) => m.role === "user");
  if (end < 1 || start < 0) throw Error("No user message with an assistant reply");
  return { provider, messages: [messages[start], messages[end]] };
}

export type Session = ReturnType<typeof readSession>;

export function screen(session?: Session, requestOnly = false) {
  const shot = buildLandingSessionFixture();
  const header = shot.session;
  Object.assign(header, {
    usage_latest: null,
    recap: null,
    checklist: null,
    git_repo: null,
    runtime_display: null,
    runtime_facts: null,
    device_id: "macbook",
  });
  Object.assign(header.session_state as object, {
    turn: { started_at: "2026-04-15T16:11:00Z", active_call_count: 1, lead_call: null },
    delegation: { state: "none", count: 0, items: [], recent_items: [], kinds: {} },
  });
  if (!session) return shot;

  const title = "Session replay";
  Object.assign(header, {
    provider: session.provider,
    project: "workspace",
    cwd: null,
    git_branch: null,
    device_id: "local",
    origin_label: "local",
    home_label: "local",
    control: null,
    capabilities: {},
    usage_latest: null,
    summary: null,
    status: "idle",
    session_state: {
      ...(buildSessionToneFixture("idle").session.session_state as object),
      turn: null,
      delegation: { state: "none", count: 0, items: [], recent_items: [], kinds: {} },
    },
    presence_state: "idle",
    display_phase: "Idle",
    presence_tool: null,
    active_tool: null,
    first_user_message: session.messages[0].text,
    user_messages: 1,
    assistant_messages: requestOnly ? 0 : 1,
    tool_calls: 0,
    summary_title: title,
    anchor_title: title,
    timeline_title: title,
  });
  const items = session.messages.slice(0, requestOnly ? 1 : 2).map(({ role, text }, i) => {
    const excerpt = text.length > 360 ? text.slice(0, 357) + "…" : text;
    return projectionEvent(makeEvent(i + 1, role, `2026-04-15T16:0${i}:00Z`, { content_text: excerpt }), header.id);
  });
  Object.assign(shot.projection, { items, total: items.length });
  return shot;
}
