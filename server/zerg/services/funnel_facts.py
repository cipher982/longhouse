"""Content-free usage facts a consenting hosted tester's tenant keeps about itself.

A hosted alpha needs to know, for a handful of known testers, whether each reached
first backfill, first phone view and a day-7 return. This is the tenant's half: a handful of counters and dates, kept in a tiny side file next to
the live catalog and read by the operating control plane through
`GET /api/internal/funnel` (routers/internal_funnel.py).

Ground rules, all enforced here:

* Off by default. `LONGHOUSE_FUNNEL_FACTS=1` is set on a tenant only by the
  control plane, at the moment a hosted tester agrees to it. A self-hosted
  Runtime Host never sets it, so it records nothing and there is no route that
  answers.
* Pull only. Nothing is sent anywhere; the control plane asks, with this
  tenant's own internal secret (which a hosted tenant is given by the control
  plane that operates it).
* Content-free. The vocabulary is fixed below: a milestone name with the time it
  first happened, and a (day, surface) pair. With expanded consent the same file also keeps
  daily counts by action, surface and outcome, with first and last timestamps. `observe_request` reads the method,
  route and query string of a finished request to decide *whether* it was a
  search or a steer, then keeps only that fact: no query text, path, session id,
  user id, prompt or transcript is ever stored or returned.
* Never in the way. Every failure is swallowed; a request never waits on or
  fails because of this file. Writes are rare (each milestone once ever, each
  surface once per day) and run off the event loop.

The catalog-derived facts (tokens, provider totals, Console outcomes) are read separately,
through one catalogd read RPC, and merged into the same document.
"""

from __future__ import annotations

import asyncio
import logging
import os
import re
import sqlite3
import threading
from contextlib import closing
from datetime import UTC
from datetime import datetime
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs

from starlette.types import Scope

logger = logging.getLogger(__name__)

SCHEMA = "longhouse.tenant-funnel.v1"

# The complete vocabulary. Anything else is refused at the door of `note`.
MILESTONES = ("search", "steer", "phone_view", "heartbeat")
WEB_ACTIONS = frozenset(
    {
        "timeline_visible",
        "setup_view",
        "command_copy",
        "address_copy",
        "copy_failed",
        "mac_download",
        "open_shadow",
        "open_helm",
        "open_console",
        "open_unknown",
    }
)
POST_ACTIONS = {
    "/api/devices/connect-codes": "approve_device",
    "/api/devices/tokens": "create_token",
    "/api/sessions/console": "start_console",
}
USAGE_ACTIONS = WEB_ACTIONS | set(POST_ACTIONS.values()) | {"search", "steer", "resume_intent", "continuation", "phone_detail"}
SURFACES = ("web", "ios")

# The iOS app's default User-Agent is `Longhouse/<build> CFNetwork/<v> Darwin/<v>`
# (PRODUCT_NAME=Longhouse); two requests set `Longhouse-iOS` explicitly. The
# widget (`LonghouseWidget/...`) is not a person looking at the app.
_IOS_USER_AGENT = re.compile(r"^(Longhouse-iOS\b|Longhouse/[^\s]+ CFNetwork/)")

# Routes whose success means "a person searched" / "a person sent an instruction".
# Wire paths, as the outermost middleware sees them (the API is mounted at /api).
_SEARCH_PATHS = frozenset({"/api/timeline/sessions", "/api/timeline/recall"})
_STEER_PATH = re.compile(r"^/api/sessions/[^/]+/(input|inputs-multipart|send-live)$")
# Opening one session (detail, tail, events...). `stream`, `semantic` and `summary` are not sessions.
_OPEN_SESSION_PATH = re.compile(r"^/api/timeline/sessions/(?!stream$|semantic$|summary$)[^/]+(/(?!stream$)[^/]+)*$")

_SCHEMA_SQL = (
    "CREATE TABLE IF NOT EXISTS milestones (name TEXT PRIMARY KEY, first_at TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS active_days (day TEXT NOT NULL, surface TEXT NOT NULL, PRIMARY KEY (day, surface))",
)


def _now() -> datetime:
    return datetime.now(UTC)


def _stamp(moment: datetime) -> str:
    return moment.replace(microsecond=0).isoformat().replace("+00:00", "Z")


