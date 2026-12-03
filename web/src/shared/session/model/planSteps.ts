import type { SessionChecklistItem } from "@/shared/api/agents";

export type PlanStepStatus = "completed" | "in_progress" | "pending" | "skipped" | "failed";

/** A provider's step status in the five words every plan surface uses. */
export function normalizePlanStatus(raw: string | null | undefined): PlanStepStatus {
  const s = (raw || "").trim().toLowerCase();
  if (s === "completed" || s === "done" || s === "complete") return "completed";
  if (s === "in_progress" || s === "in-progress" || s === "running" || s === "active") return "in_progress";
  if (s === "skipped" || s === "cancelled" || s === "canceled") return "skipped";
  if (s === "failed" || s === "error") return "failed";
  return "pending";
}

function text(value: unknown): string | null {
  return typeof value === "string" && value.trim() ? value.trim() : null;
}

/**
 * The steps a plan-writing call carries, in each provider's own shape:
 * Antigravity `update_steps` ({steps: [{title, status}]}), Claude `TodoWrite`
 * and OpenCode `todowrite` ({todos: [{content, status, activeForm}]}), Codex
 * `update_plan` ({plan: [{step, status}], explanation}). Null for any other
 * shape, so the caller shows the raw input.
 */
export function planFromToolInput(
  input: unknown,
): { items: SessionChecklistItem[]; explanation: string | null } | null {
  if (typeof input === "string") {
    try {
      input = JSON.parse(input);
    } catch {
      return null;
    }
  }
  if (!input || typeof input !== "object" || Array.isArray(input)) return null;
  const record = input as Record<string, unknown>;
  const raw = [record.steps, record.todos, record.plan].find(Array.isArray) as unknown[] | undefined;
  if (!raw) return null;
  const items: SessionChecklistItem[] = [];
  for (const entry of raw) {
    if (!entry || typeof entry !== "object") return null;
    const step = entry as Record<string, unknown>;
    const title = text(step.title) ?? text(step.content) ?? text(step.step);
    const status = text(step.status);
    // Every step of a plan has a title and a status; anything else is not a plan.
    if (!title || !status) return null;
    items.push({
      id: text(step.id),
      title,
      status,
      active_title: text(step.activeForm) ?? text(step.active_title),
      group: text(step.group),
    });
  }
  return items.length > 0 ? { items, explanation: text(record.explanation) } : null;
}
