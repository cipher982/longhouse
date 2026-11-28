import path from "node:path";
import ts from "typescript";
import { describe, expect, it } from "vitest";
import { QUERY_KEY_ROOTS } from "../queryKeys";

/**
 * Every registered query-key root must be read somewhere.
 *
 * `tsc` already rejects a key whose root is not registered; this is the other
 * half: a registered root that no query reads means every invalidation or
 * cache write against it is a no-op nobody notices. The type checker resolves
 * each reader's `queryKey` to its literal root, so keys built from constants
 * and key factories count exactly like inline arrays.
 */

const WEB_ROOT = path.resolve(__dirname, "../../../..");
// Calls that make a query (and so read its key), as opposed to calls that
// only name a key (invalidate, setQueryData, cancel, remove).
const READER_CALLS = new Set([
  "useQuery",
  "useQueries",
  "useInfiniteQuery",
  "useSuspenseQuery",
  "useSuspenseQueries",
  "useSuspenseInfiniteQuery",
  "queryOptions",
  "infiniteQueryOptions",
  "prefetchQuery",
  "prefetchInfiniteQuery",
  "fetchQuery",
  "fetchInfiniteQuery",
  "ensureQueryData",
  "ensureInfiniteQueryData",
]);

function calleeName(call: ts.CallExpression): string | null {
  const callee = call.expression;
  if (ts.isIdentifier(callee)) return callee.text;
  if (ts.isPropertyAccessExpression(callee)) return callee.name.text;
  return null;
}

function tupleRoots(checker: ts.TypeChecker, type: ts.Type, roots: Set<string>) {
  if (type.isUnionOrIntersection()) {
    for (const member of type.types) tupleRoots(checker, member, roots);
    return;
  }
  if (!checker.isTupleType(type)) return;
  const [first] = checker.getTypeArguments(type as ts.TypeReference);
  if (!first) return;
  for (const part of first.isUnion() ? first.types : [first]) {
    if (part.isStringLiteral()) roots.add(part.value);
  }
}

/** The `queryKey` types an options value carries, including `useQueries({ queries })`. */
function optionKeyTypes(checker: ts.TypeChecker, type: ts.Type, at: ts.Node): ts.Type[] {
  const found: ts.Type[] = [];
  for (const member of type.isUnion() ? type.types : [type]) {
    const key = member.getProperty("queryKey");
    if (key) found.push(checker.getTypeOfSymbolAtLocation(key, at));
    const queries = member.getProperty("queries");
    const element = queries && checker.getIndexTypeOfType(checker.getTypeOfSymbolAtLocation(queries, at), ts.IndexKind.Number);
    if (element) found.push(...optionKeyTypes(checker, element, at));
  }
  return found;
}

function literalRoots(checker: ts.TypeChecker, keyTypes: ts.Type[]): string[] {
  const roots = new Set<string>();
  for (const type of keyTypes) tupleRoots(checker, type, roots);
  // A key typed only as the registered union (say, a `QueryKey` parameter)
  // says nothing about which root it reads.
  return roots.size === QUERY_KEY_ROOTS.length ? [] : [...roots];
}

function readRoots(): { read: Set<string>; readers: number } {
  const configPath = path.join(WEB_ROOT, "tsconfig.json");
  const config = ts.readConfigFile(configPath, ts.sys.readFile);
  const parsed = ts.parseJsonConfigFileContent(config.config, ts.sys, WEB_ROOT);
  const program = ts.createProgram({ rootNames: parsed.fileNames, options: { ...parsed.options, noEmit: true } });
  const checker = program.getTypeChecker();
  const read = new Set<string>();
  let readers = 0;

  for (const source of program.getSourceFiles()) {
    if (source.isDeclarationFile || !source.fileName.startsWith(path.join(WEB_ROOT, "src"))) continue;
    const visit = (node: ts.Node) => {
      if (ts.isCallExpression(node) && READER_CALLS.has(calleeName(node) ?? "")) {
        readers += 1;
        // The options argument's type names the key, whether it is written
        // inline, built by a helper, or listed under `queries`.
        for (const argument of node.arguments) {
          const roots = literalRoots(checker, optionKeyTypes(checker, checker.getTypeAtLocation(argument), argument));
          for (const root of roots) read.add(root);
        }
      }
      ts.forEachChild(node, visit);
    };
    visit(source);
  }
  return { read, readers };
}

describe("query key roots", () => {
  it("keeps the registered roots sorted and unique", () => {
    expect([...QUERY_KEY_ROOTS]).toEqual([...new Set(QUERY_KEY_ROOTS)].sort());
  });

  it("has a reader for every registered root", () => {
    const { read, readers } = readRoots();
    // The scan found the app's queries at all (a broken scan reads nothing).
    expect(readers).toBeGreaterThan(10);
    const unread = QUERY_KEY_ROOTS.filter((root) => !read.has(root));
    expect(unread, "registered query-key roots that no useQuery/queryOptions/prefetch reads").toEqual([]);
  }, 120_000);
});
