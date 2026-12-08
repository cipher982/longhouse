"""The Python Claude parser renders the Machine Agent's skipped-record stand-in like the engine does."""

import json
import uuid
from pathlib import Path

from zerg.services.shipper.parser import parse_session_file
from zerg.services.shipper.parser import parse_session_file_full

SESSION = "019c638d-0000-0000-0000-0000000000c3"
# The engine's text for a 3 MiB record (pipeline/parser.rs,
# the_skipped_record_stand_in_is_one_notice_for_every_provider).
NOTICE = "A transcript record too large to sync (3.0 MiB) was skipped. The rest of this session synced normally."


def _transcript(tmp_path: Path) -> tuple[Path, int, int]:
    before = json.dumps(
        {"type": "user", "uuid": "u-1", "timestamp": "2026-12-07T10:00:00Z", "message": {"role": "user", "content": "first"}},
        separators=(",", ":"),
    )
    # The stand-in: a notice line, then lines of spaces filling the skipped range.
    stand_in = '{"type":"longhouse_skipped_record","reason":"record_too_large","skipped_bytes":3145728}\n' + " " * 4000 + "\n"
    after = json.dumps(
        {"type": "user", "uuid": "u-2", "timestamp": "2026-12-07T10:00:05Z", "message": {"role": "user", "content": "second"}},
        separators=(",", ":"),
    )
    body = before + "\n" + stand_in + after + "\n"
    path = tmp_path / f"{SESSION}.jsonl"
    path.write_text(body, encoding="utf-8")
    return path, len(before) + 1, len(body.encode())


def test_the_skipped_record_stand_in_parses_to_the_engine_notice(tmp_path):
    path, notice_offset, length = _transcript(tmp_path)
    streamed = list(parse_session_file(path))
    full, last_good, _meta = parse_session_file_full(path)

    for events in (streamed, full):
        assert [e.content_text for e in events] == ["first", NOTICE, "second"]
        notice = events[1]
        assert notice.role == "system"
        assert notice.raw_type == "longhouse_skipped_record"
        assert notice.source_offset == notice_offset
        # Same identity the engine mints, so both renders agree on the row.
        assert notice.uuid == str(uuid.uuid5(uuid.NAMESPACE_URL, f"longhouse:skipped-record:{SESSION}:{notice_offset}"))
        # It carries the clock of the record before it.
        assert notice.timestamp.isoformat() == "2026-12-07T10:00:00+00:00"
    assert last_good == length
