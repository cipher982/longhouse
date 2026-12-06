"""The catalogd writer thread with four lanes: interactive, primary, history and derived.

Interactive work is a write a person is waiting on right now (a sent message's
receipt, an answered question, an archive or read mark). It is rare and small,
so the thread takes it before anything else: a burst of transcript commits must
not make a user's send time out behind it. It is admitted like primary work.

Source ingest, heartbeats, presence, input receipts and every other control
write are primary. Backfill ingest (a machine shipping years of old sessions
on its repair lane) is history: durable source writes, but a user's live
session and reads must not wait behind a twenty-thousand-session import, so it
yields to primary work exactly as derived work does. Work that can be recomputed from source (render shadow
records, host render commits, projector bookkeeping) is derived. One thread
still performs every write, because SQLite has one writer, but derived work
may never take queue capacity or the thread's turn from primary work:

* admission: derived work is counted against its own small cap, and is refused
  while the primary queue is half full, so a flood of derived calls is rejected
  with a retry hint before it can make a heartbeat wait behind it;
* order: the thread takes primary work first. History and derived work run
  when no primary work waits, plus one item per `FAIR_SHARE` primary items, so
  a permanently busy primary lane cannot starve them forever. When both wait,
  they alternate, so a long import never starves the projectors that make it
  searchable.

See control-plane `docs/specs/production-storage-lifecycle.md` (derived work
never competes with source work).
"""

from __future__ import annotations

import threading
from collections import deque
from concurrent.futures import Future
from typing import Any
from typing import Callable

INTERACTIVE = "interactive"
PRIMARY = "primary"
HISTORY = "history"
DERIVED = "derived"

# One derived item runs after this many consecutive primary items when both
# lanes have work waiting.
FAIR_SHARE = 16


class WriterLanes:
    def __init__(self, *, thread_name: str = "catalogd-sqlite") -> None:
        self._lanes: dict[str, deque[tuple[Future, Callable[[], Any]]]] = {
            INTERACTIVE: deque(),
            PRIMARY: deque(),
            HISTORY: deque(),
            DERIVED: deque(),
        }
        self._cond = threading.Condition()
        self._closed = False
        self._primary_streak = 0
        self._history_turn = True
        self._thread = threading.Thread(target=self._run, name=thread_name, daemon=True)
        self._thread.start()

    def submit(self, lane: str, fn: Callable[[], Any]) -> Future:
        future: Future = Future()
        with self._cond:
            if self._closed:
                raise RuntimeError("writer lanes are shut down")
            self._lanes[lane].append((future, fn))
            self._cond.notify()
        return future

    def _next(self) -> tuple[Future, Callable[[], Any]] | None:
        with self._cond:
            while True:
                interactive, primary = self._lanes[INTERACTIVE], self._lanes[PRIMARY]
                history, derived = self._lanes[HISTORY], self._lanes[DERIVED]
                background = bool(history or derived)
                if interactive:
                    return interactive.popleft()
                if primary and (not background or self._primary_streak < FAIR_SHARE):
                    self._primary_streak += 1
                    return primary.popleft()
                if background:
                    self._primary_streak = 0
                    take_history = bool(history) and (not derived or self._history_turn)
                    self._history_turn = not take_history
                    return (history if take_history else derived).popleft()
                if self._closed:
                    return None
                self._cond.wait()

    def _run(self) -> None:
        while True:
            item = self._next()
            if item is None:
                return
            future, fn = item
            if not future.set_running_or_notify_cancel():
                continue
            try:
                future.set_result(fn())
            except BaseException as exc:  # noqa: BLE001 - delivered to the awaiting caller
                future.set_exception(exc)

    def shutdown(self, *, wait: bool = True, cancel_futures: bool = False) -> None:
        with self._cond:
            self._closed = True
            if cancel_futures:
                for lane in self._lanes.values():
                    while lane:
                        lane.popleft()[0].cancel()
            self._cond.notify_all()
        if wait:
            self._thread.join()
