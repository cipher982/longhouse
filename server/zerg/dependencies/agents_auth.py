"""Device-token dependencies for machine-owned agents surfaces."""

from __future__ import annotations

import hashlib
import logging
import os
import threading
import time
from collections import deque
from datetime import datetime
from uuid import UUID

from fastapi import Depends
from fastapi import HTTPException
from fastapi import Request
from fastapi import status

from zerg.auth.caller import Caller
from zerg.auth.machine_summary_token import machine_summary_token_allowed
from zerg.auth.machine_summary_token import validate_machine_summary_token
from zerg.auth.managed_session_tokens import ManagedSessionToken
from zerg.auth.managed_session_tokens import validate_managed_session_token
from zerg.config import get_settings
from zerg.database import get_catalog_session_factory
from zerg.database import live_store_configured
from zerg.models.device_token import DeviceToken

logger = logging.getLogger(__name__)

# Compatibility alias for focused tests and extensions that patch the former
# dependency seam. It now resolves the active bounded catalog factory.
get_session_factory = get_catalog_session_factory

# ---------------------------------------------------------------------------
# Per-token sliding-window rate limits, separated by the work they admit.
#
# Observation traffic must never spend the admission needed to launch, steer,
# settle a run, or renew machine liveness. Only the known observation routes
# use the ingest bucket; other writes are control, so a new control route
# cannot accidentally inherit telemetry's quota. Disabled when auth is
# disabled (local/dev) or under TESTING.
#
# Storage-v2 writes (envelopes, media claims and uploads) are not counted. A
# first history import is ~18k small writes, so 600/min paced a 2 GB import
# to ~30 minutes on an idle server (W2.2 rerun, 2026-09-26) and starved the
# machine's live runtime events that shared this bucket. Storage-v2 already
# admits on real resources instead of request counts: lane-isolated worker
# pools with live capacity reserved (typed 503 `storage_lane_busy`), catalog
# `resource_exhausted`, and disk/stored-byte historical admission.
# ---------------------------------------------------------------------------

_RATE_LIMIT_WINDOW_SECONDS = float(os.environ.get("AGENTS_RATE_LIMIT_WINDOW_SECONDS", "60"))
_RATE_LIMIT_MAX_REQUESTS = int(os.environ.get("AGENTS_RATE_LIMIT_MAX_REQUESTS", "600"))
_rate_buckets: dict[str, deque[float]] = {}
_rate_lock = threading.Lock()


def _enforce_rate_limit(rate_key: str) -> None:
    """Sliding-window limiter keyed on the authenticated token. Raises 429."""
    if _RATE_LIMIT_MAX_REQUESTS <= 0:
        return
    now = time.monotonic()
    window_start = now - _RATE_LIMIT_WINDOW_SECONDS
    with _rate_lock:
        # Bound memory: when the keyspace grows large, drop buckets whose entire
        # window has expired (idle/rotated tokens) so the dict can't grow without
        # limit across many device/hook tokens over the process lifetime.
        if len(_rate_buckets) > 4096:
            for key in [k for k, b in _rate_buckets.items() if not b or b[-1] < window_start]:
                del _rate_buckets[key]
        bucket = _rate_buckets.setdefault(rate_key, deque())
        while bucket and bucket[0] < window_start:
            bucket.popleft()
        if len(bucket) >= _RATE_LIMIT_MAX_REQUESTS:
            retry_after = max(1, int(_RATE_LIMIT_WINDOW_SECONDS - (now - bucket[0])) + 1)
            raise HTTPException(
                status_code=status.HTTP_429_TOO_MANY_REQUESTS,
                detail="Rate limit exceeded for agents API token.",
                headers={"Retry-After": str(retry_after)},
            )
        bucket.append(now)


_MANAGED_LOCAL_HOOK_ALLOWED_ROUTES = {
    ("GET", "/agents/sessions"),
    ("GET", "/agents/sessions/startup-context"),
    ("POST", "/agents/presence"),
    ("POST", "/agents/permission-requests"),
    ("GET", "/agents/permission-decision"),
}


def _normalized_agents_path(request: Request) -> str:
    path = request.url.path or ""
    if path.startswith("/api/"):
        return path[4:]
    return path


