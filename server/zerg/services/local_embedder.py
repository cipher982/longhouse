"""In-process embedding, so recall never waits on a third party.

Recall used to embed the query by calling a hosted API inside the request. That
provider's p50 was fine (~0.4s) and its tail was not: 13.4s and 27.0s measured
against a 5s route budget. The lane could therefore never finish, so it returned
nothing while consuming the whole budget, and the same tail killed the corpus
projector. No timeout tuning fixes a dependency whose p99 exceeds the request.

A local forward pass is not merely faster, it is *bounded*: measured on the
hosted 8-vCPU EPYC at four threads, p50 21.4ms and p99 24.5ms — a 3ms spread.
It also makes recall work without internet, which the product claims and did
not deliver.

Two things here are load-bearing and easy to get wrong:

- **fp16, not int8.** int8 measured 6x slower on that host (151ms p50) because
  Zen 2 has no AVX-512 VNNI, so int8 is emulated rather than accelerated. The
  conventional quantization choice is the wrong one on this silicon.
- **Task prefixes are part of the embedding space.** EmbeddingGemma is trained
  with an asymmetric query/document framing. Query and corpus text must be
  wrapped identically on both sides of any migration or the vectors do not
  compare.
"""

from __future__ import annotations

import asyncio
import base64
import logging
import os
import threading
from collections import deque
from pathlib import Path
from time import monotonic
from typing import TYPE_CHECKING
from typing import Callable
from typing import Protocol

import numpy as np

from zerg.embedding_space import DOCUMENT_PREFIX
from zerg.embedding_space import EMBEDDING_OUTPUT_NAME
from zerg.embedding_space import QUERY_PREFIX

if TYPE_CHECKING:  # pragma: no cover - typing only
    from zerg.models_config import EmbeddingSpaceConfig

logger = logging.getLogger(__name__)

# Measured on the hosted box: 4 threads beat 8 (p99 24.5ms vs 90.5ms).
# Oversubscribing a host that is already serving costs more than the
# parallelism returns, and a bounded count keeps the embedder from starving
# the rest of the process.
EMBED_INTRA_OP_THREADS = int(os.getenv("LONGHOUSE_EMBED_THREADS", "4"))
# EmbeddingGemma's real maximum sequence length. This was 1024, half the
# model's capacity, which cut roughly a third of episodes short for no reason.
# 4096 fails at the ONNX rotary-embedding cache, so 2048 is the ceiling.
EMBED_MAX_TOKENS = int(os.getenv("LONGHOUSE_EMBED_MAX_TOKENS", "2048"))
# ONNX cannot be preempted inside one run. A batch of eight realistic episodes
# held the lane for 300-520 ms on Apple Silicon despite query priority. One
# document per quantum bounds interactive waiting at one document forward pass;
# operators can raise it only when throughput matters more than recall latency.
EMBED_DOCUMENT_MICROBATCH = int(os.getenv("LONGHOUSE_EMBED_DOCUMENT_MICROBATCH", "1"))
# Queries get their own ONNX session (about 1 GiB more for the FP16 model) with
# its own small thread pool, so a query never waits for a document pass. Query
# priority alone still left a query behind the one document in flight: on
# david010 (2026-12-08), with the projector catching up a 3.6k-session backlog
# on a CPU-saturated host, that one pass ran past recall's 3.9 s dense budget
# and the lane failed in bursts. A query is a few dozen tokens; two threads run
# it in tens of milliseconds. 0 falls back to the shared, priority-ordered
# session.
EMBED_QUERY_THREADS = int(os.getenv("LONGHOUSE_EMBED_QUERY_THREADS", "2"))
EMBED_INITIALIZE_RETRY_INITIAL_SECONDS = 1.0
EMBED_INITIALIZE_RETRY_MAX_SECONDS = 30.0


class LocalEmbedderUnavailable(RuntimeError):
    """The model is not loaded. Callers must fail loudly, never return nothing.

    A dense lane that answers with an empty list when its model is missing is
    indistinguishable from one that legitimately found nothing, which is exactly
    how the previous remote lane stayed dead without anyone noticing.

    ``retryable`` distinguishes a cold process (where the shared initializer is
    still working) from a loaded model that rejected its output contract.
    """

    def __init__(self, message: str, *, retryable: bool = False) -> None:
        super().__init__(message)
        self.retryable = retryable


