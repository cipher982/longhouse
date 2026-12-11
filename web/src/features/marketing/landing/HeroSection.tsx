import { lazy, useState } from "react";
import { AfterHydration } from "../AfterHydration";
import { trackAcquisitionEvent } from "../analytics";
import { HeroDemoFallback } from "../hero-demo/HeroDemoFallback";
import { IOS_TESTFLIGHT_URL, SIGNUP_URL } from "./links";

const INSTALL_COMMAND = "curl -fsSL https://get.longhouse.ai/install.sh | bash";
const MAC_DOWNLOAD_URL = "/download/macos";
const DEMO_ARIA_LABEL =
  "Longhouse demo: recorded Claude Code, Codex, and OpenCode sessions dock into one timeline, then the Claude session takes a follow-up from the web";
const HeroDemo = lazy(() =>
  import("../hero-demo/HeroDemo").then(({ HeroDemo: Component }) => ({
    default: Component,
  })),
);

function AppleIcon() {
  return (
    <svg
      className="hero-install-mac-icon"
      width="20"
      height="24"
      viewBox="0 0 814 1000"
      fill="currentColor"
      aria-hidden="true"
    >
      <path d="M788.1 340.9c-5.8 4.5-108.2 62.2-108.2 190.5 0 148.4 130.3 200.9 134.2 202.2-.6 3.2-20.7 71.9-68.7 141.9-42.8 61.6-87.5 123.1-155.5 123.1s-85.5-39.5-164-39.5c-76.5 0-103.7 40.8-165.9 40.8s-105.6-57.8-155.5-127.4c-58.3-81.5-105.4-208.3-105.4-328 0-193.2 125.6-295.6 249.2-295.6 65.7 0 120.5 43.1 161.7 43.1 39.2 0 100.4-45.8 175.1-45.8 28.2 0 130 2.6 197 99.7zm-234.1-187.4c31.3-36.9 53.4-88.1 53.4-139.3 0-7.1-.7-14.3-1.3-20.1-51 1.9-110.7 33.9-147 75.8-28.9 32.6-57.1 84.5-57.1 136.5 0 7.8.7 15.6 1.3 18.2 2.6.6 6.4 1.3 10.3 1.3 45.8-.1 102.5-30.4 140.4-72.4z" />
    </svg>
  );
}

function PhoneIcon() {
  return (
    <svg
      className="hero-install-ios-icon"
      width="20"
      height="24"
      viewBox="0 0 20 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.8"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <rect x="4" y="1.5" width="12" height="21" rx="3" />
      <path d="M8.5 19.5h3" />
    </svg>
  );
}

function CopyIcon({ copied }: { copied: boolean }) {
  if (copied) {
    return (
      <svg
        width="16"
        height="16"
        viewBox="0 0 16 16"
        fill="currentColor"
        aria-hidden="true"
      >
        <path d="M13.78 4.22a.75.75 0 010 1.06l-7.25 7.25a.75.75 0 01-1.06 0L2.22 9.28a.75.75 0 011.06-1.06L6 10.94l6.72-6.72a.75.75 0 011.06 0z" />
      </svg>
    );
  }

  return (
    <svg
      width="16"
      height="16"
      viewBox="0 0 16 16"
      fill="currentColor"
      aria-hidden="true"
    >
      <path d="M0 6.75C0 5.784.784 5 1.75 5h1.5a.75.75 0 010 1.5h-1.5a.25.25 0 00-.25.25v7.5c0 .138.112.25.25.25h7.5a.25.25 0 00.25-.25v-1.5a.75.75 0 011.5 0v1.5A1.75 1.75 0 019.25 16h-7.5A1.75 1.75 0 010 14.25v-7.5z" />
      <path d="M5 1.75C5 .784 5.784 0 6.75 0h7.5C15.216 0 16 .784 16 1.75v7.5A1.75 1.75 0 0114.25 11h-7.5A1.75 1.75 0 015 9.25v-7.5zm1.75-.25a.25.25 0 00-.25.25v7.5c0 .138.112.25.25.25h7.5a.25.25 0 00.25-.25v-7.5a.25.25 0 00-.25-.25h-7.5z" />
    </svg>
  );
}

export function HeroSection() {
  const [copied, setCopied] = useState(false);

  const handleCopy = async () => {
    try {
      await navigator.clipboard.writeText(INSTALL_COMMAND);
    } catch {
      const textarea = document.createElement("textarea");
      textarea.value = INSTALL_COMMAND;
      document.body.appendChild(textarea);
      textarea.select();
      document.execCommand("copy");
      document.body.removeChild(textarea);
    }
    trackAcquisitionEvent("install_command_copy", {
      surface: "landing",
      placement: "hero",
      method: "curl",
    });
    setCopied(true);
    setTimeout(() => setCopied(false), 2000);
  };

  const handleMacDownloadClick = () => {
    trackAcquisitionEvent("mac_download_click", {
      surface: "landing",
      placement: "hero",
      method: "direct_download",
    });
  };

  const handleIosDownloadClick = () => {
    trackAcquisitionEvent("ios_download_click", {
      surface: "landing",
      placement: "hero",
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
          Longhouse connects to coding-agent CLIs already installed on your
          machines and puts every session in one system.{" "}
          <span className="landing-hero-subhead-more">
            Watch from the web. Launch supported agents through Longhouse to
            send instructions, interrupt, and resume, with the controls each
            provider exposes.
          </span>
        </p>

        <div className="hero-install">
          <a
            href={SIGNUP_URL}
            className="hero-install-mac hero-install-hosted"
            onClick={() =>
              trackAcquisitionEvent("hosted_signup_click", {
                surface: "landing",
                placement: "hero",
                plan: "hosted_starter",
              })
            }
          >
            <span className="hero-install-mac-text">
              <span className="hero-install-mac-label">Get started free</span>
              <span className="hero-install-mac-detail">
                Hosted for you · no card needed
              </span>
            </span>
          </a>
          <a
            href={MAC_DOWNLOAD_URL}
            className="hero-install-ios"
            onClick={handleMacDownloadClick}
          >
            <AppleIcon />
            <span className="hero-install-mac-text">
              <span className="hero-install-mac-label">Download for macOS</span>
              <span className="hero-install-ios-detail">
                Free and open source · Apple silicon
              </span>
            </span>
          </a>
          <a
            href={IOS_TESTFLIGHT_URL}
            className="hero-install-ios"
            onClick={handleIosDownloadClick}
          >
            <PhoneIcon />
            <span className="hero-install-mac-text">
              <span className="hero-install-mac-label">Download on iOS</span>
              <span className="hero-install-ios-detail">
                Free beta on TestFlight · iPhone
              </span>
            </span>
          </a>
        </div>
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

      <div className="landing-hero-secondary">
        <div className="hero-install-shell">
          <span className="hero-install-shell-label">
            Linux, WSL, or automation
          </span>
          <button
            type="button"
            className="hero-install-cmd"
            onClick={handleCopy}
            aria-label={`Copy install command: ${INSTALL_COMMAND}`}
          >
            <span className="hero-install-prompt" aria-hidden="true">
              $
            </span>
            <code className="hero-install-text">
              <span>curl -fsSL</span>{" "}
              <span>https://get.longhouse.ai/install.sh | bash</span>
            </code>
            <span className={`hero-install-copy ${copied ? "copied" : ""}`}>
              <CopyIcon copied={copied} />
            </span>
          </button>
        </div>

        <div className="hero-install-extras">
          <a href="/docs" className="hero-install-docs">
            Read the setup guide
          </a>
        </div>
      </div>
    </section>
  );
}
