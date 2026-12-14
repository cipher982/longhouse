import { Link } from "react-router";
import { PRIVACY_URL, TERMS_URL } from "../landing/links";

export function InfoPageFooter() {
  const currentYear = new Date().getFullYear();

  return (
    <footer className="info-page-footer">
      <p>© {currentYear} Longhouse · Apache-2.0</p>
      <nav className="info-page-footer-nav" aria-label="Footer">
        <Link to="/docs">Docs</Link>
        <Link to="/blog">Blog</Link>
        <a href="https://github.com/cipher982/longhouse" target="_blank" rel="noopener noreferrer">GitHub</a>
        <Link to="/changelog">Changelog</Link>
        <a href={PRIVACY_URL}>Privacy</a>
        <a href={TERMS_URL}>Terms</a>
      </nav>
    </footer>
  );
}