class FunnelFactsStore:
    """The side file. One short connection per write; writes are rare."""

    def __init__(self, path: Path) -> None:
        self.path = path
        self._lock = threading.Lock()
        self._seen: set[tuple[str, str]] = set()
        self._ready = False

    def _connect(self) -> sqlite3.Connection:
        connection = sqlite3.connect(self.path, timeout=1.0)
        if not self._ready:
            for statement in _SCHEMA_SQL:
                connection.execute(statement)
            if usage_enabled():
                connection.execute(
                    """CREATE TABLE IF NOT EXISTS daily_usage (
                       day TEXT, surface TEXT, action TEXT, outcome TEXT, count INTEGER, first_at TEXT, last_at TEXT,
                       PRIMARY KEY(day, surface, action, outcome))"""
                )
            connection.commit()
            self._ready = True
        return connection

    @staticmethod
    def _keys(surface: str, milestones: list[str], moment: datetime) -> list[tuple[str, str]]:
        return [(f"active:{surface}", moment.strftime("%Y-%m-%d"))] + [(name, "ever") for name in milestones]

    def pending(self, surface: str, milestones: list[str], *, at: datetime | None = None) -> bool:
        """Whether recording this observation would write anything new."""
        with self._lock:
            return any(key not in self._seen for key in self._keys(surface, milestones, at or _now()))

    def has_heartbeat(self) -> bool:
        with self._lock:
            return ("heartbeat", "ever") in self._seen

    def _mark(self, key: tuple[str, str]) -> None:
        with self._lock:
            self._seen.add(key)

    def note_milestone(self, name: str, *, at: datetime | None = None) -> bool:
        """Record that `name` has happened. Only the first time is kept."""
        if name not in MILESTONES:
            raise ValueError(f"unknown milestone {name!r}")
        key = (name, "ever")
        if key in self._seen:
            return False
        with closing(self._connect()) as connection, connection:
            connection.execute("INSERT OR IGNORE INTO milestones (name, first_at) VALUES (?, ?)", (name, _stamp(at or _now())))
        self._mark(key)  # only after the write landed: a failure is retried on the next request
        return True

    def note_active(self, surface: str, *, at: datetime | None = None) -> bool:
        """Record that a person used `surface` today (UTC). Once per day per surface."""
        if surface not in SURFACES:
            raise ValueError(f"unknown surface {surface!r}")
        moment = at or _now()
        key = (f"active:{surface}", moment.strftime("%Y-%m-%d"))
        if key in self._seen:
            return False
        with closing(self._connect()) as connection, connection:
            connection.execute("INSERT OR IGNORE INTO active_days (day, surface) VALUES (?, ?)", (key[1], surface))
        self._mark(key)
        return True

    def note_usage(self, surface: str, action: str, outcome: str, at: datetime) -> None:
        if surface not in SURFACES or action not in USAGE_ACTIONS or outcome not in ("ok", "4xx", "5xx"):
            raise ValueError("unsupported usage bucket")
        stamp = _stamp(at)
        with closing(self._connect()) as connection, connection:
            connection.execute(
                """INSERT INTO daily_usage VALUES (?, ?, ?, ?, 1, ?, ?)
                ON CONFLICT(day, surface, action, outcome) DO UPDATE SET
                    count=count+1, first_at=min(first_at,excluded.first_at), last_at=max(last_at,excluded.last_at)""",
                (stamp[:10], surface, action, outcome, stamp, stamp),
            )

    def snapshot(self) -> dict[str, Any]:
        if not self.path.exists():
            return {"milestones": {}, "active_days": {surface: [] for surface in SURFACES}}
        connection = sqlite3.connect(f"file:{self.path}?mode=ro", uri=True, timeout=1.0)
        try:
            milestones = {name: {"first_at": first} for name, first in connection.execute("SELECT name, first_at FROM milestones")}
            days: dict[str, list[str]] = {surface: [] for surface in SURFACES}
            for day, surface in connection.execute("SELECT day, surface FROM active_days ORDER BY day"):
                days.setdefault(surface, []).append(day)
            result: dict[str, Any] = {"milestones": milestones, "active_days": days}
            if usage_enabled() and connection.execute("SELECT 1 FROM sqlite_master WHERE name='daily_usage'").fetchone():
                connection.row_factory = sqlite3.Row
                result["daily_usage"] = [
                    dict(row)
                    for row in connection.execute(
                        "SELECT day,surface,action,outcome,count,first_at,last_at FROM daily_usage ORDER BY day,first_at,surface,action,outcome"
                    )
                ]
            return result
        finally:
            connection.close()


_store: FunnelFactsStore | None = None
_store_guard = threading.Lock()


def funnel_facts_path() -> Path | None:
    """The side file lives beside the live catalog; None when that is not a file."""
    from zerg.config import get_settings_unchecked
    from zerg.config import sqlite_file_path

    live = sqlite_file_path(get_settings_unchecked().live_database_url)
    return live.parent / "funnel-facts.sqlite3" if live is not None else None


def get_store() -> FunnelFactsStore | None:
    global _store
    with _store_guard:
        if _store is None:
            path = funnel_facts_path()
            if path is None:
                return None
            _store = FunnelFactsStore(path)
        return _store


def reset_store_for_tests() -> None:
    global _store
    with _store_guard:
        _store = None


def enabled() -> bool:
    """One environment lookup per request; the settings object is not rebuilt for a feature that is off."""
    return os.environ.get("LONGHOUSE_FUNNEL_FACTS", "").strip().lower() in {"1", "true", "yes", "on"}


def usage_enabled() -> bool:
    # Set together only for tenants launched with the expanded consent card.
    return enabled() and os.environ.get("LONGHOUSE_FUNNEL_USAGE") == "1"


def _headers(scope: Scope) -> dict[str, str]:
    return {key.decode("latin-1").lower(): value.decode("latin-1") for key, value in scope.get("headers", ())}


