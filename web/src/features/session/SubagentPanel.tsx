import { createContext, Fragment, useCallback, useContext, useEffect, useRef, useState } from "react";
import { Link } from "react-router";
import { useMediaQuery } from "@/shared/hooks/useMediaQuery";
import { formatTurnDuration } from "@/shared/session/model";
import { RelativeTime } from "@/shared/ui/RelativeTime";
import { isActiveWorker, type Worker } from "./subagentRoster";
import "./subagent-panel.css";

export const OpenSubagents = createContext<((target: string) => void) | null>(null);

function BranchIcon() {
  return (
    <svg width="16" height="16" viewBox="0 0 20 20" fill="none" stroke="currentColor" strokeWidth="1.6" aria-hidden="true">
      <circle cx="10" cy="4" r="2.3" />
      <circle cx="4" cy="16" r="2.3" />
      <circle cx="16" cy="16" r="2.3" />
      <path d="M10 6.5V10M4 14v-4h12v4" />
    </svg>
  );
}

export function InlineAgents({ ids }: { ids: string[] }) {
  const open = useContext(OpenSubagents);
  if (!open || !ids.length) return null;
  return (
    <button type="button" className="subagent-inline" onClick={() => open(ids[0])}>
      <BranchIcon />{ids.length} {ids.length === 1 ? "agent" : "agents"}
    </button>
  );
}

const labels = {
  running: "Running", waiting: "Waiting", queued: "Queued", starting: "Starting", idle: "Idle",
  done: "Done", cancelled: "Cancelled", blocked: "Blocked", failed: "Failed", unknown: "Unknown",
};

function WorkerRow({ worker, parentId }: { worker: Worker; parentId: string }) {
  return (
    <details className="subagent-row" data-worker={worker.key} data-status={worker.status}>
      <summary style={{ paddingInlineStart: 16 + (worker.parentTitle ? 0 : Math.min(4, worker.depth) * 14) }}>
        <span aria-hidden="true" className="subagent-dot" />
        <span className="subagent-title">{worker.title}</span>
        <span className="subagent-status">{labels[worker.status]}</span>
        {worker.parentTitle && <span className="subagent-parent">From {worker.parentTitle}</span>}
        <span className="subagent-caption">
          {worker.hatch && "Hatch · "}
          {worker.detail || (!worker.sessionId ? "Transcript unavailable" :
            [worker.model, worker.calls != null ? `${worker.calls} ${worker.calls === 1 ? "call" : "calls"}` : null].filter(Boolean).join(" · "))}
        </span>
      </summary>
      <div className="subagent-body">
        {worker.detail && <p>{worker.detail}</p>}
        <div>{[
          worker.model,
          worker.duration != null ? formatTurnDuration(worker.duration) : null,
          worker.calls != null ? `${worker.calls} tool ${worker.calls === 1 ? "call" : "calls"}` : null,
        ].filter(Boolean).join(" · ")}</div>
        {worker.lastActivity && <div>Last update <RelativeTime iso={worker.lastActivity} /></div>}
        {worker.sessionId ? (
          <Link to={`/timeline/${worker.sessionId}`} state={{ from: `/timeline/${parentId}` }}>Open transcript →</Link>
        ) : <div>Transcript unavailable</div>}
      </div>
    </details>
  );
}

function Panel({ workers, active, parentId, target, docked, close }: {
  workers: Worker[];
  active: Worker[];
  parentId: string;
  target: { id: string } | null;
  docked: boolean;
  close: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const list = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const node = dialog.current;
    if (!node) return;
    if (node.showModal) node.showModal();
    else node.setAttribute("open", "");
    return () => node.close?.();
  }, [docked]);

  useEffect(() => {
    if (!target || !list.current) return;
    const row = Array.from(list.current.querySelectorAll("details")).find(el => el.dataset.worker === target.id);
    if (!row) return;
    row.open = true;
    row.querySelector("summary")?.focus({ preventScroll: true });
    row.scrollIntoView?.({ block: "nearest" });
  }, [target]);

  const highlighted = active.length ? active : workers;
  const history = workers.filter(w => !isActiveWorker(w));
  const summary = Object.keys(labels).flatMap(status => {
    const count = highlighted.filter(w => w.status === status).length;
    return count ? [`${count} ${status}`] : [];
  }).join(" · ");
  const content = (
    <>
      <div className="subagent-heading">
        <div><BranchIcon /><h2>Subagents</h2><button type="button" onClick={close}>{docked ? "Hide ×" : "Back to chat"}</button></div>
        <div className="subagent-summary">{summary}</div>
        <div className="subagent-meter" aria-hidden="true">
          {highlighted.map(w => <span key={w.key} data-status={w.status} />)}
        </div>
      </div>
      <div ref={list} className="subagent-list">
        {[...active, ...history].map((worker, index) => (
          <Fragment key={worker.key}>
            {index > 0 && index === active.length && <h3 className="subagent-history">History</h3>}
            <WorkerRow worker={worker} parentId={parentId} />
          </Fragment>
        ))}
      </div>
    </>
  );
  return docked ? (
    <aside aria-label="Subagents" className="subagent-panel" onKeyDown={e => { if (e.key === "Escape") close(); }}>
      {content}
    </aside>
  ) : (
    <dialog ref={dialog} aria-label="Subagents" className="subagent-panel" onCancel={close}>
      {content}
    </dialog>
  );
}

export function useSubagentPanel(sessionId: string | null, workers: Worker[] = [], pinned: boolean) {
  const docked = useMediaQuery("(min-width: 1024px)");
  const [choice, setChoice] = useState<"auto" | "open" | "closed">("auto");
  const [target, setTarget] = useState<{ id: string } | null>(null);
  const active = workers.filter(isActiveWorker);
  // Stay open after the last result. A manual dismissal wins for this visit.
  const [autoOpened, setAutoOpened] = useState(false);
  const autoOpen = docked && !pinned && choice === "auto" && (active.length > 1 || autoOpened);
  useEffect(() => { if (autoOpen) setAutoOpened(true); }, [autoOpen]);
  const open = choice === "open" || autoOpen;
  const show = useCallback((id?: string) => {
    setTarget(id ? { id } : null);
    setChoice("open");
  }, []);
  const close = useCallback(() => setChoice("closed"), []);
  if (!workers.length || !sessionId) return { show, open: false };

  const toggle = active.length > 0 ? (
    <button type="button" className="subagent-toggle" aria-label={`Subagents, ${active.length} active`}
      aria-expanded={open} title={`${active.length} active ${active.length === 1 ? "subagent" : "subagents"}`} onClick={() => open ? close() : show()}>
      <BranchIcon />{active.length}{" "}
      <span>active {active.length === 1 ? "agent" : "agents"}</span>
    </button>
  ) : null;
  return {
    show, toggle, open: open && docked,
    panel: open ? <Panel workers={workers} active={active} parentId={sessionId} target={target} docked={docked} close={close} /> : null,
  };
}
