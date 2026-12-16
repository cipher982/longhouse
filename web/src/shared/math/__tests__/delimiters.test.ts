import { describe, expect, it } from "vitest";
import { readMathAt } from "../delimiters";
import { extractMath } from "../markdownMath";

describe("readMathAt", () => {
  it("reads inline and display TeX delimiters", () => {
    expect(readMathAt(String.raw`\(x^2\) after`, 0)).toEqual({ end: 7, tex: "x^2", display: false });
    expect(readMathAt(String.raw`before \[ a = b \] after`, 7)).toEqual({
      end: 18,
      tex: " a = b ",
      display: true,
    });
    expect(readMathAt("$x+y$ rest", 0)).toEqual({ end: 5, tex: "x+y", display: false });
    expect(readMathAt("$$\\frac{a}{b}$$", 0)).toEqual({ end: 15, tex: "\\frac{a}{b}", display: true });
  });

  it("keeps escaped brackets, currency and escaped dollars as prose", () => {
    const link = String.raw`\[x\](y)`;
    expect(readMathAt(link, 0)).toBeNull();
    expect(readMathAt("Price $5 and $10 today", 6)).toBeNull();
    expect(readMathAt("$5 and $10; math $x+y$", 6)).toBeNull();
    expect(readMathAt("$5 and $10; math $x+y$", 17)).toEqual({ end: 22, tex: "x+y", display: false });
    expect(readMathAt(String.raw`\$x\$`, 0)).toBeNull();
  });

  it("reads display environments including nested ones", () => {
    const source = String.raw`\begin{aligned} a &= \begin{pmatrix} 1 \\ 2 \end{pmatrix} \\ b &= c \end{aligned}`;
    const match = readMathAt(source, 0);
    expect(match?.display).toBe(true);
    expect(match?.end).toBe(source.length);
  });

  it("leaves an unclosed delimiter as text", () => {
    expect(readMathAt(String.raw`\(\frac{a}{b}`, 0)).toBeNull();
    expect(readMathAt("$$ x + y", 0)).toBeNull();
    expect(readMathAt(String.raw`\begin{aligned} a &= b`, 0)).toBeNull();
  });
});

describe("extractMath", () => {
  it("protects math from markdown emphasis, links and table pipes", () => {
    const md = "Use \\(a_i * b_i\\) in [the table](https://x.io) and | $|x|$ | y |";
    const { markdown, math } = extractMath(md);
    expect(math).toEqual([
      { tex: "a_i * b_i", display: false },
      { tex: "|x|", display: false },
    ]);
    expect(markdown).toBe("Use \uE0000\uE001 in [the table](https://x.io) and | \uE0001\uE001 | y |");
    expect(markdown).not.toContain("a_i");
  });

  it("does not touch math inside fenced or inline code", () => {
    const md = "```\n\\(x\\)\n```\n\n`$y$` and \u0024z\u0024";
    const { markdown, math } = extractMath(md);
    expect(math).toEqual([{ tex: "z", display: false }]);
    expect(markdown).toContain("\\(x\\)");
    expect(markdown).toContain("`$y$`");
  });

  it("handles display math across lines", () => {
    const md = "Before\n\\[\n\\frac{a}{b}\n\\]\nAfter";
    const { markdown, math } = extractMath(md);
    expect(math).toEqual([{ tex: "\n\\frac{a}{b}\n", display: true }]);
    expect(markdown).toBe("Before\n\uE0000\uE001\nAfter");
  });

  it("leaves content without math untouched", () => {
    const md = "Plain prose with prices $5 and $10.";
    expect(extractMath(md)).toEqual({ markdown: md, math: [] });
  });
});
