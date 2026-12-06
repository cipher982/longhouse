import { ApiError } from "@/shared/api/base";

/**
 * Minting or approving a device credential needs a recent sign-in. The server
 * answers 403 with code `reauth_required` for a session that only refreshed.
 */
export function isReauthRequired(error: unknown): boolean {
  if (!(error instanceof ApiError) || error.status !== 403) return false;
  const body = error.body as { detail?: { code?: unknown } } | null;
  return body?.detail?.code === "reauth_required";
}

/** Where to send the person after they sign in again: this page, same query. */
export function reauthReturnTo(location: Pick<Location, "pathname" | "search">): string {
  return `${location.pathname}${location.search}`;
}