def _managed_session_token_allowed(request: Request, token: ManagedSessionToken) -> bool:
    method = request.method.upper()
    path = _normalized_agents_path(request)
    if token.scope == "hook":
        return (method, path) in _MANAGED_LOCAL_HOOK_ALLOWED_ROUTES
    if token.scope == "coordination":
        if method == "GET":
            if path in {
                "/agents/recall",
                "/agents/recall/context",
                "/agents/sessions",
                "/agents/sessions/semantic",
                "/agents/sessions/wall",
            }:
                return True
            session_path = path.removeprefix("/agents/sessions/")
            parts = session_path.split("/")
            if len(parts) == 1:
                try:
                    UUID(parts[0])
                except ValueError:
                    return False
                return True
            if len(parts) == 2 and parts[1] in {"events", "tail"}:
                try:
                    UUID(parts[0])
                except ValueError:
                    return False
                return True
        if (method, path) in {
            ("GET", "/agents/directed-inputs"),
            ("POST", "/agents/directed-inputs"),
        }:
            return True
        return method == "POST" and path.startswith("/agents/directed-inputs/") and path.endswith("/reply")
    return False


_LIVENESS_PATHS = frozenset({"/agents/heartbeat", "/agents/machine-presence"})
_INGEST_PATHS = frozenset({"/agents/presence"})


_STORAGE_V2_PREFIX = "/agents/storage/v2/"
# Storage uses resource admission; runtime batches are counted after their
# validated event kinds distinguish durable lifecycle from observations.
_UNCOUNTED_LANES = frozenset({"storage", "runtime"})


def _rate_limit_lane(request: Request) -> str:
    """Keep observations, machine liveness, interactive writes, and reads independent."""
    method = request.method.upper()
    if method in ("GET", "HEAD", "OPTIONS"):
        return "read"
    path = _normalized_agents_path(request)
    if path.startswith(_STORAGE_V2_PREFIX):
        return "storage"
    if path == "/agents/runtime/events/batch":
        return "runtime"
    if path in _LIVENESS_PATHS:
        return "liveness"
    if path in _INGEST_PATHS:
        return "ingest"
    return "control"


def enforce_runtime_request_lane(request: Request, *, lifecycle: bool) -> None:
    """Admit a validated runtime batch without telemetry spending lifecycle quota."""
    settings = get_settings()
    if settings.auth_disabled or settings.testing:
        return
    rate_key = request.state.agents_rate_key
    if not rate_key.endswith(":runtime"):
        raise RuntimeError("Runtime admission requires a verified agents principal")
    lane = "lifecycle" if lifecycle else "ingest"
    rate_key = f"{rate_key.removesuffix(':runtime')}:{lane}"
    request.state.agents_rate_key = rate_key
    _enforce_rate_limit(rate_key)


def _validate_device_token_for_request(token: str) -> DeviceToken | None:
    """Validate a device token without holding a DB session for the request lifetime."""

    settings = get_settings()
    if live_store_configured() and (not settings.testing or settings.environment == "test:e2e"):
        return _validate_device_token_through_catalogd(token)

    from zerg.routers.device_tokens import validate_device_token

    db = get_session_factory()()
    try:
        device_token = validate_device_token(token, db)
        if device_token is None:
            return None

        # Load the scalar fields used by downstream request handlers, then
        # detach the row so FastAPI does not keep this auth session checked out
        # while write-heavy endpoints wait on the SQLite WriteSerializer.
        _ = (
            device_token.id,
            device_token.owner_id,
            device_token.device_id,
            device_token.token_hash,
            device_token.created_at,
            device_token.last_used_at,
            device_token.revoked_at,
        )
        db.expunge(device_token)
        return device_token
    finally:
        db.close()


# A machine authenticates every heartbeat, runtime batch and storage envelope
# with the same device token, and each check was a blocking catalogd read on a
# fresh socket (dogfood, 2026-11-29: 51k resolves in 6 h, 19 ms mean, ahead of
# every envelope's own catalog work). A valid answer is reused for this long.
# Every revoke goes through `_revoke_owned_token`, which clears this cache in
# the API process that revoked; the TTL bounds the one case it cannot see, a
# revoke served by another API process during a warm handoff. catalogd has no
# other path that invalidates a token (owners are never deactivated).
_DEVICE_TOKEN_CACHE_TTL_SECONDS = 10.0
_DEVICE_TOKEN_CACHE_MAX_ENTRIES = 1024
_device_token_cache: dict[str, tuple[float, dict[str, object]]] = {}
_device_token_cache_generation = 0
_device_token_cache_lock = threading.Lock()


