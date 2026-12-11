"""A session's served transcript as stored rows: order, frozen ids, diffs and chunks.

Pure functions only (no catalog, no object store, no projection). The control
plane spec ``transcript-replica.md`` (contract 1-4) is the why; the client side
of the same contract is ``web/src/shared/transcript/replica.ts``.

The projection (``zerg.services.storage_v2_workspace``) computes served rows at
read time. The materializer runs that projection over a suffix of the session
(from a turn boundary to the head) and stores what it returns. This module
turns those served items into stored rows and decides what changed:

- **Order.** A row's ``order`` is its render order key (the 7-tuple every
  reader sorts by) encoded as a fixed-width, ASCII-only string, so plain
  string comparison in Python, JavaScript and Swift equals tuple comparison
  (``encode_order``). A synthesized row (an API error fact, a failed send
  receipt, a crashed run, a machine sleep) has no render record; it is placed
  at the time of what caused it, after every real row of that microsecond
  (``synthesized_order``), the same place the projection's own sort gives it,
  and never at the edge of whatever window was read.
- **Body.** The served item minus what is minted per read: the generation
  cursor (a token naming one render generation) and the signed ``?mt=``
  credential on media and attachment URLs. The unsigned path is kept; it is
  the credential's stable input, and the read path signs it again.
- **Ids are frozen** (``assign_ids``). See its docstring for the rule and how
  each known instability of read-time ids is handled.
- **Diff** (``plan_changes``). Rows are compared by id on (order, body hash,
  hidden). A stored row the suffix covered and no longer returns gets a new
  version with ``hidden: true``. Nothing is ever deleted.
- **Chunks** (``rechunk``). Rows are stored in order-range chunks of at most
  ``CHUNK_ROWS`` rows, one compressed object and one catalog index row each.
"""

from __future__ import annotations

import bisect
import copy
import hashlib
import json
import re
from collections.abc import Callable
from collections.abc import Iterable
from collections.abc import Mapping
from collections.abc import Sequence
from dataclasses import dataclass
from dataclasses import field
from dataclasses import replace
from datetime import UTC
from datetime import datetime
from typing import Any

import zstandard

from zerg.storage_v2.contracts import decode_render_detail_cursor_token
from zerg.storage_v2.row_identity import source_tag

OrderKey = tuple[int, str, str, str, str, int, int]

# 64 rows a chunk. A screen is about 50 rows, so a tail read touches one or two
# chunks. Served rows are about 3.4 KB raw and 380 B compressed (dogfood,
# 2026-12-11), so a full chunk is about 220 KB raw and 24 KB compressed. A live
# commit appends at the head, which rewrites only the head chunk: 1-64 rows,
# about 12 KB compressed on average. Dogfood's 8.4M rows are about 131k index
# rows. Smaller chunks rewrite less per commit but multiply index rows; larger
# ones grow every live rewrite and every tail read.
CHUNK_ROWS = 64
CHUNK_FORMAT_VERSION = 1
MAX_CHUNK_BYTES = 16 * 1024 * 1024

_I64_OFFSET = 1 << 63
# After every hex digit and the empty-component separator, so a synthesized row
# sorts after each real row of its microsecond.
_SYNTHESIZED_MARK = "z"
_SIGNED_QUERY = re.compile(r"\?mt=[^&#\s]*$")

# Synthesized rows the projection derives from the whole session on every read
# that reaches the head, wherever they are placed: a failed send receipt
# (``receipt:<id>:failure``) and a crashed run (``run:<id>:crash``). Every
# suffix ends at the head, so one of these missing from a suffix is gone, even
# when it is placed before the suffix's first row.
_SESSION_SCOPED_PREFIXES = ("receipt:", "run:")


def _hex(value: str) -> str:
    return value.encode("utf-8").hex()


def encode_order(key: Sequence[Any]) -> str:
    """The order string of a render order key; string order equals tuple order.

    Strings are hex of their UTF-8 bytes (byte order is code point order, and
    the result is ASCII, which JavaScript's UTF-16 comparison agrees with),
    joined by ``.``, which sorts before every hex digit, so a component that is
    a prefix of another sorts first, as in a tuple. Integers are fixed-width
    hex: the time offset into u64, position u64, subordinal u32.
    """

    order_time_us, machine_id, provider, opaque_source_id, source_epoch, position, subordinal = key
    return ".".join(
        (
            f"{int(order_time_us) + _I64_OFFSET:016x}",
            _hex(str(machine_id)),
            _hex(str(provider)),
            _hex(str(opaque_source_id)),
            _hex(str(source_epoch)),
            f"{int(position):016x}",
            f"{int(subordinal):08x}",
        )
    )


