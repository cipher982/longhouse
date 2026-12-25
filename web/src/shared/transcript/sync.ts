import { queryOptions, type QueryClient } from "@tanstack/react-query";
import { fetchSessionTranscript } from "@/shared/api/agents";
import { applyAnswer, askFor, type TranscriptWants, type TranscriptWindow } from "./window";

/**
 * Keeps held transcript windows as the server reads them now.
 *
 * There is one way a window changes: an ask is answered. A stream frame, a
 * reconnect, a tab shown again, scrolling up, a link to a row and a disk copy
 * all end in the same ask. One runs per window at a time. What is wanted
 * meanwhile waits for the next, which starts after it was wanted and so covers
 * whatever changed.
 */
export type BranchMode = "head" | "all";

const HELD = {
  // No clock or focus makes a window stale, and whole-cache invalidation
  // skips it: the stream says when to ask.
  staleTime: "static",
  gcTime: 5 * 60_000,
  retry: false,
  // Rows keep their identity through `applyAnswer`; comparing them deeply
  // again would cost the whole window on every ask.
  structuralSharing: false,
} as const;

export function transcriptQuery(queryClient: QueryClient, sessionId: string | null, branchMode: BranchMode = "head") {
  return queryOptions<TranscriptWindow>({
    queryKey: ["session-transcript", sessionId, branchMode] as const,
    // Runs only while nothing is held: everything after that is an ask.
    queryFn: () => syncTranscript(queryClient, sessionId!, branchMode),
    enabled: Boolean(sessionId),
    ...HELD,
  });
}

export function heldTranscript(
  queryClient: QueryClient,
  sessionId: string,
  branchMode: BranchMode = "head",
): TranscriptWindow | undefined {
  return queryClient.getQueryData<TranscriptWindow>(["session-transcript", sessionId, branchMode]);
}

/** Replaces the window held. Only an answer and a disk copy do this. */
export function holdTranscript(
  queryClient: QueryClient,
  sessionId: string,
  branchMode: BranchMode,
  window: TranscriptWindow,
): void {
  if (!queryClient.getQueryDefaults(["session-transcript"]).staleTime) {
    queryClient.setQueryDefaults(["session-transcript"], HELD);
  }
  queryClient.setQueryData<TranscriptWindow>(["session-transcript", sessionId, branchMode], window);
}

/**
 * Between the starts of two asks for one window, so a busy turn's writes share
 * one. At 250 a saved row could land after the live reply below it was already
 * drawn, and push it down (`make session-replay ONLY=steer_mid_reply FAULTS=duplicate`).
 */
export const ASK_MIN_GAP_MS = 100;

type Waiting = {
  wants: Required<TranscriptWants>;
  promise: Promise<TranscriptWindow>;
  resolve: (window: TranscriptWindow) => void;
  reject: (error: unknown) => void;
};

function waiting(): Waiting {
  let resolve!: Waiting["resolve"];
  let reject!: Waiting["reject"];
  const promise = new Promise<TranscriptWindow>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  // Every caller that cares holds the same promise; one that does not must
  // not turn a failed ask into an unhandled rejection.
  promise.catch(() => undefined);
  return { wants: { extend: 0, reach: null }, promise, resolve, reject };
}

class Lane {
  private next: Waiting | null = null;
  private running = false;
  private lastStart = Number.NEGATIVE_INFINITY;

  constructor(
    private readonly queryClient: QueryClient,
    private readonly sessionId: string,
    private readonly branchMode: BranchMode,
  ) {}

  want({ extend = 0, reach = null }: TranscriptWants): Promise<TranscriptWindow> {
    this.next ??= waiting();
    this.next.wants.extend += extend;
    this.next.wants.reach = reach ?? this.next.wants.reach;
    const { promise } = this.next;
    if (!this.running) void this.run();
    return promise;
  }

  private async run(): Promise<void> {
    this.running = true;
    while (this.next) {
      const wait = this.lastStart + ASK_MIN_GAP_MS - Date.now();
      // A reader waiting for rows is not held back.
      if (wait > 0 && this.next.wants.extend === 0 && !this.next.wants.reach) {
        await new Promise((done) => setTimeout(done, wait));
      }
      const round: Waiting = this.next;
      this.next = null;
      this.lastStart = Date.now();
      try {
        round.resolve(await this.ask(round.wants));
      } catch (error) {
        round.reject(error);
      }
    }
    this.running = false;
  }

  private async ask(wants: TranscriptWants): Promise<TranscriptWindow> {
    for (;;) {
      const held = heldTranscript(this.queryClient, this.sessionId, this.branchMode);
      const answer = await fetchSessionTranscript(this.sessionId, askFor(held, wants, this.branchMode));
      // The answer names rows of the window it was asked from. If that one was
      // replaced (the cache cleared), ask from the new one. An ask from nothing
      // names none, and replaces a disk copy painted meanwhile.
      if (held && heldTranscript(this.queryClient, this.sessionId, this.branchMode) !== held) continue;
      const window = applyAnswer(held, answer, wants);
      holdTranscript(this.queryClient, this.sessionId, this.branchMode, window);
      return window;
    }
  }
}

const lanes = new WeakMap<QueryClient, Map<string, Lane>>();

/**
 * Asks for the window as it is now, and for what the reader wants beyond it.
 * Resolves with the answer of an ask that started after this call, already
 * held; rejects when that ask failed, and what was held stays.
 */
export function syncTranscript(
  queryClient: QueryClient,
  sessionId: string,
  branchMode: BranchMode = "head",
  wants: TranscriptWants = {},
): Promise<TranscriptWindow> {
  let byWindow = lanes.get(queryClient);
  if (!byWindow) lanes.set(queryClient, (byWindow = new Map()));
  const key = `${sessionId}:${branchMode}`;
  let lane = byWindow.get(key);
  if (!lane) byWindow.set(key, (lane = new Lane(queryClient, sessionId, branchMode)));
  return lane.want(wants);
}

const RETRY_BASE_MS = 1_000;
const RETRY_MAX_MS = 15_000;

export interface TranscriptFollower {
  /**
   * Something about the session changed, or may have while nobody watched.
   * `shown` runs once the window holds that change.
   */
  changed: (shown?: () => void) => void;
  stop: () => void;
}

/**
 * Syncs a window on every change, and again after a failure until one lands:
 * a turn's last reply can be the last change for a long while.
 */
export function followTranscript(
  queryClient: QueryClient,
  sessionId: string,
  branchMode: BranchMode = "head",
): TranscriptFollower {
  let failures = 0;
  let retry: ReturnType<typeof setTimeout> | null = null;
  let stopped = false;
  let waitingToShow: (() => void)[] = [];
  const sync = () => {
    if (retry !== null) clearTimeout(retry);
    retry = null;
    const covered = waitingToShow;
    syncTranscript(queryClient, sessionId, branchMode).then(
      () => {
        failures = 0;
        if (stopped) return;
        const due = covered.filter((shown) => waitingToShow.includes(shown));
        waitingToShow = waitingToShow.filter((shown) => !due.includes(shown));
        for (const shown of due) shown();
      },
      () => {
        if (stopped || retry !== null) return;
        retry = setTimeout(sync, Math.min(RETRY_BASE_MS * 2 ** failures, RETRY_MAX_MS));
        failures += 1;
      },
    );
  };
  return {
    changed: (shown) => {
      if (stopped) return;
      if (shown) waitingToShow = [...waitingToShow, shown];
      sync();
    },
    stop: () => {
      stopped = true;
      if (retry !== null) clearTimeout(retry);
    },
  };
}
