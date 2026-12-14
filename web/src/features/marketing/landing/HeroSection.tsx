import { trackAcquisitionEvent } from "../analytics";
import { SELF_HOST_GUIDE_PATH, SIGNUP_URL } from "./links";

export function HeroSection() {
  return (
    <section className="landing-hero landing-section-inner" id="landing-install">
      <div>
        <h1>Longhouse</h1>
        <p>
          Search your coding sessions across agents and machines.
          Start Claude Code or Codex with Longhouse in your terminal, then send the next instruction from your phone.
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
        <small>Free during the hosted alpha. No card required.</small>
      </div>
      <img src="/images/landing/longhouse.webp?v=20261213-1" width="1440" height="576" fetchPriority="high" alt="" />
    </section>
  );
}
