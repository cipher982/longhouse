import { describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";

// A provider loads a Longhouse extension into its own process. Any module the
// extension imports beyond Node's built-ins and the provider's documented
// package root names a provider-internal file, and the provider can move or
// delete that file in any release. OMP checks every import, static or dynamic,
// before it loads an extension, and refuses the whole file when one no longer
// resolves (OMP 19.2 did this to `@oh-my-pi/pi-tui/prompt/custom-editor`, and
// the session could not start). So each extension may import only these.
const ALLOWED: Record<string, string[]> = {
  "longhouse-omp-helm.ts": ["@oh-my-pi/pi-coding-agent"],
  "longhouse-pi-helm.ts": ["@earendil-works/pi-coding-agent"],
};

const transpiler = new Bun.Transpiler({ loader: "ts" });

describe("extension imports", () => {
  for (const [file, roots] of Object.entries(ALLOWED)) {
    it(`${file} imports only node: built-ins and ${roots.join(", ")}`, () => {
      const source = readFileSync(join(import.meta.dir, file), "utf8");
      // scanImports sees static and dynamic imports and drops type-only ones,
      // which vanish at load.
      const offending = transpiler
        .scanImports(source)
        .map((entry) => entry.path)
        .filter((path) => !path.startsWith("node:") && !roots.includes(path));
      expect(offending).toEqual([]);
    });
  }

  it("catches a dynamic import of a provider-internal path", () => {
    const offending = transpiler
      .scanImports('const load = async () => await import("@oh-my-pi/pi-tui/prompt/custom-editor");')
      .map((entry) => entry.path);
    expect(offending).toEqual(["@oh-my-pi/pi-tui/prompt/custom-editor"]);
  });
});
