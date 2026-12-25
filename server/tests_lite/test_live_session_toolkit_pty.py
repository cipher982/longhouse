from __future__ import annotations

import os
import signal
import time
from pathlib import Path

from zerg.qa.live_session_toolkit import PtyProcess


def test_pty_reader_drains_and_bounds_output_while_waiter_polls_marker(tmp_path: Path) -> None:
    marker = tmp_path / "provider-finished"
    release = tmp_path / "provider-release"
    binary = tmp_path / "fake-provider"
    recording = tmp_path / "terminal.tty"
    payload_bytes = 256 * 1024
    binary.write_text(
        "#!/usr/bin/env python3\n"
        "import os, pathlib, sys, time\n"
        "for byte in (b'a', b'z'):\n"
        "    remaining = 128 * 1024\n"
        "    chunk = byte * 65536\n"
        "    while remaining:\n"
        "        written = os.write(1, chunk[:remaining])\n"
        "        remaining -= written\n"
        "pathlib.Path(sys.argv[1]).write_text('complete', encoding='utf-8')\n"
        "while not pathlib.Path(sys.argv[2]).exists():\n"
        "    time.sleep(0.01)\n",
        encoding="utf-8",
    )
    binary.chmod(0o755)
    process = PtyProcess(
        [str(binary), str(marker), str(release)],
        cwd=tmp_path,
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(tmp_path), "TERM": "xterm-256color"},
        recording=recording,
    )
    try:
        deadline = time.monotonic() + 5.0
        while not marker.exists() and time.monotonic() < deadline:
            time.sleep(0.05)
        assert marker.exists(), "provider blocked writing its PTY before publishing the marker"

        deadline = time.monotonic() + 3.0
        while process.dropped_output_bytes < payload_bytes - 64 * 1024 and time.monotonic() < deadline:
            time.sleep(0.01)
        dropped = process.dropped_output_bytes
        buffered = process.drain()
        assert len(buffered) <= 64 * 1024
        assert buffered == b"z" * (64 * 1024)
        assert dropped == payload_bytes - len(buffered)

        release.write_text("release", encoding="utf-8")
        assert process.wait(timeout=2.0) == 0
    finally:
        release.write_text("release", encoding="utf-8")
        if process.process.poll() is None:
            process.kill_group(signal.SIGKILL)
            process.process.wait(timeout=2.0)
        process.close()

    assert recording.stat().st_size >= payload_bytes
