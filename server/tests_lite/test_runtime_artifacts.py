from __future__ import annotations

import hashlib
import os
import plistlib
import stat
import zipfile
from pathlib import Path

import pytest
from cryptography.fernet import Fernet

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())

from zerg.services import runtime_artifacts


def test_desktop_app_canonical_bundle_path_is_system_applications():
    assert runtime_artifacts.desktop_app_canonical_bundle_path() == Path("/Applications/Longhouse.app")


def test_extract_app_bundle_archive_preserves_member_modes_under_restrictive_umask(tmp_path: Path):
    source_app = tmp_path / "Longhouse.app"
    executable = source_app / "Contents" / "MacOS" / "Longhouse"
    info_plist = source_app / "Contents" / "Info.plist"
    executable.parent.mkdir(parents=True)
    executable.write_text("app")
    executable.chmod(0o755)
    info_plist.write_bytes(plistlib.dumps({"CFBundleExecutable": "Longhouse"}))
    info_plist.chmod(0o644)

    archive_path = tmp_path / "Longhouse.zip"
    with zipfile.ZipFile(archive_path, "w") as archive:
        for source_path in (executable, info_plist):
            member = zipfile.ZipInfo(source_path.relative_to(tmp_path).as_posix())
            member.create_system = 3
            # A setuid bit from the archive must not survive installation.
            extra = stat.S_ISUID if source_path == executable else 0
            member.external_attr = (stat.S_IMODE(source_path.stat().st_mode) | extra) << 16
            archive.writestr(member, source_path.read_bytes())

    destination = tmp_path / "installed" / "Longhouse.app"
    previous_umask = os.umask(0o077)
    try:
        runtime_artifacts._extract_app_bundle_archive(archive_path, destination)
    finally:
        os.umask(previous_umask)

    extracted_executable = destination / "Contents" / "MacOS" / "Longhouse"
    extracted_info_plist = destination / "Contents" / "Info.plist"
    assert os.access(extracted_executable, os.X_OK)
    assert stat.S_IMODE(extracted_executable.stat().st_mode) == 0o755
    assert os.access(extracted_info_plist, os.R_OK)


def test_ensure_runtime_binary_uses_existing_engine_on_path(monkeypatch, tmp_path: Path):
    home = tmp_path / "home"
    home.mkdir()
    existing = tmp_path / "existing" / "longhouse-engine"
    existing.parent.mkdir(parents=True, exist_ok=True)
    existing.write_text("engine")
    existing.chmod(0o755)

    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(runtime_artifacts, "_local_bin_dir", lambda: home / ".local" / "bin")
    monkeypatch.setattr(runtime_artifacts.shutil, "which", lambda name: str(existing) if name == "longhouse-engine" else None)

    result = runtime_artifacts.ensure_runtime_binary(runtime_artifacts.RuntimeComponent.ENGINE)

    assert result.path == str(existing)
    assert result.launch_path == str(existing)
    assert result.installed_now is False
    assert result.source == "path"


def test_ensure_runtime_binary_copies_window_host_from_local_override(monkeypatch, tmp_path: Path):
    home = tmp_path / "home"
    home.mkdir()
    source = tmp_path / "build" / "longhouse-desktop-window"
    source.parent.mkdir(parents=True, exist_ok=True)
    source.write_text("window")
    source.chmod(0o755)

    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(runtime_artifacts, "_local_bin_dir", lambda: home / ".local" / "bin")

    result = runtime_artifacts.ensure_runtime_binary(
        runtime_artifacts.RuntimeComponent.DESKTOP_WINDOW,
        source_override=str(source),
    )

    destination = home / ".local" / "bin" / "longhouse-desktop-window"
    assert destination.exists()
    assert destination.read_text() == "window"
    assert result.path == str(destination)
    assert result.launch_path == str(destination)
    assert result.installed_now is True


