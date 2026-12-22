import type { QueuedInputSummary, ReceiptDelivery } from "@/shared/api/sessionChat";

/**
 * Test stand-in for the server: fills a receipt fixture's `delivery` from its
 * other fields, the way `receipt_delivery` in the runtime host does
 * (runtime-host/crates/longhouse-runtime/src/routes_session_chat/mod.rs).
 * The real mapping is tested in Rust; this keeps fixtures that predate the
 * field readable. A fixture that sets `delivery` itself is left alone.
 */
export function deliveryOf(row: Partial<QueuedInputSummary>): ReceiptDelivery {
  const delivery = heldOf(row);
  const unread = delivery === "delivered" && row.intent === "steer" && !row.durable_event_id && !row.command;
  if (!unread) return delivery;
  return row.steer_closed_at ? "unread" : "waiting_for_agent";
}

function heldOf(row: Partial<QueuedInputSummary>): ReceiptDelivery {
  if (row.durable_event_id) return "delivered";
  const status = row.status;
  const code = (row.last_error ?? "").split(":")[0].trim().toLowerCase();
  const providerUnknown = [
    "delivery_unknown",
    "provider_unknown",
    "provider_delivery_unknown",
    "input_receipt_unknown",
  ].includes(code);
  if (status === "failed" && providerUnknown) return "unconfirmed";
  const turnState = row.turn?.state;
  const running = ["queued", "starting", "active", "draining"].includes(turnState ?? "");
  if (providerUnknown || code === "runtime_draining" || (running && row.turn?.is_fresh !== true)) {
    if (row.waiting_for_machine) return "waiting_for_machine";
    if (providerUnknown || code === "runtime_draining") {
      return status === "delivered" ? "delivered" : "sending";
    }
    return "stale";
  }
  if (turnState === "queued") return "queued";
  if (running) {
    if (row.waiting_for_machine) return "waiting_for_machine";
    if (status === "queued") return "queued";
    if (status === "delivering") {
      return row.intent !== "steer" && (turnState === "starting" || turnState === "active")
        ? "starting"
        : "sending";
    }
    if (status === "delivered") return "delivered";
    return status === "failed" ? "failed" : "unconfirmed";
  }
  if (status === "delivering") return row.waiting_for_machine ? "waiting_for_machine" : "sending";
  if (status === "queued") return "queued";
  if (status === "delivered") return turnState === "failed" ? "failed" : "delivered";
  if (status === "failed") return "failed";
  if (status === "cancelled" && row.last_error) return "failed";
  return "cancelled";
}

function isReceipt(value: unknown): value is QueuedInputSummary {
  const row = value as Record<string, unknown>;
  return (
    typeof row === "object" &&
    row !== null &&
    typeof row.text === "string" &&
    typeof row.intent === "string" &&
    typeof row.status === "string"
  );
}

export function withDelivery<T extends Partial<QueuedInputSummary>>(row: T): T {
  return row.delivery ? row : { ...row, delivery: deliveryOf(row) };
}

/** `value` with `delivery` filled on every receipt inside it, copying what it changes. */
export function serveDelivery<T>(value: T): T {
  if (Array.isArray(value)) return value.map(serveDelivery) as T;
  if (typeof value !== "object" || value === null) return value;
  const entries = Object.entries(value).map(([key, inner]) => [key, serveDelivery(inner)]);
  const copy = Object.fromEntries(entries) as T;
  return isReceipt(copy) ? withDelivery(copy) : copy;
}
