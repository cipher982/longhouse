"""Device tokens API for per-device authentication.

Provides endpoints for:
- POST /api/devices/tokens - Create a new device token
- GET /api/devices/tokens - List user's device tokens
- DELETE /api/devices/tokens/{id} - Revoke a token
- POST /api/devices/machines/{device_id}/revoke - Revoke every live token issued to one device name
- DELETE /api/agents/device-token - A device revokes the token it presents (`longhouse auth --clear`, `longhouse uninstall`)
- POST /api/devices/connect-codes - Approve a waiting `longhouse auth` (browser)
- POST /api/devices/connect-codes/redeem - CLI exchanges code + verifier for a token

Managing device tokens needs the owner signed in (browser, user or runtime
session). A device token presented as a bearer can only revoke itself.
"""

import base64
import hashlib
import logging
import secrets
import time
from datetime import datetime
from datetime import timezone
from typing import List
from typing import Literal
from typing import Optional
from uuid import UUID
from uuid import uuid4

from fastapi import APIRouter
from fastapi import Depends
from fastapi import HTTPException
from fastapi import Request
from fastapi import status
from pydantic import BaseModel
from pydantic import Field
from sqlalchemy.orm import Session

from zerg.auth.device_scope import device_credential
from zerg.auth.device_scope import refuse_device_credential
from zerg.auth.recent_login import require_recent_login
from zerg.config import get_settings
from zerg.database import archive_database_is_read_only
from zerg.database import live_store_configured
from zerg.dependencies.auth import _auth_compat_db
from zerg.dependencies.auth import get_current_user
from zerg.dependencies.rate_limit import limit_per_account
from zerg.dependencies.rate_limit import limit_per_ip
from zerg.models.apns_device_registration import APNSDeviceRegistration
from zerg.models.apns_live_activity_registration import APNSLiveActivityRegistration
from zerg.models.device_token import DeviceToken
from zerg.services.write_serializer import get_catalog_write_serializer
from zerg.utils.time import UTCBaseModel

logger = logging.getLogger(__name__)
# Preserve the established patch seam while routing it to the catalog owner.
get_write_serializer = get_catalog_write_serializer

router = APIRouter(prefix="/devices", tags=["devices"])


def _catalog_device_tokens_enabled() -> bool:
    settings = get_settings()
    return live_store_configured() and (not settings.testing or settings.environment == "test:e2e")


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------


def hash_token(token: str) -> str:
    """Create SHA-256 hash of a token for storage."""
    return hashlib.sha256(token.encode()).hexdigest()


def generate_device_token() -> str:
    """Generate a cryptographically secure device token.

    Format: zdt_<random-base64-urlsafe>
    Prefix helps identify token type in logs/debugging.
    """
    random_bytes = secrets.token_urlsafe(32)  # 256 bits
    return f"zdt_{random_bytes}"


async def _catalog_mutation(method: str, params: dict) -> dict:
    from zerg.catalogd.client import CatalogRemoteError
    from zerg.catalogd.client import CatalogUnavailable
    from zerg.services.catalogd_supervisor import get_catalogd_client

    client = get_catalogd_client()
    if client is None:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail={"code": "catalog_unavailable", "message": "Catalog mutation is temporarily unavailable."},
        )
    try:
        return await client.call(method, params, timeout_seconds=1.0)
    except (CatalogRemoteError, CatalogUnavailable) as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail={"code": "catalog_unavailable", "message": "Catalog mutation is temporarily unavailable."},
        ) from exc


# ---------------------------------------------------------------------------
# Request/Response Models
# ---------------------------------------------------------------------------


class CreateTokenRequest(BaseModel):
    """Request to create a new device token."""

    device_id: str = Field(..., min_length=1, max_length=255, description="Device identifier (hostname or custom name)")


class CreateTokenResponse(UTCBaseModel):
    """Response containing the newly created token.

    NOTE: The plain token is only returned once during creation.
    """

    id: str = Field(..., description="Token UUID (for management)")
    device_id: str = Field(..., description="Device identifier")
    token: str = Field(..., description="The plain token (shown only once)")
    created_at: datetime = Field(..., description="When the token was created")


class TokenResponse(UTCBaseModel):
    """Response for a single device token (without the plain token)."""

    id: str = Field(..., description="Token UUID")
    device_id: str = Field(..., description="Device identifier")
    created_at: datetime = Field(..., description="When the token was created")
    last_used_at: Optional[datetime] = Field(None, description="When the token was last used")
    revoked_at: Optional[datetime] = Field(None, description="When the token was revoked (if revoked)")
    is_valid: bool = Field(..., description="Whether the token is currently valid")


class TokenListResponse(BaseModel):
    """Response for listing device tokens."""

    tokens: List[TokenResponse]
    total: int


