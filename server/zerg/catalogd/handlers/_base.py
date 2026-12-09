"""Typing base for CatalogDaemon RPC handler mixins."""

from __future__ import annotations

import asyncio
from typing import TYPE_CHECKING
from typing import Any

if TYPE_CHECKING:
    from zerg.catalogd.protocol import CatalogRpcRequest
    from zerg.catalogd.protocol import CatalogRpcResponse


class CatalogDaemonError(RuntimeError):
    pass


class CatalogWriterBusy(CatalogDaemonError):
    pass


class CatalogWriterClosed(CatalogDaemonError):
    pass


class CatalogReaderBusy(CatalogDaemonError):
    pass


class CatalogReadExpired(CatalogDaemonError):
    """Every caller of a read gave up before it finished (or before it started)."""


class CatalogWriterExpired(CatalogDaemonError):
    pass


class _DaemonHandlerBase:
    if TYPE_CHECKING:
        _store: Any
        _engine: Any
        _schema_generation: str
        _device_touch_tasks: set[asyncio.Task[Any]]
        _title_health_cache: tuple[float, dict[str, Any]] | None

        async def _run_store(self, fn: Any, *args: Any, lane: Any = ..., **kwargs: Any) -> Any: ...
        async def _run_read_store(self, fn: Any, *args: Any, **kwargs: Any) -> Any: ...
        async def _run_control_read_store(self, fn: Any, *args: Any, **kwargs: Any) -> Any: ...
        async def _run_projector_read_store(self, fn: Any, *args: Any, **kwargs: Any) -> Any: ...
        async def _coalesced_timeline_read(self, params: dict[str, object]) -> dict[str, Any]: ...
        async def _coalesced_session_detail_read(self, label: str, operation: Any, *args: Any, **kwargs: Any) -> dict[str, Any]: ...
        @staticmethod
        def _error(
            request: CatalogRpcRequest,
            code: str,
            message: str,
            *,
            retryable: bool = False,
            retry_after_ms: int | None = None,
            details: dict[str, Any] | None = None,
        ) -> CatalogRpcResponse: ...
