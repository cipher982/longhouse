"""The id a transcript row is served under: unique within its session, and permanent.

The engine mints a row's id from the provider's own id for the record or from
the record's place in its source file (transcript-revision-sync.md, "Row
identity"). A place is unique only within its source, and one session can hold
several sources: Antigravity workers shipped into their parent before workers
were sessions of their own, OMP task children, a resumed Claude conversation
written to a second file, the same conversation shipped from two files. The
clients keep one row per id, so a repeated id hid rows: 343 of 918 in one
Antigravity session on david010, 32 of its 51 prompts.

The session's primary source is the one holding its first row (the render
generation's first order key). Its rows keep the engine id, so most ids a
client, cursor, receipt or fact already holds are unchanged. A row from any
other source either repeats a primary row (same engine id at the same time: a
resumed Claude file copies the earlier messages, a conversation shipped twice)
and is that row, served once; or it is its own row, served as
``src-<tag>:<engine id>`` where the tag names its source. The tag is a prefix so
a prompt's ``-text-N`` fragments still extend its id.

The engine id stays on the wire as ``event_id`` for everything the server joins
by it (facts, receipts, branches, cursor tags); only the served ``id`` changes.
"""

from __future__ import annotations

import hashlib
import json
import logging
from collections.abc import Mapping
from collections.abc import Sequence
from typing import Any

logger = logging.getLogger(__name__)

SOURCE_TAG_HEX = 8

Source = tuple[str, str]
OrderKey = tuple[int, str, str, str, str, int, int]


def primary_source(first_order_key: object) -> Source | None:
    """(machine_id, opaque_source_id) of a generation's first row, or None when it has none."""

    key = first_order_key
    if isinstance(key, str):
        try:
            key = json.loads(key)
        except json.JSONDecodeError:
            return None
    if not isinstance(key, Sequence) or isinstance(key, str) or len(key) != 7:
        return None
    machine_id, opaque_source_id = key[1], key[3]
    if not isinstance(machine_id, str) or not isinstance(opaque_source_id, str):
        return None
    return machine_id, opaque_source_id


def source_tag(machine_id: str, opaque_source_id: str) -> str:
    return hashlib.sha256(f"{machine_id}\0{opaque_source_id}".encode()).hexdigest()[:SOURCE_TAG_HEX]


def served_row_id(event_id: str, *, machine_id: str, opaque_source_id: str, primary: Source | None) -> str:
    """The id a row is served under, before copies are folded (see ``serve_unique_rows``)."""

    if primary is None or (machine_id, opaque_source_id) == primary:
        return event_id
    return f"src-{source_tag(machine_id, opaque_source_id)}:{event_id}"


def served_event_id(event: Mapping[str, Any]) -> str:
    """The id clients key a wire row by: its ``served_id``, else (a row built without one) its engine id."""

    return str(event.get("served_id") or event["event_id"])


class ReadCopies:
    """Which rows of one read are copies, from every record the read decoded (served or not).

    A copy is a record written twice: a row from another source with a primary
    row's engine id at the same time (a resumed Claude file repeats the earlier
    messages, a conversation shipped from two files), or a row one source holds
    twice at the same time. The first by order key is the row; the others are
    not served. Copies share their time, and the reader reads every row of a
    boundary timestamp, so a read that could serve a copy holds its original.
    """

    def __init__(self, primary: Source | None) -> None:
        self.primary = primary
        self._primary_rows: set[tuple[str, int]] = set()
        self._first: dict[tuple[str, int], OrderKey] = {}
        self._may_fold = False

    def see(self, *, machine_id: str, opaque_source_id: str, event_id: str, key: OrderKey) -> None:
        served = served_row_id(event_id, machine_id=machine_id, opaque_source_id=opaque_source_id, primary=self.primary)
        if served == event_id:
            self._primary_rows.add((event_id, key[0]))
        else:
            self._may_fold = True
        slot = (served, key[0])
        first = self._first.get(slot)
        if first is None:
            self._first[slot] = key
        else:
            self._may_fold = True
            if key < first:
                self._first[slot] = key

    def is_copy(self, key: OrderKey, wire: Mapping[str, Any]) -> bool:
        engine_id = str(wire["event_id"])
        served = served_event_id(wire)
        if served != engine_id and (engine_id, key[0]) in self._primary_rows:
            return True
        return self._first.get((served, key[0]), key) != key

    def fold(self, rows: list[tuple[OrderKey, dict[str, Any]]]) -> list[tuple[OrderKey, dict[str, Any]]]:
        if not self._may_fold:
            return rows
        return [(key, wire) for key, wire in rows if not self.is_copy(key, wire)]


def name_repeats(rows: list[tuple[OrderKey, dict[str, Any]]], *, session_id: object = None) -> list[tuple[OrderKey, dict[str, Any]]]:
    """Give a row whose served id an earlier row of this response already has the id of its place.

    Only a source that gives two different records one engine id gets here
    (an engine defect: copies are folded first); the response still never
    carries one id twice, and the repeat is logged.
    """

    seen: set[str] = set()
    repeats = 0
    for key, wire in rows:
        served = served_event_id(wire)
        if served in seen:
            repeats += 1
            served = f"pos-{key[5]}.{key[6]}:{served}"
            wire["served_id"] = served
        seen.add(served)
    if repeats:
        logger.warning("transcript rows repeat an engine id within one source session_id=%s repeats=%s", session_id, repeats)
    return rows
