"""Inputs common to the hosted image and the native release."""


def web_input(path: str) -> bool:
    """The web dist goes into the image and the native runtime archive. Keep public files regardless of suffix."""
    if path.startswith("web/src/"):
        # web/tsconfig.json excludes these from the production build.
        return not path.endswith((".test.ts", ".test.tsx"))
    return path.startswith(("web/public/", "video/src/", "video/scripts/", "web/scripts/prerender")) or path in {
        "web/index.html", "web/package.json", "web/vite.config.ts", "web/tsconfig.json", "web/tsconfig.base.json",
        "package.json", "e2e/package.json", "bun.lock",
    }
