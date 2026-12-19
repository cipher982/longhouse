import { getLaunchProviderSupportList } from "@/shared/lib/providers";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";
import { trackAcquisitionEvent } from "../analytics";
import { Cabin } from "./Cabin";
import { SELF_HOST_GUIDE_PATH, SIGNUP_URL } from "./links";

export function HeroSection() {
  return (
    <section className="landing-section-inner" id="landing-install">
      <div className="landing-hero">
        <div className="hero-pitch">
          <h1>Run coding agents <em>from your phone.</em></h1>
          <p>
            Longhouse connects to Claude Code and Codex on your computer. See what changed and tell them what to do next.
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
            <a className="hero-demo-link" href="#live-demo" aria-label="Try live demo with Claude Code" onClick={() => {
              const demo = document.querySelector<HTMLDetailsElement>("#live-demo");
              if (demo) demo.open = true;
            }}>
              Try live demo <span aria-hidden="true">↓</span>
            </a>
          </div>
          <small>
            No card required.{" "}
            <a href={SELF_HOST_GUIDE_PATH} onClick={() => trackAcquisitionEvent("self_host_cta_click", {
              surface: "landing", placement: "hero",
            })}>Self-host guide</a>
          </small>
        </div>
        <Cabin />
      </div>
      <a className="hero-agents" href="#providers" aria-label="Compare supported agents">
        {getLaunchProviderSupportList().map(({ id, marketingName }) => (
          <span key={id}>
            <ProviderGlyph provider={id} variant="bare" tone="mono" size={22} />
            <span>{marketingName}</span>
          </span>
        ))}
      </a>
    </section>
  );
}
