"""Tests for the shared stateless ONNX embedder daemon (longhouse-embedd) and RemoteEmbedder client."""

from __future__ import annotations

import asyncio
import os
import shutil
import socket
import tempfile
import threading
import time
from pathlib import Path

import numpy as np
import pytest
import uvicorn

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from zerg.embedd.server import create_embedd_app
from zerg.services.local_embedder import LocalEmbedder
from zerg.services.local_embedder import LocalEmbedderUnavailable
from zerg.services.local_embedder import RemoteEmbedder


class _StubTokenizer:
    def encode(self, text: str):
        tokens = text.split()
        return type("E", (), {"ids": list(range(len(tokens)))})()

    def decode(self, ids: list[int]) -> str:
        return " ".join(f"tok{i}" for i in ids)

    def encode_batch(self, texts: list[str]):
        width = max(max(len(t.split()), 1) for t in texts)
        return [type("E", (), {"ids": [1] * width, "attention_mask": [1] * width})() for _ in texts]


class _DeterministicSession:
    def __init__(self, dims: int = 8) -> None:
        self._dims = dims

    def run(self, _outputs, feed):
        rows = feed["input_ids"].shape[0]
        # Distinct deterministic non-zero vectors per row
        mat = np.zeros((rows, self._dims), dtype=np.float32)
        for i in range(rows):
            mat[i, i % self._dims] = 3.0
            mat[i, (i + 1) % self._dims] = 4.0
        return [mat]


def _make_stub_embedder(dims: int = 4) -> LocalEmbedder:
    embedder = LocalEmbedder("/nonexistent", dims=dims)
    embedder._session = _DeterministicSession(dims=dims)
    embedder._tokenizer = _StubTokenizer()
    embedder._budget_tokenizer = _StubTokenizer()
    embedder._embedding_output = 0
    return embedder


@pytest.fixture
def sock_dir():
    # pytest's tmp_path on CI runners is longer than the AF_UNIX path limit
    # (108 bytes on Linux, 104 on macOS), so bind the daemon socket under /tmp.
    path = Path(tempfile.mkdtemp(prefix="lhe-", dir="/tmp"))
    try:
        yield path
    finally:
        shutil.rmtree(path, ignore_errors=True)


def _start_uvicorn_in_thread(app, *, uds: str | None = None):
    """Serve ``app`` from a thread on a socket bound here, before the thread starts.

    A TCP port picked, released and bound again later could be taken by a
    parallel test worker in between, and a bind error raised inside the server
    thread only surfaced as a ten second "did not start" (CI, 2026-12-05: the
    real error was an over-long AF_UNIX path). Binding first fails with the
    real error at once and holds the port.
    """
    if uds is not None:
        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        listener.bind(uds)
    else:
        listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        listener.bind(("127.0.0.1", 0))
    server = uvicorn.Server(uvicorn.Config(app, log_level="warning", access_log=False))
    server.install_signal_handlers = lambda: None
    thread = threading.Thread(target=server.run, kwargs={"sockets": [listener]}, daemon=True)
    thread.start()
    deadline = time.monotonic() + 10.0
    while not server.started and thread.is_alive() and time.monotonic() < deadline:
        time.sleep(0.02)
    assert thread.is_alive(), "embedd uvicorn server thread exited during startup"
    assert server.started, "embedd uvicorn server did not start in time"
    port = listener.getsockname()[1] if uds is None else None
    return server, thread, port


def _stop_uvicorn(server: uvicorn.Server, thread: threading.Thread) -> None:
    server.should_exit = True
    thread.join(timeout=5.0)


def test_remote_embedder_unix_socket_round_trip_matches_local_exact(sock_dir: Path):
    sock_path = sock_dir / "embedd.sock"
    local = _make_stub_embedder(dims=4)
    app = create_embedd_app(local, model_name="stub-embed")
    server, thread, _port = _start_uvicorn_in_thread(app, uds=str(sock_path))
    remote = RemoteEmbedder(f"unix://{sock_path}", dims=4)
    try:
        remote.load()
        assert remote.ready is True

        q_local = local.embed_queries(["how do I debug a session?", "second query"])
        q_remote = remote.embed_queries(["how do I debug a session?", "second query"])
        assert q_remote.dtype == np.float32
        assert q_remote.shape == (2, 4)
        np.testing.assert_allclose(q_remote, q_local, rtol=0, atol=1e-6)

        d_local = local.embed_documents(["doc one", "a slightly longer document two"])
        d_remote = remote.embed_documents(["doc one", "a slightly longer document two"])
        assert d_remote.shape == (2, 4)
        np.testing.assert_allclose(d_remote, d_local, rtol=0, atol=1e-6)

        assert remote.embed_queries([]).shape == (0, 4)
        assert remote.embed_documents([]).shape == (0, 4)

        trunc_local = local.truncate_document("short text")
        trunc_remote = remote.truncate_document("short text")
        assert trunc_remote == trunc_local == ("short text", False)
        large_text = "begin" + "x" * 300_000 + "end"
        clipped, truncated = remote.truncate_document(large_text)
        assert truncated is True
        assert clipped.startswith("begin") and clipped.endswith("end")
    finally:
        remote.close()
        _stop_uvicorn(server, thread)