# A from place for a writer that cannot name one cheaply: after every row, so
# the boundary is the start of the newest stored turn.
CURRENT_TURN = "~"


def time_order(order_time_us: int) -> str:
    """The place just before every row at this time: a from place for a writer that knows only when."""

    return f"{order_time_us + _I64_OFFSET:016x}"


def synthesized_order(order_time_us: int, row_id: str) -> str:
    """Where a synthesized row stands: its own time, after the real rows of that microsecond, then by id."""

    return f"{order_time_us + _I64_OFFSET:016x}.{_SYNTHESIZED_MARK}.{_hex(row_id)}"


def window_key(order: str, row_id: str) -> tuple[str, str]:
    """A row's place, as ``windowKey`` in replica.ts: order, then id."""

    return (order, row_id)


def _time_us(timestamp: object) -> int:
    if not isinstance(timestamp, str):
        raise ValueError("a synthesized row needs a timestamp")
    moment = datetime.fromisoformat(timestamp.replace("Z", "+00:00"))
    if moment.tzinfo is None:
        moment = moment.replace(tzinfo=UTC)
    delta = moment - datetime(1970, 1, 1, tzinfo=UTC)
    return (delta.days * 86_400 + delta.seconds) * 1_000_000 + delta.microseconds


def _unsigned(value: object) -> object:
    if isinstance(value, str) and value.startswith("/api/"):
        return _SIGNED_QUERY.sub("", value)
    return value


def stored_body(item: Mapping[str, Any], *, row_id: str) -> dict[str, Any]:
    """The served item as stored: no generation cursor, no signed URL credential, the frozen id.

    Fields cut here are the ones a read must mint again: ``event.cursor``
    (from the row's order and the current generation), ``?mt=`` credentials
    on ``media_refs[].blob_url``/``thumb_url`` and on
    ``input_origin.attachments[].url``/``attachment_urls`` (from the unsigned
    path kept here and the reader's owner).
    """

    body = copy.deepcopy(dict(item))
    event = body.get("event")
    if isinstance(event, dict):
        event["id"] = row_id
        event["cursor"] = None
        for ref in event.get("media_refs") or []:
            if isinstance(ref, dict):
                for name in ("blob_url", "thumb_url"):
                    ref[name] = _unsigned(ref.get(name))
        origin = event.get("input_origin")
        if isinstance(origin, dict):
            for attachment in origin.get("attachments") or []:
                if isinstance(attachment, dict) and "url" in attachment:
                    attachment["url"] = _unsigned(attachment["url"])
            if isinstance(origin.get("attachment_urls"), list):
                origin["attachment_urls"] = [_unsigned(url) for url in origin["attachment_urls"]]
    return body


def body_hash(body: Mapping[str, Any]) -> str:
    encoded = json.dumps(body, ensure_ascii=False, separators=(",", ":"), sort_keys=True, default=str).encode("utf-8")
    return hashlib.sha256(encoded).hexdigest()


@dataclass(frozen=True)
class ServedRow:
    """One row the projection served: the item, and for a render row its order key and engine id."""

    item: Mapping[str, Any]
    key: OrderKey | None = None
    engine_id: str | None = None

    @property
    def projected_id(self) -> str:
        return str(self.item["event"]["id"])

    @property
    def ident(self) -> tuple[Any, ...]:
        """What makes a row the same row across reads: its render record, or a synthesized row's cause (its id)."""
        if self.key is None or self.engine_id is None:
            return ("s", self.projected_id)
        return ("e", self.engine_id, *self.key)

    @property
    def loose(self) -> tuple[Any, ...] | None:
        """The same record after a rebuild moved it: engine id and source, without time or position."""
        if self.key is None or self.engine_id is None:
            return None
        return ("e", self.engine_id, self.key[1], self.key[3])


def cursor_order_key(cursor: str) -> OrderKey:
    """The render order key a generation cursor names."""

    decoded = decode_render_detail_cursor_token(cursor)
    return (
        decoded.order_time_us,
        decoded.machine_id,
        decoded.provider,
        decoded.opaque_source_id,
        str(decoded.source_epoch),
        decoded.source_position,
        decoded.event_subordinal,
    )


