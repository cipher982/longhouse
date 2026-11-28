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
    minutes: int = Field(0, description="Distinct stored minutes")


class SpeedSloResult(BaseModel):
    id: str
    title: str
    description: str
    metric: str
    labels: dict[str, str]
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
    p50_ms: float | None = None
    p95_ms: float | None = None
    diagnostic: bool = False


class SpeedRoute(BaseModel):
    route: str
    method: str
    n: int
    rate_per_min: float
    error_pct: float
    p50_ms: float | None = None
    p95_ms: float | None = None
    p99_ms: float | None = None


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
    n: int = 0
    p50_ms: float | None = None
    p95_ms: float | None = None
    p99_ms: float | None = None


class SpeedWriterLabel(BaseModel):
    label: str
    n: int
    exec_p99_ms: float
    queue_wait_p99_ms: float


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
    queue_wait: SpeedPercentiles = Field(default_factory=SpeedPercentiles, description="Over the window, from speed.db")
    exec: SpeedPercentiles = Field(default_factory=SpeedPercentiles, description="Over the window, from speed.db")
    slowest_labels: list[SpeedWriterLabel] = Field(default_factory=list, description="Live rolling window, slowest exec p99 first")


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
    waterfall: list[SpeedHop]
    routes: list[SpeedRoute]
    exemplars: list[SpeedExemplar]
    web_vitals: list[SpeedWebVital]
    catalog_writer: SpeedCatalogWriter
    canary: SpeedCanary
