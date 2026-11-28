import { describe, expect, it, vi } from "vitest";
import { createWebVitalsReporter } from "../webVitals";

describe("createWebVitalsReporter", () => {
  it("sends each vital once, in one beacon, when the page is first hidden", () => {
    const send = vi.fn();
    const reporter = createWebVitalsReporter(send);
    reporter.record({ name: "TTFB", value: 81.4 });
    reporter.record({ name: "LCP", value: 1200.6 });
    reporter.record({ name: "CLS", value: 0.012345 });
    reporter.record({ name: "FCP", value: 300 }); // not reported

    reporter.flush("/timeline/abc");
    expect(send).toHaveBeenCalledTimes(1);
    expect(send).toHaveBeenCalledWith({
      page: "/timeline/abc",
      vitals: [
        { name: "TTFB", value: 81 },
        { name: "LCP", value: 1201 },
        { name: "CLS", value: 0.0123 },
      ],
    });

    // Shown and hidden again: only a vital not sent yet goes out.
    reporter.record({ name: "LCP", value: 5000 });
    reporter.record({ name: "INP", value: 64 });
    reporter.flush("/timeline/abc");
    expect(send).toHaveBeenLastCalledWith({ page: "/timeline/abc", vitals: [{ name: "INP", value: 64 }] });
    reporter.flush("/timeline/abc");
    expect(send).toHaveBeenCalledTimes(2);
  });
});
