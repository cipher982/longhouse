import type { ReactNode } from "react";
import { CheckCircleIcon } from "@/shared/ui/icons";
import { trackAcquisitionEvent } from "../analytics";
import { BETA_CODE, BILLING_URL, SELF_HOST_GUIDE_PATH, SIGNUP_URL } from "./links";

interface PricingTier {
  name: string;
  callout: string;
  description: string;
  offer?: ReactNode;
  features: string[];
  note?: ReactNode;
  ctaText: string;
  // A real link, so the button works before the page hydrates.
  ctaHref: string;
  onCtaClick?: () => void;
  highlighted?: boolean;
}

export function PricingSection({ standalone = false }: { standalone?: boolean }) {
  const Heading = standalone ? "h1" : "h2";
  const tiers: PricingTier[] = [
    {
      name: "Hosted",
      callout: "$20/month",
      description:
        "Choose your address at yourname.longhouse.ai and we’ll set up your workspace after checkout. It costs $20 a month and renews monthly.",
      offer: (
        <>
          Beta testers pay nothing while seats last. Enter code <strong>{BETA_CODE}</strong> at checkout and
          you won’t be charged or asked for a card.
        </>
      ),
      features: [
        "Connect any Apple silicon Mac with macOS 14 or later",
        "Choose which projects sync. The rest never leave your Mac",
        "6.25 GiB of storage per workspace, including up to 2.5 GiB of imported history",
        "Read your first session in the browser",
      ],
      note: (
        <>
          Cancel anytime in <a href={BILLING_URL}>Plan and billing</a>. If you pay monthly, your access ends after the paid month.
          You have 30 days to resubscribe before we erase your data.
        </>
      ),
      ctaText: "Join the free beta",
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
      note: (
        <>
          The Mac and iPhone apps connect to your server. Install the server separately.{" "}
          <a
            href={`${SELF_HOST_GUIDE_PATH}#terminal-demo`}
            onClick={() => trackAcquisitionEvent("self_host_cta_click", {
              surface: "landing",
              placement: "terminal_demo",
            })}
          >
            Try a sample search in the terminal
          </a>
        </>
      ),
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
        <Heading className="landing-pricing-heading">Pricing</Heading>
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
                {tier.offer ? <p className="landing-pricing-offer">{tier.offer}</p> : null}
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
