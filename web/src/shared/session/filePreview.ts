import { basename, parseFileTarget } from "./model/linkTargets";

const media: Record<string, string> = {
  png: "image/png", jpeg: "image/jpeg", jpg: "image/jpeg", gif: "image/gif",
  webp: "image/webp", avif: "image/avif", bmp: "image/bmp",
  pdf: "application/pdf",
  mp4: "video/mp4", webm: "video/webm", mov: "video/quicktime", m4v: "video/mp4",
  mp3: "audio/mpeg", ogg: "audio/ogg", wav: "audio/wav", m4a: "audio/mp4", flac: "audio/flac",
};
const textFile = /\.(?:md|markdown|txt|log|csv|tsv|jsonl?|xml|svg|css|sql|tsx?|jsx?|mjs|cjs|py|rs|sh|swift|rb|php|java|kt|go|cpp|h|c|cs|toml|ya?ml|ini|diff|patch|html?)$/i;
const MAX_TEXT = 4 * 1024 * 1024;
// Self-contained mockups embed assets and need the entire document to render.
const MAX_HTML_MIB = 100;
const SNIFF_BYTES = 8 * 1024;
const BLOB_FOLD_BYTES = 8 * 1024 * 1024;
const PROGRESS_INTERVAL_MS = 80;
const SANDBOX_ACK_TIMEOUT_MS = 2000;

export type PreviewProgress = (loaded: number, total: number | null) => void;

export interface DirectoryEntry {
  name: string;
  kind: "file" | "dir" | "other";
  size?: number;
  previewable: boolean;
  blocked_reason?: string;
}

export interface DirectoryListing {
  kind: "directory";
  path: string;
  machine?: string;
  entries: DirectoryEntry[];
  truncated?: boolean;
}

export type PreviewPayload = Blob | DirectoryListing;

export function isDirectoryListing(value: PreviewPayload): value is DirectoryListing {
  return !(value instanceof Blob) && typeof value === "object" && value !== null && value.kind === "directory";
}

function joinDirChild(dirPath: string, name: string): string {
  const base = dirPath.endsWith("/") && dirPath !== "/" ? dirPath.slice(0, -1) : dirPath;
  return base === "/" ? `/${name}` : `${base}/${name}`;
}

export class FilePreviewError extends Error {
  constructor(
    message: string,
    public readonly code?: string,
    public readonly machine?: string,
    public readonly rule?: string,
  ) {
    super(message);
    this.name = "FilePreviewError";
  }
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1048576) return `${Math.ceil(bytes / 1024)} KiB`;
  return `${(bytes / 1048576).toFixed(1)} MiB`;
}

export async function parsePreviewError(response: Response): Promise<FilePreviewError> {
  try {
    const body = await response.json();
    const detail = body?.detail;
    if (detail && typeof detail === "object") {
      const message = typeof detail.message === "string" && detail.message.trim() ? detail.message.trim() : "";
      const code = typeof detail.code === "string" ? detail.code : undefined;
      const machine = typeof detail.machine === "string" ? detail.machine : undefined;
      const rule = typeof detail.rule === "string" ? detail.rule : undefined;
      if (message) return new FilePreviewError(message, code, machine, rule);
    }
    if (typeof detail === "string" && detail.trim()) {
      return new FilePreviewError(detail.trim());
    }
  } catch {
    // Non-JSON response body; fall back to status-based message below.
  }
  if (response.status === 503) return new FilePreviewError("Source machine is offline or timed out.");
  if (response.status === 429) return new FilePreviewError("Too many file previews right now. Wait a moment and try again.");
  if (response.status === 415) return new FilePreviewError("Preview requests must use application/json.");
  if (response.status === 413) return new FilePreviewError("This file exceeds the 256 MiB preview limit.");
  if (response.status === 409) return new FilePreviewError("The file changed while it was being read. Try again.");
  if (response.status === 403) return new FilePreviewError("Not allowed to preview this file.");
  if (response.status === 404) return new FilePreviewError("This file is unavailable on the session machine.");
  if (response.status === 424) return new FilePreviewError("File transfer failed. Try again.");
  return new FilePreviewError("Couldn’t open this file.");
}