def test_copy_local_binary_replaces_existing_binary_atomically(tmp_path: Path):
    source = tmp_path / "source-engine"
    destination = tmp_path / "bin" / "longhouse-engine"
    destination.parent.mkdir()
    source.write_text("new")
    source.chmod(0o644)
    destination.write_text("old")
    destination.chmod(0o755)

    runtime_artifacts._copy_local_binary(source, destination)

    assert destination.read_text() == "new"
    assert os.access(destination, os.X_OK)
    assert not list(destination.parent.glob(".longhouse-engine.*.installing"))


def test_ensure_runtime_artifact_copies_app_bundle_from_local_override(monkeypatch, tmp_path: Path):
    home = tmp_path / "home"
    home.mkdir()
    source_app = tmp_path / "build" / "Longhouse.app"
    executable = source_app / "Contents" / "MacOS" / "Longhouse"
    executable.parent.mkdir(parents=True, exist_ok=True)
    executable.write_text("app")
    executable.chmod(0o755)

    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(runtime_artifacts, "_local_applications_dir", lambda: home / "Applications")

    result = runtime_artifacts.ensure_runtime_artifact(
        runtime_artifacts.RuntimeComponent.DESKTOP_APP,
        source_override=str(source_app),
    )

    destination = home / "Applications" / "Longhouse.app"
    assert destination.exists()
    assert (destination / "Contents" / "MacOS" / "Longhouse").read_text() == "app"
    assert result.path == str(destination)
    assert result.launch_path == str(destination / "Contents" / "MacOS" / "Longhouse")
    assert result.installed_now is True
    assert result.kind == runtime_artifacts.RuntimeArtifactKind.APP_BUNDLE


def test_ensure_runtime_artifact_replaces_disposable_smoke_app_bundle(monkeypatch, tmp_path: Path):
    home = tmp_path / "home"
    home.mkdir()
    existing_app = home / "Applications" / "Longhouse.app"
    existing_executable = existing_app / "Contents" / "MacOS" / "Longhouse"
    existing_executable.parent.mkdir(parents=True, exist_ok=True)
    existing_executable.write_text("old-app")
    existing_executable.chmod(0o755)
    (existing_app / "Contents" / "Info.plist").write_bytes(
        b"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>ai.longhouse.app</string>
<key>CFBundleShortVersionString</key><string>0.0.0-smoke</string>
<key>CFBundleVersion</key><string>0.0.0-smoke</string>
</dict></plist>"""
    )

    downloads: list[tuple[runtime_artifacts.RuntimeComponent, str, Path]] = []

    def fake_install_remote(component: runtime_artifacts.RuntimeComponent, url: str, destination_path: Path) -> None:
        downloads.append((component, url, destination_path))
        executable = destination_path / "Contents" / "MacOS" / "Longhouse"
        executable.parent.mkdir(parents=True, exist_ok=True)
        executable.write_text("fresh-app")
        executable.chmod(0o755)

    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(runtime_artifacts, "_local_applications_dir", lambda: home / "Applications")
    monkeypatch.setattr(runtime_artifacts, "_install_artifact_from_remote_source", fake_install_remote)
    monkeypatch.setattr(runtime_artifacts, "_platform_target", lambda: "darwin-arm64")
    monkeypatch.setattr(runtime_artifacts.metadata, "version", lambda package: "0.1.9")

    result = runtime_artifacts.ensure_runtime_artifact(runtime_artifacts.RuntimeComponent.DESKTOP_APP)

    expected_path = home / "Applications" / "Longhouse.app"
    assert result.path == str(expected_path)
    assert result.installed_now is True
    assert (expected_path / "Contents" / "MacOS" / "Longhouse").read_text() == "fresh-app"
    assert downloads == [
        (
            runtime_artifacts.RuntimeComponent.DESKTOP_APP,
            "https://github.com/cipher982/longhouse/releases/download/v0.1.9/Longhouse-macos-arm64.zip",
            expected_path,
        )
    ]


def test_ensure_runtime_artifact_reuses_non_disposable_app_bundle(monkeypatch, tmp_path: Path):
    home = tmp_path / "home"
    home.mkdir()
    existing_app = home / "Applications" / "Longhouse.app"
    existing_executable = existing_app / "Contents" / "MacOS" / "Longhouse"
    existing_executable.parent.mkdir(parents=True, exist_ok=True)
    existing_executable.write_text("stable-app")
    existing_executable.chmod(0o755)
    (existing_app / "Contents" / "Info.plist").write_bytes(
        b"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>ai.longhouse.app</string>
<key>CFBundleShortVersionString</key><string>0.1.8</string>
<key>CFBundleVersion</key><string>0.1.8</string>
</dict></plist>"""
    )

    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(runtime_artifacts, "_local_applications_dir", lambda: home / "Applications")

    result = runtime_artifacts.ensure_runtime_artifact(runtime_artifacts.RuntimeComponent.DESKTOP_APP)

    assert result.path == str(existing_app)
    assert result.launch_path == str(existing_executable)
    assert result.installed_now is False
    assert result.source == "local-runtime-app"


