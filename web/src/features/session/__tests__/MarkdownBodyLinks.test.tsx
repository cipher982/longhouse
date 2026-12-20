import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { FilePreviewSessionContext, MarkdownBody } from "../MarkdownBody";

afterEach(cleanup);

describe("MarkdownBody link targets", () => {
  it("renders an agent's file:// link as a file name, not an empty link", () => {
    const { container } = render(
      <MarkdownBody content="Wrote [plan.md](file:///Users/alice/.gemini/brain/0f1e2d3c-4b5a/plan.md#L3-L9) today." />,
    );
    expect(container.querySelector("a")).toBeNull();
    const ref = container.querySelector(".tl-file-ref");
    expect(ref?.textContent).toBe("plan.md:3-9");
    expect(ref?.getAttribute("title")).toBe("~/.gemini/brain/0f1e2d3c-4b5a/plan.md:3-9");
  });

  it("renders Codex and relative paths as file refs", () => {
    const { container } = render(<MarkdownBody content="[app.py](/home/alice/r/app.py:12) and [docs/a.md](docs/a.md)" />);
    const refs = [...container.querySelectorAll(".tl-file-ref")].map((el) => el.textContent);
    expect(refs).toEqual(["app.py:12", "docs/a.md"]);
    expect(container.querySelector("a")).toBeNull();
  });

  it("keeps web links as new-tab links", () => {
    const { container } = render(<MarkdownBody content="[docs](https://example.com/a) and https://x.io" />);
    const links = [...container.querySelectorAll("a")];
    expect(links.map((a) => a.getAttribute("href"))).toEqual(["https://example.com/a", "https://x.io"]);
    expect(links.every((a) => a.getAttribute("target") === "_blank")).toBe(true);
  });

  it("links a code span that is one web URL and keeps its code styling", () => {
    const { container } = render(
      <MarkdownBody content={"Site: `https://my-self-driving-g-wagon.drose.io/` is live."} />,
    );
    const link = container.querySelector("a");
    expect(link?.getAttribute("href")).toBe("https://my-self-driving-g-wagon.drose.io/");
    expect(link?.getAttribute("target")).toBe("_blank");
    expect(link?.getAttribute("rel")).toBe("noreferrer noopener");
    expect(link?.querySelector("code")?.textContent).toBe("https://my-self-driving-g-wagon.drose.io/");
  });

  it("keeps other code spans and fences as plain code", () => {
    const { container } = render(
      <MarkdownBody
        content={"Run `curl https://x.io` or `javascript:alert(1)` or `mailto:a@x.io`.\n\n```\nhttps://x.io/fenced\n```"}
      />,
    );
    expect(container.querySelector("a")).toBeNull();
    expect(container.textContent).toContain("https://x.io/fenced");
  });

  it("does not nest a link inside a link whose label is a URL code span", () => {
    const { container } = render(<MarkdownBody content={"[`https://a.io`](https://b.io)"} />);
    const links = [...container.querySelectorAll("a")];
    expect(links.map((a) => a.getAttribute("href"))).toEqual(["https://b.io"]);
    expect(links[0].querySelector("code")?.textContent).toBe("https://a.io");
  });

  it("never emits a script or anchor href", () => {
    const { container } = render(<MarkdownBody content="[x](javascript:alert(1)) [y](#section)" />);
    expect(container.querySelector("a")).toBeNull();
    expect(container.textContent).toBe("x y");
  });

  it("shortens a home path in inline code", () => {
    const { container } = render(<MarkdownBody content="edit `/Users/alice/git/x.ts` now" />);
    const code = container.querySelector("code");
    expect(code?.textContent).toBe("~/git/x.ts");
    expect(code?.getAttribute("title")).toBe("/Users/alice/git/x.ts");
  });

  it("labels a Cursor code citation fence with the file and lines", () => {
    const { container } = render(<MarkdownBody content={"```12:15:app/components/Todo.tsx\nconst a = 1;\n```"} />);
    const label = container.querySelector(".tl-md-fence__lang");
    expect(label?.textContent).toBe("Todo.tsx:12-15");
    expect(label?.getAttribute("title")).toBe("app/components/Todo.tsx:12-15");
  });
});

describe("MarkdownBody images", () => {
  it("shows a local screenshot as a file ref instead of a broken image", () => {
    const { container } = render(
      <MarkdownBody content={"![shot](/Users/alice/shot.png) ![b](file:///Users/alice/b.png) ![r](https://x.io/r.png)"} />,
    );
    expect([...container.querySelectorAll(".tl-file-ref")].map((el) => el.textContent)).toEqual(["shot.png", "b.png"]);
    expect([...container.querySelectorAll("img")].map((img) => img.getAttribute("src"))).toEqual(["https://x.io/r.png"]);
  });

  it("opens an image in a reply full screen, even inside a link, and Escape closes it", () => {
    const { container } = render(
      <MarkdownBody content={"Here: [![chart](https://x.io/c.png)](https://x.io/page)"} />,
    );
    const image = container.querySelector<HTMLImageElement>("img.tl-md-image")!;
    expect(container.querySelectorAll("a a")).toHaveLength(0);
    // fireEvent returns false when the handler prevented the default (the link).
    expect(fireEvent.click(image, { button: 0 })).toBe(false);
    const viewer = screen.getByTestId("image-lightbox");
    expect(viewer.querySelector("img")?.getAttribute("src")).toBe("https://x.io/c.png");
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByTestId("image-lightbox")).toBeNull();
  });

  it("leaves a modified click to the browser", () => {
    const { container } = render(<MarkdownBody content={"![c](https://x.io/c.png)"} />);
    fireEvent.click(container.querySelector("img.tl-md-image")!, { metaKey: true });
    expect(screen.queryByTestId("image-lightbox")).toBeNull();
  });

  it("uses FilePreviewSessionContext when clicking a file ref outside the session route", () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ detail: { code: "file_unavailable", message: "missing" } }), {
        status: 404,
        headers: { "content-type": "application/json" },
      }),
    );
    Object.assign(HTMLDialogElement.prototype, {
      showModal() { this.setAttribute("open", ""); },
      close() { this.removeAttribute("open"); this.onclose?.(new Event("close")); },
    });
    const { container } = render(
      <FilePreviewSessionContext.Provider value="switcher-session-123">
        <MarkdownBody content="[plan.md](/Users/alice/Drop/plan.md)" />
      </FilePreviewSessionContext.Provider>,
    );
    fireEvent.click(container.querySelector(".tl-file-ref")!);
    expect(fetchSpy).toHaveBeenCalledTimes(1);
    const [input] = fetchSpy.mock.calls[0];
    const url = input instanceof Request ? input.url : String(input);
    expect(url).toContain("/timeline/sessions/switcher-session-123/preview-file");
    document.querySelector("dialog")?.remove();
    fetchSpy.mockRestore();
  });

  it("opens from the keyboard", () => {
    const { container } = render(<MarkdownBody content={"![c](https://x.io/c.png)"} />);
    fireEvent.keyDown(container.querySelector("img.tl-md-image")!, { key: "Enter" });
    expect(screen.getByTestId("image-lightbox")).toBeTruthy();
  });
});
