import { basename, parseFileTarget } from "./model/linkTargets";

// Only a user gesture starts a read. Never interpret a local file as HTML.
export async function previewFile(
  raw: string,
  session: string,
  load: (session: string, path: string) => Promise<string>,
  options?: {
    inlineImage?: (src: string) => void;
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
  dialog.onclose = () => {
    unmount?.();
    if (url) URL.revokeObjectURL(url);
    dialog.remove();
  };
  dialog.showModal();
  try {
    if (!session) throw new Error("No session");
    const data = await load(session, file.path);
    if (!dialog.open) return;
    const bytes = Uint8Array.from(atob(data), c => c.charCodeAt(0));
    const ext = file.path.split(".").pop()?.toLowerCase();
    const image = ext && ["png","jpeg","jpg","gif","webp"].includes(ext);
    const type = image ? `image/${ext === "jpg" ? "jpeg" : ext}` : "application/octet-stream";
    const blob = new Blob([bytes], {type});
    url = URL.createObjectURL(blob);
    const download = document.createElement("a");
    download.download = basename(file.path);
    download.href = url;
    download.textContent = "Download";
    if (navigator.canShare?.({ files: [new File([blob], download.download, {type})] })) {
      const share = document.createElement("button");
      share.textContent = "Save or share";
      share.onclick = () => {
        void navigator.share({ files: [new File([blob], download.download, {type})] }).catch(() => {});
      };
      header.insertBefore(share, close);
    } else {
      header.insertBefore(download, close);
    }
    body.replaceChildren();
    if (image) {
      const img = document.createElement("img");
      img.alt = download.download;
      img.src = `data:${type};base64,${data}`;
      img.onerror = () => { body.textContent = "Unable to decode image."; };
      img.onload = () => options?.inlineImage?.(img.src);
      body.append(img);
    } else if (ext === "zip" || ext === "pdf") {
      body.textContent = "Download this file to open it.";
    } else {
      const text = new TextDecoder().decode(bytes);
      if (ext === "csv" && !file.lines && renderCsv(text, body)) return;
      const pre = document.createElement("pre");
      if (ext === "txt" || ext === "md") pre.className = "preview-prose";
      const [first,last = first] = (file.lines ?? "").split("-").map(Number);
      unmount = options?.highlight?.(body, text, file.path, [first,last]);
      if (unmount) return;
      const lines = text.split("\n");
      if (first > 0 && first <= lines.length) {
        const mark = document.createElement("mark");
        mark.textContent = lines.slice(first-1,last).join("\n") || " ";
        pre.append(lines.slice(0,first-1).join("\n") + (first > 1 ? "\n" : ""),mark,"\n",lines.slice(last).join("\n"));
        body.append(pre);
        mark.scrollIntoView({block:"center", inline:"start"});
      } else {
        pre.textContent = text;
        body.append(pre);
      }
    }
  } catch {
    body.textContent = "Couldn’t open this file. Check that the machine is online and the file is in the project or ~/Drop. Preview limit is 512 KiB.";
  }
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