def test_ensure_runtime_binary_uses_release_url_when_override_missing(monkeypatch, tmp_path: Path):
    home = tmp_path / "home"
    home.mkdir()

    downloads: list[tuple[runtime_artifacts.RuntimeComponent, str, Path]] = []

    def fake_install_remote(component: runtime_artifacts.RuntimeComponent, url: str, destination_path: Path) -> None:
        downloads.append((component, url, destination_path))
        destination_path.parent.mkdir(parents=True, exist_ok=True)
        destination_path.write_text("binary")
        destination_path.chmod(0o755)

    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(runtime_artifacts, "_local_bin_dir", lambda: home / ".local" / "bin")
    monkeypatch.setattr(runtime_artifacts, "_install_artifact_from_remote_source", fake_install_remote)
    monkeypatch.setattr(runtime_artifacts, "_platform_target", lambda: "linux-x64")
    monkeypatch.setattr(runtime_artifacts.metadata, "version", lambda package: "0.1.9")
    monkeypatch.setattr(runtime_artifacts.shutil, "which", lambda name: None)

    result = runtime_artifacts.ensure_runtime_binary(runtime_artifacts.RuntimeComponent.ENGINE)

    assert result.path == str(home / ".local" / "bin" / "longhouse-engine")
    assert result.launch_path == str(home / ".local" / "bin" / "longhouse-engine")
    assert result.installed_now is True
    assert downloads == [
        (
            runtime_artifacts.RuntimeComponent.ENGINE,
            "https://github.com/cipher982/longhouse/releases/download/v0.1.9/longhouse-engine-linux-x64",
            home / ".local" / "bin" / "longhouse-engine",
        )
    ]


def _isolate_runtime_daemons(monkeypatch, home: Path, version: str) -> list[str]:
    downloads: list[str] = []

    def fake_install_remote(component: runtime_artifacts.RuntimeComponent, url: str, destination_path: Path) -> None:
        downloads.append(url)
        destination_path.parent.mkdir(parents=True, exist_ok=True)
        destination_path.write_text("binary")
        destination_path.chmod(0o755)

    monkeypatch.setenv("HOME", str(home))
    monkeypatch.delenv("LONGHOUSE_CATALOGD_BIN", raising=False)
    monkeypatch.delenv("LONGHOUSE_SEARCHD_BIN", raising=False)
    monkeypatch.setattr(runtime_artifacts, "_runtime_daemon_build_candidates", lambda name: [])
    monkeypatch.setattr(runtime_artifacts, "_source_runtime_host_dir", lambda: home / "no-checkout")
    monkeypatch.setattr(runtime_artifacts, "_install_artifact_from_remote_source", fake_install_remote)
    monkeypatch.setattr(runtime_artifacts, "_platform_target", lambda: "linux-x64")
    monkeypatch.setattr(runtime_artifacts.metadata, "version", lambda package: version)
    monkeypatch.setattr(runtime_artifacts.shutil, "which", lambda name: None)
    return downloads