class APNSRegisterRequest(BaseModel):
    """Register or refresh an iOS APNs device token for the current user."""

    device_token: str = Field(..., min_length=16, max_length=255, pattern=r"^[A-Fa-f0-9]+$")
    platform: Literal["ios", "ios_widget"] = "ios"
    app_build_id: Optional[str] = Field(None, max_length=255)
    push_environment: Literal["sandbox", "production"] = "sandbox"


class APNSRegisterResponse(UTCBaseModel):
    """Response for APNs device registration upsert."""

    id: str
    platform: str
    device_token_suffix: str
    push_environment: str
    app_build_id: Optional[str] = None
    last_seen_at: datetime


class APNSLiveActivityRegisterRequest(BaseModel):
    """Register or refresh one ActivityKit push token for a watched session."""

    session_id: str = Field(..., min_length=1, max_length=64)
    activity_id: str = Field(..., min_length=1, max_length=255)
    push_token: str = Field(..., min_length=16, max_length=255, pattern=r"^[A-Fa-f0-9]+$")
    app_build_id: Optional[str] = Field(None, max_length=255)
    push_environment: Literal["sandbox", "production"] = "sandbox"


class APNSLiveActivityRegisterResponse(UTCBaseModel):
    """Response for ActivityKit push-token registration upsert."""

    id: str
    session_id: str
    activity_id: str
    push_token_suffix: str
    push_environment: str
    app_build_id: Optional[str] = None
    last_seen_at: datetime


class APNSLiveActivityEndRequest(BaseModel):
    """Mark one ActivityKit registration as ended by the current user."""

    activity_id: str = Field(..., min_length=1, max_length=255)


# ---------------------------------------------------------------------------
# Endpoints
# ---------------------------------------------------------------------------


@router.post(
    "/tokens",
    response_model=CreateTokenResponse,
    status_code=status.HTTP_201_CREATED,
    dependencies=[Depends(limit_per_account("device-token-mint", limit=10, window_seconds=600, caller_dependency=get_current_user))],
)
async def create_device_token(
    request: CreateTokenRequest,
    http_request: Request,
    db: Session | None = Depends(_auth_compat_db),
    current_user=Depends(get_current_user),
) -> CreateTokenResponse:
    """Create a new device token.

    The plain token is returned only once during creation. Store it securely.
    Subsequent API calls will use this token in the X-Agents-Token header.

    The owner must be signed in, and must have signed in recently
    (``reauth_required`` otherwise): a device token outlives the session that
    minted it. A device token cannot mint another one.
    """
    refuse_device_credential(current_user, action="create device tokens")
    require_recent_login(http_request, action="create a device token")
    return await _mint_device_token(owner_id=int(current_user.id), device_id=request.device_id, db=db)


async def _mint_device_token(*, owner_id: int, device_id: str, db: Session | None) -> CreateTokenResponse:
    plain_token = generate_device_token()
    token_hash = hash_token(plain_token)

    if _catalog_device_tokens_enabled():
        from zerg.catalogd.client import CatalogRemoteError
        from zerg.catalogd.client import CatalogUnavailable
        from zerg.services.catalogd_supervisor import get_catalogd_client

        token_id = str(uuid4())
        client = get_catalogd_client()
        if client is None:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={"code": "catalog_unavailable", "message": "Catalog mutation is temporarily unavailable."},
            )
        try:
            result = await client.call(
                "auth.device.create.v2",
                {
                    "owner_id": owner_id,
                    "token_id": token_id,
                    "device_id": device_id,
                    "token_hash": token_hash,
                },
                timeout_seconds=1.0,
            )
        except CatalogUnavailable as exc:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={"code": "catalog_unavailable", "message": "Catalog mutation is temporarily unavailable."},
            ) from exc
        except CatalogRemoteError as exc:
            logger.warning("Catalog device-token create failed code=%s retryable=%s", exc.code, exc.retryable)
            if exc.code == "resource_exhausted":
                raise HTTPException(
                    status_code=status.HTTP_409_CONFLICT,
                    detail={"code": "device_token_limit_reached", "message": "Device token limit reached."},
                ) from exc
            if exc.retryable:
                raise HTTPException(
                    status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                    detail={"code": "catalog_unavailable", "message": "Catalog mutation is temporarily unavailable."},
                ) from exc
            raise HTTPException(
                status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
                detail={"code": "catalog_operation_failed", "message": "Catalog mutation failed."},
            ) from exc
        if not (result.get("created") is True or result.get("exact_replay") is True) or result.get("token_id") != token_id:
            raise HTTPException(
                status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
                detail={"code": "catalog_protocol_error", "message": "Catalog returned an invalid create result."},
            )
        try:
            created_at = datetime.fromisoformat(result["created_at"])
        except (KeyError, TypeError, ValueError) as exc:
            raise HTTPException(
                status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
                detail={"code": "catalog_protocol_error", "message": "Catalog returned an invalid creation time."},
            ) from exc
        logger.info(
            "Created device token for user %s device %s at catalog commit %s",
            owner_id,
            device_id,
            result.get("commit_seq"),
        )
        return CreateTokenResponse(
            id=token_id,
            device_id=device_id,
            token=plain_token,
            created_at=created_at,
        )

    ws = get_write_serializer()
    if db is None:
        raise RuntimeError("legacy device-token create requires a test database")

    def _create_token(wdb: Session) -> tuple[str, str, datetime]:
        device_token = DeviceToken(
            owner_id=owner_id,
            device_id=device_id,
            token_hash=token_hash,
            created_at=datetime.now(timezone.utc),
        )
        wdb.add(device_token)
        wdb.flush()
        wdb.refresh(device_token)
        return str(device_token.id), device_token.device_id, device_token.created_at

    token_id, stored_device_id, created_at = await ws.execute_or_direct(
        _create_token,
        db,
        label="device-token-create",
    )

    logger.info(f"Created device token for user {owner_id} device {device_id}")

    return CreateTokenResponse(
        id=token_id,
        device_id=stored_device_id,
        token=plain_token,
        created_at=created_at,
    )


