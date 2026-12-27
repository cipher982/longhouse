import { useCallback, useEffect, useRef, useState } from "react";
import {
  cancelProviderSignIn,
  startProviderSignIn,
  submitProviderSignInCode,
  type MachineDirectoryEntry,
  type ProviderSignInStartResponse,
} from "@/shared/api/index";
import { getProviderLabel } from "@/shared/lib/providers";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";

export function canSignInFromHere(machine: MachineDirectoryEntry, provider: string): boolean {
  return (machine.supports ?? []).includes(`${provider}.sign_in`);
}

// What a machine's agents need before they run (signed out, not installed,
// refused last time), or what one `provider` needs. When the engine can relay
// the agent's own login, "Sign in" runs it on the machine and shows its URL and
// code here; the credential stays on that machine. The machine reports a
// finished sign-in itself, which takes the agent off this list.
export default function ProviderSignInList({ machine, provider, startNow, onCancel }: {
  machine: MachineDirectoryEntry;
  provider?: string;
  startNow?: boolean;
  onCancel?: () => void;
}) {
  const items = (machine.launch.unavailable_providers ?? []).filter((item) => !provider || item.provider === provider);
  if (items.length === 0) return null;
  return (
    <ul className="launch-unavailable-providers" data-testid="launch-unavailable-providers">
      {items.map((item) => (
        <ProviderSignInRow
          key={item.provider}
          machine={machine}
          provider={item.provider}
          remediation={item.remediation}
          startNow={startNow}
          onCancel={onCancel}
        />
      ))}
    </ul>
  );
}

function ProviderSignInRow({
  machine,
  provider,
  remediation,
  startNow,
  onCancel,
}: {
  machine: MachineDirectoryEntry;
  provider: string;
  remediation?: string | null;
  startNow?: boolean;
  onCancel?: () => void;
}) {
  const [attempt, setAttempt] = useState<ProviderSignInStartResponse | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [code, setCode] = useState("");
  const [codeSent, setCodeSent] = useState(false);

  const start = useCallback(async () => {
    setBusy(true);
    setError(null);
    try {
      setAttempt(await startProviderSignIn(machine.device_id, provider));
    } catch (err) {
      setError(err instanceof Error ? err.message : "Could not start sign-in");
    } finally {
      setBusy(false);
    }
  }, [machine.device_id, provider]);

  const startedRef = useRef(false);
  useEffect(() => {
    if (!startNow || startedRef.current) return;
    startedRef.current = true;
    void start();
  }, [startNow, start]);

  const sendCode = async () => {
    if (!attempt || !code.trim()) return;
    setBusy(true);
    setError(null);
    try {
      await submitProviderSignInCode(machine.device_id, attempt.attempt_id, code.trim());
      setCodeSent(true);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Could not send the code");
    } finally {
      setBusy(false);
    }
  };

  const cancel = async () => {
    if (attempt) await cancelProviderSignIn(machine.device_id, attempt.attempt_id).catch(() => undefined);
    setAttempt(null);
    setCode("");
    setCodeSent(false);
    onCancel?.();
  };

  return (
    <li data-testid={`launch-unavailable-provider-${provider}`}>
      <div className="launch-signin-head">
        <ProviderGlyph provider={provider} size={16} variant="bare" />
        <span className="launch-signin-copy">
          <strong>{getProviderLabel(provider)}</strong>
          <small>{remediation}</small>
        </span>
        {canSignInFromHere(machine, provider) && !attempt && (
          <button type="button" className="launch-signin-button" onClick={start} disabled={busy} data-testid={`launch-signin-${provider}`}>
            {busy ? "Starting…" : "Sign in"}
          </button>
        )}
      </div>
      {attempt && (
        <div className="launch-signin-panel" data-testid={`launch-signin-panel-${provider}`}>
          {attempt.prerequisite && <p className="launch-signin-note">{attempt.prerequisite}</p>}
          <a href={attempt.verification_url} target="_blank" rel="noopener noreferrer">
            Open {getProviderLabel(provider)} sign-in ↗
          </a>
          {attempt.flow === "device_code" && attempt.user_code && (
            <p className="launch-signin-code">
              Enter code <code>{attempt.user_code}</code>
            </p>
          )}
          {attempt.flow === "paste_code" && !codeSent && (
            <form
              className="launch-signin-form"
              onSubmit={(event) => {
                event.preventDefault();
                void sendCode();
              }}
            >
              <input
                type="text"
                value={code}
                onChange={(event) => setCode(event.target.value)}
                placeholder="Paste the code shown after signing in"
                aria-label={`${getProviderLabel(provider)} sign-in code`}
              />
              <button type="submit" disabled={busy || !code.trim()}>
                Submit
              </button>
            </form>
          )}
          <p className="launch-signin-note">
            {codeSent || attempt.flow !== "paste_code"
              ? `Waiting for ${machine.machine_name} to confirm the sign-in…`
              : "The code appears on the page after you approve."}
          </p>
          <button type="button" className="launch-signin-cancel" onClick={() => void cancel()}>
            Cancel
          </button>
        </div>
      )}
      {error && <p className="launch-signin-error">{error}</p>}
    </li>
  );
}