def test_an_installed_wheel_fetches_its_own_versions_daemons_and_drops_older_ones(monkeypatch, tmp_path: Path):
    home = tmp_path / "home"
    downloads = _isolate_runtime_daemons(monkeypatch, home, "0.1.9")
    daemons = home / ".local" / "share" / "longhouse" / "runtime-daemons"
    (daemons / "0.1.8").mkdir(parents=True)
    (daemons / "0.1.8" / "longhouse-catalogd").write_text("old")

    assert runtime_artifacts.locate_runtime_daemon(runtime_artifacts.RuntimeComponent.CATALOGD) is None
    for component in runtime_artifacts.RUNTIME_DAEMONS:
        installed = runtime_artifacts.ensure_runtime_daemon(component)
        assert installed == daemons / "0.1.9" / runtime_artifacts.CANONICAL_BINARY_NAMES[component]
        assert runtime_artifacts.locate_runtime_daemon(component) == installed

    assert downloads == [
        "https://github.com/cipher982/longhouse/releases/download/v0.1.9/longhouse-catalogd-linux-x64",
        "https://github.com/cipher982/longhouse/releases/download/v0.1.9/longhouse-searchd-linux-x64",
    ]
    assert not (daemons / "0.1.8").exists()
    # Located now, so a second call fetches nothing.
    runtime_artifacts.ensure_runtime_daemon(runtime_artifacts.RuntimeComponent.CATALOGD)
    assert len(downloads) == 2


def test_an_upgraded_wheel_never_runs_the_previous_versions_daemon(monkeypatch, tmp_path: Path):
    home = tmp_path / "home"
    _isolate_runtime_daemons(monkeypatch, home, "0.1.9")
    runtime_artifacts.ensure_runtime_daemon(runtime_artifacts.RuntimeComponent.SEARCHD)
    monkeypatch.setattr(runtime_artifacts.metadata, "version", lambda package: "0.1.10")

    assert runtime_artifacts.locate_runtime_daemon(runtime_artifacts.RuntimeComponent.SEARCHD) is None


def test_a_configured_daemon_binary_wins_over_the_fetched_one(monkeypatch, tmp_path: Path):
    home = tmp_path / "home"
    downloads = _isolate_runtime_daemons(monkeypatch, home, "0.1.9")
    built = tmp_path / "longhouse-catalogd"
    built.write_text("built")
    built.chmod(0o755)
    monkeypatch.setenv("LONGHOUSE_CATALOGD_BIN", str(built))

    assert runtime_artifacts.ensure_runtime_daemon(runtime_artifacts.RuntimeComponent.CATALOGD) == built
    assert downloads == []


def test_a_source_checkout_builds_its_daemons_instead_of_fetching_a_release(monkeypatch, tmp_path: Path):
    home = tmp_path / "home"
    downloads = _isolate_runtime_daemons(monkeypatch, home, "0.1.9")
    checkout = tmp_path / "runtime-host"
    checkout.mkdir()
    (checkout / "Cargo.toml").write_text("[workspace]\n")
    monkeypatch.setattr(runtime_artifacts, "_source_runtime_host_dir", lambda: checkout)

    with pytest.raises(RuntimeError, match="make build-runtime-host"):
        runtime_artifacts.ensure_runtime_daemon(runtime_artifacts.RuntimeComponent.CATALOGD)
    assert downloads == []


