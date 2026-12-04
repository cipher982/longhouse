import { type TimelineSessionCard } from "@/shared/api/agents";
import { getProjectLabel } from "@/shared/session/sessionLabels";
import { isSessionClosed } from "@/shared/session/sessionRuntime";
import { applyOrder, type InboxOrderState } from "./inboxOrder";

export type InboxGroupKind = "project" | "automation";

export interface InboxRepoGroup {
  /** Stable raw project key used for persisted drag ordering. */
  repo: string;
  sessions: TimelineSessionCard[];
  /** User-facing label; intentionally separate from the raw project key. */
  label: string;
  /** Optional explanation for non-project groups. */
  description: string | null;
  kind: InboxGroupKind;
}

export interface InboxLayout {
  shelf: TimelineSessionCard[];
  /** Visible history: all non-open sessions, grouped by project. */
  history: InboxRepoGroup[];
  historyCount: number;
  shelfCount?: number;
}


function parseMs(value: string | null | undefined): number {
  if (!value) return 0;
  const ms = Date.parse(value);
  return Number.isFinite(ms) ? ms : 0;
}

export function startedAtMs(card: TimelineSessionCard): number {
  return parseMs(card.head?.started_at);
}

/**
 * When a closed session last exited. Uses the head (latest run) close time so
 * a just-closed continuation floats up, falling back through last activity to
 * start time when `ended_at` is absent (e.g. inferred process_gone). This is
 * the same timestamp the card renders as "Closed Xh ago", so sort matches label.
 */
function closedAtMs(card: TimelineSessionCard): number {
  const head = card.head;
  return parseMs(head?.ended_at || head?.last_activity_at || head?.started_at) || startedAtMs(card);
}

function isCardClosed(card: TimelineSessionCard): boolean {
  const session = card.head;
  return isSessionClosed(session);
}

/**
 * History order: the latest of the owner's last composer input, Console Done
 * time, and the start time (close time once closed). Rows move only when the
 * owner acts, so a just-closed Helm or just-Done Console session lands on top
 * without agent activity reshuffling the list.
 */
export function historySortKey(card: TimelineSessionCard): number {
  const base = isCardClosed(card) ? closedAtMs(card) : startedAtMs(card);
  return Math.max(
    base,
    parseMs(card.head?.session_state?.last_user_input_at),
    parseMs(card.head?.session_state?.done_at),
  );
}

function explicitAutomationClassification(
  session: TimelineSessionCard["head"],
): boolean | null {
  const actor = session.launch_actor?.trim().toLowerCase();
  const origin = session.origin_kind?.trim().toLowerCase();
  const surface = session.launch_surface?.trim().toLowerCase();

  // Canonical launch provenance overrides the legacy workspace heuristic.
  // The server's normalizer emits human_shell/human_ui for direct human
  // launches; user is retained for older Console rows.
  if (actor === "human_shell" || actor === "human_ui" || actor === "user" || actor === "human") {
    return false;
  }
  if (actor === "automation") return true;
  if (origin === "hatch_automation" || origin === "test_or_canary" || origin?.includes("automation")) {
    return true;
  }
  if (surface === "hatch" || surface === "test" || surface === "ci" || surface === "provider_subprocess") {
    return true;
  }
  return null;
}

/**
 * Automation is declared provenance only. The server owns classification
 * (launch provenance, automation machine credentials) and hides what it
 * classifies; no client guesses from a folder name, so web and iOS agree
 * (control-plane docs/specs/automation-machine-credentials.md).
 */
export function isAutomationSession(
  session: TimelineSessionCard["head"],
  _resolvedRepo?: string,
): boolean {
  return explicitAutomationClassification(session) === true;
}

export function getInboxGroupPresentation(
  repo: string,
  sessions: readonly TimelineSessionCard[],
): Pick<InboxRepoGroup, "label" | "description" | "kind"> {
  const automation = sessions.length > 0 && sessions.every((session) => isAutomationSession(session.head, repo));
  if (automation) {
    return {
      label: "Automation runs",
      description: "Background work",
      kind: "automation",
    };
  }
  return {
    label: repo,
    description: null,
    kind: "project",
  };
}

function addToRepoMap(
  groups: Map<string, TimelineSessionCard[]>,
  repo: string,
  card: TimelineSessionCard,
): void {
  const list = groups.get(repo);
  if (list) list.push(card);
  else groups.set(repo, [card]);
}

/**
 * Is this card part of what the user is currently carrying?
 *
 * Reads the server's `working_set` tier rather than deciding locally. The
 * previous local predicate promoted a card when any control action was
 * available, or when it merely started within 24h. Both are the same mistake:
 * they rank on capability and age instead of on evidence the session is live.
 * Control grants never expire while terminals close constantly, so the shelf
 * grew without bound — 51 of 60 rows on a dogfood instance.
 *
 * `nowMs` is retained for signature stability with callers and tests; the
 * decision is no longer time-based.
 */
export function isOnShelf(card: TimelineSessionCard, _nowMs?: number): boolean {
  if (isCardClosed(card)) return false;
  return card.head?.session_state.working_set === "open";
}

/**
 * Is this card carrying an unacknowledged Console result?
 *
 * Server-derived (session_state.unread): a Console turn settled while the
 * session is Open and no human has opened it since. Rendered inline on the
 * Open row (bold title + dot) instead of moving the row into a separate band.
 */
