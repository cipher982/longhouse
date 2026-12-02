import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it } from "vitest";
import { clearComposerDrafts, useComposerDraft } from "../composerDraft";

describe("useComposerDraft", () => {
  beforeEach(() => window.sessionStorage.clear());

  it("brings unsent text back after the page is replaced, per session", () => {
    const first = renderHook(() => useComposerDraft("a", true));
    act(() => first.result.current[1]("half a thought"));
    first.unmount();

    expect(renderHook(() => useComposerDraft("a", true)).result.current[0]).toBe("half a thought");
    expect(renderHook(() => useComposerDraft("b", true)).result.current[0]).toBe("");
  });

  it("forgets a draft once it is sent", () => {
    const { result } = renderHook(() => useComposerDraft("a", true));
    act(() => result.current[1]("sending"));
    act(() => result.current[1](""));
    expect(window.sessionStorage.length).toBe(0);
  });

  it("does not turn a queued message being edited into a second draft", () => {
    const { result } = renderHook(() => useComposerDraft("a", false));
    act(() => result.current[1]("queued text"));
    expect(window.sessionStorage.length).toBe(0);
  });

  it("is wiped by an explicit sign-out", () => {
    const { result } = renderHook(() => useComposerDraft("a", true));
    act(() => result.current[1]("private"));
    window.sessionStorage.setItem("other", "kept");
    clearComposerDrafts();
    expect(Object.keys(window.sessionStorage)).toEqual(["other"]);
  });
});