def test_ensure_runtime_artifact_uses_release_url_for_app_bundle(monkeypatch, tmp_path: Path):
    home = tmp_path / "home"
    home.mkdir()

    downloads: list[tuple[runtime_artifacts.RuntimeComponent, str, Path]] = []

    def fake_install_remote(component: runtime_artifacts.RuntimeComponent, url: str, destination_path: Path) -> None:
        downloads.append((component, url, destination_path))
        executable = destination_path / "Contents" / "MacOS" / "Longhouse"
        executable.parent.mkdir(parents=True, exist_ok=True)
        executable.write_text("app")
        executable.chmod(0o755)

    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(runtime_artifacts, "_local_applications_dir", lambda: home / "Applications")
    monkeypatch.setattr(runtime_artifacts, "_install_artifact_from_remote_source", fake_install_remote)
    monkeypatch.setattr(runtime_artifacts, "_platform_target", lambda: "darwin-arm64")
    monkeypatch.setattr(runtime_artifacts.metadata, "version", lambda package: "0.1.9")

    result = runtime_artifacts.ensure_runtime_artifact(runtime_artifacts.RuntimeComponent.DESKTOP_APP)

    expected_path = home / "Applications" / "Longhouse.app"
    assert result.path == str(expected_path)
    assert result.launch_path == str(expected_path / "Contents" / "MacOS" / "Longhouse")
    assert result.installed_now is True
    assert result.kind == runtime_artifacts.RuntimeArtifactKind.APP_BUNDLE
    assert downloads == [
        (
            runtime_artifacts.RuntimeComponent.DESKTOP_APP,
            "https://github.com/cipher982/longhouse/releases/download/v0.1.9/Longhouse-macos-arm64.zip",
            expected_path,
        )
    ]


def test_desktop_window_has_no_published_release_asset():
    with pytest.raises(RuntimeError, match="local-only runtime artifact"):
        runtime_artifacts._default_release_asset_url(runtime_artifacts.RuntimeComponent.DESKTOP_WINDOW)


def test_ensure_runtime_artifact_falls_back_to_legacy_release_asset_when_canonical_zip_missing(monkeypatch, tmp_path: Path):
    home = tmp_path / "home"
    home.mkdir()
    attempted_urls: list[str] = []

    def fake_install_remote(component: runtime_artifacts.RuntimeComponent, url: str, destination_path: Path) -> None:
        attempted_urls.append(url)
        if url.endswith("Longhouse-macos-arm64.zip"):
            request = runtime_artifacts.httpx.Request("GET", url)
            response = runtime_artifacts.httpx.Response(404, request=request)
            raise runtime_artifacts.httpx.HTTPStatusError("missing", request=request, response=response)
        executable = destination_path / "Contents" / "MacOS" / "Longhouse"
        executable.parent.mkdir(parents=True, exist_ok=True)
        executable.write_text("app")
        executable.chmod(0o755)

    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(runtime_artifacts, "_local_applications_dir", lambda: home / "Applications")
    monkeypatch.setattr(runtime_artifacts, "_install_artifact_from_remote_source", fake_install_remote)
    monkeypatch.setattr(runtime_artifacts, "_platform_target", lambda: "darwin-arm64")
    monkeypatch.setattr(runtime_artifacts.metadata, "version", lambda package: "0.1.9")

    result = runtime_artifacts.ensure_runtime_artifact(runtime_artifacts.RuntimeComponent.DESKTOP_APP)

    assert result.source == "https://github.com/cipher982/longhouse/releases/download/v0.1.9/longhouse-local-health-app-darwin-arm64.zip"
    assert attempted_urls == [
        "https://github.com/cipher982/longhouse/releases/download/v0.1.9/Longhouse-macos-arm64.zip",
        "https://github.com/cipher982/longhouse/releases/download/v0.1.9/longhouse-local-health-app-darwin-arm64.zip",
    ]


def test_verify_download_checksum_accepts_matching_release_asset(monkeypatch, tmp_path: Path):
    artifact_path = tmp_path / "longhouse-engine-linux-x64"
    artifact_path.write_bytes(b"engine-bytes")
    expected_checksum = hashlib.sha256(b"engine-bytes").hexdigest()

    monkeypatch.setattr(
        runtime_artifacts,
        "_load_release_checksums",
        lambda tag: {"longhouse-engine-linux-x64": expected_checksum},
    )

    runtime_artifacts._verify_download_checksum(
        "https://github.com/cipher982/longhouse/releases/download/v0.1.9/longhouse-engine-linux-x64",
        artifact_path,
    )


