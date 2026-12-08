import { readFileSync } from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";
import { connectMachineCommand, connectServerCommand, insecureHttpNote } from "../connectCommands";
import { isLanHost } from "../plaintextHttp";

const VECTORS = JSON.parse(
  readFileSync(path.resolve(import.meta.dirname, "../../../../../schemas/plaintext-http-vectors.json"), "utf8"),
) as { hosts: { host: string; class: string }[] };

describe("isLanHost", () => {
  it.each(VECTORS.hosts)("classifies $host as $class", ({ host, class: hostClass }) => {
    expect(isLanHost(host)).toBe(hostClass === "lan");
  });
});

describe("connect commands", () => {
  it("carry the plain-http opt-in for a private address served over http", () => {
    const origin = "http://172.17.0.3:8090";
    expect(connectMachineCommand(origin)).toBe(
      "curl -fsSL https://get.longhouse.ai/install.sh | LONGHOUSE_URL='http://172.17.0.3:8090' LONGHOUSE_ALLOW_INSECURE_HTTP=1 bash",
    );
    expect(connectServerCommand("box", "zdt_x", origin)).toContain("LONGHOUSE_ALLOW_INSECURE_HTTP=1 LONGHOUSE_DEVICE_TOKEN='zdt_x'");
    expect(insecureHttpNote(origin)).toContain("unencrypted");
  });

  it.each(["https://192.168.1.20", "http://127.0.0.1:8080", "http://100.64.0.1:8080", "https://you.longhouse.ai", "http://8.8.8.8"])(
    "leave %s without the opt-in",
    (origin) => {
      expect(connectMachineCommand(origin)).not.toContain("ALLOW_INSECURE");
      expect(insecureHttpNote(origin)).toBeNull();
    },
  );
});
