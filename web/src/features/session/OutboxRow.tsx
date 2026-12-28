import type { InputCommandResponse } from "@/shared/api/sessionChat";
import type { ReceiptMarkKind } from "@/shared/session/receiptMark";

/**
 * One managed input operation owned by the client until the server-authoritative
 * receipt settles it. A user's send renders through the transcript's own
 * message row (TimelinePane), keyed by its client request id, so the row the
 * user sees while it is sending is the same element the transcript later
 * fills in: no remount, no second shape. Wake and Longhouse notices render
 * here.
 */

/**
 * Where a send is until its transcript echo retires the row:
 * - `sending`: this page's request is out; only this device has it.
 * - `saved`: Longhouse saved it and the agent does not hold it yet.
 * - `follow-up`: a follow-up waiting at the server for the running turn to end.
 * - `waiting`: any other input waiting at the server (behind an older input,
 *   or re-queued after a transport failure).
 * - `steering`: a steer the agent has not read. It stays below all work and
 *   pulses until its transcript row says the agent read it.
 * - `unread`: a steer whose turn ended with no sign the agent read it.
 * - `offline`: saved, and waiting for its machine to connect.
 * - `delivered`: the provider has it (not that the model read it).
 * - `unconfirmed`: the server gave up waiting for the machine's answer and
 *   the transcript does not show it; a late echo still settles it.
 * - `failed`: it never reached the agent.
 */
export type OutboxEntryState =
  | "sending"
  | "saved"
  | "follow-up"
  | "waiting"
  | "steering"
  | "unread"
  | "offline"
  | "delivered"
  | "unconfirmed"
  | "failed";

/** The mark each send state draws (`ReceiptMark`). A steer gets two ticks only once it is read. */
export const OUTBOX_RECEIPT_MARK: Record<OutboxEntryState, ReceiptMarkKind> = {
  sending: "sending",
  saved: "saved",
  "follow-up": "saved",
  waiting: "saved",
  steering: "saved",
  unread: "saved",
  offline: "saved",
  delivered: "delivered",
  unconfirmed: "saved",
  failed: "failed",
};


export interface OutboxAttachmentSummary {
  filename: string;
  mimeType?: string | null;
  byteSize?: number | null;
  /** Where the row draws the image: this page's bytes, else the server's copy. */
  previewUrl?: string | null;
}

export interface OutboxEntryAction {
  label: string;
  onClick: () => void;
  disabled?: boolean;
}

export interface OutboxEntry {
  key: string;
  /** The send's idempotency key; the transcript row that echoes it carries
   *  the same id in input_origin, and both render under one React key. */
  clientRequestId?: string | null;
  /** When the user sent it (client clock), for the "You asked at" label. */
  sentAt?: string | null;
  text: string;
  attachments?: OutboxAttachmentSummary[];
  state: OutboxEntryState;
  /** Words that replace the state's own ("Waiting for cinder"). */
  label?: string | null;
  /** A Console turn is starting its provider for this send. */
  starting?: boolean;
  origin?: "user" | "wake" | "longhouse";
  /** Short reason shown after the state word (failures, drain notices). */
  detail?: string | null;
  /** Warning shown when a legacy row cannot reproduce its original model. */
  warning?: string | null;
  actions?: OutboxEntryAction[];
  /**
   * Where the server placed it, when the server holds it as an input row:
   * `anchored` stands among the transcript rows after the row at `after`
   * (an index in the loaded transcript's order, -1 before every row);
   * `tail` waits below every row, live ones included. Absent for a send the
   * server has no record of yet, which waits at the tail among the live rows.
   */
  placement?: "anchored" | "tail";
  after?: number;
  /** Provider reply for a slash command delivered before the send returned. */
  commandReply?: InputCommandResponse | null;
}

/**
 * Words appear only when a send needs a word: the happy path (sending,
 * saved, delivered) is the mark alone. One vocabulary with iOS
 * (WebTranscriptPayloadBuilder.submittedStatus); iOS also has "Needs
 * choice", which no web send reaches.
 */
export const OUTBOX_STATE_LABEL: Record<OutboxEntryState, string> = {
  sending: "",
  saved: "",
  "follow-up": "Follows up after this turn",
  waiting: "Waiting to send",
  steering: "Waiting for agent",
  unread: "Delivered, not confirmed read",
  offline: "Waiting for your machine",
  delivered: "",
  unconfirmed: "No answer from your machine",
  failed: "Not delivered",
};

/**
 * A steer to a provider that runs its tools inside one long reply (OMP on a
 * Cursor model): it is read when that reply ends, which can take an hour.
 */
export const STEER_AFTER_REPLY_LABEL = "Will be read when this reply ends";

export function isFollowUpIntent(intent: string | null | undefined): boolean {
  return intent === "follow_up";
}

/**
 * The row state a server receipt stands for, from the intent the server
 * applied (falling back to the one the client sent) and the receipt status.
 * `steerAwaitingEcho` is true only for this client's own delivered steer
 * whose transcript echo does not exist yet; a steer whose echo exists but is
 * not loaded, or an older receipt placed at its send time, is Delivered.
 * Null for statuses this does not label (cancelled, failed).
 */
export function receiptOutboxState(
  intent: string | null | undefined,
  status: string | null | undefined,
  steerAwaitingEcho: boolean,
): OutboxEntryState | null {
  if (status === "queued") return isFollowUpIntent(intent) ? "follow-up" : "waiting";
  if (status === "delivering") return intent === "steer" ? "steering" : "saved";
  if (status === "delivered") {
    return intent === "steer" && steerAwaitingEcho ? "steering" : "delivered";
  }
  return null;
}

/** A wake or Longhouse notice; user sends render as transcript message rows. */
export function OutboxRow({ entry }: { entry: OutboxEntry }) {
  if (entry.origin === "wake" || entry.origin === "longhouse") {
    return (
      <div
        className="tl-reasoning tl-reasoning--notice"
        data-testid="session-provider-notification"
        data-origin={entry.origin}
      >
        <div className="tl-reasoning__head">
          <span className="tl-reasoning__chev" aria-hidden="true">
            •
          </span>
          <span className="tl-reasoning__label">{entry.text}</span>
        </div>
      </div>
    );
  }

  return null;
}
