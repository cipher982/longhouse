/**
 * Edit-shape detection and diff stats for the timeline.
 *
 * Principle: show what the agent did, collapse what it looked at. File edits
 * are the work product, so a collapsed group names them with stats
 * (`Edited timelineModel.ts +4 −1 · TimelinePane.tsx +40 −11 · +1 more`: unique
 * basenames in first-seen order, first two, then `+N more`; a file list is a
 * set, so first-plus-last would read `A · A`). Reads, greps and polls are
 * cheap to re-derive. The `edit` category is inferred here from tool names and
 * labels; promoting it into the server contract was judged larger than the
 * defect. Grouping boundaries are unchanged: pulling edits out of mixed groups
 * was rejected because `edit read edit read` would give one row per call.
 *
 * Fail closed: `old_string`+`new_string` gives a line diff, write/create with
 * known content `+N`, delete with known content `−N`, `apply_patch` is
 * hunk-counted, anything else shows the file name with no stat. Never
 * fabricate a stat. A standalone edit's header stat and its diff body come
 * from one cached computation so they cannot disagree.
 *
 * A collapsed row must be able to say *which file changed and how much* without
 * a click, so stats are needed from `formatActivitySummary()` — which runs on
 * every render. `lineDiff()` is O(n*m), so every computation is memoized per
 * interaction and guarded by a cell budget checked *before* the LCS runs.
 */

import type { TimelineItem, ToolInteraction } from "./types";
import { lineDiff } from "./diff";

/** Max LCS cells (old lines × new lines) we will spend on one interaction. */
export const DIFF_CELL_BUDGET = 250_000;

export type EditPatch =
  | { kind: "replace"; oldStr: string; newStr: string }
  | { kind: "create"; content: string }
  | { kind: "delete"; content: string }
  | { kind: "patch"; text: string };

export type EditStat = {
  filePath: string | null;
  /** Basename for collapsed headers; full path stays in the expanded body. */
  fileName: string | null;
  added: number;
  removed: number;
  /** False when the shape is unknown or the diff exceeded the budget. */
  hasStat: boolean;
  patch: EditPatch | null;
};

const NO_STAT: EditStat = {
  filePath: null,
  fileName: null,
  added: 0,
  removed: 0,
  hasStat: false,
  patch: null,
};