def served_rows(items: Iterable[Mapping[str, Any]], events: Iterable[Mapping[str, Any]]) -> list[ServedRow]:
    """Projection items paired with the render rows (wire events) they came from, by cursor.

    Event items carry their wire event's cursor; synthesized items carry none.
    """

    by_cursor = {str(event["cursor"]): event for event in events if event.get("cursor")}
    rows: list[ServedRow] = []
    for item in items:
        event = item.get("event") if isinstance(item, Mapping) else None
        if not isinstance(event, Mapping) or not event.get("id"):
            continue
        cursor = event.get("cursor")
        wire = by_cursor.get(str(cursor)) if cursor else None
        if wire is None:
            rows.append(ServedRow(item=item))
            continue
        rows.append(ServedRow(item=item, key=cursor_order_key(str(cursor)), engine_id=str(wire["event_id"])))
    return rows


@dataclass(frozen=True)
class StoredRow:
    """One stored row version. ``version`` None means "the commit writing this chunk"."""

    id: str
    order: str
    version: int | None
    hidden: bool
    hash: str
    ident: tuple[Any, ...]
    body: dict[str, Any]

    @property
    def place(self) -> tuple[str, str]:
        return window_key(self.order, self.id)

    @property
    def loose(self) -> tuple[Any, ...] | None:
        if self.ident[0] != "e":
            return None
        return ("e", self.ident[1], self.ident[3], self.ident[5])

    @property
    def key(self) -> OrderKey | None:
        return tuple(self.ident[2:]) if self.ident[0] == "e" else None  # type: ignore[return-value]

    def to_json(self) -> dict[str, Any]:
        row: dict[str, Any] = {"id": self.id, "order": self.order, "v": self.version, "hash": self.hash, "ident": list(self.ident)}
        if self.hidden:
            row["hidden"] = True
        row["body"] = self.body
        return row

    @classmethod
    def from_json(cls, value: Mapping[str, Any], *, chunk_version: int) -> StoredRow:
        version = value.get("v")
        return cls(
            id=str(value["id"]),
            order=str(value["order"]),
            version=int(version) if version is not None else chunk_version,
            hidden=value.get("hidden") is True,
            hash=str(value["hash"]),
            ident=tuple(value["ident"]),
            body=dict(value["body"]),
        )

    def wire(self, *, version: int) -> dict[str, Any]:
        """The row as a change set carries it (replica.ts ``TranscriptRow``)."""
        row: dict[str, Any] = {"id": self.id, "order": self.order, "version": version, "body": self.body}
        if self.hidden:
            row["hidden"] = True
        return row


