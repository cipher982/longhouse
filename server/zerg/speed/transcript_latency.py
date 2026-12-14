"""Transcript latency: a live row's trip from the provider's write to browser paint.

Every hop is a difference of two stamps from one clock. Three clocks are
involved (the user's machine, the Runtime Host, the browser) and none is
trusted against another:

- Machine: the engine sends ``X-Longhouse-Ship-Trace`` on each live envelope
  POST (``engine/src/ship_trace.rs``): when it saw the bytes, queued the job,
  started it and sent the POST. The provider's own row time is the same
  machine's clock, so ``provider_to_seen`` is the newest row's
  ``order_time_us`` subtracted from the engine's newest observation.
- Machine to host: the engine measures each live POST's round trip and
  subtracts the server's own time (``X-Longhouse-Server-Ms``). The next POST
  carries that network round trip; ``upload`` is half of it.
- Host: receive (``RequestMetricsMiddleware``), the commit stages, publish, and
  the SSE frame write.
- Host to browser: the browser measures its recent beacons' round trip minus
  the server's ``X-Longhouse-Server-Ms``; ``frame_to_client`` is half of it.
- Browser: wake frame arrival, pushed delta arrival, the React commit that
  holds the rows, and the paint after it.

Halving a round trip assumes a symmetric path; that is the method's one
estimate, and both totals say so. Hops observed at ingest cover every live
envelope; hops from the beacon cover only rows a browser painted.

Everything lands in ``transcript_latency_seconds{hop}`` (speed.db, /api/speed
``transcript_path``) and one log line per painted row. Nothing is written to a
database on the ingest path.
"""

from __future__ import annotations

import logging
import time
from dataclasses import dataclass
from typing import Any
from typing import Iterable
from typing import Mapping

from zerg.speed.ledger import observe

logger = logging.getLogger("longhouse.transcript_latency")

SHIP_TRACE_HEADER = "X-Longhouse-Ship-Trace"
SERVER_MS_HEADER = "X-Longhouse-Server-Ms"

# A newest row older than this when the engine saw it is catch-up, not live.
MAX_PROVIDER_LAG_MS = 300_000
# A hop above this is a stalled or replayed sample, not latency.
MAX_HOP_MS = 600_000
# Rounding at the millisecond on both sides; anything more negative is a bad stamp.
NEGATIVE_SLACK_MS = 1_000


@dataclass(frozen=True, slots=True)
class HopSpec:
    hop: str
    title: str
    clock: str
    note: str
    stage: str  # "ingest" (every live envelope) or "paint" (rows a browser painted)


