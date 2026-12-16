import { readMathAt } from "./delimiters";

export interface MathSpec {
  tex: string;
  display: boolean;
}

interface MdastNode {
  type: string;
  value?: string;
  children?: MdastNode[];
  data?: {
    hName?: string;
    hProperties?: Record<string, unknown>;
  };
}

const PLACEHOLDER_START = "\uE000";
const PLACEHOLDER_END = "\uE001";
const PLACEHOLDER_RE = /\uE000(\d+)\uE001/g;

// Fenced code ends at a closing fence line of the same character and at least
// the opening length, or at the end of the message.
function fenceEnd(source: string, start: number): number | null {
  let p = start;
  let spaces = 0;
  while (spaces < 3 && source[p] === " ") {
    p++;
    spaces++;
  }
  const open = /^(`{3,}|~{3,})/.exec(source.slice(p, p + 64));
  if (!open) return null;
  const marker = open[1];
  let lineEnd = source.indexOf("\n", p);
  if (lineEnd < 0) lineEnd = source.length;
  if (marker[0] === "`" && source.slice(p + marker.length, lineEnd).includes("`")) return null;
  let pos = lineEnd < source.length ? lineEnd + 1 : source.length;
  while (pos < source.length) {
    let end = source.indexOf("\n", pos);
    if (end < 0) end = source.length;
    const close = /^ {0,3}(`{3,}|~{3,})\s*$/.exec(source.slice(pos, end));
    if (close && close[1][0] === marker[0] && close[1].length >= marker.length) return end;
    pos = end < source.length ? end + 1 : source.length;
  }
  return source.length;
}

function inlineCodeEnd(source: string, start: number): number | null {
  let n = 1;
  while (source[start + n] === "`") n++;
  let pos = start + n;
  while (pos < source.length) {
    const next = source.indexOf("`", pos);
    if (next < 0) return null;
    let length = 1;
    while (source[next + length] === "`") length++;
    if (length === n) return next + n;
    pos = next + length;
  }
  return null;
}

function cleanPrivateUse(value: string): string {
  return value.replace(/[\uE000\uE001]/g, "\uFFFD");
}

/**
 * Replaces math in markdown source with private-use placeholders before
 * markdown parsing. That keeps TeX's `_`, `*`, `[`, `|` and backslashes out of
 * the markdown parser's hands; remarkMath turns each placeholder back into a
 * math node after parsing.
 */
export function extractMath(markdown: string): { markdown: string; math: MathSpec[] } {
  if (!markdown.includes("\\") && !markdown.includes("$")) return { markdown, math: [] };
  const math: MathSpec[] = [];
  let out = "";
  let i = 0;
  let lineStart = true;
  const source = markdown;
  while (i < source.length) {
    const c = source[i];

    if (lineStart) {
      if (c === " ") {
        out += c;
        i++;
        continue;
      }
      const fenced = fenceEnd(source, i);
      if (fenced !== null) {
        out += cleanPrivateUse(source.slice(i, fenced));
        i = fenced;
        lineStart = false;
        continue;
      }
    }

    if (c === "`") {
      const end = inlineCodeEnd(source, i);
      if (end !== null) {
        out += cleanPrivateUse(source.slice(i, end));
        i = end;
        lineStart = false;
        continue;
      }
      out += c;
      i++;
      lineStart = false;
      continue;
    }

    if (c === "\\" || c === "$") {
      const found = readMathAt(source, i);
      if (found) {
        const index = math.push({ tex: found.tex, display: found.display }) - 1;
        out += `${PLACEHOLDER_START}${index}${PLACEHOLDER_END}`;
        i = found.end;
        lineStart = false;
        continue;
      }
      if (c === "\\" && i + 1 < source.length) {
        out += source[i] + source[i + 1];
        lineStart = source[i + 1] === "\n";
        i += 2;
        continue;
      }
      out += c;
      i++;
      lineStart = false;
      continue;
    }

    if (c === "\n") {
      out += c;
      i++;
      lineStart = true;
      continue;
    }

    const next = i + 1;
    let j = next;
    while (j < source.length) {
      const ch = source[j];
      if (ch === "\\" || ch === "$" || ch === "`" || ch === "\n") break;
      j++;
    }
    out += cleanPrivateUse(source.slice(i, j));
    i = j;
    lineStart = false;
  }
  return { markdown: out, math };
}

function mathNode(spec: MathSpec, block: boolean): MdastNode {
  if (block) {
    return {
      type: "mathDisplay",
      data: {
        hName: "div",
        hProperties: {
          className: "lh-math-block",
          "data-math-tex": spec.tex,
          "data-math-display": "true",
        },
      },
    };
  }
  if (spec.display) {
    return {
      type: "mathDisplay",
      data: {
        hName: "span",
        hProperties: {
          className: "lh-math-block",
          "data-math-tex": spec.tex,
          "data-math-display": "true",
        },
      },
    };
  }
  return {
    type: "mathInline",
    data: {
      hName: "span",
      hProperties: {
        className: "lh-math",
        "data-math-tex": spec.tex,
        "data-math-display": "false",
      },
    },
  };
}

function splitText(value: string, math: MathSpec[]): MdastNode[] {
  if (!value.includes(PLACEHOLDER_START)) return [{ type: "text", value }];
  const out: MdastNode[] = [];
  let last = 0;
  PLACEHOLDER_RE.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = PLACEHOLDER_RE.exec(value))) {
    if (match.index > last) out.push({ type: "text", value: value.slice(last, match.index) });
    const spec = math[Number(match[1])];
    out.push(spec ? mathNode(spec, false) : { type: "text", value: match[0] });
    last = match.index + match[0].length;
  }
  if (last < value.length) out.push({ type: "text", value: value.slice(last) });
  return out.length ? out : [{ type: "text", value }];
}

function transformChildren(parent: MdastNode, math: MathSpec[]): void {
  if (!parent.children) return;
  const next: MdastNode[] = [];
  for (const child of parent.children) {
    if (child.type === "text" && typeof child.value === "string") {
      next.push(...splitText(child.value, math));
      continue;
    }
    if (child.type === "code" || child.type === "inlineCode" || child.type === "html") {
      next.push(child);
      continue;
    }
    if (child.children) {
      transformChildren(child, math);
      if (child.type === "paragraph") {
        const kept = child.children.filter(
          (node) => !(node.type === "text" && (node.value ?? "").trim() === ""),
        );
        if (kept.length === 1 && kept[0].type === "mathDisplay" && kept[0].data) {
          kept[0].data = {
            ...kept[0].data,
            hName: "div",
          };
          next.push(kept[0]);
          continue;
        }
      }
    }
    next.push(child);
  }
  parent.children = next;
}

/** Turns the placeholders left by extractMath into span/div math elements. */
export function remarkMath(math: MathSpec[]) {
  return () => (tree: MdastNode) => {
    transformChildren(tree, math);
  };
}
