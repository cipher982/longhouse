import { Link } from "react-router";
import { LonghouseLogo } from "@/shared/ui/LonghouseLogo";
import { usePageMeta } from "@/shared/hooks/usePageMeta";
import { usePublicPageScroll } from "../usePublicPageScroll";
import { InfoPageFooter } from "./InfoPageFooter";
import "./info-pages.css";

interface ChangelogRelease {
  /** The day the tag was published on GitHub Releases. */
  date: string;
  /** A full release tag, so a reader can find it on GitHub Releases. */
  version: `v${number}.${number}.${number}`;
  title: string;
  items: string[];
}

const RELEASES: ChangelogRelease[] = [
  {
    date: "December 30, 2026",
    version: "v0.1.124",
    title: "Opt-in Mac project sync, hosted beta, and expanded agent support",
    items: [
      "Mac app setup now lets you browse local Claude Code and Codex history with no account, then pick which projects sync to your workspace.",
      "Hosted workspaces opened at $20/month with free beta seats available via code LONGHOUSEBETA at checkout.",
      "Expanded provider support across eight coding agents: Claude Code, Codex CLI, Cursor Agent, OpenCode, Pi Agent, Oh My Pi, Antigravity CLI, and Grok Build.",
      "Added live transcript streaming, mid-turn steering, and iPhone TestFlight beta support for active sessions.",
    ],
  },
  {
    date: "December 15, 2026",
    version: "v0.1.105",
    title: "Native Rust Runtime Host and self-hosted packaging",
    items: [
      "Moved the self-hosted Runtime Host and Machine Agent to native Rust binaries with single-command install and SQLite catalog storage.",
      "Added optional local ONNX embeddings for semantic and hybrid recall alongside lexical search.",
      "Added Tailscale plain-HTTP support for private self-hosted servers and explicit opt-in for LAN addresses.",
    ],
  },
  {
    date: "July 24, 2026",
    version: "v0.1.30",
    title: "Unified timeline, Machine API, and cross-machine recall",
    items: [
      "Shipped the web timeline, session detail view, and full-text search across machines and providers.",
      "Published the /api/agents/* Machine API for wall queries, transcript tails, directed inputs, and live steering.",
    ],
  },
];

export default function ChangelogPage() {
  usePublicPageScroll();
  usePageMeta({
    title: "Changelog - Longhouse",
    description:
      "Recent releases and product updates for Longhouse, including Mac app sync, agent integrations, and the native Runtime Host.",
  });

  return (
    <div className="info-page">
      <header className="info-page-header">
        <div className="info-page-header-inner">
          <Link to="/" className="info-page-back">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2">
              <path d="M19 12H5M12 19l-7-7 7-7" />
            </svg>
            Back to Home
          </Link>
          <Link to="/" className="info-page-brand">
            <LonghouseLogo size={28} />
            <span className="info-page-brand-name">Longhouse</span>
          </Link>
        </div>
      </header>

      <main className="info-page-content legal-content">
        <h1 className="info-page-title">Changelog</h1>
        <p className="info-page-subtitle">
          Notable releases and product milestones. Every commit and tagged release is also published on{" "}
          <a href="https://github.com/cipher982/longhouse/releases" target="_blank" rel="noopener noreferrer">
            GitHub Releases
          </a>
          .
        </p>

        <div className="changelog-list">
          {RELEASES.map((release) => (
            <section key={release.version} className="changelog-entry">
              <div className="changelog-entry-meta">
                <span className="changelog-version">{release.version}</span>
                <span className="changelog-date">{release.date}</span>
              </div>
              <h2>{release.title}</h2>
              <ul>
                {release.items.map((item) => (
                  <li key={item}>{item}</li>
                ))}
              </ul>
            </section>
          ))}
        </div>
      </main>

      <InfoPageFooter />
    </div>
  );
}
