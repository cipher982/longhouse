import type { ReactNode } from "react";
import { CheckCircleIcon } from "@/shared/ui/icons";
import { trackAcquisitionEvent } from "../analytics";
import { BILLING_URL, SELF_HOST_GUIDE_PATH, SIGNUP_URL } from "./links";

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

export function PricingSection({ standalone = false }: { standalone?: boolean }) {
  const Heading = standalone ? "h1" : "h2";
  const tiers: PricingTier[] = [
    {
      name: "Hosted",
      callout: "$20/month · Free to try during the alpha",
      description:
        "Start free at yourname.longhouse.ai. No card required. We’ll email you before the alpha ends so you can subscribe or export your history.",
      features: [
        "Launch your workspace and connect an Apple silicon Mac, Linux computer or Windows with WSL",
        "Choose what to upload. Press 2 at setup for new sessions only. Enter selects all history.",
        "6.25 GiB of storage per workspace, including up to 2.5 GiB of imported history",
        "Read your first session in the browser",
      ],
      note: (
        <>
          Already have a workspace? Open <a href={BILLING_URL}>Plan and billing</a> and
          choose <strong>Switch to paid</strong> to keep it after the alpha. Stripe charges
          your card when you subscribe. If you cancel, access ends after the paid month,
          even during the alpha. You have 30 days to resubscribe before we erase your data.
        </>
      ),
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