# ---------------------------------------------------------------------------
# Browser connect: `longhouse auth` loopback handoff
# ---------------------------------------------------------------------------
#
# `longhouse auth` opens /settings/devices with a loopback callback and a PKCE
# challenge. Approving there creates a one-time connect code, never a token; the
# page navigates to the loopback with that code, and the CLI redeems code +
# verifier here for the device token. So the token never exists in the browser,
# and nothing is minted unless the CLI that started the flow collects it.
#
# Pending codes are in memory on purpose: they live five minutes, the Runtime
# Host is a single process, and a restart only means running `longhouse auth`
# again.

CONNECT_CODE_TTL_SECONDS = 300
_CONNECT_CODE_LIMIT = 256


class _PendingConnect(BaseModel):
    owner_id: int
    device_id: str
    code_challenge: str
    expires_at: float


_pending_connects: dict[str, _PendingConnect] = {}


def _pkce_challenge(verifier: str) -> str:
    digest = hashlib.sha256(verifier.encode("ascii")).digest()
    return base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")


class ConnectCodeRequest(BaseModel):
    device_id: str = Field(..., min_length=1, max_length=255)
    code_challenge: str = Field(..., pattern=r"^[A-Za-z0-9_-]{43}$", description="base64url(SHA-256(code_verifier)), unpadded")


class ConnectCodeResponse(BaseModel):
    code: str = Field(..., description="One-time code for the waiting CLI; worthless without its verifier")
    expires_in: int


class ConnectCodeRedeemRequest(BaseModel):
    code: str = Field(..., min_length=1, max_length=128)
    code_verifier: str = Field(..., pattern=r"^[A-Za-z0-9._~-]{43,128}$", description="RFC 7636 verifier")


@router.post(
    "/connect-codes",
    response_model=ConnectCodeResponse,
    status_code=status.HTTP_201_CREATED,
    dependencies=[Depends(limit_per_account("connect-code", limit=10, window_seconds=600, caller_dependency=get_current_user))],
)
async def create_connect_code(
    request: ConnectCodeRequest,
    http_request: Request,
    current_user=Depends(get_current_user),
) -> ConnectCodeResponse:
    """Approve a waiting `longhouse auth` without minting anything yet."""
    refuse_device_credential(current_user, action="approve a device connection")
    require_recent_login(http_request, action="connect a device")
    now = time.monotonic()
    for key in [key for key, pending in _pending_connects.items() if pending.expires_at <= now]:
        _pending_connects.pop(key, None)
    if len(_pending_connects) >= _CONNECT_CODE_LIMIT:
        raise HTTPException(
            status_code=status.HTTP_429_TOO_MANY_REQUESTS,
            detail={"code": "connect_codes_exhausted", "message": "Too many device connections are pending. Try again shortly."},
        )
    code = secrets.token_urlsafe(32)
    _pending_connects[hash_token(code)] = _PendingConnect(
        owner_id=int(current_user.id),
        device_id=request.device_id,
        code_challenge=request.code_challenge,
        expires_at=now + CONNECT_CODE_TTL_SECONDS,
    )
    return ConnectCodeResponse(code=code, expires_in=CONNECT_CODE_TTL_SECONDS)


