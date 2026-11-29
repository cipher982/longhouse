import { createPortal } from "react-dom";
import ConnectMachine from "@/features/machines/ConnectMachine";
import { Button } from "@/shared/ui";
import { useEscapeKey } from "@/shared/hooks/useEscapeKey";

interface ConnectMachineModalProps {
  isOpen: boolean;
  onClose: () => void;
}

/** Connect a machine: install and connect its Machine Agent. */
export default function ConnectMachineModal({ isOpen, onClose }: ConnectMachineModalProps) {
  useEscapeKey(onClose, isOpen);
  if (!isOpen) return null;

  // On <body>: #app-container is a stacking context under the app header,
  // so inside it the header drew over the modal's top (phone, make ui-sweep).
  return createPortal(
    <div className="modal-overlay" onClick={onClose}>
      <div
        className="modal-container"
        role="dialog"
        aria-modal="true"
        aria-label="Connect a machine"
        data-testid="connect-machine-modal"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="modal-header">
          <h2>Connect a machine</h2>
          <button type="button" className="modal-close-button" onClick={onClose} aria-label="Close">
            ×
          </button>
        </div>

        <div className="modal-content">
          <ConnectMachine />
          <div className="modal-actions">
            <Button variant="primary" onClick={onClose}>
              Done
            </Button>
          </div>
        </div>
      </div>
    </div>,
    document.body,
  );
}
