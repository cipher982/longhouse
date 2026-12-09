export type HostLinkState = "serving" | "updating" | "slow_update" | "unreachable";
export type RuntimeAdmission = "open" | "pending" | "draining";

export interface HostLifecycle {
  type?: "host.lifecycle";
  state: "updating" | "serving";
  runtime_epoch: string;
  attempt_id?: string | null;
  phase?: string | null;
  expected_back_by?: string | null;
  deadline?: string | null;
  cutoff?: string | null;
}

export interface HostHealthResponse {
  runtime?: { epoch?: string; admission?: RuntimeAdmission };
  build?: { commit?: string };
  frontend_assets?: string[] | null;
}

export interface HostLinkSnapshot {
  state: HostLinkState;
  claim: HostLifecycle | null;
  claimStartedAtMs: number | null;
  runtimeEpoch: string | null;
  admission: RuntimeAdmission | null;
  pageCommit: string | null;
  buildCommit: string | null;
  actionWaiting: boolean;
  showUpdating: boolean;
  reloadAvailable: boolean;
  elapsedSeconds: number;
}

export type HostHealthFetcher = () => Promise<HostHealthResponse>;

// Only a real git SHA names the page's build. A page built without one
// ("dev", or the timestamp an image build without .git once stamped) has an
// unknown identity, which is not "older than the server": comparing it
// showed every hosted visitor "Longhouse updated · Reload" on first load.
const GIT_SHA = /^[0-9a-f]{40}$/;

function pageBuildCommit(): string | null {
  if (typeof document === "undefined") return null;
  const commit = document.querySelector<HTMLMetaElement>(
    'meta[name="longhouse-build-commit"]',
  )?.content.trim();
  return commit && GIT_SHA.test(commit) ? commit : null;
}

function pageFrontendAssets(): string[] | null {
  if (typeof document === "undefined") return null;
  const assets = Array.from(document.querySelectorAll<HTMLScriptElement | HTMLLinkElement>(
    'script[type="module"][src^="/assets/"], link[rel="stylesheet"][href^="/assets/"]',
  )).map((node) => node.getAttribute(node.tagName === "SCRIPT" ? "src" : "href")!);
  return assets.length ? [...new Set(assets)].sort() : null;
}

function timestampMs(value: string | null | undefined): number | null {
  if (!value) return null;
  const parsed = Date.parse(value);
  return Number.isFinite(parsed) ? parsed : null;
}

function effectiveClaimDeadline(claim: HostLifecycle): number | null {
  const deadline = timestampMs(claim.deadline);
  const cutoff = timestampMs(claim.cutoff);
  if (deadline === null) return cutoff;
  if (cutoff === null) return deadline;
  return Math.min(deadline, cutoff);
}

/** The control plane's floor for expected_back_by: drain start plus at least 10 s. */
const MIN_EXPECTED_UPDATE_MS = 10_000;

export class HostLinkStore {
  private readonly listeners = new Set<() => void>();
  private readonly servingWaiters = new Set<() => void>();
  private readonly now: () => number;
  private readonly pageCommit: string | null;
  private readonly pageAssets: string[] | null;
  private claim: HostLifecycle | null = null;
  private claimStartedAtMs: number | null = null;
  private runtimeEpoch: string | null = null;
  private admission: RuntimeAdmission | null = null;
  private buildCommit: string | null = null;
  private frontendAssets: string[] | null = null;
  private servingEvidence = false;
  private lastServingEpoch: string | null = null;
  private healthFetcher: HostHealthFetcher | null = null;
  private healthRequest: Promise<void> | null = null;
  private monitorCount = 0;
  private tickTimer: ReturnType<typeof setInterval> | null = null;
  private healthTimer: ReturnType<typeof setTimeout> | null = null;
  private snapshot: HostLinkSnapshot;

  constructor(options: { pageCommit?: string | null; pageAssets?: string[] | null; now?: () => number } = {}) {
    this.pageCommit = options.pageCommit === undefined ? pageBuildCommit() : options.pageCommit;
    this.pageAssets = options.pageAssets === undefined ? pageFrontendAssets() : options.pageAssets;
    this.now = options.now ?? Date.now;
    this.snapshot = this.deriveSnapshot();
  }

  readonly getSnapshot = (): HostLinkSnapshot => this.snapshot;

