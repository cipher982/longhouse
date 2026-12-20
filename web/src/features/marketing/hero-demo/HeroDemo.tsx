import type { CSSProperties } from "react";
import {
  HERO_CHAPTERS, HERO_DURATION_SEC, HERO_POSTER_SEC, HERO_TIMING, heroFrame,
} from "@longhouse/video/demo";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";
import { useDemoClock } from "./useDemoClock";
import { ResponsiveTerminal } from "./ResponsiveTerminal";
import { HeroPhone } from "./HeroPhone";
import "./hero-demo.css";

export function HeroDemo({ "aria-label": ariaLabel }: { "aria-label": string }) {
  const clock = useDemoClock(HERO_DURATION_SEC, HERO_POSTER_SEC);
  const frame = heroFrame(clock.tSec);

  return (
    <div
      ref={clock.containerRef}
      className="hero-demo"
      role="group"
      aria-label={ariaLabel}
      data-hero-chapter={frame.active.id}
      data-demo-cycle={clock.cycle}
      data-handoff-replay-sec={frame.active.startSec + HERO_TIMING.landSec}
    >
      <div className="hero-stage" aria-hidden="true" style={{
        "--pulse": frame.pulse, "--receive": frame.receive,
      } as CSSProperties}>
        <HeroPhone frame={frame} />
        <div className="hero-relay"><i /></div>
        <div className="hero-terminals">
          {HERO_CHAPTERS.map(({ id, session, hold, end }, i) => {
            const active = i === frame.index;
            const slot = (i - frame.index + HERO_CHAPTERS.length) % HERO_CHAPTERS.length;
            return (
              <div key={id} data-slot={slot} data-agent={id}
                className={`hero-stage-item hero-take${active ? " hero-stage-terminal" : ""}`}>
                <ResponsiveTerminal
                  title={session.name}
                  detail={session.machine}
                  accent={session.accent}
                  timeline={session.timeline}
                  tSec={active ? frame.replaySec : i < frame.index ? end : hold}
                />
              </div>
            );
          })}
        </div>
      </div>
      <div className="hero-demo-footer">
        {HERO_CHAPTERS.map((chapter, i) => (
          <button key={chapter.id} type="button" className="hero-demo-agent"
            aria-pressed={i === frame.index} aria-label={chapter.caption}
            onClick={() => clock.seek(chapter.startSec + (clock.paused || clock.reducedMotion ? HERO_POSTER_SEC : 0))}>
            <ProviderGlyph provider={chapter.session.glyph} variant="bare" size={17} />
            {chapter.session.name}
          </button>
        ))}
        {!clock.reducedMotion && (
          <button type="button" className="hero-demo-play" onClick={clock.togglePause}
            aria-label={clock.paused ? "Play recording" : "Pause recording"}>
            <svg width="16" height="16" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true">
              <path d={clock.paused ? "M3 1L14 8L3 15Z" : "M3 2H6V14H3ZM10 2H13V14H10Z"} />
            </svg>
          </button>
        )}
      </div>
    </div>
  );
}
