import { useState } from "react";
import { Link } from "react-router";
import { sendUsage } from "@/shared/api/telemetry";
import { useVisibleUsage } from "@/shared/lib/useVisibleUsage";
import { copyToClipboard } from "@/shared/lib/clipboard";
import { connectMachineCommand, insecureHttpNote, openInAppLink } from "./connectCommands";
import { Button } from "@/shared/ui";
import { useMediaQuery } from "@/shared/hooks/useMediaQuery";
import { servedByHostedRuntime } from "./machinePresentation";
import { MAC_DOWNLOAD_URL } from "@/features/marketing/landing/links";
import "./ConnectMachine.css";

function CopyLine({ terminal }: { terminal: boolean }) {
  const value = terminal ? connectMachineCommand() : window.location.origin;
  const [result, setResult] = useState<"idle" | "copied" | "failed">("idle");
  const label = terminal ? "command" : "address";
  return (
    <>
      <div className="connect-machine-command">
        <code data-testid={terminal ? "connect-machine-command" : "connect-machine-address"}>{value}</code>
        <Button
          variant="primary"
          size="sm"
          onClick={async () => {
            const copied = await copyToClipboard(value);
            setResult(copied ? "copied" : "failed");
            sendUsage(copied ? (terminal ? "command_copy" : "address_copy") : "copy_failed");
          }}
          data-testid="connect-machine-copy"
          aria-label={`Copy ${label}`}
        >
          {result === "copied" ? "Copied" : "Copy"}
        </Button>
      </div>
      <div role="status" className="connect-machine-feedback">
        {result === "failed" && `Select the ${label} above and copy it manually.`}
        {result === "copied" && (terminal
          ? "Command copied. Paste it into your terminal and press Enter."
          : "Address copied. Open it in a browser on your computer.")}
      </div>
    </>
  );
}

export default function ConnectMachine() {
  const compact = useMediaQuery("(max-width: 760px)");
  const [shareFailed, setShareFailed] = useState(false);
  useVisibleUsage("setup_view", "setup");

  if (!compact) return <Installer />;

  async function shareAddress() {
    setShareFailed(false);
    try {
      // Only the public origin. Never forward the current path, sign-in codes or installer credentials.
      await navigator.share({ title: "Open Longhouse on your computer", url: window.location.origin });
    } catch (error) {
      if (!(error instanceof DOMException && error.name === "AbortError")) setShareFailed(true);
    }
  }

  return (
    <div className="connect-machine connect-handoff">
      <strong>Open this address on your computer</strong>
      <CopyLine terminal={false} />
      {typeof navigator.share === "function" && (
        <Button variant="secondary" onClick={shareAddress}>Share setup link</Button>
      )}
      {shareFailed && <p role="status">Sharing is unavailable. Copy the address above instead.</p>}
      {servedByHostedRuntime() && (
        <p>You can also open the email “Your Longhouse is ready” on your computer.</p>
      )}
      <p>Sign in there and connect your Mac or Linux machine.</p>
      <p>Then come back here. Keep your computer awake to start a task or send another instruction.</p>
      <details>
        <summary>Show computer setup instructions</summary>
        <Installer />
      </details>
    </div>
  );
}

function Installer() {
  const insecureNote = insecureHttpNote();

  return (
    <div className="connect-machine">
      <ol className="connect-machine-steps" data-testid="connect-machine-mac-app">
        <li>
          <strong>Download the <a href={MAC_DOWNLOAD_URL} onClick={() => sendUsage("mac_download")}>Longhouse app</a></strong>
          <p>For an Apple silicon Mac with macOS 14 or later. Move it to Applications and open it once.</p>
        </li>
        <li>
          <strong><a href={openInAppLink()}>Open in Longhouse</a></strong>
          <p>The app fills in this address. Select Connect, then approve your Mac in the browser.</p>
        </li>
        <li>
          <strong>Choose which projects sync</strong>
          <p>Nothing is selected for you. Sessions you start through Longhouse still upload, even in projects you leave out.</p>
        </li>
      </ol>
      <div className="connect-machine-terminal">
        <strong>Linux or Terminal</strong>
        <p className="connect-machine-hint">Run this on the computer where you code. On a Mac it opens the app. Linux syncs new sessions by default.</p>
        <CopyLine terminal />
        {insecureNote && <p data-testid="insecure-http-note">{insecureNote}</p>}
      </div>
      <p className="connect-machine-hint">
        No browser on that computer? <Link to="/settings/devices">Create a server command</Link>
      </p>
    </div>
  );
}
