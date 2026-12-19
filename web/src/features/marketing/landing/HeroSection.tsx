import { getLaunchProviderSupportList } from "@/shared/lib/providers";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";
import { trackAcquisitionEvent } from "../analytics";
import { Cabin } from "./Cabin";
import { SIGNUP_URL } from "./links";

export function HeroSection() {
  const providers = getLaunchProviderSupportList();
  return (
    <section className="landing-section-inner" id="landing-install">
      <div className="landing-hero">
        <div className="hero-pitch">
          <h1>Longhouse</h1>
          <p>
            Search your coding sessions across agents and computers. Start a session with Longhouse and you can reply from your phone.
          </p>
          <div className="field-actions">
            <a
              href={SIGNUP_URL}
              className="field-action hero-cta"
              onClick={() => trackAcquisitionEvent("hosted_signup_click", {
                surface: "landing", placement: "hero", plan: "hosted_starter",
              })}
            >
              Get started free
            </a>
            <a href="#execution">How it works</a>
          </div>
        </div>
        <Cabin />
      </div>
      <a className="hero-agents" href="#providers" aria-label="Compare supported agents">
        {[providers.slice(0, 3), providers.slice(3)].map((row, index) => (
          <span className="hero-agent-row" key={index}>
            {row.map(({ id, marketingName }) => (
              <span className="hero-agent" key={id} title={marketingName} data-provider={id}>
                <ProviderGlyph
                  provider={id}
                  variant="bare"
                  tone="mono"
                  size={22}
                  style={{ width: "1.45em", height: "1.45em" }}
                />
                <span>{marketingName.replace(/ (CLI|Agent)$/, "")}</span>
              </span>
            ))}
          </span>
        ))}
      </a>
    </section>
  );
}
