import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { previewFile } from "../filePreview";

beforeEach(() => {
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
  const load = vi.fn(async () => btoa("first\n<img src=x>\nthird"));
  await previewFile("docs/demo.md:2", "demo", load);
  expect(load).toHaveBeenCalledWith("demo", "docs/demo.md");
  expect(document.querySelector("mark")?.textContent).toBe("<img src=x>");
  expect(document.querySelector("dialog img")).toBeNull();
});

it("keeps quoted commas and newlines inside a cell", async () => {
  await previewFile("demo.csv", "demo", async () => btoa('a,b\n1,"a,b\nc"'));
  expect(document.querySelector("tr:last-child td:last-child")?.textContent).toBe("a,b\nc");
});

it("keeps the path available when the source machine is offline", async () => {
  await previewFile("demo.png", "demo", async () => { throw new Error("offline"); });
  expect(document.querySelector("dialog strong")?.textContent).toBe("demo.png");
  expect(document.querySelector("dialog section")?.textContent).toContain("online");
});
