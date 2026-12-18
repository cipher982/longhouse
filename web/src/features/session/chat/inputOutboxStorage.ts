import type {
  ConsoleTurnReceipt,
  InputCommandResponse,
  QueuedInputSummary,
  ReceiptDelivery,
  SessionInputIntent,
} from "@/shared/api/index";
import { isTransientCatalogCode } from "@/shared/api/catalogRetry";
import type { TimelineItem } from "@/shared/session/model";

export interface PendingManagedLocalInput {
  text: string;
  clientRequestId: string;
  /** When the user sent it (ISO, client clock): the row's "You asked at". */
  sentAt: string;
  serverInputId: number | null;
  serverLiveInputId?: string | null;
  intent: SessionInputIntent;
  model?: string | null;
  effort?: string | null;
  legacyModelMissing?: boolean;
  attachments: { blob: Blob; filename: string }[];
  attachmentSummaries?: { filename: string; mimeType: string | null; byteSize: number }[];
  /** The stored images were lost from this browser, so a same-ID retry would
   * resend text without them. Recovery comes only from the server receipt. */
  attachmentsLost?: boolean;
  /** Server ownership phase; Console turns remain here until terminal. */
  phase:
    | "submitting"
    | "queued"
    | "starting"
    | "active"
    | "draining"
    | "unknown"
    | "failed"
    | "delivered";
  deliveryStatus?: string | null;
  /** The server's verdict that this failure happened before the provider read
   * the message, so a fresh send is safe (`retryable`). */
  retryable?: boolean;
  detail?: string | null;
  /** When this page's last request for it ended (client clock, ms). */
  attemptEndedAt?: number;
  /** Immediate provider reply when this send was a slash command. */
  commandReply?: InputCommandResponse | null;
}

export type ManagedSendResult =
  | { kind: "local-persistence-failed"; error: string }
  | { kind: "accepted"; clientRequestId: string }
  | { kind: "rejected"; clientRequestId: string; error: string }
  | { kind: "unknown"; clientRequestId: string; error: string };

export interface ManagedSendOptions {
  existingClientRequestId?: string;
  /** How many automatic same-ID re-sends preceded this attempt. */
  autoRetryAttempt?: number;
  replacementClientRequestId?: string;
  model?: string | null;
  effort?: string | null;
  legacyModelMissing?: boolean;
  onPersisted?: () => void;
}

export interface TurnEndedDraft {
  clientRequestId: string;
  text: string;
  model: string | null;
}

// A send that never reached the server (network drop, a deploy restart's
// 502/503/504, a draining runtime, a catalog that is still starting) is re-sent under the same request ID, so
// the server's idempotency makes it land at most once. The ladder only gets
// the request to Longhouse; once the server has it, the server owns delivery.
// The row says "Sending…" throughout; when the budget is spent the row waits
// for the receipt, and a read that finds none makes it "Not sent" with Retry.
// The iOS app uses the same delays (SessionViewModel.automaticResendDelays).
const AUTO_RETRY_DELAYS_MS = [1_000, 2_000, 4_000, 8_000, 15_000];
// Past that ladder (about 30 s) a send Longhouse itself keeps answering "wait"
// (a 503 it marked retryable, a draining or busy catalog) keeps waiting, every
// 15 s, for about three minutes in all. A dropped network keeps the 30 s ladder:
// that row already stays "Sending" until a receipt read can answer. A catalog that is busy
// after a deploy took one to five minutes to catch up (david010, 2026-12-08 and
// 12-09), and a row that turned into "Not sent" with Retry after 30 s had the
// user pressing Retry into the same wait. The web app goes further than the
// iOS ladder here; the request ID keeps every re-send idempotent.
const AUTO_RETRY_WAIT_DELAY_MS = 15_000;
const AUTO_RETRY_MAX_ATTEMPTS = AUTO_RETRY_DELAYS_MS.length + 10;

/**
 * Delay before automatic re-send number `attempt` (0 first), or null when the
 * page stops trying. `serverSaidWait` is true when Longhouse answered.
 */
