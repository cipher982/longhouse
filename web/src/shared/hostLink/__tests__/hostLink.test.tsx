import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { act, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { HOST_LINK_COPY } from "../copy";
import { HostLinkBanner } from "../HostLinkBanner";
import { HostLinkStore, type HostLifecycle } from "../store";

const pageCommit = "page-commit";
const claim = (overrides: Partial<HostLifecycle> = {}): HostLifecycle => ({
  type: "host.lifecycle",
  state: "updating",
  runtime_epoch: "runtime-1",
  attempt_id: "attempt-1",
  phase: "drain",
  expected_back_by: "2026-10-06T12:00:10.000Z",
  deadline: "2026-10-06T12:00:30.000Z",
  cutoff: "2026-10-06T12:00:40.000Z",
  ...overrides,
});

describe("host-link store", () => {
  it("keeps a drain announcement through proxy misses but bounds a missing deadline", () => {
    let now = 0;
    const store = new HostLinkStore({ pageCommit, now: () => now });
    store.observeLifecycle({ state: "updating", runtime_epoch: "old" });
    store.observeApiError(503, { code: "runtime_unreachable" });
    expect(store.getSnapshot().state).toBe("updating");
    now = 12_000;
    store.observeApiError(503, { code: "runtime_unreachable" });
    expect(store.getSnapshot().state).toBe("slow_update");
    now = 30_000;
    store.refreshSnapshot();
    expect(store.getSnapshot().state).toBe("unreachable");
    store.observeConnected({ admission: "open", runtime_epoch: "new" });
    expect(store.getSnapshot().state).toBe("serving");
  });

  it("gives serving evidence precedence over an active claim", () => {
    const store = new HostLinkStore({
      pageCommit,
      now: () => Date.parse("2026-10-06T12:00:00.000Z"),
    });
    store.observeLifecycle(claim());
    expect(store.getSnapshot().state).toBe("updating");

    store.observeSuccessfulWrite();
    expect(store.getSnapshot()).toMatchObject({ state: "serving", claim: null });

    store.observeLifecycle(claim());
    store.observeConnected({
      runtime_epoch: "runtime-open",
      admission: "open",
    });
    expect(store.getSnapshot()).toMatchObject({ state: "serving", claim: null });

    store.observeLifecycle(claim());
    store.observeLifecycle(claim({ state: "serving" }));
    expect(store.getSnapshot()).toMatchObject({ state: "serving", claim: null });
  });

  it("refetches for an epoch change without treating the epoch as serving evidence", async () => {
    const fetchHealth = vi
      .fn()
      .mockResolvedValueOnce({
        runtime: { epoch: "runtime-1", admission: "draining" as const },
      })
      .mockResolvedValueOnce({
        runtime: { epoch: "runtime-2", admission: "draining" as const },
      });
    const store = new HostLinkStore({
      pageCommit,
      now: () => Date.parse("2026-10-06T12:00:00.000Z"),
    });
    const stop = store.startMonitoring(fetchHealth);
    await store.refreshHealth();
    store.observeLifecycle(claim());
    store.observeConnected({ runtime_epoch: "runtime-2" });
    await store.refreshHealth();

    expect(fetchHealth).toHaveBeenCalledTimes(2);
    expect(store.getSnapshot()).toMatchObject({
      state: "updating",
      runtimeEpoch: "runtime-2",
      claim: { attempt_id: "attempt-1" },
    });
    stop();
  });

  it("resumes multiple queued sends in FIFO order", () => {
    const store = new HostLinkStore({
      pageCommit,
      now: () => Date.parse("2026-10-06T12:00:00.000Z"),
    });
    store.observeLifecycle(claim());
    const resumed: string[] = [];
    store.waitForServing(() => resumed.push("first"));
    store.waitForServing(() => resumed.push("second"));
    store.waitForServing(() => resumed.push("third"));

    store.observeLifecycle(claim({ state: "serving" }));

    expect(resumed).toEqual(["first", "second", "third"]);
  });

  it("moves to slow_update at expected_back_by and unreachable at the deadline", () => {
    let now = Date.parse("2026-10-06T12:00:00.000Z");
    const store = new HostLinkStore({ pageCommit, now: () => now });
    store.observeLifecycle(claim());

    now += 9_999;
    store.refreshSnapshot();
    expect(store.getSnapshot().state).toBe("updating");

    now += 1;
    store.refreshSnapshot();
    expect(store.getSnapshot()).toMatchObject({
      state: "slow_update",
      elapsedSeconds: 10,
    });

    now = Date.parse("2026-10-06T12:00:30.000Z");
    store.refreshSnapshot();
    expect(store.getSnapshot().state).toBe("unreachable");
  });

  it("does not call an update slow before this page has watched it for 10 s, even when expected_back_by already passed", () => {
    // The served expected_back_by was anchored when the warm candidate was
    // created, before the drain, so it could already be in the past when the
    // first claim arrived (rh canary, 2026-12-09: 5.9 s before the drain).
    let now = Date.parse("2026-10-06T12:00:20.000Z");
    const store = new HostLinkStore({ pageCommit, now: () => now });
    store.observeLifecycle(claim({ expected_back_by: "2026-10-06T12:00:14.000Z", deadline: "2026-10-06T12:01:00.000Z", cutoff: "2026-10-06T12:02:00.000Z" }));
    expect(store.getSnapshot().state).toBe("updating");

    now += 9_999;
    store.refreshSnapshot();
    expect(store.getSnapshot().state).toBe("updating");

    now += 1;
    store.refreshSnapshot();
    expect(store.getSnapshot().state).toBe("slow_update");
  });

  it("recovers from an initial health failure and offers the changed build", async () => {
    vi.useFakeTimers();
    const fetchHealth = vi
      .fn()
      .mockRejectedValueOnce(new Error("host is offline"))
      .mockResolvedValueOnce({
        runtime: { epoch: "runtime-recovered", admission: "open" as const },
        build: { commit: "new-commit" },
        frontend_assets: ["/assets/new.js"],
      });
    const store = new HostLinkStore({ pageCommit, pageAssets: ["/assets/old.js"] });
    const stop = store.startMonitoring(fetchHealth);
    try {
      await act(async () => {
        await store.refreshHealth();
      });
      expect(store.getSnapshot().state).toBe("unreachable");

      await act(async () => {
        await vi.advanceTimersByTimeAsync(2_000);
      });
      expect(fetchHealth).toHaveBeenCalledTimes(2);
      expect(store.getSnapshot()).toMatchObject({
        state: "serving",
        reloadAvailable: true,
      });
    } finally {
      stop();
      vi.useRealTimers();
    }
  });

  it("keeps polling after claim expiry until the host serves again", async () => {
    vi.useFakeTimers();
    let now = Date.parse("2026-10-06T12:00:00.000Z");
    const fetchHealth = vi
      .fn()
      .mockResolvedValueOnce({
        runtime: { epoch: "runtime-1", admission: "open" as const },
        build: { commit: pageCommit },
      })
      .mockResolvedValueOnce({
        runtime: { epoch: "runtime-2", admission: "open" as const },
        build: { commit: "new-commit" },
        frontend_assets: ["/assets/new.js"],
      });
    const store = new HostLinkStore({ pageCommit, pageAssets: ["/assets/old.js"], now: () => now });
    const stop = store.startMonitoring(fetchHealth);
    try {
      await act(async () => {
        await store.refreshHealth();
      });
      store.observeLifecycle(
        claim({
          expected_back_by: new Date(now + 1_000).toISOString(),
          deadline: new Date(now + 2_000).toISOString(),
          cutoff: new Date(now + 3_000).toISOString(),
        }),
      );
      now += 2_000;
      act(() => store.refreshSnapshot());
      expect(store.getSnapshot().state).toBe("unreachable");

      await act(async () => {
        await vi.advanceTimersByTimeAsync(2_000);
      });
      expect(fetchHealth).toHaveBeenCalledTimes(2);
      expect(store.getSnapshot()).toMatchObject({
        state: "serving",
        reloadAvailable: true,
      });
    } finally {
      stop();
      vi.useRealTimers();
    }
  });

  it("keeps the health endpoint polling every two seconds while a claim is held", async () => {
    vi.useFakeTimers();
    const fetchHealth = vi.fn(async () => ({
      runtime: { epoch: "runtime-1", admission: "draining" as const },
    }));
    const store = new HostLinkStore({
      pageCommit,
      now: () => Date.parse("2026-10-06T12:00:00.000Z"),
    });
    store.observeLifecycle(claim());
    const stop = store.startMonitoring(fetchHealth);
    await act(async () => {
      await Promise.resolve();
    });
    expect(fetchHealth).toHaveBeenCalledTimes(1);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });
    expect(fetchHealth).toHaveBeenCalledTimes(2);

    stop();
    vi.useRealTimers();
  });

  it("does not run a background 1s tick interval while serving with no active claim", async () => {
    vi.useFakeTimers();
    const now = vi.fn(() => Date.parse("2026-10-06T12:00:00.000Z"));
    const fetchHealth = vi.fn(async () => ({
      runtime: { epoch: "runtime-1", admission: "open" as const },
      build: { commit: pageCommit },
    }));
    const store = new HostLinkStore({ pageCommit, now });
    const stop = store.startMonitoring(fetchHealth);
    try {
      await act(async () => {
        await store.refreshHealth();
      });
      expect(store.getSnapshot().state).toBe("serving");
      const callsWhileServing = now.mock.calls.length;

      await act(async () => {
        await vi.advanceTimersByTimeAsync(10_000);
      });
      expect(now.mock.calls.length).toBe(callsWhileServing);

      // An active claim arms the 1s tick timer and advances elapsedSeconds.
      store.observeLifecycle(claim());
      const callsAfterClaim = now.mock.calls.length;
      await act(async () => {
        await vi.advanceTimersByTimeAsync(3_000);
      });
      expect(now.mock.calls.length).toBeGreaterThan(callsAfterClaim);

      // Returning to serving disarms the 1s tick timer again (flush the
      // lifecycle-triggered health refresh before counting idle ticks).
      store.observeLifecycle(claim({ state: "serving" }));
      await act(async () => {
        await store.refreshHealth();
      });
      const callsAfterRecover = now.mock.calls.length;
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5_000);
      });
      expect(now.mock.calls.length).toBe(callsAfterRecover);
    } finally {
      stop();
      vi.useRealTimers();
    }
  });
});

