"""A Runtime Host keeps itself out of search engines.

robots.txt and sitemap.xml in web/public belong to the public site and list
longhouse.ai pages; a tenant or self-hosted instance must not serve them.
"""

import os

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from fastapi.testclient import TestClient

from zerg.main import app


def test_runtime_host_robots_disallows_everything_and_has_no_sitemap():
    client = TestClient(app)

    robots = client.get("/robots.txt")
    assert robots.status_code == 200
    assert robots.text == "User-agent: *\nDisallow: /\n"
    assert "Sitemap" not in robots.text
    assert robots.headers["x-robots-tag"] == "noindex, nofollow"

    assert client.get("/sitemap.xml").status_code == 404
    assert client.head("/robots.txt").status_code == 200
