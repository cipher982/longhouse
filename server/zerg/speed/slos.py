"""Load ``config/speed-slos.toml``: the speed SLOs and the route groups they and /speed use."""

from __future__ import annotations

import tomllib
from dataclasses import dataclass
from dataclasses import field
from functools import lru_cache
from pathlib import Path
from typing import Any

_FILE = "speed-slos.toml"
_PERCENTILES = frozenset({50, 95, 99})
ROUTE_METRIC = "http_request_seconds"
OTHER_ROUTE_GROUP = "other"


@dataclass(frozen=True)
class RouteGroup:
    """Route templates picked by prefix, minus exact exclusions."""

    id: str
    title: str
    description: str
    prefixes: tuple[str, ...]
    exclude: frozenset[str] = field(default_factory=frozenset)

    def matches(self, route: str) -> bool:
        return route not in self.exclude and any(route.startswith(prefix) for prefix in self.prefixes)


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
    route_group: RouteGroup | None = None


@dataclass(frozen=True)
class SpeedConfig:
    slos: tuple[SpeedSlo, ...]
    route_groups: tuple[RouteGroup, ...]

    def route_group_of(self, route: str) -> str:
        """The first group whose rule takes ``route``, else ``other``."""
        return next((group.id for group in self.route_groups if group.matches(route)), OTHER_ROUTE_GROUP)


def default_slo_path() -> Path:
    # Wheel/sdist installs carry a copy; the repo (and /config in the image) has the source.
    packaged = Path(__file__).resolve().parents[1] / "_config" / _FILE
    if packaged.exists():
        return packaged
    return Path(__file__).resolve().parents[3] / "config" / _FILE


def _parse_route_groups(document: dict[str, Any]) -> tuple[RouteGroup, ...]:
    groups: list[RouteGroup] = []
    for raw in document.get("route_group", []):
        group = RouteGroup(
            id=str(raw["id"]),
            title=str(raw["title"]),
            description=str(raw.get("description", "")),
            prefixes=tuple(str(prefix) for prefix in raw["prefixes"]),
            exclude=frozenset(str(route) for route in raw.get("exclude", [])),
        )
        if group.id == OTHER_ROUTE_GROUP or group.id in {existing.id for existing in groups}:
            raise ValueError(f"route group id {group.id!r} is reserved or duplicated")
        if not group.prefixes:
            raise ValueError(f"route group {group.id!r} needs at least one prefix")
        groups.append(group)
    return tuple(groups)


def parse_speed_config(document: dict[str, Any]) -> SpeedConfig:
    route_groups = _parse_route_groups(document)
    groups_by_id = {group.id: group for group in route_groups}
    slos: list[SpeedSlo] = []
    seen: set[str] = set()
    for raw in document.get("slo", []):
        group_id = raw.get("route_group")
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
            route_group=groups_by_id.get(str(group_id)) if group_id is not None else None,
        )
        if slo.id in seen:
            raise ValueError(f"duplicate speed SLO id {slo.id!r}")
        if slo.percentile not in _PERCENTILES:
            raise ValueError(f"speed SLO {slo.id!r}: percentile must be one of {sorted(_PERCENTILES)}")
        if slo.target_ms <= 0 or slo.min_samples < 1:
            raise ValueError(f"speed SLO {slo.id!r}: target_ms and min_samples must be positive")
        if group_id is not None and (slo.route_group is None or slo.metric != ROUTE_METRIC):
            raise ValueError(f"speed SLO {slo.id!r}: route_group must name a [[route_group]] and needs metric {ROUTE_METRIC}")
        seen.add(slo.id)
        slos.append(slo)
    return SpeedConfig(slos=tuple(slos), route_groups=route_groups)


def parse_slos(document: dict[str, Any]) -> tuple[SpeedSlo, ...]:
    return parse_speed_config(document).slos


@lru_cache(maxsize=4)
def load_speed_config(path: Path | None = None) -> SpeedConfig:
    with (path or default_slo_path()).open("rb") as handle:
        return parse_speed_config(tomllib.load(handle))


def load_slos(path: Path | None = None) -> tuple[SpeedSlo, ...]:
    return load_speed_config(path).slos