describe("host-link banner", () => {
  it("stays hidden during the first two seconds unless an action waits", () => {
    let now = Date.parse("2026-10-06T12:00:00.000Z");
    const store = new HostLinkStore({ pageCommit, now: () => now });
    store.observeLifecycle(claim());
    const { unmount } = render(<HostLinkBanner store={store} />);
    expect(screen.queryByTestId("host-link-banner")).not.toBeInTheDocument();

    now += 1_999;
    act(() => store.refreshSnapshot());
    expect(screen.queryByTestId("host-link-banner")).not.toBeInTheDocument();

    now += 1;
    act(() => store.refreshSnapshot());
    expect(screen.getByText(HOST_LINK_COPY.updatingBar)).toBeInTheDocument();
    unmount();

    const actionStore = new HostLinkStore({ pageCommit, now: () => now });
    actionStore.observeLifecycle(claim());
    const stopWaiting = actionStore.waitForServing(() => {});
    render(<HostLinkBanner store={actionStore} />);
    expect(screen.getByText(HOST_LINK_COPY.updatingBar)).toBeInTheDocument();
    stopWaiting();
  });

  it("shows the amber elapsed copy for slow_update", () => {
    let now = Date.parse("2026-10-06T12:00:00.000Z");
    const store = new HostLinkStore({ pageCommit, now: () => now });
    store.observeLifecycle(claim());
    now += 12_000;
    act(() => store.refreshSnapshot());
    render(<HostLinkBanner store={store} />);

    expect(screen.getByTestId("host-link-banner")).toHaveAttribute(
      "data-state",
      "slow_update",
    );
    expect(
      screen.getByText(`${HOST_LINK_COPY.slowUpdateHeadline} · 12s`),
    ).toBeInTheDocument();
  });

  it("offers reload when web assets change, not for a backend-only release", () => {
    const store = new HostLinkStore({ pageCommit, pageAssets: ["/assets/app-old.js"] });
    const { rerender } = render(<HostLinkBanner store={store} />);

    act(() =>
      store.observeHealth({
        runtime: { epoch: "runtime-1", admission: "open" },
        build: { commit: pageCommit },
        frontend_assets: ["/assets/app-old.js"],
      }),
    );
    expect(screen.queryByTestId("host-link-banner")).not.toBeInTheDocument();

    act(() =>
      store.observeHealth({
        runtime: { epoch: "runtime-1", admission: "open" },
        build: { commit: "new-commit" },
        frontend_assets: ["/assets/app-old.js"],
      }),
    );
    expect(screen.queryByTestId("host-link-banner")).not.toBeInTheDocument();
    act(() => store.observeHealth({
      runtime: { epoch: "runtime-1", admission: "open" },
      build: { commit: "new-commit" },
      frontend_assets: ["/assets/app-new.js"],
    }));
    rerender(<HostLinkBanner store={store} />);
    expect(screen.getByRole("button", { name: HOST_LINK_COPY.reload })).toBeInTheDocument();
  });
});

