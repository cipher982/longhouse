import { useState } from "react";
import { Link } from "react-router";
import { copyToClipboard } from "@/shared/lib/clipboard";
import { connectMachineCommand, insecureHttpNote } from "./connectCommands";
import { Button } from "@/shared/ui";
import { MAC_DOWNLOAD_URL } from "@/features/marketing/landing/links";
import "./ConnectMachine.css";

/**
 * The one way to connect a machine's Machine Agent to this Runtime Host: a
 * command carrying this host's address that installs Longhouse and opens this
 * site to approve the machine. A machine with no browser takes the token line
 * from Settings, Devices instead.
 */
export default function ConnectMachine() {
  const command = connectMachineCommand();
  const insecureNote = insecureHttpNote();
  const [copied, setCopied] = useState(false);

  const handleCopy = async () => {
    if (!(await copyToClipboard(command))) return;
    setCopied(true);
    window.setTimeout(() => setCopied(false), 2000);
  };

  return (
    <div className="connect-machine">
      <p className="connect-machine-label">
        Run this in a terminal on the machine where you use Claude Code, Codex, Cursor, OpenCode, Antigravity, Pi, or OMP:
      </p>
      <div className="connect-machine-command">
        <code data-testid="connect-machine-command">{command}</code>
        <Button variant="primary" size="sm" onClick={handleCopy} data-testid="connect-machine-copy">
          {copied ? "Copied" : "Copy"}
        </Button>
      </div>
      {insecureNote && (
        <p className="connect-machine-hint" data-testid="insecure-http-note">
          {insecureNote}
        </p>
      )}
      <p className="connect-machine-hint">
        It installs Longhouse and opens this site so you can approve the machine. Sessions appear here as
        they import.
      </p>
      <p className="connect-machine-hint">
        It asks how much of the history already on the machine to import: all of it, everything since a date, or
        only new sessions. Imports run newest first and stop at this workspace&apos;s import limit if it has one.
        Change it later with <code>longhouse machine scope</code>.
      </p>
      <p className="connect-machine-hint" data-testid="connect-machine-mac-app">
        On an Apple silicon Mac with macOS 14 or later you can use the{" "}
        <a href={MAC_DOWNLOAD_URL}>Longhouse app</a> instead of the command: open it and enter{" "}
        <code>{window.location.origin}</code>.
      </p>
      <p className="connect-machine-hint">
        No browser on that machine? <Link to="/settings/devices">Create a server command</Link> under Settings,
        Devices.
      </p>
    </div>
  );
}