  readonly subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };


  startMonitoring(fetchHealth: HostHealthFetcher): () => void {
    this.healthFetcher = fetchHealth;
    this.monitorCount += 1;
    if (this.monitorCount === 1) {
      this.syncTickTimer();
      void this.refreshHealth();
      this.syncHealthPoll();
    }

    let stopped = false;
    return () => {
      if (stopped) return;
      stopped = true;
      this.monitorCount = Math.max(0, this.monitorCount - 1);
      if (this.monitorCount > 0) return;
      clearInterval(this.tickTimer ?? undefined);
      this.tickTimer = null;
      clearTimeout(this.healthTimer ?? undefined);
      this.healthTimer = null;
      this.healthFetcher = null;
    };
  }

  refreshHealth(): Promise<void> {
    if (!this.healthFetcher) return Promise.resolve();
    if (this.healthRequest) return this.healthRequest;

    this.healthRequest = this.healthFetcher()
      .then((health) => this.observeHealth(health))
      .catch(() => this.observeHealthFailure())
      .finally(() => {
        this.healthRequest = null;
        this.syncHealthPoll();
      });
    return this.healthRequest;
  }

  observeHealth(health: HostHealthResponse): void {
    const epoch = health.runtime?.epoch || null;
    const admission = health.runtime?.admission || null;
    const buildCommit = health.build?.commit || null;
    if (epoch) this.runtimeEpoch = epoch;
    if (admission) this.admission = admission;
    if (buildCommit) this.buildCommit = buildCommit;
    this.frontendAssets = health.frontend_assets?.length ? [...health.frontend_assets].sort() : null;

    if (admission === "open") {
      this.markServing(epoch);
    } else if (admission === "pending" || admission === "draining") {
      this.servingEvidence = false;
    }

    this.refreshSnapshot();
  }

  observeConnected(input: {
    runtime_epoch?: string | null;
    admission?: RuntimeAdmission | null;
  }): void {
    const previousEpoch = this.runtimeEpoch;
    if (input.runtime_epoch) this.runtimeEpoch = input.runtime_epoch;
    if (input.admission) this.admission = input.admission;

    if (input.admission === "open") {
      this.markServing(input.runtime_epoch ?? null);
    } else if (input.admission === "pending" || input.admission === "draining") {
      this.servingEvidence = false;
    }

    this.refreshSnapshot();
    if (
      input.runtime_epoch &&
      previousEpoch &&
      input.runtime_epoch !== previousEpoch
    ) {
      void this.refreshHealth();
    }
  }

  observeLifecycle(lifecycle: HostLifecycle): void {
    if (lifecycle.state === "serving") {
      this.runtimeEpoch = lifecycle.runtime_epoch || this.runtimeEpoch;
      this.markServing(lifecycle.runtime_epoch || null);
      this.refreshSnapshot();
      void this.refreshHealth();
      return;
    }

    const isNewClaim =
      !this.claim ||
      (this.claim.attempt_id != null &&
        lifecycle.attempt_id != null &&
        this.claim.attempt_id !== lifecycle.attempt_id);
    this.servingEvidence = false;
    this.runtimeEpoch = lifecycle.runtime_epoch || this.runtimeEpoch;
    this.claim = lifecycle;
    if (isNewClaim || this.claimStartedAtMs === null) {
      this.claimStartedAtMs = this.now();
    }
    this.refreshSnapshot();
  }

  observeApiError(status: number, body: unknown): void {
    if (!body || typeof body !== "object") return;
    const response = body as {
      code?: unknown;
      runtime_epoch?: unknown;
      admission?: unknown;
      claim?: unknown;
    };
    if (typeof response.runtime_epoch === "string") {
      this.runtimeEpoch = response.runtime_epoch;
    }
    if (
      response.admission === "open" ||
      response.admission === "pending" ||
      response.admission === "draining"
    ) {
      this.admission = response.admission;
    }

    if (status === 503 && response.code === "runtime_restarting") {
      if (
        response.claim &&
        typeof response.claim === "object" &&
        (response.claim as HostLifecycle).state === "updating"
      ) {
        this.observeLifecycle(response.claim as HostLifecycle);
      } else {
        this.servingEvidence = false;
        this.refreshSnapshot();
      }
      return;
    }

    if (status === 503 && response.code === "runtime_unreachable") {
      this.servingEvidence = false;
      this.claim = null;
      this.claimStartedAtMs = null;
      this.refreshSnapshot();
    }
  }

  observeSuccessfulWrite(): void {
    const wasServing = this.snapshot.state === "serving";
    this.markServing(this.runtimeEpoch);
    this.refreshSnapshot();
    if (!wasServing) void this.refreshHealth();
  }

  observeHealthFailure(): void {
    if (!this.claim) this.servingEvidence = false;
    this.refreshSnapshot();
  }

  waitForServing(onServing: () => void): () => void {
    let active = true;
    const cancel = () => {
      if (!active) return;
      active = false;
      const wasWaiting = this.servingWaiters.delete(ready);
      if (wasWaiting) this.refreshSnapshot();
    };
    const ready = () => {
      if (!active) return;
      cancel();
      onServing();
    };

    if (this.snapshot.state === "serving") {
      queueMicrotask(ready);
    } else {
      this.servingWaiters.add(ready);
      this.refreshSnapshot();
      this.syncHealthPoll();
    }
    return cancel;
  }

  /** Recompute time-derived state; used by the monitor and deterministic tests. */
  refreshSnapshot(): void {
    const next = this.deriveSnapshot();
    const waiters =
      next.state === "serving" ? Array.from(this.servingWaiters) : [];
    if (waiters.length > 0) this.servingWaiters.clear();
    const snapshot = waiters.length > 0 ? this.deriveSnapshot() : next;
    if (!this.sameSnapshot(this.snapshot, snapshot)) {
      this.snapshot = snapshot;
      for (const listener of this.listeners) listener();
    }
    this.syncTickTimer();
    this.syncHealthPoll();
    for (const waiter of waiters) waiter();
  }

  private deriveSnapshot(): HostLinkSnapshot {
    const now = this.now();
    let state: HostLinkState = "unreachable";
    if (this.servingEvidence) {
      state = "serving";
    } else if (this.claim) {
      const deadline = effectiveClaimDeadline(this.claim);
      if (deadline !== null && now >= deadline) {
        state = "unreachable";
      } else {
        const expectedBack = timestampMs(this.claim.expected_back_by);
        // "Taking longer" is measured from when this page saw the update start,
        // never less than the shortest update the server plans for. The served
        // expected_back_by was anchored when the warm candidate was created, 10
        // to 18 s before the drain, so every deploy after a tenant's first
        // opened with the amber "Update is taking longer than usual · 0s".
        const seenSince = this.claimStartedAtMs ?? now;
        const slowAt = expectedBack === null ? null : Math.max(expectedBack, seenSince + MIN_EXPECTED_UPDATE_MS);
        state = slowAt !== null && now >= slowAt ? "slow_update" : "updating";
      }
    }

    const elapsedSeconds =
      this.claimStartedAtMs === null
        ? 0
        : Math.max(0, Math.floor((now - this.claimStartedAtMs) / 1_000));
    const actionWaiting = this.servingWaiters.size > 0;
    const reloadAvailable =
      state === "serving" &&
      Boolean(this.pageAssets && this.frontendAssets &&
        this.frontendAssets.some((asset) => !this.pageAssets?.includes(asset)));

    return {
      state,
      claim: this.claim,
      claimStartedAtMs: this.claimStartedAtMs,
      runtimeEpoch: this.runtimeEpoch,
      admission: this.admission,
      pageCommit: this.pageCommit,
      buildCommit: this.buildCommit,
      actionWaiting,
      showUpdating: state === "updating" && (elapsedSeconds >= 2 || actionWaiting),
      reloadAvailable,
      elapsedSeconds,
    };
  }

  private markServing(epoch: string | null): void {
    this.servingEvidence = true;
    this.claim = null;
    this.claimStartedAtMs = null;
    this.admission = "open";
    if (!epoch) return;
    this.runtimeEpoch = epoch;
    const previousServingEpoch = this.lastServingEpoch;
    this.lastServingEpoch = epoch;
    if (previousServingEpoch && previousServingEpoch !== epoch) {
      this.requestViewRefresh(epoch);
    }
  }

  private requestViewRefresh(epoch: string): void {
    if (typeof window === "undefined") return;
    window.dispatchEvent(
      new CustomEvent("longhouse:host-link-epoch-changed", { detail: { epoch } }),
    );
  }

  private sameSnapshot(a: HostLinkSnapshot, b: HostLinkSnapshot): boolean {
    return (
      a.state === b.state &&
      a.claim === b.claim &&
      a.claimStartedAtMs === b.claimStartedAtMs &&
      a.runtimeEpoch === b.runtimeEpoch &&
      a.admission === b.admission &&
      a.pageCommit === b.pageCommit &&
      a.buildCommit === b.buildCommit &&
      a.actionWaiting === b.actionWaiting &&
      a.showUpdating === b.showUpdating &&
      a.reloadAvailable === b.reloadAvailable &&
      a.elapsedSeconds === b.elapsedSeconds
    );
  }

  private syncTickTimer(): void {
    const needsTick =
      this.monitorCount > 0 && (this.claim !== null || this.claimStartedAtMs !== null);
    if (!needsTick) {
      clearInterval(this.tickTimer ?? undefined);
      this.tickTimer = null;
      return;
    }
    if (this.tickTimer !== null) return;
    this.tickTimer = setInterval(() => this.refreshSnapshot(), 1_000);
  }

  private syncHealthPoll(): void {
    if (this.monitorCount === 0 || !this.healthFetcher) return;
    const shouldPoll = this.snapshot.state !== "serving" || this.servingWaiters.size > 0;

    if (!shouldPoll) {
      clearTimeout(this.healthTimer ?? undefined);
      this.healthTimer = null;
      return;
    }
    if (this.healthTimer !== null) return;

    this.healthTimer = setTimeout(() => {
      this.healthTimer = null;
      void this.refreshHealth();
    }, 2_000);
  }
}

export const hostLinkStore = new HostLinkStore();


export function startHostLinkMonitoring(fetchHealth: HostHealthFetcher): () => void {
  return hostLinkStore.startMonitoring(fetchHealth);
}

export function observeHostLifecycle(lifecycle: HostLifecycle): void {
  hostLinkStore.observeLifecycle(lifecycle);
}

export function observeHostLinkConnected(input: {
  runtime_epoch?: string | null;
  admission?: RuntimeAdmission | null;
}): void {
  hostLinkStore.observeConnected(input);
}

export function observeHostLinkApiError(status: number, body: unknown): void {
  hostLinkStore.observeApiError(status, body);
}

export function observeHostLinkSuccessfulWrite(): void {
  hostLinkStore.observeSuccessfulWrite();
}
