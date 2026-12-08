"""Give long-running Longhouse processes a recognizable kernel process name.

Every Longhouse daemon is a ``python`` process, so host tools that match on the
kernel's 15-character ``comm`` cannot tell a Runtime Host's server or catalog
from any other Python job. cube's earlyoom (``--ignore`` matches ``comm``) kills
the largest process when host memory runs low; with these names it can leave
hosted tenants alone (they are capped by their own container memory limit) and
pick the runaway job instead. Only ``comm`` changes; ``/proc/<pid>/cmdline``,
``ps -o args`` and ``pgrep -f`` still show the real command line.
"""

from __future__ import annotations

import ctypes
import sys

PR_SET_NAME = 15


def set_process_name(name: str) -> bool:
    """Set this process's kernel name (Linux only, at most 15 bytes). Never raises."""
    if not sys.platform.startswith("linux"):
        return False
    try:
        libc = ctypes.CDLL(None, use_errno=True)
        return libc.prctl(PR_SET_NAME, name.encode()[:15], 0, 0, 0) == 0
    except Exception:  # noqa: BLE001 - a cosmetic name must never stop a daemon
        return False
