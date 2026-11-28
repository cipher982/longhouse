"""Load ``config/speed-slos.toml``, the one registry of speed SLOs."""

from __future__ import annotations

import tomllib
from dataclasses import dataclass
from functools import lru_cache
from pathlib import Path
from typing import Any

_FILE = "speed-slos.toml"
_PERCENTILES = frozenset({50, 95, 99})


@dataclass(frozen=True)
class SpeedSlo:
    id: str
    title: str
    metric: str
    labels: dict[str, str]
    percentile: int
    target_ms: float
    min_samples: int
    diagnostic: bool
    description: str


def default_slo_path() -> Path:
    # Wheel/sdist installs carry a copy; the repo (and /config in the image) has the source.
    packaged = Path(__file__).resolve().parents[1] / "_config" / _FILE
    if packaged.exists():
        return packaged
    return Path(__file__).resolve().parents[3] / "config" / _FILE


def parse_slos(document: dict[str, Any]) -> tuple[SpeedSlo, ...]:
    slos: list[SpeedSlo] = []
    seen: set[str] = set()
    for raw in document.get("slo", []):
        slo = SpeedSlo(
            id=str(raw["id"]),
            title=str(raw["title"]),
            metric=str(raw["metric"]),
            labels={str(key): str(value) for key, value in (raw.get("labels") or {}).items()},
            percentile=int(raw["percentile"]),
            target_ms=float(raw["target_ms"]),
            min_samples=int(raw.get("min_samples", 20)),
            diagnostic=bool(raw.get("diagnostic", False)),
            description=str(raw.get("description", "")),
        )
        if slo.id in seen:
            raise ValueError(f"duplicate speed SLO id {slo.id!r}")
        if slo.percentile not in _PERCENTILES:
            raise ValueError(f"speed SLO {slo.id!r}: percentile must be one of {sorted(_PERCENTILES)}")
        if slo.target_ms <= 0 or slo.min_samples < 1:
            raise ValueError(f"speed SLO {slo.id!r}: target_ms and min_samples must be positive")
        seen.add(slo.id)
        slos.append(slo)
    return tuple(slos)


@lru_cache(maxsize=4)
def load_slos(path: Path | None = None) -> tuple[SpeedSlo, ...]:
    with (path or default_slo_path()).open("rb") as handle:
        return parse_slos(tomllib.load(handle))