@router.post(
    "/connect-codes/redeem",
    response_model=CreateTokenResponse,
    status_code=status.HTTP_201_CREATED,
    dependencies=[Depends(limit_per_ip("connect-redeem", limit=30, window_seconds=60))],
)
async def redeem_connect_code(
    request: ConnectCodeRedeemRequest,
    db: Session | None = Depends(_auth_compat_db),
) -> CreateTokenResponse:
    """Exchange a connect code and its PKCE verifier for a new device token.

    Unauthenticated by design: the code proves the owner approved it, the
    verifier proves this caller started the flow. A code is spent on the first
    attempt, right or wrong, so it cannot be guessed at.
    """
    pending = _pending_connects.pop(hash_token(request.code), None)
    if (
        pending is None
        or pending.expires_at <= time.monotonic()
        or not secrets.compare_digest(_pkce_challenge(request.code_verifier), pending.code_challenge)
    ):
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail={
                "code": "invalid_connect_code",
                "message": "This device connection expired or was already used. Run longhouse auth again.",
            },
        )
    return await _mint_device_token(owner_id=pending.owner_id, device_id=pending.device_id, db=db)


async def _load_owner_tokens(*, owner_id: int, include_revoked: bool, db: Session | None) -> list[TokenResponse]:
    """One owner's device tokens, newest first, from the catalog or the test DB."""
    if _catalog_device_tokens_enabled():
        from zerg.catalogd.client import CatalogRemoteError
        from zerg.catalogd.client import CatalogUnavailable
        from zerg.services.catalogd_supervisor import get_catalogd_client

        client = get_catalogd_client()
        if client is None:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={"code": "catalog_unavailable", "message": "Catalog read is temporarily unavailable."},
            )
        try:
            result = await client.call(
                "auth.device.list.v2",
                {
                    "owner_id": owner_id,
                    "include_revoked": include_revoked,
                },
            )
        except CatalogUnavailable as exc:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={"code": "catalog_unavailable", "message": "Catalog read is temporarily unavailable."},
            ) from exc
        except CatalogRemoteError as exc:
            logger.warning("Catalog device-token list failed code=%s retryable=%s", exc.code, exc.retryable)
            if exc.code == "resource_exhausted":
                raise HTTPException(
                    status_code=status.HTTP_409_CONFLICT,
                    detail={"code": "device_token_limit_exceeded", "message": "Device token list exceeds its bound."},
                ) from exc
            if exc.retryable:
                raise HTTPException(
                    status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                    detail={"code": "catalog_unavailable", "message": "Catalog read is temporarily unavailable."},
                ) from exc
            raise HTTPException(
                status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
                detail={"code": "catalog_operation_failed", "message": "Catalog read failed."},
            ) from exc
        token_payloads = result.get("tokens")
        if not isinstance(token_payloads, list):
            raise HTTPException(
                status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
                detail={"code": "catalog_protocol_error", "message": "Catalog returned an invalid token list."},
            )
        return [TokenResponse.model_validate(payload) for payload in token_payloads]

    if db is None:
        raise RuntimeError("legacy device-token list requires a test database")
    query = db.query(DeviceToken).filter(DeviceToken.owner_id == owner_id)

    if not include_revoked:
        query = query.filter(DeviceToken.revoked_at.is_(None))

    query = query.order_by(DeviceToken.created_at.desc(), DeviceToken.id)
    return [
        TokenResponse(
            id=str(t.id),
            device_id=t.device_id,
            created_at=t.created_at,
            last_used_at=t.last_used_at,
            revoked_at=t.revoked_at,
            is_valid=t.is_valid,
        )
        for t in query.all()
    ]


@router.get("/tokens", response_model=TokenListResponse)
async def list_device_tokens(
    include_revoked: bool = False,
    db: Session | None = Depends(_auth_compat_db),
    current_user=Depends(get_current_user),
) -> TokenListResponse:
    """List all device tokens for the current user.

    By default, only shows valid (non-revoked) tokens.
    Use include_revoked=true to see revoked tokens as well.
    """
    refuse_device_credential(current_user, action="list device tokens")
    tokens = await _load_owner_tokens(owner_id=int(current_user.id), include_revoked=include_revoked, db=db)
    return TokenListResponse(tokens=tokens, total=len(tokens))


