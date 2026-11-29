"""One catalog read per wake burst, shared by every list stream subscriber.

Every timeline wake names a session, and each list stream subscriber (the
browser and iOS timeline stream, the machine sessions stream) used to answer
it with its own catalog read of the same sessions, then project and serialize
the same cards again: N subscribers cost N reads per burst.

``SharedReads`` coalesces them. A read request joins the open read for the
same key (owner and filter set) and adds its session ids to it. The read
starts a few event-loop turns after it opened, once every subscriber woken by
the same publish has joined, and one catalog call answers all of them. Each
subscriber still filters the result to its own ids and keeps its own
signatures, cursors and push timing.

Freshness: a request joins only a read that has not started yet, so the read
it gets always began after the wakes behind the request were published.
"""

from __future__ import annotations

import asyncio
import types
import weakref
from collections.abc import Callable
from collections.abc import Hashable
from collections.abc import Iterable
from dataclasses import dataclass
from typing import Any
from typing import Generic
from typing import TypeVar

T = TypeVar("T")

# Event-loop turns an open read waits for other subscribers to join it. Every
# subscriber a publish woke is scheduled in the same turn and reaches the hub
# within a turn or two; waiting a turn costs microseconds, not a timer.
GATHER_TURNS = 3


@types.coroutine
def _one_loop_turn():
    # What asyncio.sleep(0) does, without going through asyncio.sleep (tests
    # replace it to fake the streams' retry waits).
    yield


@dataclass(eq=False)
class _OpenRead:
    ids: set[str] | None
    single_attempt: bool
    run: Callable[[list[str] | None, bool], Any]
    future: asyncio.Future
    started: bool = False


class SharedReads(Generic[T]):
    """Coalesce concurrent reads with the same key into one call.

    ``run(ids, single_attempt)`` performs the read in a worker thread. ``ids``
    is the sorted union of every joined request's ids, or ``None`` for a read
    that takes no ids (a page read). ``single_attempt`` holds only when every
    joined request asked for it: a request that wants retries is not denied
    them by sharing.
    """

    def __init__(self, *, id_limit: int) -> None:
        self._id_limit = id_limit
        self._open: dict[Hashable, _OpenRead] = {}
        self._tasks: set[asyncio.Task] = set()
        self.reads_started = 0

    async def read(
        self,
        key: Hashable,
        *,
        ids: Iterable[str] | None,
        single_attempt: bool,
        run: Callable[[list[str] | None, bool], T],
    ) -> T:
        wanted = None if ids is None else set(ids)
        if wanted is not None and len(wanted) > self._id_limit:
            raise ValueError(f"a shared read takes at most {self._id_limit} ids")
        read = self._open.get(key)
        if read is None or (wanted is not None and read.ids is not None and len(read.ids | wanted) > self._id_limit):
            loop = asyncio.get_running_loop()
            read = _OpenRead(ids=None if wanted is None else set(), single_attempt=single_attempt, run=run, future=loop.create_future())
            # A result nobody is left to take must not log as never retrieved.
            read.future.add_done_callback(lambda future: future.cancelled() or future.exception())
            self._open[key] = read
            task = loop.create_task(self._start(key, read))
            self._tasks.add(task)
            task.add_done_callback(self._tasks.discard)
        else:
            read.single_attempt = read.single_attempt and single_attempt
        if wanted is not None and read.ids is not None:
            read.ids |= wanted
        # One subscriber leaving (its response closed) must not cancel the
        # read the others are waiting on.
        return await asyncio.shield(read.future)

    async def _start(self, key: Hashable, read: _OpenRead) -> None:
        try:
            try:
                for _ in range(GATHER_TURNS):
                    await _one_loop_turn()
            finally:
                read.started = True
                if self._open.get(key) is read:
                    del self._open[key]
            ids = None if read.ids is None else sorted(read.ids)
            self.reads_started += 1
            result = await asyncio.to_thread(read.run, ids, read.single_attempt)
        except asyncio.CancelledError:
            read.future.cancel()
            raise
        except Exception as exc:  # every joined subscriber handles it as its own read's failure
            if not read.future.done():
                read.future.set_exception(exc)
        else:
            if not read.future.done():
                read.future.set_result(result)


# One hub per event loop: a future belongs to the loop that made it.
_hubs: "weakref.WeakKeyDictionary[asyncio.AbstractEventLoop, SharedReads[Any]]" = weakref.WeakKeyDictionary()


def shared_reads(*, id_limit: int) -> SharedReads[Any]:
    loop = asyncio.get_running_loop()
    hub = _hubs.get(loop)
    if hub is None:
        hub = SharedReads(id_limit=id_limit)
        _hubs[loop] = hub
    return hub