def test_remote_embedder_tcp_round_trip_and_503_unavailability():
    local = _make_stub_embedder(dims=4)
    app = create_embedd_app(local, model_name="stub-embed")
    server, thread, port = _start_uvicorn_in_thread(app)
    remote = RemoteEmbedder(f"http://127.0.0.1:{port}", dims=4)
    try:
        remote.load()
        assert remote.ready is True
        vec = remote.embed_queries(["hello tcp"])
        assert vec.shape == (1, 4)
        assert np.isclose(np.linalg.norm(vec[0]), 1.0, atol=1e-5)

        # Simulate daemon unload -> 503 retryable
        local._session = None
        with pytest.raises(LocalEmbedderUnavailable) as exc_info:
            remote.embed_queries(["after unload"])
        assert exc_info.value.retryable is True
        assert remote.ready is False
    finally:
        remote.close()
        _stop_uvicorn(server, thread)


def test_remote_truncation_always_uses_model_budget_and_bounds_large_episodes(monkeypatch):
    remote = RemoteEmbedder("http://localhost:1", dims=4)
    seen = []
    calls = []

    def truncate(_path, payload, *, timeout):
        calls.append(len(payload["texts"]))
        seen.extend(payload["texts"])
        return {"items": [{"text": text, "truncated": False} for text in payload["texts"]]}

    monkeypatch.setattr(remote, "_post_json", truncate)
    try:
        text = "🙂" * 2048
        assert remote.truncate_document(text) == (text, False)
        assert seen[-1] == text
        long_text = "start" + "x" * (300 * 1024) + "end"
        result, truncated = remote.truncate_document(long_text)
        assert truncated is True
        assert len(result) <= 256 * 1024
        assert result.startswith("start") and result.endswith("end")
        assert result == seen[-1]
        assert len(remote.truncate_documents(["hello"] * 65)) == 65
        assert calls[-3:] == [32, 32, 1]
    finally:
        remote.close()


@pytest.mark.asyncio
async def test_query_has_reserved_capacity_during_document_projection():
    import httpx

    started = threading.Event()
    release = threading.Event()

    class BusyEmbedder:
        ready = True
        dims = 4

        def embed_documents(self, texts, **_kwargs):
            started.set()
            assert release.wait(5)
            return np.ones((len(texts), 4), dtype=np.float32)

        def embed_queries(self, texts):
            return np.ones((len(texts), 4), dtype=np.float32)

    app = create_embedd_app(BusyEmbedder(), max_concurrency=2, max_queue=1)
    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
        docs = [asyncio.create_task(client.post("/v1/embed/documents", json={"texts": ["document"]}))]
        try:
            assert await asyncio.to_thread(started.wait, 3)
            docs += [asyncio.create_task(client.post("/v1/embed/documents", json={"texts": ["document"]})) for _ in range(2)]
            await asyncio.sleep(0.05)
            overloaded = await client.post("/v1/embed/documents", json={"texts": ["document"]})
            query = await client.post("/v1/embed/queries", json={"texts": ["question"]})
            assert overloaded.status_code == 429
            assert query.status_code == 200
        finally:
            release.set()
            await asyncio.gather(*docs)


@pytest.mark.asyncio
async def test_truncation_does_not_block_query_inference():
    import httpx

    started = threading.Event()
    release = threading.Event()

    class BusyTokenizer:
        ready = True
        dims = 4

        def truncate_document(self, text):
            started.set()
            assert release.wait(5)
            return text, False

        def embed_queries(self, texts):
            return np.ones((len(texts), 4), dtype=np.float32)

    app = create_embedd_app(BusyTokenizer(), max_concurrency=1, max_queue=1)
    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
        truncation = asyncio.create_task(client.post("/v1/truncate", json={"text": "document"}))
        try:
            assert await asyncio.to_thread(started.wait, 3)
            query = await asyncio.wait_for(client.post("/v1/embed/queries", json={"texts": ["question"]}), timeout=1)
            assert query.status_code == 200
        finally:
            release.set()
            assert (await truncation).status_code == 200


