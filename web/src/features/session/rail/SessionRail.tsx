/**
 * Session rail (session-view-terminal-parity C8): recent sessions down the
 * left of the session view, each one keystroke away. Rows stay fixed in place
 * when switching sessions; within-session turn navigation lives on the
 * transcript's right edge (`TurnOutline`). The rail lives outside the
 * per-session route, so switching sessions swaps the transcript without
 * remounting the rail.
 *
 * Rows come from the timeline's default first page (the same query and cache
 * entry the unfiltered timeline uses), so the rail adds no endpoint, and no
 * extra fetch when the user arrives from an unfiltered timeline.
 */
import {
  useContext,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from "react";
import { HasLaunchDraft } from "@/features/launch/LaunchDraft";
import { createPortal } from "react-dom";
import { Link, useLocation, useNavigate } from "react-router";
import type { TimelineSessionCard } from "@/shared/api/agents";
import { useAgentSessions } from "@/shared/api/useAgentSessions";
import { useMobileNavSlot } from "@/app/headerSlot";
import { useDocumentVisible } from "@/shared/hooks/useDocumentVisible";
import { useMediaQuery } from "@/shared/hooks/useMediaQuery";
import { useResumeRevalidation } from "@/shared/hooks/useResumeRevalidation";
import { useStoredState } from "@/shared/hooks/useStoredState";
import { useWallClock } from "@/shared/hooks/useWallClock";
import { useActivityExpiryClock } from "@/shared/hooks/useActivityExpiryClock";
import type { StatusLampState } from "@/shared/instruments/StatusLamp";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";
import { PlusIcon, SearchIcon, XIcon } from "@/shared/ui/icons";
import { HearthLamp } from "@/shared/instruments/hearth/Hearth";
import { hearthModeForLamp, hearthSnapshotFromSession } from "@/shared/instruments/hearth/signals";
import { NEW_SESSION_PATH } from "@/features/launch/newSessionPath";
import { delegatedWorkLabel, pendingInteractionLabel, workingStatusLabel } from "@/shared/session/sessionStatus";
import { getRowStatus } from "@/features/timeline/SessionRow";
import { needsSessionAttention, sessionHasFailedRun } from "@/shared/session/sessionRuntime";
import { buildInboxLayout, canMarkSessionDone, historySortKey, isAutomationSession, isUnread } from "@/features/timeline/timelineInboxModel";
import { useMarkSessionDone } from "@/features/timeline/useMarkSessionDone";
import { useTimelineSessionStream } from "@/features/timeline/useTimelineSessionStream";
import { useTimelinePaintCommit } from "@/features/timeline/timelinePaintBeacon";
import { getProjectLabel, getSessionCardText } from "@/shared/session/sessionLabels";
import { formatGoalDuration } from "@/shared/session/slashCommands";
import { goalElapsedSeconds } from "../SessionGoalPopover";
import {
  SessionRailContext,
  type RailActiveSession,
  type RailRow,
  type SessionRailContextValue,
} from "./sessionRailContext";
import { useSessionFollow } from "./useSessionFollow";
import { SessionSwitcher } from "./SessionSwitcher";
import { RailDot } from "./RailDot";
import "./session-rail.css";

/** The timeline's default first page; sharing its filters shares its cache. */
const RAIL_SESSION_FILTERS = { limit: 50 } as const;
const RAIL_RECONCILIATION_MS = 120_000;
const RAIL_HOTKEY_COUNT = 9;
export const RAIL_WIDTH_STORAGE_KEY = "longhouse.session.railWidth";
export const RAIL_WIDTH_MIN = 200;
export const RAIL_WIDTH_MAX = 560;
const RAIL_WIDTH_DEFAULT = 288;
const RAIL_MAIN_MIN = 420;
const RAIL_KEYBOARD_STEP = 16;
const RAIL_KEYBOARD_STEP_LARGE = 48;

export function parseRailWidth(raw: unknown): number | null {
  if (typeof raw !== "number" || !Number.isFinite(raw)) return null;
  return Math.round(Math.min(RAIL_WIDTH_MAX, Math.max(RAIL_WIDTH_MIN, raw)));
}

export function clampRailWidth(width: number, frameWidth?: number): number {
  const maxForFrame =
    typeof frameWidth === "number" && frameWidth > 0
      ? Math.max(RAIL_WIDTH_MIN, Math.min(RAIL_WIDTH_MAX, frameWidth - RAIL_MAIN_MIN))
      : RAIL_WIDTH_MAX;
  return Math.round(Math.min(maxForFrame, Math.max(RAIL_WIDTH_MIN, width)));
}

export function isMacPlatform(): boolean {
  if (typeof navigator === "undefined") return false;
  return /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent);
}

