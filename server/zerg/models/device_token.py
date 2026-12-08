"""Device token model for per-device authentication.

Per-device tokens enable secure, revocable authentication for CLI tools
like the shipper. Each token is scoped to a user and can be individually
revoked if a device is compromised.

Expiry: a token dies after 90 days without use and renews on every use
(``zerg.auth.device_token_policy``). It can also be revoked at any time.
"""

from uuid import uuid4

from sqlalchemy import Column
from sqlalchemy import DateTime
from sqlalchemy import ForeignKey
from sqlalchemy import Index
from sqlalchemy import Integer
from sqlalchemy import String
from sqlalchemy.sql import func

from zerg.database import Base
from zerg.models import user as _users_table  # noqa: F401 - registers the users table this module's ForeignKey names
from zerg.models.types import GUID


class DeviceToken(Base):
    """A per-device authentication token.

    Tokens are issued when a machine connects (`longhouse auth`) and validated on each API call.
    The plain token is only shown once during creation; we store a SHA-256
    hash for validation.
    """

    __tablename__ = "device_tokens"

    # Primary key - UUID for uniqueness.
    # GUID stores UUIDs as CHAR(36) in SQLite.
    id = Column(GUID(), primary_key=True, default=uuid4)

    # Owner - the user this token belongs to
    owner_id = Column(Integer, ForeignKey("users.id", ondelete="CASCADE"), nullable=False, index=True)

    # Device identification
    device_id = Column(String(255), nullable=False)  # Hostname or user-provided name

    # Token hash - SHA-256 hash of the plain token (never store plain token)
    token_hash = Column(String(64), nullable=False, unique=True, index=True)

    # Timestamps
    created_at = Column(DateTime(timezone=True), server_default=func.now(), nullable=False)
    last_used_at = Column(DateTime(timezone=True), nullable=True)
    revoked_at = Column(DateTime(timezone=True), nullable=True)

    # Table constraints
    __table_args__ = (
        # Index for looking up tokens by owner + device
        Index("ix_device_tokens_owner_device", "owner_id", "device_id"),
    )

    @property
    def is_revoked(self) -> bool:
        """Return True if this token has been revoked."""
        return self.revoked_at is not None

    @property
    def is_expired(self) -> bool:
        """Return True if this token has gone unused past the idle limit."""
        from zerg.auth.device_token_policy import device_token_expired

        return device_token_expired(self.created_at, self.last_used_at)

    @property
    def is_valid(self) -> bool:
        """Return True if this token is neither revoked nor expired."""
        return not self.is_revoked and not self.is_expired
