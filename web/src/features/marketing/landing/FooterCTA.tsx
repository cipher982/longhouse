import { Link } from "react-router";
import { LonghouseLogo } from "@/shared/ui/LonghouseLogo";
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
  const currentYear = new Date().getFullYear();

  return (
    <footer className="landing-footer">
      <div className="landing-section-inner">
        <div className="landing-footer-cta">
          <h2>Connect your first machine</h2>
          <div className="landing-footer-cta-buttons">
            <a
              href={SIGNUP_URL}
              className="field-action"
              onClick={() =>
                trackAcquisitionEvent("hosted_signup_click", {
                  surface: "landing",
                  placement: "footer",
                  plan: "hosted_starter",
                })
              }
            >
              Get Hosted · $20/month
            </a>
            <a
              href={SELF_HOST_GUIDE_PATH}
              onClick={() =>
                trackAcquisitionEvent("self_host_cta_click", {
                  surface: "landing",
                  placement: "footer",
                })
              }
            >
              Self-host guide
            </a>
          </div>
          <p className="landing-footer-subnote">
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
              Mac app (Apple silicon, macOS 14+)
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
            <LonghouseLogo size={32} />
            <span className="landing-footer-name">Longhouse</span>
          </a>

          <nav className="landing-footer-nav" aria-label="Footer">
            <Link to="/docs">Docs</Link>
            <Link to="/blog">Blog</Link>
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
