import { useEffect, useRef, useState } from "react";
import { getLaunchProviderSupport } from "@/shared/lib/providers";
import { SearchIcon } from "@/shared/ui/icons";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";

const samples = [
  ["pi", "studio", "Just now", "Can we cache the catalog between runs?"],
  ["opencode", "homelab", "8 min ago", "Fix the overflow in the sidebar."],
  ["codex", "devbox", "Today", "Why did the git hook skip the tests?"],
  ["claude", "macbook", "2 days ago", "The checkout test is flaky on CI."],
  ["codex", "devbox", "Last week", "The login test is flaky on Safari."],
  ["cursor", "studio", "Mar 12", "Uploads get flaky on hotel Wi-Fi."],
  ["opencode", "homelab", "Yesterday", "Move the tax calculation into cart.ts."],
  ["claude", "macbook", "3 days ago", "Where does cart.ts round the total?"],
  ["pi", "studio", "Feb 28", "The coupon fix is in cart.ts."],
  ["codex", "devbox", "Yesterday", "Run git bisect to find the first bad commit."],
  ["antigravity", "studio", "6 days ago", "I used git bisect to track down the crash."],
  ["omp", "macbook", "Jan 16", "Can git bisect run the test for me?"],
] as const;

const HOLD_MS = 500;
const VISIBLE_FRACTION = 0.43;

type Frame = { term: string; mode: "typing" | "still" | "selected"; duration: number };

function typeSearch(term: string, gaps: number[]): Frame[] {
  return [
    ...gaps.map((duration, i): Frame => ({ term: term.slice(0, i + 1), mode: "typing", duration })),
    { term, mode: "typing", duration: 200 },
    { term, mode: "still", duration: HOLD_MS - 300 },
    { term, mode: "selected", duration: 100 },
  ];
}

const frames = [
  ...typeSearch("flaky", [140, 120, 145, 115]),
  ...typeSearch("cart.ts", [100, 115, 120, 145, 110, 120]),
  ...typeSearch("git bisect", [95, 110, 110, 150, 90, 100, 115, 85, 115]),
];
const still = frames.find((frame) => frame.mode === "still")!;

function excerpt(text: string, term: string) {
  if (term.length < 2) return text;
  const start = text.toLowerCase().indexOf(term);
  const end = start + term.length;
  return <>{text.slice(0, start)}<mark>{text.slice(start, end)}</mark>{text.slice(end)}</>;
}

export function SampleArchive() {
  const figure = useRef<HTMLElement>(null);
  const [{ term, mode }, setFrame] = useState(still);

  useEffect(() => {
    const root = figure.current;
    if (!root || !window.IntersectionObserver || !window.matchMedia) return;
    const reduced = window.matchMedia("(prefers-reduced-motion: reduce)");
    let visible = false;
    let timer: number | undefined;
    let index = 0;

    const tick = () => {
      const frame = frames[index];
      setFrame(frame);
      index = (index + 1) % frames.length;
      timer = window.setTimeout(tick, frame.duration);
    };
    const update = () => {
      window.clearTimeout(timer);
      if (!visible || reduced.matches) {
        index = 0;
        setFrame(still);
      } else if (!document.hidden) {
        tick();
      }
    };

    const observer = new IntersectionObserver(([entry]) => {
      visible = entry.intersectionRatio >= VISIBLE_FRACTION;
      update();
    }, { threshold: VISIBLE_FRACTION });
    observer.observe(root);
    reduced.addEventListener("change", update);
    document.addEventListener("visibilitychange", update);
    return () => {
      window.clearTimeout(timer);
      observer.disconnect();
      reduced.removeEventListener("change", update);
      document.removeEventListener("visibilitychange", update);
    };
  }, []);

  const matches = samples.filter(([, , , text]) => text.toLowerCase().includes(term));
  return (
    <section className="landing-section-inner sample" id="sessions" aria-labelledby="search-heading">
      <div>
        <h2 id="search-heading">Search across agents</h2>
        <p>Look up a phrase, filename or command across all your computers.</p>
      </div>
      <figure
        ref={figure}
        role="img"
        aria-label="An example search for flaky finds conversations in Claude Code on macbook, Codex on devbox and Cursor on studio."
      >
        <div className="sample-bar" aria-hidden="true">
          <SearchIcon width={22} height={22} />
          <span className="sample-query" data-mode={mode}>{term}</span>
          <span className="sample-total">{matches.length} matches</span>
        </div>
        <ul aria-hidden="true">
          {matches.slice(0, 3).map(([provider, machine, time, text]) => (
            <li key={text}>
              <div className="sample-by" data-provider={provider}>
                <ProviderGlyph provider={provider} variant="bare" tone="mono" size={24} />
                <b>{getLaunchProviderSupport(provider)?.marketingName.replace(/ (CLI|Agent)$/, "")}</b>
                <span>on {machine}</span>
                <span className="sample-time">{time}</span>
              </div>
              <span className="sample-line">{excerpt(text, term)}</span>
            </li>
          ))}
        </ul>
      </figure>
    </section>
  );
}
