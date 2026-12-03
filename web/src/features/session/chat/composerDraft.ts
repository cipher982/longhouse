import { useEffect, useState } from "react";

import { clearUnsentAttachments } from "./useComposerAttachments";

const DRAFT_PREFIX = "longhouse:composer-draft:";

function readDraft(sessionId: string): string {
  try {
    return window.sessionStorage.getItem(DRAFT_PREFIX + sessionId) ?? "";
  } catch {
    return "";
  }
}

/**
 * Unsent composer text, kept for this tab. Signing in again, a reload or moving
 * between sessions replaces the page, and none of those should eat a message.
 * Per tab, so two tabs on one session do not overwrite each other.
 *
 * Text being edited out of the send queue already has a durable home, so the
 * caller turns `keep` off while editing it.
 */
export function useComposerDraft(
  sessionId: string,
  keep: boolean,
): [string, (draft: string) => void] {
  const [draft, setDraft] = useState(() => readDraft(sessionId));
  useEffect(() => {
    if (!keep) return;
    try {
      if (draft) window.sessionStorage.setItem(DRAFT_PREFIX + sessionId, draft);
      else window.sessionStorage.removeItem(DRAFT_PREFIX + sessionId);
    } catch {
      // Storage is full or disabled; the draft lives as long as the page.
    }
  }, [draft, keep, sessionId]);
  return [draft, setDraft];
}

/** An explicit sign-out leaves nothing behind. */
export function clearComposerDrafts(): void {
  clearUnsentAttachments();
  try {
    for (const key of Object.keys(window.sessionStorage)) {
      if (key.startsWith(DRAFT_PREFIX)) window.sessionStorage.removeItem(key);
    }
  } catch {
    // Storage is disabled, so nothing was kept.
  }
}
