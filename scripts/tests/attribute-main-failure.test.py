#!/usr/bin/env python3
"""attribute_main_failure.py picks the oldest red run since the last green one and names the shipping session."""

import importlib.util
import sys
from pathlib import Path

spec = importlib.util.spec_from_file_location("amf", Path(__file__).resolve().parents[1] / "ci/attribute_main_failure.py")
amf = importlib.util.module_from_spec(spec)
spec.loader.exec_module(amf)

runs = [
    {"id": 5, "run_number": 5, "conclusion": None, "head_sha": "e" * 40},
    {"id": 4, "run_number": 4, "conclusion": "cancelled", "head_sha": "d" * 40},
    {"id": 3, "run_number": 3, "conclusion": "failure", "head_sha": "c" * 40},
    {"id": 2, "run_number": 2, "conclusion": "success", "head_sha": "b" * 40},
    {"id": 1, "run_number": 1, "conclusion": "success", "head_sha": "a" * 40},
]
streak, green = amf.red_streak(runs, 5)
assert [r["id"] for r in streak] == [3, 5] and green == "b" * 40, (streak, green)


def fetch(url: str) -> dict:
    if url.endswith("/runs/5"):
        return {"workflow_id": 9, "head_sha": "e" * 40, "html_url": "u5"}
    if "/workflows/9/runs" in url:
        return {"workflow_runs": runs}
    if url.endswith("/runs/5/jobs?per_page=100"):
        return {"jobs": [{"name": "Validate", "conclusion": "failure"}]}
    if "/compare/" in url:
        return {"commits": [{"sha": "c" * 40, "commit": {"message": "break it\n", "author": {"name": "Dev"}}}]}
    if "/matching-refs/" in url:
        return [{"ref": "refs/ship/" + "c" * 40 + "/sess-1/10/20"}]
    raise AssertionError(url)


text, sha = amf.build(fetch, "https://api", "o/r", 5)
assert sha == "c" * 40 and "sess-1" in text and "Validate" in text and "break it" in text, text
print("attribute-main-failure test passed.")
sys.exit(0)
