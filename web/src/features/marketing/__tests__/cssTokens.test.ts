import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";

const SRC = path.resolve(__dirname, "../../..");

function files(dir: string, pattern: RegExp): string[] {
  return readdirSync(dir, { recursive: true, encoding: "utf8" })
    .filter((name) => pattern.test(name))
    .map((name) => path.join(dir, name));
}

describe("public site CSS", () => {
  // A browser drops a declaration whose variable is undefined without a word, so a misspelled
  // token (`--space-1\.5` for `--space-1-5`) shows only as missing spacing on the live page.
  it("uses only custom properties that exist", () => {
    const defined = new Set<string>();
    for (const file of files(SRC, /\.(css|tsx?)$/)) {
      for (const [, name] of readFileSync(file, "utf8").matchAll(/(--[\w-]+)["'\]]*\s*:/g)) defined.add(name);
    }
    const unknown = files(path.join(SRC, "features/marketing"), /\.css$/).flatMap((file) =>
      [...readFileSync(file, "utf8").matchAll(/var\(\s*(--(?:[\w-]|\\.)+)\s*\)/g)]
        .filter(([, name]) => !defined.has(name))
        .map(([, name]) => `${path.relative(SRC, file)}: ${name}`),
    );
    expect(unknown).toEqual([]);
  });
});