@router.post("/apns-register", response_model=APNSRegisterResponse)
async def register_apns_device(
    request: APNSRegisterRequest,
    db: Session | None = Depends(_auth_compat_db),
    current_user=Depends(get_current_user),
) -> APNSRegisterResponse:
    """Register or refresh an APNs device token for the current browser user."""
    normalized_token = str(request.device_token or "").strip().lower()
    build_id = str(request.app_build_id or "").strip() or None
    now = datetime.now(timezone.utc)
    if _catalog_device_tokens_enabled():
        result = await _catalog_mutation(
            "notification.apns.device.upsert.v2",
            {
                "registration_id": str(uuid4()),
                "owner_id": int(current_user.id),
                "platform": request.platform,
                "device_token": normalized_token,
                "push_environment": request.push_environment,
                "app_build_id": build_id,
                "observed_at": now.isoformat(),
            },
        )
        registration = result.get("registration")
        if not isinstance(registration, dict):
            raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="Catalog response is invalid")
        return APNSRegisterResponse(
            id=registration["id"],
            platform=registration["platform"],
            device_token_suffix=normalized_token[-12:],
            push_environment=registration["push_environment"],
            app_build_id=registration.get("app_build_id"),
            last_seen_at=registration["last_seen_at"],
        )
    if db is None:
        raise RuntimeError("legacy APNs registration requires a test database")
    ws = get_write_serializer()

    def _register_device(wdb: Session) -> tuple[str, str, str, str | None, datetime]:
        registration = (
            wdb.query(APNSDeviceRegistration)
            .filter(
                APNSDeviceRegistration.owner_id == current_user.id,
                APNSDeviceRegistration.device_token == normalized_token,
            )
            .first()
        )
        if registration is None:
            registration = APNSDeviceRegistration(
                owner_id=current_user.id,
                platform=request.platform,
                device_token=normalized_token,
                push_environment=request.push_environment,
                app_build_id=build_id,
                last_seen_at=now,
            )
            wdb.add(registration)
            wdb.flush()
        else:
            registration.platform = request.platform
            registration.push_environment = request.push_environment
            registration.app_build_id = build_id
            registration.last_seen_at = now
            registration.revoked_at = None

        wdb.flush()
        wdb.refresh(registration)
        return (
            str(registration.id),
            registration.platform,
            registration.push_environment,
            registration.app_build_id,
            registration.last_seen_at,
        )

    registration_id, platform, push_environment, registration_build_id, last_seen_at = await ws.execute_or_direct(
        _register_device,
        db,
        label="apns-device-register",
    )

    logger.info("Registered APNs device for user %s (%s)", current_user.id, request.push_environment)
    return APNSRegisterResponse(
        id=registration_id,
        platform=platform,
        device_token_suffix=normalized_token[-12:],
        push_environment=push_environment,
        app_build_id=registration_build_id,
        last_seen_at=last_seen_at,
    )


@router.post("/apns-live-activity/register", response_model=APNSLiveActivityRegisterResponse)
async def register_apns_live_activity(
    request: APNSLiveActivityRegisterRequest,
    db: Session | None = Depends(_auth_compat_db),
    current_user=Depends(get_current_user),
) -> APNSLiveActivityRegisterResponse:
    """Register or refresh an ActivityKit update token for one watched session."""

    normalized_token = str(request.push_token or "").strip().lower()
    activity_id = str(request.activity_id or "").strip()
    session_id = str(request.session_id or "").strip()
    build_id = str(request.app_build_id or "").strip() or None
    now = datetime.now(timezone.utc)
    if _catalog_device_tokens_enabled():
        result = await _catalog_mutation(
            "notification.apns.live_activity.upsert.v2",
            {
                "registration_id": str(uuid4()),
                "owner_id": int(current_user.id),
                "session_id": session_id,
                "activity_id": activity_id,
                "push_token": normalized_token,
                "push_environment": request.push_environment,
                "app_build_id": build_id,
                "observed_at": now.isoformat(),
            },
        )
        registration = result.get("registration")
        if not isinstance(registration, dict):
            raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="Catalog response is invalid")
        return APNSLiveActivityRegisterResponse(
            id=registration["id"],
            session_id=registration["session_id"],
            activity_id=registration["activity_id"],
            push_token_suffix=normalized_token[-12:],
            push_environment=registration["push_environment"],
            app_build_id=registration.get("app_build_id"),
            last_seen_at=registration["last_seen_at"],
        )
    if db is None:
        raise RuntimeError("legacy APNs Live Activity registration requires a test database")
    ws = get_write_serializer()

    def _register_live_activity(wdb: Session) -> tuple[str, str, str, str, str | None, datetime]:
        registration = (
            wdb.query(APNSLiveActivityRegistration)
            .filter(
                APNSLiveActivityRegistration.owner_id == current_user.id,
                APNSLiveActivityRegistration.activity_id == activity_id,
            )
            .first()
        )
        if registration is None:
            registration = (
                wdb.query(APNSLiveActivityRegistration)
                .filter(
                    APNSLiveActivityRegistration.owner_id == current_user.id,
                    APNSLiveActivityRegistration.push_token == normalized_token,
                )
                .first()
            )
        if registration is None:
            registration = APNSLiveActivityRegistration(
                owner_id=current_user.id,
                session_id=session_id,
                activity_id=activity_id,
                push_token=normalized_token,
                push_environment=request.push_environment,
                app_build_id=build_id,
                last_seen_at=now,
            )
            wdb.add(registration)
            wdb.flush()
        else:
            registration.session_id = session_id
            registration.activity_id = activity_id
            registration.push_token = normalized_token
            registration.push_environment = request.push_environment
            registration.app_build_id = build_id
            registration.last_seen_at = now
            registration.ended_at = None

        wdb.flush()
        wdb.refresh(registration)
        return (
            str(registration.id),
            registration.session_id,
            registration.activity_id,
            registration.push_environment,
            registration.app_build_id,
            registration.last_seen_at,
        )

    (
        registration_id,
        stored_session_id,
        stored_activity_id,
        push_environment,
        registration_build_id,
        last_seen_at,
    ) = await ws.execute_or_direct(
        _register_live_activity,
        db,
        label="apns-live-activity-register",
    )

    logger.info("Registered APNs Live Activity for user %s session %s", current_user.id, stored_session_id)
    return APNSLiveActivityRegisterResponse(
        id=registration_id,
        session_id=stored_session_id,
        activity_id=stored_activity_id,
        push_token_suffix=normalized_token[-12:],
        push_environment=push_environment,
        app_build_id=registration_build_id,
        last_seen_at=last_seen_at,
    )


