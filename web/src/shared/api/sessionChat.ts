import { beginJourney, failureReason } from "./clientJourney";
import { request } from "./base";
import type { SessionLockInfo } from "./types";

export async function fetchSessionLockStatus(sessionId: string): Promise<SessionLockInfo> {
  return request<SessionLockInfo>(`/sessions/${sessionId}/lock`);
}

/**
 * `auto` is Send: the server steers a running turn at its next steer point or
 * starts a turn. `follow_up` is the explicit choice to wait for the running
 * turn to end. `steer` is what the server reports when an `auto` entered a
 * running turn.
 */
export type SessionInputIntent = "auto" | "follow_up" | "steer";
export type SessionInputStatus =
  | "queued"
  | "delivering"
  | "delivered"
  | "cancelled"
  | "failed";
export type SessionInputOutcome = "sent" | "queued" | "unknown";
export type InputDisposition = "accepted" | "rejected" | "unknown";

export interface ConsoleTurnReceipt {
  turn_id: string;
  receipt_id?: string | null;
  run_id?: string | null;
  state: string;
  /** When this turn's run began; a queued send's created_at may precede it. */
  started_at?: string | null;
  /** When this turn began on the executing machine's clock, the clock transcript rows carry. */
  transcript_started_at?: string | null;
  origin?: "user" | "wake" | null;
  is_fresh?: boolean | null;
}

export interface SessionInputAttachmentSummary {
  filename: string;
  mime_type?: string | null;
  byte_size?: number | null;
  /** Owner-authenticated URL of the image; 404 once it expires 24 h after the send. */
  url?: string | null;
}

/** Where one send stands, computed by the server (`delivery` on a receipt). */
export type ReceiptDelivery =
  | "queued"
  | "waiting_for_machine"
  | "sending"
  | "starting"
  | "delivered"
  | "stale"
  | "waiting_for_agent"
  | "unread"
  | "unconfirmed"
  | "failed"
  | "cancelled";

export interface QueuedInputSummary {
  id?: number | null;
  live_input_id?: string | null;
  client_request_id?: string | null;
  durable_event_id?: string | null;
  /** When the linked event happened (provider clock), once ingest has seen it. */
  event_at?: string | null;
  origin?: "user" | "wake" | "longhouse" | null;
  text: string;
  intent: SessionInputIntent;
  status: SessionInputStatus;
  disposition?: InputDisposition;
  delivery_status?: SessionInputStatus | null;
  /** Where this send stands. Clients draw from this, not from `status` and
   * `turn`. Absent from an older server, which reads as `sending`. */
  delivery?: ReceiptDelivery;
  /** When a steer never seen read stopped waiting (its turn ended). */
  steer_closed_at?: string | null;
  /** The stored failure, `<code>: <detail>`: for logic and debugging. */
  last_error?: string | null;
  last_error_code?: string | null;
  /** The server's verdict: the failure happened before the provider read the
   * message, so a fresh send cannot duplicate it. Clients offer Retry from this. */
  last_error_retryable?: boolean;
  /** The server's plain sentence for a person: show this, never `last_error`. */
  last_error_message?: string | null;
  /** Saved and waiting for the session's machine to connect; Longhouse
   * delivers it then. A waiting message carries no error. */
  waiting_for_machine?: boolean;
  created_at?: string | null;
  attachments?: SessionInputAttachmentSummary[] | null;
  turn?: ConsoleTurnReceipt | null;
  /** The provider's answer to this slash command once it was delivered. */
  command?: InputCommandResponse | null;
}

export interface InputCommandResponse {
  name: string;
  ran: boolean;
  turn_started?: boolean | null;
}

export interface SessionInputResponse {
  disposition: InputDisposition;
  outcome: SessionInputOutcome;
  input_id?: number | null;
  live_input_id?: string | null;
  client_request_id?: string | null;
  intent: SessionInputIntent;
  turn?: ConsoleTurnReceipt | null;
  queued: QueuedInputSummary[];
  receipt?: QueuedInputSummary | null;
  command?: InputCommandResponse | null;
}

export interface SessionInterruptResponse {
  interrupt_dispatched: boolean;
  confirmed_stopped: boolean;
  session_id: string;
  exit_code: number | null;
  error: string | null;
  released_lock: boolean;
}

async function observeSend(send: () => Promise<SessionInputResponse>) {
  const finish = beginJourney("send");
  try {
    const result = await send();
    finish(result.disposition === "accepted" ? "ok" : "failed");
    return result;
  } catch (error) {
    finish(failureReason(error));
    throw error;
  }
}