export async function readPreviewStream(
  response: Response,
  onProgress?: PreviewProgress,
): Promise<Blob> {
  const rawLength = response.headers.get("content-length")?.trim() ?? "";
  const total = /^\d+$/.test(rawLength) ? Number(rawLength) : null;
  const interrupted = () => new FilePreviewError("Download was interrupted before the full file arrived. Try again.");
  if (!response.body) {
    let blob: Blob;
    try {
      blob = await response.blob();
    } catch {
      throw interrupted();
    }
    if (total !== null && total !== blob.size) throw interrupted();
    onProgress?.(blob.size, total);
    return blob;
  }
  const reader = response.body.getReader();
  const parts: BlobPart[] = [];
  let chunks: BlobPart[] = [];
  let pendingBytes = 0;
  let loaded = 0;
  onProgress?.(0, total);
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (!value || value.byteLength === 0) continue;
      loaded += value.byteLength;
      if (total !== null && loaded > total) {
        await reader.cancel().catch(() => {});
        throw interrupted();
      }
      chunks.push(value as BlobPart);
      pendingBytes += value.byteLength;
      // Fold every ~8 MiB so large downloads do not duplicate the full file in the JS heap.
      if (pendingBytes >= BLOB_FOLD_BYTES) {
        parts.push(new Blob(chunks));
        chunks = [];
        pendingBytes = 0;
      }
      onProgress?.(loaded, total);
    }
  } catch (err) {
    if (err instanceof FilePreviewError) throw err;
    if (err instanceof DOMException && err.name === "AbortError") throw err;
    throw interrupted();
  }
  if (total !== null && loaded !== total) throw interrupted();
  if (chunks.length > 0) parts.push(new Blob(chunks));
  return new Blob(parts, { type: "application/octet-stream" });
}

function trimIncompleteUtf8Tail(bytes: Uint8Array): Uint8Array {
  let end = bytes.length;
  let continuations = 0;
  while (end > 0 && continuations < 3 && (bytes[end - 1] & 0xc0) === 0x80) {
    end -= 1;
    continuations += 1;
  }
  if (end === 0) return bytes;
  const lead = bytes[end - 1];
  const expected =
    lead >= 0xf0 ? 4 :
    lead >= 0xe0 ? 3 :
    lead >= 0xc0 ? 2 : 0;
  if (expected > 0 && continuations + 1 < expected) {
    return bytes.subarray(0, end - 1);
  }
  return bytes;
}

async function decodeUtf8Slice(blob: Blob, limit: number): Promise<string | null> {
  const bytes = new Uint8Array(await blob.slice(0, limit).arrayBuffer());
  if (bytes.length === 0 || bytes.includes(0)) return null;
  const slice = blob.size > limit ? trimIncompleteUtf8Tail(bytes) : bytes;
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(slice);
  } catch {
    return null;
  }
}

async function looksLikeUtf8Text(blob: Blob): Promise<boolean> {
  return (await decodeUtf8Slice(blob, SNIFF_BYTES)) !== null;
}

// Loading and preview selection are independent. A sandbox receives HTML
// exactly once per frame and acknowledges right before document.open().
function htmlFrame(source: string, onAckTimeout: () => void, onAck?: () => void) {
  const frame = document.createElement("iframe");
  frame.title = "HTML preview";
  frame.setAttribute("sandbox", "allow-scripts");
  frame.referrerPolicy = "no-referrer";
  let acked = false;
  let disposed = false;
  let timer: number | undefined;
  const clearTimer = () => {
    if (timer !== undefined) {
      window.clearTimeout(timer);
      timer = undefined;
    }
  };
  const onMessage = (event: MessageEvent) => {
    if (
      event.source === frame.contentWindow &&
      event.data &&
      typeof event.data === "object" &&
      event.data.type === "longhouse-sandbox-ack"
    ) {
      acked = true;
      onAck?.();
      dispose();
    }
  };
  const dispose = () => {
    if (disposed) return;
    disposed = true;
    clearTimer();
    window.removeEventListener("message", onMessage);
  };
  window.addEventListener("message", onMessage);
  frame.addEventListener("load", () => {
    if (disposed) return;
    frame.contentWindow?.postMessage(source, "*");
    // Keep listening after timeout so a slow ack still clears the hint.
    timer = window.setTimeout(() => {
      if (!acked && !disposed) {
        timer = undefined;
        onAckTimeout();
      }
    }, SANDBOX_ACK_TIMEOUT_MS);
  }, { once: true });
  frame.addEventListener("error", () => {
    if (!acked && !disposed) {
      clearTimer();
      onAckTimeout();
    }
  }, { once: true });
  frame.src = "/api/timeline/file-sandbox";
  return { frame, dispose };
}