@pytest.mark.asyncio
async def test_env_url_initializes_remote_embedder_without_provisioning_local_model(monkeypatch, sock_dir: Path):
    import zerg.services.local_embedder as mod
    from zerg.models_config import EmbeddingSpaceConfig

    sock_path = sock_dir / "embedd-env.sock"
    local = _make_stub_embedder(dims=4)
    app = create_embedd_app(local, model_name="stub-embed")
    server, thread, _port = _start_uvicorn_in_thread(app, uds=str(sock_path))

    monkeypatch.setenv("LONGHOUSE_EMBEDDER_URL", f"unix://{sock_path}")
    monkeypatch.setattr(mod, "_embedder", None)
    monkeypatch.setattr(mod, "_initializer_task", None)
    monkeypatch.setattr(
        "zerg.models_config.get_embedding_space_config",
        lambda: EmbeddingSpaceConfig(provider="local-onnx", model="stub-embed", dims=4),
    )

    def _forbid_local_provision():
        raise AssertionError("provision_embedding_artifact must not run when LONGHOUSE_EMBEDDER_URL is set")

    monkeypatch.setattr("zerg.services.embedding_artifact.provision_embedding_artifact", _forbid_local_provision)
    try:
        embedder = await mod._initialize_local_embedder_once()
        assert isinstance(embedder, RemoteEmbedder)
        assert embedder.ready is True
        vec = await mod.embed_query("remote via env")
        assert vec.shape == (4,)
    finally:
        if isinstance(mod._embedder, RemoteEmbedder):
            mod._embedder.close()
        mod._embedder = None
        await mod.stop_local_embedder_initialization()
        _stop_uvicorn(server, thread)


def test_embedd_rejects_oversized_payload_and_model_mismatch():
    from zerg.embedd.server import MAX_BODY_BYTES

    local = _make_stub_embedder(dims=4)
    app = create_embedd_app(local, model_name="expected-model-v1")
    server, thread, port = _start_uvicorn_in_thread(app)
    try:
        # Declared Content-Length above MAX_BODY_BYTES is rejected immediately with 413 without reading body
        with socket.create_connection(("127.0.0.1", port), timeout=5.0) as sock:
            raw_req = (
                f"POST /v1/embed/queries HTTP/1.1\r\n"
                f"Host: 127.0.0.1:{port}\r\n"
                f"Content-Type: application/json\r\n"
                f"Content-Length: {MAX_BODY_BYTES + 1024}\r\n"
                f"Connection: close\r\n\r\n"
            ).encode("ascii")
            sock.sendall(raw_req)
            head = sock.recv(1024).decode("latin-1")
        assert head.startswith("HTTP/1.1 413")

        # Wrong expected_model fails load with retryable=False
        mismatched = RemoteEmbedder(f"http://127.0.0.1:{port}", dims=4, expected_model="different-model-v2")
        try:
            with pytest.raises(LocalEmbedderUnavailable) as exc_info:
                mismatched.load()
            assert exc_info.value.retryable is False
        finally:
            mismatched.close()

        # Matching expected_model succeeds
        matched = RemoteEmbedder(f"http://127.0.0.1:{port}", dims=4, expected_model="expected-model-v1")
        try:
            matched.load()
            assert matched.ready is True
        finally:
            matched.close()
    finally:
        _stop_uvicorn(server, thread)


def test_remote_embedder_stays_ready_after_a_slow_answer_but_not_a_lost_connection(monkeypatch):
    import httpx

    from zerg.services.local_embedder import LocalEmbedderUnavailable

    remote = RemoteEmbedder("http://localhost:1", dims=4)
    remote._ready = True

    def read_timeout(*_args, **_kwargs):
        raise httpx.ReadTimeout("timed out")

    monkeypatch.setattr(remote._client, "post", read_timeout)
    with pytest.raises(LocalEmbedderUnavailable):
        remote.embed_documents(["slow"])
    assert remote.ready

    def refused(*_args, **_kwargs):
        raise httpx.ConnectError("refused")

    monkeypatch.setattr(remote._client, "post", refused)
    with pytest.raises(LocalEmbedderUnavailable):
        remote.embed_documents(["gone"])
    assert not remote.ready