export async function postSessionInput(
  sessionId: string,
  body: {
    text: string;
    intent: SessionInputIntent;
    client_request_id: string;
    model?: string | null;
    effort?: string | null;
  },
  options: { signal?: AbortSignal } = {},
): Promise<SessionInputResponse> {
  const payload: Record<string, unknown> = { ...body };
  if (body.model === undefined) {
    delete payload.model;
  } else if (typeof body.model === "string") {
    const trimmed = body.model.trim();
    payload.model = trimmed || null;
  }
  if (body.effort === undefined) {
    delete payload.effort;
  } else if (typeof body.effort === "string") {
    const trimmed = body.effort.trim().toLowerCase();
    payload.effort = trimmed || null;
  }
  return observeSend(() => request<SessionInputResponse>(`/sessions/${sessionId}/input`, {
    method: "POST",
    body: JSON.stringify(payload),
    ...(options.signal ? { signal: options.signal } : {}),
  }));
}

export interface MultipartAttachment {
  blob: Blob;
  filename: string;
}

export async function postSessionInputMultipart(
  sessionId: string,
  body: {
    text: string;
    attachments: MultipartAttachment[];
    client_request_id: string;
    model?: string | null;
    effort?: string | null;
    /** `follow_up` only behind a running Console turn; the server refuses it elsewhere. */
    intent?: SessionInputIntent;
  },
  options: { signal?: AbortSignal } = {},
): Promise<SessionInputResponse> {
  const form = new FormData();
  form.append("text", body.text);
  form.append("intent", body.intent ?? "auto");
  form.append("client_request_id", body.client_request_id);
  if (body.model !== undefined) form.append("model", body.model?.trim() ?? "");
  if (body.effort !== undefined) form.append("effort", body.effort?.trim().toLowerCase() ?? "");
  body.attachments.forEach((a) => form.append("attachments", a.blob, a.filename));
  const totalBytes = body.attachments.reduce((sum, a) => sum + a.blob.size, 0);
  const started = performance.now();
  try {
    const result = await observeSend(() => request<SessionInputResponse>(`/sessions/${sessionId}/inputs-multipart`, {
      method: "POST",
      body: form,
      ...(options.signal ? { signal: options.signal } : {}),
    }));
    const elapsedMs = Math.round(performance.now() - started);
    console.info(
      `[image-attach] web upload count=${body.attachments.length} ` +
      `total_bytes=${totalBytes} elapsed_ms=${elapsedMs}`,
    );
    return result;
  } catch (err) {
    const elapsedMs = Math.round(performance.now() - started);
    console.warn(
      `[image-attach] web upload failed count=${body.attachments.length} ` +
      `total_bytes=${totalBytes} elapsed_ms=${elapsedMs}`,
    );
    throw err;
  }
}

/** Durable exact-ID recovery; the server returns [] when no record exists. */
export async function fetchSessionInput(
  sessionId: string,
  clientRequestId: string,
): Promise<QueuedInputSummary | null> {
  const result = await request<QueuedInputSummary | QueuedInputSummary[]>(
    `/sessions/${sessionId}/inputs?client_request_id=${encodeURIComponent(clientRequestId)}`,
  );
  return Array.isArray(result) ? result[0] ?? null : result;
}

export async function cancelSessionInput(
  sessionId: string,
  input: { live_input_id?: string | null },
): Promise<{ cancelled: boolean; input_id?: number | null; live_input_id?: string | null }> {
  const liveInputId = input.live_input_id?.trim();
  if (!liveInputId) {
    throw new Error("Queued input is missing a live_input_id");
  }
  return request(`/sessions/${sessionId}/inputs/live/${liveInputId}`, {
    method: "DELETE",
  });
}

export async function interruptLiveSession(
  sessionId: string,
): Promise<SessionInterruptResponse> {
  return request<SessionInterruptResponse>(`/sessions/${sessionId}/interrupt-live`, {
    method: "POST",
  });
}

/** Cut the running reply and let it continue with the messages the provider holds. */
export async function deliverQueuedConsoleInput(sessionId: string): Promise<void> {
  await request(`/sessions/${sessionId}/turns/current/deliver-queued`, { method: "POST" });
}

export async function interruptConsoleTurn(
  sessionId: string,
): Promise<SessionInterruptResponse> {
  return request<SessionInterruptResponse>(`/sessions/${sessionId}/turns/current/interrupt`, {
    method: "POST",
  });
}
