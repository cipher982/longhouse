import { config } from "@/shared/lib/config";

export type NavItem = {
  label: string;
  href: string;
  testId: string;
  /** Other path prefixes that count as this tab (Settings owns /speed). */
  alsoActiveOn?: readonly string[];
};

const BASE_ITEMS: NavItem[] = [
  { label: "Timeline", href: "/timeline", testId: "global-timeline-tab" },
  { label: "Machines", href: "/machines", testId: "global-machines-tab" },
  { label: "Settings", href: "/settings", testId: "global-settings-tab", alsoActiveOn: ["/speed"] },
];

const DEMO_ITEMS: NavItem[] = [
  { label: "Timeline", href: "/timeline", testId: "global-timeline-tab" },
];

export function getNavItems(): NavItem[] {
  return config.demoMode ? [...DEMO_ITEMS] : [...BASE_ITEMS];
}

export function isNavItemActive(item: NavItem, pathname: string): boolean {
  return [item.href, ...(item.alsoActiveOn ?? [])].some(
    (prefix) => pathname === prefix || pathname.startsWith(`${prefix}/`),
  );
}
