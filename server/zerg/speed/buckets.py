"""Log-spaced latency buckets shared by the server and catalogd.

Each bound is 1.3x the previous one, from 1 ms to 60 s (43 bounds). A
percentile read from these buckets with geometric interpolation is off by at
most half a bucket, about 14 %, and usually much less. Equal relative error at
every scale is the point: a 5 ms read and a 5 s stream push are both legible.

No imports: catalogd uses this module too, and must not pull in the server's
Prometheus registry.
"""

from __future__ import annotations

_RATIO = 1.3
_FIRST_SECONDS = 0.001
_LAST_SECONDS = 60.0


def _log_spaced() -> tuple[float, ...]:
    bounds: list[float] = []
    value = _FIRST_SECONDS
    while value < _LAST_SECONDS:
        bounds.append(float(f"{value:.3g}"))
        value *= _RATIO
    bounds.append(_LAST_SECONDS)
    return tuple(bounds)


LATENCY_BUCKETS_SECONDS: tuple[float, ...] = _log_spaced()
