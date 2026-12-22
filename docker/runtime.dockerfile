# Unified Runtime Dockerfile for Longhouse (Pure-Rust, Zero-Python)
# Single container serving both frontend (static) and backend (API) via `longhouse-server`.
#
# BUILD CONTEXT: repo root
# Example: docker build -f docker/runtime.dockerfile -t longhouse-runtime .
#
# For hosted instances provisioned by control plane.
# Rust Runtime Host serves frontend assets directly (no nginx, no Python).

ARG BUN_VERSION=1.2.20
ARG BUN_SHA256_X64=4e9edc4cba0c7c1623a288be01e53bbde11a4d073f2cf339cab026627858b548
ARG BUN_SHA256_AARCH64=98d2e0b2c09421569172b4d46b6f81378c2dbdd77480ebb27f3989dd4e72e18b

ARG ORT_VERSION=1.22.0
ARG ORT_SHA256_AMD64=8344d55f93d5bc5021ce342db50f62079daf39aaafb5d311a451846228be49b3
ARG ORT_SHA256_ARM64=bb76395092d150b52c7092dc6b8f2fe4d80f0f3bf0416d2f269193e347e24702

# Every base is digest-pinned (literal FROM lines so Dependabot can bump them).
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS debian-base

# =============================================================================
# Stage 1: Build Frontend
# =============================================================================
FROM debian-base AS frontend-builder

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

# Every workspace manifest is staged above so the root lockfile resolves as-is,
# while --filter zerg-frontend-web skips installing e2e/ Playwright packages.
RUN bun install --frozen-lockfile --filter zerg-frontend-web

# Copy frontend source. The landing demo's data comes from video/src/demo (a
# path alias, not a workspace) and its terminal fixtures under video/scripts.
COPY web/ ./web/
COPY video/src/ ./video/src/
COPY video/scripts/ ./video/scripts/
WORKDIR /app/web

# Build for production (same-origin mode - no cross-origin API URLs needed).
# The page names the commit the server reports, from the build identity
# generate_build_identity.py stages (gitignored, so mounted, not copied: a
# build without it still succeeds and the page's identity stays unknown).
RUN --mount=type=bind,source=server/zerg,target=/tmp/zerg-identity \
    LONGHOUSE_BUILD_IDENTITY=/tmp/zerg-identity/build_identity.json bun run build

# =============================================================================
# Stage 2: Fetch the checksum-pinned embedding model (Zero-Python)
# =============================================================================
FROM debian-base AS embedding-model

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl jq \
    && rm -rf /var/lib/apt/lists/*

# Keep this layer independent of application source. Code-only changes must not
# redownload the ~600 MB immutable model or consume Hugging Face rate limit.
COPY config/models.json /config/models.json

# Download every pinned model file from Hugging Face, verifying exact byte count
# and SHA-256 against config/models.json. Files are flattened by basename into
# /out/opt/longhouse/embedding-model/ so LONGHOUSE_EMBED_MODEL_DIR resolves
# model_fp16.onnx, model_fp16.onnx_data, and tokenizer.json directly (matching
# runtime-host/crates/longhouse-runtime/src/embedder.rs).
# Fixed owner and mtime keep the layer digest deterministic across rebuilds.
RUN set -eu; \
    repo="$(jq -er '.embedding.default.artifact.repository' /config/models.json)"; \
    rev="$(jq -er '.embedding.default.artifact.revision' /config/models.json)"; \
    dest="/out/opt/longhouse/embedding-model"; \
    mkdir -p "${dest}"; \
    jq -er '.embedding.default.artifact.files[] | [.path, (.bytes | tostring), .sha256] | @tsv' \
      /config/models.json > /tmp/embedding-files.tsv; \
    test -s /tmp/embedding-files.tsv; \
    tab="$(printf '\t')"; \
    while IFS="${tab}" read -r rel_path expected_bytes expected_sha; do \
      name="$(basename "${rel_path}")"; \
      target="${dest}/${name}"; \
      url="https://huggingface.co/${repo}/resolve/${rev}/${rel_path}"; \
      curl -fsSL --retry 5 --retry-all-errors --connect-timeout 30 --max-time 600 \
        -A "Longhouse embedding artifact provisioner" \
        -o "${target}" "${url}"; \
      actual_bytes="$(stat -c '%s' "${target}")"; \
      if [ "${actual_bytes}" != "${expected_bytes}" ]; then \
        echo "Byte size mismatch for ${name}: got ${actual_bytes}, expected ${expected_bytes}" >&2; \
        exit 1; \
      fi; \
      echo "${expected_sha}  ${target}" | sha256sum -c -; \
    done < /tmp/embedding-files.tsv; \
    rm -f /tmp/embedding-files.tsv; \
    test -f "${dest}/model_fp16.onnx" && test ! -L "${dest}/model_fp16.onnx"; \
    test -f "${dest}/tokenizer.json" && test ! -L "${dest}/tokenizer.json"; \
    chown -R 1000:1000 /out/opt/longhouse; \
    find /out -exec touch -h -d @0 {} +

# =============================================================================
# Stage 3: Fetch checksum-pinned Microsoft ONNX Runtime C library
# =============================================================================
FROM debian-base AS onnxruntime-lib

ARG TARGETARCH
ARG ORT_VERSION
ARG ORT_SHA256_AMD64
ARG ORT_SHA256_ARM64

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && case "${TARGETARCH}" in \
        amd64) ORT_ARCH=x64; ORT_SHA256="${ORT_SHA256_AMD64}" ;; \
        arm64) ORT_ARCH=aarch64; ORT_SHA256="${ORT_SHA256_ARM64}" ;; \
        *) echo "Unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
      esac \
    && ORT_TGZ="onnxruntime-linux-${ORT_ARCH}-${ORT_VERSION}.tgz" \
    && curl -fsSL --retry 5 --retry-all-errors \
      -o "/tmp/${ORT_TGZ}" \
      "https://github.com/microsoft/onnxruntime/releases/download/v${ORT_VERSION}/${ORT_TGZ}" \
    && echo "${ORT_SHA256}  /tmp/${ORT_TGZ}" | sha256sum -c - \
    && mkdir -p /tmp/ort /out/usr/local/lib \
    && tar -xzf "/tmp/${ORT_TGZ}" -C /tmp/ort \
    && cp -a /tmp/ort/onnxruntime-linux-*/lib/libonnxruntime.so* /out/usr/local/lib/ \
    && if [ ! -e /out/usr/local/lib/libonnxruntime.so ]; then \
         ln -s "libonnxruntime.so.${ORT_VERSION}" /out/usr/local/lib/libonnxruntime.so; \
       fi \
    && test -e /out/usr/local/lib/libonnxruntime.so \
    && rm -rf "/tmp/${ORT_TGZ}" /tmp/ort \
    && find /out -exec touch -h -d @0 {} +

