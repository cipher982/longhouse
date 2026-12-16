import { describe, expect, it } from "vitest";
import { inlineMarkdown, markdownToHtml } from "../markdown";

describe("iOS transcript math", () => {
  it("renders inline and display math", () => {
    const inline = inlineMarkdown(String.raw`Model \(\mathbb{E}[C_i(v)] = \lambda_i v + \alpha v^\beta\) holds.`);
    expect(inline).toContain('class="lh-math"');
    expect(inline).toContain("𝔼");
    expect(inline).not.toContain("\\mathbb");

    const block = markdownToHtml(String.raw`\[
\frac{a}{b} = \sum_{i=1}^{n} x_i
\]`);
    expect(block).toContain('<div class="lh-math-block"');
    expect(block).toContain("lm-frac-disp");
    expect(block).toContain("lm-limits");
  });

  it("leaves math in fenced code and inline code literal", () => {
    const fenced = markdownToHtml("```\n\\(x\\)\n```");
    expect(fenced).toBe("<pre><code>\\(x\\)</code></pre>");
    expect(inlineMarkdown("`$x$`")).toBe("<code>$x$</code>");
  });

  it("keeps pipes and stars inside math from splitting tables or styling", () => {
    const table = markdownToHtml("| Expr | Value |\n|---|---|\n| \\(|x|\\) | $a*b*c$ |");
    expect(table).toContain('class="lh-math"');
    expect(table).toContain(">|");
    expect(table).not.toContain("<em>");
    expect(table.match(/<td>/g)).toHaveLength(2);
  });

  it("does not treat escaped brackets or currency as math", () => {
    expect(inlineMarkdown(String.raw`\[x\](y)`)).toBe("[x](y)");
    expect(inlineMarkdown("Price $5 and $10 today.")).toBe("Price $5 and $10 today.");
  });

  it("leaves unclosed math literal while streaming", () => {
    expect(inlineMarkdown(String.raw`partial \(x^2`)).toBe("partial (x^2");
  });
});
