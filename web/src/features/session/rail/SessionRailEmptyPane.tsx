/**
 * The main pane with no session in it: where Done leaves the user, so the
 * rail beside it stays where it was and they pick the next session there.
 */
export const SESSION_RAIL_EMPTY_PATH = "/timeline/done";

export default function SessionRailEmptyPane() {
  return (
    <div className="session-rail-empty" data-testid="session-rail-empty">
      <p>Pick a session on the left.</p>
    </div>
  );
}
