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
          <div>
            <h2>From the terminal to your phone</h2>
            <p>Run <code>longhouse claude</code> instead of <code>claude</code>.
              You still type in the same terminal. Open the session on your phone and ask Claude to add a test.
              You’ll see the reply in both places.</p>
            <p>The agent uses your existing account and works on the original machine. Keep that machine awake.</p>
            <small>Recorded terminals with scripted model replies.</small>
          </div>
          <div className="landing-hero-stage">
            <AfterHydration fallback={<HeroDemoFallback />}>
              <HeroDemo aria-label="Recorded sessions join the timeline, then a phone sends a follow-up to Claude Code" />
            </AfterHydration>
          </div>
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
