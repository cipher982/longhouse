/**
 * The commands that connect a machine's Machine Agent to this Runtime Host.
 *
 * Both carry this host's own address, so the installer stores it and nothing
 * on the machine (the installer, `longhouse auth`, Longhouse.app) has to ask.
 */

import { needsInsecureHttpOptIn } from "./plaintextHttp";

const INSTALLER = "curl -fsSL https://get.longhouse.ai/install.sh";

function shellQuote(value: string): string {
  return `'${value.replace(/'/g, `'\\''`)}'`;
}

function thisOrigin(): string {
  return window.location.origin;
}

/**
 * Native clients refuse plain http to a private (LAN) address unless the user
 * opted in. This host is being used over exactly that address, so its own
 * command carries the opt-in in plain sight; `longhouse auth` stores it with
 * the address and warns on every use.
 */
function urlEnv(origin: string): string {
  const optIn = needsInsecureHttpOptIn(origin) ? " LONGHOUSE_ALLOW_INSECURE_HTTP=1" : "";
  return `LONGHOUSE_URL=${shellQuote(origin)}${optIn}`;
}

/** Shown beside the commands when they carry the plain-http opt-in. */
export function insecureHttpNote(origin: string = thisOrigin()): string | null {
  if (!needsInsecureHttpOptIn(origin)) return null;
  return (
    "This Longhouse is served over plain http on a private network address, so the command includes " +
    "LONGHOUSE_ALLOW_INSECURE_HTTP=1. The device token and every transcript cross this network unencrypted. " +
    "Use https or Tailscale if you do not trust the network."
  );
}

/**
 * The primary path: install, then approve this machine in the browser.
 * Without a device token the installer runs `longhouse auth`'s browser flow.
 */
export function connectMachineCommand(origin: string = thisOrigin()): string {
  return `${INSTALLER} | ${urlEnv(origin)} bash`;
}

/**
 * Opens Longhouse.app with this address filled in. The app still shows the
 * address and waits for Connect, because any page can open such a link.
 */
export function openInAppLink(origin: string = thisOrigin()): string {
  return `longhouse://connect?url=${encodeURIComponent(origin)}`;
}

/** Returns to the app's project list after this Mac is approved. It changes nothing by itself. */
export const CHOOSE_PROJECTS_IN_APP = "longhouse://projects";

/** A machine with no browser: install and connect headlessly as `deviceId`. */
export function connectServerCommand(deviceId: string, token: string, origin: string = thisOrigin()): string {
  return (
    `${INSTALLER} | ` +
    `${urlEnv(origin)} LONGHOUSE_DEVICE_TOKEN=${shellQuote(token)} ` +
    `LONGHOUSE_MACHINE_NAME=${shellQuote(deviceId)} bash`
  );
}