# =============================================================================
# Stage 4: Normalizer (`longhouse-normalizer`)
# Built at this image's commit from only the engine modules listed in
# engine/src/normalizer.rs. Dependencies build in a layer keyed only by the
# manifests; cache mounts keep the registry and target between builds.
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
# Stage 5: Pure-Rust Runtime Host (`longhouse-server`,
# `longhouse-searchd`, `longhouse-catalogd`) with local ONNX embedder enabled
# =============================================================================
FROM rust:1-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e AS runtime-host-builder
WORKDIR /src
COPY runtime-host/Cargo.toml runtime-host/Cargo.lock runtime-host/
COPY runtime-host/.cargo/config.toml runtime-host/.cargo/
COPY runtime-host/crates/longhouse-catalog-core/Cargo.toml runtime-host/crates/longhouse-catalog-core/
COPY runtime-host/crates/longhouse-catalogd/Cargo.toml runtime-host/crates/longhouse-catalogd/
COPY runtime-host/crates/longhouse-core/Cargo.toml runtime-host/crates/longhouse-core/
COPY runtime-host/crates/longhouse-runtime/Cargo.toml runtime-host/crates/longhouse-runtime/
COPY runtime-host/crates/longhouse-pack/Cargo.toml runtime-host/crates/longhouse-pack/
COPY runtime-host/crates/longhouse-pack/build.rs runtime-host/crates/longhouse-pack/
COPY runtime-host/crates/longhouse-pack/encoder156/ runtime-host/crates/longhouse-pack/encoder156/
COPY runtime-host/crates/longhouse-search-core/Cargo.toml runtime-host/crates/longhouse-search-core/
COPY runtime-host/crates/longhouse-searchd/Cargo.toml runtime-host/crates/longhouse-searchd/
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target-rh,sharing=locked \
    set -eu; \
    mkdir -p runtime-host/crates/longhouse-catalog-core/src \
             runtime-host/crates/longhouse-catalogd/src \
             runtime-host/crates/longhouse-core/src/bin \
             runtime-host/crates/longhouse-runtime/src \
             runtime-host/crates/longhouse-pack/src \
             runtime-host/crates/longhouse-search-core/src \
             runtime-host/crates/longhouse-searchd/src; \
    printf '' > runtime-host/crates/longhouse-catalog-core/src/lib.rs; \
    printf '' > runtime-host/crates/longhouse-catalogd/src/lib.rs; \
    printf '' > runtime-host/crates/longhouse-core/src/lib.rs; \
    printf '' > runtime-host/crates/longhouse-pack/src/lib.rs; \
    printf '' > runtime-host/crates/longhouse-search-core/src/lib.rs; \
    printf '' > runtime-host/crates/longhouse-searchd/src/lib.rs; \
    printf 'fn main() {}\n' > runtime-host/crates/longhouse-core/src/bin/golden_parity.rs; \
    for manifest in runtime-host/crates/*/Cargo.toml; do \
      crate_dir="$(dirname "${manifest}")"; \
      (grep -E '^[[:space:]]*path[[:space:]]*=' "${manifest}" || true) \
        | sed -E 's/^[^"]*"([^"]+)".*/\1/' \
        | while IFS= read -r rel; do \
            [ -n "${rel}" ] || continue; \
            mkdir -p "$(dirname "${crate_dir}/${rel}")"; \
            case "${rel}" in \
              *lib.rs) printf '' > "${crate_dir}/${rel}" ;; \
              *) printf 'fn main() {}\n' > "${crate_dir}/${rel}" ;; \
            esac; \
          done; \
    done; \
    if ! grep -q 'name = "longhouse-server"' runtime-host/crates/longhouse-runtime/Cargo.toml; then \
      mkdir -p runtime-host/crates/longhouse-runtime/src/bin; \
      printf 'fn main() {}\n' > runtime-host/crates/longhouse-runtime/src/bin/longhouse-server.rs; \
    fi; \
    cd runtime-host; \
    CARGO_TARGET_DIR=/src/target-rh cargo build \
      --locked --profile ci \
      -p longhouse-runtime -p longhouse-searchd -p longhouse-catalogd -p longhouse-pack \
      --features longhouse-runtime/local-embedder \
      --bin longhouse-server --bin longhouse-searchd --bin longhouse-catalogd; \
    cd /src; \
    rm -rf runtime-host/crates/longhouse-catalog-core/src \
           runtime-host/crates/longhouse-catalogd/src \
           runtime-host/crates/longhouse-core/src \
           runtime-host/crates/longhouse-runtime/src \
           runtime-host/crates/longhouse-pack/src \
           runtime-host/crates/longhouse-search-core/src \
           runtime-host/crates/longhouse-searchd/src