class LocalEmbedder:
    """One process-wide ONNX session shared by the query path and the projector.

    Serialized behind a lock: concurrent sessions would each spawn their own
    intra-op pool and oversubscribe the host, which is the failure the thread
    measurement above already rules out.
    """

    def __init__(self, model_dir: str | Path, *, dims: int) -> None:
        self._model_dir = Path(model_dir)
        self._dims = dims
        self._condition = threading.Condition()
        self._active = False
        self._waiting_queries = 0
        self._session = None
        self._query_session = None
        self._query_lock = threading.Lock()
        self._tokenizer = None
        self._budget_tokenizer = None
        self._embedding_output = 0

    def load(self) -> None:
        import onnxruntime as ort
        from tokenizers import Tokenizer

        options = ort.SessionOptions()
        options.intra_op_num_threads = EMBED_INTRA_OP_THREADS
        options.inter_op_num_threads = 1
        model_path = self._model_dir / "model_fp16.onnx"
        tokenizer_path = self._model_dir / "tokenizer.json"
        if not model_path.is_file() or model_path.is_symlink():
            raise LocalEmbedderUnavailable(f"embedding model missing at {model_path}")
        if not tokenizer_path.is_file() or tokenizer_path.is_symlink():
            raise LocalEmbedderUnavailable(f"embedding tokenizer missing at {tokenizer_path}")
        session = ort.InferenceSession(str(model_path), options, providers=["CPUExecutionProvider"])
        query_session = None
        if EMBED_QUERY_THREADS > 0:
            query_options = ort.SessionOptions()
            query_options.intra_op_num_threads = EMBED_QUERY_THREADS
            query_options.inter_op_num_threads = 1
            query_session = ort.InferenceSession(str(model_path), query_options, providers=["CPUExecutionProvider"])
        tokenizer = Tokenizer.from_file(str(tokenizer_path))
        tokenizer.enable_padding()
        # Kept as a backstop only. Production text is budgeted upstream by
        # `LocalEmbedder.truncate_document`, which preserves head and tail;
        # this truncation keeps the head and would silently drop the rest.
        tokenizer.enable_truncation(max_length=EMBED_MAX_TOKENS)
        # A second, untruncated instance: measuring a budget with a tokenizer
        # that already truncates at that budget always reports "fits".
        budget_tokenizer = Tokenizer.from_file(str(tokenizer_path))
        names = [o.name for o in session.get_outputs()]
        if EMBEDDING_OUTPUT_NAME not in names:
            # Falling back to output 0 would silently embed with whatever tensor
            # happened to come first — plausible-looking numbers from the wrong
            # head, which no test downstream could distinguish from correct ones.
            raise LocalEmbedderUnavailable(f"model exposes no {EMBEDDING_OUTPUT_NAME} output, found {names}")
        self._embedding_output = names.index(EMBEDDING_OUTPUT_NAME)
        self._session = session
        self._query_session = query_session
        self._tokenizer = tokenizer
        self._budget_tokenizer = budget_tokenizer
        logger.info(
            "Local embedder loaded model=%s threads=%d query_threads=%d",
            model_path,
            EMBED_INTRA_OP_THREADS,
            EMBED_QUERY_THREADS if query_session is not None else 0,
        )

    @property
    def dims(self) -> int:
        return self._dims

    @property
    def ready(self) -> bool:
        return self._session is not None

    @property
    def budget_tokenizer(self):
        """The model's tokenizer with truncation off, for measuring a budget."""

        if self._budget_tokenizer is None:
            raise LocalEmbedderUnavailable("embedding model is not loaded")
        return self._budget_tokenizer

    def truncate_document(self, text: str) -> tuple[str, bool]:
        """Cut one episode to what this model will actually read, keeping head and tail.

        The chunker used to budget with tiktoken and the model then re-truncated
        with its own tokenizer, keeping the head. Two tokenizers disagreeing about
        one budget meant the sandwich's tail -- the part of an episode holding the
        outcome -- was cut off before the model saw it, for roughly a third of
        episodes. This makes the model's own tokenizer the single authority, so
        the text the content hash is computed over is the text the model reads.

        The document prefix counts against the budget: it is prepended before
        encoding.
        """

        tokenizer = self.budget_tokenizer
        budget = max(1, EMBED_MAX_TOKENS - len(tokenizer.encode(DOCUMENT_PREFIX).ids))
        ids = tokenizer.encode(text).ids
        if len(ids) <= budget:
            return text, False
        # Same 67/33 split the old sandwich used: an episode opens with the
        # request and closes with the result, and the middle of a long tool-call
        # run is the least distinctive part.
        head = int(budget * 0.67)
        return tokenizer.decode(ids[:head]) + "\n...\n" + tokenizer.decode(ids[-(budget - head) :]), True

    def _acquire_query(self) -> None:
        with self._condition:
            self._waiting_queries += 1
            try:
                while self._active:
                    self._condition.wait()
                self._active = True
            finally:
                self._waiting_queries -= 1

    def _acquire_document_batch(self) -> None:
        with self._condition:
            while self._active or self._waiting_queries:
                self._condition.wait()
            self._active = True

    def _release(self) -> None:
        with self._condition:
            self._active = False
            self._condition.notify_all()

    def _encode(self, texts: list[str]) -> np.ndarray:
        return self._encode_with(self._session, texts)

    def _encode_with(self, session, texts: list[str]) -> np.ndarray:
        if session is None or self._tokenizer is None:
            raise LocalEmbedderUnavailable("embedding model is not loaded")
        encoded = self._tokenizer.encode_batch(texts)
        ids = np.array([e.ids for e in encoded], dtype=np.int64)
        mask = np.array([e.attention_mask for e in encoded], dtype=np.int64)
        out = session.run(None, {"input_ids": ids, "attention_mask": mask})[self._embedding_output]
        vectors = np.asarray(out, dtype="float32")
        if vectors.ndim != 2 or vectors.shape[0] != len(texts):
            raise LocalEmbedderUnavailable(f"model returned invalid embedding shape {vectors.shape}")
        # Truncate then renormalize: Matryoshka dimensions are only valid as a
        # prefix of the full vector, and cosine over an unnormalized prefix is
        # not the similarity the model was trained for.
        if vectors.shape[1] < self._dims:
            raise LocalEmbedderUnavailable(f"model returned {vectors.shape[1]} dims, need at least {self._dims}")
        vectors = vectors[:, : self._dims]
        norms = np.linalg.norm(vectors, axis=1, keepdims=True)
        # A zero or non-finite vector normalizes to something that scores an
        # equal, meaningless similarity against everything — it would rank
        # rather than fail, which is the worst available outcome.
        if not np.isfinite(vectors).all() or float(norms.min()) <= 1e-6:
            raise LocalEmbedderUnavailable("model produced a zero or non-finite embedding")
        return vectors / norms

    def embed_queries(self, texts: list[str]) -> np.ndarray:
        if self._query_session is not None:
            # Its own session and lock: never behind a document pass.
            with self._query_lock:
                return self._encode_with(self._query_session, [QUERY_PREFIX + t for t in texts])
        self._acquire_query()
        try:
            return self._encode([QUERY_PREFIX + t for t in texts])
        finally:
            self._release()

    def embed_documents(self, texts: list[str], *, should_stop: Callable[[], bool] | None = None) -> np.ndarray:
        """Embed corpus text, returning vectors in the caller's order.

        Batches pad to their longest member, so inputs are length-sorted into
        small microbatches and then restored to caller order. The lock is
        released between microbatches so interactive queries can interleave
        with corpus projection. `should_stop` is checked before each
        microbatch; the shared daemon sets it when the caller has gone, so a
        departed tenant's batch stops within one microbatch.
        """

        if not texts:
            return np.zeros((0, self._dims), dtype="float32")
        order = sorted(range(len(texts)), key=lambda i: len(texts[i]))
        restored = np.empty((len(texts), self._dims), dtype="float32")
        microbatch = max(1, EMBED_DOCUMENT_MICROBATCH)
        for start in range(0, len(order), microbatch):
            if should_stop is not None and should_stop():
                raise EmbeddingCancelled("the caller stopped waiting for this batch")
            indices = order[start : start + microbatch]
            # Release between microbatches so an interactive query never waits
            # behind the projector's entire maximum batch.
            self._acquire_document_batch()
            try:
                packed = self._encode([DOCUMENT_PREFIX + texts[index] for index in indices])
            finally:
                self._release()
            restored[indices] = packed
        return restored


