import { Link } from "react-router";
import { SwarmLogo } from "@/shared/ui/SwarmLogo";
import { Button } from "@/shared/ui";
import { trackAcquisitionEvent } from "../analytics";
import {
  IOS_TESTFLIGHT_URL,
  MAC_DOWNLOAD_URL,
  PRIVACY_URL,
  SELF_HOST_GUIDE_PATH,
  SIGNUP_URL,
  TERMS_URL,
} from "./links";

export function FooterCTA() {
  const handleGetStarted = () => {
    trackAcquisitionEvent("hosted_signup_click", {
      surface: "landing",
      placement: "footer",
      plan: "hosted_starter",
    });
    window.location.assign(SIGNUP_URL);
  };

  const handleSelfHost = () => {
    trackAcquisitionEvent("self_host_cta_click", {
      surface: "landing",
      placement: "footer",
    });
    window.location.assign(SELF_HOST_GUIDE_PATH);
  };

  const currentYear = new Date().getFullYear();

  return (
    <footer className="landing-footer">
      <div className="landing-section-inner">
        <div className="landing-footer-cta">
          <h2 className="landing-footer-quote">Start steering the agents you already run.</h2>
          <p className="landing-footer-cta-copy">
            Sign up for a free Longhouse, run the one Terminal command we show
            you on each computer you code on, then open your sessions from the
            web or your iPhone.
          </p>
          <div className="landing-footer-cta-buttons">
            <Button variant="primary" size="lg" onClick={handleGetStarted}>
              Get started free
            </Button>
            <Button variant="secondary" size="lg" onClick={handleSelfHost}>
              Self-host guide
            </Button>
          </div>
          <p className="landing-footer-subnote">
            Apps:{" "}
            <a
              href={MAC_DOWNLOAD_URL}
              onClick={() =>
                trackAcquisitionEvent("mac_download_click", {
                  surface: "landing",
                  placement: "footer",
                  method: "direct_download",
                })
              }
            >
              Mac app
            </a>{" "}
            ·{" "}
            <a
              href={IOS_TESTFLIGHT_URL}
              onClick={() =>
                trackAcquisitionEvent("ios_download_click", {
                  surface: "landing",
                  placement: "footer",
                  method: "testflight",
                })
              }
            >
              iPhone beta on TestFlight
            </a>
          </p>
        </div>

        <div className="landing-footer-links">
          <a href="/" className="landing-footer-brand">
            <SwarmLogo size={32} />
            <span className="landing-footer-name">Longhouse</span>
          </a>

          <nav className="landing-footer-nav" aria-label="Footer">
            <Link to="/docs">Docs</Link>
            <a href="https://github.com/cipher982/longhouse" target="_blank" rel="noopener noreferrer">GitHub</a>
            <Link to="/changelog">Changelog</Link>
            <Link to="/security">Security</Link>
            <a href={PRIVACY_URL}>Privacy</a>
            <a href={TERMS_URL}>Terms</a>
            <a href="mailto:support@longhouse.ai">Contact</a>
          </nav>
        </div>

        <div className="landing-footer-bottom">
          <p>© {currentYear} Longhouse · Apache-2.0</p>
        </div>
      </div>
    </footer>
  );
}
