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

import re
from functools import lru_cache
from html.parser import HTMLParser
from pathlib import Path

from zerg.config import AppMode

PRERENDER_DIR_NAME = "_prerender"
APP_SHELL_TITLE = "Longhouse"
_TITLE_RE = re.compile(r"<title>.*?</title>", re.DOTALL)
_MARKETING_META_RE = re.compile(r'[ \t]*<meta\s+(?:name|property)="(?:description|og:[\w:]+|twitter:[\w:]+)"[^>]*>\n?')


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


def app_shell_html(index_path: Path) -> bytes:
    """The SPA shell a Runtime Host serves: no marketing title or share tags.

    ``index.html`` is built once for both the public site and every Runtime
    Host, and carries the public site's title, description and OpenGraph
    tags. A private instance names itself plainly instead.
    """
    return _app_shell_cached(index_path.read_bytes())


@lru_cache(maxsize=4)
def _app_shell_cached(index_html: bytes) -> bytes:
    html = _TITLE_RE.sub(f"<title>{APP_SHELL_TITLE}</title>", index_html.decode("utf-8"), count=1)
    return _MARKETING_META_RE.sub("", html).encode("utf-8")
