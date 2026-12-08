import clsx from "clsx";
import { Link, useLocation } from "react-router";
import "./settings-tabs.css";

/** The pages behind the Settings tab. Speed is a diagnostics page for whoever
 * runs this Longhouse, so it lives here rather than in the main navigation. */
export const SETTINGS_TABS = [
  { label: "Devices", href: "/settings/devices" },
  { label: "Your data", href: "/settings/data" },
  { label: "Speed", href: "/speed" },
] as const;

export function SettingsTabs() {
  const { pathname } = useLocation();
  return (
    <nav className="settings-tabs" aria-label="Settings">
      {SETTINGS_TABS.map(({ label, href }) => {
        const active = pathname === href || pathname.startsWith(`${href}/`);
        return (
          <Link
            key={href}
            to={href}
            className={clsx("settings-tab", active && "settings-tab--active")}
            aria-current={active ? "page" : undefined}
          >
            {label}
          </Link>
        );
      })}
    </nav>
  );
}
