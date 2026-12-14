import { useId, useState, type ReactNode } from "react";
import type { TimelineSessionCard } from "@/shared/api/agents";
import { copySearchText } from "./copySearchText";
import { buildSessionDetailPath } from "@/shared/session/sessionLabels";
import { renderHighlightedText } from "./searchHighlight";

// Keep preview controls outside the clickable row. Preview uses only the
// evidence already returned by search, even for an offline machine.
export function SearchHit({ thread, query, children }: {
  thread: TimelineSessionCard;
  query: string;
  children: ReactNode;
}) {
  const id = useId();
  const [open, setOpen] = useState(false);
  const session = thread.head;
  const snippet = session.match_snippet;
  const source = [session.project, session.provider, session.match_role].filter(Boolean).join(" · ");
  const title = session.timeline_title || session.project || session.id;
  return (
    <div className="inbox-hit">
      {children}
      {snippet && (
        <button type="button" className="inbox-hit-toggle" aria-expanded={open}
          aria-label={`${open ? "Close preview" : "Preview match"} for ${title}`}
          aria-controls={open ? id : undefined}
          onClick={() => setOpen(!open)}>
          {open ? "Close" : "Preview"}
        </button>
      )}
      {snippet && open && (
        <div className="inbox-hit-preview" id={id}>
          <strong>{source}</strong>
          <blockquote>{renderHighlightedText(snippet, query)}</blockquote>
          <button type="button" onClick={() => copySearchText(snippet)}>Copy excerpt</button>
          <button type="button" onClick={() => copySearchText(
            new URL(buildSessionDetailPath(session, session.match_event_id), window.location.origin).href,
          )}>{session.match_event_id != null ? "Copy match link" : "Copy session link"}</button>
        </div>
      )}
    </div>
  );
}