function bytesToBase64(bytes: Uint8Array): string {
  const step = 0x8000;
  let binary = "";
  for (let i = 0; i < bytes.length; i += step) {
    binary += String.fromCharCode(...bytes.subarray(i, i + step));
  }
  return btoa(binary);
}

async function svgDataUrl(blob: Blob): Promise<string> {
  const bytes = new Uint8Array(await blob.arrayBuffer());
  return `data:image/svg+xml;base64,${bytesToBase64(bytes)}`;
}

function appendTruncatedBanner(body: HTMLElement, totalBytes: number) {
  const banner = document.createElement("p");
  banner.className = "preview-truncated";
  banner.textContent = `Showing first ${formatBytes(MAX_TEXT)} of ${formatBytes(totalBytes)}. Download to view the full file.`;
  body.append(banner);
}

export async function previewFile(
  raw: string,
  session: string,
  load: (
    session: string,
    path: string,
    signal: AbortSignal,
    onProgress?: PreviewProgress,
  ) => Promise<PreviewPayload>,
  options?: {
    inlineImage?: (image: Blob) => void;
    markdown?: (body: HTMLElement, text: string) => () => void;
    highlight?: (body: HTMLElement, text: string, path: string, lines: number[]) => (() => void) | undefined;
    parentDir?: string;
  },
) {
  const file = parseFileTarget(raw);
  if (!file) return;
  const dialog = document.createElement("dialog");
  dialog.className = "session-preview";
  dialog.setAttribute("aria-label", basename(file.path));
  const header = document.createElement("header");
  if (options?.parentDir) {
    const back = document.createElement("button");
    back.type = "button";
    back.textContent = "← Back";
    const parent = options.parentDir;
    back.onclick = () => {
      dialog.close();
      const { parentDir: _ignored, ...rest } = options;
      void previewFile(parent, session, load, rest);
    };
    header.append(back);
  }
  const label = document.createElement("strong");
  label.textContent = file.path;
  header.append(label);
  const copy = document.createElement("button");
  copy.textContent = "Copy path";
  copy.onclick = async () => {
    try {
      await navigator.clipboard.writeText(file.path);
      copy.textContent = "Copied";
    } catch {
      const range = document.createRange();
      range.selectNodeContents(label);
      window.getSelection()?.removeAllRanges();
      window.getSelection()?.addRange(range);
    }
  };
  const close = document.createElement("button");
  close.textContent = "Close";
  close.onclick = () => dialog.close();
  header.append(copy, close);
  const body = document.createElement("section");
  const statusWrap = document.createElement("div");
  statusWrap.className = "preview-status";
  statusWrap.setAttribute("role", "status");
  statusWrap.setAttribute("aria-live", "polite");
  const statusText = document.createElement("p");
  statusText.textContent = "Loading from the session machine…";
  const progressBar = document.createElement("progress");
  statusWrap.append(statusText, progressBar);
  body.append(statusWrap);
  dialog.append(header, body);
  let pointerDownOnDialog = false;
  dialog.addEventListener("pointerdown", (event) => {
    pointerDownOnDialog = event.target === dialog;
  });
  dialog.addEventListener("click", (event) => {
    if (pointerDownOnDialog && event.target === dialog) dialog.close();
    pointerDownOnDialog = false;
  });
  document.body.append(dialog);
  let url = "";
  let unmount: (() => void) | undefined;
  const controller = new AbortController();
  dialog.onclose = () => {
    controller.abort();
    unmount?.();
    unmount = undefined;
    if (url) URL.revokeObjectURL(url);
    dialog.remove();
  };
  dialog.showModal();
  try {
    if (!session) throw new Error("No session");
    let lastProgressUpdate = 0;
    let lastTotal: number | null = null;
    const onProgress: PreviewProgress = (loaded, total) => {
      if (!dialog.open) return;
      const now = Date.now();
      const finished = total !== null && loaded >= total;
      const totalChanged = total !== lastTotal;
      if (!finished && !totalChanged && lastProgressUpdate !== 0 && now - lastProgressUpdate < PROGRESS_INTERVAL_MS) {
        return;
      }
      lastProgressUpdate = now;
      lastTotal = total;
      if (total !== null && total > 0) {
        progressBar.max = total;
        progressBar.value = Math.min(loaded, total);
        statusText.textContent = `Loading ${formatBytes(loaded)} of ${formatBytes(total)}…`;
      } else {
        progressBar.removeAttribute("value");
        statusText.textContent = loaded > 0 ? `Loading ${formatBytes(loaded)}…` : "Loading from the session machine…";
      }
    };
    const payload = await load(session, file.path, controller.signal, onProgress);
    if (!dialog.open) return;
    if (isDirectoryListing(payload)) {
      const count = document.createElement("small");
      count.textContent = payload.truncated
        ? `First ${payload.entries.length} items`
        : `${payload.entries.length} ${payload.entries.length === 1 ? "item" : "items"}`;
      label.append(" ", count);
      body.replaceChildren();
      if (payload.entries.length === 0) {
        const empty = document.createElement("p");
        empty.className = "preview-dir-empty";
        empty.textContent = "This directory is empty.";
        body.append(empty);
        return;
      }
      const list = document.createElement("ul");
      list.className = "preview-dir-list";
      for (const entry of payload.entries) {
        const li = document.createElement("li");
        li.className = `preview-dir-item preview-dir-${entry.kind}`;
        const badge = document.createElement("span");
        badge.className = "preview-dir-kind";
        badge.textContent = entry.kind === "dir" ? "dir" : entry.kind === "file" ? "file" : "other";
        const meta = document.createElement("span");
        meta.className = "preview-dir-meta";
        if (entry.blocked_reason) {
          meta.textContent = `Blocked (${entry.blocked_reason})`;
        } else if (entry.kind === "dir") {
          meta.textContent = "folder";
        } else if (entry.kind === "other") {
          meta.textContent = "unsupported";
        } else if (typeof entry.size === "number") {
          meta.textContent = formatBytes(entry.size);
        }
        if (entry.previewable) {
          const btn = document.createElement("button");
          btn.type = "button";
          btn.className = "preview-dir-entry";
          const nameSpan = document.createElement("span");
          nameSpan.className = "preview-dir-name";
          nameSpan.textContent = entry.name;
          btn.append(badge, nameSpan, meta);
          btn.onclick = () => {
            const parentPath = payload.path || file.path;
            const childPath = joinDirChild(parentPath, entry.name);
            dialog.close();
            void previewFile(childPath, session, load, { ...options, parentDir: parentPath });
          };
          li.append(btn);
        } else {
          const row = document.createElement("div");
          row.className = "preview-dir-entry preview-dir-disabled";
          row.setAttribute("aria-disabled", "true");
          const nameSpan = document.createElement("span");
          nameSpan.className = "preview-dir-name";
          nameSpan.textContent = entry.name;
          row.append(badge, nameSpan, meta);
          li.append(row);
        }
        list.append(li);
      }
      body.append(list);
      return;
    }
    const name = basename(file.path);
    const ext = name.split(".").pop()?.toLowerCase() ?? "";
    const type = Object.hasOwn(media, ext) ? media[ext] : "application/octet-stream";
    // Keep SVG downloads as application/octet-stream so opening a blob URL in
    // a new tab can never execute script in the Longhouse origin.
    const blob = payload.slice(0, payload.size, type);
    url = URL.createObjectURL(blob);
    const download = document.createElement("a");
    download.download = name;
    download.href = url;
    download.textContent = "Download";
    header.insertBefore(download, close);
    const size = document.createElement("small");
    size.textContent = formatBytes(payload.size);
    label.append(" ", size);
    body.replaceChildren();

    if (ext === "svg") {
      const toggle = document.createElement("button");
      let svgRenderSeq = 0;
      const renderSvg = async (source: boolean) => {
        const seq = ++svgRenderSeq;
        unmount?.();
        unmount = undefined;
        body.replaceChildren();
        toggle.textContent = source ? "Preview" : "Source";
        toggle.onclick = () => {
          void renderSvg(!source);
        };
        try {
          if (source || blob.size > MAX_TEXT) {
            toggle.textContent = blob.size > MAX_TEXT ? "Download" : "Preview";
            if (blob.size > MAX_TEXT) {
              toggle.remove();
            }
            const truncated = blob.size > MAX_TEXT;
            const text = truncated ? await decodeUtf8Slice(blob, MAX_TEXT) : await blob.text();
            if (!dialog.open || seq !== svgRenderSeq) return;
            if (truncated && text !== null) appendTruncatedBanner(body, blob.size);
            const pre = document.createElement("pre");
            if (text !== null && !truncated) {
              const [first, last = first] = (file.lines ?? "").split("-").map(Number);
              unmount = options?.highlight?.(body, text, file.path, [first, last]);
              if (unmount) return;
            }
            body.append(pre);
            markLines(pre, text ?? "", truncated ? null : file.lines);
          } else {
            const dataUrl = await svgDataUrl(blob);
            if (!dialog.open || seq !== svgRenderSeq) return;
            const img = document.createElement("img");
            img.alt = name;
            img.onerror = () => { body.textContent = "Image unavailable. Download the original to open it."; };
            img.src = dataUrl;
            body.append(img);
          }
        } catch {
          if (!dialog.open || seq !== svgRenderSeq) return;
          body.textContent = "Couldn’t preview this SVG. Download the original to open it.";
        }
      };
      if (blob.size <= MAX_TEXT) header.insertBefore(toggle, copy);
      await renderSvg(Boolean(file.lines) || blob.size > MAX_TEXT);
      return;
    }

    if (type.startsWith("image/")) {
      const img = document.createElement("img");
      img.alt = name;
      img.onerror = () => { body.textContent = "Image unavailable. Download the original to open it."; };
      img.onload = () => options?.inlineImage?.(blob);
      img.src = url;
      body.append(img);
      return;
    }
    if (type === "application/pdf") {
      const frame = document.createElement("iframe");
      frame.title = "PDF preview";
      frame.src = url;
      body.append(frame);
      return;
    }
    if (type.startsWith("video/") || type.startsWith("audio/")) {
      const player = document.createElement(type.startsWith("video/") ? "video" : "audio");
      player.controls = true;
      player.preload = "metadata";
      player.onerror = () => { body.textContent = "Download to play this format."; };
      player.src = url;
      body.append(player);
      return;
    }

    const isKnownText = textFile.test(name);
    const isSniffedText = !isKnownText && (await looksLikeUtf8Text(blob));
    if (!dialog.open) return;
    if (!isKnownText && !isSniffedText) {
      const save = document.createElement("a");
      save.className = "preview-save";
      save.download = name;
      save.href = url;
      save.textContent = "Download " + name;
      body.append(save);
      return;
    }

    const html = ext === "html" || ext === "htm";
    if (html && blob.size > MAX_HTML_MIB * 1024 * 1024) {
      body.textContent = `HTML previews are limited to ${MAX_HTML_MIB} MiB. Download the file to open it.`;
      return;
    }
    if (!html && blob.size > MAX_TEXT) {
      const text = await decodeUtf8Slice(blob, MAX_TEXT);
      if (!dialog.open) return;
      if (text === null) {
        const save = document.createElement("a");
        save.className = "preview-save";
        save.download = name;
        save.href = url;
        save.textContent = "Download " + name;
        body.append(save);
        return;
      }
      appendTruncatedBanner(body, blob.size);
      const pre = document.createElement("pre");
      if (ext === "txt" || ext === "md") pre.className = "preview-prose";
      body.append(pre);
      markLines(pre, text, null);
      return;
    }

    const text = await blob.text();
    if (!dialog.open) return;
    const renderMarkdown = (ext === "md" || ext === "markdown") && text.length <= 200000 && options?.markdown;
    if (html || renderMarkdown) {
      const toggle = document.createElement("button");
      const pre = document.createElement("pre");
      const render = (source: boolean) => {
        unmount?.();
        unmount = undefined;
        body.replaceChildren();
        toggle.textContent = source ? "Preview" : "Source";
        toggle.onclick = () => render(!source);
        if (source) {
          pre.textContent = text;
          body.append(pre);
          if (file.lines) markLines(pre, text, file.lines);
        } else if (html) {
          let hint: HTMLParagraphElement | undefined;
          const { frame, dispose } = htmlFrame(
            text,
            () => {
              if (!dialog.open || hint) return;
              hint = document.createElement("p");
              hint.className = "preview-truncated";
              hint.textContent = "HTML preview frame is taking longer than expected to initialize (check sign-in). Download or view source if it stays blank.";
              body.prepend(hint);
            },
            () => {
              hint?.remove();
              hint = undefined;
            },
          );
          unmount = () => {
            hint?.remove();
            hint = undefined;
            dispose();
          };
          body.append(frame);
        } else if (renderMarkdown) {
          unmount = renderMarkdown(body, text);
        }
      };
      header.insertBefore(toggle, copy);
      render(Boolean(file.lines));
      return;
    }
    if (ext === "csv" && !file.lines && renderCsv(text, body)) return;
    const pre = document.createElement("pre");
    if (ext === "txt" || ext === "md") pre.className = "preview-prose";
    const [first, last = first] = (file.lines ?? "").split("-").map(Number);
    unmount = options?.highlight?.(body, text, file.path, [first, last]);
    if (unmount) return;
    body.append(pre);
    markLines(pre, text, file.lines);
  } catch (error) {
    const message = error instanceof FilePreviewError && error.message.trim()
      ? error.message.trim()
      : "Couldn’t open this file. Check that the machine is online and the linked file is still available.";
    body.textContent = message;
  }
}

