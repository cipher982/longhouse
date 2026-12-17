import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import path from "node:path";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { installDocumentDelegates } from "../delegates";
import { renderTranscript, resetTranscriptStateForTesting } from "../render";
import type { TranscriptPayload } from "../types";

function encode(payload: TranscriptPayload): string {
  const bytes = new TextEncoder().encode(JSON.stringify(payload));
  return btoa(Array.from(bytes, (byte) => String.fromCharCode(byte)).join(""));
}

/** Rows of work are built when their stack opens. */
function openStacks() {
  for (const stack of document.querySelectorAll<HTMLDetailsElement>("details.steps:not([open])")) {
    stack.open = true;
    stack.dispatchEvent(new Event("toggle"));
  }
}

let sequence = 0;
function render(payload: TranscriptPayload) {
  sequence += 1;
  renderTranscript(encode(payload), true, sequence, "html");
  openStacks();
}

const root = () => document.getElementById("root")!;
let scrollTo: ReturnType<typeof vi.spyOn>;

beforeAll(() => {
  installDocumentDelegates();
});

beforeEach(() => {
  document.body.innerHTML = '<main id="root" aria-live="polite"></main>';
  resetTranscriptStateForTesting();
  scrollTo = vi.spyOn(window, "scrollTo").mockImplementation(() => {});
});

afterEach(() => {
  scrollTo.mockRestore();
});

describe("behavior without inline handlers", () => {
  it("renders no inline event handler attributes", () => {
    const calls = Array.from({ length: 10 }, (_, i) => ({ title: `call ${i}`, subtitle: "", status: "done" }));
    render({
      items: [
        {
          id: "u",
          kind: "message",
          role: "user",
          body: "look",
          attachmentThumbs: ["https://host.example/api/attachment/a"],
          media: [{ sha256: "a".repeat(64), url: "https://host.example/api/media/a/blob", mediaState: "present" }],
        },
        { id: "g", kind: "activityGroup", title: "Ran 10 commands", calls },
      ],
    });
    const handlers = Array.from(root().querySelectorAll("*")).flatMap((element) =>
      element.getAttributeNames().filter((name) => name.startsWith("on")),
    );
    expect(handlers).toEqual([]);
  });

  it("replaces media that fails to load with a placeholder", () => {
    render({
      items: [
        {
          id: "m",
          kind: "message",
          role: "assistant",
          body: "",
          media: [{ sha256: "b".repeat(64), url: "https://host.example/api/media/b/blob", mediaState: "present" }],
        },
      ],
    });
    const image = root().querySelector(".media-item img")!;
    image.dispatchEvent(new Event("error"));
    expect(root().querySelector(".media-item img")).toBeNull();
    expect(root().querySelector(".media-item .media-placeholder")?.textContent).toBe("Media unavailable");
  });

  it("replaces an expired attachment thumbnail with a chip", () => {
    render({
      items: [
        { id: "u", kind: "message", role: "user", body: "see", attachmentThumbs: ["https://host.example/api/attachment/x"] },
      ],
    });
    root().querySelector(".attached-thumb img")!.dispatchEvent(new Event("error"));
    expect(root().querySelector("a.attached-thumb")).toBeNull();
    expect(root().querySelector(".attached-thumbs .attached-chip")?.textContent).toBe("Image expired");
  });

  it("leaves an image with no fallback alone", () => {
    root().innerHTML = '<span class="attached-thumb"><img src="data:image/png;base64,AA==" alt="x"></span>';
    root().querySelector("img")!.dispatchEvent(new Event("error"));
    expect(root().querySelector(".attached-thumb img")).not.toBeNull();
  });

  it("reveals earlier calls when the button is pressed", () => {
    const calls = Array.from({ length: 10 }, (_, i) => ({ title: `call ${i}`, subtitle: "", status: "done" }));
    render({ items: [{ id: "g", kind: "activityGroup", title: "Ran 10 commands", calls }] });
    const earlier = root().querySelector<HTMLElement>(".passive-earlier")!;
    expect(earlier.hidden).toBe(true);
    root().querySelector<HTMLButtonElement>(".passive-earlier-btn")!.click();
    expect(earlier.hidden).toBe(false);
    expect(root().querySelector(".passive-earlier-btn")).toBeNull();
  });
});

