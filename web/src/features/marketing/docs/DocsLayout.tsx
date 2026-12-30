import { useCallback, useEffect, useRef, useState } from "react";
import { Link, NavLink, Outlet, useLocation } from "react-router";
import { LonghouseLogo } from "@/shared/ui/LonghouseLogo";
import { usePublicPageScroll } from "../usePublicPageScroll";
import "./docs.css";

const NAV_SECTIONS = [
  {
    label: "Getting Started",
    items: [
      { to: "/docs", label: "Overview", exact: true },
      { to: "/docs/quickstart", label: "Quick Start" },
      { to: "/docs/search", label: "Search & Recall" },
    ],
  },
  {
    label: "Remote Control",
    items: [
      { to: "/docs/remote-control", label: "Control After Launch" },
      { to: "/docs/cli", label: "CLI Reference" },
      { to: "/docs/api", label: "Machine API" },
    ],
  },
  {
    label: "Setup",
    items: [
      { to: "/docs/integrations", label: "Integrations" },
      { to: "/docs/configuration", label: "Configuration" },
    ],
  },
];

export default function DocsLayout() {
  const location = useLocation();
  usePublicPageScroll();
  const sidebarRef = useRef<HTMLElement | null>(null);
  const [navScroll, setNavScroll] = useState({ left: false, right: false });

  const updateNavScroll = useCallback(() => {
    const el = sidebarRef.current;
    if (!el) return;
    const maxScroll = el.scrollWidth - el.clientWidth;
    const left = maxScroll > 2 && el.scrollLeft > 2;
    const right = maxScroll > 2 && el.scrollLeft < maxScroll - 2;
    setNavScroll((prev) => (prev.left === left && prev.right === right ? prev : { left, right }));
  }, []);

  useEffect(() => {
    const el = sidebarRef.current;
    if (!el) return;
    const activeLink = el.querySelector<HTMLElement>(".docs-sidebar-link.active");
    if (activeLink && el.scrollWidth > el.clientWidth) {
      const targetLeft =
        activeLink.offsetLeft - Math.max(0, (el.clientWidth - activeLink.offsetWidth) / 2);
      el.scrollLeft = Math.max(0, targetLeft);
    }
    updateNavScroll();
  }, [location.pathname, updateNavScroll]);

  useEffect(() => {
    const el = sidebarRef.current;
    if (!el) return;
    updateNavScroll();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(updateNavScroll);
    observer.observe(el);
    return () => observer.disconnect();
  }, [updateNavScroll]);

  return (
    <div className="docs-page">
      <header className="docs-header">
        <div className="docs-header-inner">
          <Link to="/" className="docs-brand">
            <LonghouseLogo size={24} />
            <span className="docs-brand-name">Longhouse</span>
            <span className="docs-brand-sep">/</span>
            <span className="docs-brand-section">Docs</span>
          </Link>
          <div className="docs-header-links">
            <Link to="/blog" className="docs-header-link">
              Blog
            </Link>
            <a
              href="https://github.com/cipher982/longhouse"
              target="_blank"
              rel="noopener noreferrer"
              className="docs-header-link"
            >
              GitHub
            </a>
            <a
              href="https://discord.gg/mekG4Pp5q"
              target="_blank"
              rel="noopener noreferrer"
              className="docs-header-link"
            >
              Discord
            </a>
          </div>
        </div>
      </header>

      <div className="docs-body">
        <div
          className="docs-sidebar-wrap"
          data-scroll-left={navScroll.left ? "true" : undefined}
          data-scroll-right={navScroll.right ? "true" : undefined}
        >
          <nav
            ref={sidebarRef}
            className="docs-sidebar"
            aria-label="Documentation"
            onScroll={updateNavScroll}
          >
            {NAV_SECTIONS.map((section) => (
              <div key={section.label} className="docs-sidebar-group">
                <h4 className="docs-sidebar-label">{section.label}</h4>
                {section.items.map((item) => (
                  <NavLink
                    key={item.to}
                    to={item.to}
                    end={item.exact}
                    className={({ isActive }) =>
                      `docs-sidebar-link ${isActive ? "active" : ""}`
                    }
                  >
                    {item.label}
                  </NavLink>
                ))}
              </div>
            ))}
          </nav>
        </div>

        <main className="docs-content">
          <Outlet />
          <DocsFooterNav currentPath={location.pathname} />
        </main>
      </div>
    </div>
  );
}

/* ---- prev / next navigation ---- */

const FLAT_NAV = NAV_SECTIONS.flatMap((s) => s.items);

function DocsFooterNav({ currentPath }: { currentPath: string }) {
  const idx = FLAT_NAV.findIndex((n) => n.to === currentPath);
  const prev = idx > 0 ? FLAT_NAV[idx - 1] : null;
  const next = idx < FLAT_NAV.length - 1 ? FLAT_NAV[idx + 1] : null;

  if (!prev && !next) return null;

  return (
    <nav className="docs-footer-nav">
      {prev ? (
        <Link to={prev.to} className="docs-footer-nav-link prev">
          <span className="docs-footer-nav-dir">Previous</span>
          <span className="docs-footer-nav-title">{prev.label}</span>
        </Link>
      ) : (
        <span />
      )}
      {next ? (
        <Link to={next.to} className="docs-footer-nav-link next">
          <span className="docs-footer-nav-dir">Next</span>
          <span className="docs-footer-nav-title">{next.label}</span>
        </Link>
      ) : (
        <span />
      )}
    </nav>
  );
}
