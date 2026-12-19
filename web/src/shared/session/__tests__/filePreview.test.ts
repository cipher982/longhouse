import { Blob as NodeBlob } from "node:buffer";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { FilePreviewError, previewFile } from "../filePreview";

beforeEach(() => {
  vi.stubGlobal("Blob", NodeBlob);
  Object.assign(HTMLDialogElement.prototype, {
    showModal() { this.setAttribute("open", ""); },
  });
  Object.assign(HTMLElement.prototype, { scrollIntoView: vi.fn() });
  vi.stubGlobal("URL", { createObjectURL: () => "blob:test", revokeObjectURL: vi.fn() });
});

afterEach(() => {
  document.querySelector("dialog")?.remove();
  vi.unstubAllGlobals();
});

it("sends only the path and highlights the requested line as inert text", async () => {
  const load = vi.fn(async () => new Blob(["first\n<img src=x>\nthird"]));
  await previewFile("docs/demo.md:2", "demo", load);
  expect(load).toHaveBeenCalledWith("demo", "docs/demo.md", expect.any(AbortSignal));
  expect(document.querySelector("mark")?.textContent).toBe("<img src=x>");
  expect(document.querySelector("dialog img")).toBeNull();
});

it("keeps quoted commas and newlines inside a cell", async () => {
  await previewFile("demo.csv", "demo", async () => new Blob(['a,b\n1,"a,b\nc"']));
  expect(document.querySelector("tr:last-child td:last-child")?.textContent).toBe("a,b\nc");
});

it("keeps the path available when the source machine is offline", async () => {
  await previewFile("demo.png", "demo", async () => { throw new Error("offline"); });
  expect(document.querySelector("dialog strong")?.textContent).toBe("demo.png");
  expect(document.querySelector("dialog section")?.textContent).toContain("online");
});

it.each(["report.pptx","report.unrecognized","Makefile"])("downloads %s without decoding it", async name => {
  const blob = new Blob([new Uint8Array([0,255,2])]);
  await previewFile(name, "demo", async () => blob);
  expect(document.querySelector("dialog a")?.getAttribute("download")).toBe(name);
  expect(document.querySelector("dialog pre")).toBeNull();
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

it("renders HTML only in an isolated frame and offers inert source", async () => {
  await previewFile("mock.html", "demo", async () => new Blob(["<script>alert(1)</script>"]));
  const frame = document.querySelector("dialog iframe");
  expect(frame?.getAttribute("sandbox")).toBe("allow-scripts");
  expect(frame?.getAttribute("src")).toBe("/api/timeline/file-sandbox");
  document.querySelector<HTMLButtonElement>("dialog button")?.click();
  expect(document.querySelector("dialog pre")?.textContent).toBe("<script>alert(1)</script>");
  expect(document.querySelector("dialog script")).toBeNull();
});