def test_verify_download_checksum_rejects_mismatched_release_asset(monkeypatch, tmp_path: Path):
    artifact_path = tmp_path / "longhouse-engine-linux-x64"
    artifact_path.write_bytes(b"wrong-bytes")
    expected_checksum = hashlib.sha256(b"engine-bytes").hexdigest()

    monkeypatch.setattr(
        runtime_artifacts,
        "_load_release_checksums",
        lambda tag: {"longhouse-engine-linux-x64": expected_checksum},
    )

    with pytest.raises(RuntimeError, match="Checksum mismatch"):
        runtime_artifacts._verify_download_checksum(
            "https://github.com/cipher982/longhouse/releases/download/v0.1.9/longhouse-engine-linux-x64",
            artifact_path,
        )


def test_verify_download_checksum_skips_non_release_urls(monkeypatch, tmp_path: Path):
    artifact_path = tmp_path / "custom.zip"
    artifact_path.write_bytes(b"custom-bytes")

    monkeypatch.setattr(
        runtime_artifacts,
        "_load_release_checksums",
        lambda tag: pytest.fail("non-release URLs should not fetch release checksums"),
    )

    runtime_artifacts._verify_download_checksum("https://example.com/custom.zip", artifact_path)


# v0.1.95's published checksums, signed with openssl by the release key for that tag (local-runtime-checksums.txt.sig
# on v0.1.95): proves the wheel accepts what the release job's openssl produces.
SIGNED_V0_1_95_CHECKSUMS = b"""6f8f438d26b3c03872a6a86d04a64784a6e658d5219c3bf2ab4ce4c93e927a96  Longhouse-macos-arm64.dmg
997d0cd4287b3532cca37ebbe0445eb1aa7c4e615b7140dfbc64d850a8510d01  Longhouse-macos-arm64.zip
2d47dadb12f33544f9f4682cbd6663876e4ff04ae2122d80ab865180cc19cd4a  local-runtime-macos-packaging.json
1a7fc131542e36fec129ba9edb3803b48ae8530db6dc2c77eaa2b8284a1dbfb2  longhouse-darwin-arm64
882679a1bd6a8235f8d00b9de996f83d856889e6a8fc47e469800af34cd12d96  longhouse-engine-darwin-arm64
62d2e2d3b73906f35f88c3a7675ef5197260fce039657b2c8c3bf3d730723ff7  longhouse-engine-linux-x64
c96f89698d4c6a86d7c9055dfcaaf595801259c6f710125313576b6d794797cf  longhouse-linux-x64
98c2e73dfa751e0b52c3983250acf57fda3b3203e6aed82fad5525709ad373a4  longhouse-sqlite3-darwin-arm64
1294740647d9662016ec9b426ee7ef3707c1e74beb0faa1a7d69877252d68fda  longhouse-sqlite3-linux-x64
13a33458c34adc6d697361a7e1dbd255409f650b9374668a083eaeab64c2b423  longhouse-linux-arm64
64b0cf1f0d93a5f8ee328ab9d2dc1df5f9bad98194066fda974cd27307df199f  longhouse-engine-linux-arm64
6e1558a28deefdbf989ab702f31fa4cbd03fe232d4904a9a3672e72426e51c34  longhouse-sqlite3-linux-arm64
"""
SIGNED_V0_1_95_SIGNATURE = bytes.fromhex(
    "3045022100cb144c364635f7b091596318278666f69893a971399a56856567a7fcee09a50b02202fc0e51eebd0896d039bd45f292e69f8dd3ac5dd0d9cc9366f99c7ea9f260b74"
)