def invalidate_device_token_cache() -> None:
    """Forget every cached token check; a check already in flight is not stored."""

    global _device_token_cache_generation
    with _device_token_cache_lock:
        _device_token_cache_generation += 1
        _device_token_cache.clear()


def _cached_device_token_payload(token_hash: str) -> dict[str, object] | None:
    now = time.monotonic()
    with _device_token_cache_lock:
        cached = _device_token_cache.get(token_hash)
        if cached is None:
            return None
        if cached[0] <= now:
            del _device_token_cache[token_hash]
            return None
        return cached[1]


def _store_device_token_payload(token_hash: str, payload: dict[str, object], *, generation: int) -> None:
    with _device_token_cache_lock:
        if generation != _device_token_cache_generation:
            return  # a revoke landed while this check was in flight
        if len(_device_token_cache) >= _DEVICE_TOKEN_CACHE_MAX_ENTRIES:
            _device_token_cache.clear()
        _device_token_cache[token_hash] = (time.monotonic() + _DEVICE_TOKEN_CACHE_TTL_SECONDS, payload)


def _validate_device_token_through_catalogd(token: str) -> DeviceToken | None:
    from zerg.auth.catalog_gateway import resolve_device_record

    token_hash = hashlib.sha256(token.encode("utf-8")).hexdigest()
    payload = _cached_device_token_payload(token_hash)
    generation: int | None = None
    if payload is None:
        with _device_token_cache_lock:
            generation = _device_token_cache_generation
        # Stamp last_used_at (hourly): idle expiry renews on use, and the machine
        # surface is where almost every device token is used.
        resolved = resolve_device_record(token, touch_last_used=True)
        if resolved is None:
            return None
        payload = dict(resolved)
    try:
        device_token = DeviceToken(
            id=payload["id"],
            owner_id=payload["owner_id"],
            device_id=payload["device_id"],
            token_hash=token_hash,
            created_at=_decode_catalog_datetime(payload.get("created_at")),
            last_used_at=_decode_catalog_datetime(payload.get("last_used_at")),
            revoked_at=_decode_catalog_datetime(payload.get("revoked_at")),
        )
    except (KeyError, TypeError, ValueError) as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail={"code": "catalog_unavailable", "message": "Catalog authentication returned an invalid response."},
        ) from exc
    if generation is not None:
        _store_device_token_payload(token_hash, payload, generation=generation)
    return device_token


def _decode_catalog_datetime(value: object) -> datetime | None:
    if value is None:
        return None
    if not isinstance(value, str):
        raise ValueError("catalog datetime must be a string or null")
    decoded = datetime.fromisoformat(value)
    if decoded.tzinfo is None:
        raise ValueError("catalog datetime must include a timezone")
    return decoded


_SESSION_LIFECYCLE_CACHE_TTL_SECONDS = 5.0
_session_lifecycle_cache: dict[tuple[int, str, str], tuple[float, bool]] = {}
_session_lifecycle_lock = threading.Lock()