# Report order is trip order. Indented sub-hops sit under the hop they split.
HOPS: tuple[HopSpec, ...] = (
    HopSpec("provider_to_seen", "Provider row to engine saw it", "machine", "newest row time to the engine's newest file event", "ingest"),
    HopSpec(
        "engine_flush",
        "Engine flush and file wait",
        "machine",
        "first file event to job queued: the two hops below",
        "ingest",
    ),
    HopSpec(
        "engine_coalesce",
        "Engine watcher flush",
        "machine",
        "first file event to the scheduler taking it (15 ms flush; Codex wake hold)",
        "ingest",
    ),
    HopSpec(
        "engine_file_wait",
        "Engine wait on the file",
        "machine",
        "scheduler took it to job queued: this file's previous envelope still on the wire (one per file, in order), or a local retry",
        "ingest",
    ),
    HopSpec("engine_wait", "Engine scheduler wait", "machine", "job queued to a worker starting it", "ingest"),
    HopSpec(
        "engine_prepare", "Engine prepare and send", "machine", "worker start to POST sent: read, envelope, compress, SQLite", "ingest"
    ),
    HopSpec("engine_total", "Engine total", "machine", "newest file event to POST sent", "ingest"),
    HopSpec("upload", "Upload", "estimate", "half the previous live POST's network round trip", "ingest"),
    HopSpec("server_admit", "Server admit and parse", "host", "receive to parsed: auth, admission, body, parse, exists check", "ingest"),
    HopSpec(
        "server_host_render",
        "Server host render",
        "host",
        "one call to the serialized host normalizer per envelope (every provider but Cursor; it renders rows only for Claude)",
        "ingest",
    ),
    HopSpec("server_seal", "Server seal", "host", "enrich, storage admission, raw and render seal", "ingest"),
    HopSpec("server_commit", "Server catalog commit", "host", "storage.raw_object.commit.v2", "ingest"),
    HopSpec("server_total", "Server total", "host", "receive to wake published", "ingest"),
    HopSpec(
        "publish_to_frame", "Publish to SSE wake frame", "host", "wake published to its workspace frame written (commit lookup)", "paint"
    ),
    HopSpec(
        "frame_to_client",
        "SSE frame to browser",
        "estimate",
        "half the browser's recent beacon network round trip (its time minus the server's)",
        "paint",
    ),
    HopSpec(
        "client_wake_to_delta",
        "Wake to pushed rows arrive",
        "browser",
        "wake frame to projection_delta frame (server delta build plus network)",
        "paint",
    ),
    HopSpec(
        "client_wake_to_rows",
        "Wake to rows committed",
        "browser",
        "wake frame to the React commit holding the rows (delta wait or HTTP read)",
        "paint",
    ),
    HopSpec(
        "client_rows_via_wake",
        "  rows that came with the wake",
        "browser",
        "wake frame to commit, for rows applied from the wake itself (n is their share)",
        "paint",
    ),
    HopSpec(
        "client_rows_via_delta",
        "  rows from a pushed delta",
        "browser",
        "wake frame to commit, for rows from a projection_delta frame built after the wake",
        "paint",
    ),
    HopSpec(
        "client_rows_via_http",
        "  rows read over HTTP",
        "browser",
        "wake frame to commit, for rows the browser read back (the fallback)",
        "paint",
    ),
    HopSpec("client_commit_to_paint", "Commit to paint", "browser", "React commit to the next paint", "paint"),
    HopSpec(
        "seen_to_paint", "Total: engine saw bytes to paint", "linked", "sum of the hops above for one row, both estimates included", "paint"
    ),
    HopSpec("provider_to_paint", "Total: provider row to paint", "linked", "seen_to_paint plus provider_to_seen for the same row", "paint"),
)
HOP_NAMES = frozenset(spec.hop for spec in HOPS)


def _observe(hop: str, ms: float | None, *, session_id: str | None = None) -> None:
    if ms is None:
        return
    from zerg.metrics import transcript_latency_seconds

    observe(
        transcript_latency_seconds,
        max(0.0, ms) / 1000.0,
        {"hop": hop},
        exemplar=("session", session_id) if session_id else None,
    )


def _plausible(ms: float | None, *, ceiling: float = MAX_HOP_MS) -> float | None:
    if ms is None or ms != ms:  # NaN
        return None
    if ms < -NEGATIVE_SLACK_MS or ms > ceiling:
        return None
    return max(0.0, float(ms))


# ---------------------------------------------------------------------------
# Ingest side
# ---------------------------------------------------------------------------


@dataclass(frozen=True, slots=True)
class ShipTrace:
    """``X-Longhouse-Ship-Trace``: engine wall-clock ms, plus its last network round trip."""

    observed_at_ms: int
    latest_observed_at_ms: int
    enqueued_at_ms: int
    admitted_at_ms: int | None
    started_at_ms: int
    sent_at_ms: int
    network_rtt_ms: int | None


def parse_ship_trace(value: str | None) -> ShipTrace | None:
    """Parse ``v1 o=.. l=.. [a=..] q=.. s=.. t=.. [n=..]``; None for anything else."""

    if not value or len(value) > 256:
        return None
    parts = value.split()
    if not parts or parts[0] != "v1":
        return None
    fields: dict[str, int] = {}
    for part in parts[1:]:
        key, sep, raw = part.partition("=")
        if not sep:
            return None
        try:
            fields[key] = int(raw)
        except ValueError:
            return None
    try:
        return ShipTrace(
            observed_at_ms=fields["o"],
            latest_observed_at_ms=fields["l"],
            enqueued_at_ms=fields["q"],
            admitted_at_ms=fields.get("a"),
            started_at_ms=fields["s"],
            sent_at_ms=fields["t"],
            network_rtt_ms=fields.get("n"),
        )
    except KeyError:
        return None


