"""The landing page's third-party origins must survive the CSP.

The policy shipped without them once and silently broke the live demo,
analytics, and web fonts on longhouse.ai for three weeks.
"""

import re
from pathlib import Path

from fastapi import FastAPI
from fastapi.responses import PlainTextResponse
from fastapi.testclient import TestClient

from zerg.frontend_pages import app_shell_html
from zerg.middleware.security_headers import SecurityHeadersMiddleware
from zerg.middleware.security_headers import build_csp

_LIVE_DEMO = {"https://freetype-phase1.drose-agents.workers.dev", "wss://freetype-phase1.drose-agents.workers.dev"}


def _directive(csp: str, name: str) -> list[str]:
    for part in csp.split("; "):
        tokens = part.split()
        if tokens and tokens[0] == name:
            return tokens[1:]
    raise AssertionError(f"{name} missing from {csp!r}")


def test_live_demo_sandbox_is_reachable():
    connect = _directive(build_csp(live_demo=True), "connect-src")
    # Its session API is https and its terminal is a WebSocket; an https host
    # source does not match a wss URL, so each scheme is named.
    assert "https://freetype-phase1.drose-agents.workers.dev" in connect
    assert "wss://freetype-phase1.drose-agents.workers.dev" in connect


def test_page_can_open_sockets_only_to_its_own_origin_and_named_hosts():
    connect = _directive(build_csp(analytics_script_src="https://analytics.drose.io/script.js", live_demo=True), "connect-src")
    assert connect == [
        "'self'",
        "https://accounts.google.com/gsi/",
        "https://freetype-phase1.drose-agents.workers.dev",
        "wss://freetype-phase1.drose-agents.workers.dev",
        "https://analytics.drose.io",
    ]
    # A bare scheme would let the page open a socket to any host.
    assert not {"ws:", "wss:", "http:", "https:", "*"} & set(connect)


def test_web_fonts_load():
    csp = build_csp()
    assert {"https://fonts.googleapis.com", "https://api.fontshare.com"} <= set(_directive(csp, "style-src"))
    assert {"https://fonts.gstatic.com", "https://cdn.fontshare.com"} <= set(_directive(csp, "font-src"))


def test_configured_analytics_origin_can_load_and_beacon():
    csp = build_csp(analytics_script_src="https://analytics.drose.io/script.js")
    assert "https://analytics.drose.io" in _directive(csp, "script-src")
    assert "https://analytics.drose.io" in _directive(csp, "connect-src")


def test_no_analytics_configured_allows_no_analytics_host():
    csp = build_csp()
    assert _directive(csp, "script-src") == ["'self'", "https://accounts.google.com/gsi/client"]


def test_malformed_analytics_source_is_ignored():
    csp = build_csp(analytics_script_src="javascript:alert(1)")
    assert _directive(csp, "script-src") == ["'self'", "https://accounts.google.com/gsi/client"]


def _app(**middleware) -> TestClient:
    app = FastAPI()

    @app.get("/{path:path}")
    async def anything(path: str):
        return PlainTextResponse("ok")

    app.add_middleware(SecurityHeadersMiddleware, **middleware)
    return TestClient(app)


def test_runtime_host_allows_the_live_demo_only_on_the_landing_page():
    client = _app(live_demo_paths=frozenset({"/landing"}), noindex=True)
    for path in ("/timeline", "/", "/api/agents/sessions", "/sessions/x"):
        connect = set(_directive(client.get(path).headers["content-security-policy"], "connect-src"))
        assert not connect & _LIVE_DEMO, path
    for path in ("/landing", "/landing/"):
        connect = set(_directive(client.get(path).headers["content-security-policy"], "connect-src"))
        assert _LIVE_DEMO <= connect, path


def test_public_demo_site_allows_the_live_demo_everywhere_and_is_indexable():
    client = _app(live_demo_paths=None, noindex=False)
    response = client.get("/blog")
    assert _LIVE_DEMO <= set(_directive(response.headers["content-security-policy"], "connect-src"))
    assert "x-robots-tag" not in response.headers


def test_runtime_host_pages_are_noindex():
    response = _app(live_demo_paths=frozenset({"/landing"}), noindex=True).get("/timeline")
    assert response.headers["x-robots-tag"] == "noindex, nofollow"


def test_runtime_host_shell_drops_the_public_sites_marketing_tags(tmp_path):
    index = Path(__file__).resolve().parents[2] / "web" / "index.html"
    # Read the marketing title from the page so copy changes do not break this.
    match = re.search(r"<title>(.*?)</title>", index.read_text(), re.S)
    assert match is not None
    marketing_title = match.group(1)
    assert marketing_title != "Longhouse"
    shell = app_shell_html(index).decode()
    assert "<title>Longhouse</title>" in shell
    assert marketing_title not in shell
    assert 'name="description"' not in shell
    assert "og:" not in shell and "twitter:" not in shell
    # Everything the app needs survives.
    assert 'id="react-root"' in shell
    assert 'name="longhouse-build-commit"' in shell
    assert 'rel="icon"' in shell
