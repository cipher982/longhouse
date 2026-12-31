/**
 * Device Tokens Settings Page.
 *
 * Allows users to create and manage device tokens for CLI authentication.
 * Tokens are used by native `longhouse auth` to authenticate
 * with this Longhouse instance.
 */

import { copyToClipboard } from "@/shared/lib/clipboard";
import { useState, type FormEvent } from "react";
import { Link } from "react-router";
import { createPortal } from "react-dom";
import { useMutation } from "@tanstack/react-query";
import {
  useDeviceTokens,
  useCreateDeviceToken,
  useRevokeMachine,
} from "./useDeviceTokens";
import { createDeviceConnectCode, type DeviceTokenCreated } from "@/shared/api/devices";
import { useReadinessFlag } from "@/shared/lib/readiness-contract";
import { SectionHeader, EmptyState, Button, Badge, PageShell, Spinner } from "@/shared/ui";
import { useConfirm } from "@/shared/ui/confirm";
import { useEscapeKey } from "@/shared/hooks/useEscapeKey";
import { parseUTC } from "@/shared/lib/dateUtils";
import { useAuth } from "@/features/auth/auth";
import { CHOOSE_PROJECTS_IN_APP, connectMachineCommand, connectServerCommand, insecureHttpNote } from "./connectCommands";
import { isReauthRequired, reauthReturnTo } from "./reauth";
import "./DevicesPage.css";
import { SettingsTabs } from "@/app/navigation/SettingsTabs";
import { errorDetails } from "@/shared/ui/errorDetails";

function formatDate(iso: string | null): string {
  if (!iso) return "Never";
  const d = parseUTC(iso);
  const now = new Date();
  const diffMs = now.getTime() - d.getTime();
  const diffMins = Math.floor(diffMs / 60000);
  const diffHours = Math.floor(diffMs / 3600000);
  const diffDays = Math.floor(diffMs / 86400000);

  if (diffMins < 1) return "Just now";
  if (diffMins < 60) return `${diffMins}m ago`;
  if (diffHours < 24) return `${diffHours}h ago`;
  if (diffDays < 7) return `${diffDays}d ago`;
  return d.toLocaleDateString();
}

/** How long a loopback handoff may take before the page reports it failed. */
const HANDOFF_STALL_MS = 5000;

// `reason` codes the CLI's loopback listener sends back with connected=0
// (`ConnectFailure` in engine/src/longhouse.rs). Unknown codes get the
// generic line.
const CONNECT_FAILURE_REASONS: Record<string, string> = {
  redeem_failed: "This approval expired or was already used.",
  token_rejected: "The new device token was not accepted by this Longhouse.",
  identity_unresolved: "This Longhouse could not say which device the new token belongs to.",
  device_mismatch: "The new token belongs to a different device name than the one the CLI asked for.",
  store_failed: "The CLI could not save the new credentials on that device.",
  history_belongs_to_another_device:
    "That computer's upload history belongs to another machine. Run the command the terminal printed to keep it or start fresh.",
};