def newest_row_ms(records: Iterable[Any]) -> int | None:
    """The newest provider row time in a render spec (``order_time_us``), in ms."""

    newest = None
    for record in records:
        value = getattr(record, "order_time_us", None)
        if isinstance(value, int) and value > 0 and (newest is None or value > newest):
            newest = value
    return newest // 1000 if newest is not None else None


def observe_ingest(
    trace: ShipTrace,
    *,
    received_at: float,
    stages_ms: Mapping[str, float],
    newest_row_at_ms: int | None,
    host_rendered: bool,
    session_id: str,
) -> dict[str, float | None]:
    """Observe the machine, upload and host hops of one committed live envelope.

    Call it as the wake is published. Returns the per-row trace the wake and
    its SSE frame carry to the browser, which echoes it back on paint:
    ``p`` provider_to_seen, ``e`` engine_total, ``u`` upload, ``s`` server_total
    (ms; None when unknown).
    """

    provider_ms = None
    if newest_row_at_ms is not None:
        provider_ms = _plausible(trace.latest_observed_at_ms - newest_row_at_ms, ceiling=MAX_PROVIDER_LAG_MS)
    engine_total = _plausible(trace.sent_at_ms - trace.latest_observed_at_ms)
    upload = _plausible(trace.network_rtt_ms / 2.0) if trace.network_rtt_ms is not None else None
    server_total = (time.monotonic() - received_at) * 1000.0

    def stage(*names: str) -> float:
        return sum(float(stages_ms.get(name, 0.0)) for name in names)

    _observe("provider_to_seen", provider_ms, session_id=session_id)
    _observe("engine_flush", _plausible(trace.enqueued_at_ms - trace.observed_at_ms))
    if trace.admitted_at_ms is not None:
        _observe("engine_coalesce", _plausible(trace.admitted_at_ms - trace.observed_at_ms))
        _observe("engine_file_wait", _plausible(trace.enqueued_at_ms - trace.admitted_at_ms))
    _observe("engine_wait", _plausible(trace.started_at_ms - trace.enqueued_at_ms))
    _observe("engine_prepare", _plausible(trace.sent_at_ms - trace.started_at_ms))
    _observe("engine_total", engine_total, session_id=session_id)
    _observe("upload", upload)
    # Before the handler's own timer: auth and the other dependencies.
    _observe(
        "server_admit",
        stage("before_handler", "admission_wait", "read_body", "precheck_epoch", "parse", "exists_check"),
    )
    if host_rendered:
        _observe("server_host_render", stage("host_render"), session_id=session_id)
    _observe("server_seal", stage("enrich_render", "storage_admission", "seal_admission_wait", "seal"))
    _observe("server_commit", stage("catalog_commit"), session_id=session_id)
    _observe("server_total", server_total, session_id=session_id)
    return {
        "p": round(provider_ms, 1) if provider_ms is not None else None,
        "e": round(engine_total, 1) if engine_total is not None else None,
        "u": round(upload, 1) if upload is not None else None,
        "s": round(server_total, 1),
    }


# ---------------------------------------------------------------------------
# Paint side (the browser beacon)
# ---------------------------------------------------------------------------