/**
 * The rail's jump keys. Browsers keep ⌘1–⌘9 (Ctrl+1–9 on Windows and Linux)
 * for their own tabs and pages cannot take them, so the rail uses ⌃1–⌃9 on a
 * Mac and Alt+1–9 elsewhere. Returns the zero-based row, or null.
 */
export function railHotkeyIndex(
  event: Pick<KeyboardEvent, "code" | "ctrlKey" | "altKey" | "metaKey" | "shiftKey">,
  mac: boolean,
): number | null {
  const match = /^Digit([1-9])$/.exec(event.code);
  if (!match || event.shiftKey || event.metaKey) return null;
  const modifierHeld = mac ? event.ctrlKey && !event.altKey : event.altKey && !event.ctrlKey;
  return modifierHeld ? Number(match[1]) - 1 : null;
}

export function railHotkeyLabel(index: number, mac: boolean): string {
  return mac ? `⌃${index + 1}` : `Alt+${index + 1}`;
}

/**
 * New session. ⌘N belongs to the browser (a new window), so like the jump keys
 * it is ⌃N on a Mac and Alt+N elsewhere. Never taken from a text field: ⌃N
 * moves the caret down a line there.
 */
export function isNewSessionHotkey(
  event: Pick<KeyboardEvent, "code" | "ctrlKey" | "altKey" | "metaKey" | "shiftKey">,
  mac: boolean,
): boolean {
  if (event.code !== "KeyN" || event.shiftKey || event.metaKey) return false;
  return mac ? event.ctrlKey && !event.altKey : event.altKey && !event.ctrlKey;
}

export function newSessionHotkeyLabel(mac: boolean): string {
  return mac ? "⌃N" : "Alt+N";
}

/** ⌘K on a Mac, Ctrl+K elsewhere: pages may take this one. */
export function isSwitcherHotkey(
  event: Pick<KeyboardEvent, "key" | "ctrlKey" | "altKey" | "metaKey" | "shiftKey">,
  mac: boolean,
): boolean {
  if (event.key.toLowerCase() !== "k" || event.altKey || event.shiftKey) return false;
  return mac ? event.metaKey && !event.ctrlKey : event.ctrlKey && !event.metaKey;
}

type RailGroup = RailRow["group"];

const GROUP_LABEL: Record<RailGroup, string> = {
  open: "Open",
  history: "History",
};

const LAMP_FOR_TONE: Record<RailActiveSession["tone"], StatusLampState> = {
  live: "working",
  attention: "waiting",
  unknown: "unknown",
  cool: "idle",
};

const TONE_FOR_LAMP: Record<StatusLampState, RailActiveSession["tone"]> = {
  working: "live",
  waiting: "attention",
  unknown: "unknown",
  idle: "cool",
  ended: "cool",
  done: "cool",
  failed: "attention",
};

/**
 * A current answer/approval is "Needs you"; terminal failures and
 * authentication get their own flags.
 */
export function railStatusFlag({
  lamp,
  statusKey,
  needsUser,
  failed,
}: {
  lamp: StatusLampState;
  statusKey?: string | null;
  needsUser?: boolean;
  failed?: boolean;
}): string | null {
  if (needsUser) return "Needs you";
  if (statusKey === "provider_auth_required") return "Sign in";
  if (lamp === "failed" || failed) return "Failed";
  return null;
}

