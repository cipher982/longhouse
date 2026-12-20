import { createElement, useCallback, useEffect, useSyncExternalStore } from "react";
import { useQueryClient, type QueryCache } from "@tanstack/react-query";
import type { TimelineSessionsListResponse } from "@/shared/api/agents";
import { needsSessionAttention } from "@/shared/session/sessionRuntime";
import { useDocumentVisible } from "@/shared/hooks/useDocumentVisible";
import { usePageMeta } from "@/shared/hooks/usePageMeta";

type NavigatorWithBadge = Navigator & {
  setAppBadge?: (contents?: number) => Promise<void>;
  clearAppBadge?: () => Promise<void>;
};

// This cue (hidden-tab title, favicon, app badge) is ambient: it never buzzes.
// Interrupting pushes are decided by the server, not derived here.

/**
 * Sessions that need the user, across every session list a page is showing.
 *
 * Only lists with a mounted observer count: those are the ones whose stream is
 * connected (the Timeline page's, or the rail's on a session page), so their
 * cache entries stay current while the tab is hidden. A list left behind in
 * the cache by a page that unmounted is a snapshot, not evidence.
 */
export function liveSessionAttentionCount(cache: QueryCache): number {
  const attention = new Set<string>();
  for (const query of cache.findAll({ queryKey: ["agent-sessions"] })) {
    if (query.getObserversCount() === 0) continue;
    const data = query.state.data as TimelineSessionsListResponse | undefined;
    if (!Array.isArray(data?.sessions)) continue;
    for (const card of data.sessions) {
      if (needsSessionAttention(card.head)) attention.add(card.thread_id);
    }
  }
  return attention.size;
}

function attentionTitle(count: number): string {
  if (count <= 1) {
    return "● Blocked · Longhouse";
  }
  return `● ${count} blocked · Longhouse`;
}

function setBrowserBadge(count: number) {
  if (typeof navigator === "undefined") {
    return;
  }
  const badgeNavigator = navigator as NavigatorWithBadge;
  if (count > 0 && typeof badgeNavigator.setAppBadge === "function") {
    void badgeNavigator.setAppBadge(count).catch(() => {});
    return;
  }
  if (count === 0 && typeof badgeNavigator.clearAppBadge === "function") {
    void badgeNavigator.clearAppBadge().catch(() => {});
  }
}

function setFaviconAttention(active: boolean) {
  if (typeof document === "undefined") {
    return;
  }
  const links = document.querySelectorAll<HTMLLinkElement>('link[rel="icon"]');
  for (const link of links) {
    const url = new URL(link.href);
    if (active) {
      url.searchParams.set("attention", "1");
    } else {
      url.searchParams.delete("attention");
    }
    if (link.href !== url.href) link.href = url.href;
  }
}

/**
 * Holds the document title only while it is mounted; usePageMeta puts the
 * page's own title back when the cue ends.
 */
function AttentionTitle({ count }: { count: number }): null {
  usePageMeta({ title: attentionTitle(count) });
  return null;
}

/** How many sessions need the user, and whether the hidden tab should say so. */
export function useAmbientSessionAttentionCue(): { count: number; cueing: boolean } {
  const queryClient = useQueryClient();
  const cache = queryClient.getQueryCache();
  const subscribe = useCallback(
    (onChange: () => void) =>
      cache.subscribe((event) => {
        if (event.query.queryKey[0] === "agent-sessions") onChange();
      }),
    [cache],
  );
  const snapshot = useCallback(() => liveSessionAttentionCount(cache), [cache]);
  const count = useSyncExternalStore(subscribe, snapshot, snapshot);
  const documentVisible = useDocumentVisible();
  const cueing = !documentVisible && count > 0;

  useEffect(() => {
    setBrowserBadge(cueing ? count : 0);
  }, [count, cueing]);

  useEffect(() => {
    setFaviconAttention(cueing);
    return () => {
      setFaviconAttention(false);
    };
  }, [cueing]);

  useEffect(() => {
    return () => {
      setBrowserBadge(0);
    };
  }, []);

  return { count, cueing };
}

/**
 * Title, favicon and app badge for a hidden tab while sessions need the user.
 * Mounted once in the app shell, fed by whichever session list is live.
 */
export function AmbientSessionAttentionCue() {
  const { count, cueing } = useAmbientSessionAttentionCue();
  return cueing ? createElement(AttentionTitle, { count }) : null;
}
