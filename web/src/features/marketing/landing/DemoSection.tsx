import { trackAcquisitionEvent } from "../analytics";
import { lazy, useState } from "react";
import { AfterHydration } from "../AfterHydration";
import { HeroDemoFallback } from "../hero-demo/HeroDemoFallback";
import { ProductShowcase } from "./ProductShowcase";

const HeroDemo = lazy(() => import("../hero-demo/HeroDemo").then(({ HeroDemo }) => ({ default: HeroDemo })));
const RemoteWorkSceneSection = lazy(() => import("./RemoteWorkSceneSection").then(
  ({ RemoteWorkSceneSection }) => ({ default: RemoteWorkSceneSection }),
));
const SteerPlayground = lazy(() => import("./SteerPlayground").then(({ SteerPlayground }) => ({ default: SteerPlayground })));

export function DemoSection() {
  const [live, setLive] = useState(false);
  const [scene, setScene] = useState(false);

  return (
    <section className="field-demos" id="steer-playground">
      <div className="landing-section-inner">
        <div className="field-recording" id="try">
          <h2>Send a prompt from your phone</h2>
          <p>Pick a session in Longhouse. The agent keeps working on your computer.</p>
          <AfterHydration fallback={<HeroDemoFallback />}>
            <HeroDemo aria-label="A phone sends prompts to Claude Code on macbook, Codex on devbox and OpenCode on homelab. Each reply appears on both screens." />
          </AfterHydration>
          <small>Recorded terminals with scripted replies.</small>
        </div>
        <details id="live-demo" onToggle={(event) => {
          setLive(event.currentTarget.open);
          if (event.currentTarget.open) trackAcquisitionEvent("sandbox_open");
        }}>
          <summary>Try a real Claude Code session in a sandbox</summary>
          {live && <AfterHydration fallback={<p>Loading the sandbox…</p>}><SteerPlayground /></AfterHydration>}
        </details>
        <details onToggle={(event) => { if (event.currentTarget.open) trackAcquisitionEvent("screenshots_open"); }}>
          <summary>View screenshots of the web app</summary>
          <ProductShowcase />
        </details>
        <details onToggle={(event) => {
          setScene(event.currentTarget.open);
          if (event.currentTarget.open) trackAcquisitionEvent("recording_open");
        }}>
          <summary>Watch a session continue from another room</summary>
          {scene && <AfterHydration fallback={<p>Loading the recording…</p>}><RemoteWorkSceneSection /></AfterHydration>}
        </details>
      </div>
    </section>
  );
}
