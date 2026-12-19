import { useState } from "react";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";
import { Cabin } from "./Cabin";
import { trackAcquisitionEvent } from "../analytics";
import { SELF_HOST_GUIDE_PATH, SIGNUP_URL } from "./links";

// One local interaction before asking for a login or starting the live sandbox.
// Keep the scripted example distinct from the real, metered session below.
function PhoneExample() {
  const [night, setNight] = useState(false);
  return (
    <section className="phone-example" id="try" aria-label="Scripted phone demo">
      <div className="example-source">
        <ProviderGlyph provider="claude" size={21} variant="bare" />
        <strong>Claude Code</strong>
        <span>MacBook / lodge</span>
      </div>
      <div className="example-work" aria-live="polite" aria-atomic="true">
        <p>{night
          ? "Here’s the page in dark mode."
          : "The lodge homepage is ready."}</p>
        <div className="example-page" data-night={night}>
          <div><strong>Pine Lake Lodge</strong><span>{night ? "☾ Night" : "☀ Day"}</span></div>
          <Cabin />
        </div>
        <code>{night ? "✓ theme.css updated" : "index.html · preview"}</code>
      </div>
      <div className="example-composer">
        <span>{night ? "Sent from your phone" : "Send from your phone"}</span>
        <button type="button" onClick={() => {
          if (!night) trackAcquisitionEvent("preview_send");
          setNight(!night);
        }}>
          {night ? "Replay example" : "Add dark mode"}
          <svg aria-hidden="true" viewBox="0 0 24 24" width="20" height="20" fill="none" stroke="currentColor"
            strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
            <path d={night ? "M3 11a9 9 0 1 1 2 7M3 4v7h7" : "M12 20V4m-7 7 7-7 7 7"} />
          </svg>
        </button>
      </div>
    </section>
  );
}

export function HeroSection() {
  return (
    <section className="landing-hero landing-section-inner" id="landing-install">
      <div className="hero-pitch">
        <h1>Steer your coding agents from your phone.</h1>
        <p>
          Claude Code and Codex run on your computer. Start a task, check the changes and send a correction from anywhere.
        </p>
        <div className="field-actions">
          <a
            href={SIGNUP_URL}
            className="field-action hero-cta"
            onClick={() => trackAcquisitionEvent("hosted_signup_click", {
              surface: "landing", placement: "hero", plan: "hosted_starter",
            })}
          >
            Get started free <span aria-hidden="true">→</span>
          </a>
          <a
            href={SELF_HOST_GUIDE_PATH}
            onClick={() => trackAcquisitionEvent("self_host_cta_click", {
              surface: "landing", placement: "hero",
            })}
          >
            Self-host guide
          </a>
        </div>
        <small>Free during the alpha. No card required.</small>
      </div>
      <div className="example-wrap">
        <div className="example-label"><strong>Try it here</strong> <span>Scripted example</span></div>
        <PhoneExample />
        <a className="example-live" href="#live-demo" onClick={() => {
          const demo = document.querySelector<HTMLDetailsElement>("#live-demo");
          if (demo) demo.open = true;
        }}>Try a real Claude Code session ↓</a>
      </div>
    </section>
  );
}
