import { describe, expect, it } from "vitest";
import {
  classifyLinkTarget,
  codeSpanWebUrl,
  parseCodeCitation,
  parseFileTarget,
  shortenHome,
  shortenHomeCodePath,
} from "../linkTargets";

describe("parseFileTarget", () => {
  it("reads file URLs, absolute, relative and Windows paths with line ranges", () => {
    expect(parseFileTarget("file:///Users/a/x.py#L5-L9")).toEqual({ path: "/Users/a/x.py", lines: "5-9" });
    expect(parseFileTarget("file://localhost/tmp/my%20file.md")).toEqual({ path: "/tmp/my file.md", lines: null });
    expect(parseFileTarget("/repo/app.py:12:3")).toEqual({ path: "/repo/app.py", lines: "12" });
    expect(parseFileTarget("src/a.ts:10-20")).toEqual({ path: "src/a.ts", lines: "10-20" });
    expect(parseFileTarget("src/a.ts#L7")).toEqual({ path: "src/a.ts", lines: "7" });
    expect(parseFileTarget("C:\\repo\\a.ts")).toEqual({ path: "C:\\repo\\a.ts", lines: null });
  });

  it("rejects anchors and other schemes", () => {
    for (const raw of ["#top", "javascript:alert(1)", "app://x", "data:text/html,x", "", "file:///"]) {
      expect(parseFileTarget(raw)).toBeNull();
    }
  });
});

describe("classifyLinkTarget", () => {
  it("keeps web and mail links", () => {
    expect(classifyLinkTarget("https://x.io", "x")).toEqual({ kind: "web", href: "https://x.io" });
    expect(classifyLinkTarget("mailto:a@b.c", "mail")).toEqual({ kind: "web", href: "mailto:a@b.c" });
  });

  it("names an absolute file by its basename and keeps a descriptive label", () => {
    expect(classifyLinkTarget("file:///home/a/r/notes.md", "file:///home/a/r/notes.md")).toEqual({
      kind: "file",
      display: "notes.md",
      title: "~/r/notes.md",
    });
    expect(classifyLinkTarget("/home/a/r/notes.md#L4", "the plan")).toEqual({
      kind: "file",
      display: "the plan:4",
      title: "~/r/notes.md:4",
    });
  });
});

describe("codeSpanWebUrl", () => {
  it("returns the URL when a code span is one http(s) URL and nothing else", () => {
    expect(codeSpanWebUrl("https://my-self-driving-g-wagon.drose.io/")).toBe("https://my-self-driving-g-wagon.drose.io/");
    expect(codeSpanWebUrl("  http://x.io/a?b=1#c ")).toBe("http://x.io/a?b=1#c");
    expect(codeSpanWebUrl("HTTPS://X.IO")).toBe("HTTPS://X.IO");
  });

  it("leaves other code spans alone", () => {
    expect(codeSpanWebUrl("curl https://x.io")).toBeNull();
    expect(codeSpanWebUrl("https://x.io and more")).toBeNull();
    expect(codeSpanWebUrl("ftp://x.io/a")).toBeNull();
    expect(codeSpanWebUrl("javascript:alert(1)")).toBeNull();
    expect(codeSpanWebUrl("mailto:a@x.io")).toBeNull();
    expect(codeSpanWebUrl("file:///Users/a/x")).toBeNull();
    expect(codeSpanWebUrl("https://")).toBeNull();
    expect(codeSpanWebUrl('https://x.io/"onmouseover=1')).toBeNull();
    expect(codeSpanWebUrl("")).toBeNull();
  });
});

describe("helpers", () => {
  it("shortens only a whole home path and preserves /Users/Shared", () => {
    expect(shortenHomeCodePath("/Users/a/git/x")).toBe("~/git/x");
    expect(shortenHomeCodePath("/Users/Shared/x")).toBeNull();
    expect(shortenHome("/Users/Shared/x")).toBe("/Users/Shared/x");
    expect(shortenHome("/Users/shared/x")).toBe("/Users/shared/x");
    expect(shortenHomeCodePath("/opt/x")).toBeNull();
    expect(shortenHomeCodePath("ls /Users/a")).toBeNull();
  });

  it("parses Cursor code citations", () => {
    expect(parseCodeCitation("3:3:src/a.ts")).toEqual({ path: "src/a.ts", display: "a.ts:3", title: "src/a.ts:3" });
    expect(parseCodeCitation("typescript")).toBeNull();
  });
});

describe("stripMarkdown links", () => {
  it("shows a file link's short name and keeps parens in URLs", async () => {
    const { stripMarkdown } = await import("../thoughtProse");
    expect(stripMarkdown("see [/Users/a/.gemini/brain/x/plan.md](file:///Users/a/.gemini/brain/x/plan.md)")).toBe("see plan.md");
    expect(stripMarkdown("[Foo](https://en.wikipedia.org/wiki/Foo_(bar)) done")).toBe("Foo done");
    expect(stripMarkdown("<file:///Users/a/r/notes.md>")).toBe("notes.md");
  });
});
