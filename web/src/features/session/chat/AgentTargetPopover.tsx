import { useEffect, useRef } from "react";
import { getProviderLabel } from "@/shared/lib/providers";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";

interface AgentTargetPopoverProps {
  currentProvider?: string | null;
  providerDisplayName: string;
  machineName: string;
  otherProviders: string[];
  open: boolean;
  onToggle: () => void;
  onClose: () => void;
  onSelectOtherProvider: (provider: string) => void;
}

export function AgentTargetPopover({
  currentProvider,
  providerDisplayName,
  machineName,
  otherProviders,
  open,
  onToggle,
  onClose,
  onSelectOtherProvider,
}: AgentTargetPopoverProps) {
  const wrapRef = useRef<HTMLDivElement | null>(null);
  const chipRef = useRef<HTMLButtonElement | null>(null);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (event: MouseEvent) => {
      const target = event.target as Node | null;
      if (target && wrapRef.current?.contains(target)) return;
      onClose();
    };
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        onClose();
        requestAnimationFrame(() => chipRef.current?.focus());
      }
    };
    document.addEventListener("mousedown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [onClose, open]);

  if (otherProviders.length === 0) return null;

  return (
    <div ref={wrapRef} className="session-agent-wrap">
      <button
        ref={chipRef}
        type="button"
        className="session-agent-chip"
        data-testid="session-agent-chip"
        aria-haspopup="dialog"
        aria-expanded={open}
        onClick={onToggle}
        title={`Agent: ${providerDisplayName}. Fork to another agent on ${machineName}.`}
      >
        <ProviderGlyph provider={currentProvider} size={13} variant="bare" />
        <span>{providerDisplayName}</span>
        <svg
          className="session-machine-chip__caret"
          width="10"
          height="10"
          viewBox="0 0 10 10"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.4"
          aria-hidden="true"
        >
          <path d="M2.5 3.75 5 6.25l2.5-2.5" />
        </svg>
      </button>
      {open ? (
        <div
          className="session-agent-popover"
          role="dialog"
          aria-label="Fork to another agent"
          data-testid="session-agent-popover"
        >
          <div className="session-machine-popover__head">
            Fork to another agent
          </div>
          <p className="session-agent-popover__sub">
            New session on <strong>{machineName}</strong> · handoff brief
          </p>
          <div
            className="session-machine-popover__list"
            data-testid="session-agent-options"
          >
            <button
              type="button"
              className="session-agent-option session-agent-option--selected"
              aria-current="true"
              onClick={onClose}
            >
              <ProviderGlyph provider={currentProvider} size={15} variant="bare" />
              <span className="session-machine-option__name">
                {providerDisplayName}
              </span>
              <span className="session-machine-option__meta">current</span>
            </button>
            {otherProviders.map((providerId) => (
              <button
                key={providerId}
                type="button"
                className="session-agent-option"
                data-testid={`session-agent-option-${providerId}`}
                onClick={() => {
                  onClose();
                  onSelectOtherProvider(providerId);
                }}
              >
                <ProviderGlyph provider={providerId} size={15} variant="bare" />
                <span className="session-machine-option__name">
                  {getProviderLabel(providerId)}
                </span>
                <span className="session-machine-option__meta">fork</span>
              </button>
            ))}
          </div>
        </div>
      ) : null}
    </div>
  );
}