export function autoRetryDelayMs(attempt: number, serverSaidWait: boolean): number | null {
  if (attempt < AUTO_RETRY_DELAYS_MS.length) return AUTO_RETRY_DELAYS_MS[attempt];
  return serverSaidWait && attempt < AUTO_RETRY_MAX_ATTEMPTS ? AUTO_RETRY_WAIT_DELAY_MS : null;
}
export const RECONNECTING_DETAIL = "reconnecting to Longhouse";
// "Sending…" lasts only while a request is out, so a request must end. fetch
// has no timeout of its own: a stalled upload would hang the row forever.
// The longest server budget for one input POST is the 35 s mid-turn steer RPC.
const SEND_REQUEST_TIMEOUT_MS = 60_000;

/** A connected page's one read after a send, in case the stream dropped its wake. */
export const SEND_SAFETY_READ_MS = 5_000;

/** A delivered input keeps a lightweight row until its exact transcript echo. */
export const IDEMPOTENCY_CONFLICT_ERROR =
  "Not sent: this request ID already belongs to a different message.";
export const ATTACHMENTS_LOST_DETAIL =
  "this browser lost its images; send it again with the images";
// What a send's caller hears while its row waits for the receipt to settle.
export const UNCONFIRMED_DELIVERY_ERROR = "Delivery is not settled yet.";
// The server keeps a Console turn fresh while its machine reports the run (a
// long tool call included), so a stale turn means no signal, not a failure.
// When the receipt says the agent took the message, the row still says "Delivered".
export const STALE_CONSOLE_TURN_DETAIL =
  "no recent signal from its machine, so its status is unknown";
export const LEGACY_MODEL_WARNING =
  "Original model was not recorded; retry uses the server default and may not reproduce the original run.";

export const NO_ANSWER_DETAIL = "it may still reach the agent";
// A send no Longhouse server has a record of after this page stopped trying:
// a same-ID Retry is safe.
export const NOT_SENT_STATUS = "not_sent";
export const NOT_SENT_DETAIL = "couldn't reach Longhouse";

// The server has the input: a Console turn is running on it, or delivery
// finished. The user's row says where the message is ("Delivered", or
// "Steering at next step" for a steer with no transcript echo yet) and clears
// once its echo appears; what the agent is doing belongs to the activity headline.
export const ACCEPTED_INPUT_PHASES = new Set(["starting", "active", "draining", "delivered"]);

export function sendRequestSignal(): AbortSignal | undefined {
  return typeof AbortSignal !== "undefined" && typeof AbortSignal.timeout === "function"
    ? AbortSignal.timeout(SEND_REQUEST_TIMEOUT_MS)
    : undefined;
}

export function isTransientSendFailure(
  error: unknown,
  structured: { error_code?: string; code?: string } | null,
): boolean {
  // Read routes name the code `code`; the send path names it `error_code`.
  const code = structured?.error_code ?? structured?.code;
  if (code === "runtime_draining" || code === "runtime_restarting" || isTransientCatalogCode(code)) return true;
  // The server could not confirm it saved the message and says to send it
  // again under the same request ID ("it will not be sent twice"). A send in
  // flight when a deploy's drain began got exactly this, then a receipt read
  // that found nothing, then "Not delivered" with Retry: a person pressing the
  // button the page could have pressed itself.
  if (code === "input_receipt_unknown") return true;
  // Any other structured answer came from Longhouse itself and says what it
  // knows about the operation: the row follows the receipt from here, as the
  // iOS app does, instead of re-sending into the same trouble.
  if (code) return false;
  // fetch rejects with a TypeError only for a network failure; its message
  // differs by engine. Anything else is a bug and must surface, not retry.
  // A request this page timed out (SEND_REQUEST_TIMEOUT_MS) may have landed,
  // so its receipt decides, not a re-send.
  if (error instanceof TypeError && /fetch|network|load failed/i.test(error.message)) return true;
  const status = error && typeof error === "object" && "status" in error ? (error as { status: unknown }).status : null;
  return status === 502 || status === 503 || status === 504;
}

type ActiveConsoleTurnPhase =
  | "queued"
  | "starting"
  | "active"
  | "draining";

export function activeConsoleTurnPhase(
  state: string | null | undefined,
): ActiveConsoleTurnPhase | null {
  return state === "queued" ||
    state === "starting" ||
    state === "active" ||
    state === "draining"
    ? state
    : null;
}

