from __future__ import annotations

from pathlib import Path


def install_hook_resolver(directory: Path, session_id: str | None, *, session_note: str | None = None) -> Path:
    """Supply only the engine reply to a hook in an isolated QA home.

    These checks exercise the shipped hook, inbox and provider. The real
    process lookup is covered by the antigravity/helm:steer terminal test.
    """
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    resolver = directory / "longhouse-engine"
    resolver.write_text(
        f"""#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path

if sys.argv[1:] != ["managed-channel", "antigravity"]:
    sys.exit(1)
parent = Path(f"/proc/{{os.getppid()}}/comm")
if parent.exists() and parent.read_text().strip() != "bash":
    sys.exit(1)
session = {session_id!r}
if not session or not json.load(sys.stdin).get("conversationId"):
    sys.exit(1)
print(json.dumps({{"sessionId": session, "sessionNote": {session_note!r}}}))
""",
        encoding="utf-8",
    )
    resolver.chmod(0o700)
    return directory
