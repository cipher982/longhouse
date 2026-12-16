// Finds LaTeX math in markdown source. Both renderers use this scanner so a
// delimiter means the same thing on web and in the iOS transcript document.

export interface MathMatch {
  /** Index just past the closing delimiter. */
  end: number;
  /** The TeX source between the delimiters. */
  tex: string;
  display: boolean;
}

// A bound on how far one expression can scan, so a stray opener in a huge
// message never turns the scan quadratic.
const MAX_MATH_LENGTH = 20_000;

const ENVIRONMENT = /^\\(begin|end)\{([A-Za-z][A-Za-z0-9*]*)\}/;

interface CommandScan {
  end: number;
  tex: string;
}

/** Finds the end of `\(...\)` or `\[...\]`; a backslash skips the next char so `\\)` stays open. */
function findDelimitedClose(
  source: string,
  from: number,
  close: string,
  limit: number,
): number {
  for (let i = from; i < limit - 1; i++) {
    if (source[i] !== "\\") continue;
    if (source[i + 1] === close) return i;
    i++;
  }
  return -1;
}

/** A `\begin{name}...\end{name}` block, including the command that opened it. */
function scanEnvironment(source: string, start: number): CommandScan | null {
  const open = ENVIRONMENT.exec(source.slice(start, start + 96));
  if (!open || open[1] !== "begin") return null;
  const name = open[2];
  let depth = 1;
  const pattern = /\\(begin|end)\{([A-Za-z][A-Za-z0-9*]*)\}/g;
  pattern.lastIndex = start + open[0].length;
  let match: RegExpExecArray | null;
  while ((match = pattern.exec(source))) {
    if (match.index > start + MAX_MATH_LENGTH) return null;
    if (match[1] === "begin") {
      if (match[2] === name) depth++;
    } else if (match[2] === name) {
      depth--;
      if (depth === 0) {
        const end = match.index + match[0].length;
        return { end, tex: source.slice(start, end) };
      }
    }
  }
  return null;
}

function scanDollarDouble(source: string, start: number, limit: number): MathMatch | null {
  // `$$$` is not a display opener.
  if (source[start + 2] === "$") return null;
  for (let i = start + 2; i < limit - 1; i++) {
    const c = source[i];
    if (c === "\\") {
      i++;
      continue;
    }
    if (c === "$" && source[i + 1] === "$") {
      const tex = source.slice(start + 2, i);
      if (!tex.trim()) return null;
      return { end: i + 2, tex, display: true };
    }
  }
  return null;
}

function scanDollarSingle(source: string, start: number, limit: number): MathMatch | null {
  const next = source[start + 1];
  if (next === undefined || next === "$" || /\s/.test(next)) return null;
  for (let i = start + 1; i < limit; i++) {
    const c = source[i];
    if (c === "\n") return null;
    if (c === "\\") {
      if (i + 1 < limit && source[i + 1] !== "\n") i++;
      continue;
    }
    if (c !== "$") continue;
    const before = source[i - 1];
    const after = source[i + 1];
    // Pandoc's inline-math rule: no space before the closer and no digit after
    // it. A dollar that fails those checks is a currency mark, not a closer:
    // abandon this opener so the scanner can try again from that dollar.
    if (!before || /\s/.test(before) || after === "$" || (after !== undefined && /\d/.test(after))) return null;
    const tex = source.slice(start + 1, i);
    if (!tex.trim()) return null;
    return { end: i + 1, tex, display: false };
  }
  return null;
}

// Escaped markdown brackets look identical to TeX display delimiters:
// `\[x\](y)` is a link with escaped brackets, not a formula. A display
// delimiter at the start of a line, or one whose contents look like TeX, is
// math; the rest stays markdown.
function bracketIsMath(source: string, start: number, tex: string, after: string | undefined): boolean {
  if (after === "(" || after === "[") return false;
  if (start === 0 || source[start - 1] === "\n") return true;
  if (tex.includes("\n")) return true;
  return /[\\^_=+\-*/<>|{}]/.test(tex) || /\d/.test(tex);
}

/**
 * Reads a math expression starting at `start`, or null when the delimiter at
 * `start` does not open one. `\(...\)` and `$...$` are inline; `\[...\]`,
 * `$$...$$` and display environments are displayed.
 */
export function readMathAt(source: string, start: number): MathMatch | null {
  const limit = Math.min(source.length, start + MAX_MATH_LENGTH);
  const c = source[start];
  if (c === "\\") {
    const next = source[start + 1];
    if (next === "(") {
      const close = findDelimitedClose(source, start + 2, ")", limit);
      if (close < 0) return null;
      const tex = source.slice(start + 2, close);
      if (!tex.trim()) return null;
      return { end: close + 2, tex, display: false };
    }
    if (next === "[") {
      const close = findDelimitedClose(source, start + 2, "]", limit);
      if (close < 0) return null;
      const tex = source.slice(start + 2, close);
      if (!tex.trim()) return null;
      const after = source[close + 2];
      if (!bracketIsMath(source, start, tex, after)) return null;
      return { end: close + 2, tex, display: true };
    }
    if (source.startsWith("\\begin{", start)) {
      const env = scanEnvironment(source, start);
      if (!env) return null;
      return { end: env.end, tex: env.tex, display: true };
    }
    return null;
  }
  if (c === "$") {
    if (source[start + 1] === "$") return scanDollarDouble(source, start, limit);
    return scanDollarSingle(source, start, limit);
  }
  return null;
}