def _verify_managed_session_lifecycle(token: ManagedSessionToken) -> bool:
    """Verify that a past-expiry session token belongs to an open session on an active device."""

    device_id = str(token.device_id or "").strip()
    if not device_id:
        return False
    cache_key = (int(token.owner_id), str(token.session_id), device_id)
    now = time.monotonic()
    with _session_lifecycle_lock:
        cached = _session_lifecycle_cache.get(cache_key)
        if cached is not None and cached[0] > now:
            return cached[1]

    settings = get_settings()
    valid = False
    if live_store_configured() and (not settings.testing or settings.environment == "test:e2e"):
        from zerg.auth.catalog_gateway import _call as call_auth_catalog
        from zerg.services.catalog_read_gateway import CatalogReadError
        from zerg.services.live_control_catalog import load_live_control_session_snapshot
        from zerg.utils.time import normalize_utc

        try:
            session = load_live_control_session_snapshot(token.session_id, owner_id=int(token.owner_id))
        except CatalogReadError as exc:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={"code": exc.code, "message": exc.message},
            ) from exc
        if (
            session is not None
            and normalize_utc(getattr(session, "closed_at", None)) is None
            and str(getattr(session, "device_id", "") or "").strip() == device_id
        ):
            devices = call_auth_catalog("auth.device.list.v2", {"owner_id": int(token.owner_id), "include_revoked": False})
            tokens = devices.get("tokens")
            valid = isinstance(tokens, list) and any(
                isinstance(row, dict) and str(row.get("device_id") or "").strip() == device_id and row.get("is_valid") is not False
                for row in tokens
            )
    else:
        from zerg.models.agents import AgentSession
        from zerg.utils.time import normalize_utc

        db = get_session_factory()()
        try:
            active_device = (
                db.query(DeviceToken.id)
                .filter(
                    DeviceToken.owner_id == int(token.owner_id),
                    DeviceToken.device_id == device_id,
                    DeviceToken.revoked_at.is_(None),
                )
                .first()
            )
            if active_device is not None:
                session_row = db.query(AgentSession).filter(AgentSession.id == str(token.session_id)).first()
                if session_row is not None:
                    valid = (
                        str(getattr(session_row, "device_id", "") or "").strip() == device_id
                        and normalize_utc(getattr(session_row, "closed_at", None)) is None
                    )
        finally:
            db.close()

    with _session_lifecycle_lock:
        if len(_session_lifecycle_cache) > 1024:
            _session_lifecycle_cache.clear()
        _session_lifecycle_cache[cache_key] = (now + _SESSION_LIFECYCLE_CACHE_TTL_SECONDS, valid)
    return valid


def _resolve_managed_session_token_for_request(provided_token: str) -> ManagedSessionToken | None:
    """Resolve a ``zst_`` token, accepting one past its 72 h expiry while its session lives.

    Decision (2026-12-07 review): this stays open-ended rather than becoming
    a sliding renewal. The token is baked into the provider process
    environment at launch (``LONGHOUSE_HOOK_TOKEN``, the coordination token),
    and every hook inherits it from there; a running provider cannot pick up a
    renewed token, so a renewal or a hard ceiling would break hooks in any
    session that outlives it, and managed sessions routinely sit open for days.
    Past expiry the token is accepted only while (re-checked every 5 s) the
    signed session is open, still bound to the signed device, and that
    device's token is not revoked. Closing the session or revoking the device
    ends it. The device token on the same machine already carries broader
    authority (its idle expiry slides with every heartbeat), so a leaked
    ``zst_`` adds no reach beyond what that machine already holds.
    """
    session_token = validate_managed_session_token(provided_token)
    if session_token is not None:
        return session_token
    unexpired_check = validate_managed_session_token(provided_token, verify_exp=False)
    if unexpired_check is not None and _verify_managed_session_lifecycle(unexpired_check):
        return unexpired_check
    return None


