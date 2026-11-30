// Loaded into a candidate OMP by scripts/ci/provider_api_watch.py. Records the part of OMP's extension API a
// Longhouse feature is waiting on (see `upstream_watch` in schemas/managed_providers.yml), then shuts OMP down.
// Node built-ins only: this file must load in any OMP release.
import { writeFileSync } from "node:fs";

const COMMAND_ISH = /submit|command|exec|run|prompt|send/i;

/** Every function-valued property name, own and inherited, sorted. */
const functionNames = (value: unknown): string[] => {
  const names = new Set<string>();
  for (let object = value; object && object !== Object.prototype; object = Object.getPrototypeOf(object)) {
    for (const name of Object.getOwnPropertyNames(object)) {
      if (name === "constructor") continue;
      try {
        if (typeof (value as Record<string, unknown>)[name] === "function") names.add(name);
      } catch {
        // A getter that throws is not an API we can call.
      }
    }
  }
  return [...names].sort();
};

export default function probe(pi: any) {
  pi.on("session_start", async (_event: unknown, ctx: any) => {
    const surface = {
      composer: functionNames(ctx?.ui?.composer),
      ui: functionNames(ctx?.ui).filter((name) => COMMAND_ISH.test(name)),
      context: functionNames(ctx).filter((name) => COMMAND_ISH.test(name)),
      extension_api: functionNames(pi).filter((name) => COMMAND_ISH.test(name)),
    };
    writeFileSync(process.env.LONGHOUSE_API_WATCH_OUT as string, JSON.stringify(surface));
    await ctx?.shutdown?.();
  });
}
