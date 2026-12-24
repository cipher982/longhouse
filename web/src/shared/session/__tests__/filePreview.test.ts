import { Blob as NodeBlob } from "node:buffer";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { FilePreviewError, parsePreviewError, previewFile, readPreviewStream } from "../filePreview";

beforeEach(() => {
  vi.stubGlobal("Blob", NodeBlob);
  Object.assign(HTMLDialogElement.prototype, {
    showModal() { this.setAttribute("open", ""); },
    close() {
      this.removeAttribute("open");
      this.onclose?.(new Event("close"));
    },
  });
  Object.assign(HTMLElement.prototype, { scrollIntoView: vi.fn() });
  vi.stubGlobal("URL", { createObjectURL: () => "blob:test", revokeObjectURL: vi.fn() });
});

afterEach(() => {
  document.querySelector("dialog")?.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

it("sends only the path and highlights the requested line as inert text", async () => {
  const load = vi.fn(async () => new Blob(["first\n<img src=x>\nthird"]));
  await previewFile("docs/demo.md:2", "demo", load);
  expect(load).toHaveBeenCalledWith("demo", "docs/demo.md", expect.any(AbortSignal), expect.any(Function));
  expect(document.querySelector("mark")?.textContent).toBe("<img src=x>");
  expect(document.querySelector("dialog img")).toBeNull();
});

it("keeps quoted commas and newlines inside a CSV tbody with thead th headers", async () => {
  await previewFile("demo.csv", "demo", async () => new Blob(['a,b\n1,"a,b\nc"']));
  expect([...document.querySelectorAll("thead th")].map((el) => el.textContent)).toEqual(["a", "b"]);
  expect(document.querySelector("tbody tr:last-child td:last-child")?.textContent).toBe("a,b\nc");
});

it("keeps the path available when the source machine is offline", async () => {
  await previewFile("demo.png", "demo", async () => { throw new Error("offline"); });
  expect(document.querySelector("dialog strong")?.textContent).toBe("demo.png");
  expect(document.querySelector("dialog section")?.textContent).toContain("online");
  expect(document.querySelector("dialog section")?.textContent).not.toContain("~/Drop");
});

it("renders a one-level directory listing, disables blocked items, and opens clicked files", async () => {
  const load = vi.fn(async (_session: string, path: string) => {
    if (path.replace(/\/+$/, "") === "/tmp/blog/post") {
      return {
        kind: "directory" as const,
        path: "/tmp/blog/post",
        machine: "cube-ws",
        entries: [
          { name: "index.html", kind: "file" as const, size: 14815, previewable: true },
          { name: "assets", kind: "dir" as const, previewable: false },
          { name: ".env", kind: "file" as const, size: 20, previewable: false, blocked_reason: ".env" },
        ],
        truncated: false,
      };
    }
    return new Blob(["<h1>Blog</h1>"]);
  });
  await previewFile("/tmp/blog/post/", "demo", load);
  expect(document.querySelector("dialog small")?.textContent).toBe("3 items");
  const buttons = [...document.querySelectorAll<HTMLButtonElement>("button.preview-dir-entry")];
  expect(buttons.map((b) => b.querySelector(".preview-dir-name")?.textContent)).toEqual(["index.html"]);
  const disabled = [...document.querySelectorAll(".preview-dir-disabled")];
  expect(disabled.length).toBe(2);
  expect(disabled[1].textContent).toContain("Blocked (.env)");
  buttons[0].click();
  await vi.waitFor(() => {
    expect(load).toHaveBeenCalledWith("demo", "/tmp/blog/post/index.html", expect.any(AbortSignal), expect.any(Function));
  });
  await vi.waitFor(() => {
    const back = [...document.querySelectorAll<HTMLButtonElement>("dialog button")].find((b) => b.textContent === "← Back");
    expect(back).toBeTruthy();
    back!.click();
  });
  await vi.waitFor(() => {
    expect(document.querySelector("dialog small")?.textContent).toBe("3 items");
  });
});

it("shows empty and truncated directory states and parses machine/rule error details", async () => {
  await previewFile("/tmp/empty", "demo", async () => ({
    kind: "directory",
    path: "/tmp/empty",
    entries: [],
    truncated: false,
  }));
  expect(document.querySelector("dialog section")?.textContent).toContain("empty");
  document.querySelector("dialog")!.close();

  await previewFile("/tmp/many", "demo", async () => ({
    kind: "directory",
    path: "/tmp/many",
    entries: [{ name: "a.txt", kind: "file", size: 1, previewable: true }],
    truncated: true,
  }));
  expect(document.querySelector("dialog small")?.textContent).toBe("First 1 items");
  document.querySelector("dialog")!.close();

  const errResp = new Response(
    JSON.stringify({ detail: { code: "sensitive_file", message: "Blocked (.env).", machine: "cube-ws", rule: ".env" } }),
    { status: 403, headers: { "content-type": "application/json" } },
  );
  const parsed = await parsePreviewError(errResp);
  expect(parsed.code).toBe("sensitive_file");
  expect(parsed.machine).toBe("cube-ws");
  expect(parsed.rule).toBe(".env");
});

it.each(["report.pptx", "report.unrecognized", "Makefile"])("downloads binary %s without decoding it", async name => {
  const blob = new Blob([new Uint8Array([0, 255, 2])]);
  await previewFile(name, "demo", async () => blob);
  expect(document.querySelector("dialog a")?.getAttribute("download")).toBe(name);
  expect(document.querySelector("dialog pre")).toBeNull();
});

it("sniffs UTF-8 unknown extensions including split multi-byte boundary at 8 KiB", async () => {
  const pad = new Uint8Array(8191).fill(0x61); // 'a'
  const emoji = new TextEncoder().encode("🚀"); // 4 bytes straddling 8192
  const bytes = new Uint8Array(pad.length + emoji.length);
  bytes.set(pad, 0);
  bytes.set(emoji, pad.length);
  await previewFile("Makefile", "demo", async () => new Blob([bytes]));
  expect(document.querySelector("dialog pre")?.textContent).toContain("🚀");
});

it("previews logs over 4 MiB with a truncation banner", async () => {
  const big = "x".repeat(4 * 1024 * 1024 + 128);
  await previewFile("huge.log", "demo", async () => new Blob([big]));
  expect(document.querySelector(".preview-truncated")?.textContent).toContain("Showing first 4.0 MiB");
  expect(document.querySelector("dialog pre")?.textContent?.length).toBe(4 * 1024 * 1024);
});

it("sends the entire HTML document to the sandbox past the 4 MiB text limit", async () => {
  const html = "<!--" + "x".repeat(4 * 1024 * 1024) + "--><p>Last element</p>";
  await previewFile("mock.html", "demo", async () => new Blob([html]));
  const frame = document.querySelector<HTMLIFrameElement>("dialog iframe")!;
  expect(frame?.getAttribute("sandbox")).toBe("allow-scripts");
  const send = vi.spyOn(frame.contentWindow!, "postMessage").mockImplementation(() => {});
  frame.dispatchEvent(new Event("load"));
  expect(send).toHaveBeenCalledWith(html, "*");
  expect(document.querySelector(".preview-truncated")).toBeNull();
  document.querySelector("dialog")!.close();
});

it("offers only a download for HTML over 100 MiB", async () => {
  const mib = new Blob(["x".repeat(1024 * 1024)]);
  const oversized = new Blob([...Array(100).fill(mib), "x"]);
  await previewFile("mock.HTM", "demo", async () => oversized);
  expect(document.querySelector("dialog a[download]")?.getAttribute("download")).toBe("mock.HTM");
  expect(document.querySelector("dialog iframe, dialog pre")).toBeNull();
  expect(document.querySelector("dialog section")?.textContent).toContain("100 MiB");
});

it("renders SVG via data URL, keeps downloads octet-stream, and supports Source toggle", async () => {
  const createObjectURL = vi.fn(() => "blob:test");
  vi.stubGlobal("URL", { createObjectURL, revokeObjectURL: vi.fn() });
  const inlineImage = vi.fn();
  const svg = '<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>';
  await previewFile("diagram.svg", "demo", async () => new Blob([svg]), { inlineImage });
  expect(createObjectURL).toHaveBeenCalledTimes(1);
  expect((createObjectURL.mock.calls[0] as unknown as [Blob])[0].type).toBe("application/octet-stream");
  expect(inlineImage).not.toHaveBeenCalled();
  const imgSrc = document.querySelector("dialog img")?.getAttribute("src") ?? "";
  expect(imgSrc.startsWith("data:image/svg+xml;base64,")).toBe(true);
  expect(atob(imgSrc.replace("data:image/svg+xml;base64,", ""))).toBe(svg);
  expect(document.querySelector("dialog script")).toBeNull();
  const toggle = [...document.querySelectorAll<HTMLButtonElement>("dialog button")].find((b) => b.textContent === "Source");
  expect(toggle).toBeTruthy();
  toggle!.click();
  await vi.waitFor(() => {
    expect(document.querySelector("dialog pre")?.textContent).toBe(svg);
  });
});

it("surfaces specific preview error messages while keeping the path available", async () => {
  await previewFile("large.html", "demo", async () => {
    throw new FilePreviewError("Update Longhouse on that machine to preview files.", "engine_upgrade_required");
  });
  expect(document.querySelector("dialog strong")?.textContent).toBe("large.html");
  expect(document.querySelector("dialog section")?.textContent).toBe(
    "Update Longhouse on that machine to preview files.",
  );
});

it("renders HTML only in an isolated frame, keeps it on late ack hint, and offers inert source", async () => {
  vi.useFakeTimers();
  await previewFile("mock.html", "demo", async () => new Blob(["<script>alert(1)</script>"]));
  const frame = document.querySelector("dialog iframe");
  expect(frame?.getAttribute("sandbox")).toBe("allow-scripts");
  expect(frame?.getAttribute("src")).toBe("/api/timeline/file-sandbox");
  frame!.dispatchEvent(new Event("load"));
  vi.advanceTimersByTime(2100);
  expect(document.querySelector("dialog iframe")).toBeTruthy();
  expect(document.querySelector(".preview-truncated")?.textContent).toContain("taking longer than expected");
  document.querySelector<HTMLButtonElement>("dialog button")?.click();
  expect(document.querySelector("dialog pre")?.textContent).toBe("<script>alert(1)</script>");
  expect(document.querySelector("dialog script")).toBeNull();
});

it("shows live progress with aria-live, ignores drag release on backdrop, and closes on backdrop click", async () => {
  let resolveLoad!: (b: Blob) => void;
  const promise = previewFile("video.mp4", "demo", async (_s, _p, _sig, onProgress) => {
    onProgress?.(512 * 1024, 2 * 1024 * 1024);
    return new Promise<Blob>((resolve) => { resolveLoad = resolve; });
  });
  const status = document.querySelector(".preview-status");
  expect(status?.getAttribute("role")).toBe("status");
  expect(status?.getAttribute("aria-live")).toBe("polite");
  expect(status?.textContent).toContain("512 KiB of 2.0 MiB");
  const progress = document.querySelector("dialog progress") as HTMLProgressElement;
  expect(progress.value).toBe(512 * 1024);
  expect(progress.max).toBe(2 * 1024 * 1024);
  const dialog = document.querySelector("dialog")!;
  // Starting a drag inside content and releasing over backdrop must not close.
  status!.dispatchEvent(new Event("pointerdown", { bubbles: true }));
  dialog.dispatchEvent(new MouseEvent("click", { bubbles: true }));
  expect(document.querySelector("dialog")).toBeTruthy();
  // Clicking directly on the backdrop closes.
  dialog.dispatchEvent(new Event("pointerdown", { bubbles: true }));
  dialog.dispatchEvent(new MouseEvent("click", { bubbles: true }));
  resolveLoad(new Blob([new Uint8Array(4)]));
  await promise;
  expect(document.querySelector("dialog")).toBeNull();
});

it("parses structured preview errors and streams bytes with exact Content-Length", async () => {
  const errResp = new Response(JSON.stringify({ detail: { code: "not_previewable", message: "Blocked by policy." } }), {
    status: 403,
    headers: { "content-type": "application/json" },
  });
  const parsed = await parsePreviewError(errResp);
  expect(parsed.code).toBe("not_previewable");
  expect(parsed.message).toBe("Blocked by policy.");

  const updates: Array<[number, number | null]> = [];
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(new Uint8Array([1, 2, 3]));
      controller.enqueue(new Uint8Array([4, 5]));
      controller.close();
    },
  });
  const blob = await readPreviewStream(
    new Response(stream, { headers: { "content-length": "5" } }),
    (loaded, total) => updates.push([loaded, total]),
  );
  expect(blob.size).toBe(5);
  expect(updates).toEqual([[0, 5], [3, 5], [5, 5]]);

  const truncated = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(new Uint8Array([1, 2]));
      controller.close();
    },
  });
  await expect(
    readPreviewStream(new Response(truncated, { headers: { "content-length": "5" } })),
  ).rejects.toThrow("interrupted");
});