@router.post("/apns-live-activity/end", status_code=status.HTTP_204_NO_CONTENT)
async def end_apns_live_activity(
    request: APNSLiveActivityEndRequest,
    db: Session | None = Depends(_auth_compat_db),
    current_user=Depends(get_current_user),
) -> None:
    """Mark an ActivityKit update token as ended after the user stops watching."""

    activity_id = str(request.activity_id or "").strip()
    now = datetime.now(timezone.utc)
    if _catalog_device_tokens_enabled():
        await _catalog_mutation(
            "notification.apns.live_activity.end.v2",
            {
                "owner_id": int(current_user.id),
                "activity_id": activity_id,
                "ended_at": now.isoformat(),
            },
        )
        return None
    if db is None:
        raise RuntimeError("legacy APNs Live Activity end requires a test database")
    ws = get_write_serializer()

    def _end_live_activity(wdb: Session) -> None:
        registration = (
            wdb.query(APNSLiveActivityRegistration)
            .filter(
                APNSLiveActivityRegistration.owner_id == current_user.id,
                APNSLiveActivityRegistration.activity_id == activity_id,
            )
            .first()
        )
        if registration is not None:
            registration.ended_at = now

    await ws.execute_or_direct(
        _end_live_activity,
        db,
        label="apns-live-activity-end",
    )


async def _revoke_owned_token(*, owner_id: int, token_id: UUID, db: Session | None) -> bool:
    """Revoke one of an owner's device tokens. Returns whether that token exists.

    Revoking an already-revoked token keeps its first revocation time and still
    reports it as found. Every revoke path (owner API, machine revoke, the
    machine's own self-revoke) goes through here so none can drift from the
    catalog contract, and so the agents auth cache forgets the token at once.
    """
    from zerg.dependencies.agents_auth import invalidate_device_token_cache

    try:
        return await _revoke_owned_token_in_store(owner_id=owner_id, token_id=token_id, db=db)
    finally:
        # After the revoke, whatever its outcome: a check that read the token
        # before the revoke committed is then neither cached nor stored.
        invalidate_device_token_cache()


async def _revoke_owned_token_in_store(*, owner_id: int, token_id: UUID, db: Session | None) -> bool:
    if _catalog_device_tokens_enabled():
        from zerg.catalogd.client import CatalogRemoteError
        from zerg.catalogd.client import CatalogUnavailable
        from zerg.services.catalogd_supervisor import get_catalogd_client

        client = get_catalogd_client()
        if client is None:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={"code": "catalog_unavailable", "message": "Catalog mutation is temporarily unavailable."},
            )
        try:
            result = await client.call(
                "auth.device.revoke.v2",
                {
                    "owner_id": owner_id,
                    "token_id": str(token_id),
                },
                timeout_seconds=1.0,
            )
        except CatalogUnavailable as exc:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={"code": "catalog_unavailable", "message": "Catalog mutation is temporarily unavailable."},
            ) from exc
        except CatalogRemoteError as exc:
            logger.warning("Catalog device-token revoke failed code=%s retryable=%s", exc.code, exc.retryable)
            if exc.retryable:
                raise HTTPException(
                    status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                    detail={"code": "catalog_unavailable", "message": "Catalog mutation is temporarily unavailable."},
                ) from exc
            raise HTTPException(
                status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
                detail={"code": "catalog_operation_failed", "message": "Catalog mutation failed."},
            ) from exc
        if result.get("found") is not True:
            return False
        logger.info(
            "Revoked device token %s for user %s at catalog commit %s",
            token_id,
            owner_id,
            result.get("commit_seq"),
        )
        return True

    ws = get_write_serializer()
    if db is None:
        raise RuntimeError("legacy device-token revoke requires a test database")

    def _revoke_token(wdb: Session) -> bool:
        token = wdb.query(DeviceToken).filter(DeviceToken.id == token_id, DeviceToken.owner_id == owner_id).first()
        if not token:
            return False
        if token.revoked_at is None:
            token.revoked_at = datetime.now(timezone.utc)
        return True

    found = await ws.execute_or_direct(
        _revoke_token,
        db,
        label="device-token-revoke",
    )
    if found:
        logger.info(f"Revoked device token {token_id} for user {owner_id}")
    return bool(found)


