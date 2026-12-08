"""Stateless HTTP/UDS server wrapping a single shared ``LocalEmbedder``."""

from __future__ import annotations

import asyncio
import base64
import contextlib
import logging
import os
import stat
import threading
from pathlib import Path
from typing import Any

from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import JSONResponse
from starlette.routing import Route

from zerg.services.local_embedder import EMBED_MAX_TOKENS
from zerg.services.local_embedder import EmbeddingCancelled
from zerg.services.local_embedder import LocalEmbedder
from zerg.services.local_embedder import LocalEmbedderUnavailable

logger = logging.getLogger(__name__)

MAX_BATCH_TEXTS = 512
MAX_BODY_BYTES = 8 * 1024 * 1024  # 8 MiB
MAX_TEXT_CHARS = 256 * 1024  # 256 KiB per text
MAX_BATCH_CHARS = 2 * 1024 * 1024  # 2 MiB total text chars per batch
DEFAULT_MAX_CONCURRENCY = 2
DEFAULT_MAX_QUEUE = 16


class _PayloadTooLargeError(ValueError):
    """Raised when a request body exceeds MAX_BODY_BYTES."""


class _CallerGone(Exception):
    """The caller disconnected before its request finished."""


async def _wait_for_disconnect(request: Request) -> None:
    """Return once the client has gone; the body has already been read."""

    while True:
        message = await request.receive()
        if message["type"] == "http.disconnect":
            return


async def _read_json_body(request: Request) -> dict[str, Any]:
    raw_content_length = request.headers.get("content-length")
    if raw_content_length is not None:
        try:
            declared = int(raw_content_length)
        except ValueError as exc:
            raise ValueError("invalid Content-Length header") from exc
        if declared > MAX_BODY_BYTES:
            raise _PayloadTooLargeError(f"request body exceeds {MAX_BODY_BYTES} bytes")

    chunks: list[bytes] = []
    total = 0
    async for chunk in request.stream():
        if not chunk:
            continue
        total += len(chunk)
        if total > MAX_BODY_BYTES:
            raise _PayloadTooLargeError(f"request body exceeds {MAX_BODY_BYTES} bytes")
        chunks.append(chunk)
    raw = b"".join(chunks)
    import json

    try:
        payload = json.loads(raw)
    except (ValueError, UnicodeDecodeError) as exc:
        raise ValueError("invalid JSON body") from exc
    if not isinstance(payload, dict):
        raise ValueError("JSON body must be an object")
    return payload


def _extract_texts(payload: dict[str, Any]) -> list[str]:
    texts = payload.get("texts")
    if not isinstance(texts, list):
        raise ValueError("'texts' must be a list of strings")
    if len(texts) > MAX_BATCH_TEXTS:
        raise ValueError(f"'texts' exceeds max batch size {MAX_BATCH_TEXTS}")
    total_chars = 0
    for item in texts:
        if not isinstance(item, str):
            raise ValueError("every entry in 'texts' must be a string")
        if len(item) > MAX_TEXT_CHARS:
            raise ValueError(f"text entry exceeds max length {MAX_TEXT_CHARS} chars")
        total_chars += len(item)
        if total_chars > MAX_BATCH_CHARS:
            raise ValueError(f"total batch length exceeds {MAX_BATCH_CHARS} chars")
    return texts


def _configured_positive_int(env_var: str, default: int) -> int:
    raw = os.getenv(env_var, "").strip()
    if not raw:
        return default
    try:
        return max(1, int(raw))
    except ValueError:
        return default


