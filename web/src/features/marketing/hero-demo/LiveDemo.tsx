import { trackAcquisitionEvent } from "../analytics";
import { useCallback, useEffect, useRef, useState } from "react";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";
import { PhoneFrame } from "./PhoneFrame";
import { PhoneSessionScreen, type PhoneRuntimeTone } from "./PhoneSessionScreen";
import { prewarmLiveSession, type LiveSession } from "./liveSession";
import { buildLiveTimelineModel, flattenLiveItems } from "./liveProjection";
import type { TimelineItem } from "@/shared/session/model";

type Phase = "connecting" | "starting" | "ready" | "running" | "done" | "failed";

export const DEFAULT_INSTRUCTION =
  "The inventory count is too low. Fix count_items and run the tests.";

function signalOf(raw: string): string {
  return (
    raw
      // eslint-disable-next-line no-control-regex
      .replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, "")
      // eslint-disable-next-line no-control-regex
      .replace(/\x1b\][^\x07]*(?:\x07|\x1b\\)/g, "")
      .replace(/\s+/g, "")
      .toLowerCase()
  );
}

function phoneState(active: boolean, phase: Phase, queued: boolean): {
  label: string;
  detail?: string;
  tone: PhoneRuntimeTone;
} {
  if (!active) return { label: "Idle", detail: "Sandbox starts when you scroll here", tone: "waiting" };
  if (queued && (phase === "connecting" || phase === "starting")) {
    return { label: "Sent", detail: "Delivers when Claude Code is up", tone: "starting" };
  }
  if (phase === "connecting") return { label: "Live sandbox", detail: "Starting Claude Code", tone: "starting" };
  if (phase === "starting") return { label: "Live sandbox", detail: "Starting Claude Code", tone: "starting" };
  if (phase === "ready") return { label: "Ready", detail: "Waiting for input", tone: "ready" };
  if (phase === "running") return { label: "Working", detail: "On demo-repo", tone: "working" };
  if (phase === "done") return { label: "Complete", detail: "Task finished", tone: "done" };
  return { label: "Unavailable", detail: "Try again later", tone: "failed" };
}