export function newClientRequestId(): string {
  const randomUUID = globalThis.crypto?.randomUUID?.bind(globalThis.crypto);
  if (randomUUID) return `web-${randomUUID()}`;
  return `web-${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
}

const INPUT_OUTBOX_PREFIX = "longhouse:session-input:";

interface StoredInputOutbox {
  sessionId: string;
  text: string;
  intent: SessionInputIntent;
  clientRequestId: string;
  /** Null is an explicit no-override selection; absent means legacy metadata. */
  model?: string | null;
  effort?: string | null;
  attachments: { filename: string; type: string; size: number }[];
  createdAt: number;
  deliveryConfirmed?: boolean;
  waitingForHostUpdate?: boolean;
}

interface StoredInputOutboxPayload {
  attachments: { filename: string; blob: Blob }[];
}

const INPUT_OUTBOX_DB = "longhouse-input-outbox";
const INPUT_OUTBOX_STORE = "payloads";
let inputOutboxDbPromise: Promise<IDBDatabase> | null = null;

function inputOutboxKey(sessionId: string, clientRequestId: string): string {
  return `${INPUT_OUTBOX_PREFIX}${sessionId}:${clientRequestId}`;
}

function openInputOutboxDb(): Promise<IDBDatabase> {
  if (inputOutboxDbPromise) return inputOutboxDbPromise;
  if (typeof indexedDB === "undefined") {
    return Promise.reject(
      new Error("IndexedDB is unavailable; attachment cannot be persisted"),
    );
  }
  const pending = new Promise<IDBDatabase>((resolve, reject) => {
    const request = indexedDB.open(INPUT_OUTBOX_DB, 1);
    request.onupgradeneeded = () => {
      request.result.createObjectStore(INPUT_OUTBOX_STORE);
    };
    request.onsuccess = () => resolve(request.result);
    request.onerror = () =>
      reject(request.error ?? new Error("Could not open attachment storage"));
  });
  inputOutboxDbPromise = pending;
  return pending;
}

async function writeInputOutboxPayload(
  sessionId: string,
  clientRequestId: string,
  payload: StoredInputOutboxPayload,
): Promise<void> {
  const db = await openInputOutboxDb();
  await new Promise<void>((resolve, reject) => {
    const request = db
      .transaction(INPUT_OUTBOX_STORE, "readwrite")
      .objectStore(INPUT_OUTBOX_STORE)
      .put(payload, inputOutboxKey(sessionId, clientRequestId));
    request.onsuccess = () => resolve();
    request.onerror = () =>
      reject(
        request.error ?? new Error("Could not persist attachment payload"),
      );
  });
}

async function readInputOutboxPayload(
  sessionId: string,
  clientRequestId: string,
): Promise<StoredInputOutboxPayload | null> {
  const db = await openInputOutboxDb();
  return new Promise<StoredInputOutboxPayload | null>((resolve, reject) => {
    const request = db
      .transaction(INPUT_OUTBOX_STORE, "readonly")
      .objectStore(INPUT_OUTBOX_STORE)
      .get(inputOutboxKey(sessionId, clientRequestId));
    request.onsuccess = () =>
      resolve((request.result as StoredInputOutboxPayload | undefined) ?? null);
    request.onerror = () =>
      reject(request.error ?? new Error("Could not read attachment payload"));
  });
}

function deleteInputOutboxPayload(
  sessionId: string,
  clientRequestId: string,
): void {
  void openInputOutboxDb()
    .then((db) => {
      return new Promise<void>((resolve) => {
        const request = db
          .transaction(INPUT_OUTBOX_STORE, "readwrite")
          .objectStore(INPUT_OUTBOX_STORE)
          .delete(inputOutboxKey(sessionId, clientRequestId));
        request.onsuccess = () => resolve();
        request.onerror = () => resolve();
      });
    })
    .catch(() => undefined);
}

export async function persistInputOutbox(
  sessionId: string,
  pending: {
    text: string;
    intent: SessionInputIntent;
    clientRequestId: string;
    model?: string | null;
    effort?: string | null;
    attachments: { blob: Blob; filename: string }[];
  },
): Promise<void> {
  if (typeof window === "undefined") {
    throw new Error("Input storage is unavailable outside a browser");
  }
  const stored: StoredInputOutbox = {
    sessionId,
    text: pending.text,
    intent: pending.intent,
    clientRequestId: pending.clientRequestId,
    model: pending.model,
    ...(pending.effort !== undefined ? { effort: pending.effort } : {}),
    attachments: pending.attachments.map(({ blob, filename }) => ({
      filename,
      type: blob.type || "application/octet-stream",
      size: blob.size,
    })),
    createdAt: Date.now(),
    deliveryConfirmed: false,
  };
  if (pending.attachments.length > 0) {
    await writeInputOutboxPayload(sessionId, pending.clientRequestId, {
      attachments: pending.attachments.map(({ blob, filename }) => ({
        blob,
        filename,
      })),
    });
  }
  try {
    window.localStorage.setItem(
      inputOutboxKey(sessionId, pending.clientRequestId),
      JSON.stringify(stored),
    );
  } catch (storageError) {
    deleteInputOutboxPayload(sessionId, pending.clientRequestId);
    throw new Error("Could not persist input intent before sending", {
      cause: storageError,
    });
  }
}

export function setInputWaitingForHostUpdate(
  sessionId: string,
  clientRequestId: string,
  waiting: boolean,
): void {
  const key = inputOutboxKey(sessionId, clientRequestId);
  try {
    const raw = window.localStorage.getItem(key);
    if (!raw) return;
    const stored = JSON.parse(raw) as StoredInputOutbox;
    if (
      stored.sessionId !== sessionId ||
      stored.clientRequestId !== clientRequestId
    ) {
      return;
    }
    if (waiting) stored.waitingForHostUpdate = true;
    else delete stored.waitingForHostUpdate;
    window.localStorage.setItem(key, JSON.stringify(stored));
  } catch {
    // The already-persisted send remains safe to retry in the mounted view.
  }
}

export function clearInputOutbox(sessionId: string, clientRequestId: string): void {
  try {
    window.localStorage.removeItem(inputOutboxKey(sessionId, clientRequestId));
  } finally {
    deleteInputOutboxPayload(sessionId, clientRequestId);
  }
}

export function retainDeliveredInputOutbox(
  sessionId: string,
  clientRequestId: string,
): void {
  if (typeof window === "undefined") return;
  const key = inputOutboxKey(sessionId, clientRequestId);
  try {
    const raw = window.localStorage.getItem(key);
    if (!raw) return;
    const stored = JSON.parse(raw) as StoredInputOutbox;
    if (
      stored.sessionId !== sessionId ||
      stored.clientRequestId !== clientRequestId
    ) {
      return;
    }
    const delivered = { ...stored, deliveryConfirmed: true };
    delete delivered.waitingForHostUpdate;
    window.localStorage.setItem(key, JSON.stringify(delivered));
    deleteInputOutboxPayload(sessionId, clientRequestId);
  } catch {
    // Keep the original durable payload when the summary cannot be stored.
  }
}

export function summarizeInputAttachments(
  attachments: { blob: Blob; filename: string }[],
): { filename: string; mimeType: string | null; byteSize: number }[] {
  return attachments.map((attachment) => ({
    filename: attachment.filename,
    mimeType: attachment.blob.type || null,
    byteSize: attachment.blob.size,
  }));
}

const INPUT_DISMISSALS_PREFIX = "longhouse:session-input-dismissals:";

function inputDismissalsKey(sessionId: string): string {
  return `${INPUT_DISMISSALS_PREFIX}${sessionId}`;
}

export function readDismissedInputIds(sessionId: string): Set<string> {
  try {
    const value = window.localStorage.getItem(inputDismissalsKey(sessionId));
    const parsed: unknown = value ? JSON.parse(value) : [];
    return new Set(
      Array.isArray(parsed)
        ? parsed.filter((id): id is string => typeof id === "string" && id.length > 0)
        : [],
    );
  } catch {
    return new Set();
  }
}

export function dismissInputReceipt(sessionId: string, clientRequestId: string): void {
  const dismissed = readDismissedInputIds(sessionId);
  if (dismissed.has(clientRequestId)) return;
  dismissed.add(clientRequestId);
  window.localStorage.setItem(
    inputDismissalsKey(sessionId),
    JSON.stringify(Array.from(dismissed)),
  );
}

function readInputOutboxes(sessionId: string): StoredInputOutbox[] {
  const prefix = `${INPUT_OUTBOX_PREFIX}${sessionId}:`;
  const entries: StoredInputOutbox[] = [];
  for (let index = 0; index < window.localStorage.length; index += 1) {
    const key = window.localStorage.key(index);
    if (!key || !key.startsWith(prefix)) continue;
    try {
      const raw = window.localStorage.getItem(key);
      if (!raw) continue;
      const parsed = JSON.parse(raw) as StoredInputOutbox;
      if (
        parsed.sessionId === sessionId &&
        parsed.clientRequestId &&
        key === inputOutboxKey(sessionId, parsed.clientRequestId)
      ) {
        entries.push(parsed);
      }
    } catch {
      // Ignore one malformed slot without hiding other operation identities.
    }
  }
  return entries.sort((lhs, rhs) => {
    if (lhs.createdAt === rhs.createdAt) {
      return lhs.clientRequestId.localeCompare(rhs.clientRequestId);
    }
    return lhs.createdAt - rhs.createdAt;
  });
}

export async function loadInputOutboxes(
  sessionId: string,
): Promise<
  {
    metadata: StoredInputOutbox;
    attachments: { blob: Blob; filename: string }[];
    attachmentsLost: boolean;
  }[]
> {
  const metadata = readInputOutboxes(sessionId);
  const loaded: {
    metadata: StoredInputOutbox;
    attachments: { blob: Blob; filename: string }[];
    attachmentsLost: boolean;
  }[] = [];
  for (const entry of metadata) {
    if (entry.deliveryConfirmed || entry.attachments.length === 0) {
      loaded.push({ metadata: entry, attachments: [], attachmentsLost: false });
      continue;
    }
    const payload = await readInputOutboxPayload(
      sessionId,
      entry.clientRequestId,
    );
    // One lost IndexedDB record must not drop every other stored send. Keep
    // the operation so its row can still settle from the server's receipt,
    // but never offer a retry that would silently drop its images.
    loaded.push({
      metadata: entry,
      attachments: payload?.attachments ?? [],
      attachmentsLost: !payload,
    });
  }
  return loaded;
}

/** The newest message the user sent, for putting it back after a failed run. */
export function lastUserMessageText(timelineItems: TimelineItem[] | undefined): string | null {
  if (!timelineItems) return null;
  for (let index = timelineItems.length - 1; index >= 0; index -= 1) {
    const item = timelineItems[index];
    if (item.kind !== "message" || item.event.role !== "user" || item.event.is_head_branch === false) continue;
    const text = item.event.content_text?.trim();
    if (text) return text;
  }
  return null;
}

export function durableSubmittedInputRowId(
  timelineItems: TimelineItem[],
  pendingInput: PendingManagedLocalInput,
): string | null {
  const match = timelineItems.find((item) => {
    if (item.kind !== "message") return false;
    const { event } = item;
    if (event.role !== "user" || event.is_head_branch === false) return false;
    const origin = event.input_origin;
    if (!origin || origin.authored_via !== "longhouse") return false;
    if (
      pendingInput.serverInputId != null &&
      origin.session_input_id === pendingInput.serverInputId
    ) {
      return true;
    }
    return Boolean(
      origin.client_request_id &&
      origin.client_request_id === pendingInput.clientRequestId,
    );
  });
  return match?.kind === "message" ? String(match.event.id) : null;
}

function inputErrorCode(error?: string | null): string | null {
  const normalized = error?.trim().toLowerCase();
  if (!normalized) return null;
  return normalized.split(":", 1)[0].trim();
}

type ReceiptFailure = {
  last_error?: string | null;
  last_error_code?: string | null;
  last_error_message?: string | null;
};

// What a person reads about a failed send: the server's own sentence
// (`last_error_message`). `last_error` is the stored `<code>: <detail>`,
// kept for logic and as a fallback for a server that predates the sentence.
export function receiptFailureText(row?: ReceiptFailure | null): string | null {
  return row?.last_error_message || row?.last_error || null;
}

function receiptFailureCode(row?: ReceiptFailure | null): string | null {
  return row?.last_error_code ?? inputErrorCode(row?.last_error);
}

// A steer the provider refused because its turn had ended: the client offers
// "Follow up instead" (or the server already started a turn with the words),
// so the refused steer is never shown as a failure of its own.
export function isEndedTurnSteer(row?: (ReceiptFailure & { intent?: string | null }) | null): boolean {
  return row?.intent === "steer" && receiptFailureCode(row) === "turn_ended";
}

function hasRuntimeDrainingError(error?: string | null): boolean {
  return inputErrorCode(error) === "runtime_draining";
}

function hasProviderDeliveryUnknownError(error?: string | null): boolean {
  const code = inputErrorCode(error);
  return (
    code === "delivery_unknown" ||
    code === "provider_unknown" ||
    code === "provider_delivery_unknown" ||
    code === "input_receipt_unknown"
  );
}

// A receipt linked to its durable transcript event is in the transcript, so
// it was delivered whatever its Console turn says: a turn left nonterminal
// because its run-end never arrived says nothing about the message. The
// transcript row already shows it, so it is never an outbox row and never
// "Not confirmed". One rule for every path that reads a receipt.
export function inTranscript(row: { durable_event_id?: string | null } | null | undefined): boolean {
  return Boolean(row?.durable_event_id);
}

export function hasUnknownDeliveryError(error?: string | null): boolean {
  return (
    hasProviderDeliveryUnknownError(error) || hasRuntimeDrainingError(error)
  );
}

/** The server's `delivery` for a receipt. An older server sends none: sending. */
export function receiptDelivery(
  row: { delivery?: ReceiptDelivery | null } | null | undefined,
): ReceiptDelivery {
  return row?.delivery ?? "sending";
}

/**
 * What a receipt says to this page's own pending send, read from the
 * server's `delivery` alone. `phase` null: nothing settled yet, the caller
 * keeps the send "sending" while a request of this page is out, else not
 * confirmed. A delivered send whose Console turn still runs keeps that
 * turn's phase, so it is read until the turn ends.
 */
export function pendingFromReceipt(receipt: QueuedInputSummary): {
  phase: PendingManagedLocalInput["phase"] | null;
  deliveryStatus?: string | null;
  retryable?: boolean;
  detail?: string | null;
} {
  const turnPhase = activeConsoleTurnPhase(receipt.turn?.state);
  switch (receiptDelivery(receipt)) {
    case "delivered":
      return !turnPhase || inTranscript(receipt)
        ? { phase: "delivered", deliveryStatus: receipt.status }
        : { phase: turnPhase };
    case "queued":
      return { phase: "queued" };
    case "starting":
    case "sending":
    case "waiting_for_machine":
      return { phase: turnPhase };
    case "stale":
      return { phase: "unknown", deliveryStatus: receipt.status, detail: STALE_CONSOLE_TURN_DETAIL };
    case "unconfirmed":
      return { phase: "unknown", deliveryStatus: receipt.status, detail: receiptFailureText(receipt) };
    case "failed":
    case "cancelled": {
      const cancelled = receiptDelivery(receipt) === "cancelled";
      return {
        phase: "failed",
        deliveryStatus: receipt.status ?? receipt.turn?.state,
        retryable: receipt.last_error_retryable === true,
        detail:
          receiptFailureText(receipt) ||
          (cancelled ? "Input was cancelled before completion." : "Input delivery failed."),
      };
    }
  }
}

interface StructuredInputErrorDetail {
  error_code?: string;
  retryable?: boolean;
  disposition?: "accepted" | "rejected" | "unknown";
  delivery_status?: string | null;
  client_request_id?: string | null;
  input_id?: number | null;
  live_input_id?: string | null;
  turn?: ConsoleTurnReceipt | null;
  message?: string;
}

export function structuredInputErrorDetail(error: unknown): StructuredInputErrorDetail | null {
  if (!error || typeof error !== "object" || !("body" in error)) return null;
  const body = error.body;
  if (!body || typeof body !== "object" || !("detail" in body)) return null;
  const detail = body.detail;
  return detail && typeof detail === "object"
    ? (detail as StructuredInputErrorDetail)
    : null;
}
