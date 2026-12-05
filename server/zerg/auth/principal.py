"""Detached authenticated identity shared by every request transport."""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime
from typing import Any


@dataclass(slots=True)
class AuthenticatedUser:
    """Scalar user identity; never carries a SQLAlchemy session or ORM state."""

    id: int
    email: str
    provider: str | None = None
    provider_user_id: str | None = None
    cp_user_id: int | None = None
    email_verified: bool = True
    is_active: bool = True
    role: str = "USER"
    display_name: str | None = None
    avatar_url: str | None = None
    prefs: dict[str, Any] | None = None
    context: dict[str, Any] | None = None
    last_login: datetime | None = None
    created_at: datetime | None = None
    updated_at: datetime | None = None

    @classmethod
    def from_payload(cls, payload: object) -> AuthenticatedUser:
        if not isinstance(payload, dict):
            raise ValueError("catalog user must be an object")
        try:
            user_id = int(payload["id"])
            email = payload["email"]
        except (KeyError, TypeError, ValueError) as exc:
            raise ValueError("catalog user identity is incomplete") from exc
        if user_id <= 0 or not isinstance(email, str) or not email:
            raise ValueError("catalog user identity is invalid")
        return cls(
            id=user_id,
            email=email,
            provider=_optional_string(payload.get("provider")),
            provider_user_id=_optional_string(payload.get("provider_user_id")),
            cp_user_id=_optional_int(payload.get("cp_user_id")),
            email_verified=_required_bool(payload, "email_verified"),
            is_active=_required_bool(payload, "is_active"),
            role=_required_string(payload, "role"),
            display_name=_optional_string(payload.get("display_name")),
            avatar_url=_optional_string(payload.get("avatar_url")),
            prefs=_optional_dict(payload.get("prefs")),
            context=_optional_dict(payload.get("context")) or {},
            last_login=_optional_datetime(payload.get("last_login")),
            created_at=_optional_datetime(payload.get("created_at")),
            updated_at=_optional_datetime(payload.get("updated_at")),
        )


@dataclass(slots=True)
class DeviceTokenUser(AuthenticatedUser):
    """The owner a ``zdt_`` device token resolved to on a user route.

    A device token is one machine's credential, stored as a file every local
    agent session can read. User routes still accept it (the local web dev
    proxy and read-only QA clients use it), so the identity keeps which machine
    and token presented it. Routes use that to refuse what a machine credential
    must not do, such as managing device tokens.
    """

    device_id: str = ""
    device_token_id: str = ""

    @classmethod
    def for_owner(cls, owner: object, *, device_id: object, device_token_id: object) -> DeviceTokenUser:
        """Copy an owner identity (catalog principal or ORM row) and bind the presenting device."""

        role = getattr(owner, "role", None) or "USER"
        return cls(
            id=int(getattr(owner, "id")),
            email=str(getattr(owner, "email")),
            provider=getattr(owner, "provider", None),
            provider_user_id=getattr(owner, "provider_user_id", None),
            cp_user_id=getattr(owner, "cp_user_id", None),
            email_verified=bool(getattr(owner, "email_verified", True)),
            is_active=bool(getattr(owner, "is_active", True)),
            # An ORM row carries the role as a str enum; keep the plain value.
            role=str(getattr(role, "value", role)),
            display_name=getattr(owner, "display_name", None),
            avatar_url=getattr(owner, "avatar_url", None),
            prefs=getattr(owner, "prefs", None),
            context=getattr(owner, "context", None),
            last_login=getattr(owner, "last_login", None),
            created_at=getattr(owner, "created_at", None),
            updated_at=getattr(owner, "updated_at", None),
            device_id=str(device_id or "").strip(),
            device_token_id=str(device_token_id or "").strip(),
        )


def _optional_string(value: object) -> str | None:
    if value is None:
        return None
    if not isinstance(value, str):
        raise ValueError("catalog user string field is invalid")
    return value


def _required_string(payload: dict[str, Any], key: str) -> str:
    value = payload.get(key)
    if not isinstance(value, str) or not value:
        raise ValueError(f"catalog user {key} is invalid")
    return value


def _optional_int(value: object) -> int | None:
    if value is None:
        return None
    if isinstance(value, bool):
        raise ValueError("catalog user integer field is invalid")
    try:
        return int(value)
    except (TypeError, ValueError) as exc:
        raise ValueError("catalog user integer field is invalid") from exc


def _required_bool(payload: dict[str, Any], key: str) -> bool:
    value = payload.get(key)
    if not isinstance(value, bool):
        raise ValueError(f"catalog user {key} is invalid")
    return value


def _optional_dict(value: object) -> dict[str, Any] | None:
    if value is None:
        return None
    if not isinstance(value, dict):
        raise ValueError("catalog user object field is invalid")
    return dict(value)


def _optional_datetime(value: object) -> datetime | None:
    if value is None:
        return None
    if not isinstance(value, str):
        raise ValueError("catalog user datetime field is invalid")
    parsed = datetime.fromisoformat(value)
    if parsed.tzinfo is None:
        raise ValueError("catalog user datetime must include a timezone")
    return parsed


__all__ = ["AuthenticatedUser", "DeviceTokenUser"]