def _serve_release(monkeypatch, files: dict[str, bytes]) -> list[str]:
    requested: list[str] = []

    def fake_get(url, **kwargs):
        requested.append(url)
        request = runtime_artifacts.httpx.Request("GET", url)
        name = url.rsplit("/", 1)[-1]
        if name not in files:
            return runtime_artifacts.httpx.Response(404, request=request)
        return runtime_artifacts.httpx.Response(200, request=request, content=files[name])

    runtime_artifacts._load_release_checksums.cache_clear()
    monkeypatch.setattr(runtime_artifacts.httpx, "get", fake_get)
    return requested


def test_release_checksums_load_only_with_the_release_signature(monkeypatch):
    _serve_release(
        monkeypatch,
        {"local-runtime-checksums.txt": SIGNED_V0_1_95_CHECKSUMS, "local-runtime-checksums.txt.sig": SIGNED_V0_1_95_SIGNATURE},
    )
    checksums = runtime_artifacts._load_release_checksums("v0.1.95")
    assert checksums["longhouse-engine-linux-x64"] == "62d2e2d3b73906f35f88c3a7675ef5197260fce039657b2c8c3bf3d730723ff7"
    runtime_artifacts._load_release_checksums.cache_clear()


def test_tampered_release_checksums_are_refused(monkeypatch):
    tampered = SIGNED_V0_1_95_CHECKSUMS.replace(b"62d2e2d3b73906f35f88c3a7675ef5197260fce039657b2c8c3bf3d730723ff7", b"0" * 64)
    assert tampered != SIGNED_V0_1_95_CHECKSUMS
    _serve_release(
        monkeypatch,
        {"local-runtime-checksums.txt": tampered, "local-runtime-checksums.txt.sig": SIGNED_V0_1_95_SIGNATURE},
    )
    with pytest.raises(RuntimeError, match="not signed by the Longhouse release key"):
        runtime_artifacts._load_release_checksums("v0.1.95")
    runtime_artifacts._load_release_checksums.cache_clear()


def test_release_checksums_without_a_signature_are_refused(monkeypatch):
    _serve_release(monkeypatch, {"local-runtime-checksums.txt": SIGNED_V0_1_95_CHECKSUMS})
    with pytest.raises(runtime_artifacts.httpx.HTTPStatusError):
        runtime_artifacts._load_release_checksums("v0.1.95")
    runtime_artifacts._load_release_checksums.cache_clear()


def test_a_signature_from_another_key_is_refused():
    from cryptography.hazmat.primitives import hashes
    from cryptography.hazmat.primitives import serialization
    from cryptography.hazmat.primitives.asymmetric import ec

    other = ec.generate_private_key(ec.SECP256R1())
    signature = other.sign(runtime_artifacts._signed_release_message("v0.1.95", SIGNED_V0_1_95_CHECKSUMS), ec.ECDSA(hashes.SHA256()))
    other_pem = other.public_key().public_bytes(serialization.Encoding.PEM, serialization.PublicFormat.SubjectPublicKeyInfo)
    runtime_artifacts._verify_release_checksums_signature("v0.1.95", SIGNED_V0_1_95_CHECKSUMS, signature, other_pem)
    with pytest.raises(RuntimeError, match="not signed"):
        runtime_artifacts._verify_release_checksums_signature("v0.1.95", SIGNED_V0_1_95_CHECKSUMS, signature)


def test_another_releases_manifest_and_signature_are_refused_under_a_new_tag(monkeypatch):
    # v0.1.95's real manifest and signature attached to a release tagged v9.9.9: a downgrade served as an upgrade.
    _serve_release(
        monkeypatch,
        {"local-runtime-checksums.txt": SIGNED_V0_1_95_CHECKSUMS, "local-runtime-checksums.txt.sig": SIGNED_V0_1_95_SIGNATURE},
    )
    with pytest.raises(RuntimeError, match="not signed by the Longhouse release key for v9.9.9"):
        runtime_artifacts._load_release_checksums("v9.9.9")
    runtime_artifacts._load_release_checksums.cache_clear()
