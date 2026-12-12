"""Shared constants for the Rust longhouse-searchd wire contract."""

from __future__ import annotations

import hashlib

SCHEMA_GENERATION = "searchd-v7-narrow-time-keyed"
SCHEMA_VERSION = 1
MIN_SQLITE_VERSION = (3, 43, 0)
_OBJECT_SET_DOMAIN = b"longhouse-search-object-set-v1\x00"


def object_set_hash(object_ids: list[str]) -> str:
    """Stable hash of the sorted render object ids published for one generation."""

    return hashlib.sha256(_OBJECT_SET_DOMAIN + "".join(sorted(object_ids)).encode("ascii")).hexdigest()
