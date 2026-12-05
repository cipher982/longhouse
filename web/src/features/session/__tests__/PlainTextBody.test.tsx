import { render } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { splitPlainTextUrls } from "../../../shared/session/model/linkTargets";
import { PlainTextBody } from "../PlainTextBody";

describe("splitPlainTextUrls", () => {
  it("returns literal text untouched when no http(s) URL is present", () => {
    expect(splitPlainTextUrls("hello\nworld")).toEqual([{ kind: "text", text: "hello\nworld" }]);
    expect(splitPlainTextUrls("")).toEqual([]);
  });

  it("linkifies bare http and https URLs and trims trailing punctuation", () => {
    expect(splitPlainTextUrls("Check https://example.com/a, and http://localhost:3000/test.")).toEqual([
      { kind: "text", text: "Check " },
      { kind: "link", text: "https://example.com/a", href: "https://example.com/a" },
      { kind: "text", text: ", and " },
      { kind: "link", text: "http://localhost:3000/test", href: "http://localhost:3000/test" },
      { kind: "text", text: "." },
    ]);
  });

  it("preserves balanced parens inside URLs while stripping unmatched outer delimiters", () => {
    expect(splitPlainTextUrls("See (https://en.wikipedia.org/wiki/Foo_(bar)).")).toEqual([
      { kind: "text", text: "See (" },
      {
        kind: "link",
        text: "https://en.wikipedia.org/wiki/Foo_(bar)",
        href: "https://en.wikipedia.org/wiki/Foo_(bar)",
      },
      { kind: "text", text: ")." },
    ]);

    expect(splitPlainTextUrls("[docs](https://example.com/guide) and [https://example.com/x].")).toEqual([
      { kind: "text", text: "[docs](" },
      { kind: "link", text: "https://example.com/guide", href: "https://example.com/guide" },
      { kind: "text", text: ") and [" },
      { kind: "link", text: "https://example.com/x", href: "https://example.com/x" },
      { kind: "text", text: "]." },
    ]);
  });

  it("ignores non-http schemes, malformed URLs, and word-glued schemes", () => {
    const text =
      "javascript:alert(1) data:text/html,hi file:///etc/passwd https:// http://... foohttps://example.com";
    expect(splitPlainTextUrls(text)).toEqual([{ kind: "text", text }]);
  });

  it("handles angle-bracketed, quoted, and backticked URLs cleanly", () => {
    expect(splitPlainTextUrls('<https://a.io> "https://b.io" `https://c.io`')).toEqual([
      { kind: "text", text: "<" },
      { kind: "link", text: "https://a.io", href: "https://a.io" },
      { kind: "text", text: '> "' },
      { kind: "link", text: "https://b.io", href: "https://b.io" },
      { kind: "text", text: '" `' },
      { kind: "link", text: "https://c.io", href: "https://c.io" },
      { kind: "text", text: "`" },
    ]);
  });
});

describe("PlainTextBody", () => {
  it("keeps pasted dividers, headings, lists, and HTML tags as literal plain text", () => {
    const pasted = [
      "The alert clears once the server restarts.",
      "===",
      "",
      "# Not a heading",
      "- not a bullet",
      "**not bold** <script>alert(1)</script>",
      "See https://david010.longhouse.ai/timeline/abc?x=1.",
    ].join("\n");

    const { container } = render(<PlainTextBody content={pasted} />);
    const plain = container.querySelector(".tl-msg__plain");
    expect(plain).not.toBeNull();
    expect(container.querySelector("h1, h2, ul, li, strong, script")).toBeNull();
    expect(plain?.textContent).toBe(pasted);

    const links = container.querySelectorAll("a");
    expect(links).toHaveLength(1);
    expect(links[0].getAttribute("href")).toBe("https://david010.longhouse.ai/timeline/abc?x=1");
    expect(links[0].getAttribute("target")).toBe("_blank");
    expect(links[0].getAttribute("rel")).toBe("noreferrer noopener");
  });
});
