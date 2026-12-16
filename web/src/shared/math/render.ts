import { parseTex, type Align, type AtomKind, type MathNode, type SymNode, type Variant } from "./parse";

interface RenderCtx {
  display: boolean;
  variant?: Variant;
  small?: boolean;
}

interface Rendered {
  html: string;
  kind: AtomKind;
}

function escapeHtml(value: string): string {
  return value
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

// Unicode mathematical alphanumerics. Keeping the real glyphs means
// \mathbb{R}, \mathcal{L} and \mathfrak{g} stay vector text: they inherit the
// page color, never load a font file, and scale with the surrounding prose.
const BB_UPPER = Array.from("𝔸𝔹ℂ𝔻𝔼𝔽𝔾ℍ𝕀𝕁𝕂𝕃𝕄ℕ𝕆ℙℚℝ𝕊𝕋𝕌𝕍𝕎𝕏𝕐ℤ");
const BB_LOWER = Array.from("𝕒𝕓𝕔𝕕𝕖𝕗𝕘𝕙𝕚𝕛𝕜𝕝𝕞𝕟𝕠𝕡𝕢𝕣𝕤𝕥𝕦𝕧𝕨𝕩𝕪𝕫");
const BB_DIGITS = Array.from("𝟘𝟙𝟚𝟛𝟜𝟝𝟞𝟟𝟠𝟡");
const CAL_UPPER = Array.from("𝒜ℬ𝒞𝒟ℰℱ𝒢ℋℐ𝒥𝒦ℒℳ𝒩𝒪𝒫𝒬ℛ𝒮𝒯𝒰𝒱𝒲𝒳𝒴𝒵");
const CAL_LOWER = Array.from("𝒶𝒷𝒸𝒹ℯ𝒻ℊ𝒽𝒾𝒿𝓀𝓁𝓂𝓃ℴ𝓅𝓆𝓇𝓈𝓉𝓊𝓋𝓌𝓍𝓎𝓏");
const FRAK_UPPER = Array.from("𝔄𝔅ℭ𝔇𝔈𝔉𝔊ℌℑ𝔍𝔎𝔏𝔐𝔑𝔒𝔓𝔔ℜ𝔖𝔗𝔘𝔙𝔚𝔛𝔜ℨ");
const FRAK_LOWER = Array.from("𝔞𝔟𝔠𝔡𝔢𝔣𝔤𝔥𝔦𝔧𝔨𝔩𝔪𝔫𝔬𝔭𝔮𝔯𝔰𝔱𝔲𝔳𝔴𝔵𝔶𝔷");

function styledChar(c: string, variant: Variant): string {
  const code = c.charCodeAt(0);
  if (variant === "bb") {
    if (code >= 65 && code <= 90) return BB_UPPER[code - 65] ?? c;
    if (code >= 97 && code <= 122) return BB_LOWER[code - 97] ?? c;
    if (code >= 48 && code <= 57) return BB_DIGITS[code - 48] ?? c;
  } else if (variant === "cal") {
    if (code >= 65 && code <= 90) return CAL_UPPER[code - 65] ?? c;
    if (code >= 97 && code <= 122) return CAL_LOWER[code - 97] ?? c;
  } else if (variant === "frak") {
    if (code >= 65 && code <= 90) return FRAK_UPPER[code - 65] ?? c;
    if (code >= 97 && code <= 122) return FRAK_LOWER[code - 97] ?? c;
  }
  return c;
}

function styledText(text: string, variant: Variant | undefined): string {
  if (variant !== "bb" && variant !== "cal" && variant !== "frak") return text;
  return Array.from(text, (c) => styledChar(c, variant)).join("");
}

const DELIMITER_MASK: Record<string, string> = {
  "(": "paren-l",
  ")": "paren-r",
  "[": "bracket-l",
  "]": "bracket-r",
  "{": "brace-l",
  "}": "brace-r",
  "|": "bar",
  "‖": "dbar",
  "⟨": "angle-l",
  "⟩": "angle-r",
  "⌊": "floor-l",
  "⌋": "floor-r",
  "⌈": "ceil-l",
  "⌉": "ceil-r",
  "/": "slash",
  "\\": "backslash",
};

const DELIMITER_GLYPH: Record<string, string> = {
  "(": "(",
  ")": ")",
  "[": "[",
  "]": "]",
  "{": "{",
  "}": "}",
  "|": "|",
  "‖": "‖",
  "⟨": "⟨",
  "⟩": "⟩",
  "⌊": "⌊",
  "⌋": "⌋",
  "⌈": "⌈",
  "⌉": "⌉",
  "⟦": "⟦",
  "⟧": "⟧",
  "/": "/",
  "\\": "\\",
  "↑": "↑",
  "↓": "↓",
  "↕": "↕",
  "⇑": "⇑",
  "⇓": "⇓",
  "⇕": "⇕",
};

function stackedLimits(node: Extract<MathNode, { type: "scripts" }>, ctx: RenderCtx): boolean {
  if (node.limits !== undefined) return node.limits;
  if (!ctx.display) return false;
  return node.base.type === "sym" && node.base.kind === "op" && node.base.limitsDefault === true;
}

function estimateHeight(node: MathNode, ctx: RenderCtx): number {
  switch (node.type) {
    case "row":
      return Math.max(1, ...node.items.map((item) => estimateHeight(item, ctx)));
    case "sym":
      if (node.bigop) return ctx.display ? 1.95 : 1.35;
      return 1;
    case "frac": {
      const display = node.display ?? ctx.display;
      return display ? 2.35 : 1.75;
    }
    case "binom":
      return 1.9;
    case "sqrt":
      return estimateHeight(node.body, ctx) + 0.35;
    case "scripts": {
      if (stackedLimits(node, ctx)) {
        return (
          estimateHeight(node.base, ctx) +
          (node.sup ? 0.8 : 0) +
          (node.sub ? 0.8 : 0)
        );
      }
      const base = estimateHeight(node.base, ctx);
      return Math.max(1.25, base + 0.35);
    }
    case "limits":
      return estimateHeight(node.base, ctx) + (node.over ? 0.85 : 0) + (node.under ? 0.85 : 0);
    case "style":
      return estimateHeight(node.body, { ...ctx, variant: node.variant });
    case "styleSize":
      return estimateHeight(node.body, { ...ctx, display: node.display });
    case "delim":
      return estimateHeight(node.body, ctx) + 0.15;
    case "grid": {
      let total = 0.25;
      for (const row of node.rows) {
        const cellHeight = Math.max(1, ...row.map((cell) => estimateHeight(cell, { ...ctx, display: false })));
        total += cellHeight + 0.2;
      }
      return node.small ? total * 0.8 : total;
    }
    case "accent":
      return estimateHeight(node.body, ctx) + 0.3;
    case "line":
      return estimateHeight(node.body, ctx) + 0.15;
    case "brace":
      return estimateHeight(node.body, ctx) + (node.label ? 0.85 : 0.4);
    case "boxed":
    case "color":
    case "cancel":
    case "phantom":
      return estimateHeight(node.body, ctx) + 0.1;
    case "text":
      return 1.1;
    default:
      return 1;
  }
}

function delimiterMask(char: string): string | undefined {
  return Object.hasOwn(DELIMITER_MASK, char) ? DELIMITER_MASK[char] : undefined;
}

function delimiterGlyph(char: string): string {
  return Object.hasOwn(DELIMITER_GLYPH, char) ? DELIMITER_GLYPH[char] : char;
}

function delimiterHtml(char: string, height: number, forceTall: boolean): string {
  if (!char) return "";
  const key = delimiterMask(char);
  if (key && (forceTall || height > 1.55)) {
    const clamp = Math.max(1.15, Math.min(14, height));
    return `<span class="lm-delim-tall lm-d-${key}" style="height:${clamp.toFixed(2)}em" aria-hidden="true"></span>`;
  }
  const glyph = delimiterGlyph(char);
  return `<span class="lm-delim-glyph" aria-hidden="true">${escapeHtml(glyph)}</span>`;
}

function delimitedHtml(open: string, close: string, bodyHtml: string, height: number): string {
  if (!open && !close) return bodyHtml;
  const hasMask = (open !== "" && delimiterMask(open) !== undefined) || (close !== "" && delimiterMask(close) !== undefined);
  const tall = height > 1.55 && hasMask;
  if (tall) {
    return (
      `<span class="lm-n lm-delimited lm-delimited-tall">` +
      delimiterHtml(open, height, true) +
      `<span class="lm-delim-body">${bodyHtml}</span>` +
      delimiterHtml(close, height, true) +
      `</span>`
    );
  }
  return (
    `<span class="lm-n lm-delimited">` +
    delimiterHtml(open, height, false) +
    `<span class="lm-delim-body">${bodyHtml}</span>` +
    delimiterHtml(close, height, false) +
    `</span>`
  );
}

function gridAligns(node: Extract<MathNode, { type: "grid" }>): Align[] {
  const cols = Math.max(1, node.aligns.length, ...node.rows.map((row) => row.length));
  return Array.from({ length: cols }, (_, i) => node.aligns[i] ?? "c");
}

function renderGrid(node: Extract<MathNode, { type: "grid" }>, ctx: RenderCtx): Rendered {
  const cols = Math.max(1, node.aligns.length, ...node.rows.map((row) => row.length));
  const aligns = gridAligns(node);
  const cellDisplay = node.mode === "align" || node.mode === "cases" ? ctx.display : false;
  const cellCtx: RenderCtx = { display: cellDisplay, variant: ctx.variant };
  const cells: string[] = [];
  for (const row of node.rows) {
    for (let c = 0; c < cols; c++) {
      const cell = row[c] ?? ({ type: "row", items: [] } as MathNode);
      const rendered = renderNode(cell, cellCtx);
      const align = aligns[c];
      const alignClass = align === "l" ? "lm-al-l" : align === "r" ? "lm-al-r" : "lm-al-c";
      const pairGap = node.mode === "align" && align === "l" && c < cols - 1 ? " lm-colgap" : "";
      cells.push(`<span class="lm-cell ${alignClass}${pairGap}">${rendered.html}</span>`);
    }
  }
  const classes = ["lm-n", "lm-grid", `lm-grid-${node.mode}`];
  if (node.small) classes.push("lm-grid-small");
  const html = `<span class="${classes.join(" ")}" style="grid-template-columns:repeat(${cols},max-content)">${cells.join("")}</span>`;
  const [open, close] = node.delimiters;
  if (!open && !close) return { html, kind: "ord" };
  const height = estimateHeight(node, ctx);
  return { html: delimitedHtml(open, close, html, height), kind: "ord" };
}

function autoGrid(items: MathNode[], ctx: RenderCtx): Rendered | null {
  if (!items.some((item) => item.type === "break" || item.type === "align")) return null;
  const rows: MathNode[][] = [];
  let row: MathNode[] = [];
  let cell: MathNode[] = [];
  for (const item of items) {
    if (item.type === "align") {
      row.push({ type: "row", items: cell });
      cell = [];
    } else if (item.type === "break") {
      row.push({ type: "row", items: cell });
      cell = [];
      rows.push(row);
      row = [];
    } else {
      cell.push(item);
    }
  }
  if (cell.length || row.length === 0) row.push({ type: "row", items: cell });
  rows.push(row);
  const columns = Math.max(1, ...rows.map((r) => r.length));
  const aligns: Align[] =
    columns === 1 ? ["c"] : Array.from({ length: columns }, (_, i) => (i % 2 === 0 ? "r" : "l"));
  const grid: MathNode = {
    type: "grid",
    rows,
    aligns,
    mode: "align",
    delimiters: ["", ""],
  };
  return renderNode(grid, ctx);
}

function renderRow(node: Extract<MathNode, { type: "row" }>, ctx: RenderCtx): Rendered {
  const grid = autoGrid(node.items, ctx);
  if (grid) return grid;
  const out: string[] = [];
  let prev: AtomKind | null = null;
  for (const item of node.items) {
    if (item.type === "break" || item.type === "align") continue;
    const rendered = renderNode(item, ctx);
    let kind = rendered.kind;
    if (
      kind === "bin" &&
      (prev === null || prev === "bin" || prev === "rel" || prev === "open" || prev === "punct" || prev === "op" || prev === "inner")
    ) {
      kind = "ord";
    }
    const spacingClass =
      kind === "bin"
        ? " lm-bin"
        : kind === "rel"
          ? " lm-rel"
          : kind === "punct"
            ? " lm-punct"
            : kind === "op"
              ? " lm-op"
              : kind === "inner"
                ? " lm-inner"
                : "";
    out.push(`<span class="lm-atom${spacingClass}">${rendered.html}</span>`);
    if (!ctx.display && (kind === "bin" || kind === "rel")) out.push("<wbr>");
    prev = kind;
  }
  return { html: out.join(""), kind: "ord" };
}

function renderSym(node: SymNode, ctx: RenderCtx): Rendered {
  const effectiveVariant = node.variant ?? ctx.variant;
  const mapped = styledText(node.text, effectiveVariant);
  let italic = node.italic === true;
  if (effectiveVariant === "rm" || effectiveVariant === "bf" || effectiveVariant === "sf" || effectiveVariant === "tt") italic = false;
  if (effectiveVariant === "bb" || effectiveVariant === "cal" || effectiveVariant === "frak") italic = false;
  if (effectiveVariant === "it" || effectiveVariant === "bfit") italic = node.italic === true || !node.variant;
  const classes = ["lm-n", "lm-sym", `lm-k-${node.kind}`];
  if (italic) classes.push("lm-it");
  if (effectiveVariant) classes.push(`lm-v-${effectiveVariant}`);
  if (node.bigop) {
    classes.push("lm-bigop");
    classes.push(ctx.display ? "lm-big-disp" : "lm-big-text");
  }
  if (node.func) classes.push("lm-func");
  if (node.size) classes.push(`lm-size-${node.size}`);
  const text = escapeHtml(mapped).replace(/\r?\n/g, " ");
  return { html: `<span class="${classes.join(" ")}">${text}</span>`, kind: node.kind };
}

function renderScripts(node: Extract<MathNode, { type: "scripts" }>, ctx: RenderCtx): Rendered {
  if (stackedLimits(node, ctx)) {
    const base = renderNode(node.base, ctx);
    const over = node.sup ? renderNode(node.sup, { ...ctx, display: false }) : null;
    const under = node.sub ? renderNode(node.sub, { ...ctx, display: false }) : null;
    return {
      html:
        `<span class="lm-n lm-limits">` +
        (over ? `<span class="lm-lim-over">${over.html}</span>` : "") +
        `<span class="lm-lim-base">${base.html}</span>` +
        (under ? `<span class="lm-lim-under">${under.html}</span>` : "") +
        `</span>`,
      kind: "op",
    };
  }
  const base = renderNode(node.base, ctx);
  const sup = node.sup ? renderNode(node.sup, { ...ctx, display: false }) : null;
  const sub = node.sub ? renderNode(node.sub, { ...ctx, display: false }) : null;
  const both = sup !== null && sub !== null;
  let scriptClass: string;
  let scripts: string;
  if (both) {
    scriptClass = "lm-scr lm-scr-both";
    scripts =
      `<span class="lm-scr-sup">${sup.html}</span>` + `<span class="lm-scr-sub">${sub.html}</span>`;
  } else if (sup) {
    scriptClass = "lm-scr lm-scr-sup";
    scripts = sup.html;
  } else {
    scriptClass = "lm-scr lm-scr-sub";
    scripts = sub?.html ?? "";
  }
  return {
    html:
      `<span class="lm-n lm-scripts">` +
      `<span class="lm-scripts-base">${base.html}</span>` +
      `<span class="${scriptClass}">${scripts}</span>` +
      `</span>`,
    kind: base.kind === "op" ? "op" : "ord",
  };
}

function renderNode(node: MathNode, ctx: RenderCtx): Rendered {
  switch (node.type) {
    case "row":
      return renderRow(node, ctx);
    case "sym":
      return renderSym(node, ctx);
    case "space":
      return { html: `<span class="lm-space" style="margin-right:${node.width.toFixed(4)}em"></span>`, kind: "ord" };
    case "text": {
      const variantClass = node.variant ? ` lm-v-${node.variant}` : "";
      return { html: `<span class="lm-n lm-text${variantClass}">${escapeHtml(node.text)}</span>`, kind: "ord" };
    }
    case "frac": {
      const display = node.display ?? ctx.display;
      const num = renderNode(node.num, { ...ctx, display: false });
      const den = renderNode(node.den, { ...ctx, display: false });
      return {
        html:
          `<span class="lm-n lm-frac ${display ? "lm-frac-disp" : "lm-frac-inline"}">` +
          `<span class="lm-num">${num.html}</span><span class="lm-den">${den.html}</span>` +
          `</span>`,
        kind: "ord",
      };
    }
    case "binom": {
      const top = renderNode(node.top, { ...ctx, display: false });
      const bottom = renderNode(node.bottom, { ...ctx, display: false });
      const inner =
        `<span class="lm-n lm-binom">` +
        `<span class="lm-num">${top.html}</span><span class="lm-den">${bottom.html}</span>` +
        `</span>`;
      return { html: delimitedHtml("(", ")", inner, 1.9), kind: "ord" };
    }
    case "sqrt": {
      const body = renderNode(node.body, ctx);
      const index = node.index ? renderNode(node.index, { ...ctx, display: false }) : null;
      return {
        html:
          `<span class="lm-n lm-sqrt${index ? " lm-sqrt-indexed" : ""}">` +
          (index ? `<span class="lm-sqrt-index">${index.html}</span>` : "") +
          `<span class="lm-sqrt-body">${body.html}</span>` +
          `</span>`,
        kind: "ord",
      };
    }
    case "scripts":
      return renderScripts(node, ctx);
    case "limits": {
      const base = renderNode(node.base, ctx);
      const over = node.over ? renderNode(node.over, { ...ctx, display: false }) : null;
      const under = node.under ? renderNode(node.under, { ...ctx, display: false }) : null;
      return {
        html:
          `<span class="lm-n lm-limits">` +
          (over ? `<span class="lm-lim-over">${over.html}</span>` : "") +
          `<span class="lm-lim-base">${base.html}</span>` +
          (under ? `<span class="lm-lim-under">${under.html}</span>` : "") +
          `</span>`,
        kind: "ord",
      };
    }
    case "style": {
      const body = renderNode(node.body, { ...ctx, variant: node.variant });
      return { html: `<span class="lm-n lm-grp lm-v-${node.variant}">${body.html}</span>`, kind: "ord" };
    }
    case "styleSize": {
      const body = renderNode(node.body, { ...ctx, display: node.display, small: node.small || ctx.small });
      return { html: `<span class="lm-n lm-style${node.small ? " lm-small" : ""}">${body.html}</span>`, kind: "ord" };
    }
    case "accent": {
      const body = renderNode(node.body, ctx);
      return {
        html:
          `<span class="lm-n lm-acc${node.wide ? " lm-acc-wide" : ""}">` +
          `<span class="lm-acc-base">${body.html}</span>` +
          `<span class="lm-acc-mark" aria-hidden="true">${escapeHtml(node.mark)}</span>` +
          `</span>`,
        kind: "ord",
      };
    }
    case "line": {
      const body = renderNode(node.body, ctx);
      return {
        html: `<span class="lm-n lm-line lm-line-${node.side}"><span>${body.html}</span></span>`,
        kind: "ord",
      };
    }
    case "brace": {
      const body = renderNode(node.body, ctx);
      const label = node.label ? renderNode(node.label, { ...ctx, display: false }) : null;
      const labelHtml = label ? `<span class="lm-brace-label">${label.html}</span>` : "";
      const line = `<span class="lm-brace-mark" aria-hidden="true"></span>`;
      const inner =
        node.side === "over"
          ? labelHtml + line + `<span class="lm-brace-body">${body.html}</span>`
          : `<span class="lm-brace-body">${body.html}</span>` + line + labelHtml;
      return { html: `<span class="lm-n lm-brace lm-brace-${node.side}">${inner}</span>`, kind: "ord" };
    }
    case "delim": {
      const body = renderNode(node.body, ctx);
      const height = estimateHeight(node.body, ctx);
      return { html: delimitedHtml(node.open, node.close, body.html, height), kind: "ord" };
    }
    case "grid":
      return renderGrid(node, ctx);
    case "phantom": {
      const body = renderNode(node.body, ctx);
      return { html: `<span class="lm-n lm-phantom">${body.html}</span>`, kind: "ord" };
    }
    case "boxed": {
      const body = renderNode(node.body, ctx);
      return { html: `<span class="lm-n lm-boxed">${body.html}</span>`, kind: "ord" };
    }
    case "color": {
      const body = renderNode(node.body, ctx);
      return { html: `<span class="lm-n" style="color:${escapeHtml(node.color)}">${body.html}</span>`, kind: "ord" };
    }
    case "cancel": {
      const body = renderNode(node.body, ctx);
      const style = node.style ? ` lm-cancel-${node.style}` : "";
      return { html: `<span class="lm-n lm-cancel${style}">${body.html}</span>`, kind: "ord" };
    }
    case "raw":
      return { html: `<span class="lm-n lm-raw">${escapeHtml(node.text)}</span>`, kind: "ord" };
    case "break":
    case "align":
      return { html: "", kind: "ord" };
  }
}

const htmlCache = new Map<string, string>();
const MAX_CACHE = 1024;

/** Renders one TeX expression to the inner `.lm` element HTML. */
export function renderMathContent(tex: string, display: boolean): string {
  const key = `${display ? "D" : "I"}${tex}`;
  const cached = htmlCache.get(key);
  if (cached !== undefined) {
    htmlCache.delete(key);
    htmlCache.set(key, cached);
    return cached;
  }
  const tree = parseTex(tex);
  const ctx: RenderCtx = { display };
  const rendered = renderNode(tree, ctx);
  const html = `<span class="lm${display ? " lm-disp" : ""}">${rendered.html}</span>`;
  if (htmlCache.size >= MAX_CACHE) {
    const oldest = htmlCache.keys().next().value;
    if (oldest !== undefined) htmlCache.delete(oldest);
  }
  htmlCache.set(key, html);
  return html;
}

/** Full wrapper for inline markdown. Display math still uses a span so it is valid inside a paragraph. */
export function renderMathInlineHtml(tex: string, display: boolean): string {
  const cls = display ? "lh-math-block" : "lh-math";
  return `<span class="${cls}">${renderMathContent(tex, display)}</span>`;
}

/** Full block wrapper for display math that owns its line. */
export function renderMathBlockHtml(tex: string): string {
  return `<div class="lh-math-block">${renderMathContent(tex, true)}</div>`;
}
