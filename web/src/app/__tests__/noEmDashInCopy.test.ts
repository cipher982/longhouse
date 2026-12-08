/**
 * No em dash (U+2014) in user-facing web or iOS copy.
 *
 * Web: every string literal, template literal piece and JSX text node under
 * web/src, found with the TypeScript parser so comments never count.
 * iOS: every string literal under ios/Sources, after stripping comments.
 * Tests, generated code and dev-only tooling are skipped.
 *
 * Use a hyphen, comma, colon, period or parentheses instead. An en dash
 * (U+2013) is fine for ranges. A line that has to keep the character (a parser
 * matching provider output) can opt out with a comment containing
 * `em-dash-ok`.
 */
import { readdirSync, readFileSync, statSync } from "node:fs";
import path from "node:path";
import ts from "typescript";
import { describe, expect, it } from "vitest";

const EM_DASH = "—";
const OPT_OUT = "em-dash-ok";
const REPO_ROOT = path.resolve(__dirname, "../../../..");
const WEB_SRC = path.join(REPO_ROOT, "web/src");
const IOS_SOURCES = path.join(REPO_ROOT, "ios/Sources");
const SKIP_DIRS = new Set(["__tests__", "generated", "dev", "Previews", "Fixtures", "node_modules"]);

function walk(dir: string, suffixes: string[]): string[] {
  const out: string[] = [];
  let entries: string[];
  try {
    entries = readdirSync(dir);
  } catch {
    return out;
  }
  for (const name of entries) {
    const full = path.join(dir, name);
    if (statSync(full).isDirectory()) {
      if (!SKIP_DIRS.has(name)) out.push(...walk(full, suffixes));
      continue;
    }
    if (!suffixes.some((suffix) => name.endsWith(suffix))) continue;
    if (/\.(test|spec)\.|\.d\.ts$|Tests\.swift$/.test(name)) continue;
    out.push(full);
  }
  return out;
}

type Hit = { file: string; line: number; text: string };

function webHits(file: string): Hit[] {
  const source = readFileSync(file, "utf8");
  if (!source.includes(EM_DASH) && !/\\u\{?2014/i.test(source)) return [];
  const kind = file.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS;
  const sf = ts.createSourceFile(file, source, ts.ScriptTarget.Latest, true, kind);
  const lines = source.split("\n");
  const hits: Hit[] = [];
  const visit = (node: ts.Node) => {
    if (
      ts.isStringLiteral(node) ||
      ts.isNoSubstitutionTemplateLiteral(node) ||
      ts.isTemplateHead(node) ||
      ts.isTemplateMiddle(node) ||
      ts.isTemplateTail(node) ||
      ts.isJsxText(node)
    ) {
      // The cooked value, so a "\u2014" escape counts too.
      const raw = node.getText(sf);
      if (node.text.includes(EM_DASH)) {
        const at = raw.indexOf(EM_DASH);
        const offset = node.getStart(sf) + (at >= 0 ? at : 0);
        const line = sf.getLineAndCharacterOfPosition(offset).line;
        if (!lines[line]?.includes(OPT_OUT)) {
          hits.push({ file, line: line + 1, text: lines[line]?.trim() ?? "" });
        }
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
  return hits;
}

/** Blank out Swift comments (block comments nest), keeping strings and line numbers. */
function stripSwiftComments(source: string): string {
  let out = "";
  let i = 0;
  let quote: string | null = null;
  while (i < source.length) {
    if (quote) {
      if (source[i] === "\\" && i + 1 < source.length) {
        out += source.slice(i, i + 2);
        i += 2;
      } else if (source.startsWith(quote, i)) {
        out += quote;
        i += quote.length;
        quote = null;
      } else {
        out += source[i];
        i += 1;
      }
      continue;
    }
    if (source.startsWith("//", i)) {
      const end = source.indexOf("\n", i);
      i = end === -1 ? source.length : end;
      continue;
    }
    if (source.startsWith("/*", i)) {
      let depth = 1;
      let j = i + 2;
      while (j < source.length && depth > 0) {
        if (source.startsWith("/*", j)) {
          depth += 1;
          j += 2;
        } else if (source.startsWith("*/", j)) {
          depth -= 1;
          j += 2;
        } else {
          j += 1;
        }
      }
      out += source.slice(i, j).replace(/[^\n]/g, "");
      i = j;
      continue;
    }
    if (source.startsWith('"""', i)) {
      quote = '"""';
      out += quote;
      i += 3;
      continue;
    }
    if (source[i] === '"') quote = '"';
    out += source[i];
    i += 1;
  }
  return out;
}

const SWIFT_ESCAPE = /\\u\{0*2014\}/i;

function swiftHits(file: string): Hit[] {
  const source = readFileSync(file, "utf8");
  if (!source.includes(EM_DASH) && !SWIFT_ESCAPE.test(source)) return [];
  const original = source.split("\n");
  return stripSwiftComments(source)
    .split("\n")
    .flatMap((line, index) =>
      (line.includes(EM_DASH) || SWIFT_ESCAPE.test(line)) && !original[index]?.includes(OPT_OUT)
        ? [{ file, line: index + 1, text: original[index]?.trim() ?? "" }]
        : [],
    );
}

function format(hits: Hit[]): string[] {
  return hits.map((hit) => `${path.relative(REPO_ROOT, hit.file)}:${hit.line}: ${hit.text.slice(0, 140)}`);
}

describe("no em dash in user-facing copy", () => {
  it("strips Swift comments but keeps strings", () => {
    const sample = 'let a = "x — y" // note —\n/* outer /* inner — */ — */ let b = 1';
    const stripped = stripSwiftComments(sample);
    expect(stripped).toContain('"x — y"');
    expect(stripped.split(EM_DASH)).toHaveLength(2);
    expect(stripped.split("\n")).toHaveLength(2);
  });

  it("web/src strings and JSX text", () => {
    const files = walk(WEB_SRC, [".ts", ".tsx"]);
    expect(files.length).toBeGreaterThan(100);
    expect(format(files.flatMap(webHits))).toEqual([]);
  });

  it("ios/Sources string literals", () => {
    const files = walk(IOS_SOURCES, [".swift"]);
    if (files.length === 0) return; // web-only checkout
    expect(format(files.flatMap(swiftHits))).toEqual([]);
  });
});
