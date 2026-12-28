// The one channel from the document to the app: WebKit's `longhouse` script
// message handler. Native validates every message (a UUID for openSubagent,
// a non-empty request id for submitted-input actions, cursors it rendered for
// loadToolBodies, text for copyMessage).

type NativeMessage =
  | { type: "previewFile"; sessionId: string; path: string; lines: string | null }
  | { type: "openSubagent"; sessionId: string }
  | { type: "editSubmitted" | "discardSubmitted" | "retrySubmitted" | "deliverSubmitted"; clientRequestId: string }
  | { type: "loadToolBodies"; cursors: string[] }
  | { type: "copyMessage"; text: string };

interface WebKitBridgeWindow {
  webkit?: { messageHandlers?: { longhouse?: { postMessage(message: NativeMessage): void } } };
}

/** Whether the app was there to take the message. */
export function postToNative(message: NativeMessage): boolean {
  try {
    (window as unknown as WebKitBridgeWindow).webkit!.messageHandlers!.longhouse!.postMessage(message);
    return true;
  } catch {
    /* The bridge is absent in previews and tests; the row stays inert. */
    return false;
  }
}