export function isUnread(card: TimelineSessionCard): boolean {
  return card.head?.session_state.unread === true;
}

/**
 * Can the owner explicitly mark this Open Console session Done (move to History)?
 * Disabled while a turn is actively running or an answerable interaction is
 * pending (use Stop or answer first).
 */
export function canMarkSessionDone(card: TimelineSessionCard): boolean {
  if (!isOnShelf(card)) return false;
  const facts = card.head?.session_state;
  if (!facts || facts.mode !== "console") return false;
  if (facts.pending_interaction != null) return false;
  const activity = facts.activity.state;
  if (activity === "thinking" || activity === "executing") return false;
  const runLifecycle = facts.run?.lifecycle;
  const evidenceExpired = activity === "unknown" && facts.activity.raw_kind != null;
  if ((runLifecycle === "starting" || runLifecycle === "running") && !evidenceExpired) {
    return false;
  }
  return true;
}

/** Completion time of the unread result, for row labels. */
export function unreadResultAtMs(card: TimelineSessionCard): number {
  return parseMs(card.head?.session_state.last_result_at);
}

/**
 * Build the visible inbox layout:
 *   - Open (shelf): flat list of sessions the server says are open now
 *     (attached Helm/Shadow terminals, active work, and Console sessions not
 *     yet marked Done). Unread renders inline on the row.
 *   - History: every other session, grouped by project.
 */
export function buildInboxLayout(
  cards: TimelineSessionCard[],
  order?: InboxOrderState,
  nowMs?: number,
): InboxLayout {
  const now = nowMs ?? Date.now();

  const shelfCards: TimelineSessionCard[] = [];
  const historyByRepo = new Map<string, TimelineSessionCard[]>();

  for (const card of cards) {
    if (isOnShelf(card, now)) {
      shelfCards.push(card);
    } else {
      addToRepoMap(historyByRepo, getProjectLabel(card.head), card);
    }
  }

  shelfCards.sort((a, b) => startedAtMs(b) - startedAtMs(a));

  const makeGroup = (repo: string, sessions: TimelineSessionCard[]): InboxRepoGroup => ({
    repo,
    sessions,
    ...getInboxGroupPresentation(repo, sessions),
  });

  const toGroups = (
    byRepo: Map<string, TimelineSessionCard[]>,
    sortKey: (card: TimelineSessionCard) => number,
    groupPriority?: (group: InboxRepoGroup) => number,
  ): InboxRepoGroup[] => {
    const groups: InboxRepoGroup[] = [];
    for (const [repo, sessions] of byRepo) {
      sessions.sort((a, b) => sortKey(b) - sortKey(a));
      if (order?.sessionOrder?.[repo]?.length) {
        const defaultIds = sessions.map((s) => s.thread_id);
        const orderedIds = applyOrder(defaultIds, order.sessionOrder[repo]);
        const byId = new Map(sessions.map((s) => [s.thread_id, s]));
        const reordered = orderedIds
          .map((id) => byId.get(id))
          .filter((s): s is TimelineSessionCard => s != null);
        groups.push(makeGroup(repo, reordered));
      } else {
        groups.push(makeGroup(repo, sessions));
      }
    }
    groups.sort((a, b) => {
      const aPriority = groupPriority?.(a) ?? 0;
      const bPriority = groupPriority?.(b) ?? 0;
      if (aPriority !== bPriority) return aPriority - bPriority;
      const aTop = sortKey(a.sessions[0]);
      const bTop = sortKey(b.sessions[0]);
      if (aTop !== bTop) return bTop - aTop;
      return a.repo.localeCompare(b.repo);
    });
    if (order?.repoOrder?.length) {
      const defaultRepos = groups.filter((group) => group.kind !== "automation").map((g) => g.repo);
      const orderedRepos = applyOrder(defaultRepos, order.repoOrder);
      const byRepoName = new Map(groups.map((g) => [g.repo, g]));
      const orderedProjects = orderedRepos
        .map((r) => byRepoName.get(r))
        .filter((g): g is InboxRepoGroup => g != null && g.kind !== "automation");
      const automationGroups = groups.filter((group) => group.kind === "automation");
      return [...orderedProjects, ...automationGroups];
    }
    return groups;
  };

  const history = toGroups(historyByRepo, historySortKey, (group) => group.kind === "automation" ? 1 : 0);
  const historyCount = history.reduce((n, g) => n + g.sessions.length, 0);

  const shelfOrdered = applyShelfOrder(shelfCards, order?.shelfOrder);

  return {
    shelf: shelfOrdered,
    history,
    historyCount,
    shelfCount: shelfCards.length,
  };
}

function applyShelfOrder(
  cards: TimelineSessionCard[],
  shelfOrder?: string[],
): TimelineSessionCard[] {
  if (!shelfOrder?.length) return cards;
  const defaultIds = cards.map((s) => s.thread_id);
  const orderedIds = applyOrder(defaultIds, shelfOrder);
  const byId = new Map(cards.map((s) => [s.thread_id, s]));
  return orderedIds
    .map((id) => byId.get(id))
    .filter((s): s is TimelineSessionCard => s != null);
}
