import { useState } from "react";
import { Link } from "react-router";
import { sendUsage } from "@/shared/api/telemetry";
import { useVisibleUsage } from "@/shared/lib/useVisibleUsage";
import { copyToClipboard } from "@/shared/lib/clipboard";
import { connectMachineCommand, insecureHttpNote } from "./connectCommands";
import { Button } from "@/shared/ui";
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
          : "Address copied. Paste it into the Longhouse app.")}
      </div>
    </>
  );
}

export default function ConnectMachine() {
  const [terminal, setTerminal] = useState(true);
  const insecureNote = insecureHttpNote();
  useVisibleUsage("setup_view", "setup");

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
          <li>
            <strong>Choose which sessions to upload</strong>
            <p>On a new install, choose all history, a start date or new sessions only.
              Old transcripts can contain code and secrets.</p>
          </li>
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
            <strong>Open Longhouse and choose which sessions to upload</strong>
            <p>Follow the setup prompts in Terminal. Old transcripts can contain code and secrets.</p>
          </li>
          <li>
            <strong>Enter this address and approve this Mac</strong>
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
