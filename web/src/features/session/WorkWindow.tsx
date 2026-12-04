import { useLayoutEffect, useMemo, useRef } from "react";
import {
  getInteractionDisplayInfo,
  getToolIntentLabel,
  getToolSummary,
  isBareWithheldReasoning,
  isToolInteractionFailed,
  isToolInteractionRunning,
  isToolIntentAuthored,
  timelineItemIdentity,
  type TimelineItem,
  type ToolInteraction,
  type WorkStretch,
} from "@/shared/session/model";
import { stripLegacyReasoningPrefix, thoughtProse } from "@/shared/session/model/thoughtProse";

/** Enough to fill the window and one more sliding out of it; older ones are a click away. */
const SHOWN = 8;
const SLIDE_MS = 320;

type Entry =
  | { key: string; kind: "thought"; text: string }
  | { key: string; kind: "call"; icon: string; color: string; name: string | null; text: string; tone: "ok" | "running" | "failed" };

function callEntry(key: string, interaction: ToolInteraction): Entry {
  const info = getInteractionDisplayInfo(interaction);
  const intent = getToolIntentLabel(interaction);
  // An authored purpose names the step on its own; a built target keeps the tool's name.
  const purpose = intent !== null && isToolIntentAuthored(interaction);
  return {
    key,
    kind: "call",
    icon: info.icon,
    color: info.color,
    name: purpose ? null : info.displayName,
    text: intent ?? getToolSummary(interaction),
    tone: isToolInteractionRunning(interaction) ? "running" : isToolInteractionFailed(interaction) ? "failed" : "ok",
  };
}

/** The stretch as one line per thought and call, oldest first. */
export function workWindowEntries(items: readonly TimelineItem[]): Entry[] {
  return items.flatMap((item): Entry[] => {
    if (item.kind === "reasoning") {
      if (isBareWithheldReasoning(item.event)) return [];
      const text = thoughtProse(stripLegacyReasoningPrefix(item.event.content_text || ""));
      return text ? [{ key: timelineItemIdentity(item), kind: "thought", text }] : [];
    }
    if (item.kind === "tool") return [callEntry(`call:${item.interaction.key}`, item.interaction)];
    if (item.kind === "activity_group") {
      // Keyed on the call, not its group: calls regroup as they complete.
      return item.group.interactions.map((interaction) => callEntry(`call:${interaction.key}`, interaction));
    }
    return [];
  });
}

/**
 * The newest thoughts and calls of the work at the end of the transcript, in a
 * box of fixed height under its row. A new line slides in at the bottom and
 * the oldest fades out at the top; the box never changes size, so nothing
 * around it moves. A click opens the row.
 */
export function WorkWindow({ stretch, onOpen, controls }: { stretch: WorkStretch; onOpen: () => void; controls: string }) {
  const entries = useMemo(() => workWindowEntries(stretch.items).slice(-SHOWN), [stretch.items]);
  const listRef = useRef<HTMLSpanElement | null>(null);
  const seen = useRef<Set<string> | null>(null);
  const firstPaint = seen.current === null;
  const fresh = firstPaint ? new Set<string>() : new Set(entries.filter((e) => !seen.current!.has(e.key)).map((e) => e.key));
  const newest = entries.at(-1)?.key ?? "";

  // Lines enter at the bottom and push the rest up: start the list where it
  // was, lowered by what arrived, and let it rise into place.
  useLayoutEffect(() => {
    const list = listRef.current;
    const added = seen.current === null ? [] : entries.filter((e) => !seen.current!.has(e.key));
    seen.current = new Set(entries.map((e) => e.key));
    if (!list || added.length === 0 || typeof list.animate !== "function") return;
    if (window.matchMedia?.("(prefers-reduced-motion: reduce)").matches) return;
    const nodes = added
      .map((e) => list.querySelector<HTMLElement>(`[data-entry="${CSS.escape(e.key)}"]`))
      .filter((node): node is HTMLElement => Boolean(node));
    if (nodes.length === 0) return;
    const gap = parseFloat(getComputedStyle(list).rowGap) || 0;
    const rise = Math.min(
      nodes.reduce((sum, node) => sum + node.offsetHeight + gap, 0),
      list.parentElement?.clientHeight ?? Infinity,
    );
    if (rise <= 0) return;
    list.getAnimations().forEach((animation) => animation.cancel());
    list.animate([{ transform: `translateY(${rise}px)` }, { transform: "translateY(0)" }], {
      duration: SLIDE_MS,
      easing: "cubic-bezier(0.2, 0.8, 0.2, 1)",
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps -- the newest line is the window's identity
  }, [newest]);

  if (entries.length === 0) return null;
  return (
    <button
      type="button"
      className="tl-work-window"
      data-testid="session-work-window"
      aria-label="Show all of this work"
      aria-controls={controls}
      onClick={onOpen}
    >
      <span className="tl-work-window__view">
      <span ref={listRef} className="tl-work-window__list">
        {entries.map((entry) => (
          <span
            key={entry.key}
            data-entry={entry.key}
            className={`tl-work-window__entry tl-work-window__entry--${entry.kind}${fresh.has(entry.key) ? " is-new" : ""}${
              entry.kind === "call" ? ` is-${entry.tone}` : ""
            }`}
          >
            {entry.kind === "thought" ? (
              entry.text
            ) : (
              <>
                <span className="tl-work-window__icon" style={{ color: entry.color }} aria-hidden="true">
                  {entry.icon}
                </span>
                {entry.name ? <span className="tl-work-window__name">{entry.name}</span> : null}
                <span className="tl-work-window__text">{entry.text}</span>
              </>
            )}
          </span>
        ))}
      </span>
      </span>
    </button>
  );
}
