# SQLAlchemy core imports
from sqlalchemy import Column
from sqlalchemy import DateTime
from sqlalchemy import ForeignKey
from sqlalchemy import Integer
from sqlalchemy import String
from sqlalchemy import Text
from sqlalchemy import UniqueConstraint
from sqlalchemy.orm import relationship
from sqlalchemy.sql import func

# Local helpers / enums
from zerg.database import Base
from zerg.models import user as _users_table  # noqa: F401 - registers the users table this module's ForeignKey names

from .user import User  # noqa: E402, F401

# ---------------------------------------------------------------------------
# Email Secrets – Encrypted SES credentials for instance email
# ---------------------------------------------------------------------------


class EmailSecret(Base):
    """Encrypted email config secret (SES creds + sender/recipient).

    One row per (owner, key) for the well-known email keys defined in
    ``zerg.shared.email`` (AWS_SES_ACCESS_KEY_ID, FROM_EMAIL, etc.).
    Resolution order: DB first, env var fallback (self-hosted compatibility).
    """

    __tablename__ = "email_secrets"
    __table_args__ = (UniqueConstraint("owner_id", "key", name="uix_email_secret_owner_key"),)

    id = Column(Integer, primary_key=True, index=True)

    owner_id = Column(
        Integer,
        ForeignKey("users.id", ondelete="CASCADE"),
        nullable=False,
        index=True,
    )

    key = Column(String(255), nullable=False)  # e.g. "AWS_SES_ACCESS_KEY_ID"
    encrypted_value = Column(Text, nullable=False)  # Fernet AES-GCM
    description = Column(String(500), nullable=True)  # Optional hint for UI

    created_at = Column(DateTime, server_default=func.now(), nullable=False)
    updated_at = Column(DateTime, server_default=func.now(), onupdate=func.now(), nullable=False)

    owner = relationship("User", backref="email_secrets")
