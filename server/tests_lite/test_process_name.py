from __future__ import annotations

import subprocess
import sys

import pytest


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="prctl is Linux only")
def test_process_name_changes_comm_but_not_cmdline():
    code = (
        "from zerg.utils.process_name import set_process_name; "
        "assert set_process_name('lh-catalogd'); "
        "print(open('/proc/self/comm').read().strip()); "
        "print(open('/proc/self/cmdline').read().split(chr(0))[0])"
    )
    out = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, check=True).stdout.split()
    assert out[0] == "lh-catalogd"
    assert "python" in out[1]
