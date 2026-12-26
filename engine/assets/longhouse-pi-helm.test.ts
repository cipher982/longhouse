import { describe, expect, it, mock } from "bun:test";
import { mkdtempSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

type RegisteredTool = {
  name: string;
  execute: (
    toolCallId: string,
    params: Record<string, unknown>,
    signal: AbortSignal,
    onUpdate?: unknown,
    ctx?: unknown,
  ) => Promise<{ content: Array<{ text: string }>; isError?: boolean }>;
};

const channelDir = mkdtempSync(join(tmpdir(), "pi-helm-test-"));
const launch: {socketPath:string; authToken:string; runtimeUrl:string; sessionId:string; coordinationToken?:string} = {
  socketPath: join(channelDir, "channel.sock"),
  authToken: "pi-helm-test-token",
  runtimeUrl: "https://runtime.test",
  sessionId: "pi-helm-test-session",
};
const childProcess = await import("node:child_process");
const realExec = childProcess.execFileSync;
mock.module("node:child_process", () => ({
  ...childProcess,
  execFileSync: (file: string, ...args: any[]) =>
    file === "__LONGHOUSE_ENGINE__" ? JSON.stringify(launch) : realExec(file, ...args),
}));
// Dynamic import is intentional: the extension validates launch-scoped identity at module load.
const { default: registerExtension, toolArgumentsOf, toolOutputTextOf, submitAsTyped, sentEntryId } = await import(
  "./longhouse-pi-helm"
);

const register = () => {
  const tools = new Map<string, RegisteredTool>();
  registerExtension({
    on: () => undefined,
    registerTool: (tool: RegisteredTool) => tools.set(tool.name, tool),
  } as never);
  return tools;
};

describe("Pi coordination tools", () => {
  it("registers the same contract tools as every other surface", () => {
    expect([...register().keys()].sort()).toEqual(
      ["inbox", "peers", "recall", "recall_context", "reply", "search_sessions", "send", "tail"],
    );
  });

  it("calls the Runtime Host as this session with its coordination authority", async () => {
    const previous = {
      url: launch.runtimeUrl,
      token: launch.coordinationToken,
    };
    const seen: Array<{ path: string; token: string | null; session: string | null }> = [];
    const server = Bun.serve({
      hostname: "127.0.0.1",
      port: 0,
      fetch(request) {
        seen.push({
          path: new URL(request.url).pathname,
          token: request.headers.get("X-Agents-Token"),
          session: request.headers.get("X-Longhouse-Session-Id"),
        });
        return Response.json({ sessions: [] });
      },
    });
    try {
      launch.runtimeUrl = server.url.origin;
      launch.coordinationToken = "pi-coordination-token";
      const response = await register()
        .get("peers")!
        .execute("peers-call", { repo: "/tmp/repo" }, new AbortController().signal, undefined, {});
      expect(response.isError).toBeUndefined();
      expect(JSON.parse(response.content[0].text)).toMatchObject({ total: 0, peers: [] });
      expect(seen).toEqual([
        { path: "/api/agents/sessions/wall", token: "pi-coordination-token", session: "pi-helm-test-session" },
      ]);
    } finally {
      launch.runtimeUrl = previous.url;
      if (previous.token === undefined) delete launch.coordinationToken;
      else launch.coordinationToken = previous.token;
      server.stop(true);
    }
  });

  it("refuses without authority and never lends write authority to a native subagent", async () => {
    delete launch.coordinationToken;
    const tools = register();
    const pending = await tools.get("tail")!.execute("tail-call", { session_id: "x" }, new AbortController().signal, undefined, {});
    expect(pending.isError).toBe(true);
    expect(pending.content[0].text).toContain("coordination authority is unavailable");
    const child = await tools
      .get("send")!
      .execute("send-call", { session_id: "x", text: "hi", client_request_id: "1" }, new AbortController().signal, undefined, { agent: { kind: "sub" } });
    expect(child.isError).toBe(true);
    expect(child.content[0].text).toContain("Native subagents");
  });
});

describe("Pi coordination child-session fence", () => {
  it("refuses a write context whose session file sits under the owned session's artifacts", async () => {
    const handlers = new Map<string, (event: unknown, ctx: unknown) => Promise<void>>();
    const tools = new Map<string, RegisteredTool>();
    registerExtension({
      on: (name: string, handler: (event: unknown, ctx: unknown) => Promise<void>) => handlers.set(name, handler),
      registerTool: (tool: RegisteredTool) => tools.set(tool.name, tool),
    } as never);
    const owned = join(channelDir, "sessions", "main.jsonl");
    const ctxFor = (file: string) => ({ sessionManager: { getSessionFile: () => file, getSessionId: () => "native" } });
    // Only the ownership bookkeeping matters here; the channel connect is not under test.
    await handlers.get("session_start")!({ reason: "startup" }, { ...ctxFor(owned), isIdle: () => true }).catch(() => undefined);
    const child = await tools
      .get("send")!
      .execute("s", { session_id: "x", text: "hi", client_request_id: "1" }, new AbortController().signal, undefined, ctxFor(join(channelDir, "sessions", "main", "child.jsonl")));
    expect(child.isError).toBe(true);
    expect(child.content[0].text).toContain("Native subagents");
  });
});

describe("session instructions", () => {
  it("puts the contract's instructions in the main session's system prompt, not a child's", () => {
    const handlers = new Map<string, (event: any, ctx: unknown) => unknown>();
    registerExtension({
      on: (name: string, handler: (event: any, ctx: unknown) => unknown) => handlers.set(name, handler),
      registerTool: () => undefined,
    } as never);
    const contract = JSON.parse(readFileSync(join(import.meta.dir, "..", "src", "coordination_contract.generated.json"), "utf8"));
    const sectionsFor = (ctx: unknown) => {
      const event = { systemPromptOptions: { sections: {} as Record<string, string> } };
      handlers.get("before_agent_start")!(event, ctx);
      return event.systemPromptOptions.sections;
    };
    expect(sectionsFor({})).toEqual({ longhouse: contract.instructions });
    expect(sectionsFor({ agent: { kind: "sub" } })).toEqual({});
  });
});

describe("compaction", () => {
  it("is observed without changing it: the handlers never cancel or replace Pi's own compaction", async () => {
    const handlers = new Map<string, (event: unknown, ctx: unknown) => Promise<unknown>>();
    registerExtension({
      on: (name: string, handler: (event: unknown, ctx: unknown) => Promise<unknown>) => handlers.set(name, handler),
      registerTool: () => undefined,
    } as never);
    const ctx = {
      sessionManager: { getSessionFile: () => join(channelDir, "sessions", "compact.jsonl"), getSessionId: () => "pi-native-compact" },
      isIdle: () => false,
    };
    for (const name of ["session_before_compact", "session_compact", "session_compact_failed"]) {
      expect(handlers.has(name)).toBe(true);
      expect(await handlers.get(name)!({ reason: "threshold", willRetry: false }, ctx)).toBeUndefined();
    }
  });
});

describe("after a compaction", () => {
  it("reads whether Pi is idle once Pi has cleared its own compacting state", async () => {
    const handlers = new Map<string, (event: unknown, ctx: unknown) => Promise<unknown>>();
    registerExtension({
      on: (name: string, handler: (event: unknown, ctx: unknown) => Promise<unknown>) => handlers.set(name, handler),
      registerTool: () => undefined,
    } as never);
    // Pi 1.9.0 fires session_compact while it still counts itself as compacting and clears that right after.
    let compacting = true;
    const read: boolean[] = [];
    const ctx = {
      sessionManager: { getSessionFile: () => join(channelDir, "sessions", "after.jsonl"), getSessionId: () => "pi-native-after" },
      isIdle: () => {
        read.push(!compacting);
        return !compacting;
      },
    };
    await handlers.get("session_compact")!({ reason: "manual", willRetry: false }, ctx);
    compacting = false;
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(read).toEqual([true]);
  });
});

describe("tool frames for the live preview", () => {
  it("keeps small object arguments and drops large or non-object ones", () => {
    expect(toolArgumentsOf({ args: { command: "ls" } })).toEqual({ command: "ls" });
    expect(toolArgumentsOf({ args: "ls" })).toBeUndefined();
    expect(toolArgumentsOf({ args: { blob: "x".repeat(5000) } })).toBeUndefined();
  });

  it("reads the text of a partial or final result and bounds it to its tail", () => {
    expect(
      toolOutputTextOf({ partialResult: { content: [{ type: "text", text: "one\n" }, { type: "image" }, { type: "text", text: "two" }] } }),
    ).toBe("one\ntwo");
    expect(toolOutputTextOf({ result: { content: [{ type: "text", text: "done" }] } })).toBe("done");
    expect(toolOutputTextOf({ partialResult: { details: {} } })).toBeUndefined();
    const bounded = toolOutputTextOf({ partialResult: { content: [{ type: "text", text: "a".repeat(5000) + "END" }] } });
    expect(bounded?.length).toBe(4096);
    expect(bounded?.endsWith("END")).toBe(true);
  });
});

describe("slash commands from the app", () => {
  it("submit through Pi's own editor submit handler and restore the editor", async () => {
    const submitted: string[] = [];
    const factories: unknown[] = [];
    class FakeEditor {
      onSubmit?: (text: string) => unknown;
    }
    const ctx = {
      ui: {
        // What Pi's interactive mode does: build the editor, then wire its submit callback.
        setEditorComponent(factory: ((...args: unknown[]) => FakeEditor) | undefined) {
          factories.push(factory);
          if (factory) factory("tui", "theme", "keys").onSubmit = (text: string) => submitted.push(text);
        },
      },
    };
    expect(await submitAsTyped(ctx, "/name proof run", async () => FakeEditor as never)).toBe(false);
    expect(submitted).toEqual(["/name proof run"]);
    expect(factories.length).toBe(2);
    expect(factories[1]).toBeUndefined();
  });

  // Pi's editor whose submit handler runs `run` for the submitted text.
  const editorRunning = (run: () => Promise<unknown>) => {
    class FakeEditor {
      onSubmit?: (text: string) => unknown;
    }
    const ctx = {
      ui: {
        setEditorComponent(factory: ((...args: unknown[]) => FakeEditor) | undefined) {
          if (factory) factory("tui", "theme", "keys").onSubmit = () => run();
        },
      },
    };
    return { ctx, editor: async () => FakeEditor as never };
  };
  const forever = () => new Promise<void>(() => undefined);

  it("reports /compact once Pi begins compacting, not when the compaction ends", async () => {
    // Pi's /compact handler resolves only when the summary is written, a minute or more later.
    const { ctx, editor } = editorRunning(forever);
    let began: () => void = () => undefined;
    const compacting = new Promise<void>((resolve) => {
      began = resolve;
    });
    setTimeout(() => began(), 20);
    const started = Date.now();
    expect(await submitAsTyped(ctx, "/compact", editor, { compacting }, 5_000)).toBeUndefined();
    expect(Date.now() - started).toBeLessThan(1_000);
  });

  it("fails a /compact Pi would not run with Pi's own reason", async () => {
    const { ctx, editor } = editorRunning(async () => undefined);
    await expect(
      submitAsTyped(ctx, "/compact", editor, { refused: Promise.resolve("Compaction failed: Nothing to compact (session too small)") }),
    ).rejects.toThrow("Nothing to compact");
  });

  it("reports a long command with no signal as Pi's once it neither finished nor opened a turn", async () => {
    const { ctx, editor } = editorRunning(forever);
    expect(await submitAsTyped(ctx, "/share", editor, {}, 30)).toBeUndefined();
  });

  it("says a turn began when the command opened one", async () => {
    const { ctx, editor } = editorRunning(forever);
    expect(await submitAsTyped(ctx, "/ttcheck", editor, { started: Promise.resolve() }, 5_000)).toBe(true);
  });

  it("refuses when Pi has no editor", async () => {
    await expect(submitAsTyped({}, "/name x", async () => class {} as never)).rejects.toThrow("no editor");
  });
});

describe("the entry a send became", () => {
  it("is the entry that stores the user message the send started, once Pi writes it", async () => {
    const message = { role: "user", content: "same words", timestamp: 1 };
    const entries: Array<Record<string, unknown>> = [
      { type: "message", id: "earlier", message: { role: "user", content: "same words", timestamp: 0 } },
    ];
    setTimeout(() => entries.push({ type: "message", id: "mine", message }), 40);
    expect(await sentEntryId(() => entries, message, 1_000)).toBe("mine");
    expect(await sentEntryId(() => entries, { role: "user", content: "x", timestamp: 9 }, 30)).toBeUndefined();
  });
});