describe("host-link schema copy", () => {
  it("matches the canonical schema strings", () => {
    const schema = readFileSync(resolve(process.cwd(), "../schemas/host_link.yml"), "utf8");
    const keyForCopy: Record<keyof typeof HOST_LINK_COPY, string> = {
      updatingBar: "updating.web_bar",
      slowUpdateHeadline: "slow_update.headline",
      sendQueued: "send_queued",
      reload: "web_reload",
    };

    for (const [copyKey, schemaKey] of Object.entries(keyForCopy)) {
      const line = schema
        .split(/\r?\n/)
        .find((candidate) => candidate.trimStart().startsWith(`${schemaKey}:`));
      expect(line, `missing ${schemaKey} in schemas/host_link.yml`).toBeDefined();
      const value = line!.slice(line!.indexOf(":") + 1).trim();
      expect(HOST_LINK_COPY[copyKey as keyof typeof HOST_LINK_COPY]).toBe(value);
    }
  });
});

describe("page build identity", () => {
  const serving = { runtime: { epoch: "runtime-1", admission: "open" as const } };
  const served = "d15791ec4434085c71f8f90945f6fb784e00fb0b";

  it("ignores prerendered route styles when comparing the shell assets", () => {
    const script = document.createElement("script");
    script.type = "module";
    script.src = "/assets/entry.js";
    const shellStyle = document.createElement("link");
    shellStyle.rel = "stylesheet";
    shellStyle.href = "/assets/entry.css";
    const routeStyle = document.createElement("link");
    routeStyle.rel = "stylesheet";
    routeStyle.href = "/assets/docs.css";
    document.head.append(script, shellStyle, routeStyle);
    try {
      const store = new HostLinkStore();
      store.observeHealth({ ...serving, frontend_assets: ["/assets/entry.css", "/assets/entry.js"] });
      expect(store.getSnapshot().reloadAvailable).toBe(false);
      store.observeHealth({ ...serving, frontend_assets: ["/assets/entry-new.css", "/assets/entry.js"] });
      expect(store.getSnapshot().reloadAvailable).toBe(true);
    } finally {
      script.remove();
      shellStyle.remove();
      routeStyle.remove();
    }
  });

  async function snapshotWithMeta(content: string) {
    const meta = document.createElement("meta");
    meta.name = "longhouse-build-commit";
    meta.content = content;
    document.head.appendChild(meta);
    try {
      const store = new HostLinkStore({});
      const stop = store.startMonitoring(async () => ({ ...serving, build: { commit: served } }));
      await store.refreshHealth();
      stop();
      return store.getSnapshot();
    } finally {
      meta.remove();
    }
  }

  it("never offers a reload when the page's own commit is unknown", async () => {
    // What an image build without .git stamped: every hosted visitor saw
    // "Longhouse updated · Reload" on first load (2026-10-07).
    expect((await snapshotWithMeta("muy1tjzh")).reloadAvailable).toBe(false);
    expect((await snapshotWithMeta("dev")).reloadAvailable).toBe(false);
  });

  it("does not compare commits when the web asset identity is unknown", async () => {
    expect((await snapshotWithMeta("767a1ba6d74949956bee8f83463b227d8f24dcf8")).reloadAvailable).toBe(false);
    expect((await snapshotWithMeta(served)).reloadAvailable).toBe(false);
  });
});