def assign_ids(
    served: Sequence[ServedRow],
    stored: Iterable[StoredRow],
    *,
    covered: Callable[[StoredRow], bool] = lambda _row: True,
) -> list[str]:
    """The frozen id of each served row, in order.

    A row keeps the id it was first stored under. Matching, in this order:

    1. Same render record (engine id, source and full order key) or, for a
       synthesized row, same projected id: the stored id.
    2. Same engine id from the same source, at another place (a rebuild moved
       it: Cursor's store render renumbers positions): the stored id of the
       first such stored row that no exact match claimed and that the run
       covers. A row outside the run is not a candidate: it still stands where
       it was, and a source that repeats an engine id would otherwise hand a
       new row an old row's id. A rebuild that moves rows across the whole
       session is materialized from the start, which covers every row.
    3. A new row: the id the projection gave it, unless a stored or already
       assigned row holds that id.

    That covers the read-time id instabilities:

    - ``src-`` prefix flips. The projection serves a row under its bare
      engine id when its source is the generation's primary (the source of
      its first row) and ``src-<tag>:<id>`` otherwise, so a source that ships
      an older first row flips every id in the session. Rule 1 matches by
      record, so every stored row keeps its id. A new row whose projected id is
      taken is minted ``src-<tag>:<engine id>`` (what the projection would
      have served had the primary stayed frozen), then ``pos-...``. The one
      flip this cannot hide: where two sources hold a copy of one record, the
      read folds the copy of the non-primary source, so after a flip the kept
      copy is the other source's record and its row gets a new id while the
      old one is hidden. Same content, one id swap, only when a session gains
      an earlier source.
    - ``pos-`` repeat names. The read renames the second row of one response
      that repeats an engine id within a source, so which row is the repeat
      depends on the window. Rule 1 matches by record, so the name a row got
      when first stored stays; a new repeat is minted ``pos-<pos>.<sub>:``.
    - Synthesized rows. Their projected ids name their cause
      (``fact:api_error:<pos>``, ``fact:api_error:hook:<time>``,
      ``sleep:<slept at>``, ``receipt:<id>:failure``, ``run:<id>:crash``)
      and do not depend on the window, so the id is the identity. Their place
      is their own time (``synthesized_order``).
    """

    stored_rows = list(stored)
    by_ident: dict[tuple[Any, ...], StoredRow] = {}
    by_loose: dict[tuple[Any, ...], list[StoredRow]] = {}
    for row in sorted(stored_rows, key=lambda r: r.place):
        by_ident.setdefault(row.ident, row)
        if row.loose is not None:
            by_loose.setdefault(row.loose, []).append(row)
    claimed: set[str] = set()
    ids: list[str | None] = [None] * len(served)

    for index, row in enumerate(served):
        match = by_ident.get(row.ident)
        if match is not None and match.id not in claimed:
            ids[index] = match.id
            claimed.add(match.id)
    for index, row in enumerate(served):
        if ids[index] is not None or row.loose is None:
            continue
        for candidate in by_loose.get(row.loose, ()):
            if candidate.id not in claimed and covered(candidate):
                ids[index] = candidate.id
                claimed.add(candidate.id)
                break
    # Which source holds each id, so a collision is named for what it is.
    holders: dict[str, tuple[Any, ...] | None] = {row.id: (row.loose[2:] if row.loose is not None else None) for row in stored_rows}
    for index, row in enumerate(served):
        if ids[index] is not None:
            continue
        candidates = [row.projected_id]
        if row.key is not None and row.engine_id is not None:
            source = (row.key[1], row.key[3])
            sourced = f"src-{source_tag(*source)}:{row.engine_id}"
            repeat = f"pos-{row.key[5]}.{row.key[6]}:"
            holder = holders.get(row.projected_id)
            # Another source holds the id: the src- name the read gives a
            # non-primary source. This source holds it: the read's repeat name.
            candidates += [sourced, repeat + sourced] if holder != source else [repeat + row.projected_id, repeat + sourced]
        chosen = next((candidate for candidate in candidates if candidate not in holders), None)
        counter = 1
        while chosen is None:
            candidate = f"{candidates[-1]}~{counter}"
            chosen = candidate if candidate not in holders else None
            counter += 1
        ids[index] = chosen
        holders[chosen] = (row.key[1], row.key[3]) if row.key is not None else None
    return [row_id for row_id in ids if row_id is not None]


@dataclass(frozen=True)
class Suffix:
    """What one projection run covered and returned.

    ``start`` is the order of the first row the run read (the turn boundary's
    user row), or None when it read the whole session. ``rows`` are the
    served rows in projection order; synthesized rows the projection placed
    before ``start`` may be among them. ``hidden_positions`` are source
    positions of provider notices the projection hides by a session-wide rule
    (a queued notice another line delivered again): a stored notice there is
    hidden even when it stands before ``start``.
    """

    start: str | None
    rows: Sequence[ServedRow]
    hidden_positions: frozenset[int] = field(default_factory=frozenset)


def _covered(row: StoredRow, suffix: Suffix) -> bool:
    """Whether the suffix vouches for this stored row: if it did not return it, the row is gone."""

    if suffix.start is None or row.order >= suffix.start:
        return True
    if row.ident[0] == "s" and str(row.ident[1]).startswith(_SESSION_SCOPED_PREFIXES):
        return True
    if row.ident[0] == "e" and row.ident[7] in suffix.hidden_positions:
        event = row.body.get("event")
        return isinstance(event, Mapping) and event.get("interaction_kind") == "provider_notification"
    return False


def suffix_ids(stored: Sequence[StoredRow], suffix: Suffix) -> list[str]:
    """The frozen id of each row the suffix served (``assign_ids`` with the suffix's own cover rule)."""

    return assign_ids(suffix.rows, stored, covered=lambda row: _covered(row, suffix))


