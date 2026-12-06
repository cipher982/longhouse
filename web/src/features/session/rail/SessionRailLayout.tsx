/**
 * Layout route for every page that sits beside the session rail: a session,
 * the new-session composer and the empty pane. The rail stays mounted while
 * the user moves between them, so its rows and scroll position hold still.
 */
import { Suspense } from "react";
import { Outlet, useLocation, useParams } from "react-router";
import { Spinner } from "@/shared/ui/Spinner";
import { SessionRailFrame } from "./SessionRail";

export default function SessionRailLayout() {
  const { sessionId } = useParams<{ sessionId: string }>();
  const location = useLocation();
  const from = (location.state as { from?: unknown } | null)?.from;
  const returnTo = typeof from === "string" && from ? from : "/timeline";
  return (
    <SessionRailFrame activeSessionId={sessionId ?? null} returnTo={returnTo}>
      {/* Own boundary: a page chunk loading must not unmount the rail. */}
      <Suspense
        fallback={
          <div className="route-loading">
            <Spinner size="md" label="Loading page" />
          </div>
        }
      >
        <Outlet />
      </Suspense>
    </SessionRailFrame>
  );
}