class EmbeddingCancelled(RuntimeError):
    """A document batch stopped because its caller is gone."""


class Embedder(Protocol):
    @property
    def dims(self) -> int: ...

    @property
    def ready(self) -> bool: ...

    def truncate_document(self, text: str) -> tuple[str, bool]: ...

    def embed_queries(self, texts: list[str]) -> np.ndarray: ...

    def embed_documents(self, texts: list[str]) -> np.ndarray: ...


class RemoteEmbedder:
    """Stateless client for a host-shared ``longhouse-embedd`` daemon.

    Accepts either an HTTP URL (``http://host:port``) or a Unix domain socket
    URL (``unix:///path/to/embedd.sock``). Never imports ``onnxruntime`` or
    loads model weights into the tenant process.
    """

    def __init__(
        self,
        url: str,
        *,
        dims: int,
        expected_model: str | None = None,
        query_timeout_seconds: float = 10.0,
        document_timeout_seconds: float = 60.0,
    ) -> None:
        import httpx

        raw_url = url.strip()
        if not raw_url:
            raise ValueError("remote embedder URL cannot be empty")
        self._raw_url = raw_url
        self._dims = dims
        self._expected_model = (expected_model or "").strip() or None
        self._query_timeout = query_timeout_seconds
        self._document_timeout = document_timeout_seconds
        self._ready = False
        self._lock = threading.Lock()
        self._health_checked_at = 0.0
        self._health_ready = False
        if raw_url.startswith("unix://"):
            socket_path = raw_url.removeprefix("unix://")
            if not socket_path:
                raise ValueError("unix:// embedder URL must include a socket path")
            transport = httpx.HTTPTransport(uds=socket_path)
            self._client = httpx.Client(base_url="http://longhouse-embedd", transport=transport)
        else:
            self._client = httpx.Client(base_url=raw_url.rstrip("/"))

    @property
    def dims(self) -> int:
        return self._dims

    @property
    def ready(self) -> bool:
        return self._ready

    def close(self) -> None:
        self._ready = False
        self._client.close()

    def load(self) -> None:
        import httpx

        try:
            response = self._client.get("/health", timeout=self._query_timeout)
        except httpx.HTTPError as exc:
            self._ready = False
            raise LocalEmbedderUnavailable(
                f"remote embedder unreachable at {self._raw_url}: {exc}",
                retryable=True,
            ) from exc
        if response.status_code != 200:
            self._ready = False
            raise LocalEmbedderUnavailable(
                f"remote embedder health returned HTTP {response.status_code}",
                retryable=response.status_code >= 500,
            )
        payload = response.json()
        if not isinstance(payload, dict) or payload.get("ready") is not True:
            self._ready = False
            raise LocalEmbedderUnavailable("remote embedder is not ready", retryable=True)
        remote_dims = payload.get("dims")
        if not isinstance(remote_dims, int) or remote_dims < self._dims:
            self._ready = False
            raise LocalEmbedderUnavailable(
                f"remote embedder dims {remote_dims!r} incompatible with required {self._dims}",
                retryable=False,
            )
        remote_model = str(payload.get("model") or "").strip()
        if self._expected_model and remote_model != self._expected_model:
            self._ready = False
            raise LocalEmbedderUnavailable(
                f"remote embedder model {remote_model!r} does not match expected {self._expected_model!r}",
                retryable=False,
            )
        self._ready = True
        logger.info("Remote embedder connected url=%s dims=%d model=%s", self._raw_url, self._dims, remote_model or "unspecified")

    def check_ready(self) -> bool:
        """Check the shared service now rather than reporting a cached connection."""
        import httpx

        with self._lock:
            now = monotonic()
            if now - self._health_checked_at < 5.0:
                return self._health_ready
            try:
                response = self._client.get("/health", timeout=1.0)
                payload = response.json()
                self._health_ready = (
                    response.status_code == 200
                    and isinstance(payload, dict)
                    and payload.get("ready") is True
                    and isinstance(payload.get("dims"), int)
                    and payload["dims"] >= self._dims
                    and (not self._expected_model or payload.get("model") == self._expected_model)
                )
            except (httpx.HTTPError, ValueError):
                self._health_ready = False
            self._health_checked_at = monotonic()
            return self._health_ready

    def _post_json(self, path: str, payload: dict[str, object], *, timeout: float) -> dict[str, object]:
        import httpx

        try:
            response = self._client.post(path, json=payload, timeout=timeout)
        except httpx.HTTPError as exc:
            # A slow answer means the daemon is busy, not gone. Dropping
            # readiness on a document read timeout used to fail every query
            # behind it with "not initialized" until the initializer
            # reconnected. Only a failed connection means it went away.
            if not isinstance(exc, httpx.TimeoutException) or isinstance(exc, httpx.ConnectTimeout):
                self._ready = False
            raise LocalEmbedderUnavailable(f"remote embedder request failed: {exc}", retryable=True) from exc
        if response.status_code == 429 or response.status_code >= 500:
            retryable = True
            detail = f"HTTP {response.status_code}"
            try:
                body = response.json()
                if isinstance(body, dict):
                    if isinstance(body.get("error"), str):
                        detail = body["error"]
                    if isinstance(body.get("retryable"), bool):
                        retryable = body["retryable"]
            except ValueError:
                pass
            if retryable and response.status_code >= 500:
                self._ready = False
            raise LocalEmbedderUnavailable(f"remote embedder error: {detail}", retryable=retryable)
        if response.status_code != 200:
            raise LocalEmbedderUnavailable(
                f"remote embedder rejected request (HTTP {response.status_code}): {response.text[:200]}",
                retryable=False,
            )
        data = response.json()
        if not isinstance(data, dict):
            raise LocalEmbedderUnavailable("remote embedder returned non-object response", retryable=False)
        return data

    def _decode_vectors(self, data: dict[str, object], expected_count: int) -> np.ndarray:
        if expected_count == 0:
            return np.zeros((0, self._dims), dtype="float32")
        dims = data.get("dims")
        count = data.get("count")
        encoded = data.get("vectors_f32_b64")
        if not isinstance(dims, int) or not isinstance(count, int) or not isinstance(encoded, str):
            raise LocalEmbedderUnavailable("remote embedder returned malformed vector payload", retryable=False)
        if count != expected_count or dims < self._dims:
            raise LocalEmbedderUnavailable(
                f"remote embedder returned shape ({count}, {dims}), expected ({expected_count}, >={self._dims})",
                retryable=False,
            )
        raw = base64.b64decode(encoded)
        expected_bytes = count * dims * 4
        if len(raw) != expected_bytes:
            raise LocalEmbedderUnavailable(
                f"remote embedder vector buffer size {len(raw)} != {expected_bytes}",
                retryable=False,
            )
        vectors = np.frombuffer(raw, dtype="<f4").reshape((count, dims))[:, : self._dims].astype("float32", copy=True)
        norms = np.linalg.norm(vectors, axis=1, keepdims=True)
        if not np.isfinite(vectors).all() or float(norms.min()) <= 1e-6:
            raise LocalEmbedderUnavailable("remote embedder produced a zero or non-finite embedding", retryable=False)
        return vectors / norms

    def truncate_document(self, text: str) -> tuple[str, bool]:
        return self.truncate_documents([text])[0]

    def truncate_documents(self, texts: list[str]) -> list[tuple[str, bool]]:
        """Budget episodes in bounded batches using the shared model tokenizer."""
        # Keep the request under the daemon's per-text limit even for a huge
        # episode. Preserve both ends before model-token budgeting so the
        # indexed text and its content hash describe exactly what was sent.
        max_chars = 240 * 1024
        prepared: deque[tuple[str, bool]] = deque()
        for text in texts:
            clipped = len(text) > max_chars
            if clipped:
                head_chars = int((max_chars - 5) * 0.67)
                tail_chars = max_chars - 5 - head_chars
                text = text[:head_chars] + "\n...\n" + text[-tail_chars:]
            prepared.append((text, clipped))
        result: list[tuple[str, bool]] = []
        while prepared:
            batch: list[tuple[str, bool]] = []
            chars = 0
            while prepared and len(batch) < 32 and chars + len(prepared[0][0]) <= 512 * 1024:
                text, clipped = prepared.popleft()
                chars += len(text)
                batch.append((text, clipped))
            data = self._post_json("/v1/truncate", {"texts": [text for text, _ in batch]}, timeout=self._document_timeout)
            items = data.get("items")
            if not isinstance(items, list) or len(items) != len(batch):
                raise LocalEmbedderUnavailable("remote embedder returned invalid truncate batch", retryable=False)
            for item, (_, clipped) in zip(items, batch, strict=True):
                if not isinstance(item, dict) or not isinstance(item.get("text"), str) or not isinstance(item.get("truncated"), bool):
                    raise LocalEmbedderUnavailable("remote embedder returned invalid truncate payload", retryable=False)
                result.append((item["text"], clipped or item["truncated"]))
        return result

    def embed_queries(self, texts: list[str]) -> np.ndarray:
        if not texts:
            return np.zeros((0, self._dims), dtype="float32")
        data = self._post_json("/v1/embed/queries", {"texts": texts}, timeout=self._query_timeout)
        return self._decode_vectors(data, len(texts))

    def embed_documents(self, texts: list[str]) -> np.ndarray:
        if not texts:
            return np.zeros((0, self._dims), dtype="float32")
        data = self._post_json("/v1/embed/documents", {"texts": texts}, timeout=self._document_timeout)
        return self._decode_vectors(data, len(texts))