def plan_changes(stored: Sequence[StoredRow], suffix: Suffix, *, ids: Sequence[str] | None = None) -> list[StoredRow]:
    """The new row versions a suffix implies, ``version=None``, sorted by place.

    A served row is new, or changes when its order, body or hidden state
    differs from its stored version. A stored, visible row the suffix covers
    and did not return becomes hidden (its last body kept, so a reader can
    still say what it was). ``ids`` are ``suffix_ids(stored, suffix)`` when
    the caller already has them.
    """

    if ids is None:
        ids = suffix_ids(stored, suffix)
    by_id = {row.id: row for row in stored}
    changed: dict[str, StoredRow] = {}
    returned: set[str] = set()
    for row_id, served in zip(ids, suffix.rows, strict=True):
        returned.add(row_id)
        body = stored_body(served.item, row_id=row_id)
        if served.key is not None:
            order = encode_order(served.key)
        else:
            order = synthesized_order(_time_us(body.get("timestamp") or body["event"].get("timestamp")), served.projected_id)
        digest = body_hash(body)
        held = by_id.get(row_id)
        if held is not None and held.order == order and held.hash == digest and not held.hidden:
            continue
        changed[row_id] = StoredRow(id=row_id, order=order, version=None, hidden=False, hash=digest, ident=served.ident, body=body)
    for row in stored:
        if row.id in returned or row.hidden or not _covered(row, suffix):
            continue
        changed[row.id] = replace(row, version=None, hidden=True)
    return sorted(changed.values(), key=lambda row: row.place)


# ---------------------------------------------------------------- what a partial read must load
#
# A live commit reads only the chunks from its turn boundary to the head. The
# diff is exact against every stored row only if each stored row that could
# change the result is loaded too. Outside the window those are: a row holding
# an id a new row would take (a collision), a synthesized row the suffix
# serves again (matched by its cause), a session-scoped synthesized row
# (``_covered`` vouches for it from anywhere), and a provider notice at a
# position the suffix hides session-wide. Each chunk index row carries a bloom
# filter of the keys that find such rows, and a ``pinned`` flag for chunks
# holding a visible session-scoped row, so the catalog can name the few chunks
# to load without the materializer reading the rest.

# 2,048 bits and 7 hashes for about 64 keys a chunk: a false positive costs one
# extra chunk read and happens with probability (1 - e^(-7*64/2048))^7, about
# 1.2e-5 per probe per chunk. A live commit probes a few new ids against a
# 120k-row session's ~1,900 chunks: about 0.1 extra chunk reads per commit at
# 10 probes. Dogfood's ~131k chunks cost 256 B each, about 34 MB of index.
FILTER_BITS = 2_048
FILTER_HASHES = 7


def _filter_bits(key: str) -> list[int]:
    digest = hashlib.blake2b(key.encode("utf-8"), digest_size=16).digest()
    first = int.from_bytes(digest[:8], "big")
    step = int.from_bytes(digest[8:], "big") | 1
    return [(first + index * step) % FILTER_BITS for index in range(FILTER_HASHES)]


def chunk_filter_keys(rows: Iterable[StoredRow]) -> set[str]:
    """The keys a chunk's filter holds: each row id, each synthesized row's cause, each provider notice's position."""

    keys: set[str] = set()
    for row in rows:
        keys.add(row.id)
        if row.ident[0] == "s":
            keys.add(synthesized_probe(str(row.ident[1])))
        else:
            event = row.body.get("event")
            if isinstance(event, Mapping) and event.get("interaction_kind") == "provider_notification":
                keys.add(notice_probe(int(row.ident[7])))
    return keys


def synthesized_probe(projected_id: str) -> str:
    return f"s:{projected_id}"


def notice_probe(position: int) -> str:
    return f"n:{position}"