export function rowFromCard(
  card: TimelineSessionCard,
  group: RailGroup,
  nowMs: number,
): RailRow {
  const session = card.head;
  const unread = group === "open" && isUnread(card);
  const status = getRowStatus({ thread: card, relativeNowMs: nowMs, unread });
  const primary = session.session_state.presentation.primary;
  const failed = sessionHasFailedRun(session);
  const needsUser = needsSessionAttention(session);
  const activeGoal = session.goal?.objective?.trim() ? session.goal : null;
  const baseDetail = needsUser
    ? pendingInteractionLabel(session.session_state)
    : delegatedWorkLabel(session.session_state, nowMs) ??
      (status.lampState === "working" ? workingStatusLabel(session.session_state) : undefined);
  const goalElapsed = activeGoal ? goalElapsedSeconds(activeGoal, nowMs) : null;
  const goalDetail = activeGoal
    ? [
        "◉ Goal",
        baseDetail || (status.lampState === "working" ? "Working" : null),
        goalElapsed && goalElapsed > 0 ? formatGoalDuration(goalElapsed) : null,
      ]
        .filter(Boolean)
        .join(" · ")
    : undefined;
  return {
    id: session.id,
    title: getSessionCardText(session, { titleMaxChars: 96 }).title,
    provider: session.provider ?? null,
    host: session.control?.device_id?.trim() || session.device_id || null,
    stateText: failed && !needsUser && primary?.key === "ended" ? "Run failed" : status.statusLabel,
    tone: TONE_FOR_LAMP[status.lampState],
    lamp: status.lampState,
    statusKey: primary?.key ?? null,
    failed,
    needsUser,
    group,
    unread,
    canDone: canMarkSessionDone(card),
    lastResultAt: session.session_state.last_result_at ?? null,
    hearth: hearthSnapshotFromSession(session, hearthModeForLamp(status.lampState), nowMs),
    goal: activeGoal,
    detail: needsUser ? baseDetail : goalDetail ?? baseDetail,
  };
}

/**
 * The Timeline's own tiers, read with its own layout function so the rail and
 * the Timeline never disagree about what is open: Open, then History.
 * Automation runs (canaries, Hatch workers, test launches), by the Timeline's
 * own classifier, stay on the Timeline: the rail is for sessions a person is
 * steering.
 */
export function buildRailRows(
  cards: readonly TimelineSessionCard[],
  nowMs: number,
  active: RailActiveSession | null,
  { includeAutomation = false }: { includeAutomation?: boolean } = {},
): RailRow[] {
  const people = includeAutomation
    ? [...cards]
    : cards.filter((card) => !isAutomationSession(card.head, getProjectLabel(card.head)));
  const layout = buildInboxLayout(people, undefined, nowMs);
  const history = layout.history
    .flatMap((group) => group.sessions)
    .sort((a, b) => historySortKey(b) - historySortKey(a));
  const rows = [
    ...layout.shelf.map((card) => rowFromCard(card, "open", nowMs)),
    ...history.map((card) => rowFromCard(card, "history", nowMs)),
  ];
  // A listed session reads from its pushed card like every other row, so
  // opening it never changes how it looks. Only a session outside the list
  // (opened from older history, or one so new it has no saved rows yet)
  // borrows the open page's own state, its tier included.
  if (!active || rows.some((row) => row.id === active.id)) return rows;
  const lamp = LAMP_FOR_TONE[active.tone];
  const needsUser = active.needsUser ?? false;
  const group = active.open ? "open" : "history";
  const row: RailRow = {
    ...active,
    lamp,
    statusKey: active.statusKey ?? null,
    needsUser,
    group,
    hearth: undefined,
    detail:
      lamp === "working" || needsUser || active.statusKey === "delegated_work"
        ? active.stateText
        : undefined,
  };
  // First in its own tier: the top of Open, or the top of History.
  const at = group === "open" ? 0 : rows.findIndex((entry) => entry.group === "history");
  return at < 0 ? [...rows, row] : [...rows.slice(0, at), row, ...rows.slice(at)];
}