def configured_remote_embedder_url() -> str | None:
    url = os.getenv("LONGHOUSE_EMBEDDER_URL", "").strip()
    return url or None


_embedder: Embedder | None = None
_initializer_task: asyncio.Task[Embedder] | None = None


def get_local_embedder() -> Embedder:
    """Return the loaded process-wide embedder without starting any work."""

    if _embedder is None or not _embedder.ready:
        raise LocalEmbedderUnavailable("local embedder has not been initialized", retryable=True)
    return _embedder


def initialize_local_embedder(config: "EmbeddingSpaceConfig", model_dir: str | Path) -> LocalEmbedder:
    global _embedder
    embedder = LocalEmbedder(model_dir, dims=config.dims)
    embedder.load()
    _embedder = embedder
    return embedder


def initialize_remote_embedder(config: "EmbeddingSpaceConfig", url: str) -> RemoteEmbedder:
    global _embedder
    embedder = RemoteEmbedder(url, dims=config.dims, expected_model=config.model)
    try:
        embedder.load()
    except BaseException:
        embedder.close()
        raise
    previous = _embedder
    _embedder = embedder
    if isinstance(previous, RemoteEmbedder):
        previous.close()
    return embedder


async def _initialize_local_embedder_once() -> Embedder:
    from zerg.models_config import get_embedding_space_config

    config = get_embedding_space_config()
    remote_url = configured_remote_embedder_url()
    if remote_url:
        return await asyncio.to_thread(initialize_remote_embedder, config, remote_url)

    from zerg.services.embedding_artifact import provision_embedding_artifact

    model_dir = await asyncio.to_thread(provision_embedding_artifact)
    return await asyncio.to_thread(initialize_local_embedder, config, model_dir)