@router.delete("/tokens/{token_id}", status_code=status.HTTP_204_NO_CONTENT)
async def revoke_device_token(
    token_id: UUID,
    db: Session | None = Depends(_auth_compat_db),
    current_user=Depends(get_current_user),
) -> None:
    """Revoke a device token.

    A revoked token can no longer be used for authentication.
    This action cannot be undone. A device token may revoke only itself: the
    engine retires a token it redeemed but could not store this way.
    """
    credential = device_credential(current_user)
    if credential is not None and credential.token_id != str(token_id):
        refuse_device_credential(current_user, action="revoke other device tokens")
    if not await _revoke_owned_token(owner_id=int(current_user.id), token_id=token_id, db=db):
        raise HTTPException(
            status_code=status.HTTP_404_NOT_FOUND,
            detail=f"Token {token_id} not found",
        )


class MachineRevokeResponse(BaseModel):
    """Result of revoking every live token issued to one device name."""

    device_id: str = Field(..., description="The device name whose tokens were revoked")
    revoked: int = Field(..., description="How many valid tokens were revoked (0 when none were live)")


class RevokeAllResponse(BaseModel):
    """Result of revoking every live device token the owner has."""

    revoked: int = Field(..., description="How many valid tokens were revoked")


async def revoke_all_owner_tokens(*, owner_id: int, db: Session | None) -> int:
    """Revoke every live device token of one owner. Returns how many."""
    live = [token for token in await _load_owner_tokens(owner_id=owner_id, include_revoked=False, db=db) if token.is_valid]
    revoked = 0
    for token in live:
        if await _revoke_owned_token(owner_id=owner_id, token_id=UUID(token.id), db=db):
            revoked += 1
    return revoked


@router.post("/tokens/revoke-all", response_model=RevokeAllResponse)
async def revoke_all_device_tokens(
    db: Session | None = Depends(_auth_compat_db),
    current_user=Depends(get_current_user),
) -> RevokeAllResponse:
    """Revoke every live device token the owner has: the panic button.

    Every connected machine stops shipping until it runs `longhouse auth`
    again. Needs the owner signed in; a device token cannot do it.
    """
    refuse_device_credential(current_user, action="revoke all device tokens")
    owner_id = int(current_user.id)
    revoked = await revoke_all_owner_tokens(owner_id=owner_id, db=db)
    logger.warning("Revoked all %s live device token(s) of user %s", revoked, owner_id)
    return RevokeAllResponse(revoked=revoked)


@router.post("/machines/{device_id}/revoke", response_model=MachineRevokeResponse)
async def revoke_machine(
    device_id: str,
    db: Session | None = Depends(_auth_compat_db),
    current_user=Depends(get_current_user),
) -> MachineRevokeResponse:
    """Revoke every currently valid device token issued to one device name.

    Each `longhouse auth` mints a new token and the older ones stay valid, so
    disconnecting a machine means revoking all of them, not the latest.
    Scoped to the calling owner; a name with no live token revokes nothing and
    still answers 200.
    """
    refuse_device_credential(current_user, action="revoke a machine")
    owner_id = int(current_user.id)
    live = [
        token
        for token in await _load_owner_tokens(owner_id=owner_id, include_revoked=False, db=db)
        if token.device_id == device_id and token.is_valid
    ]
    revoked = 0
    for token in live:
        if await _revoke_owned_token(owner_id=owner_id, token_id=UUID(token.id), db=db):
            revoked += 1
    logger.info("Revoked %s device token(s) for machine %r of user %s", revoked, device_id, owner_id)
    return MachineRevokeResponse(device_id=device_id, revoked=revoked)


# ---------------------------------------------------------------------------
# Machine surface: a device disconnecting itself
# ---------------------------------------------------------------------------

agents_router = APIRouter(prefix="/agents", tags=["agents"])


def _require_device_token_header(request: Request) -> DeviceToken:
    """Resolve the presented `zdt_` device token, and nothing else.

    Deliberately not `verify_agents_token`: that dependency admits managed-session
    tokens and, with auth disabled, no token at all, and rate-limits writes.
    Self-revoke is the one call that must work for a token that is being retired,
    so it is neither counted against the ingest bucket nor open to any other
    credential class.
    """
    from zerg.dependencies.agents_auth import _validate_device_token_for_request

    provided = request.headers.get("X-Agents-Token")
    if not provided:
        raise HTTPException(
            status_code=status.HTTP_401_UNAUTHORIZED,
            detail="Missing authentication - provide X-Agents-Token header",
        )
    if not provided.startswith("zdt_"):
        raise HTTPException(
            status_code=status.HTTP_403_FORBIDDEN,
            detail="A device token is required to revoke a device",
        )
    device_token = _validate_device_token_for_request(provided)
    if device_token is None:
        raise HTTPException(status_code=status.HTTP_401_UNAUTHORIZED, detail="Invalid or revoked device token")
    return device_token