function markLines(pre: HTMLElement, text: string, range: string | null) {
  if (range) {
    const [first, last = first] = range.split("-").map(Number);
    const lines = text.split("\n");
    if (first > 0 && first <= lines.length && last >= first) {
      const mark = document.createElement("mark");
      mark.textContent = lines.slice(first - 1, last).join("\n") || " ";
      pre.replaceChildren(lines.slice(0, first - 1).join("\n") + (first > 1 ? "\n" : ""), mark, "\n", lines.slice(last).join("\n"));
      mark.scrollIntoView({ block: "center", inline: "start" });
      return;
    }
  }
  pre.textContent = text;
}

// Bound the number of DOM nodes. Large or malformed tables fall back to text.
function renderCsv(text: string, body: HTMLElement): boolean {
  const table = document.createElement("table");
  const thead = document.createElement("thead");
  const tbody = document.createElement("tbody");
  let isHeader = true;
  let row = thead.insertRow();
  let value = "";
  let quoted = false;
  let cells = 0;
  for (let i = 0; i <= text.length; i++) {
    const c = text[i] ?? "\n";
    if (c === '"') {
      if (quoted && text[i + 1] === '"') {
        value += c;
        i++;
      } else quoted = !quoted;
    } else if (!quoted && (c === "," || c === "\n")) {
      if (++cells > 5000) return false;
      const cell = isHeader ? document.createElement("th") : row.insertCell();
      cell.textContent = value.replace(/\r$/, "");
      if (isHeader) row.append(cell);
      value = "";
      if (c === "\n") {
        if (i + 1 >= text.length) break;
        isHeader = false;
        row = tbody.insertRow();
      }
    } else value += c;
  }
  if (quoted) return false;
  table.append(thead);
  if (tbody.rows.length > 0) table.append(tbody);
  body.append(table);
  return true;
}