class _Caller:
    """A raw ASGI caller that can hang up mid-request, as an erased tenant does."""

    def __init__(self, app, path: str, body: bytes):
        self.hang_up = asyncio.Event()
        self.status: int | None = None
        scope = {
            "type": "http",
            "asgi": {"version": "3.0"},
            "http_version": "1.1",
            "method": "POST",
            "scheme": "http",
            "path": path,
            "raw_path": path.encode(),
            "query_string": b"",
            "root_path": "",
            "headers": [(b"content-type", b"application/json"), (b"content-length", str(len(body)).encode())],
            "client": ("tenant", 1),
            "server": ("embedd", 80),
        }
        sent_body = False

        async def receive():
            nonlocal sent_body
            if not sent_body:
                sent_body = True
                return {"type": "http.request", "body": body, "more_body": False}
            await self.hang_up.wait()
            return {"type": "http.disconnect"}

        async def send(message):
            if message["type"] == "http.response.start":
                self.status = message["status"]

        self.task = asyncio.create_task(app(scope, receive, send))


@pytest.mark.asyncio
async def test_a_departed_caller_loses_its_queued_and_running_document_work():
    import json

    running = threading.Event()
    stopped = threading.Event()
    calls: list[list[str]] = []

    class MicrobatchEmbedder:
        ready = True
        dims = 4

        def embed_documents(self, texts, *, should_stop=None):
            calls.append(list(texts))
            running.set()
            # Stand-in for the microbatch loop: work until told to stop.
            for _ in range(500):
                if should_stop is not None and should_stop():
                    stopped.set()
                    raise RuntimeError("stopped")
                time.sleep(0.01)
            return np.ones((len(texts), 4), dtype=np.float32)

        def embed_queries(self, texts):
            return np.ones((len(texts), 4), dtype=np.float32)

    app = create_embedd_app(MicrobatchEmbedder(), max_concurrency=2, max_queue=4)
    body = json.dumps({"texts": ["erased tenant backlog"]}).encode()
    holder = _Caller(app, "/v1/embed/documents", body)
    assert await asyncio.to_thread(running.wait, 3)
    queued = _Caller(app, "/v1/embed/documents", body)
    await asyncio.sleep(0.05)

    # The queued caller hangs up first: its batch must never reach the model.
    queued.hang_up.set()
    await asyncio.wait_for(queued.task, timeout=1)
    assert queued.status == 499
    assert len(calls) == 1

    # Then the caller holding the slot: its batch stops at the next check and frees the slot.
    holder.hang_up.set()
    await asyncio.wait_for(holder.task, timeout=2)
    assert holder.status == 499
    assert stopped.is_set()

    # A connected caller still gets served.
    running.clear()
    stopped.clear()
    import httpx

    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
        query = await client.post("/v1/embed/queries", json={"texts": ["question"]})
        assert query.status_code == 200


def test_a_real_socket_client_that_times_out_stops_its_batch(sock_dir: Path):
    """Over uvicorn's own unix socket, a RemoteEmbedder that gives up (a timeout,
    or its tenant container going away) closes the connection, and the daemon
    stops that batch at the next microbatch instead of finishing it."""

    stopped = threading.Event()
    started = threading.Event()

    class SlowEmbedder:
        ready = True
        dims = 4

        def embed_documents(self, texts, *, should_stop=None):
            started.set()
            for _ in range(1000):
                if should_stop is not None and should_stop():
                    stopped.set()
                    raise RuntimeError("stopped")
                time.sleep(0.01)
            return np.ones((len(texts), 4), dtype=np.float32)

        def embed_queries(self, texts):
            return np.ones((len(texts), 4), dtype=np.float32)

    sock_path = sock_dir / "embedd.sock"
    server, thread, _port = _start_uvicorn_in_thread(create_embedd_app(SlowEmbedder()), uds=str(sock_path))
    remote = RemoteEmbedder(f"unix://{sock_path}", dims=4, document_timeout_seconds=0.3)
    try:
        with pytest.raises(LocalEmbedderUnavailable, match="timed out"):
            remote.embed_documents(["a long document"])
        assert started.is_set()
        assert stopped.wait(3), "the daemon kept embedding for a caller that had gone"
    finally:
        remote.close()
        _stop_uvicorn(server, thread)
