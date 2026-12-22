import { LaunchDraft } from "@/features/launch/LaunchDraft";
import { lazy, Suspense } from "react";
import { useRoutes, Outlet, Navigate } from "react-router";
import Layout from "./Layout";
import LandingPage from "@/features/marketing/landing/LandingPage";
import BlogIndexPage from "@/features/marketing/blog/BlogIndexPage";
import ProviderIntegrationsPostPage from "@/features/marketing/blog/ProviderIntegrationsPostPage";
import LoginPage from "@/features/auth/LoginPage";
import ChangelogPage from "@/features/marketing/legal/ChangelogPage";
import SecurityPage from "@/features/marketing/legal/SecurityPage";
import NotFoundPage from "@/features/marketing/legal/NotFoundPage";
import DemoBanner from "./DemoBanner";
import { AuthGuard } from "@/features/auth/auth";
import { ErrorBoundary } from "./ErrorBoundary";
import { AmbientSessionAttentionCue } from "@/features/timeline/useAmbientSessionAttentionCue";
import {
  usePerformanceMonitoring,
} from "./usePerformance";
import { useWindowActivity } from "@/shared/hooks/useWindowActivity";
import { config } from "@/shared/lib/config";
import { Spinner } from "@/shared/ui/Spinner";
import { loadDocsRoutes, loadMachinesPage, sessionDetailRoute, sessionRailLayoutRoute } from "./routeChunks";

// Pages behind the app shell load on demand. Anonymous visitors to the
// landing, docs and info pages never download them, or the markdown, syntax
// highlighting and drag-and-drop libraries only these pages use.
const ProfilePage = lazy(() => import("@/features/auth/ProfilePage"));
const SettingsPage = lazy(() => import("@/features/auth/SettingsPage"));
const DevicesPage = lazy(() => import("@/features/machines/DevicesPage"));
const DataSettingsPage = lazy(() => import("@/features/auth/DataSettingsPage"));
const MachinesPage = lazy(loadMachinesPage);
const MachineDetailPage = lazy(() => import("@/features/machines/MachineDetailPage"));
const SessionsPage = lazy(() => import("@/features/timeline/SessionsPage"));
const SessionDetailPage = sessionDetailRoute.Component;
const NewSessionPage = lazy(() => import("@/features/launch/NewSessionPage"));
const SessionRailLayout = sessionRailLayoutRoute.Component;
const SessionRailEmptyPane = lazy(() => import("@/features/session/rail/SessionRailEmptyPane"));
const SpeedPage = lazy(() => import("@/features/speed/SpeedPage"));
// The docs are public and prerendered, but most visitors never open them, so
// they are one chunk of their own rather than part of every page's entry.
const DocsRoutes = lazy(loadDocsRoutes);

function RouteLoading() {
  return (
    <div className="route-loading">
      <Spinner size="md" label="Loading page" />
    </div>
  );
}

// Suspense sits inside Layout so the shell (nav, status footer, WebSocket)
// stays mounted while a page chunk loads.
function PageOutlet() {
  return (
    <Suspense fallback={<RouteLoading />}>
      <Outlet />
    </Suspense>
  );
}

type RoutingConfig = {
  demoMode: boolean;
  singleTenant: boolean;
};

// Authenticated app wrapper - wraps all authenticated routes with a single instance
// This prevents remounting Layout/StatusFooter/WebSocket on navigation
function AuthenticatedApp() {
  return (
    <AuthGuard clientId={config.googleClientId}>
      <Layout>
        <AmbientSessionAttentionCue />
        <LaunchDraft><PageOutlet /></LaunchDraft>
      </Layout>
    </AuthGuard>
  );
}

// Demo app wrapper — Layout with DemoBanner, no AuthGuard
function DemoApp() {
  return (
    <>
      <DemoBanner />
      <Layout>
        <AmbientSessionAttentionCue />
        <LaunchDraft><PageOutlet /></LaunchDraft>
      </Layout>
    </>
  );
}