def _action(scope: Scope, extended: bool) -> str | None:
    path, method = scope.get("path", ""), scope.get("method", "")
    if method == "GET":
        if path in _SEARCH_PATHS:
            query = parse_qs(scope.get("query_string", b"").decode("latin-1")).get("query", [""])[0]
            return "search" if query.strip() else None
        if _OPEN_SESSION_PATH.match(path):
            return "detail"
    if method == "POST":
        if _STEER_PATH.match(path):
            return "steer"
        if extended:
            if path == "/api/telemetry/usage":
                return (scope.get("state") or {}).get("usage_action")
            if re.fullmatch(r"/api/timeline/sessions/[^/]+/resume-intent", path):
                return "resume_intent"
            if re.fullmatch(r"/api/sessions/[^/]+/continuations", path):
                return "continuation"
            return POST_ACTIONS.get(path)
    return None


def classify(scope: Scope, status_code: int, *, extended: bool = False) -> tuple[str | None, str | None]:
    """Return the surface and action. Only expanded consent covers failed requests."""
    if not (200 <= status_code < 300 or (extended and 400 <= status_code < 600)):
        return None, None
    if scope.get("type") != "http" or not str((scope.get("state") or {}).get("principal")).startswith("user:"):
        return None, None
    action = _action(scope, extended)
    if action is None:
        return None, None
    headers = _headers(scope)
    user_agent = headers.get("user-agent", "")
    if headers.get("authorization", "").lower().startswith("bearer "):
        if not _IOS_USER_AGENT.match(user_agent) or action in WEB_ACTIONS:
            return None, None
        return "ios", "phone_detail" if action == "detail" else action
    if not headers.get("cookie") or "mozilla" not in user_agent.lower():
        return None, None
    # A hover or focus can fetch a whole workspace. Only a visible web view
    # counts with the new client. Legacy clients keep their existing signal.
    if action == "detail" and extended:
        return None, None
    return "web", action


def _milestones(action: str) -> list[str]:
    if action in ("search", "steer"):
        return [action]
    return ["phone_view"] if action == "phone_detail" else []


def _record(store: FunnelFactsStore, surface: str, action: str, outcome: str, moment: datetime) -> None:
    try:
        if action == "heartbeat":
            store.note_milestone("heartbeat", at=moment)
            return
        if usage_enabled():
            store.note_usage(surface, action, outcome, moment)
        if outcome == "ok" and (
            action.startswith("open_") or action in {"detail", "phone_detail", "search", "steer", "start_console", "continuation"}
        ):
            store.note_active(surface, at=moment)
            for name in _milestones(action):
                store.note_milestone(name, at=moment)
    except Exception:  # noqa: BLE001 - facts must never affect the product
        logger.warning("funnel facts write failed", exc_info=True)


def observe_heartbeat() -> None:
    """Heartbeat requests bypass the access log. Only the committed write calls here."""
    try:
        if usage_enabled():
            store = get_store()
            if store is not None and not store.has_heartbeat():
                asyncio.get_running_loop().run_in_executor(None, _record, store, "machine", "heartbeat", "ok", _now())
    except Exception:  # noqa: BLE001
        logger.debug("funnel heartbeat observe failed", exc_info=True)


def observe_request(scope: Scope, status_code: int) -> None:
    """Schedule writes off the event loop. Only fixed labels and a timestamp reach the store."""
    try:
        if not enabled() or scope.get("type") != "http":
            return
        extended = usage_enabled()
        surface, action = classify(scope, status_code, extended=extended)
        if not surface or not action:
            return
        store = get_store()
        if store is None:
            return
        outcome = "ok" if status_code < 300 else "4xx" if status_code < 500 else "5xx"
        moment = _now()
        if extended or store.pending(surface, _milestones(action), at=moment):
            asyncio.get_running_loop().run_in_executor(None, _record, store, surface, action, outcome, moment)
    except Exception:  # noqa: BLE001
        logger.debug("funnel facts observe failed", exc_info=True)


def build_document(catalog_facts: dict[str, Any], side_facts: dict[str, Any]) -> dict[str, Any]:
    """The one document the control plane reads: catalog facts plus the side file."""
    devices = catalog_facts.get("devices") or {}
    milestones = dict(side_facts.get("milestones") or {})
    heartbeat = milestones.pop("heartbeat", {})
    document: dict[str, Any] = {
        "schema": SCHEMA,
        "generated_at": _stamp(_now()),
        # Only what the tester's consent card lists: when the first machine connected.
        "machines": {"first_connected_at": devices.get("first_created_at")},
        "providers": {
            row["provider"]: {"sessions": int(row["sessions"]), "first_shipped_at": row.get("first_shipped_at")}
            for row in catalog_facts.get("providers") or []
        },
        "milestones": milestones,
        "active_days": side_facts.get("active_days") or {surface: [] for surface in SURFACES},
    }
    if usage_enabled():
        document["machines"] = {"first_token_at": devices.get("first_created_at"), "first_connected_at": heartbeat.get("first_at")}
        document["daily_usage"] = side_facts.get("daily_usage", [])
        document["console_turns"] = catalog_facts.get("console_turns", [])
    return document