def observe_paint(
    *,
    session_id: str | None,
    trace: Mapping[str, Any],
    server_fanout_at_ms: int | None,
    frame_server_now_ms: int | None,
    browser_rtt_ms: float | None,
    wake_to_delta_ms: float | None,
    wake_to_rows_ms: float,
    commit_to_paint_ms: float,
    via: str,
    reason: str | None = None,
) -> dict[str, float | None]:
    """Observe the frame and browser hops of one painted row, and its linked totals."""

    def number(key: str) -> float | None:
        value = trace.get(key)
        return _plausible(float(value)) if isinstance(value, (int, float)) and not isinstance(value, bool) else None

    provider_ms = number("p")
    engine_total = number("e")
    upload = number("u")
    server_total = number("s")
    publish_to_frame = None
    if server_fanout_at_ms is not None and frame_server_now_ms is not None:
        publish_to_frame = _plausible(frame_server_now_ms - server_fanout_at_ms)
    frame_to_client = _plausible(browser_rtt_ms / 2.0) if browser_rtt_ms is not None else None
    # Only rows a pushed delta brought have a wake-to-delta time; browsers
    # before 2026-12-11 also sent one (about 0) for rows that came with the wake.
    wake_to_delta = _plausible(wake_to_delta_ms) if via == "delta" else None
    wake_to_rows = _plausible(wake_to_rows_ms)
    commit_to_paint = _plausible(commit_to_paint_ms)

    _observe("publish_to_frame", publish_to_frame, session_id=session_id)
    _observe("frame_to_client", frame_to_client)
    _observe("client_wake_to_delta", wake_to_delta, session_id=session_id)
    _observe("client_wake_to_rows", wake_to_rows, session_id=session_id)
    if via in {"wake", "delta", "http"}:
        _observe(f"client_rows_via_{via}", wake_to_rows, session_id=session_id)
    _observe("client_commit_to_paint", commit_to_paint, session_id=session_id)

    chain = (engine_total, upload, server_total, publish_to_frame, frame_to_client, wake_to_rows, commit_to_paint)
    seen_to_paint = sum(chain) if all(part is not None for part in chain) else None  # type: ignore[arg-type]
    provider_to_paint = seen_to_paint + provider_ms if seen_to_paint is not None and provider_ms is not None else None
    _observe("seen_to_paint", seen_to_paint, session_id=session_id)
    _observe("provider_to_paint", provider_to_paint, session_id=session_id)
    hops = {
        "provider_to_seen": provider_ms,
        "engine_total": engine_total,
        "upload": upload,
        "server_total": server_total,
        "publish_to_frame": publish_to_frame,
        "frame_to_client": frame_to_client,
        "client_wake_to_delta": wake_to_delta,
        "client_wake_to_rows": wake_to_rows,
        "client_commit_to_paint": commit_to_paint,
        "seen_to_paint": seen_to_paint,
        "provider_to_paint": provider_to_paint,
    }
    # One commit may paint in several tabs. These are correlation fields,
    # never counters or metric labels. Older clients can omit them.
    accounting = []
    for key in ("commit_seq", "records", "raw_bytes", "body_bytes", "stored_bytes"):
        value = trace.get(key)
        if isinstance(value, (int, float)) and not isinstance(value, bool) and 0 <= value < 2**53 and int(value) == value:
            accounting.append(f"{key}={int(value)}")
    logger.info(
        "transcript_latency session=%s via=%s reason=%s %s%s",
        session_id,
        via,
        reason or "-",
        " ".join(f"{name}={'-' if value is None else f'{value:.0f}'}" for name, value in hops.items()),
        " " + " ".join(accounting) if accounting else "",
    )
    return hops


# ---------------------------------------------------------------------------
# Report
# ---------------------------------------------------------------------------


def transcript_path(rows: list) -> list[dict[str, Any]]:
    """Per-hop percentiles over speed.db rows, in trip order (``/api/speed`` ``transcript_path``)."""

    from zerg.speed.query import merge

    path = []
    for spec in HOPS:
        merged = merge(rows, "transcript_latency_seconds", {"hop": spec.hop})
        path.append(
            {
                "hop": spec.hop,
                "title": spec.title,
                "source": f"transcript_latency_seconds{{hop={spec.hop}}}, {spec.clock} clock, "
                + ("every live envelope" if spec.stage == "ingest" else "rows a browser painted"),
                "n": merged.count,
                "p50_ms": merged.reported_ms(0.50),
                "p95_ms": merged.reported_ms(0.95),
                "p99_ms": merged.reported_ms(0.99),
                "diagnostic": spec.clock == "estimate",
                "note": spec.note,
            }
        )
    return path
