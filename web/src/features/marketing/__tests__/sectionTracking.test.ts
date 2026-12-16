import { afterEach, expect, it, vi } from "vitest";
import { observeLandingSections } from "../analytics";

afterEach(() => {
  vi.unstubAllGlobals();
  delete window.umami;
  document.body.replaceChildren();
});

it("waits for analytics and reports only visible, named landing sections", () => {
  document.body.innerHTML = '<script data-website-id="example"></script><section id="sessions"></section>';
  const section = document.querySelector("section")!;
  const script = document.querySelector("script[data-website-id]")!;
  const observe = vi.fn();
  const unobserve = vi.fn();
  const disconnect = vi.fn();
  let notify!: (items: Partial<IntersectionObserverEntry>[]) => void;
  vi.stubGlobal("IntersectionObserver", class {
    constructor(cb: typeof notify) { notify = cb; }
    observe = observe;
    unobserve = unobserve;
    disconnect = disconnect;
  });
  const stop = observeLandingSections();
  expect(observe).not.toHaveBeenCalled();
  const track = vi.fn();
  window.umami = { track };
  script.dispatchEvent(new Event("load"));
  expect(observe).toHaveBeenCalledWith(section);
  notify([{ target: section, isIntersecting: false }, { target: script, isIntersecting: true }]);
  expect(track).not.toHaveBeenCalled();
  notify([{ target: section, isIntersecting: true }]);
  expect(track).toHaveBeenCalledWith("archive_view", {});
  expect(unobserve).toHaveBeenCalledWith(section);
  stop?.();
  expect(disconnect).toHaveBeenCalled();
});
