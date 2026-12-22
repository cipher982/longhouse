import { trackAcquisitionEvent, useLandingAnalytics } from "../analytics";
import { Navigate, useLocation } from "react-router";
import { useAuth } from "@/features/auth/auth";
import { config } from "@/shared/lib/config";
import { LonghouseLogo } from "@/shared/ui/LonghouseLogo";
import { SampleArchive } from "./SampleArchive";
import { usePublicPageScroll } from "../usePublicPageScroll";
import { useRootUiEffects } from "../useRootUiEffects";
import { usePageMeta } from "@/shared/hooks/usePageMeta";
import { SELF_HOST_GUIDE_PATH, SIGN_IN_URL } from "./links";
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
  const pricingOnly = location.pathname === "/pricing";
  usePageMeta({
    title: pricingOnly ? "Pricing | Longhouse" : "Longhouse | Search and control coding sessions across machines",
    description: pricingOnly
      ? "Start free during the alpha. Hosted costs $20 a month if you subscribe. Self-host for free."
      : "Search Claude Code, Codex CLI, Cursor, OpenCode, Pi, Oh My Pi, Antigravity, and Grok Build sessions across machines. Control the ones you launch with Longhouse from your browser or phone. Self-host or try the free alpha.",
  });

  // Auth only matters when it can redirect us to /timeline. When no redirect
  // is possible (preview route or demo mode), render the
  // marketing page immediately — a slow or unreachable API must never leave
  // visitors on a spinner.
  const isPreviewRoute = location.pathname === "/landing";
  const redirectPossible =
    config.authEnabled && !config.demoMode && !isPreviewRoute && !pricingOnly;

  if (isLoading && redirectPossible) {
    return (
      <div className="landing-loading">
        <LonghouseLogo size={64} className="landing-loading-logo" />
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
          <LonghouseLogo size={31} />
        </a>
        <nav aria-label="Main">
          <a href={pricingOnly ? "/" : "/pricing"}>{pricingOnly ? "Home" : "Pricing"}</a>
          <a href={SELF_HOST_GUIDE_PATH} onClick={() => trackAcquisitionEvent("self_host_cta_click", {
            surface: "landing", placement: "header",
          })}>Self-host</a>
          <a href="/docs">Docs</a>
          <a href={config.demoMode ? SIGN_IN_URL : "/login"}>Sign in</a>
        </nav>
      </header>
      <main className="landing-main">
        {!pricingOnly && (
          <>
            <HeroSection />
            <MachineSurfaceSection />
            <DemoSection />
            <SampleArchive />
            <IntegrationsSection />
          </>
        )}
        <PricingSection standalone={pricingOnly} />
        <TrustSection />
      </main>
      <FooterCTA />
    </div>
  );
}
