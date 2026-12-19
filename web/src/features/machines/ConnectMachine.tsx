import { useState } from "react";
import { Link } from "react-router";
import { sendUsage } from "@/shared/api/telemetry";
import { useVisibleUsage } from "@/shared/lib/useVisibleUsage";
import { copyToClipboard } from "@/shared/lib/clipboard";
import { connectMachineCommand, insecureHttpNote } from "./connectCommands";
import { Button } from "@/shared/ui";
import { useMediaQuery } from "@/shared/hooks/useMediaQuery";
import { servedByHostedRuntime } from "./machinePresentation";
import { MAC_DOWNLOAD_URL } from "@/features/marketing/landing/links";
import "./ConnectMachine.css";

function CopyLine({ terminal, handoff = false }: { terminal: boolean; handoff?: boolean }) {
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
        {result === "copied" && (handoff ? "Address copied. Open it in a browser on your computer." : terminal
          ? "Command copied. Paste it into your terminal and press Enter."
          : "Address copied. Paste it into the Longhouse app.")}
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
      <CopyLine terminal={false} handoff />
      {typeof navigator.share === "function" && (
        <Button variant="secondary" onClick={shareAddress}>Share setup link</Button>
      )}
      {shareFailed && <p role="status">Sharing is unavailable. Copy the address above instead.</p>}
      {servedByHostedRuntime() && (
        <p>You can also open the email “Your Longhouse is ready” on your computer.</p>
      )}
      <p>Sign in there, follow the install steps and choose which sessions to import. Approve the connection in your browser.</p>
      <p>Then come back here. Keep your computer awake to start a task or send another instruction.</p>
      <details>
        <summary>Show computer setup instructions</summary>
        <Installer />
      </details>
    </div>
  );
}

function Installer() {
  const [terminal, setTerminal] = useState(true);
  const insecureNote = insecureHttpNote();
  const historyChoice = (
    <li>
      <strong>Choose which sessions to upload</strong>
      <p>Old sessions can contain code and secrets. At the import prompt, enter 2 for new sessions only.
        A blank answer selects all history.</p>
      {terminal && <p>A fresh install without an interactive terminal defaults to all history.</p>}
    </li>
  );

  return (
    <div className="connect-machine">
      <div className="connect-machine-choices" role="group" aria-label="Installation method">
        <button type="button" aria-pressed={terminal} onClick={() => setTerminal(true)}>Terminal</button>
        <button type="button" aria-pressed={!terminal} onClick={() => setTerminal(false)}>Mac app</button>
      </div>
      {terminal ? (
        <ol className="connect-machine-steps">
          <li>
            <strong>Run this on the computer where you code</strong>
            <p>Use a terminal on Linux, an Apple silicon Mac or Windows with WSL.</p>
            <CopyLine key="command" terminal />
            {insecureNote && <p data-testid="insecure-http-note">{insecureNote}</p>}
          </li>
          {historyChoice}
          <li>
            <strong>Approve the machine in your browser</strong>
            <p>Select “Connect this device” to start importing your newest sessions first.</p>
          </li>
        </ol>
      ) : (
        <ol className="connect-machine-steps" data-testid="connect-machine-mac-app">
          <li>
            <strong>Download the <a href={MAC_DOWNLOAD_URL} onClick={() => sendUsage("mac_download")}>Longhouse app</a></strong>
            <p>For an Apple silicon Mac with macOS 14 or later. Open the disk image and move Longhouse to Applications.</p>
          </li>
          <li>
            <strong>Open Longhouse and select “Sign in to connect this Mac”</strong>
            <p>macOS may ask to let Longhouse control Terminal. The app uses Terminal to run setup.
              If you prefer to run it yourself, use the Terminal tab above.</p>
          </li>
          {historyChoice}
          <li>
            <strong>Enter this address in Terminal and approve this Mac in your browser</strong>
            <CopyLine key="address" terminal={false} />
          </li>
        </ol>
      )}
      <p className="connect-machine-hint">
        No browser? <Link to="/settings/devices">Create a server command</Link>
      </p>
    </div>
  );
}
