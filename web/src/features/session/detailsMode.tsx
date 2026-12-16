import {
  createContext,
  useCallback,
  useContext,
  useMemo,
  useState,
  type ReactNode,
} from "react";

const STORAGE_KEY = "longhouse.details.enabled";

function readStored(): boolean {
  try {
    return window.localStorage.getItem(STORAGE_KEY) === "1";
  } catch {
    return false;
  }
}

interface DetailsModeValue {
  enabled: boolean;
  setEnabled: (next: boolean) => void;
}

const DetailsModeContext = createContext<DetailsModeValue>({
  enabled: false,
  setEnabled: () => {},
});

/** Per-device display preference for raw system messages and turn usage. */
export function DetailsModeProvider({ children }: { children: ReactNode }) {
  const [enabled, setEnabledState] = useState<boolean>(readStored);
  const setEnabled = useCallback((next: boolean) => {
    try {
      window.localStorage.setItem(STORAGE_KEY, next ? "1" : "0");
    } catch {
      // Storage can be blocked; the choice then lasts until reload.
    }
    setEnabledState(next);
  }, []);
  const value = useMemo(() => ({ enabled, setEnabled }), [enabled, setEnabled]);
  return <DetailsModeContext.Provider value={value}>{children}</DetailsModeContext.Provider>;
}

export function useDetailsMode(): DetailsModeValue {
  return useContext(DetailsModeContext);
}

/** The inline header-meta switch that opens every disclosure and shows usage. */
export function DetailsSwitch() {
  const { enabled, setEnabled } = useDetailsMode();
  return (
    <button
      type="button"
      role="switch"
      aria-checked={enabled}
      className={`session-details-switch${enabled ? " is-on" : ""}`}
      data-testid="session-details-switch"
      title="Show tokens, timing, and system messages"
      onClick={() => setEnabled(!enabled)}
    >
      <span>Details</span>
      <span className="session-details-switch__track" aria-hidden="true">
        <span className="session-details-switch__knob" />
      </span>
    </button>
  );
}
