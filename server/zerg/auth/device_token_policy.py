"""When a device token stops working on its own.

A device token is a plain file on a machine, so a copied or forgotten one must
not stay good forever. The rule is an idle expiry that renews on use: a token
is dead once it has gone ``DEVICE_TOKEN_MAX_IDLE`` without being used. A
machine that keeps talking to the server never notices; a laptop that sat in a
drawer for a quarter reconnects with ``longhouse auth``.

"Used" is ``last_used_at`` (stamped at most once an hour on every
authenticated request, machine surface included). A token that has never been
stamped counts from ``created_at``. Tokens created before this rule shipped
count from ``DEVICE_TOKEN_EXPIRY_EPOCH`` at the earliest, so turning the rule
on does not strand a machine that was healthy the day before.

This module is pure so catalogd and the API process apply one rule.
"""

from __future__ import annotations

from datetime import datetime
from datetime import timedelta
from datetime import timezone

DEVICE_TOKEN_MAX_IDLE = timedelta(days=90)
DEVICE_TOKEN_EXPIRY_EPOCH = datetime(2026, 12, 6, tzinfo=timezone.utc)
# How often a used token's last_used_at is re-stamped; far below the idle limit.
DEVICE_TOKEN_TOUCH_INTERVAL_SECONDS = 3600


def _aware(value: datetime | None) -> datetime | None:
    if value is None:
        return None
    return value if value.tzinfo is not None else value.replace(tzinfo=timezone.utc)


def device_token_idle_since(created_at: datetime | None, last_used_at: datetime | None) -> datetime:
    """The moment the idle clock started for a token."""

    candidates = [item for item in (_aware(created_at), _aware(last_used_at)) if item is not None]
    return max([DEVICE_TOKEN_EXPIRY_EPOCH, *candidates])


def device_token_expired(
    created_at: datetime | None,
    last_used_at: datetime | None,
    *,
    now: datetime | None = None,
) -> bool:
    current = _aware(now) or datetime.now(timezone.utc)
    return current - device_token_idle_since(created_at, last_used_at) > DEVICE_TOKEN_MAX_IDLE


__all__ = [
    "DEVICE_TOKEN_EXPIRY_EPOCH",
    "DEVICE_TOKEN_MAX_IDLE",
    "DEVICE_TOKEN_TOUCH_INTERVAL_SECONDS",
    "device_token_expired",
    "device_token_idle_since",
]
