import { renderHook } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { beginJourney, useReadJourney } from "./clientJourney";

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

function setup(hostname = "example.longhouse.ai") {
  vi.useFakeTimers();
  vi.stubGlobal("location", { hostname });
  const send = vi.fn().mockResolvedValue({});
  vi.stubGlobal("fetch", send);
  return () => send.mock.calls.map(([url]) => new URL(url).searchParams.get("outcome"));
}

it("does not report self-hosted traffic", () => {
  const outcomes = setup("example.org");
  beginJourney("send")("ok");
  expect(outcomes()).toEqual([]);
});

it("requires a fresh commit over cached data and records decoding failures", () => {
  const outcomes = setup();
  const hook = renderHook(({ fetching, ready }) => useReadJourney("timeline", "page", fetching, ready, null),
    { initialProps: { fetching: true, ready: true } });
  expect(outcomes()).toEqual(["start"]);
  hook.rerender({ fetching: false, ready: false });
  expect(outcomes()).toEqual(["start", "decode"]);
});

it("reports timeouts and allows late recovery once", () => {
  const outcomes = setup();
  const finish = beginJourney("read");
  vi.advanceTimersByTime(15000);
  finish("ok");
  finish("failed");
  expect(outcomes()).toEqual(["start", "timeout", "ok"]);
});
