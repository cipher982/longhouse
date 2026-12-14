# Unified Runtime Dockerfile for Longhouse
# Single container serving both frontend (static) and backend (API)
#
# BUILD CONTEXT: repo root
# Example: docker build -f docker/runtime.dockerfile -t longhouse-runtime .
#
# For hosted instances provisioned by control plane.
# Backend serves frontend via StaticFiles mount (no nginx needed).

ARG BUN_VERSION=1.2.20
ARG BUN_SHA256_X64=4e9edc4cba0c7c1623a288be01e53bbde11a4d073f2cf339cab026627858b548
ARG BUN_SHA256_AARCH64=98d2e0b2c09421569172b4d46b6f81378c2dbdd77480ebb27f3989dd4e72e18b

# Every base is digest-pinned (literal FROM lines so Dependabot can bump them).
# The production image is plain python:slim; uv is copied only into the stages
# that build the virtual environment.
FROM ghcr.io/astral-sh/uv:0.12.19@sha256:04d046b13e60d6bcec73cbc5e1cad25d680dea90c8573340950a0ac2d1aef424 AS uv

FROM python:3.12-slim-bookworm@sha256:392307d22300de8b5986851a12d9176dfc0fc073e65bf6523ebd7dcbeb23564e AS python-base

FROM python-base AS python-uv
COPY --from=uv /uv /uvx /usr/local/bin/
# Build the venv on this image's interpreter, the one production runs.
ENV UV_PYTHON_DOWNLOADS=never

# =============================================================================
# Stage 1: Build Frontend
# =============================================================================
FROM python-base AS frontend-builder

