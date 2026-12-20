import { Link } from "react-router";
import { LonghouseLogo } from "@/shared/ui/LonghouseLogo";
import { usePageMeta } from "@/shared/hooks/usePageMeta";
import { usePublicPageScroll } from "../usePublicPageScroll";
import { SIGNUP_URL } from "../landing/links";
import { InfoPageFooter } from "./InfoPageFooter";
import "./info-pages.css";

/**
 * The public site's answer for a page that does not exist. It is prerendered
 * to dist/_prerender/404/index.html (web/scripts/prerender.mjs), which the
 * site's server returns with status 404 for any unknown path, and the app
 * renders the same page for an unknown route once it runs.
 */
export default function NotFoundPage() {
  usePublicPageScroll();
  usePageMeta({
    title: "Page not found - Longhouse",
    description: "There is no page at this address. Go to the Longhouse home page, the docs, or sign up.",
  });

  return (
    <div className="info-page">
      <header className="info-page-header">
        <div className="info-page-header-inner">
          <Link to="/" className="info-page-brand">
            <LonghouseLogo size={28} />
            <span className="info-page-brand-name">Longhouse</span>
          </Link>
        </div>
      </header>

      <main className="info-page-content not-found-page">
        <h1 className="info-page-title">Page not found</h1>
        <p className="info-page-subtitle">There is no page at this address. It may have moved or never existed.</p>
        <nav className="not-found-links" aria-label="Where to go instead">
          <Link to="/">Home</Link>
          <Link to="/docs">Docs</Link>
          <a href={SIGNUP_URL}>Sign up</a>
        </nav>
      </main>
      <InfoPageFooter />
    </div>
  );
}
