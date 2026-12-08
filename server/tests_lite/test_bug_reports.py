import json
from uuid import uuid4

import pytest

from zerg.services.bug_reports import BugReportUpload
from zerg.services.bug_reports import _payload_sha256
from zerg.services.bug_reports import create_bug_report
from zerg.services.bug_reports import read_manifest
from zerg.services.bug_reports import read_report_file


def test_bug_report_is_atomically_published_and_owner_scoped(tmp_path, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_BUG_REPORT_ROOT", str(tmp_path / "reports"))
    bundle = create_bug_report(
        owner_id=7,
        description="The transcript went blank after reconnect.",
        context_json=json.dumps({"session_id": "session-1", "recent_actions": ["reconnect"]}),
        source_session_id="session-1",
        uploads=[BugReportUpload(filename="screen.png", mime_type="image/png", data=b"png-bytes")],
    )

    manifest = read_manifest(bundle.report_id, owner_id=7)
    assert manifest["report_id"] == bundle.report_id
    assert {entry["kind"] for entry in manifest["files"]} == {"description", "context", "image"}
    path, entry = read_report_file(bundle.report_id, owner_id=7, filename="image-0.png")
    assert path.read_bytes() == b"png-bytes"
    assert entry["byte_size"] == len(b"png-bytes")
    with pytest.raises(FileNotFoundError):
        read_manifest(bundle.report_id, owner_id=8)


def test_bug_report_reuses_client_report_id_after_replay(tmp_path, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_BUG_REPORT_ROOT", str(tmp_path / "reports"))
    client_report_id = str(uuid4())
    first = create_bug_report(
        owner_id=7,
        description="The first upload.",
        context_json="{}",
        source_session_id=None,
        uploads=[],
        client_report_id=client_report_id,
    )
    replay = create_bug_report(
        owner_id=7,
        description="The first upload.",
        context_json="{}",
        source_session_id=None,
        uploads=[],
        client_report_id=client_report_id,
    )

    assert replay == first


def test_bug_report_replays_manifest_from_legacy_digest(tmp_path, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_BUG_REPORT_ROOT", str(tmp_path / "reports"))
    client_report_id = str(uuid4())
    first = create_bug_report(
        owner_id=7,
        description="The first upload.",
        context_json="{}",
        source_session_id="session-1",
        uploads=[],
        client_report_id=client_report_id,
    )
    manifest_path = tmp_path / "reports" / client_report_id / "manifest.json"
    manifest = json.loads(manifest_path.read_text())
    manifest["payload_sha256"] = _payload_sha256(
        "The first upload.",
        b"{}",
        "session-1",
        [],
        include_source_session=False,
    )
    manifest_path.write_text(json.dumps(manifest))

    replay = create_bug_report(
        owner_id=7,
        description="The first upload.",
        context_json="{}",
        source_session_id="session-1",
        uploads=[],
        client_report_id=client_report_id,
    )

    assert replay == first


def test_bug_report_rejects_changed_or_cross_owner_replay(tmp_path, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_BUG_REPORT_ROOT", str(tmp_path / "reports"))
    client_report_id = str(uuid4())
    create_bug_report(
        owner_id=7,
        description="The first upload.",
        context_json="{}",
        source_session_id=None,
        uploads=[],
        client_report_id=client_report_id,
    )

    with pytest.raises(Exception, match="different evidence"):
        create_bug_report(
            owner_id=7,
            description="The edited upload.",
            context_json="{}",
            source_session_id=None,
            uploads=[],
            client_report_id=client_report_id,
        )
    with pytest.raises(Exception, match="different evidence"):
        create_bug_report(
            owner_id=7,
            description="The first upload.",
            context_json="{}",
            source_session_id="session-2",
            uploads=[],
            client_report_id=client_report_id,
        )
    with pytest.raises(Exception, match="could not be reused"):
        create_bug_report(
            owner_id=8,
            description="The first upload.",
            context_json="{}",
            source_session_id=None,
            uploads=[],
            client_report_id=client_report_id,
        )


def test_bug_report_rejects_unbounded_or_untrusted_images(tmp_path, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_BUG_REPORT_ROOT", str(tmp_path / "reports"))
    with pytest.raises(Exception, match="Unsupported report image type"):
        create_bug_report(
            owner_id=7,
            description="bad image",
            context_json="{}",
            source_session_id=None,
            uploads=[BugReportUpload(filename="x.svg", mime_type="image/svg+xml", data=b"<svg />")],
        )


def test_bug_report_files_are_served_with_media_safety_headers(tmp_path, monkeypatch):
    """A stored type off the raster allowlist downloads; every file gets the media CSP."""
    from types import SimpleNamespace

    from fastapi import FastAPI
    from fastapi.testclient import TestClient

    from zerg.dependencies.agents_auth import require_single_tenant
    from zerg.dependencies.agents_auth import verify_agents_caller
    from zerg.routers import bug_reports as route

    svg = tmp_path / "image-0.svg"
    svg.write_bytes(b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>")
    png = tmp_path / "image-1.png"
    png.write_bytes(b"\x89PNG bytes")
    stored = {"image-0.svg": (svg, {"mime_type": "image/svg+xml"}), "image-1.png": (png, {"mime_type": "image/png"})}
    monkeypatch.setattr(route, "read_report_file", lambda _report_id, *, owner_id, filename: stored[filename])
    app = FastAPI()
    app.include_router(route.agents_router)
    app.dependency_overrides[verify_agents_caller] = lambda: SimpleNamespace(owner_id=7)
    app.dependency_overrides[require_single_tenant] = lambda: None
    client = TestClient(app)
    prefix = [r.path for r in route.agents_router.routes if r.path.endswith("/files/{filename}")][0].split("{report_id}")[0]

    served_svg = client.get(f"{prefix}r1/files/image-0.svg")
    assert served_svg.status_code == 200
    assert served_svg.headers["content-type"] == "application/octet-stream"
    assert served_svg.headers["content-disposition"].startswith("attachment")
    assert served_svg.headers["content-security-policy"]

    served_png = client.get(f"{prefix}r1/files/image-1.png")
    assert served_png.headers["content-type"] == "image/png"
    assert served_png.headers["content-security-policy"]
    assert served_png.headers["x-content-type-options"] == "nosniff"
