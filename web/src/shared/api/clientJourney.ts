import { useEffect, useRef } from "react";

type Operation = "timeline" | "read" | "launch" | "send";
type Outcome = "ok" | "failed" | "auth" | "server" | "network" | "decode" | "cancel" | "timeout";

export function failureReason(error: unknown): Outcome {
  if (error instanceof Error && error.name === "AbortError") return "cancel";
  if (error instanceof SyntaxError) return "decode";
  const status = (error as { status?: number } | null)?.status;
  if (status === 401 || status === 403) return "auth";
  if (status && status >= 500) return "server";
  return error instanceof TypeError ? "network" : "failed";
}

export function beginJourney(op: Operation): (outcome: Outcome) => void {
  if (typeof window === "undefined" || !location.hostname.endsWith(".longhouse.ai") ||
      document.hidden || !globalThis.crypto?.randomUUID) return () => {};
  const attempt = crypto.randomUUID();
  const report = (outcome: Outcome | "start") => {
    const query = new URLSearchParams({ surface: "web", op, attempt, outcome });
    void fetch("https://control.longhouse.ai/api/journeys?" + query, {
      method: "POST", mode: "no-cors", credentials: "omit", referrerPolicy: "no-referrer", keepalive: true,
    }).catch(() => {});
  };
  let finished = false;
  const cancel = () => { if (document.hidden) finish("cancel"); };
  const timer = window.setTimeout(() => report("timeout"), 15000);
  const finish = (outcome: Outcome) => {
    if (finished) return;
    finished = true;
    window.clearTimeout(timer);
    document.removeEventListener("visibilitychange", cancel);
    report(outcome);
  };
  document.addEventListener("visibilitychange", cancel);
  report("start");
  return finish;
}

// Observe the committed query result, including foreground refetches over cached content.
export function useReadJourney(op: "timeline" | "read", key: string | null | undefined,
  fetching: boolean, ready: boolean, error: unknown) {
  const current = useRef<ReturnType<typeof beginJourney> | null>(null);
  useEffect(() => () => {
    current.current?.("cancel");
    current.current = null;
  }, [key]);
  useEffect(() => {
    if (!key) return;
    if (fetching) {
      current.current ??= beginJourney(op);
    } else if (current.current) {
      current.current(error ? failureReason(error) : ready ? "ok" : "decode");
      current.current = null;
    }
  }, [op, key, fetching, ready, error]);
}