def id_filter(keys: Iterable[str]) -> bytes:
    bits = bytearray(FILTER_BITS // 8)
    for key in keys:
        for bit in _filter_bits(key):
            bits[bit >> 3] |= 1 << (bit & 7)
    return bytes(bits)


def filter_may_hold(data: bytes, key: str) -> bool:
    """False means the chunk holds no such key; True means it may."""

    if len(data) != FILTER_BITS // 8:
        return True
    return all(data[bit >> 3] & (1 << (bit & 7)) for bit in _filter_bits(key))


def chunk_pinned(rows: Iterable[StoredRow]) -> bool:
    """Whether a chunk holds a visible session-scoped synthesized row: every suffix covers it, wherever it starts."""

    return any(not row.hidden and row.ident[0] == "s" and str(row.ident[1]).startswith(_SESSION_SCOPED_PREFIXES) for row in rows)


def probes_for(stored_ids: set[str], suffix: Suffix, ids: Sequence[str]) -> set[str]:
    """What to look for outside the loaded chunks before a diff against them is exact.

    For each served row the loaded rows did not match: the id it was given and
    the id the projection gave it (a stored row elsewhere holding either
    changes the name), and for a synthesized row its cause (a stored copy
    elsewhere is the same row). And each position whose provider notice the
    suffix hides session-wide.
    """

    probes = {notice_probe(position) for position in suffix.hidden_positions}
    for row_id, served in zip(ids, suffix.rows, strict=True):
        if row_id in stored_ids:
            continue
        probes.add(row_id)
        probes.add(served.projected_id)
        if served.key is None:
            probes.add(synthesized_probe(served.projected_id))
    return probes


# ---------------------------------------------------------------- chunks


@dataclass(frozen=True)
class Chunk:
    """One stored chunk: its catalog index row and its rows (oldest first)."""

    chunk_id: int | None
    version: int
    rows: tuple[StoredRow, ...]
    object_path: str | None = None
    object_hash: str | None = None

    @property
    def first(self) -> tuple[str, str]:
        return self.rows[0].place

    @property
    def last(self) -> tuple[str, str]:
        return self.rows[-1].place


@dataclass(frozen=True)
class ChunkPlan:
    """The chunk rows a write replaces and the row lists of the chunks it adds."""

    delete: tuple[Chunk, ...]
    write: tuple[tuple[StoredRow, ...], ...]


def rechunk(chunks: Sequence[Chunk], changed: Sequence[StoredRow]) -> ChunkPlan:
    """Fold new row versions into the order-range chunks they land in.

    Chunk ``i`` holds the rows from its first place up to the next chunk's
    first place (the first chunk also everything before it; the last
    everything after). A changed row goes to the chunk its place falls in, and
    leaves the chunk its old version was in. Only chunks that gain or lose a
    row are rewritten. A rewritten chunk over ``CHUNK_ROWS`` rows is cut into
    ``CHUNK_ROWS`` pieces from its start, so live appends rewrite only a head
    chunk of 1-64 rows.
    """

    if not changed:
        return ChunkPlan(delete=(), write=())
    ordered = sorted((chunk for chunk in chunks if chunk.rows), key=lambda chunk: chunk.first)
    changed_ids = {row.id for row in changed}
    starts = [chunk.first for chunk in ordered]
    contents: dict[int, list[StoredRow]] = {}
    for index, chunk in enumerate(ordered):
        if any(row.id in changed_ids for row in chunk.rows):
            contents[index] = [row for row in chunk.rows if row.id not in changed_ids]
    fresh: list[StoredRow] = []
    for row in changed:
        if not ordered:
            fresh.append(row)
            continue
        index = max(0, bisect.bisect_right(starts, row.place) - 1)
        if index not in contents:
            contents[index] = list(ordered[index].rows)
        contents[index].append(row)
    write: list[tuple[StoredRow, ...]] = []
    for rows in [*(contents[index] for index in sorted(contents)), *([fresh] if fresh else [])]:
        rows.sort(key=lambda row: row.place)
        write.extend(tuple(rows[start : start + CHUNK_ROWS]) for start in range(0, len(rows), CHUNK_ROWS))
    return ChunkPlan(delete=tuple(ordered[index] for index in sorted(contents)), write=tuple(piece for piece in write if piece))


def encode_chunk(session_id: str, rows: Sequence[StoredRow]) -> tuple[bytes, int]:
    """(zstd bytes, uncompressed size) of one chunk object. Deterministic: same rows, same bytes."""

    payload = json.dumps(
        {"format_version": CHUNK_FORMAT_VERSION, "session_id": session_id, "rows": [row.to_json() for row in rows]},
        ensure_ascii=False,
        separators=(",", ":"),
        sort_keys=True,
        default=str,
    ).encode("utf-8")
    if len(payload) > MAX_CHUNK_BYTES:
        raise ValueError("transcript chunk exceeds 16 MiB")
    return zstandard.ZstdCompressor(level=3, write_checksum=True, write_content_size=True).compress(payload), len(payload)


def decode_chunk(data: bytes, *, session_id: str, chunk_version: int) -> tuple[StoredRow, ...]:
    payload = json.loads(zstandard.ZstdDecompressor().decompress(data, max_output_size=MAX_CHUNK_BYTES))
    if payload.get("format_version") != CHUNK_FORMAT_VERSION or payload.get("session_id") != session_id:
        raise ValueError("transcript chunk does not belong to this session or format")
    return tuple(StoredRow.from_json(row, chunk_version=chunk_version) for row in payload["rows"])


def chunk_object_path(session_id: str, object_hash: str) -> str:
    return f"transcript/v1/{session_id}/{object_hash[:2]}/{object_hash}.zst"


# ---------------------------------------------------------------- boundary


def _is_user_row(row: StoredRow) -> bool:
    event = row.body.get("event")
    return row.ident[0] == "e" and not row.hidden and isinstance(event, Mapping) and event.get("role") == "user"


def turn_boundary(stored: Sequence[StoredRow], from_order: str) -> StoredRow | None:
    """The user row that starts the turn holding ``from_order``, from stored rows; None means read from the start.

    A turn starts at a user row (the projection's own turn rule, in
    ``turn_ends_by_event``). One prompt can be several user rows (the engine
    splits content blocks into ``-text-N``/``-image-N`` rows), so the boundary
    is the first of a run of user rows. When ``from_order`` is newer than
    every stored row (a live append), this is the start of the newest stored
    turn, so the suffix re-reads that turn too: a turn end fact arrives with
    the next turn's first commit.
    """

    visible = sorted((row for row in stored if row.ident[0] == "e" and not row.hidden), key=lambda row: row.place)
    index = bisect.bisect_right([row.order for row in visible], from_order) - 1
    while index >= 0 and not _is_user_row(visible[index]):
        index -= 1
    if index < 0:
        return None
    while index > 0 and _is_user_row(visible[index - 1]):
        index -= 1
    return visible[index]


def branch_reach_back(entries: Iterable[Mapping[str, Any]], boundary: Sequence[Any]) -> OrderKey | None:
    """The earliest user record before ``boundary`` that shares a parent with a user record at or after it, or None.

    Claude leaves a rewind as two user records with the same parent; the read
    marks all but the last abandoned, but only among the records it read. A
    suffix holding the later sibling must also hold the earlier one, or the
    earlier one keeps its stored, unabandoned row. ``entries`` are turn index
    entries (``order_key``, ``parent_uuid``).
    """

    edge = tuple(boundary)
    keyed = [(tuple(entry["order_key"]), entry.get("parent_uuid")) for entry in entries if entry.get("parent_uuid")]
    later = {parent for key, parent in keyed if key >= edge}
    earlier = [key for key, parent in keyed if key < edge and parent in later]
    return min(earlier) if earlier else None  # type: ignore[return-value]


def apply_rows(stored: Iterable[StoredRow], changed: Iterable[StoredRow], *, version: int) -> list[StoredRow]:
    """Stored rows after a write at ``version``: what a reader of every chunk sees."""

    rows = {row.id: row for row in stored}
    for row in changed:
        rows[row.id] = replace(row, version=version if row.version is None else row.version)
    return sorted(rows.values(), key=lambda row: row.place)


def change_set(changed: Sequence[StoredRow], *, base_revision: int, revision: int) -> dict[str, Any]:
    """The change set of one write (replica.ts ``ChangeSet``)."""

    return {
        "base_revision": base_revision,
        "revision": revision,
        "rows": [row.wire(version=revision if row.version is None else row.version) for row in changed],
    }


__all__ = [
    "CHUNK_ROWS",
    "CURRENT_TURN",
    "Chunk",
    "ChunkPlan",
    "OrderKey",
    "ServedRow",
    "StoredRow",
    "Suffix",
    "apply_rows",
    "assign_ids",
    "body_hash",
    "branch_reach_back",
    "change_set",
    "chunk_filter_keys",
    "chunk_object_path",
    "chunk_pinned",
    "cursor_order_key",
    "decode_chunk",
    "encode_chunk",
    "encode_order",
    "filter_may_hold",
    "id_filter",
    "notice_probe",
    "plan_changes",
    "probes_for",
    "rechunk",
    "served_rows",
    "stored_body",
    "suffix_ids",
    "synthesized_probe",
    "synthesized_order",
    "time_order",
    "turn_boundary",
    "window_key",
]
