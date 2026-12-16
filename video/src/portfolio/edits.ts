export const edits = {
  Walkthrough: { width: 1920, height: 1080, seconds: 46, title: "One more test", poster: 2 },
  Desk: { width: 1080, height: 1080, seconds: 20, title: "Away from your desk", poster: 1.6 },
  Pocket: { width: 1080, height: 1920, seconds: 16, title: "A hundred runs", poster: 8.2 },
  Recall: { width: 1920, height: 1080, seconds: 12, title: "The flaky test", poster: 8.4 },
  Relay: { width: 1920, height: 1080, seconds: 10, title: "Three to four", poster: 6.9 },
  Signal: { width: 1080, height: 1920, seconds: 12, title: "One more thing", poster: 1.5 },
  Strip: { width: 1500, height: 500, seconds: 5, title: "From your phone", poster: 1.8 },
  Cabin: { width: 1500, height: 500, seconds: 5, title: "Where you left off", poster: 1 },
} as const;
export type Edit = keyof typeof edits;
export const fps = 30;
export const isBanner = (id: Edit) => edits[id].seconds === 5;