def verify_agents_token(request: Request) -> DeviceToken | ManagedSessionToken | None:
    """Verify the agents API token for write operations."""
    settings = get_settings()
    normalized_path = request.url.path[4:] if request.url.path.startswith("/api/") else request.url.path
    heartbeat_request = request.method.upper() == "POST" and normalized_path == "/agents/heartbeat"

    def resolve_device_token(token: str) -> DeviceToken | None:
        if not heartbeat_request:
            return _validate_device_token_for_request(token)
        started_at = time.monotonic()
        request.state.heartbeat_auth_resolve_started_at = started_at
        try:
            return _validate_device_token_for_request(token)
        finally:
            finished_at = time.monotonic()
            request.state.heartbeat_auth_resolve_finished_at = finished_at
            timing = getattr(request.state, "heartbeat_timing", None)
            if isinstance(timing, dict):
                timing["auth_resolve_ms"] = (finished_at - started_at) * 1000

    if settings.auth_disabled:
        request.state.agents_rate_key = "auth-disabled"
        request.state.principal = "auth-disabled"
        # Local/dev mode does not require a token, but a configured Machine
        # Agent still sends its device token. Preserve that owner binding so
        # storage-v2 writes and reads share the same single-tenant identity.
        provided_token = request.headers.get("X-Agents-Token")
        if provided_token and provided_token.startswith("zdt_"):
            device_token = resolve_device_token(provided_token)
            if device_token is not None:
                request.state.principal = f"device:{device_token.id}"
                return device_token
        if provided_token:
            session_token = _resolve_managed_session_token_for_request(provided_token)
            if session_token is not None and _managed_session_token_allowed(request, session_token):
                request.state.principal = f"session:{session_token.session_id}"
                return session_token
        return None

    provided_token = request.headers.get("X-Agents-Token")
    if not provided_token:
        raise HTTPException(
            status_code=status.HTTP_401_UNAUTHORIZED,
            detail="Missing authentication - provide X-Agents-Token header",
        )

    if provided_token.startswith("zms_"):
        # Read-only credential for one route (auth/machine_summary_token).
        summary_token = validate_machine_summary_token(provided_token)
        if summary_token is None:
            raise HTTPException(
                status_code=status.HTTP_401_UNAUTHORIZED,
                detail="Invalid or expired machine-summary token",
            )
        if not machine_summary_token_allowed(request.method, normalized_path):
            raise HTTPException(
                status_code=status.HTTP_403_FORBIDDEN,
                detail="A machine-summary token can only read the machine summary",
            )
        request.state.principal = "machine-summary"
        rate_key = "machine-summary:read"
        request.state.agents_rate_key = rate_key
        if not settings.testing:
            _enforce_rate_limit(rate_key)
        return summary_token

    if provided_token.startswith("zdt_"):
        device_token = resolve_device_token(provided_token)
        if device_token:
            logger.debug("Device token validated for device %s", device_token.device_id)
            request.state.principal = f"device:{device_token.id}"
            lane = _rate_limit_lane(request)
            rate_key = f"device:{device_token.id}:{lane}"
            request.state.agents_rate_key = rate_key
            if not settings.testing and lane not in _UNCOUNTED_LANES:
                _enforce_rate_limit(rate_key)
            return device_token
    else:
        session_token = _resolve_managed_session_token_for_request(provided_token)
        if session_token:
            if not _managed_session_token_allowed(request, session_token):
                raise HTTPException(
                    status_code=status.HTTP_403_FORBIDDEN,
                    detail="Managed-session token scope is not allowed on this endpoint",
                )
            request.state.principal = f"session:{session_token.session_id}"
            lane = _rate_limit_lane(request)
            rate_key = f"managed-session:{session_token.scope}:{session_token.session_id}:{lane}"
            request.state.agents_rate_key = rate_key
            if not settings.testing and lane not in _UNCOUNTED_LANES:
                _enforce_rate_limit(rate_key)
            return session_token
        if provided_token.startswith("zst_"):
            raise HTTPException(
                status_code=status.HTTP_401_UNAUTHORIZED,
                detail="Invalid or expired managed-session token",
            )

    raise HTTPException(
        status_code=status.HTTP_401_UNAUTHORIZED,
        detail="Invalid or revoked device token",
    )


def verify_agents_caller(principal=Depends(verify_agents_token)) -> Caller:
    """Authenticate one machine caller and bind it to a required owner."""

    owner_id = getattr(principal, "owner_id", None)
    if owner_id is None:
        from zerg.services.catalog_read_gateway import CatalogReadError
        from zerg.services.catalog_read_gateway import active_owner_id

        try:
            owner_id = active_owner_id()
        except CatalogReadError:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail="The live catalog is temporarily unavailable",
            ) from None
    if owner_id is None:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail="No Longhouse user is configured",
        )
    return Caller(owner_id=int(owner_id), principal=principal)


def owner_id_from_caller(caller: object) -> int:
    """Return the caller's tenant owner id, or fail with the one canonical shape.

    ``verify_agents_caller`` already binds every machine caller to an owner, so
    this only fires when a handler is invoked directly with a raw principal.
    Routes used to re-derive this inline and each hand-rolled its own failure.
    """

    owner_id = getattr(caller, "owner_id", None)
    if owner_id is None:
        raise HTTPException(
            status_code=status.HTTP_403_FORBIDDEN,
            detail={
                "code": "owner_required",
                "message": "This route requires an owner-bound machine caller.",
            },
        )
    return int(owner_id)


def require_single_tenant() -> None:
    """Enforce single-tenant mode for agents endpoints."""
    settings = get_settings()
    if settings.testing:
        return
    if settings.single_tenant:
        return

    raise HTTPException(
        status_code=status.HTTP_501_NOT_IMPLEMENTED,
        detail="Multi-tenant agents API not implemented. Set SINGLE_TENANT=1 or contact support.",
    )


__all__ = [
    "owner_id_from_caller",
    "require_single_tenant",
    "verify_agents_caller",
    "verify_agents_token",
]