async def _initialize_local_embedder_with_retries() -> Embedder:
    delay = EMBED_INITIALIZE_RETRY_INITIAL_SECONDS
    while True:
        try:
            return await _initialize_local_embedder_once()
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            logger.warning(
                "Local embedding initialization failed; retrying in %.1fs: %s",
                delay,
                exc,
            )
            await asyncio.sleep(delay)
            delay = min(delay * 2, EMBED_INITIALIZE_RETRY_MAX_SECONDS)


def request_local_embedder_initialization() -> None:
    """Start one background initializer owned by the application, not its callers."""

    global _initializer_task
    if _embedder is not None and _embedder.ready:
        return
    if _initializer_task is None or _initializer_task.done():
        _initializer_task = asyncio.create_task(
            _initialize_local_embedder_with_retries(),
            name="local-embedding-initializer",
        )


async def stop_local_embedder_initialization() -> None:
    global _initializer_task
    task = _initializer_task
    if task is None:
        return
    _initializer_task = None
    if not task.done():
        task.cancel()
    await asyncio.gather(task, return_exceptions=True)


async def embed_query(text: str) -> np.ndarray:
    """Embed one query off the event loop.

    A cold query reports the existing unavailable error immediately while a
    shared background initializer prepares the next query. This keeps the
    dense deadline bounded and lets the model load continue after cancellation.
    """

    try:
        embedder = get_local_embedder()
    except LocalEmbedderUnavailable as exc:
        if exc.retryable:
            request_local_embedder_initialization()
        raise
    return (await asyncio.to_thread(embedder.embed_queries, [text]))[0]