export function buildAppRoutes({ demoMode, singleTenant: _singleTenant }: RoutingConfig) {
  // Public reference pages — shared by demo and normal modes
  const publicInfoRoutes = [
    // Always-available landing page, even on single-tenant instances where "/"
    // goes straight to the timeline. LandingPage skips its auth redirect here.
    {
      path: "/landing",
      element: (
        <ErrorBoundary>
          <LandingPage />
        </ErrorBoundary>
      ),
    },
    {
      path: "/blog",
      element: (
        <ErrorBoundary>
          <BlogIndexPage />
        </ErrorBoundary>
      ),
    },
    {
      path: "/blog/provider-integrations",
      element: (
        <ErrorBoundary>
          <ProviderIntegrationsPostPage />
        </ErrorBoundary>
      ),
    },
    {
      path: "/login",
      element: (
        <ErrorBoundary>
          <LoginPage />
        </ErrorBoundary>
      ),
    },
    {
      path: "/docs/*",
      element: (
        <ErrorBoundary>
          <DocsRoutes />
        </ErrorBoundary>
      ),
    },
    {
      path: "/changelog",
      element: (
        <ErrorBoundary>
          <ChangelogPage />
        </ErrorBoundary>
      ),
    },
    {
      path: "/pricing",
      element: (
        <ErrorBoundary>
          <LandingPage />
        </ErrorBoundary>
      ),
    },
    {
      path: "/security",
      element: (
        <ErrorBoundary>
          <SecurityPage />
        </ErrorBoundary>
      ),
    },
  ];

  const demoRoutes = [
    // Marketing / public pages
    {
      path: "/",
      element: (
        <ErrorBoundary>
          <LandingPage />
        </ErrorBoundary>
      ),
    },
    ...publicInfoRoutes,
    // Demo timeline — wrapped in Layout with DemoBanner, no AuthGuard
    {
      element: <DemoApp />,
      children: [
        {
          path: "/timeline",
          element: (
            <ErrorBoundary>
              <SessionsPage />
            </ErrorBoundary>
          ),
        },
        // Pages beside the session rail share one layout so the rail stays
        // mounted (rows and scroll hold still) as the user moves between them.
        {
          element: <SessionRailLayout />,
          children: [
            {
              path: "/timeline/new",
              element: (
                <ErrorBoundary>
                  <NewSessionPage />
                </ErrorBoundary>
              ),
            },
            {
              path: "/timeline/done",
              element: (
                <ErrorBoundary>
                  <SessionRailEmptyPane />
                </ErrorBoundary>
              ),
            },
            {
              path: "/timeline/:sessionId",
              element: (
                <ErrorBoundary>
                  <SessionDetailPage />
                </ErrorBoundary>
              ),
            },
          ],
        },
        {
          path: "/demo",
          element: <Navigate to="/timeline" replace />,
        },
      ],
    },
    // Anything else is a missing page. The public site's server answers it
    // with the prerendered copy of this page and status 404, so a bad link
    // says so instead of silently landing on the home page.
    {
      path: "*",
      element: (
        <ErrorBoundary>
          <NotFoundPage />
        </ErrorBoundary>
      ),
    },
  ];

  // Single-tenant instances (provisioned by control plane) skip marketing pages entirely.
  // Root "/" goes straight to the authenticated app — timeline is the home page.
  const marketingRoutes = config.singleTenant
    ? []
    : [
        // Root: landing page for visitors, auto-redirects authenticated users to /timeline
        {
          path: "/",
          element: (
            <ErrorBoundary>
              <LandingPage />
            </ErrorBoundary>
          ),
        },
  ];

  return (
    demoMode
      ? demoRoutes
      : [
          ...marketingRoutes,
          ...publicInfoRoutes,
          // Authenticated routes - nested under a single AuthenticatedApp wrapper
          {
            element: <AuthenticatedApp />,
            children: [
              // Single-tenant: "/" goes straight to timeline (no landing page)
              ...(config.singleTenant
                ? [
                    {
                      path: "/",
                      element: <Navigate to="/timeline" replace />,
                    },
                  ]
                : []),
              {
                path: "/profile",
                element: (
                  <ErrorBoundary>
                    <ProfilePage />
                  </ErrorBoundary>
                ),
              },
              {
                path: "/settings",
                element: (
                  <ErrorBoundary>
                    <SettingsPage />
                  </ErrorBoundary>
                ),
              },
              {
                path: "/settings/devices",
                element: (
                  <ErrorBoundary>
                    <DevicesPage />
                  </ErrorBoundary>
                ),
              },
              {
                path: "/settings/data",
                element: (
                  <ErrorBoundary>
                    <DataSettingsPage />
                  </ErrorBoundary>
                ),
              },
              // Health folded into Machines (2026-10).
              {
                path: "/health",
                element: <Navigate to="/machines" replace />,
              },
              {
                path: "/observability",
                element: <Navigate to="/machines" replace />,
              },
              {
                path: "/machines",
                element: (
                  <ErrorBoundary>
                    <MachinesPage />
                  </ErrorBoundary>
                ),
              },
              {
                path: "/machines/:deviceId",
                element: (
                  <ErrorBoundary>
                    <MachineDetailPage />
                  </ErrorBoundary>
                ),
              },
              {
                path: "/speed",
                element: (
                  <ErrorBoundary>
                    <SpeedPage />
                  </ErrorBoundary>
                ),
              },
              {
                path: "/timeline",
                element: (
                  <ErrorBoundary>
                    <SessionsPage />
                  </ErrorBoundary>
                ),
              },
              // Pages beside the session rail share one layout so the rail stays
              // mounted (rows and scroll hold still) as the user moves between them.
              {
                element: <SessionRailLayout />,
                children: [
                  {
                    path: "/timeline/new",
                    element: (
                      <ErrorBoundary>
                        <NewSessionPage />
                      </ErrorBoundary>
                    ),
                  },
                  {
                    path: "/timeline/done",
                    element: (
                      <ErrorBoundary>
                        <SessionRailEmptyPane />
                      </ErrorBoundary>
                    ),
                  },
                  {
                    path: "/timeline/:sessionId",
                    element: (
                      <ErrorBoundary>
                        <SessionDetailPage />
                      </ErrorBoundary>
                    ),
                  },
                  {
                    path: "/sessions/:sessionId",
                    element: (
                      <ErrorBoundary>
                        <SessionDetailPage />
                      </ErrorBoundary>
                    ),
                  },
                ],
              },
              {
                path: "/sessions",
                element: <Navigate to="/timeline" replace />,
              },
            ],
          },
          // Fallback for unknown SPA routes - send to landing page
          // NOTE: Static files (.html, .js, etc.) are served by Vite before reaching React Router
          {
            path: "*",
            element: <Navigate to="/" replace />,
          },
        ]
  );
}

export default function App() {
  // Keep `<html data-window-activity>` live across every route for CSS/rAF gating.
  useWindowActivity();
  // Performance monitoring
  usePerformanceMonitoring("App", { includeBundleSizeWarning: true });

  const routes = useRoutes(
    buildAppRoutes({ demoMode: config.demoMode, singleTenant: config.singleTenant }),
  );

  // Catches the public pages that load on demand (the docs). It is always
  // mounted, so a link from the landing page keeps showing the landing page
  // while the chunk loads instead of a spinner, and a prerendered page that
  // suspends while hydrating keeps its server HTML.
  return <Suspense fallback={<RouteLoading />}>{routes}</Suspense>;
}