export function LiveDemo({ active }: { active: boolean }) {
  const mountRef = useRef<HTMLDivElement | null>(null);
  const termRef = useRef<Terminal | null>(null);
  const sessionRef = useRef<LiveSession | null>(null);
  const phaseRef = useRef<Phase>("connecting");
  const sentRef = useRef(false);
  const submittedRef = useRef(false);
  const submittedInstructionRef = useRef("");

  const [phase, setPhaseState] = useState<Phase>("connecting");
  const [draft, setDraft] = useState(DEFAULT_INSTRUCTION);
  const [submittedInstruction, setSubmittedInstruction] = useState<string | null>(null);
  const [sent, setSent] = useState(false);
  const [items, setItems] = useState<TimelineItem[]>([]);

  const setPhase = useCallback((next: Phase) => {
    phaseRef.current = next;
    setPhaseState(next);
  }, []);

  const markDone = useCallback(() => {
    if (phaseRef.current !== "running") return;
    trackAcquisitionEvent("sandbox_complete");
    setPhase("done");
  }, [setPhase]);

  useEffect(() => {
    if (!active || !mountRef.current || termRef.current) return;

    const term = new Terminal({
      convertEol: true,
      cursorBlink: true,
      fontFamily: "'JetBrains Mono', ui-monospace, monospace",
      fontSize: mountRef.current.clientWidth < 520 ? 11 : 12,
      lineHeight: 1.18,
      theme: { background: "#0b0908", foreground: "#e8e2d8" },
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    term.open(mountRef.current);
    termRef.current = term;

    const session = prewarmLiveSession();
    sessionRef.current = session;
    let attached = false;

    const sink = (chunk: Uint8Array) => {
      term.write(chunk);
      const signal = signalOf(session.transcript);
      if (sentRef.current && !submittedRef.current) {
        const typed = signalOf(submittedInstructionRef.current);
        if (typed && signal.includes(typed)) {
          submittedRef.current = true;
          session.send("\r");
        }
      }
    };

    const attachOnce = () => {
      if (attached || session.state === "starting" || session.state === "failed") return;
      attached = true;
      session.attach(sink);
    };

    const applyFit = () => {
      try {
        fit.fit();
      } catch {
        return;
      }
      sessionRef.current?.resize(term.cols, term.rows);
    };
    const observer = new ResizeObserver(applyFit);
    observer.observe(mountRef.current);

    const sync = () => {
      attachOnce();
      if (
        (session.state === "shell" || session.state === "launching") &&
        phaseRef.current === "connecting"
      ) {
        applyFit();
        setPhase("starting");
      }
      if (
        session.state === "ready" &&
        (phaseRef.current === "connecting" || phaseRef.current === "starting")
      ) {
        setPhase("ready");
      }
      if (session.state === "failed") setPhase("failed");
    };
    sync();
    const unsubscribe = session.onChange(sync);

    return () => {
      observer.disconnect();
      unsubscribe();
      session.detach();
      term.dispose();
      termRef.current = null;
    };
  }, [active, markDone, setPhase]);

  useEffect(() => {
    if (!sent || phase === "failed") return;
    let cancelled = false;
    let polling = false;

    const poll = async () => {
      if (polling) return;
      polling = true;
      try {
        const next = await sessionRef.current?.events();
        if (!cancelled && next) {
          const nextItems = flattenLiveItems(buildLiveTimelineModel(next).items);
          setItems(nextItems);
          const hasCompletedTool = nextItems.some(
            (item) => item.kind === "tool" && item.interaction.resultEvent,
          );
          const lastItem = nextItems.at(-1);
          if (
            phaseRef.current === "running" &&
            hasCompletedTool &&
            lastItem?.kind === "message" &&
            lastItem.event.role === "assistant" &&
            lastItem.event.content_text?.trim()
          ) {
            markDone();
          }
        }
      } catch {
        // A transient event projection failure should not tear down the live
        // session. The next poll can still observe canonical completion.
      } finally {
        polling = false;
      }
    };

    void poll();
    if (phase === "running") {
      const interval = window.setInterval(() => void poll(), 350);
      return () => {
        cancelled = true;
        window.clearInterval(interval);
      };
    }

    const finalPoll = window.setTimeout(() => void poll(), 250);
    return () => {
      cancelled = true;
      window.clearTimeout(finalPoll);
    };
  }, [markDone, phase, sent]);

  // The instruction reaches the PTY only once Claude's composer is up; until
  // then it waits here so the visitor never has to wait to press Send.
  const deliver = useCallback(() => {
    const session = sessionRef.current;
    const instruction = submittedInstructionRef.current;
    if (!session || !instruction || phaseRef.current !== "ready") return;
    setPhase("running");
    session.send(instruction);
    trackAcquisitionEvent("sandbox_send");
  }, [setPhase]);

  const run = useCallback(() => {
    if (!sessionRef.current || sentRef.current || phaseRef.current === "failed") return;
    const instruction = draft.trim();
    if (!instruction) return;
    sentRef.current = true;
    submittedInstructionRef.current = instruction;
    setSubmittedInstruction(instruction);
    setDraft("");
    setSent(true);
    deliver();
  }, [deliver, draft]);

  useEffect(() => {
    if (phase === "ready" && sentRef.current) deliver();
  }, [deliver, phase]);

  const runtime = phoneState(active, phase, sent);

  return (
    <>
      <PhoneFrame>
        <PhoneSessionScreen
          title="Live sandbox"
          transcript={{
            sentMessage: submittedInstruction ?? undefined,
            items,
          }}
          composerText={draft}
          composerDisabled={sent || phase === "failed"}
          runtimeLabel={runtime.label}
          runtimeDetail={runtime.detail}
          runtimeTone={runtime.tone}
          sendEnabled={active && phase !== "failed"}
          sent={sent}
          working={phase === "running"}
          machineName="sandbox"
          onComposerChange={setDraft}
          onSend={run}
        />
      </PhoneFrame>

      <div className="hero-live-terminal-window steer-live-terminal">
        <div className="hero-live-terminal-chrome">
          <span className="hero-live-terminal-dots" aria-hidden="true">
            <i /><i /><i />
          </span>
          <span className="hero-live-terminal-title">demo@cloudchamber · /demo-repo</span>
          <span className="hero-live-terminal-meta">
            <span aria-hidden="true" /> ephemeral
          </span>
        </div>
        <div className="hero-live-screen">
          <div className="hero-live-terminal" ref={mountRef} />
          {phase === "failed" && !sent && (
            <div className="hero-live-cover" role="status">
              <p>
                The live demo is unavailable.<br />
                <a href="#try">Watch the recorded session</a>
              </p>
            </div>
          )}
          {(!active || phase === "connecting") && (
            <div className="hero-live-cover">
              <span className="hero-live-spinner" aria-hidden="true" />
              <span>Starting a disposable Linux sandbox…</span>
            </div>
          )}
        </div>
      </div>
    </>
  );
}