function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  return target.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(target.tagName);
}

function SessionRail({
  activeSessionId,
  activeSession,
  returnTo,
  layout,
  onExpandedChange,
}: {
  activeSessionId: string | null;
  activeSession: RailActiveSession | null;
  returnTo: string;
  /** docked: beside the page. strip: a narrow column of glyphs that opens
   * over the page (laptop widths). drawer: inside the phone menu. */
  layout: "docked" | "strip" | "overlay" | "drawer";
  onExpandedChange?: (expanded: boolean) => void;
}) {
  const navigate = useNavigate();
  const location = useLocation();
  const onNewSession = location.pathname === NEW_SESSION_PATH;
  const wallNowMs = useWallClock(true);
  const mac = useMemo(isMacPlatform, []);
  const newSessionKey = newSessionHotkeyLabel(mac);
  const documentVisible = useDocumentVisible();
  // The list is pushed: the timeline stream patches this same query as
  // sessions change, so a closed run leaves Live now within a second. The
  // slow interval only catches a connection that died without closing.
  const { data, refetch } = useAgentSessions(RAIL_SESSION_FILTERS, {
    refetchInterval: documentVisible ? RAIL_RECONCILIATION_MS : false,
  });
  useResumeRevalidation(documentVisible, refetch, {
    enabled: Boolean(data),
  });
  // A flame goes out when its evidence window does, not at the next minute.
  const nowMs = Math.max(wallNowMs, useActivityExpiryClock(data?.sessions));
  // Connected while hidden: the app-wide attention cue reads this list.
  useTimelineSessionStream(RAIL_SESSION_FILTERS, {
    enabled: Boolean(data),
    // The REST read just painted this list; the stream only sends changes.
    skipInitialReplay: true,
    paintView: "rail",
  });
  useTimelinePaintCommit("rail", data);
  const [switcherOpen, setSwitcherOpenState] = useState(false);
  const switcherLabel = mac ? "⌘K" : "Ctrl+K";
  // Focus goes back where it was before the switcher opened (the composer,
  // a rail row), read before the switcher's own field takes it.
  const focusBeforeSwitcher = useRef<HTMLElement | null>(null);
  const switcherOpenRef = useRef(false);
  const setSwitcherOpen = useCallback((next: boolean | ((open: boolean) => boolean)) => {
    const open = switcherOpenRef.current;
    const value = typeof next === "function" ? next(open) : next;
    if (value === open) return;
    switcherOpenRef.current = value;
    if (value) {
      focusBeforeSwitcher.current =
        document.activeElement instanceof HTMLElement ? document.activeElement : null;
    } else {
      const target = focusBeforeSwitcher.current;
      focusBeforeSwitcher.current = null;
      queueMicrotask(() => {
        if (target?.isConnected) target.focus();
      });
    }
    setSwitcherOpenState(value);
  }, []);

  const rows = useMemo(
    () => buildRailRows(data?.sessions ?? [], nowMs, activeSession),
    [data?.sessions, nowMs, activeSession],
  );
  // ⌘K is a search: it finds every listed session, automation runs included.
  // Skip building the second row list while the switcher modal is closed.
  const switcherRows = useMemo(
    () =>
      switcherOpen
        ? buildRailRows(data?.sessions ?? [], nowMs, activeSession, { includeAutomation: true })
        : [],
    [switcherOpen, data?.sessions, nowMs, activeSession],
  );
  useSessionFollow(
    useMemo(() => rows.map((row) => row.id), [rows]),
    activeSessionId,
  );

  const openSession = useCallback(
    (sessionId: string) => {
      if (sessionId === activeSessionId) return;
      navigate(`/timeline/${sessionId}`, { state: { from: returnTo } });
    },
    [activeSessionId, navigate, returnTo],
  );

  const hasDraft = useContext(HasLaunchDraft);
  const openNewSession = useCallback(() => {
    if (location.pathname === NEW_SESSION_PATH) {
      document.querySelector<HTMLTextAreaElement>(".new-session textarea")?.focus();
      return;
    }
    navigate(NEW_SESSION_PATH, { state: { from: returnTo } });
  }, [location.pathname, navigate, returnTo]);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.repeat || event.isComposing) return;
      if (isNewSessionHotkey(event, mac) && !isEditableTarget(event.target)) {
        event.preventDefault();
        setSwitcherOpen(false);
        openNewSession();
        return;
      }
      if (isSwitcherHotkey(event, mac)) {
        event.preventDefault();
        setSwitcherOpen((open) => !open);
        return;
      }
      if (switcherOpen) return;
      const index = railHotkeyIndex(event, mac);
      if (index == null || index >= Math.min(rows.length, RAIL_HOTKEY_COUNT)) return;
      // Alt+digit types characters on some layouts; never take it from a field.
      // Control+digit types nothing on a Mac, so it works from the composer too,
      // the way terminal tabs do.
      if (!mac && isEditableTarget(event.target)) return;
      event.preventDefault();
      openSession(rows[index].id);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [mac, openNewSession, openSession, rows, setSwitcherOpen, switcherOpen]);

  const switcherCardToRow = useCallback(
    (card: TimelineSessionCard) => rowFromCard(card, "history", nowMs),
    [nowMs],
  );

  const { markDone } = useMarkSessionDone();
  const strip = layout === "strip";
  const groups: RailGroup[] = ["open", "history"];

  const renderRow = (row: RailRow, index: number) => {
    const active = row.id === activeSessionId;
    const hotkey = index < RAIL_HOTKEY_COUNT ? railHotkeyLabel(index, mac) : null;
    const flag = railStatusFlag(row);
    const dotState = flag === "Failed" ? "failed" : flag ? "waiting" : row.lamp;
    const fullStatus = row.stateText || "status unknown";
    const detail = strip ? null : row.detail?.trim() || null;
    return (
      <li key={row.id} className="session-rail__item">
        <button
          type="button"
          className={`session-rail__row${active ? " is-active" : ""}${detail ? " has-detail" : ""}${row.unread ? " is-unread" : ""}`}
          aria-current={active ? "page" : undefined}
          aria-keyshortcuts={hotkey ? (mac ? `Control+${index + 1}` : `Alt+${index + 1}`) : undefined}
          aria-label={[row.title, row.host, fullStatus].filter(Boolean).join(", ")}
          data-testid="session-rail-row"
          data-session-id={row.id}
          data-group={row.group}
          data-unread={row.unread ? "true" : undefined}
          onClick={() => {
            openSession(row.id);
            if (layout === "overlay") onExpandedChange?.(false);
          }}
          title={[row.title, row.host, row.stateText, hotkey].filter(Boolean).join(" · ")}
        >
          <span className="session-rail__glyph">
            {row.provider ? <ProviderGlyph provider={row.provider} size={14} /> : null}
            {strip ? (
              <RailDot state={dotState} />
            ) : null}
          </span>
          {strip ? null : (
            <>
              <span className="session-rail__title">
                {row.unread ? <span className="session-rail__unread-dot" aria-hidden="true" /> : null}
                {row.title}
              </span>
              <span className="session-rail__status" data-state={dotState} aria-hidden="true">
                {flag ? <span className="session-rail__flag">{flag}</span> : null}
                {row.hearth ? (
                  <HearthLamp sessionKey={row.id} snapshot={row.hearth} state={dotState} label="" title={fullStatus} />
                ) : (
                  <RailDot state={dotState} />
                )}
              </span>
              {detail ? (
                <span
                  className="session-rail__detail"
                  data-state={
                    row.goal && !row.needsUser
                      ? "goal"
                      : row.hearth?.mode === "background"
                        ? "background"
                        : dotState
                  }
                  data-testid="session-rail-detail"
                >
                  {detail}
                </span>
              ) : null}
            </>
          )}
        </button>
        {!strip && row.canDone ? (
          <button
            type="button"
            className="session-rail__done-btn"
            title="Mark Done (move to History)"
            aria-label={`Mark ${row.title} Done`}
            data-testid="session-rail-done-button"
            onClick={(event) => {
              event.stopPropagation();
              void markDone(row.id, row.lastResultAt ?? null);
            }}
          >
            <svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
              <polyline points="20 6 9 17 4 12" />
            </svg>
          </button>
        ) : null}
      </li>
    );
  };

  return (
    <nav
      className={`session-rail session-rail--${layout}`}
      aria-label="Sessions"
      data-testid="session-rail"
    >
      <div className="session-rail__head">
        {strip ? (
          <button
            type="button"
            className="session-rail__toggle"
            onClick={() => onExpandedChange?.(true)}
            title="Show sessions"
            aria-label="Show sessions"
            aria-expanded={false}
            data-testid="session-rail-expand"
          >
            <span aria-hidden="true">»</span>
          </button>
        ) : (
          <>
            <span>Sessions</span>
            <span className="session-rail__head-actions">
              <button
                type="button"
                className="session-rail__find"
                onClick={() => setSwitcherOpen(true)}
                title={`Switch session (${switcherLabel})`}
                data-testid="session-switcher-open"
              >
                <SearchIcon width={12} height={12} />
                <span className="session-rail__find-key">{switcherLabel}</span>
                <span className="sr-only">Switch session</span>
              </button>
              <Link to={returnTo} className="session-rail__all">
                Timeline
              </Link>
              {layout === "overlay" ? (
                <button
                  type="button"
                  className="session-rail__toggle"
                  onClick={() => onExpandedChange?.(false)}
                  title="Hide sessions"
                  aria-label="Hide sessions"
                  aria-expanded
                  data-testid="session-rail-collapse"
                >
                  <XIcon width={12} height={12} />
                </button>
              ) : null}
            </span>
          </>
        )}
      </div>
      {strip ? (
        <button
          type="button"
          className={`session-rail__new session-rail__new--icon${onNewSession ? " is-active" : ""}`}
          onClick={openNewSession}
          title={`New session (${newSessionKey})`}
          aria-label="New session"
          aria-current={onNewSession ? "page" : undefined}
          aria-keyshortcuts={mac ? "Control+N" : "Alt+N"}
          data-testid="session-rail-new"
        >
          <PlusIcon width={14} height={14} />
        </button>
      ) : (
        <button
          type="button"
          className={`session-rail__new${onNewSession ? " is-active" : ""}`}
          onClick={() => {
            openNewSession();
            if (layout === "overlay") onExpandedChange?.(false);
          }}
          aria-current={onNewSession ? "page" : undefined}
          aria-keyshortcuts={mac ? "Control+N" : "Alt+N"}
          data-testid="session-rail-new"
        >
          <PlusIcon width={14} height={14} />
          <span>New session</span>
          {hasDraft && !onNewSession && <small>Draft</small>}
          <kbd className="session-rail__new-key">{newSessionKey}</kbd>
        </button>
      )}
      {switcherOpen
        ? createPortal(
            <SessionSwitcher
              rows={switcherRows}
              activeSessionId={activeSessionId}
              cardToRow={switcherCardToRow}
              shortcutLabel={switcherLabel}
              onClose={() => setSwitcherOpen(false)}
              onOpen={(sessionId) => {
                setSwitcherOpen(false);
                openSession(sessionId);
              }}
            />,
            document.body,
          )
        : null}
      {groups.map((group) => {
        const groupRows = rows
          .map((row, index) => ({ row, index }))
          .filter(({ row }) => row.group === group);
        if (groupRows.length === 0) return null;
        return (
          <section key={group} className="session-rail__group" aria-label={GROUP_LABEL[group]}>
            {strip ? null : (
              <h3 className="session-rail__group-label">
                {GROUP_LABEL[group]}
                <span className="session-rail__group-count">{groupRows.length}</span>
              </h3>
            )}
            <ol className="session-rail__list">{groupRows.map(({ row, index }) => renderRow(row, index))}</ol>
          </section>
        );
      })}
    </nav>
  );
}

