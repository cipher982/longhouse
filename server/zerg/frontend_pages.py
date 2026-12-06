"""Prerendered HTML for the public site's marketing routes.

`web/scripts/prerender.mjs` writes `dist/_prerender/<route>/index.html` for every
page in the sitemap: the real page markup plus its own title, description,
canonical and OpenGraph tags, so crawlers and link unfurlers that do not run
JavaScript see content. The browser hydrates that DOM.

Only the public site gets them. The pages are rendered with the demo site's
config, so the markup matches what a demo-mode browser builds (and what
hydration expects); any other Runtime Host keeps serving the SPA shell.
"""

from __future__ import annotations

from functools import lru_cache
from html.parser import HTMLParser
from pathlib import Path

from zerg.config import AppMode

PRERENDER_DIR_NAME = "_prerender"


def frontend_assets(dist_dir: Path | None) -> list[str] | None:
    """Return the bundled entry scripts and styles without the runtime commit."""
    if dist_dir is None:
        return None
    index = dist_dir / "index.html"
    try:
        return list(_frontend_assets_cached(index.read_bytes())) or None
    except (OSError, UnicodeError):
        return None


@lru_cache(maxsize=8)
def _frontend_assets_cached(index_html: bytes) -> tuple[str, ...]:
    # Cache by content: two rebuilds can have identical size and timestamps.

    class Assets(HTMLParser):
        def __init__(self):
            super().__init__()
            self.paths: set[str] = set()

        def handle_starttag(self, tag, attrs):
            attrs = dict(attrs)
            path = attrs.get("src") if tag == "script" and attrs.get("type") == "module" else None
            if tag == "link" and attrs.get("rel") == "stylesheet":
                path = attrs.get("href")
            if path and path.startswith("/assets/"):
                self.paths.add(path)

    parser = Assets()
    parser.feed(index_html.decode("utf-8"))
    return tuple(sorted(parser.paths))


def prerendered_page(dist_dir: Path, path: str, *, app_mode: AppMode) -> Path | None:
    """The prerendered HTML file for a request path, or None to serve the shell."""
    if app_mode is not AppMode.DEMO:
        return None
    root = dist_dir / PRERENDER_DIR_NAME
    route = path.strip("/")
    try:
        page = (root / route / "index.html").resolve()
        if page.is_relative_to(root.resolve()) and page.is_file():
            return page
    except (ValueError, OSError):
        pass
    return None
