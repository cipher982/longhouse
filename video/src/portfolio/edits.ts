export const edits = {
  Relay: { width: 1920, height: 1080, seconds: 10, title: "From iPhone to the Mac terminal", poster: 3.8 },
  WebRelay: { width: 1920, height: 1080, seconds: 10, title: "From the browser to the Mac terminal", poster: 3.8 },
  Walkthrough: { width: 1920, height: 1080, seconds: 46, title: "Claude Code on an iPhone", poster: 2 },
  Desk: { width: 1080, height: 1080, seconds: 20, title: "The empty shelf", poster: 10.6 },
  Pocket: { width: 1080, height: 1920, seconds: 16, title: "Checkout test on iOS", poster: 8.2 },
  Recall: { width: 1920, height: 1080, seconds: 12, title: "Searching past sessions", poster: 8.4 },
  Signal: { width: 1080, height: 1920, seconds: 12, title: "The iOS follow-up", poster: 5.6 },
  Strip: { width: 1500, height: 500, seconds: 5, title: "Messaging Claude Code", poster: 1.8 },
  Cabin: { width: 1500, height: 500, seconds: 5, title: "Search banner", poster: 1 },
} as const;
export type Edit = keyof typeof edits;
export const fps = 30;
export const isBanner = (id: Edit) => edits[id].seconds === 5;