export default function DevicesPage() {
  const [showCreateModal, setShowCreateModal] = useState(false);
  useEscapeKey(() => setShowCreateModal(false), showCreateModal);
  const [deviceName, setDeviceName] = useState("");
  const [copyStatus, setCopyStatus] = useState("");
  const [newToken, setNewToken] = useState<DeviceTokenCreated | null>(null);
  const [handoffStalled, setHandoffStalled] = useState(false);

  const createToken = useCreateDeviceToken();
  const auth = useAuth();
  const revokeMachine = useRevokeMachine();
  const confirm = useConfirm();
  // `longhouse auth` opens this page with a loopback callback, a state and a
  // PKCE challenge. A request without a challenge comes from a CLI older than
  // the code exchange; it gets told to update rather than a dead button.
  const connectRequest = (() => {
    const params = new URLSearchParams(window.location.search);
    if (params.get("connect") !== "1") return null;
    const callback = params.get("callback");
    const state = params.get("state");
    const device = params.get("device");
    const challenge = params.get("challenge");
    if (!callback || !state || !device) return null;
    try {
      const url = new URL(callback);
      if (url.protocol !== "http:" || url.hostname !== "127.0.0.1" || url.pathname !== "/connected") return null;
      return { callback: url, state, device, challenge };
    } catch {
      return null;
    }
  })();

  // The CLI answers the loopback visit with a 303 back to this page once it
  // has redeemed, validated and stored its token (connected=1), or with
  // connected=0 and a fixed reason code. Only known codes pick text here, so
  // a crafted link cannot put its own words on this page.
  const connectOutcome = (() => {
    const params = new URLSearchParams(window.location.search);
    const value = params.get("connected");
    if (value === "1") return { ok: true as const };
    if (value === "0") return { ok: false as const, reason: CONNECT_FAILURE_REASONS[params.get("reason") ?? ""] };
    return null;
  })();

  // The approving browser is on the computer being connected.
  const onMac = /Macintosh/.test(navigator.userAgent);

  const { data, isLoading, error } = useDeviceTokens({ enabled: !connectRequest && !connectOutcome });

  // Ready signal for tests
  useReadinessFlag({ ready: !isLoading });

  // Approve the waiting CLI. The browser never holds a device token: the
  // Runtime Host returns a one-time code bound to the CLI's PKCE challenge,
  // and the page hands that code to the loopback listener as a top-level GET
  // navigation. The CLI redeems code + verifier for the token itself, so
  // nothing is minted unless the process that started the flow collects it.
  //
  // Why a navigation: this origin's CSP (`form-action 'self'`) blocks a form
  // POST to the loopback in every engine, and fetch/XHR to http://127.0.0.1
  // from https is blocked as mixed content (WebKit) or by private-network
  // access (Chromium). A top-level GET is exempt from both. The code in that
  // URL is single-use, expires in minutes and is worthless without the
  // verifier, and the listener's 303 replaces the entry anyway.
  const connectDevice = useMutation({
    mutationFn: (request: NonNullable<typeof connectRequest>) =>
      createDeviceConnectCode({ device_id: request.device, code_challenge: request.challenge ?? "" }),
    onSuccess: ({ code }, request) => {
      const target = new URL(request.callback);
      target.search = new URLSearchParams({ state: request.state, code }).toString();
      window.location.replace(target.toString());
      // A successful handoff unloads this page. Still here means the browser
      // could not reach the CLI (it exited, or the port is gone), and some
      // engines fail that navigation without showing any error page.
      window.setTimeout(() => setHandoffStalled(true), HANDOFF_STALL_MS);
    },
  });

  // A fresh sign-in is what proves the owner is here. Sign out, then come back
  // to this exact page (the `longhouse auth` query included) through login.
  const signInAgain = async () => {
    const returnTo = reauthReturnTo(window.location);
    if (!(await auth.logout())) return;
    window.location.assign(`/login?return_to=${encodeURIComponent(returnTo)}`);
  };

  const handleCreate = (e: FormEvent) => {
    e.preventDefault();
    if (!deviceName.trim()) return;

    createToken.mutate(
      { device_id: deviceName.trim() },
      {
        onSuccess: (created) => {
          setCopyStatus("");
          setNewToken(created);
          setShowCreateModal(false);
          setDeviceName("");
        },
      }
    );
  };

  const handleRevoke = async (deviceId: string) => {
    const confirmed = await confirm({
      title: `Revoke "${deviceId}"?`,
      message:
        "This revokes every token issued to this device name. The machine agent on it stops shipping sessions, and reconnecting needs a new approval. This cannot be undone.",
      confirmLabel: "Revoke machine",
      cancelLabel: "Keep",
      variant: "danger",
    });

    if (!confirmed) return;
    revokeMachine.mutate(deviceId);
  };

  const handleCopy = async (text: string, label: string) => {
    setCopyStatus(await copyToClipboard(text) ? `${label} copied.` : `Select the ${label.toLowerCase()} and copy it manually.`);
  };

  // The installer opens a separate browser tab. Keep it focused on approval,
  // even if the independent token management screen is unavailable.
  if (connectRequest || connectOutcome) {
    return (
      <PageShell size="narrow" className="devices-page-container">
        {connectOutcome && (
          <div className="device-setup" role="status">
            <h1>{connectOutcome.ok ? "Device connected" : "Device connection failed"}</h1>
            <p className="token-reveal-hint">
              {connectOutcome.ok
                ? onMac
                  ? "Next, choose which projects sync in the Longhouse app. Nothing uploads until you do."
                  : "Let setup finish on your computer. Open the timeline to see your sessions as they arrive or start a new one."
                : `${connectOutcome.reason ?? "The device could not finish connecting."} Check the terminal where you ran longhouse auth, then run it again.`}
            </p>
            {connectOutcome.ok && onMac && <a className="device-setup-link" href={CHOOSE_PROJECTS_IN_APP}>Choose projects in the app</a>}
            {connectOutcome.ok && <Link className="device-setup-link" to="/timeline" state={{ setupApproved: true }}>Open timeline</Link>}
          </div>
        )}

        {!connectOutcome && connectRequest && !connectRequest.challenge && (
          <div className="device-setup" role="alert">
            <h1>Update Longhouse on {connectRequest.device}</h1>
            <p className="token-reveal-hint">
              That Longhouse CLI is too old to connect through this page. Update it, then run longhouse auth again.
            </p>
          </div>
        )}

        {!connectOutcome && connectRequest?.challenge && (
          <div className="device-setup">
            <h1>Connect {connectRequest.device}</h1>
            <p className="token-reveal-hint">Only approve this request if you started setup on this computer. You can then run agents on this machine from Longhouse. You choose on that computer which sessions sync.</p>
            <Button
              variant="primary"
              onClick={() => connectDevice.mutate(connectRequest)}
              disabled={connectDevice.isPending || connectDevice.isSuccess}
            >
              {handoffStalled
                ? "Not connected"
                : connectDevice.isPending || connectDevice.isSuccess
                  ? "Connecting…"
                  : "Connect this device"}
            </Button>
            {handoffStalled && (
              <p className="token-reveal-hint" role="alert">
                This browser could not reach longhouse auth on {connectRequest.device}. Make sure it is still running in
                your terminal; if it exited, run it again. No token was created.
              </p>
            )}
            {connectDevice.isError && !isReauthRequired(connectDevice.error) && (
              <p className="token-reveal-hint" role="alert">
                Could not approve this device: {connectDevice.error.message}. Try again, or run longhouse auth again.
              </p>
            )}
            {connectDevice.isError && isReauthRequired(connectDevice.error) && (
              <div className="token-reveal-hint" role="alert">
                <p>Sign in again to connect {connectRequest.device}. This keeps a stolen browser session from adding a device.</p>
                <Button onClick={signInAgain}>Sign in again</Button>
              </div>
            )}
          </div>
        )}
      </PageShell>
    );
  }

  if (error) {
    return (
      <PageShell size="narrow" className="devices-page-container">
        <EmptyState
          variant="error"
          title="Couldn't load your devices"
          description="Longhouse couldn't read your device list. Reload the page to try again."
          details={errorDetails(error)}
        />
      </PageShell>
    );
  }

  const tokens = data?.tokens ?? [];

  return (
    <PageShell size="narrow" className="devices-page-container">
      <SettingsTabs />
      <SectionHeader
        title="Devices"
        description="Each machine or script that talks to this Longhouse signs in with its own token. Revoke a device to cut it off."
      />

      {/* Newly created token — shown once */}
      {newToken && (
        <div className="token-reveal">
          <div className="token-reveal-header">
            <h4>Token created for {newToken.device_id}</h4>
            <Button variant="ghost" size="sm" onClick={() => setNewToken(null)}>
              Dismiss
            </Button>
          </div>
          <div className="token-reveal-value">
            <code>{newToken.token}</code>
            <Button variant="secondary" size="sm" onClick={() => handleCopy(newToken.token, "Token")}>
              Copy
            </Button>
          </div>
          <p className="token-reveal-hint">
            Copy this token now. It won't be shown again.
          </p>
          {/* A server has no browser for `longhouse auth` approval, so hand it
              one line that installs, connects, and starts the Machine Agent. */}
          <p className="token-reveal-hint">To connect a Linux server or VPS, run this one line on it:</p>
          <div className="token-reveal-value" data-testid="connect-server-command">
            <code>{connectServerCommand(newToken.device_id, newToken.token)}</code>
            <Button variant="secondary" size="sm" onClick={() => handleCopy(connectServerCommand(newToken.device_id, newToken.token), "Command")}>
              Copy
            </Button>
          </div>
          <div role="status">{copyStatus}</div>
          {insecureHttpNote() && (
            <p className="token-reveal-hint" data-testid="insecure-http-note">
              {insecureHttpNote()}
            </p>
          )}
        </div>
      )}

      <div className="devices-section">
        <div className="devices-toolbar">
          <Button
            variant="primary"
            aria-haspopup="dialog"
            data-testid="devices-create-token"
            onClick={() => setShowCreateModal(true)}
          >
            + Create server command
          </Button>
        </div>

        {isLoading ? (
          <EmptyState
            icon={<Spinner size="lg" />}
            title="Loading devices..."
            description="Fetching the devices signed in to this Longhouse."
          />
        ) : tokens.length > 0 ? (
          <table className="devices-table">
            <thead>
              <tr>
                <th>Device</th>
                <th className="device-created">Created</th>
                <th>Last used</th>
                <th>Status</th>
                <th className="device-actions">
                  <span className="sr-only">Actions</span>
                </th>
              </tr>
            </thead>
            <tbody>
              {tokens.map((token) => (
                <tr key={token.id}>
                  <td className="device-name">{token.device_id}</td>
                  <td className="device-date device-created">{formatDate(token.created_at)}</td>
                  <td className="device-date">{formatDate(token.last_used_at)}</td>
                  <td>
                    {token.is_valid ? (
                      <Badge variant="success">Active</Badge>
                    ) : (
                      <Badge variant="error">Revoked</Badge>
                    )}
                  </td>
                  <td className="device-actions">
                    {token.is_valid && (
                      <Button
                        variant="danger"
                        size="sm"
                        onClick={() => handleRevoke(token.device_id)}
                      >
                        Revoke machine
                      </Button>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        ) : (
          <EmptyState
            title="No devices yet"
            description="Machines you connect show up here. For a server with no browser, create a server command."
          />
        )}
      </div>

      {/* CLI setup instructions */}
      <div className="cli-instructions">
        <h4>Connect a machine</h4>
        <code>{connectMachineCommand()}</code>
      </div>

      {/* Create modal, on <body>: inside the page the app header drew over it. */}
      {showCreateModal &&
        createPortal(
          <div className="devices-modal-overlay" onClick={() => setShowCreateModal(false)}>
            <div
              className="devices-modal-content"
              role="dialog"
              aria-modal="true"
              aria-label="Create a server command"
              onClick={(e) => e.stopPropagation()}
            >
              <div className="devices-modal-header">
                <h3>Create a server command</h3>
                <button type="button" className="devices-modal-close" aria-label="Close" onClick={() => setShowCreateModal(false)}>
                  &times;
                </button>
              </div>
              <form onSubmit={handleCreate}>
                <div className="devices-modal-body">
                  <div className="devices-form-group">
                    <label htmlFor="device-name">Device name</label>
                    <input
                      id="device-name"
                      type="text"
                      value={deviceName}
                      onChange={(e) => setDeviceName(e.target.value)}
                      placeholder="e.g., macbook-pro, work-laptop"
                      required
                      maxLength={255}
                      autoFocus
                    />
                    <p className="devices-form-hint">
                      A label to identify which device is using this token.
                    </p>
                  </div>
                </div>
                <div className="devices-modal-footer">
                  <Button type="button" variant="ghost" onClick={() => setShowCreateModal(false)}>
                    Cancel
                  </Button>
                  <Button
                    type="submit"
                    variant="primary"
                    disabled={createToken.isPending}
                  >
                    {createToken.isPending ? "Creating..." : "Create command"}
                  </Button>
                </div>
              </form>
            </div>
          </div>,
          document.body,
        )}
    </PageShell>
  );
}