# One cargo invocation for every binary: a second one selects features differently and recompiles all of our crates.
COPY runtime-host/crates/ runtime-host/crates/
COPY config/tool-tiers.json config/speed-slos.toml config/
# The input router compiles in which slash commands run mid-turn.
COPY server/zerg/config/managed_provider_contracts.json server/zerg/config/
# The shape canary compiles in the catalogs of the providers it classifies.
COPY schemas/transcript_shapes/claude.json schemas/transcript_shapes/codex.json schemas/transcript_shapes/omp.json schemas/transcript_shapes/pi.json schemas/transcript_shapes/
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target-rh,sharing=locked \
    find runtime-host -type f \( -name '*.rs' -o -name Cargo.toml \) -exec touch {} + \
    && cd runtime-host \
    && CARGO_TARGET_DIR=/src/target-rh cargo build \
        --locked --profile ci \
        -p longhouse-runtime -p longhouse-searchd -p longhouse-catalogd -p longhouse-pack \
        --features longhouse-runtime/local-embedder \
        --bin longhouse-server --bin longhouse-searchd --bin longhouse-catalogd \
        --bin longhouse-pack --bin longhouse-compact \
    && install -D -m 0755 /src/target-rh/ci/longhouse-server /out/longhouse-server \
    && install -D -m 0755 /src/target-rh/ci/longhouse-searchd /out/longhouse-searchd \
    && install -D -m 0755 /src/target-rh/ci/longhouse-catalogd /out/longhouse-catalogd \
    && install -D -m 0755 /src/target-rh/ci/longhouse-pack /out/longhouse-pack \
    && install -D -m 0755 /src/target-rh/ci/longhouse-compact /out/longhouse-compact \
    && /out/longhouse-server --help > /dev/null \
    && /out/longhouse-searchd --help > /dev/null \
    && /out/longhouse-catalogd --help > /dev/null

# =============================================================================
# Stage 6: Production Runtime (Zero-Python Debian Slim + Rust Binaries + ORT)
# =============================================================================
FROM debian-base AS production

