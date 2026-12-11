import { CheckCircleIcon } from "@/shared/ui/icons";
import { Button } from "@/shared/ui";
import { trackAcquisitionEvent } from "../analytics";
import { SIGNUP_URL } from "./links";

interface PricingTier {
  name: string;
  callout: string;
  description: string;
  features: string[];
  ctaText: string;
  ctaAction: () => void;
  highlighted?: boolean;
}

export function PricingSection() {
  const handleStartFree = () => {
    trackAcquisitionEvent("self_host_cta_click", {
      surface: "landing",
      placement: "pricing",
    });
    document
      .getElementById("landing-install")
      ?.scrollIntoView({ behavior: "smooth" });
  };

  const handleGetHosted = () => {
    trackAcquisitionEvent("hosted_signup_click", {
      surface: "landing",
      placement: "pricing",
      plan: "hosted_starter",
    });
    window.location.href = SIGNUP_URL;
  };

  const tiers: PricingTier[] = [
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
      ctaText: "Download for macOS",
      ctaAction: handleStartFree,
    },
    {
      name: "Hosted",
      callout: "Free during the alpha",
      description:
        "We run a private server for you. No card needed.",
      features: [
        "We run and patch the server; you install the agent where your work runs",
        "Your own address on longhouse.ai",
        "Your history and timeline stay reachable when your laptop is asleep",
        "Same web UI and Mac/Linux clients",
      ],
      ctaText: "Get started free",
      ctaAction: handleGetHosted,
      highlighted: true,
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

              <Button
                variant={tier.highlighted ? "primary" : "secondary"}
                size="lg"
                className="landing-pricing-cta"
                onClick={tier.ctaAction}
              >
                {tier.ctaText}
              </Button>
            </div>
          ))}
        </div>
      </div>
    </section>
  );
}
