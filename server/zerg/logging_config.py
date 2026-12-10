"""Application logging configuration.

Structured formatter, noise suppression, and root logger setup.
Extracted from main.py to keep the app factory focused.
"""

import json
import logging
import os
import sys
from datetime import UTC
from datetime import datetime

from zerg.request_context import ambient_log_fields

# One field never grows past this many characters in a JSON line, so a runaway
# value cannot make a line unreadable. Ids and paths are far below it; a cut
# field is named in the line's "truncated" list.
MAX_FIELD_CHARS = 4096

LOG_FORMAT_ENV = "LONGHOUSE_LOG_FORMAT"

_JSON_RESERVED = ("ts", "level", "logger", "msg", "exc", "truncated")


class StructuredFormatter(logging.Formatter):
    """Formatter that renders structured fields for grep-able telemetry logs.

    For logs with 'extra' dict, formats as:
        2025-12-15T03:19:33.123Z INFO [LONGHOUSE] Starting session session_id=abc123
    """

    BUILTIN_ATTRS = frozenset(
        {
            "name",
            "msg",
            "args",
            "created",
            "filename",
            "funcName",
            "levelname",
            "levelno",
            "lineno",
            "module",
            "msecs",
            "message",
            "pathname",
            "process",
            "processName",
            "relativeCreated",
            "thread",
            "threadName",
            "exc_info",
            "exc_text",
            "stack_info",
            "taskName",
            "asctime",
            "color_message",
            "event",
            "tag",
        }
    )

    def format(self, record):
        timestamp = datetime.fromtimestamp(record.created, tz=UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z")
        level = f"{record.levelname:7}"

        tag = getattr(record, "tag", None)
        component = str(tag or record.name or "root").upper()
        prefix = f"{level} [{component}]"

        parts = [timestamp, prefix, record.getMessage()]

        extra_fields = []
        event = getattr(record, "event", None)
        if event:
            extra_fields.append(f"event={event}")
        for key, value in record.__dict__.items():
            if key not in self.BUILTIN_ATTRS and key not in ("tenant", "build_commit", "runtime_epoch") and not key.startswith("_"):
                value_str = str(value)
                if len(value_str) > 240:
                    value_str = value_str[:237] + "..."
                extra_fields.append(f"{key}={value_str}")

        if extra_fields:
            parts.append(" ".join(extra_fields))

        output = " ".join(parts)

        if record.exc_info and record.exc_info[1] is not None:
            output += "\n" + self.formatException(record.exc_info)

        return output


class RequestContextFilter(logging.Filter):
    """Stamp request_id, tenant, build_commit and runtime_epoch on every record.

    A value the caller passed in ``extra`` wins: catalogd's writer thread, for
    one, logs on behalf of a request that is not its own thread's context.
    """

    def filter(self, record: logging.LogRecord) -> bool:
        for key, value in ambient_log_fields().items():
            if not hasattr(record, key):
                setattr(record, key, value)
        return True


def _cap(value: object, truncated: list[str], key: str) -> object:
    if isinstance(value, str):
        if len(value) > MAX_FIELD_CHARS:
            truncated.append(key)
            return value[:MAX_FIELD_CHARS]
        return value
    if value is None or isinstance(value, bool | int | float):
        return value
    try:
        encoded = json.dumps(value, default=str, ensure_ascii=False)
    except (TypeError, ValueError):
        encoded = str(value)
    if len(encoded) > MAX_FIELD_CHARS:
        truncated.append(key)
        return encoded[:MAX_FIELD_CHARS]
    return value


class JsonFormatter(logging.Formatter):
    """One JSON object per line: ts, level, logger, msg, extras as real fields, exc."""

    def format(self, record: logging.LogRecord) -> str:
        truncated: list[str] = []
        doc: dict[str, object] = {
            "ts": datetime.fromtimestamp(record.created, tz=UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z"),
            "level": record.levelname,
            "logger": record.name,
            "msg": _cap(record.getMessage(), truncated, "msg"),
        }
        for key, value in record.__dict__.items():
            if key in StructuredFormatter.BUILTIN_ATTRS and key not in ("event", "tag"):
                continue
            if key.startswith("_"):
                continue
            doc["x_" + key if key in _JSON_RESERVED else key] = _cap(value, truncated, key)
        if record.exc_info and record.exc_info[1] is not None:
            doc["exc"] = _cap(self.formatException(record.exc_info), truncated, "exc")
        if truncated:
            doc["truncated"] = truncated
        try:
            return json.dumps(doc, default=str, ensure_ascii=False, separators=(",", ":"))
        except (TypeError, ValueError):
            return json.dumps({k: str(v) for k, v in doc.items()}, ensure_ascii=False, separators=(",", ":"))


def resolve_log_format(stream: object = None) -> str:
    """``LONGHOUSE_LOG_FORMAT=json|text``; unset means json unless stdout is a TTY."""

    explicit = os.getenv(LOG_FORMAT_ENV, "").strip().lower()
    if explicit in ("json", "text"):
        return explicit
    isatty = getattr(stream if stream is not None else sys.stdout, "isatty", None)
    try:
        return "text" if callable(isatty) and isatty() else "json"
    except ValueError:
        return "json"


NOISY_MODULES = (
    # Internal chatty modules
    "zerg.routers.websocket",
    "zerg.websocket.manager",
    "zerg.events.event_bus",
    # Third-party libraries
    "openai",
    "openai._base_client",
    "openai._utils",
    "stainless",
    "stainless._base_client",
    "httpx",
    "httpcore",
)


def configure_logging(log_level_name: str) -> None:
    """Set up structured logging with noise suppression."""
    try:
        log_level = getattr(logging, log_level_name.upper())
    except AttributeError:
        log_level = logging.INFO

    root_logger = logging.getLogger()
    root_logger.setLevel(log_level)

    for handler in root_logger.handlers[:]:
        root_logger.removeHandler(handler)

    handler = logging.StreamHandler()
    handler.setFormatter(JsonFormatter() if resolve_log_format() == "json" else StructuredFormatter())
    handler.addFilter(RequestContextFilter())
    root_logger.addHandler(handler)

    for noisy_mod in NOISY_MODULES:
        logging.getLogger(noisy_mod).setLevel(logging.WARNING)

    # SSE and uvicorn noise. uvicorn.access stays pinned: it logs every
    # presence/heartbeat poll, which is why request logging was off at all.
    # zerg.middleware.access_log carries the audit trail instead, with the
    # poll paths filtered out — keep that logger at the root level.
    logging.getLogger("sse_starlette").setLevel(logging.WARNING)
    logging.getLogger("uvicorn.access").setLevel(logging.WARNING)
