/**
 * ProductShowcase
 *
 * Tabbed showcase of real product screenshots, regenerated from the current UI
 * with curated fixtures by `make landing-screenshots`.
 *
 * It sits below the fold, so only the visible tab's image loads, lazily; the
 * other tabs fetch theirs when selected.
 */

import { useState } from "react";
import { AppScreenshotFrame } from "./AppScreenshotFrame";

type Tab = "timeline" | "search" | "session";

interface TabConfig {
  id: Tab;
  label: string;
  description: string;
  image: string;
  mobileImage: string;
  alt: string;
}

const tabs: TabConfig[] = [
  {
    id: "timeline",
    label: "Timeline",
    description: "See which agents are working and browse past sessions by project.",
    image: "/images/landing/timeline-preview.webp?v=20260916-1",
    mobileImage: "/images/landing/timeline-preview-mobile.webp?v=20260916-1",
    alt: "Longhouse timeline with live Claude Code, Codex, and Cursor sessions across three machines, and recent history",
  },
  {
    id: "search",
    label: "Search",
    description: "Search for a phrase like “flaky” across machines. Preview a match, copy the excerpt or open the original conversation.",
    image: "/images/landing/search-preview.webp?v=20261213-1",
    mobileImage: "/images/landing/search-preview-mobile.webp?v=20261213-1",
    alt: "Searching for flaky returns past sessions from several providers and machines, weeks apart",
  },
  {
    id: "session",
    label: "Session Detail",
    description: "Read the transcript and check the tool calls. Send a follow-up to a managed session from here.",
    image: "/images/landing/session-detail-preview.webp?v=20260916-1",
    mobileImage: "/images/landing/session-detail-preview-mobile.webp?v=20260916-1",
    alt: "A live Claude Code session: transcript, tool calls, and the composer to steer it",
  },
];

export function ProductShowcase() {
  const [activeTab, setActiveTab] = useState<Tab>("timeline");
  const activeConfig = tabs.find((t) => t.id === activeTab)!;

  return (
    <div className="product-showcase">
      <div className="product-showcase-toolbar">
        <div className="product-showcase-tabs" role="tablist" aria-label="Longhouse session views">
          {tabs.map((tab) => (
            <button
              key={tab.id}
              type="button"
              role="tab"
              aria-selected={activeTab === tab.id}
              aria-controls="product-showcase-panel"
              id={`product-showcase-tab-${tab.id}`}
              className={`product-showcase-tab ${activeTab === tab.id ? "active" : ""}`}
              onClick={() => setActiveTab(tab.id)}
            >
              {tab.label}
            </button>
          ))}
        </div>
        <p className="product-showcase-description">{activeConfig.description}</p>
      </div>

      <div
        className="product-showcase-content"
        id="product-showcase-panel"
        role="tabpanel"
        aria-labelledby={`product-showcase-tab-${activeConfig.id}`}
      >
        <div className="product-showcase-frame">
          <AppScreenshotFrame
            src={activeConfig.image}
            mobileSrc={activeConfig.mobileImage}
            alt={activeConfig.alt}
            title={activeConfig.label}
          />
        </div>
      </div>
    </div>
  );
}
