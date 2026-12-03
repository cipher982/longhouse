"""Run a web-paint step script in headless Chromium through Playwright.

The step script (``web_paint_sampler.py`` with ``CONFIG`` prepended) was written for ``agent-browser run``, which
pre-imports a few page helpers. This file provides the same helpers over Playwright so the step runs where
agent-browser does not exist, such as the Linux proof host:

    uv run --no-project --with playwright==<pin> python web_paint_browser.py STEP.py

The browser comes from ``PLAYWRIGHT_BROWSERS_PATH`` (prove.py keeps one cached copy per Playwright version).
"""

from __future__ import annotations

import argparse
import time
from pathlib import Path
from typing import Any

from playwright.sync_api import sync_playwright


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("step", type=Path)
    args = parser.parse_args()

    with sync_playwright() as playwright:
        browser = playwright.chromium.launch()
        try:
            page = browser.new_page()
            session = page.context.new_cdp_session(page)

            def cdp(method: str, **params: Any) -> dict[str, Any]:
                if method == "Emulation.setDeviceMetricsOverride":
                    # Playwright screenshots at its own viewport and ignores a CDP override, so the size goes through it.
                    page.set_viewport_size({"width": params["width"], "height": params["height"]})
                return session.send(method, params)

            def js(expression: str) -> Any:
                # CDP evaluation, as agent-browser does: a statement list evaluates to its last value.
                reply = cdp(
                    "Runtime.evaluate",
                    expression=expression,
                    returnByValue=True,
                    awaitPromise=True,
                )
                if "exceptionDetails" in reply:
                    raise RuntimeError(f"page script failed: {reply['exceptionDetails'].get('text')}")
                return reply.get("result", {}).get("value")

            def wait_for_js(expression: str, timeout: float = 20) -> None:
                limit = time.monotonic() + timeout
                while not js(expression):
                    if time.monotonic() > limit:
                        raise TimeoutError(f"page condition not met in {timeout}s: {expression[:120]}")
                    time.sleep(0.1)

            helpers = {
                "cdp": cdp,
                "js": js,
                "wait_for_js": wait_for_js,
                "goto_url": lambda url: page.goto(url),
                "wait_for_load": lambda: page.wait_for_load_state("load"),
                "press_key": lambda key: page.keyboard.press(key),
                "capture_screenshot": lambda path: page.screenshot(path=path),
            }
            exec(
                compile(args.step.read_text(), str(args.step), "exec"),
                {"__name__": "__main__", **helpers},
            )  # noqa: S102
        finally:
            browser.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
