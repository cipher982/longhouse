"""Response models for GET /api/speed."""

from __future__ import annotations

from typing import Literal

from pydantic import BaseModel
from pydantic import Field

SpeedWindow = Literal["1h", "24h", "7d"]
SpeedSloStatus = Literal["pass", "fail", "no_data"]


class SpeedLedgerInfo(BaseModel):
    available: bool = Field(..., description="False when this runtime keeps no speed.db (not file-backed)")
    start_id: str | None = Field(None, description="Process start id stamped on rows this process wrote")
    oldest_minute: int | None = Field(None, description="Unix seconds of the oldest stored minute")
    newest_minute: int | None = Field(None, description="Unix seconds of the newest stored minute")
    minutes: int = Field(..., description="Minutes the ledger has data for (an hour rollup counts its own minutes)")
    window_minutes: int = Field(0, description="Minutes with data inside the requested window; rates divide by this")


class SpeedSloResult(BaseModel):
    id: str
    title: str
    description: str
    metric: str
    labels: dict[str, str]
    route_group: str | None = Field(None, description="Route group (config/speed-slos.toml) the SLO counts, if any")
    percentile: int
    target_ms: float
    min_samples: int
    diagnostic: bool
    n: int
    p50_ms: float | None = None
    p95_ms: float | None = None
    p99_ms: float | None = None
    value_ms: float | None = Field(None, description="The SLO's own percentile")
    status: SpeedSloStatus


class SpeedHop(BaseModel):
    hop: str
    title: str
    source: str = Field(..., description="Where the number comes from")
    n: int | None = None
    p50_ms: float | None = Field(None, description="Empty under 2 samples")
    p95_ms: float | None = Field(None, description="Empty under 20 samples")
    p99_ms: float | None = Field(None, description="Empty under 100 samples")
    diagnostic: bool = False
    note: str | None = Field(None, description="What the hop covers, in a phrase")


class SpeedRoute(BaseModel):
    route: str
    method: str
    n: int
    rate_per_min: float
    error_pct: float
    p50_ms: float | None = None
    p95_ms: float | None = None
    p99_ms: float | None = None
    total_s: float = Field(..., description="Server time spent on this route in the window")


class SpeedRouteGroup(BaseModel):
    id: str
    title: str
    description: str
    n: int
    rate_per_min: float
    total_s: float
    routes: list[SpeedRoute] = Field(..., description="Busiest first, at most 25")


class SpeedCatalogRpc(BaseModel):
    method: str
    n: int
    rate_per_min: float
    p50_ms: float | None = None
    p95_ms: float | None = None
    p99_ms: float | None = None
    total_s: float = Field(..., description="Time server callers waited on this method in the window")
    share_pct: float = Field(..., description="Share of all catalog RPC time")
    read_path: bool = Field(..., description="The timeline read behind the rail and timeline pushes")


class SpeedCatalogRpcs(BaseModel):
    n: int
    total_s: float
    seconds_per_min: float = Field(..., description="Catalog RPC wait time per measured minute, all methods")
    methods: list[SpeedCatalogRpc] = Field(..., description="Most total time first")


class SpeedEventLoop(BaseModel):
    n: int
    p50_ms: float | None = None
    p95_ms: float | None = None
    p99_ms: float | None = None
    stalls: int = Field(..., description="Timer wakes at least stall_ms late: the loop was blocked")
    stall_ms: int


class SpeedExemplar(BaseModel):
    metric: str
    labels: dict[str, str]
    value_ms: float
    ref_kind: str
    ref_id: str
    minute: int


class SpeedWebVital(BaseModel):
    name: Literal["LCP", "INP", "TTFB", "CLS"]
    unit: Literal["ms", "score"]
    n: int
    p50: float | None = None
    p75: float | None = None
    p95: float | None = None


class SpeedPercentiles(BaseModel):
    n: int
    p50_ms: float | None = None
    p95_ms: float | None = None
    p99_ms: float | None = None


class SpeedWriterLabel(BaseModel):
    label: str
    n: int
    total_s: float = Field(..., description="Time this write held the catalogd writer in the window")
    share_of_window_pct: float = Field(..., description="total_s as a share of the measured window")
    p50_ms: float | None = None
    p99_ms: float | None = None


class SpeedCatalogWriter(BaseModel):
    available: bool
    depth: int | None = None
    max_depth: int | None = None
    peak_depth: int | None = None
    active_label: str | None = None
    active_age_ms: float | None = None
    rejected_busy: int | None = None
    expired_before_execution: int | None = None
    accepting: bool | None = None
    queue_wait: SpeedPercentiles = Field(..., description="Over the window, from speed.db")
    exec: SpeedPercentiles = Field(..., description="Over the window, from speed.db")
    labels: list[SpeedWriterLabel] = Field(..., description="Over the window, from speed.db; most writer time first")


class SpeedCanary(BaseModel):
    ok: bool
    required_hops_alive: bool
    sse_p95_ms: float | None = None
    sse_sample_count: int = 0


class SpeedResponse(BaseModel):
    window: SpeedWindow
    window_seconds: int
    generated_at_ms: int
    ledger: SpeedLedgerInfo
    slos: list[SpeedSloResult]
    write_path: list[SpeedHop] = Field(..., description="Machine to catalog commit")
    read_path: list[SpeedHop] = Field(..., description="Catalog to browser paint")
    transcript_path: list[SpeedHop] = Field(
        default_factory=list,
        description="A live transcript row from the provider's write to browser paint, one hop per clock (zerg/speed/transcript_latency.py)",
    )
    route_groups: list[SpeedRouteGroup]
    catalog_rpcs: SpeedCatalogRpcs
    event_loop: SpeedEventLoop
    exemplars: list[SpeedExemplar]
    web_vitals: list[SpeedWebVital]
    catalog_writer: SpeedCatalogWriter
    canary: SpeedCanary