# curl serves the HEALTHCHECK, ca-certificates provides TLS roots, and
# libstdc++6 is required by libonnxruntime.so. Zero Python, zero Node.js.
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    libstdc++6 \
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
# 1. The pinned embedding model (~608 MB).
COPY --link --from=embedding-model /out/ /
# 2. The pinned ONNX Runtime C shared library (~15 MB).
COPY --link --from=onnxruntime-lib /out/ /
RUN ldconfig
# 3. Shared runtime config.
COPY --link --chown=1000:1000 config/models.json config/model-capabilities.json config/tool-tiers.json /config/
# 4. The frontend dist, where routes_health::resolve_frontend_dist_dir() expects it.
COPY --link --chown=1000:1000 --from=frontend-builder /app/web/dist /app/web/dist
# 5. Build identity staged by scripts/build/generate_build_identity.py.
COPY --link --chown=1000:1000 server/zerg/build_identity.json /app/build_identity.json
# 6. Compiled Rust binaries.
COPY --link --from=engine-builder /out/longhouse-normalizer /usr/local/bin/longhouse-normalizer
COPY --link --from=runtime-host-builder /out/longhouse-pack /usr/local/bin/longhouse-pack
COPY --link --from=runtime-host-builder /out/longhouse-compact /usr/local/bin/longhouse-compact
COPY --link --from=runtime-host-builder /out/longhouse-server /usr/local/bin/longhouse-server
COPY --link --from=runtime-host-builder /out/longhouse-searchd /usr/local/bin/longhouse-searchd
COPY --link --from=runtime-host-builder /out/longhouse-catalogd /usr/local/bin/longhouse-catalogd

# Entrypoint script (a plain exec wrapper)
COPY --chown=root:root docker/entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh \
    && ln -sf /usr/local/bin/longhouse-server /usr/local/bin/longhouse-runtime

# Create the durable Runtime Host data root and symlink /app/zerg/build_identity.json
# so routes_health.rs locates the staged build identity via either candidate path.
RUN mkdir -p /data /app/zerg \
    && ln -sf /app/build_identity.json /app/zerg/build_identity.json \
    && chown -R longhouse:longhouse /data /app/zerg \
    && chmod 700 /data

USER longhouse

# Environment
ENV MODELS_CONFIG_PATH="/config/models.json" \
    LONGHOUSE_EMBED_MODEL_DIR="/opt/longhouse/embedding-model" \
    ORT_DYLIB_PATH="/usr/local/lib/libonnxruntime.so" \
    FRONTEND_DIST_DIR="/app/web/dist" \
    LONGHOUSE_BUILD_IDENTITY="/app/build_identity.json" \
    LONGHOUSE_NORMALIZER_BIN="/usr/local/bin/longhouse-normalizer" \
    LONGHOUSE_RUNTIME_PORT="8000" \
    LONGHOUSE_DATA_DIR="/data" \
    DATA_DIR="/data"

# NOTE: this image binds 0.0.0.0, so the public-bind safety gate refuses to
# start when auth is disabled. A public no-auth deployment (e.g. the maintainer's
# demo behind a TLS proxy) must opt in by setting LONGHOUSE_ALLOW_PUBLIC_NO_AUTH=1
# in the *deployment* environment — intentionally NOT baked into the image so a
# pulled image is not public-no-auth by default.

# Build-time assertions:
# 1. Hard zero-Python guarantee in the production image.
# 2. Prove every Rust binary loads cleanly against this base image's glibc/loader
#    and bundled SQLite satisfies FTS5/contentless_delete/dbstat requirements.
RUN test ! -x /usr/bin/python3 && test ! -x /usr/bin/python \
    && echo '{}' | /usr/local/bin/longhouse-normalizer | grep -q '"error":"bad request' \
    && /usr/local/bin/longhouse-pack --help > /dev/null \
    && /usr/local/bin/longhouse-compact --help > /dev/null \
    && /usr/local/bin/longhouse-server --help > /dev/null \
    && /usr/local/bin/longhouse-server version --json \
    && /usr/local/bin/longhouse-server db sqlite-check \
    && /usr/local/bin/longhouse-runtime --help > /dev/null \
    && /usr/local/bin/longhouse-searchd --help > /dev/null \
    && /usr/local/bin/longhouse-catalogd --help > /dev/null

# Health check — /api/readyz returns 503 on unhealthy (unlike /api/health which always 200s)
HEALTHCHECK --interval=30s --timeout=10s --start-period=60s --retries=3 \
    CMD sh -lc 'curl -f "http://localhost:${LONGHOUSE_RUNTIME_PORT}/api/readyz" || exit 1'

EXPOSE 8000

ENTRYPOINT ["/entrypoint.sh"]
# Start server - serves both API and frontend
# `exec` so the server replaces the shell as PID 1 and receives SIGTERM. A
# shell PID 1 does not forward it: every stop waited out Docker's full stop
# timeout and SIGKILLed the server (20 s of dead time per tenant deploy).
CMD ["sh", "-lc", "exec /usr/local/bin/longhouse-server serve --host 0.0.0.0 --port ${LONGHOUSE_RUNTIME_PORT}"]