describe("the generated document's Content-Security-Policy", () => {
  const html = readFileSync(
    path.resolve(import.meta.dirname, "../../../../../ios/Resources/Transcript/transcript.html"),
    "utf8",
  );
  const policy = /<meta http-equiv="Content-Security-Policy" content="([^"]+)">/.exec(html)?.[1] ?? "";
  const directive = (name: string) =>
    policy
      .split("; ")
      .map((part) => part.split(" "))
      .find(([key]) => key === name)
      ?.slice(1);

  it("is declared before any style or script", () => {
    expect(policy).not.toBe("");
    const at = html.indexOf("Content-Security-Policy");
    expect(at).toBeLessThan(html.indexOf("<style>"));
    expect(at).toBeLessThan(html.indexOf("<script>"));
  });

  it("runs only the document's own script, by hash", () => {
    const scripts = Array.from(html.matchAll(/<script>([\s\S]*?)<\/script>/g), (match) => match[1]);
    expect(scripts).toHaveLength(1);
    const hash = createHash("sha256").update(scripts[0], "utf8").digest("base64");
    expect(directive("script-src")).toEqual([`'sha256-${hash}'`]);
    expect(directive("default-src")).toEqual(["'none'"]);
  });

  it("opens no connections and loads only images", () => {
    expect(directive("connect-src")).toEqual(["'none'"]);
    expect(directive("img-src")).toEqual(["https:", "http:", "data:", "lh-media:"]);
    expect(directive("base-uri")).toEqual(["'none'"]);
    expect(directive("form-action")).toEqual(["'none'"]);
  });

  it("carries no inline event handler attributes in its markup", () => {
    expect(html).not.toMatch(/\son[a-z]+="/);
  });
});

describe("images open full screen", () => {
  const lightbox = () => document.querySelector<HTMLElement>(".image-lightbox");

  it("opens a sent attachment's thumbnail and closes on tap", () => {
    render({
      items: [
        { id: "u", kind: "message", role: "user", body: "see", attachmentThumbs: ["https://host.example/api/attachment/x"] },
      ],
    });
    const click = new MouseEvent("click", { bubbles: true, cancelable: true });
    root().querySelector(".attached-thumb img")!.dispatchEvent(click);
    expect(click.defaultPrevented).toBe(true);
    expect(lightbox()?.querySelector("img")?.getAttribute("src")).toBe("https://host.example/api/attachment/x");
    lightbox()!.click();
    expect(lightbox()).toBeNull();
  });

  it("opens media at its original, not the preview", () => {
    render({
      items: [
        {
          id: "m",
          kind: "message",
          role: "assistant",
          body: "",
          media: [
            {
              sha256: "c".repeat(64),
              url: "https://host.example/api/media/c/thumb",
              blobUrl: "https://host.example/api/media/c/blob",
              mediaState: "present",
            },
          ],
        },
      ],
    });
    root().querySelector<HTMLElement>(".media-item img")!.click();
    const original = lightbox()!.querySelector<HTMLImageElement>("img[hidden]")!;
    expect(original.src).toBe("https://host.example/api/media/c/blob");
    original.dispatchEvent(new Event("load"));
    expect(lightbox()?.querySelector("img")).toBe(original);
    expect(original.hidden).toBe(false);
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    expect(lightbox()).toBeNull();
  });

  it("opens an image in an agent's reply", () => {
    render({ items: [{ id: "a", kind: "message", role: "assistant", body: "chart: ![c](https://x.io/c.png)" }] });
    const click = new MouseEvent("click", { bubbles: true, cancelable: true });
    root().querySelector(".md-image img")!.dispatchEvent(click);
    expect(click.defaultPrevented).toBe(true);
    expect(lightbox()?.querySelector("img")?.getAttribute("src")).toBe("https://x.io/c.png");
    lightbox()!.click();
    expect(lightbox()).toBeNull();
  });

  it("keeps the upload open through echo and falls back to the archive after expiry", () => {
    const uploadUrl = "lh-media://server/api/sessions/abc/input-attachments/ios-id/0";
    const url = "lh-media://server/api/media/" + "a".repeat(64) + "/blob";
    const blobUrl = "lh-media://server/api/media/" + "b".repeat(64) + "/blob";
    render({ items: [{ id: "s", kind: "submitted", role: "user", body: "photo",
      attachments: [{ filename: "a.jpg", thumbDataUrl: uploadUrl }] }] });
    root().querySelector<HTMLElement>(".attached-thumb img")!.click();
    render({ items: [{ id: "m", kind: "message", role: "user", body: "photo",
      media: [{ url, blobUrl, uploadUrl, mediaState: "present" }] }] });
    expect(lightbox()?.querySelector("img")?.getAttribute("src")).toBe(uploadUrl);
    const img = root().querySelector<HTMLImageElement>(".media-item img")!;
    expect(img.src).toBe(uploadUrl);
    img.dispatchEvent(new Event("error"));
    expect(img.src).toBe(url);
    img.dispatchEvent(new Event("error"));
    expect(img.src).toBe(blobUrl);
    img.dispatchEvent(new Event("error"));
    expect(root().querySelector(".media-placeholder")).not.toBeNull();
  });

  it("opens an image that is still sending", () => {
    const dataUrl = "data:image/png;base64,iVBORw0KGgo=";
    render({
      items: [
        {
          id: "s",
          kind: "submitted",
          role: "user",
          body: "look",
          status: "sending",
          attachments: [{ filename: "a.png", thumbDataUrl: dataUrl }],
        },
      ],
    });
    root().querySelector<HTMLElement>(".attached-thumb img")!.click();
    expect(lightbox()?.querySelector("img")?.getAttribute("src")).toBe(dataUrl);
    lightbox()!.querySelector<HTMLButtonElement>(".image-lightbox__close")!.click();
    expect(lightbox()).toBeNull();
  });
});