ARG TARGETARCH
ARG BUN_VERSION
ARG BUN_SHA256_X64
ARG BUN_SHA256_AARCH64

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl unzip \
    && rm -rf /var/lib/apt/lists/* \
    && case "${TARGETARCH}" in \
        amd64) BUN_ARCH=x64; BUN_SHA256="${BUN_SHA256_X64}" ;; \
        arm64) BUN_ARCH=aarch64; BUN_SHA256="${BUN_SHA256_AARCH64}" ;; \
        *) echo "Unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
      esac \
    && curl -fsSL --retry 3 \
      -o /tmp/bun.zip \
      "https://github.com/oven-sh/bun/releases/download/bun-v${BUN_VERSION}/bun-linux-${BUN_ARCH}.zip" \
    && echo "${BUN_SHA256}  /tmp/bun.zip" | sha256sum -c - \
    && unzip -q /tmp/bun.zip -d /tmp \
    && install -m 0755 "/tmp/bun-linux-${BUN_ARCH}/bun" /usr/local/bin/bun \
    && rm -rf /tmp/bun.zip "/tmp/bun-linux-${BUN_ARCH}"

WORKDIR /app

# Copy the root workspace manifests for dependency caching. Bun resolves the
# root lockfile against every declared workspace (web, e2e) even though
# only web is built in this image.
COPY package.json bun.lock ./
COPY web/package.json ./web/package.json
COPY e2e/package.json ./e2e/package.json

# Every workspace manifest is staged above, so the root lockfile resolves as-is.
RUN bun install --frozen-lockfile

# Copy frontend source. The landing demo's data comes from video/src/demo (a
# path alias, not a workspace) and its terminal fixtures under video/scripts.
COPY web/ ./web/
COPY video/src/ ./video/src/
COPY video/scripts/ ./video/scripts/
WORKDIR /app/web

# Build for production (same-origin mode - no cross-origin API URLs needed)
# The backend will serve both static files and API from the same origin.
# The page names the commit the server reports, from the build identity
# generate_build_identity.py stages (gitignored, so mounted, not copied: a
# build without it still succeeds and the page's identity stays unknown).
RUN --mount=type=bind,source=server/zerg,target=/tmp/zerg-identity \
    LONGHOUSE_BUILD_IDENTITY=/tmp/zerg-identity/build_identity.json bun run build

# =============================================================================
# Stage 1.5: Build pysqlite3 wheel with pinned SQLite amalgamation
# =============================================================================
FROM python-base AS pysqlite-builder

ARG SQLITE_VERSION=3510300
ARG SQLITE_SHA3=581215771b32ea4c4062e6fb9842c4aa43d0a7fb2b6670ff6fa4ebb807781204
ARG PYSQLITE3_VERSION=0.6.0
ARG PYSQLITE3_SHA256=ecf5112b62a4e6c04438957e343fe9672707bd3191f789ecae6c95b226aa6bb6
ARG PYSQLITE3_URL=https://files.pythonhosted.org/packages/fa/84/6e586bef5f6337dee60066eef752c73fa6fcb93c1e7997b550d3105ed4f9/pysqlite3-0.6.0.tar.gz
# setuptools ships bdist_wheel itself and has no dependencies to hash-pin.
ARG SETUPTOOLS_REQUIREMENT="setuptools==84.0.0 --hash=sha256:51a52592b3b99e102b609654876bd65f19f999935166d1352678931132b0c670"

RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential ca-certificates curl openssl \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /tmp
# CFLAGS replaces Python's own -O3 for this build, so without -O2 SQLite
# compiles unoptimized: plain queries 204 vs 112 ms and FTS5 47 vs 19 ms on one
# micro-benchmark, slower than Debian's stdlib 3.40.1. catalogd and searchd
# both run on this module.
RUN echo "${SETUPTOOLS_REQUIREMENT}" > /tmp/build-requirements.txt \
    && pip install --no-cache-dir --require-hashes -r /tmp/build-requirements.txt \
    && curl -fsSLO "https://sqlite.org/2026/sqlite-autoconf-${SQLITE_VERSION}.tar.gz" \
    && test "$(openssl dgst -sha3-256 "sqlite-autoconf-${SQLITE_VERSION}.tar.gz" | awk '{print $2}')" = "${SQLITE_SHA3}" \
    && tar -xzf "sqlite-autoconf-${SQLITE_VERSION}.tar.gz" \
    && curl -fsSL -o "pysqlite3-${PYSQLITE3_VERSION}.tar.gz" "${PYSQLITE3_URL}" \
    && echo "${PYSQLITE3_SHA256}  pysqlite3-${PYSQLITE3_VERSION}.tar.gz" | sha256sum -c - \
    && tar -xzf "pysqlite3-${PYSQLITE3_VERSION}.tar.gz" \
    && cp "sqlite-autoconf-${SQLITE_VERSION}/sqlite3.c" "sqlite-autoconf-${SQLITE_VERSION}/sqlite3.h" "pysqlite3-${PYSQLITE3_VERSION}/" \
    && cd "pysqlite3-${PYSQLITE3_VERSION}" && CFLAGS="-O2 -DSQLITE_ENABLE_DBSTAT_VTAB" python setup.py bdist_wheel \
    && mkdir -p /dist && cp dist/*.whl /dist/

# =============================================================================
# Stage 2: Build the virtual environment (dependencies + the project install)
# =============================================================================
# Layer order is the publish-speed contract (control-plane
# docs/specs/runtime-image-build.md): the production stage stacks the model,
# then this venv, then the code, so a code-only commit republishes only the
# code and web layers (~10 MB), not the ~580 MB model and venv. So this stage
# reads nothing a code-only commit changes: the lockfile, the project metadata
# hatchling turns into the editable install (pyproject.toml, hatch_build.py,
# README.md) and an empty `zerg` package standing in for the source. The
# editable install is a .pth naming /app plus the longhouse-server console
# script; neither depends on the code. Only .venv leaves this stage.
FROM python-uv AS dependencies

ENV UV_COMPILE_BYTECODE=1 UV_LINK_MODE=copy

# Build the venv at /app, the path production runs it from: uv writes absolute
# interpreter paths into console-script shebangs (bin/longhouse-server) and the
# editable install's .pth, so a venv built elsewhere and copied to /app has
# entry points that exit 127.
WORKDIR /app

COPY server/uv.lock server/pyproject.toml ./
RUN uv sync --frozen --no-install-project --no-dev

# The project install and the pysqlite3 wheel (statically links modern SQLite).
COPY server/hatch_build.py server/README.md ./
COPY --from=pysqlite-builder /dist/ /tmp/pysqlite3-dist/
RUN mkdir zerg && touch zerg/__init__.py \
    && uv sync --frozen --no-dev \
    && uv pip install /tmp/pysqlite3-dist/*.whl

# =============================================================================
# Stage 3: Fetch the checksum-pinned embedding model
# =============================================================================
FROM python-base AS embedding-model

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /provision

# Keep this layer independent of the application source. Backend-only changes
# must not redownload a 600MB immutable model or consume Hugging Face rate limit.
COPY server/zerg/__init__.py ./zerg/__init__.py
COPY server/zerg/services/__init__.py ./zerg/services/__init__.py
COPY server/zerg/embedding_space.py ./zerg/embedding_space.py
COPY server/zerg/services/embedding_artifact.py ./zerg/services/embedding_artifact.py
COPY config/models.json /config/models.json

# The production stage copies /out/ to / as a layer of its own. Every entry in
# it, the opt/ and opt/longhouse/ directories included, gets a fixed owner and
# mtime, so rebuilding this stage (after a cache eviction) yields the same
# layer digest, which the registry already holds. /opt/longhouse stays owned
# by longhouse (uid/gid 1000): runtime startup re-verifies the model under a
# lock file it creates there (zerg/services/embedding_artifact.py).
RUN MODELS_CONFIG_PATH=/config/models.json \
    LONGHOUSE_EMBED_MODEL_DIR=/opt/longhouse/embedding-model \
    PYTHONPATH=/provision \
    python -c "from zerg.services.embedding_artifact import provision_embedding_artifact; provision_embedding_artifact()" \
    && mkdir -p /out/opt/longhouse \
    && mv /opt/longhouse/embedding-model /out/opt/longhouse/embedding-model \
    && chown -R 1000:1000 /out/opt/longhouse \
    && find /out -exec touch -h -d @0 {} +

# =============================================================================
# Normalizer: `longhouse-normalizer`, built at this image's commit from only the
# engine modules listed in engine/src/normalizer.rs. The Runtime Host
# runs it to turn stored raw provider records
# into render rows with the same code laptops run (host-normalized-transcripts
# spec). Dependencies build in a layer keyed only by the manifests; cache
# mounts keep the registry and target between builds on the same builder.
# =============================================================================
FROM rust:1-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e AS engine-builder
WORKDIR /src
COPY engine/Cargo.toml engine/Cargo.lock engine/
COPY engine/crates/longhouse-core/Cargo.toml engine/crates/longhouse-core/
COPY .cargo/config.toml .cargo/
# sharing=locked: concurrent image builds on one runner take turns on the
# shared target cache instead of racing inside it.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    mkdir -p engine/src engine/crates/longhouse-core/src \
    && printf '' > engine/crates/longhouse-core/src/lib.rs \
    && printf 'fn main() {}\n' > engine/src/main.rs \
    && cp engine/src/main.rs engine/src/longhouse.rs \
    && cp engine/src/main.rs engine/src/normalizer.rs \
    && CARGO_TARGET_DIR=/src/target cargo build --manifest-path engine/Cargo.toml \
        --locked --profile ci --bin longhouse-normalizer \
    && rm -rf engine/src engine/crates/longhouse-core/src
COPY engine/ engine/
COPY config/native_device_entrypoints.json config/
# build.rs reads the repo-level identity; generate_build_identity.py stages
# the same file into server/zerg/ before the context is sent.
COPY server/zerg/build_identity.json .build/build-identity.json
# The stub crate's outputs must never look fresh against the real sources:
# COPY keeps the context's mtimes, which can predate the stub build, so the
# real sources are touched to be newer than any cached fingerprint.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    find engine -type f \( -name '*.rs' -o -name Cargo.toml \) -exec touch {} + \
    && CARGO_TARGET_DIR=/src/target cargo build --manifest-path engine/Cargo.toml \
        --locked --profile ci --bin longhouse-normalizer \
    && install -D -m 0755 target/ci/longhouse-normalizer /out/longhouse-normalizer

# =============================================================================
# Rust Runtime Host strangler front-end (`longhouse-runtime`).
# Speaks catalogd over pooled LHR2 UDS sockets with zero SQLite ownership conflict.
# =============================================================================
FROM rust:1-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e AS runtime-host-builder
WORKDIR /src
COPY runtime-host/Cargo.toml runtime-host/Cargo.lock runtime-host/
COPY runtime-host/.cargo/config.toml runtime-host/.cargo/
COPY runtime-host/crates/longhouse-catalog-core/Cargo.toml runtime-host/crates/longhouse-catalog-core/
COPY runtime-host/crates/longhouse-catalogd/Cargo.toml runtime-host/crates/longhouse-catalogd/
COPY runtime-host/crates/longhouse-core/Cargo.toml runtime-host/crates/longhouse-core/
COPY runtime-host/crates/longhouse-runtime/Cargo.toml runtime-host/crates/longhouse-runtime/
COPY runtime-host/crates/longhouse-search-core/Cargo.toml runtime-host/crates/longhouse-search-core/
COPY runtime-host/crates/longhouse-searchd/Cargo.toml runtime-host/crates/longhouse-searchd/
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target-rh,sharing=locked \
    mkdir -p runtime-host/crates/longhouse-catalog-core/src \
             runtime-host/crates/longhouse-catalogd/src \
             runtime-host/crates/longhouse-core/src/bin \
             runtime-host/crates/longhouse-runtime/src \
             runtime-host/crates/longhouse-search-core/src \
             runtime-host/crates/longhouse-searchd/src \
    && printf '' > runtime-host/crates/longhouse-catalog-core/src/lib.rs \
    && printf '' > runtime-host/crates/longhouse-catalogd/src/lib.rs \
    && printf '' > runtime-host/crates/longhouse-core/src/lib.rs \
    && printf '' > runtime-host/crates/longhouse-search-core/src/lib.rs \
    && printf '' > runtime-host/crates/longhouse-searchd/src/lib.rs \
    && printf 'fn main() {}\n' > runtime-host/crates/longhouse-catalogd/src/main.rs \
    && printf 'fn main() {}\n' > runtime-host/crates/longhouse-core/src/bin/golden_parity.rs \
    && printf 'fn main() {}\n' > runtime-host/crates/longhouse-runtime/src/main.rs \
    && printf 'fn main() {}\n' > runtime-host/crates/longhouse-searchd/src/main.rs \
    && cd runtime-host && CARGO_TARGET_DIR=/src/target-rh cargo build \
        --locked --profile ci --bin longhouse-runtime --bin longhouse-searchd --bin longhouse-catalogd \
    && cd /src && rm -rf runtime-host/crates/longhouse-catalog-core/src \
                         runtime-host/crates/longhouse-catalogd/src \
                         runtime-host/crates/longhouse-core/src \
                         runtime-host/crates/longhouse-runtime/src \
                         runtime-host/crates/longhouse-search-core/src \
                         runtime-host/crates/longhouse-searchd/src
COPY runtime-host/crates/ runtime-host/crates/
COPY config/tool-tiers.json config/
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target-rh,sharing=locked \
    find runtime-host -type f \( -name '*.rs' -o -name Cargo.toml \) -exec touch {} + \
    && cd runtime-host && CARGO_TARGET_DIR=/src/target-rh cargo build \
        --locked --profile ci --bin longhouse-runtime --bin longhouse-searchd --bin longhouse-catalogd \
    && install -D -m 0755 /src/target-rh/ci/longhouse-runtime /out/longhouse-runtime \
    && install -D -m 0755 /src/target-rh/ci/longhouse-searchd /out/longhouse-searchd \
    && install -D -m 0755 /src/target-rh/ci/longhouse-catalogd /out/longhouse-catalogd \
    && /out/longhouse-runtime --help > /dev/null \
    && /out/longhouse-searchd --help > /dev/null \
    && /out/longhouse-catalogd --help > /dev/null

# =============================================================================
# Stage 4: Production Runtime
# =============================================================================
FROM python-base AS production

# curl serves the HEALTHCHECK. The server is SQLite-only and never shells out
# to git or ssh, and nothing here runs uv or pip: the venv arrives prebuilt
# (without pip).
RUN apt-get update && apt-get install -y --no-install-recommends \
    curl \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && apt-get clean

# Provider CLIs are never installed here. The Runtime Host serves the API and
# web app; the Machine Agent launches and observes provider CLIs on the user's
# own machine, so this image needs no Node.js and no provider binaries.

# Create non-root user. The --link copies below chown by number, so its uid
# and gid must both be 1000.
RUN useradd --create-home --shell /bin/bash --uid 1000 longhouse \
    && test "$(id -u longhouse):$(id -g longhouse)" = "1000:1000"

WORKDIR /app

# Least to most often changed. Each --link COPY is a layer of its own, reused
# from cache (and already in the registry) whenever its source is unchanged,
# whatever changed in the layers before it.
# 1. The model (~480 MB). The build stage downloads and checksum-verifies the
#    exact immutable model; runtime startup verifies the copied bytes again
#    before loading ONNX.
COPY --link --from=embedding-model /out/ /
# 2. The venv (~100 MB): dependencies, pysqlite3 and the editable project install.
COPY --link --chown=1000:1000 --from=dependencies /app/.venv /app/.venv
# 3. Shared config and the shape census.
COPY --link --chown=1000:1000 config/models.json config/model-capabilities.json config/tool-tiers.json config/speed-slos.toml /config/
COPY --link --chown=1000:1000 schemas/transcript_shapes /schemas/transcript_shapes
COPY --link --chown=1000:1000 scripts/qa/transcript_census.py /schemas/transcript_census.py
# 4. The code. build-identity.json is already staged into server/zerg/ by
#    scripts/build/generate_build_identity.py before the Docker build context
#    is sent, so importlib.resources.files("zerg") / "build_identity.json"
#    resolves inside the container with no extra COPY.
COPY --link --chown=1000:1000 server/ /app/
# 5. The frontend dist, where the backend expects it.
COPY --link --chown=1000:1000 --from=frontend-builder /app/web/dist /app/web/dist
COPY --link --from=engine-builder /out/longhouse-normalizer /usr/local/bin/longhouse-normalizer
COPY --link --from=runtime-host-builder /out/longhouse-runtime /usr/local/bin/longhouse-runtime
COPY --link --from=runtime-host-builder /out/longhouse-searchd /usr/local/bin/longhouse-searchd
COPY --link --from=runtime-host-builder /out/longhouse-catalogd /usr/local/bin/longhouse-catalogd
# Prove all Rust binaries run on this base image (glibc, loader), not only in the builders.
RUN echo '{}' | /usr/local/bin/longhouse-normalizer | grep -q '"error":"bad request' \
    && /usr/local/bin/longhouse-runtime --help > /dev/null \
    && /usr/local/bin/longhouse-searchd --help > /dev/null

# Compile the app's bytecode into the image. The root filesystem is read-only
# and PYTHONDONTWRITEBYTECODE is set, so without this every process start
# compiled all ~450 zerg modules from source: about 1 s of the 4 s import on
# david010, paid again by every worker process. unchecked-hash: the image is
# immutable, so imports skip the per-module source check; a dev bind mount over
# /app/zerg hides these caches along with the files they were built from.
RUN /app/.venv/bin/python -m compileall -q -j 0 --invalidation-mode unchecked-hash /app/zerg \
    && test -n "$(find /app/zerg/__pycache__ -name 'main.*.pyc')"

# Create the durable Runtime Host data root. User uploads live below this
# volume; application source remains immutable and replaceable.
RUN mkdir -p /data \
    && chown -R longhouse:longhouse /data \
    && chmod 755 /data

# Entrypoint script (a plain exec wrapper)
COPY --chown=root:root docker/entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh

USER longhouse

# Environment
ENV PATH="/app/.venv/bin:$PATH" \
    PYTHONPATH="/app" \
    PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    MODELS_CONFIG_PATH="/config/models.json" \
    LONGHOUSE_EMBED_MODEL_DIR="/opt/longhouse/embedding-model" \
    LONGHOUSE_RUNTIME_PORT="8000" \
    LONGHOUSE_LOG_FORMAT="json"

# NOTE: this image binds 0.0.0.0, so the public-bind safety gate refuses to
# start when auth is disabled. A public no-auth deployment (e.g. the maintainer's
# demo behind a TLS proxy) must opt in by setting LONGHOUSE_ALLOW_PUBLIC_NO_AUTH=1
# in the *deployment* environment — intentionally NOT baked into the image so a
# pulled image is not public-no-auth by default.

# The console-script entry point must run in the shipped image (its shebang
# names the venv interpreter by absolute path; see the dependencies stage).
# Then the SQLite probe. Its version floor comes from
# zerg.searchd.constants.MIN_SQLITE_VERSION (not a number copied in here) so this
# smoke test can never drift stale against the schema that actually needs it --
# which is exactly how the 2026-09-24 contentless_delete change silently outran
# this assert's old (3, 35, 0) floor until a candidate host crash-looped on it
# two days later. The probe table exercises contentless_delete itself, not a
# plain fts5 table.
RUN longhouse-server --help > /dev/null \
    && python -c "\
import pysqlite3, sys; sys.modules['sqlite3'] = pysqlite3; \
from zerg.searchd.constants import MIN_SQLITE_VERSION; \
v = pysqlite3.sqlite_version; \
parts = tuple(int(x) for x in v.split('.')); \
required = '.'.join(str(p) for p in MIN_SQLITE_VERSION); \
assert parts >= MIN_SQLITE_VERSION, f'SQLite {v} < {required}'; \
conn = pysqlite3.connect(':memory:'); \
conn.execute(\"create virtual table t using fts5(x, content='', contentless_delete=1)\"); \
conn.execute('select count(*) from dbstat').fetchone(); \
assert hasattr(conn, 'set_progress_handler'), 'set_progress_handler unavailable'; \
assert hasattr(conn, 'interrupt'), 'interrupt unavailable'; \
conn.close(); print(f'pysqlite3 OK: SQLite {v} >= {required}, FTS5 contentless_delete + dbstat + progress handler available')"

# Health check — /api/readyz returns 503 on unhealthy (unlike /api/health which always 200s)
HEALTHCHECK --interval=30s --timeout=10s --start-period=60s --retries=3 \
    CMD sh -lc 'curl -f "http://localhost:${LONGHOUSE_RUNTIME_PORT}/api/readyz" || exit 1'

EXPOSE 8000

ENTRYPOINT ["/entrypoint.sh"]
# Start server - serves both API and frontend
# `exec` so the server replaces the shell as PID 1 and receives SIGTERM. A
# shell PID 1 does not forward it: every stop waited out Docker's full stop
# timeout and SIGKILLed the server (20 s of dead time per tenant deploy).
CMD ["sh", "-lc", "exec /app/.venv/bin/python -m zerg.cli.main serve --host 0.0.0.0 --port ${LONGHOUSE_RUNTIME_PORT}"]
