import { useLandingAnalytics } from "../analytics";
import { Navigate, useLocation } from "react-router";
import { useAuth } from "@/features/auth/auth";
import { config } from "@/shared/lib/config";
import { SwarmLogo } from "@/shared/ui/SwarmLogo";
import { SampleArchive } from "./SampleArchive";
import { usePublicPageScroll } from "../usePublicPageScroll";
import { useRootUiEffects } from "../useRootUiEffects";
import { usePageMeta } from "@/shared/hooks/usePageMeta";
import { SIGN_IN_URL } from "./links";
import "./landing.css";

// Section components
import { HeroSection } from "./HeroSection";
import { MachineSurfaceSection } from "./MachineSurfaceSection";
import { DemoSection } from "./DemoSection";
import { IntegrationsSection } from "./IntegrationsSection";
import { PricingSection } from "./PricingSection";
import { TrustSection } from "./TrustSection";
import { FooterCTA } from "./FooterCTA";

export default function LandingPage() {
  const { isAuthenticated, isLoading } = useAuth();
  const location = useLocation();

  // Enable normal document scrolling (app shell locks root by default)
  usePublicPageScroll();
  useLandingAnalytics(config.demoMode);
  useRootUiEffects(false);
  usePageMeta({
    title: "Longhouse | Search and control coding sessions across machines",
    description:
      "Search Claude Code, Codex CLI, Cursor, OpenCode, Pi, Oh My Pi, and Antigravity sessions across machines. Control them from your browser or phone. Self-host or try the free alpha.",
  });

  // Auth only matters when it can redirect us to /timeline. When no redirect
  // is possible (preview route or demo mode), render the
  // marketing page immediately — a slow or unreachable API must never leave
  // visitors on a spinner.
  const isPreviewRoute = location.pathname === "/landing";
  const redirectPossible =
    config.authEnabled && !config.demoMode && !isPreviewRoute;

  if (isLoading && redirectPossible) {
    return (
      <div className="landing-loading">
        <SwarmLogo size={64} className="landing-loading-logo" />
      </div>
    );
  }

  if (redirectPossible && isAuthenticated) {
    return <Navigate to="/timeline" replace />;
  }

  return (
    <div className="landing-page">
      <header className="field-header landing-section-inner">
        <a className="field-brand" href="/">
          <SwarmLogo size={32} /> Longhouse
        </a>
        <nav aria-label="Main">
          <a href="#sessions">Sessions</a>
          <a href="#steer-playground">Demo</a>
          <a href="#providers">Providers</a>
          <a href="#pricing">Hosting</a>
          <a href="/docs">Docs</a>
        </nav>
        <a href={config.demoMode ? SIGN_IN_URL : "/login"}>Sign in →</a>
      </header>
      <main className="landing-main">
        <HeroSection />
        <SampleArchive />
        <MachineSurfaceSection />
        <DemoSection />
        <IntegrationsSection />
        <PricingSection />
        <TrustSection />
      </main>
      <FooterCTA />
    </div>
  );
}
