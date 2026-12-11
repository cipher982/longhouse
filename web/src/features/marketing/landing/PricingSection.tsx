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
        "Your existing sessions import; new ones appear as you work",
        "Search and steer from the web or the iPhone app, even when your laptop is asleep",
        "We run and patch the server",
      ],
      note: "Before we ever charge, we will email you, and you can export everything or move to your own machine at any time.",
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
        "Your archive is a SQLite file on your disk",
        "Web UI, CLI, and machine API all included",
        "Apache-2.0, no account required",
      ],
      note: "The Mac and iPhone apps are clients: they connect to your server, they do not run one.",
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
          The server is yours to run, or ours.
        </h2>
        <p className="landing-pricing-subhead">
          Longhouse&rsquo;s server holds your session archive and serves the web
          UI. Run it on your own hardware, or let us host a private one for you,
          free while Longhouse is in alpha. Either way the agents run on your
          machines.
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
                className={`ui-button ui-button--${tier.highlighted ? "primary" : "secondary"} ui-button--lg landing-pricing-cta`}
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
