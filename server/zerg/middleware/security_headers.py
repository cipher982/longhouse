"""Response security headers.

The runtime serves the SPA and the API from one origin, and that origin holds
the ``longhouse_session`` cookie. Nothing else in the stack sets these, so
this middleware is the only Content-Security-Policy the browser ever sees.

The policy is deliberately narrow rather than exhaustive: ``frame-ancestors``
is what stops a permission-gate approval being clickjacked, and ``script-src``
is what stops an injected tag from reaching an attacker's host. The SPA build
inlines its own styles, so ``style-src`` keeps ``unsafe-inline``.
"""

from urllib.parse import urlsplit

from starlette.types import ASGIApp
from starlette.types import Message
from starlette.types import Receive
from starlette.types import Scope
from starlette.types import Send

from zerg.auth.hosted import cookie_secure_for_scheme

# Third-party origins the SPA really loads. Each one is here because the page
# visibly breaks without it (verified 2026-09-16 on longhouse.ai, where this
# list had been missing since the policy landed):
#   - web fonts: web/index.html links Google Fonts and Fontshare stylesheets
#   - the landing live demo sandbox: web/src/features/marketing/hero-demo/liveDemoConfig.ts,
#     allowed only on documents that render the landing page (see live_demo_paths)
_FONT_STYLE_ORIGINS = ("https://fonts.googleapis.com", "https://api.fontshare.com")
_FONT_FILE_ORIGINS = ("https://fonts.gstatic.com", "https://cdn.fontshare.com")
_LIVE_DEMO_HOST = "freetype-phase1.drose-agents.workers.dev"


def _origin(url: str | None) -> str | None:
    if not url:
        return None
    parts = urlsplit(url)
    if parts.scheme not in {"http", "https"} or not parts.netloc:
        return None
    return f"{parts.scheme}://{parts.netloc}"


def build_csp(*, analytics_script_src: str | None = None, live_demo: bool = False) -> str:
    """The Content-Security-Policy for one response.

    The analytics origin comes from the configured Umami script (script tag
    plus its beacon), so a deployment without analytics allows no extra host.
    The live demo sandbox is allowed only where the landing page renders.
    """
    analytics = _origin(analytics_script_src)
    analytics_hosts = (analytics,) if analytics else ()
    live_demo_hosts = (f"https://{_LIVE_DEMO_HOST}", f"wss://{_LIVE_DEMO_HOST}") if live_demo else ()
    return "; ".join(
        (
            "default-src 'self'",
            " ".join(("script-src 'self' https://accounts.google.com/gsi/client", *analytics_hosts)),
            " ".join(("style-src 'self' 'unsafe-inline'", *_FONT_STYLE_ORIGINS)),
            "img-src 'self' data: blob:",
            " ".join(("font-src 'self' data:", *_FONT_FILE_ORIGINS)),
            # 'self' covers the page's own ws: and wss: URLs (CSP3 "'self'"
            # matching; Safari since 16, Chrome and Firefox since 2018), so no
            # bare scheme is listed: a page could otherwise open a socket to
            # any host. A host source only matches wss: when written as wss:,
            # so the live demo names both of its schemes.
            " ".join(
                (
                    "connect-src 'self' https://accounts.google.com/gsi/",
                    *live_demo_hosts,
                    *analytics_hosts,
                )
            ),
            "frame-src 'self' blob: https://accounts.google.com/gsi/",
            "media-src 'self' blob:",
            "object-src 'none'",
            "base-uri 'self'",
            "form-action 'self'",
            "frame-ancestors 'none'",
        )
    )


class SecurityHeadersMiddleware:
    """Attach security headers to every response.

    Pure ASGI so it can sit outside the routing tree and still cover static
    files, the SPA catch-all, and error responses raised before routing.
    """

    def __init__(
        self,
        app: ASGIApp,
        *,
        hsts: bool = True,
        analytics_script_src: str | None = None,
        live_demo_paths: frozenset[str] | None = frozenset(),
        noindex: bool = False,
    ) -> None:
        """``live_demo_paths`` lists the document paths that render the landing
        page (None means every path, for the public demo site). ``noindex``
        keeps a Runtime Host's pages out of search engines."""
        self.app = app
        self.hsts = hsts
        self.live_demo_paths = live_demo_paths
        self.noindex = noindex
        self.csp = build_csp(analytics_script_src=analytics_script_src, live_demo=live_demo_paths is None).encode("latin-1")
        self.live_demo_csp = build_csp(analytics_script_src=analytics_script_src, live_demo=True).encode("latin-1")

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http":
            await self.app(scope, receive, send)
            return

        path = scope.get("path") or "/"
        live_demo = self.live_demo_paths is None or (path.rstrip("/") or "/") in self.live_demo_paths
        csp = self.live_demo_csp if live_demo else self.csp

        async def send_with_headers(message: Message) -> None:
            if message["type"] == "http.response.start":
                headers = message.setdefault("headers", [])
                present = {name.lower() for name, _ in headers}

                def add(name: bytes, value: bytes) -> None:
                    if name not in present:
                        headers.append((name, value))

                add(b"content-security-policy", csp)
                if self.noindex:
                    add(b"x-robots-tag", b"noindex, nofollow")
                add(b"x-content-type-options", b"nosniff")
                add(b"x-frame-options", b"DENY")
                add(b"referrer-policy", b"strict-origin-when-cross-origin")
                # Same test as the Secure cookie flag: https as the proxy reports
                # it, or a hosted tenant (https-only) whose proxy hop the ASGI
                # scope cannot see through. Caddy adds no HSTS of its own.
                if self.hsts and cookie_secure_for_scheme(scope.get("scheme")):
                    add(b"strict-transport-security", b"max-age=31536000; includeSubDomains")
            await send(message)

        await self.app(scope, receive, send_with_headers)
