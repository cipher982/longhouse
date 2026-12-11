import { lazy } from "react";
import { AfterHydration } from "../AfterHydration";
import { trackAcquisitionEvent } from "../analytics";
import { HeroDemoFallback } from "../hero-demo/HeroDemoFallback";
import {
  IOS_TESTFLIGHT_URL,
  MAC_DOWNLOAD_URL,
  SELF_HOST_GUIDE_PATH,
  SIGNUP_URL,
} from "./links";

const DEMO_ARIA_LABEL =
  "Longhouse demo: recorded Claude Code, Codex, and OpenCode sessions dock into one timeline, then the Claude session takes a follow-up from the web";
const HeroDemo = lazy(() =>
  import("../hero-demo/HeroDemo").then(({ HeroDemo: Component }) => ({
    default: Component,
  })),
);

export function HeroSection() {
  const handleMacDownloadClick = () => {
    trackAcquisitionEvent("mac_download_click", {
      surface: "landing",
      placement: "hero_steps",
      method: "direct_download",
    });
  };

  const handleIosDownloadClick = () => {
    trackAcquisitionEvent("ios_download_click", {
      surface: "landing",
      placement: "hero_steps",
      method: "testflight",
    });
  };

  return (
    <section className="landing-hero" id="landing-install">
      <div className="landing-hero-content">
        <p className="landing-hero-kicker">
          Claude Code <span>/</span> Codex CLI <span>/</span> Cursor Agent{" "}
          <span>/</span> OpenCode
        </p>

        <h1 className="landing-hero-headline">
          Remote control for{" "}
          <span className="gradient-text">your coding agents.</span>
        </h1>

        <p className="landing-hero-subhead">
          Every coding-agent session from all your computers, in one place you
          can search and steer from the web or your phone.
        </p>

        <a
          href={SIGNUP_URL}
          className="hero-cta"
          onClick={() =>
            trackAcquisitionEvent("hosted_signup_click", {
              surface: "landing",
              placement: "hero",
              plan: "hosted_starter",
            })
          }
        >
          <span className="hero-cta-label">Get started free</span>
          <span className="hero-cta-detail">We host it for you · no card</span>
        </a>

        <div className="hero-steps">
          <h2 className="hero-steps-heading">How it works</h2>
          <ol className="hero-steps-list">
            <li>
              <span className="hero-step-num" aria-hidden="true">1</span>
              <p>
                <strong>Create your free Longhouse.</strong> Sign up, verify
                your email, then launch it from your dashboard. It lives at{" "}
                <code>yourname.longhouse.ai</code>.
              </p>
            </li>
            <li>
              <span className="hero-step-num" aria-hidden="true">2</span>
              <p>
                <strong>Connect each computer you code on.</strong> Run the one
                Terminal command shown once your Longhouse is running. Your
                Claude Code, Codex, Cursor and OpenCode sessions sync.{" "}
                <a
                  href={MAC_DOWNLOAD_URL}
                  className="hero-step-link"
                  onClick={handleMacDownloadClick}
                >
                  Mac app (Apple silicon, macOS 14+)
                </a>
              </p>
            </li>
            <li>
              <span className="hero-step-num" aria-hidden="true">3</span>
              <p>
                <strong>Open it anywhere.</strong> Search and steer your
                sessions from the web or your iPhone.{" "}
                <a
                  href={IOS_TESTFLIGHT_URL}
                  className="hero-step-link"
                  onClick={handleIosDownloadClick}
                >
                  iPhone beta
                </a>
              </p>
            </li>
          </ol>
        </div>

        <p className="hero-selfhost">
          Rather run it yourself? Longhouse is open source.{" "}
          <a
            href={SELF_HOST_GUIDE_PATH}
            onClick={() =>
              trackAcquisitionEvent("self_host_cta_click", {
                surface: "landing",
                placement: "hero",
              })
            }
          >
            Self-host guide
          </a>
        </p>
      </div>

      <div className="landing-hero-stage">
        <div className="landing-hero-glow" aria-hidden="true" />
        <AfterHydration fallback={<HeroDemoFallback />}>
          <HeroDemo aria-label={DEMO_ARIA_LABEL} />
        </AfterHydration>
        <p className="landing-hero-video-note">
          Real provider CLIs replayed from recordings, with scripted model
          responses. No live model runs in this hero demo.
        </p>
      </div>
    </section>
  );
}
