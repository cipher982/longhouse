import { basename, parseFileTarget } from "./model/linkTargets";

const media: Record<string, string> = {
  png: "image/png", jpeg: "image/jpeg", jpg: "image/jpeg", gif: "image/gif",
  webp: "image/webp", avif: "image/avif", bmp: "image/bmp", pdf: "application/pdf",
  mp4: "video/mp4", webm: "video/webm", mov: "video/quicktime", m4v: "video/mp4",
  mp3: "audio/mpeg", ogg: "audio/ogg", wav: "audio/wav", m4a: "audio/mp4", flac: "audio/flac",
};
const textFile = /\.(?:md|markdown|txt|log|csv|tsv|jsonl?|xml|svg|css|sql|tsx?|jsx?|mjs|cjs|py|rs|sh|swift|rb|php|java|kt|go|cpp|h|c|cs|toml|ya?ml|ini|diff|patch|html?)$/i;
const MAX_TEXT = 4 * 1024 * 1024;

// Loading and preview selection are independent. Unknown types never go
// through a text decoder. A sandbox receives HTML exactly once per frame.
function htmlFrame(source: string) {
  const frame = document.createElement("iframe");
  frame.title = "HTML preview";
  frame.setAttribute("sandbox", "allow-scripts");
  frame.referrerPolicy = "no-referrer";
  frame.addEventListener("load", () => frame.contentWindow?.postMessage(source, "*"), {once: true});
  frame.src = "/api/timeline/file-sandbox";
  return frame;
}

export class FilePreviewError extends Error {
  constructor(message: string, public readonly code?: string) {
    super(message);
    this.name = "FilePreviewError";
  }
}

export async function previewFile(
  raw: string,
  session: string,
  load: (session: string, path: string, signal: AbortSignal) => Promise<Blob>,
  options?: {
    inlineImage?: (image: Blob) => void;
    markdown?: (body: HTMLElement, text: string) => () => void;
    highlight?: (body: HTMLElement, text: string, path: string, lines: number[]) => (() => void) | undefined;
  },
) {
  const file = parseFileTarget(raw);
  if (!file) return;
  const dialog = document.createElement("dialog");
  dialog.className = "session-preview";
  dialog.setAttribute("aria-label", basename(file.path));
  const header = document.createElement("header");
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
  body.textContent = "Loading from the session machine…";
  dialog.append(header, body);
  document.body.append(dialog);
  let url = "";
  let unmount: (() => void) | undefined;
  const controller = new AbortController();
  dialog.onclose = () => {
    controller.abort();
    unmount?.();
    if (url) URL.revokeObjectURL(url);
    dialog.remove();
  };
  dialog.showModal();
  try {
    if (!session) throw new Error("No session");
    const payload = await load(session, file.path, controller.signal);
    if (!dialog.open) return;
    const name = basename(file.path);
    const ext = name.split(".").pop()?.toLowerCase() ?? "";
    const type = Object.hasOwn(media, ext) ? media[ext] : "application/octet-stream";
    const blob = payload.slice(0, payload.size, type);
    url = URL.createObjectURL(blob);
    const download = document.createElement("a");
    download.download = name;
    download.href = url;
    download.textContent = "Download";
    header.insertBefore(download, close);
    const size = document.createElement("small");
    size.textContent = payload.size < 1024 ? payload.size + " B" :
      payload.size < 1048576 ? Math.ceil(payload.size / 1024) + " KiB" : (payload.size / 1048576).toFixed(1) + " MiB";
    label.append(" ",size);
    body.replaceChildren();
    if (type.startsWith("image/")) {
      const img = document.createElement("img");
      img.alt = name;
      img.onerror = () => { body.textContent = "Image unavailable. Download the original to open it."; };
      img.onload = () => options?.inlineImage?.(blob);
      img.src = url;
      body.append(img);
    } else if (type === "application/pdf") {
      const frame = document.createElement("iframe");
      frame.title = "PDF preview";
      frame.src = url;
      body.append(frame);
    } else if (type.startsWith("video/") || type.startsWith("audio/")) {
      const player = document.createElement(type.startsWith("video/") ? "video" : "audio");
      player.controls = true;
      player.preload = "metadata";
      player.onerror = () => { body.textContent = "Download to play this format."; };
      player.src = url;
      body.append(player);
    } else if (!textFile.test(name) || blob.size > MAX_TEXT) {
      const save = document.createElement("a");
      save.className = "preview-save";
      save.download = name;
      save.href = url;
      save.textContent = "Download " + name;
      body.append(save);
    } else {
      const text = await blob.text();
      if (!dialog.open) return;
      const html = ext === "html" || ext === "htm";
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
          } else if (html) body.append(htmlFrame(text));
          else if (renderMarkdown) unmount = renderMarkdown(body, text);
        };
        header.insertBefore(toggle, copy);
        render(Boolean(file.lines));
        return;
      }
      if (ext === "csv" && !file.lines && renderCsv(text, body)) return;
      const pre = document.createElement("pre");
      if (ext === "txt" || ext === "md") pre.className = "preview-prose";
      const [first,last = first] = (file.lines ?? "").split("-").map(Number);
      unmount = options?.highlight?.(body, text, file.path, [first,last]);
      if (unmount) return;
      body.append(pre);
      markLines(pre, text, file.lines);
    }
  } catch (error) {
    body.textContent = error instanceof FilePreviewError && error.message.trim()
      ? error.message.trim()
      : "Couldn’t open this file. Check that the machine is online and the linked file is still in the session workspace or ~/Drop. Maximum size is 256 MiB.";
  }
}

function markLines(pre: HTMLElement, text: string, range: string | null) {
  if (range) {
    const [first, last = first] = range.split("-").map(Number);
    const lines = text.split("\n");
    if (first > 0 && first <= lines.length && last >= first) {
      const mark = document.createElement("mark");
      mark.textContent = lines.slice(first-1,last).join("\n") || " ";
      pre.replaceChildren(lines.slice(0,first-1).join("\n") + (first > 1 ? "\n" : ""),mark,"\n",lines.slice(last).join("\n"));
      mark.scrollIntoView({block:"center", inline:"start"});
      return;
    }
  }
  pre.textContent = text;
}

// Bound the number of DOM nodes. Large or malformed tables fall back to text.
function renderCsv(text: string, body: HTMLElement): boolean {
  const table = document.createElement("table");
  let row = table.insertRow();
  let value = "";
  let quoted = false;
  let cells = 0;
  for (let i = 0; i <= text.length; i++) {
    const c = text[i] ?? "\n";
    if (c === '"') {
      if (quoted && text[i+1] === '"') {
        value += c;
        i++;
      } else quoted = !quoted;
    } else if (!quoted && (c === "," || c === "\n")) {
      if (++cells > 5000) return false;
      row.insertCell().textContent = value.replace(/\r$/, "");
      value = "";
      if (c === "\n") {
        if (i + 1 >= text.length) break;
        row = table.insertRow();
      }
    } else value += c;
  }
  if (quoted) return false;
  body.append(table);
  return true;
}
