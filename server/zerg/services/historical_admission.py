"""Byte- and disk-aware admission for reconstructable historical work."""

from __future__ import annotations

import os
import shutil
import threading
import time
from dataclasses import dataclass
from pathlib import Path

from zerg import metrics

# Two limits (control-plane `import-budget.md`):
#
# - The import budget is how much history a user can bring: transcript bytes as
#   they were on the machine (the raw archive's uncompressed size) plus stored
#   media. Only imported history is held to it.
# - The stored-byte ceiling protects the disk: everything the tenant keeps,
#   transcripts, renders, media, catalog, search index and their journals. It is
#   DISK_CEILING_MULTIPLE times the budget. Measured on the W1 corpus
#   (2026-12-08), once indexed: the whole 2.15 GB took 1.38 bytes of disk per
#   transcript byte, and its newest 1.0 GB, which is what an import stopped at
#   its budget keeps, took 1.71 (its search index is denser). At 2.5 a full
#   budget of history sits at 68% of the ceiling, leaving about half a budget
#   for new sessions before indexing pauses.
#
# Near the ceiling derived work (search and semantic indexing, embeddings,
# render shadow) pauses first (DERIVED_PAUSE_FRACTION), so the indexes give way
# before source history is ever refused.
DISK_CEILING_MULTIPLE = 2.5
DERIVED_PAUSE_FRACTION = 0.9
IMPORT_BUDGET_RETRY_SECONDS = 900
# Small user writes (a message's images, a bug report) may go this far past the
# stored-byte ceiling, so a tenant at its limit can still talk to its agents.
# Each such write is a few MB; 512 MiB is a lot of screenshots, and the disk
# watermark still applies to every write.
DEFAULT_SMALL_WRITE_HEADROOM_BYTES = 512 * 1024 * 1024
IMPORT_HEADER = "X-Longhouse-Import"
IMPORT_HEADER_VALUE = "history"
DEFAULT_MIN_FREE_BYTES = 5 * 1024 * 1024 * 1024
DEFAULT_MIN_FREE_RATIO = 0.05
_DISK_SAMPLE_TTL_SECONDS = 2.0


def _env_int(name: str, default: int) -> int:
    raw = os.getenv(name, "").strip()
    try:
        return int(raw) if raw else default
    except ValueError:
        return default


def _env_float(name: str, default: float) -> float:
    raw = os.getenv(name, "").strip()
    try:
        return float(raw) if raw else default
    except ValueError:
        return default


def _testing_mode() -> bool:
    """Read TESTING from the environment, not from `get_settings()`.

    `get_settings()` validates the entire application config, which would make a
    focused admission test require DATABASE_URL and FERNET_SECRET to reach an
    assertion about disk. It also computes `testing` before it loads `.env`, so
    a process whose testing intent lives only in `.env` would read as production
    on its first admission call.
    """

    return os.getenv("TESTING", "").strip().lower() in {"1", "true", "yes", "on"}


def _disk_watermark_configuration() -> tuple[int, float]:
    """Free-space watermarks below which historical work is shed.

    Production samples the real storage filesystem on purpose. A unit test must
    not: the host's ambient disk pressure has nothing to do with whether archive
    ingest is correct, and letting it decide turned a full developer laptop into
    ~46 unrelated red tests that read as product bugs.

    `run_backend_tests_lite.sh` already pins both watermarks to zero and says why.
    Keeping that knowledge only in the shell script meant a bare `pytest` run —
    which the repo otherwise supports, there being no shared conftest — silently
    got production watermarks. So default them off under `testing` instead.
    Tests that are actually about admission set both explicitly and mock the
    disk sample; an explicit value always wins.
    """

    if _testing_mode():
        return (
            max(0, _env_int("LONGHOUSE_HISTORICAL_MIN_FREE_BYTES", 0)),
            min(1.0, max(0.0, _env_float("LONGHOUSE_HISTORICAL_MIN_FREE_RATIO", 0.0))),
        )
    return (
        max(0, _env_int("LONGHOUSE_HISTORICAL_MIN_FREE_BYTES", DEFAULT_MIN_FREE_BYTES)),
        min(1.0, max(0.0, _env_float("LONGHOUSE_HISTORICAL_MIN_FREE_RATIO", DEFAULT_MIN_FREE_RATIO))),
    )