function str(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

function basename(path: string | null): string | null {
  if (!path) return null;
  const parts = path.split("/").filter(Boolean);
  return parts.length > 0 ? parts[parts.length - 1] : path;
}

function countLines(text: string): number {
  return text === "" ? 0 : text.split("\n").length;
}

/** Path field names vary across providers (Claude, Codex, OpenCode, Cursor). */
function editFilePath(input: Record<string, unknown>): string | null {
  return (
    str(input.file_path) ??
    str(input.path) ??
    str(input.filePath) ??
    str(input.filename) ??
    null
  );
}

/**
 * Classify an edit-tool input into one of the shapes we can render. Returns
 * null for shapes we do not understand — never fabricate a stat.
 */
export function editPatchFromInput(
  input: Record<string, unknown> | null | undefined,
): EditPatch | null {
  if (!input) return null;

  const oldStr = str(input.old_string) ?? str(input.oldString) ?? str(input.old_str);
  const newStr = str(input.new_string) ?? str(input.newString) ?? str(input.new_str);
  if (oldStr !== null && newStr !== null) return { kind: "replace", oldStr, newStr };
  // `old_string` alone is a removal; `new_string` alone is an insertion.
  if (oldStr !== null) return { kind: "delete", content: oldStr };
  if (newStr !== null) return { kind: "create", content: newStr };

  const patchText = str(input.patch) ?? str(input.diff);
  if (patchText !== null) return { kind: "patch", text: patchText };

  const content = str(input.content) ?? str(input.contents) ?? str(input.text);
  if (content !== null) return { kind: "create", content };

  return null;
}

/**
 * Count `+`/`-` lines in unified-patch text. `+++`/`---` are file headers, not
 * content, and `\ No newline at end of file` is a marker.
 */
function patchStats(text: string): { added: number; removed: number } {
  let added = 0;
  let removed = 0;
  for (const line of text.split("\n")) {
    if (line.startsWith("+++") || line.startsWith("---")) continue;
    if (line.startsWith("+")) added += 1;
    else if (line.startsWith("-")) removed += 1;
  }
  return { added, removed };
}

function computeEditStat(interaction: ToolInteraction): EditStat {
  const presentation = interaction.presentation;
  const raw = interaction.callEvent?.tool_input_json;
  const presented = presentation?.wrapper_recedes ? presentation.tool_input_json : raw;
  const input =
    presented && typeof presented === "object" && !Array.isArray(presented)
      ? (presented as Record<string, unknown>)
      : null;
  if (!input) return NO_STAT;

  const filePath = editFilePath(input);
  // A cut input would count a fragment: name the file, show no count, until
  // the expanded row loads the whole input.
  if (interaction.callEvent?.tool_input_truncated) {
    return filePath ? { ...NO_STAT, filePath, fileName: basename(filePath) } : NO_STAT;
  }
  const patch = editPatchFromInput(input);
  if (!patch) {
    // Known file, unknown shape: still worth naming the file, without a stat.
    if (!filePath) return NO_STAT;
    return { ...NO_STAT, filePath, fileName: basename(filePath) };
  }

  const base = { filePath, fileName: basename(filePath), patch };

  if (patch.kind === "create") {
    const added = countLines(patch.content);
    return { ...base, added, removed: 0, hasStat: true };
  }
  if (patch.kind === "delete") {
    const removed = countLines(patch.content);
    return { ...base, added: 0, removed, hasStat: true };
  }
  if (patch.kind === "patch") {
    const { added, removed } = patchStats(patch.text);
    return { ...base, added, removed, hasStat: true };
  }

  // Replace: budget check *before* paying for the LCS table.
  const oldLines = countLines(patch.oldStr);
  const newLines = countLines(patch.newStr);
  if (oldLines * newLines > DIFF_CELL_BUDGET) {
    return { ...base, added: 0, removed: 0, hasStat: false };
  }

  let added = 0;
  let removed = 0;
  for (const line of lineDiff(patch.oldStr, patch.newStr)) {
    if (line.kind === "add") added += 1;
    else if (line.kind === "remove") removed += 1;
  }
  return { ...base, added, removed, hasStat: true };
}

const editStatCache = new WeakMap<ToolInteraction, EditStat>();

/** Memoized per interaction — consulted from render paths. */
export function getEditStat(interaction: ToolInteraction): EditStat {
  const cached = editStatCache.get(interaction);
  if (cached) return cached;
  const stat = computeEditStat(interaction);
  editStatCache.set(interaction, stat);
  return stat;
}

/** `timelineModel.ts +4 −1`, `timelineModel.ts` when no stat is available. */
export function formatEditStat(stat: EditStat): string | null {
  const name = stat.fileName;
  if (!name) return null;
  if (!stat.hasStat) return name;
  return `${name} +${stat.added} −${stat.removed}`;
}

export interface EditedFilesSummary {
  fileCount: number;
  added: number;
  removed: number;
  fileNames: string[];
  label: string;
}

const EDIT_TOOL_NAMES = new Set([
  "edit",
  "multiedit",
  "multi_edit",
  "write",
  "replace",
  "notebookedit",
  "notebook_edit",
  "create_file",
  "write_to_file",
  "replace_file_content",
  "multi_replace_file_content",
  "apply_patch",
  "patch",
  "str_replace",
]);

function isEditInteractionStatCandidate(interaction: ToolInteraction, stat: EditStat): boolean {
  if (stat.patch !== null || stat.hasStat) return true;
  const names = [interaction.toolName, interaction.presentation?.tool_name]
    .filter(Boolean)
    .map((n) => String(n).trim().toLowerCase());
  return names.some((name) => EDIT_TOOL_NAMES.has(name));
}

export function summarizeEditedFiles(items: readonly TimelineItem[]): EditedFilesSummary {
  const seen = new Map<string, { name: string }>();
  let added = 0;
  let removed = 0;

  const inspect = (interaction: ToolInteraction) => {
    const stat = getEditStat(interaction);
    if (!stat.fileName || !isEditInteractionStatCandidate(interaction, stat)) return;
    const key = (stat.filePath ?? stat.fileName).trim();
    if (!seen.has(key)) seen.set(key, { name: stat.fileName });
    if (stat.hasStat) {
      added += stat.added;
      removed += stat.removed;
    }
  };

  for (const item of items) {
    if (item.kind === "tool") inspect(item.interaction);
    else if (item.kind === "activity_group") {
      for (const interaction of item.group.interactions) inspect(interaction);
    }
  }

  const fileNames = Array.from(seen.values(), (entry) => entry.name);
  const fileCount = fileNames.length;
  const noun = fileCount === 1 ? "file" : "files";
  const diffSuffix = added > 0 || removed > 0 ? ` (+${added} -${removed})` : "";
  return {
    fileCount,
    added,
    removed,
    fileNames,
    label: fileCount > 0 ? `${fileCount} ${noun} edited${diffSuffix}` : "",
  };
}
