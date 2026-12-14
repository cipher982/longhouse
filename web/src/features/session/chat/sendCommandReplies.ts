/**
 * Ephemeral in-memory map of immediate provider command replies from
 * `POST /api/sessions/{id}/input`, keyed by `client_request_id`.
 *
 * Lets both the optimistic outbox row and the echoed transcript row (for
 * providers whose transcript does not echo a command record, like Codex or
 * OpenCode) keep the provider's immediate confirmation during the session.
 */
import type { InputCommandResponse } from "@/shared/api/sessionChat";

const MAX_REPLIES = 64;
const repliesByRequestId = new Map<string, InputCommandResponse>();

export function rememberSendCommandReply(
  clientRequestId: string | null | undefined,
  command: InputCommandResponse | null | undefined,
): void {
  if (!clientRequestId || !command) return;
  if (repliesByRequestId.has(clientRequestId)) {
    repliesByRequestId.delete(clientRequestId);
  }
  repliesByRequestId.set(clientRequestId, command);
  while (repliesByRequestId.size > MAX_REPLIES) {
    const oldest = repliesByRequestId.keys().next().value;
    if (oldest === undefined) break;
    repliesByRequestId.delete(oldest);
  }
}

export function localSendCommandReply(
  clientRequestId: string | null | undefined,
): InputCommandResponse | null {
  if (!clientRequestId) return null;
  return repliesByRequestId.get(clientRequestId) ?? null;
}
