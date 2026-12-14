import type { ReactNode } from "react";
import { CheckCircleIcon } from "@/shared/ui/icons";
import { trackAcquisitionEvent } from "../analytics";
import { SELF_HOST_GUIDE_PATH, SIGNUP_URL } from "./links";

interface PricingTier {
  name: string;
  callout: string;
  description: string;
  features: string[];
  note?: ReactNode;
  ctaText: string;
  // A real link, so the button works before the page hydrates.
  ctaHref: string;
  onCtaClick?: () => void;
  highlighted?: boolean;
}

export function PricingSection() {
  const tiers: PricingTier[] = [
    {
      name: "Hosted",
      callout: "Free during the alpha",
      description:
        "We run a private Longhouse for you at yourname.longhouse.ai. No card needed.",
      features: [
        "Sign up, launch it from your dashboard, then run one Terminal command on each computer you code on",
        "Choose which history to upload during setup",
        "Read synced history while your computer sleeps",
        "We run and patch the server",
      ],
      note: "We’ll email you before we start charging. You can export your history or move to your own server.",
      ctaText: "Get started free",
      ctaHref: SIGNUP_URL,
      onCtaClick: () =>
        trackAcquisitionEvent("hosted_signup_click", {
          surface: "landing",
          placement: "pricing",
          plan: "hosted_starter",
        }),
      highlighted: true,
    },
    {
      name: "Self-Hosted",
      callout: "Free",
      description: "Run the server on hardware you already own.",
      features: [
        "Start on your laptop, move it to a Mac mini, home server, or VPS later",
        "Your server stores the transcripts on your disk",
        "Web UI, CLI, and machine API all included",
        "Apache-2.0, no account required",
      ],
      note: "The Mac and iPhone apps connect to your server. Install the server separately.",
      ctaText: "Read the self-host guide",
      ctaHref: SELF_HOST_GUIDE_PATH,
      onCtaClick: () =>
        trackAcquisitionEvent("self_host_cta_click", {
          surface: "landing",
          placement: "pricing",
        }),
    },
  ];

  return (
    <section id="pricing" className="landing-pricing">
      <div className="landing-section-inner">
        <h2 className="landing-pricing-heading">
          Where your transcripts live
        </h2>
        <p className="landing-pricing-subhead">
          The server stores your session archive. Your agents run on your computers either way.
        </p>

        <div className="landing-pricing-grid">
          {tiers.map((tier, index) => (
            <div
              key={index}
              className={`landing-pricing-card ${tier.highlighted ? "highlighted" : ""}`}
            >
              <div className="landing-pricing-header">
                <h3 className="landing-pricing-name">{tier.name}</h3>
                <p className="landing-pricing-callout">{tier.callout}</p>
                <p className="landing-pricing-description">
                  {tier.description}
                </p>
              </div>

              <ul className="landing-pricing-features">
                {tier.features.map((feature, featureIndex) => (
                  <li key={featureIndex}>
                    <CheckCircleIcon
                      width={18}
                      height={18}
                      className="landing-pricing-check"
                    />
                    {feature}
                  </li>
                ))}
              </ul>

              {tier.note ? (
                <p className="landing-pricing-note">{tier.note}</p>
              ) : null}

              <a
                href={tier.ctaHref}
                className="landing-pricing-cta"
                onClick={tier.onCtaClick}
              >
                {tier.ctaText}
              </a>
            </div>
          ))}
        </div>
      </div>
    </section>
  );
}