/**
 * The persistent frame around the per-session route: the rail beside the
 * page on wide screens, inside the app's menu drawer on phones.
 */
export function SessionRailFrame({
  activeSessionId,
  returnTo,
  children,
}: {
  activeSessionId: string | null;
  returnTo: string;
  children: ReactNode;
}) {
  const narrow = useMediaQuery("(max-width: 767px)");
  // Below this the docked rail would squeeze the transcript: the rail
  // becomes a strip of glyphs that opens over the page instead.
  const compact = useMediaQuery("(max-width: 1199px)");
  const docked = !narrow && !compact;
  const mobileSlot = useMobileNavSlot();
  const [activeSession, setActiveSession] = useState<RailActiveSession | null>(null);
  const [expanded, setExpanded] = useState(false);
  const [storedWidth, setStoredWidth] = useStoredState<number | null>(
    RAIL_WIDTH_STORAGE_KEY,
    null,
    parseRailWidth,
  );
  const [resizing, setResizing] = useState(false);
  const frameRef = useRef<HTMLDivElement | null>(null);
  const dragRef = useRef<{
    pointerId: number;
    startX: number;
    startWidth: number;
    frameWidth: number;
    liveWidth: number;
  } | null>(null);
  const rafRef = useRef<number | null>(null);

  const reportActiveSession = useCallback((next: RailActiveSession | null) => {
    setActiveSession((previous) =>
      previous && next && JSON.stringify(previous) === JSON.stringify(next) ? previous : next,
    );
  }, []);

  useEffect(() => {
    if (!compact) setExpanded(false);
  }, [compact]);

  useEffect(() => {
    return () => {
      if (rafRef.current !== null) {
        cancelAnimationFrame(rafRef.current);
      }
    };
  }, []);

  useEffect(() => {
    if (!expanded) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") setExpanded(false);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [expanded]);

  const currentDockedWidth = useCallback((): number => {
    if (storedWidth !== null) return storedWidth;
    const railEl = frameRef.current?.querySelector<HTMLElement>(".session-rail--docked");
    const measured = railEl?.getBoundingClientRect().width;
    return measured && measured > 0 ? Math.round(measured) : RAIL_WIDTH_DEFAULT;
  }, [storedWidth]);

  const handleResizerPointerDown = useCallback(
    (event: ReactPointerEvent<HTMLDivElement>) => {
      if (!docked || (event.button !== undefined && event.button !== 0)) return;
      event.preventDefault();
      const frameEl = frameRef.current;
      const frameWidth = frameEl?.getBoundingClientRect().width ?? 0;
      const startWidth = currentDockedWidth();
      const startX = Number.isFinite(event.clientX) ? event.clientX : 0;
      dragRef.current = {
        pointerId: event.pointerId,
        startX,
        startWidth,
        frameWidth,
        liveWidth: startWidth,
      };
      event.currentTarget.setPointerCapture?.(event.pointerId);
      setResizing(true);
    },
    [currentDockedWidth, docked],
  );

  const handleResizerPointerMove = useCallback((event: ReactPointerEvent<HTMLDivElement>) => {
    const drag = dragRef.current;
    if (!drag || drag.pointerId !== event.pointerId || !Number.isFinite(event.clientX)) return;
    const nextWidth = clampRailWidth(drag.startWidth + (event.clientX - drag.startX), drag.frameWidth);
    drag.liveWidth = nextWidth;
    if (rafRef.current !== null) return;
    rafRef.current = requestAnimationFrame(() => {
      rafRef.current = null;
      const current = dragRef.current;
      if (!current || !frameRef.current) return;
      frameRef.current.style.setProperty("--session-rail-width", `${current.liveWidth}px`);
    });
  }, []);

  const finishResize = useCallback(
    (event: ReactPointerEvent<HTMLDivElement>) => {
      const drag = dragRef.current;
      if (!drag || drag.pointerId !== event.pointerId) return;
      dragRef.current = null;
      if (rafRef.current !== null) {
        cancelAnimationFrame(rafRef.current);
        rafRef.current = null;
      }
      if (event.currentTarget.hasPointerCapture?.(event.pointerId)) {
        event.currentTarget.releasePointerCapture(event.pointerId);
      }
      const finalWidth = Number.isFinite(event.clientX)
        ? clampRailWidth(drag.startWidth + (event.clientX - drag.startX), drag.frameWidth)
        : drag.liveWidth;
      frameRef.current?.style.setProperty("--session-rail-width", `${finalWidth}px`);
      setResizing(false);
      setStoredWidth(finalWidth);
    },
    [setStoredWidth],
  );

  const handleResizerKeyDown = useCallback(
    (event: ReactKeyboardEvent<HTMLDivElement>) => {
      if (!docked) return;
      const step = event.shiftKey ? RAIL_KEYBOARD_STEP_LARGE : RAIL_KEYBOARD_STEP;
      const frameWidth = frameRef.current?.getBoundingClientRect().width;
      const base = currentDockedWidth();
      let next: number | null = null;
      if (event.key === "ArrowLeft") next = clampRailWidth(base - step, frameWidth);
      else if (event.key === "ArrowRight") next = clampRailWidth(base + step, frameWidth);
      else if (event.key === "Home") next = RAIL_WIDTH_MIN;
      else if (event.key === "End") next = clampRailWidth(RAIL_WIDTH_MAX, frameWidth);
      if (next === null) return;
      event.preventDefault();
      setStoredWidth(next);
    },
    [currentDockedWidth, docked, setStoredWidth],
  );

  const handleResizerDoubleClick = useCallback(() => {
    if (!docked) return;
    frameRef.current?.style.removeProperty("--session-rail-width");
    setStoredWidth(null);
  }, [docked, setStoredWidth]);

  const context = useMemo<SessionRailContextValue>(
    () => ({ reportActiveSession }),
    [reportActiveSession],
  );

  const railFor = (layout: "docked" | "strip" | "overlay" | "drawer") => (
    <SessionRail
      activeSessionId={activeSessionId}
      activeSession={activeSession?.id === activeSessionId ? activeSession : null}
      returnTo={returnTo}
      layout={layout}
      onExpandedChange={setExpanded}
    />
  );

  let rail: ReactNode;
  if (narrow) {
    rail = mobileSlot ? createPortal(railFor("drawer"), mobileSlot) : null;
  } else if (compact && expanded) {
    rail = (
      <>
        <button
          type="button"
          className="session-rail-frame__scrim"
          aria-label="Hide sessions"
          onClick={() => setExpanded(false)}
        />
        {railFor("overlay")}
      </>
    );
  } else {
    rail = railFor(compact ? "strip" : "docked");
  }

  const frameStyle: CSSProperties | undefined =
    docked && storedWidth !== null
      ? ({ "--session-rail-width": `${storedWidth}px` } as CSSProperties)
      : undefined;

  return (
    <SessionRailContext.Provider value={context}>
      <div
        ref={frameRef}
        className={`session-rail-frame${compact && !narrow ? " session-rail-frame--compact" : ""}`}
        data-resizing={resizing ? "true" : undefined}
        style={frameStyle}
      >
        {rail}
        {docked ? (
          <div
            role="separator"
            aria-orientation="vertical"
            aria-label="Resize session rail"
            aria-valuemin={RAIL_WIDTH_MIN}
            aria-valuemax={RAIL_WIDTH_MAX}
            aria-valuenow={storedWidth ?? RAIL_WIDTH_DEFAULT}
            tabIndex={0}
            className="session-rail-resizer"
            data-testid="session-rail-resizer"
            title="Drag to resize · Double-click to reset"
            onPointerDown={handleResizerPointerDown}
            onPointerMove={handleResizerPointerMove}
            onPointerUp={finishResize}
            onPointerCancel={finishResize}
            onKeyDown={handleResizerKeyDown}
            onDoubleClick={handleResizerDoubleClick}
          />
        ) : null}
        <div className="session-rail-frame__main">{children}</div>
      </div>
    </SessionRailContext.Provider>
  );
}
