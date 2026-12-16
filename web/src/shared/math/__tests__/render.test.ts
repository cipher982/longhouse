import { describe, expect, it } from "vitest";
import { renderMathBlockHtml, renderMathContent, renderMathInlineHtml } from "../render";

describe("renderMathContent", () => {
  it("renders the common inline model formula", () => {
    const html = renderMathContent(String.raw`\mathbb{E}[C_i(v)] = \lambda_i v + \alpha v^\beta`, false);
    expect(html).toContain("𝔼");
    expect(html).toContain(">λ<");
    expect(html).toContain("lm-v-bb");
    expect(html).toContain("lm-scripts");
    expect(html).toContain("lm-rel");
    expect(html).toContain("lm-bin");
    expect(html).not.toContain("\\mathbb");
  });

  it("escapes text everywhere and never emits raw HTML from TeX", () => {
    const html = renderMathContent(String.raw`\text{<img src=x onerror=alert(1)>}`, false);
    expect(html).toContain("&lt;img src=x onerror=alert(1)&gt;");
    expect(html).not.toContain("<img");
  });

  it("renders fractions, roots, delimiters, grids and limits structurally", () => {
    const html = renderMathContent(
      String.raw`\sum_{i=1}^{n} \frac{\sqrt{x}}{\left\lVert y \right\rVert} \begin{pmatrix} a & b \\ c & d \end{pmatrix}`,
      true,
    );
    expect(html).toContain("lm-limits");
    expect(html).toContain("lm-frac-disp");
    expect(html).toContain("lm-sqrt");
    expect(html).toContain("lm-delim-tall");
    expect(html).toContain("lm-grid-matrix");
    expect(html).toContain("grid-template-columns:repeat(2,max-content)");
  });

  it("keeps unknown commands visible as escaped source", () => {
    const html = renderMathContent(String.raw`\frobnicate{x}`, false);
    expect(html).toContain("lm-raw");
    expect(html).toContain("\\frobnicate");
    expect(html).toContain(">x<");
  });

  it("maps mathbb, mathcal and mathfrak letters", () => {
    expect(renderMathContent(String.raw`\mathbb{R}`, false)).toContain("ℝ");
    expect(renderMathContent(String.raw`\mathcal{L}`, false)).toContain("ℒ");
    expect(renderMathContent(String.raw`\mathfrak{g}`, false)).toContain("𝔤");
  });

  it("wraps inline and block HTML with the shared classes", () => {
    expect(renderMathInlineHtml("x", false)).toContain('<span class="lh-math"');
    expect(renderMathInlineHtml("x", true)).toContain('<span class="lh-math-block"');
    expect(renderMathBlockHtml("x")).toContain('<div class="lh-math-block"');
  });

  it("keeps sub- and superscripts together and survives malformed input", () => {
    const both = renderMathContent("x_i^2", false);
    expect(both).toContain("lm-scr-both");
    expect(both).toContain(">i<");
    expect(both).toContain(">2<");
    for (const source of ["{", "}", "\\\\", "\\frac", "\\sqrt", "\\left(", "^2", "\\begin{aligned} x"]) {
      expect(() => renderMathContent(source, true)).not.toThrow();
    }
  });
});
