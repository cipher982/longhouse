import { useEffect, useId, useRef, useState } from "react";
import type { SessionTranscriptPreview } from "@/shared/api/agents";
import { useDismiss } from "@/shared/hooks/useDismiss";
import { getToolDisplayInfo } from "@/shared/session/model";

/** Long enough to read; a burst of short calls shows some of them, whole. */
const HOLD_MS = 1_000;

/**
 * `text`, but each value stays up for at least HOLD_MS and the newest wins.
 * `generic` text ("Thinking") says nothing worth holding.
 */
export function useHeldText(text: string, generic: boolean): string {
  const [shown, setShown] = useState(text);
  const since = useRef(0);
  const held = useRef(generic ? 0 : HOLD_MS);
  useEffect(() => {
    if (text === shown) return;
    const show = () => {
      since.current = Date.now();
      held.current = generic ? 0 : HOLD_MS;
      setShown(text);
    };
    const wait = since.current + held.current - Date.now();
    if (wait <= 0) {
      show();
      return;
    }
    const timer = window.setTimeout(show, wait);
    return () => window.clearTimeout(timer);
  }, [text, shown, generic]);
  return shown;
}

const lastLine = (text: string) =>
  text.replace(/^Thinking:\s*/, "").split("\n").map((line) => line.trim()).filter(Boolean).at(-1) ?? "";

/** A saved call still running at the transcript's tail. */
export interface RunningRow {
  text: string;
  at: string;
}

export interface LiveActivity {
  thinking: SessionTranscriptPreview | null;
  call: SessionTranscriptPreview | null;
}

/** Shorten bare absolute file paths ("/a/b/ui/ui-gallery.ts" -> "ui/ui-gallery.ts") to match saved tool_intent. */
function shortenLivePath(text: string): string {
  const trimmed = text.trim();
  if (!trimmed.startsWith("/") || /\s/.test(trimmed)) return text;
  const parts = trimmed.split("/").filter(Boolean);
  if (parts.length <= 2) return trimmed;
  return parts.slice(-2).join("/");
}

/** The agent's own words; a target built from the arguments gets its verb ("Read src/a.ts"). */
function callLine(call: SessionTranscriptPreview): { shown: string; full: string } {
  const raw = call.tool_intent || call.text || "";
  if (!call.tool_name) return { shown: raw, full: raw };
  const tool = getToolDisplayInfo(call.tool_name).displayName;
  if (!raw) return { shown: tool, full: tool };
  if (call.tool_intent_source === "authored") return { shown: raw, full: raw };
  const compact = shortenLivePath(raw);
  return { shown: `${tool} ${compact}`, full: `${tool} ${raw}` };
}

const ms = (stamp: string | null | undefined) => (stamp ? Date.parse(stamp) || 0 : 0);

/**
 * What the agent is doing now, on one line of fixed height in the dock. The
 * newest word wins: a call or thought off the live stream, or the served
 * headline. The text swaps in place; the transcript never grows or shrinks for
 * it. Clicking it opens the full thought or the output so far, over the
 * transcript.
 */
export function LiveLine({
  label,
  labelAt,
  running,
  activity,
}: {
  /** The session's own words: the served headline, or its status. */
  label: string;
  /** When the served headline's call started, if one is running. */
  labelAt: string | null;
  running: RunningRow | null;
  activity: LiveActivity | null | undefined;
}) {
  const thought = activity?.thinking ?? null;
  const call = activity?.call?.tool_call_state === "running" ? activity.call : null;
  const newest = Math.max(ms(thought?.timestamp), ms(call?.timestamp), ms(running?.at), ms(labelAt));
  const callText = call && ms(call.timestamp) === newest ? callLine(call) : null;
  const said =
    callText
      ? callText.shown
      : thought && ms(thought.timestamp) === newest
        ? lastLine(thought.text)
        : running && ms(running.at) === newest
          ? running.text
          : "";
  const fullTitle = callText ? callText.full : said || label;
  const line = useHeldText(said || label, !said && !labelAt);
  const body = (call ? call.tool_output_text : thought?.text)?.trim() ?? "";
  const [open, setOpen] = useState(false);
  const id = useId();
  const rootRef = useRef<HTMLSpanElement | null>(null);
  useDismiss(open, rootRef, () => setOpen(false));
  return (
    <span ref={rootRef} className="session-chat-live-root">
      <button
        type="button"
        className="session-chat-composer__head-label session-chat-live"
        data-testid="session-live-box"
        title={fullTitle}
        aria-expanded={open}
        aria-controls={id}
        disabled={!body && !open}
        onClick={() => setOpen((value) => !value)}
      >
        {line}
      </button>
      {open ? (
        <div id={id} className="session-chat-live__panel" data-testid="session-live-panel">
          <pre>{body || "No output yet."}</pre>
        </div>
      ) : null}
    </span>
  );
}