def create_embedd_app(
    embedder: LocalEmbedder,
    *,
    model_name: str = "",
    max_concurrency: int | None = None,
    max_queue: int | None = None,
) -> Starlette:
    """Build the Starlette ASGI app serving one shared ``LocalEmbedder``."""
    concurrency = (
        max(1, max_concurrency)
        if max_concurrency is not None
        else _configured_positive_int("LONGHOUSE_EMBEDD_MAX_CONCURRENCY", DEFAULT_MAX_CONCURRENCY)
    )
    queue_limit = max(1, max_queue) if max_queue is not None else _configured_positive_int("LONGHOUSE_EMBEDD_MAX_QUEUE", DEFAULT_MAX_QUEUE)
    inference_sem = asyncio.Semaphore(concurrency)
    # Token budgeting does not use the model. Keep it from occupying a slot
    # reserved for interactive model inference.
    truncate_sem = asyncio.Semaphore(2)
    # Leave one inference slot for interactive queries when concurrency allows.
    document_sem = asyncio.Semaphore(max(1, concurrency - 1))
    # Queries run on the embedder's own query session, so they never queue on
    # the slots document batches hold.
    query_sem = asyncio.Semaphore(2)
    admitted = 0

    class AdmissionMiddleware:
        def __init__(self, app):
            self.app = app

        async def __call__(self, scope, receive, send):
            nonlocal admitted
            if scope["type"] != "http" or scope.get("path") == "/health":
                await self.app(scope, receive, send)
                return
            # Bound body reads as well as inference. Reserve admission for
            # queries when document projections saturate the ordinary queue.
            limit = concurrency + queue_limit + (2 if scope.get("path") == "/v1/embed/queries" else 0)
            if admitted >= limit:
                response = JSONResponse({"error": "embedd overloaded", "retryable": True}, status_code=429, headers={"Retry-After": "1"})
                await response(scope, receive, send)
                return
            admitted += 1
            try:
                await self.app(scope, receive, send)
            finally:
                admitted -= 1

    async def _run_bounded(fn, *args, document=False, truncate=False, query=False):
        async def run():
            async with truncate_sem if truncate else (query_sem if query else inference_sem):
                task = asyncio.create_task(asyncio.to_thread(fn, *args))
                try:
                    return await asyncio.shield(task)
                except asyncio.CancelledError:
                    # Hold the slot until the thread really stops; a document
                    # batch stops at its next microbatch once told to.
                    with contextlib.suppress(Exception):
                        await task
                    raise

        if document:
            async with document_sem:
                return await run()
        return await run()

    async def _for_connected_caller(request: Request, work, stop: threading.Event | None = None):
        """Run `work` only while the caller is still connected.

        The daemon is shared by every tenant on the host. A tenant that is
        erased, restarted or timed out closes its connection, and before this
        its queued batches still ran: the runtime-host lane saw 23 minutes of
        work for erased tenants. A disconnect now cancels the request whether
        it waits for a slot or holds one.
        """

        task = asyncio.ensure_future(work)
        gone = asyncio.ensure_future(_wait_for_disconnect(request))
        try:
            await asyncio.wait({task, gone}, return_when=asyncio.FIRST_COMPLETED)
        finally:
            if not task.done():
                if stop is not None:
                    stop.set()
                task.cancel()
                with contextlib.suppress(asyncio.CancelledError, EmbeddingCancelled):
                    await task
            gone.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await gone
        if task.cancelled():
            logger.info("embedd dropped a %s request: the caller disconnected", request.url.path)
            raise _CallerGone
        return task.result()

    def _caller_gone_response() -> JSONResponse:
        # Nobody reads this; the status is for logs and tests.
        return JSONResponse({"error": "caller disconnected"}, status_code=499)

    async def health(_request: Request) -> JSONResponse:
        if not embedder.ready:
            return JSONResponse(
                {"status": "unavailable", "ready": False},
                status_code=503,
            )
        return JSONResponse(
            {
                "status": "ok",
                "ready": True,
                "dims": embedder.dims,
                "max_tokens": EMBED_MAX_TOKENS,
                "model": model_name,
            }
        )

    async def embed_queries(request: Request) -> JSONResponse:
        try:
            payload = await _read_json_body(request)
            texts = _extract_texts(payload)
        except _PayloadTooLargeError as exc:
            return JSONResponse({"error": str(exc)}, status_code=413)
        except ValueError as exc:
            return JSONResponse({"error": str(exc)}, status_code=400)
        if not embedder.ready:
            return JSONResponse({"error": "embedding model is not loaded", "retryable": True}, status_code=503)
        if not texts:
            return JSONResponse({"dims": embedder.dims, "count": 0, "vectors_f32_b64": ""})
        try:
            vectors = await _for_connected_caller(request, _run_bounded(embedder.embed_queries, texts, query=True))
        except _CallerGone:
            return _caller_gone_response()
        except LocalEmbedderUnavailable as exc:
            return JSONResponse({"error": str(exc), "retryable": exc.retryable}, status_code=503)
        encoded = base64.b64encode(vectors.astype("<f4", copy=False).tobytes()).decode("ascii")
        return JSONResponse(
            {
                "dims": int(vectors.shape[1]),
                "count": int(vectors.shape[0]),
                "vectors_f32_b64": encoded,
            }
        )

    async def embed_documents(request: Request) -> JSONResponse:
        try:
            payload = await _read_json_body(request)
            texts = _extract_texts(payload)
        except _PayloadTooLargeError as exc:
            return JSONResponse({"error": str(exc)}, status_code=413)
        except ValueError as exc:
            return JSONResponse({"error": str(exc)}, status_code=400)
        if not embedder.ready:
            return JSONResponse({"error": "embedding model is not loaded", "retryable": True}, status_code=503)
        if not texts:
            return JSONResponse({"dims": embedder.dims, "count": 0, "vectors_f32_b64": ""})
        try:
            stop = threading.Event()
            vectors = await _for_connected_caller(
                request,
                _run_bounded(lambda: embedder.embed_documents(texts, should_stop=stop.is_set), document=True),
                stop,
            )
        except _CallerGone:
            return _caller_gone_response()
        except LocalEmbedderUnavailable as exc:
            return JSONResponse({"error": str(exc), "retryable": exc.retryable}, status_code=503)
        encoded = base64.b64encode(vectors.astype("<f4", copy=False).tobytes()).decode("ascii")
        return JSONResponse(
            {
                "dims": int(vectors.shape[1]),
                "count": int(vectors.shape[0]),
                "vectors_f32_b64": encoded,
            }
        )

    async def truncate(request: Request) -> JSONResponse:
        if not embedder.ready:
            return JSONResponse({"error": "embedding model is not loaded", "retryable": True}, status_code=503)
        try:
            payload = await _read_json_body(request)
        except _PayloadTooLargeError as exc:
            return JSONResponse({"error": str(exc)}, status_code=413)
        except ValueError as exc:
            return JSONResponse({"error": str(exc)}, status_code=400)
        if "texts" in payload:
            try:
                texts = _extract_texts(payload)
            except ValueError as exc:
                return JSONResponse({"error": str(exc)}, status_code=400)
            try:
                items = await _for_connected_caller(
                    request,
                    _run_bounded(
                        lambda: [
                            {"text": out_text, "truncated": was_truncated}
                            for out_text, was_truncated in (embedder.truncate_document(t) for t in texts)
                        ],
                        truncate=True,
                    ),
                )
            except _CallerGone:
                return _caller_gone_response()
            except LocalEmbedderUnavailable as exc:
                return JSONResponse({"error": str(exc), "retryable": exc.retryable}, status_code=503)
            return JSONResponse({"items": items})

        text = payload.get("text")
        if not isinstance(text, str):
            return JSONResponse({"error": "'text' must be a string"}, status_code=400)
        if len(text) > MAX_TEXT_CHARS:
            return JSONResponse({"error": f"'text' exceeds max length {MAX_TEXT_CHARS} chars"}, status_code=400)
        try:
            result = await _run_bounded(embedder.truncate_document, text, truncate=True)
            out_text, was_truncated = result
        except LocalEmbedderUnavailable as exc:
            return JSONResponse({"error": str(exc), "retryable": exc.retryable}, status_code=503)
        return JSONResponse({"text": out_text, "truncated": was_truncated})

    app = Starlette(
        routes=[
            Route("/health", health, methods=["GET"]),
            Route("/v1/embed/queries", embed_queries, methods=["POST"]),
            Route("/v1/embed/documents", embed_documents, methods=["POST"]),
            Route("/v1/truncate", truncate, methods=["POST"]),
        ]
    )
    app.add_middleware(AdmissionMiddleware)
    return app