def _byte_budget_configuration() -> tuple[int, int]:
    return (
        max(0, _env_int("LONGHOUSE_HISTORICAL_BYTES_PER_SECOND", 0)),
        max(0, _env_int("LONGHOUSE_HISTORICAL_BURST_BYTES", 0)),
    )


@dataclass(frozen=True, slots=True)
class HistoricalAdmissionDecision:
    admitted: bool
    reason: str
    retry_after_seconds: int
    disk_free_bytes: int | None = None
    disk_free_ratio: float | None = None
    stored_bytes: int | None = None
    stored_ceiling_bytes: int | None = None


@dataclass(frozen=True, slots=True)
class DiskSnapshot:
    free_bytes: int | None
    free_ratio: float | None
    sampled_at_monotonic: float
    error: str | None


class _HistoricalByteBucket:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._tokens = 0.0
        self._updated_at = time.monotonic()
        self._configuration: tuple[int, int] | None = None

    def consume(self, amount: int) -> tuple[bool, int, float]:
        rate, burst = _byte_budget_configuration()
        if rate == 0 or burst == 0:
            metrics.historical_budget_available_bytes.set(-1.0)
            return True, 0, -1.0
        now = time.monotonic()
        with self._lock:
            configuration = (rate, burst)
            if self._configuration != configuration:
                self._configuration = configuration
                self._tokens = float(burst)
                self._updated_at = now
            elapsed = max(0.0, now - self._updated_at)
            self._tokens = min(float(burst), self._tokens + elapsed * rate)
            self._updated_at = now
            if amount <= self._tokens:
                self._tokens -= amount
                metrics.historical_budget_available_bytes.set(self._tokens)
                return True, 0, self._tokens
            deficit = amount - self._tokens
            retry_after = max(1, int((deficit + rate - 1) // rate))
            metrics.historical_budget_available_bytes.set(self._tokens)
            return False, retry_after, self._tokens

    def reset(self) -> None:
        with self._lock:
            self._tokens = 0.0
            self._updated_at = time.monotonic()
            self._configuration = None


class _CommittedBytesSinceSnapshot:
    """Thread-safe local counter of bytes committed since the current telemetry snapshot.

    Telemetry refreshes periodically (default 15 s). Without tracking commits
    since the snapshot's refresh timestamp, a fast import can overshoot the
    import budget by hundreds of megabytes before `total_stored_bytes` catches up.
    """

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._snapshot_refreshed_at: float | None = None
        self._committed_bytes: int = 0

    def observe_snapshot(self, refreshed_at_monotonic: float | None) -> int:
        if refreshed_at_monotonic is None:
            return 0
        with self._lock:
            if self._snapshot_refreshed_at is None or refreshed_at_monotonic > self._snapshot_refreshed_at:
                self._snapshot_refreshed_at = refreshed_at_monotonic
                self._committed_bytes = 0
            return self._committed_bytes

    def record_committed(self, committed_bytes: int, snapshot_refreshed_at: float | None) -> int:
        if snapshot_refreshed_at is None:
            return 0
        amount = max(0, int(committed_bytes))
        with self._lock:
            if self._snapshot_refreshed_at is None or snapshot_refreshed_at > self._snapshot_refreshed_at:
                self._snapshot_refreshed_at = snapshot_refreshed_at
                self._committed_bytes = amount
            elif snapshot_refreshed_at == self._snapshot_refreshed_at:
                self._committed_bytes += amount
            return self._committed_bytes

    def reset(self) -> None:
        with self._lock:
            self._snapshot_refreshed_at = None
            self._committed_bytes = 0


_budget = _HistoricalByteBucket()
_committed_since_snapshot = _CommittedBytesSinceSnapshot()
# The same, in transcript source bytes, for the import budget.
_committed_source_since_snapshot = _CommittedBytesSinceSnapshot()
_disk_lock = threading.Lock()
_disk_cache: dict[Path, DiskSnapshot] = {}


def committed_bytes_since_snapshot(refreshed_at_monotonic: float | None) -> int:
    """Return committed bytes accumulated since `refreshed_at_monotonic`, resetting on a newer snapshot."""
    return _committed_since_snapshot.observe_snapshot(refreshed_at_monotonic)


def committed_source_bytes_since_snapshot(refreshed_at_monotonic: float | None) -> int:
    """Transcript source bytes committed since `refreshed_at_monotonic`."""
    return _committed_source_since_snapshot.observe_snapshot(refreshed_at_monotonic)


def record_committed_storage_bytes(committed_bytes: int, *, source_bytes: int = 0, snapshot_refreshed_at: float | None = None) -> int:
    """Record newly committed stored bytes (and their transcript source bytes) against the current snapshot."""
    _committed_source_since_snapshot.record_committed(source_bytes, snapshot_refreshed_at)
    return _committed_since_snapshot.record_committed(committed_bytes, snapshot_refreshed_at)


def evaluate_historical_admission(
    *,
    root: Path,
    admitted_bytes: int,
    stored_bytes: int | None,
    enforce_stored_ceiling: bool = True,
    enforce_byte_budget: bool = True,
    import_history: bool = False,
    committed_since_snapshot: int = 0,
    ceiling_headroom_bytes: int = 0,
    history_source_bytes: int | None = None,
    committed_source_since_snapshot: int = 0,
) -> HistoricalAdmissionDecision:
    """Evaluate shared storage safety and, when requested, historical pacing.

    Live ingestion uses the shared disk and stored-usage checks but must not
    consume the historical repair byte bucket. Imported history (`import_history`)
    is also stopped at the tenant's import budget, which counts transcript
    source bytes (`history_source_bytes`) rather than everything on disk.
    `admitted_bytes` is the request's uncompressed transcript bytes, so it
    projects both figures.
    """

    min_free_bytes, min_free_ratio = _disk_watermark_configuration()
    disk = sample_storage_disk(root)
    unusable_sample = disk.error is not None or disk.free_bytes is None or disk.free_ratio is None
    if unusable_sample:
        # With no watermark to enforce there is nothing the sample was needed
        # for, so an unreadable disk must not shed work a test asked for.
        if min_free_bytes == 0 and min_free_ratio == 0.0:
            disk = DiskSnapshot(free_bytes=None, free_ratio=None, sampled_at_monotonic=0.0, error=None)
        else:
            return HistoricalAdmissionDecision(False, "disk_sample_unavailable", 30)
    elif disk.free_bytes < min_free_bytes or disk.free_ratio < min_free_ratio:
        return HistoricalAdmissionDecision(
            False,
            "disk_watermark",
            60,
            disk_free_bytes=disk.free_bytes,
            disk_free_ratio=disk.free_ratio,
        )
    effective_stored = (stored_bytes + max(0, committed_since_snapshot)) if stored_bytes is not None else None
    stored_ceiling = tenant_stored_bytes_ceiling() if enforce_stored_ceiling else 0
    if stored_ceiling > 0:
        if effective_stored is None:
            return HistoricalAdmissionDecision(
                False,
                "stored_usage_unavailable",
                30,
                disk_free_bytes=disk.free_bytes,
                disk_free_ratio=disk.free_ratio,
                stored_ceiling_bytes=stored_ceiling,
            )
        if effective_stored >= stored_ceiling + max(0, ceiling_headroom_bytes):
            return HistoricalAdmissionDecision(
                False,
                "stored_byte_ceiling",
                300,
                disk_free_bytes=disk.free_bytes,
                disk_free_ratio=disk.free_ratio,
                stored_bytes=effective_stored,
                stored_ceiling_bytes=stored_ceiling,
            )
    budget = import_budget_bytes() if import_history and enforce_stored_ceiling else 0
    if budget > 0:
        if history_source_bytes is None:
            return HistoricalAdmissionDecision(
                False,
                "stored_usage_unavailable",
                30,
                disk_free_bytes=disk.free_bytes,
                disk_free_ratio=disk.free_ratio,
                stored_ceiling_bytes=budget,
            )
        imported = history_source_bytes + max(0, committed_source_since_snapshot)
        if imported >= budget or imported + max(0, admitted_bytes) > budget:
            return HistoricalAdmissionDecision(
                False,
                "import_budget_reached",
                IMPORT_BUDGET_RETRY_SECONDS,
                disk_free_bytes=disk.free_bytes,
                disk_free_ratio=disk.free_ratio,
                stored_bytes=imported,
                stored_ceiling_bytes=budget,
            )
    if enforce_byte_budget:
        rate, burst = _byte_budget_configuration()
        if rate > 0 and burst > 0 and admitted_bytes > burst:
            return HistoricalAdmissionDecision(
                False,
                "historical_unit_exceeds_burst",
                300,
                disk_free_bytes=disk.free_bytes,
                disk_free_ratio=disk.free_ratio,
                stored_bytes=effective_stored,
                stored_ceiling_bytes=stored_ceiling or None,
            )
        admitted, retry_after, _available = _budget.consume(max(0, admitted_bytes))
        if not admitted:
            return HistoricalAdmissionDecision(
                False,
                "historical_byte_budget",
                retry_after,
                disk_free_bytes=disk.free_bytes,
                disk_free_ratio=disk.free_ratio,
                stored_bytes=effective_stored,
                stored_ceiling_bytes=stored_ceiling or None,
            )
    return HistoricalAdmissionDecision(
        True,
        "admitted",
        0,
        disk_free_bytes=disk.free_bytes,
        disk_free_ratio=disk.free_ratio,
        stored_bytes=effective_stored,
        stored_ceiling_bytes=stored_ceiling or None,
    )


def small_write_headroom_bytes() -> int:
    return max(0, _env_int("LONGHOUSE_SMALL_WRITE_HEADROOM_BYTES", DEFAULT_SMALL_WRITE_HEADROOM_BYTES))


def tenant_stored_bytes_ceiling() -> int:
    return max(0, _env_int("LONGHOUSE_TENANT_STORED_BYTES_CEILING", 0))


def import_budget_bytes() -> int:
    """Transcript source bytes at which imported history stops; 0 when the tenant has no ceiling.

    The ceiling is DISK_CEILING_MULTIPLE times this. `LONGHOUSE_IMPORT_BUDGET_BYTES`
    overrides it for one tenant (an operator raising it on request); it is never
    above the ceiling, which still guards the disk.
    """

    ceiling = tenant_stored_bytes_ceiling()
    if ceiling <= 0:
        return 0
    explicit = max(0, _env_int("LONGHOUSE_IMPORT_BUDGET_BYTES", 0))
    # 0 or unset means the default, never "no limit".
    return min(ceiling, explicit or int(ceiling / DISK_CEILING_MULTIPLE))


def derived_work_paused(stored_bytes: int | None) -> bool:
    """Whether derived work (indexes, embeddings, render shadow) waits for disk.

    It pauses at DERIVED_PAUSE_FRACTION of the ceiling, before the ceiling
    refuses any source history, and resumes when usage falls below it. An
    unknown usage does not pause it: the ceiling check owns that case.
    """

    ceiling = tenant_stored_bytes_ceiling()
    return ceiling > 0 and stored_bytes is not None and stored_bytes >= int(ceiling * DERIVED_PAUSE_FRACTION)


def sample_storage_disk(root: Path, *, force: bool = False) -> DiskSnapshot:
    path = root.expanduser().resolve()
    now = time.monotonic()
    with _disk_lock:
        cached = _disk_cache.get(path)
        if not force and cached is not None and now - cached.sampled_at_monotonic <= _DISK_SAMPLE_TTL_SECONDS:
            return cached
        try:
            probe = path
            while not probe.exists() and probe != probe.parent:
                probe = probe.parent
            usage = shutil.disk_usage(probe)
            ratio = usage.free / usage.total if usage.total > 0 else 0.0
            snapshot = DiskSnapshot(int(usage.free), float(ratio), now, None)
            metrics.historical_disk_free_bytes.set(float(usage.free))
            metrics.historical_disk_free_ratio.set(ratio)
            metrics.telemetry_health.labels(component="host_disk_sample").set(1.0)
            metrics.telemetry_last_success_timestamp_seconds.labels(component="host_disk_sample").set(time.time())
        except OSError as exc:
            snapshot = DiskSnapshot(None, None, now, f"{type(exc).__name__}: {exc}")
            metrics.telemetry_health.labels(component="host_disk_sample").set(0.0)
        _disk_cache[path] = snapshot
        return snapshot


def reset_historical_admission_for_tests() -> None:
    _budget.reset()
    _committed_since_snapshot.reset()
    _committed_source_since_snapshot.reset()
    with _disk_lock:
        _disk_cache.clear()


__all__ = [
    "DiskSnapshot",
    "HistoricalAdmissionDecision",
    "committed_bytes_since_snapshot",
    "committed_source_bytes_since_snapshot",
    "derived_work_paused",
    "evaluate_historical_admission",
    "import_budget_bytes",
    "record_committed_storage_bytes",
    "reset_historical_admission_for_tests",
    "sample_storage_disk",
    "small_write_headroom_bytes",
    "tenant_stored_bytes_ceiling",
]