@agents_router.delete("/device-token", status_code=status.HTTP_204_NO_CONTENT)
async def revoke_own_device_token(
    device_token: DeviceToken = Depends(_require_device_token_header),
    db: Session | None = Depends(_auth_compat_db),
) -> None:
    """Revoke exactly the device token presented on this request.

    Used by `longhouse auth --clear` and `longhouse uninstall` so a machine that
    disconnects does not leave a live credential behind. Any later use of the
    same token answers 401, including a second call to this route.
    """
    found = await _revoke_owned_token(
        owner_id=int(device_token.owner_id),
        token_id=UUID(str(device_token.id)),
        db=db,
    )
    if not found:
        raise HTTPException(status_code=status.HTTP_401_UNAUTHORIZED, detail="Invalid or revoked device token")


@router.get("/tokens/{token_id}", response_model=TokenResponse)
async def get_device_token(
    token_id: UUID,
    db: Session | None = Depends(_auth_compat_db),
    current_user=Depends(get_current_user),
) -> TokenResponse:
    """Get details of a specific device token."""
    refuse_device_credential(current_user, action="read device tokens")
    if _catalog_device_tokens_enabled():
        from zerg.catalogd.client import CatalogRemoteError
        from zerg.catalogd.client import CatalogUnavailable
        from zerg.services.catalogd_supervisor import get_catalogd_client

        client = get_catalogd_client()
        if client is None:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={"code": "catalog_unavailable", "message": "Catalog read is temporarily unavailable."},
            )
        try:
            result = await client.call(
                "auth.device.list.v2",
                {"owner_id": int(current_user.id), "include_revoked": True},
            )
        except (CatalogUnavailable, CatalogRemoteError) as exc:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={"code": "catalog_unavailable", "message": "Catalog read is temporarily unavailable."},
            ) from exc
        payload = next(
            (item for item in result.get("tokens", []) if isinstance(item, dict) and item.get("id") == str(token_id)),
            None,
        )
        if payload is None:
            raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail=f"Token {token_id} not found")
        return TokenResponse.model_validate(payload)

    if db is None:
        raise RuntimeError("legacy device-token get requires a test database")
    token = db.query(DeviceToken).filter(DeviceToken.id == token_id, DeviceToken.owner_id == current_user.id).first()

    if not token:
        raise HTTPException(
            status_code=status.HTTP_404_NOT_FOUND,
            detail=f"Token {token_id} not found",
        )

    return TokenResponse(
        id=str(token.id),
        device_id=token.device_id,
        created_at=token.created_at,
        last_used_at=token.last_used_at,
        revoked_at=token.revoked_at,
        is_valid=token.is_valid,
    )


# ---------------------------------------------------------------------------
# Token Validation Helper (used by agents router)
# ---------------------------------------------------------------------------


def validate_device_token(token: str, db: Session) -> DeviceToken | None:
    """Validate a device token and return the DeviceToken if valid.

    Updates last_used_at on successful validation when safe to do so.

    Security: Uses constant-time comparison to prevent timing attacks.
    The DB lookup by hash is O(1) via index, and we add an explicit
    secrets.compare_digest() call to normalize any Python-level timing.

    Args:
        token: The plain token to validate
        db: Database session

    Returns:
        DeviceToken if valid, None if invalid or revoked
    """
    token_hash = hash_token(token)

    device_token = db.query(DeviceToken).filter(DeviceToken.token_hash == token_hash).first()

    if not device_token:
        # Constant-time comparison against dummy to normalize timing
        # even when token doesn't exist in DB
        secrets.compare_digest(token_hash, "0" * 64)
        return None

    # Constant-time comparison of the hash we computed vs stored hash
    # This prevents timing leaks at the Python comparison level
    if not secrets.compare_digest(token_hash, device_token.token_hash):
        return None

    if device_token.is_revoked or device_token.is_expired:
        return None

    # Debounce last_used_at writes — at most once per hour per token.
    # Every-request writes cause SQLite write-lock contention under load.
    # When the write serializer is active, keep auth validation read-only.
    now = datetime.now(timezone.utc)
    last = device_token.last_used_at
    if last is not None and last.tzinfo is None:
        last = last.replace(tzinfo=timezone.utc)
    if (last is None or (now - last).total_seconds() > 3600) and not archive_database_is_read_only():
        if get_write_serializer().is_configured:
            return device_token
        device_token.last_used_at = now
        db.commit()

    return device_token