def _prepare_socket_path(socket_path: Path) -> None:
    socket_path.parent.mkdir(parents=True, exist_ok=True)
    if socket_path.exists() or socket_path.is_symlink():
        mode = socket_path.lstat().st_mode
        if not stat.S_ISSOCK(mode):
            raise RuntimeError(f"refusing to unlink non-socket path {socket_path}")
        socket_path.unlink()


def run_embedd(
    *,
    host: str = "127.0.0.1",
    port: int = 8090,
    socket_path: str | Path | None = None,
    socket_mode: int = 0o666,
    model_dir: str | Path | None = None,
) -> None:
    """Load the ONNX embedding model once and serve it via uvicorn."""
    import uvicorn

    from zerg.models_config import get_embedding_space_config
    from zerg.services.embedding_artifact import provision_embedding_artifact

    config = get_embedding_space_config()
    resolved_model_dir = Path(model_dir) if model_dir else provision_embedding_artifact()
    embedder = LocalEmbedder(resolved_model_dir, dims=config.dims)
    embedder.load()
    app = create_embedd_app(embedder, model_name=config.model)

    if socket_path:
        uds_path = Path(socket_path)
        _prepare_socket_path(uds_path)
        # Ensure socket permissions allow uid-1000 tenant containers to connect
        # even when bind-mounted read-only into tenant containers.
        old_umask = os.umask(0o777 & ~socket_mode)
        try:
            logger.info("Starting longhouse-embedd on unix://%s (dims=%d)", uds_path, config.dims)
            uvicorn.run(app, uds=str(uds_path), access_log=False)
        finally:
            os.umask(old_umask)
            if uds_path.exists():
                try:
                    uds_path.unlink()
                except OSError:
                    pass
    else:
        logger.info("Starting longhouse-embedd on http://%s:%d (dims=%d)", host, port, config.dims)
        uvicorn.run(app, host=host, port=port, access_log=False)
