"""Stateless HTTP/UDS server wrapping a single shared ``LocalEmbedder``."""

from __future__ import annotations

import asyncio
import base64
import logging
import os
import stat
from pathlib import Path
from typing import Any

from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import JSONResponse
from starlette.routing import Route

from zerg.services.local_embedder import EMBED_MAX_TOKENS
from zerg.services.local_embedder import LocalEmbedder
from zerg.services.local_embedder import LocalEmbedderUnavailable

logger = logging.getLogger(__name__)

MAX_BATCH_TEXTS = 512
MAX_BODY_BYTES = 8 * 1024 * 1024  # 8 MiB


async def _read_json_body(request: Request) -> dict[str, Any]:
    raw = await request.body()
    if len(raw) > MAX_BODY_BYTES:
        raise ValueError(f"request body exceeds {MAX_BODY_BYTES} bytes")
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
    for item in texts:
        if not isinstance(item, str):
            raise ValueError("every entry in 'texts' must be a string")
    return texts


def create_embedd_app(embedder: LocalEmbedder, *, model_name: str = "") -> Starlette:
    """Build the Starlette ASGI app serving one shared ``LocalEmbedder``."""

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
        except ValueError as exc:
            return JSONResponse({"error": str(exc)}, status_code=400)
        if not embedder.ready:
            return JSONResponse({"error": "embedding model is not loaded", "retryable": True}, status_code=503)
        if not texts:
            return JSONResponse({"dims": embedder.dims, "count": 0, "vectors_f32_b64": ""})
        try:
            vectors = await asyncio.to_thread(embedder.embed_queries, texts)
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
        except ValueError as exc:
            return JSONResponse({"error": str(exc)}, status_code=400)
        if not embedder.ready:
            return JSONResponse({"error": "embedding model is not loaded", "retryable": True}, status_code=503)
        if not texts:
            return JSONResponse({"dims": embedder.dims, "count": 0, "vectors_f32_b64": ""})
        try:
            vectors = await asyncio.to_thread(embedder.embed_documents, texts)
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
        except ValueError as exc:
            return JSONResponse({"error": str(exc)}, status_code=400)
        if "texts" in payload:
            try:
                texts = _extract_texts(payload)
            except ValueError as exc:
                return JSONResponse({"error": str(exc)}, status_code=400)
            try:
                items = await asyncio.to_thread(
                    lambda: [
                        {"text": out_text, "truncated": was_truncated}
                        for out_text, was_truncated in (embedder.truncate_document(t) for t in texts)
                    ]
                )
            except LocalEmbedderUnavailable as exc:
                return JSONResponse({"error": str(exc), "retryable": exc.retryable}, status_code=503)
            return JSONResponse({"items": items})

        text = payload.get("text")
        if not isinstance(text, str):
            return JSONResponse({"error": "'text' must be a string"}, status_code=400)
        try:
            out_text, was_truncated = await asyncio.to_thread(embedder.truncate_document, text)
        except LocalEmbedderUnavailable as exc:
            return JSONResponse({"error": str(exc), "retryable": exc.retryable}, status_code=503)
        return JSONResponse({"text": out_text, "truncated": was_truncated})

    return Starlette(
        routes=[
            Route("/health", health, methods=["GET"]),
            Route("/v1/embed/queries", embed_queries, methods=["POST"]),
            Route("/v1/embed/documents", embed_documents, methods=["POST"]),
            Route("/v1/truncate", truncate, methods=["POST"]),
        ]
    )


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
