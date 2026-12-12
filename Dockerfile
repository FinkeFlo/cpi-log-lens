# CPI Log Lens — production image: the Rust server (rust/cli, `cpi-log-lens serve`).
# Build context is the repository root:
#   docker build -t cpi-log-lens .
# The Python image is Dockerfile.python (escape hatch until phase 9 of
# docs/superpowers/specs/2026-12-10-desktop-app-design.md).

# ── CSS build stage: pinned standalone tools are not copied to runtime ────────
FROM debian:bookworm-slim AS css-builder
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY scripts/build-css.sh scripts/tailwind.input.css ./scripts/
COPY frontend/index.html ./frontend/index.html
COPY frontend/js/ ./frontend/js/
ENV CSS_TOOL_CACHE=/opt/tailwind
RUN chmod +x scripts/build-css.sh \
 && scripts/build-css.sh --output frontend/tailwind.css

# ── Rust build stage ──────────────────────────────────────────────────────────
# Debian 12 like the runtime image below (the binary links glibc dynamically). Bump the Rust version here
# together with `rust-version` in rust/Cargo.toml when it needs to.
FROM rust:1.97-bookworm AS rust-builder
ENV CARGO_TERM_COLOR=never \
    CARGO_INCREMENTAL=0
WORKDIR /build/rust

# 1. Dependencies only: manifests and the lock file with empty stand-ins for the sources. This layer holds the
#    expensive part (DuckDB is compiled from C++ here) and is reused as long as Cargo.lock and the manifests are
#    unchanged. It is a layer, not a cache mount, so that CI's layer cache can carry it (cache mounts are not
#    exported). `desktop` is a workspace member: its manifest must exist, but the Tauri dependencies are only
#    built on macOS and Windows.
COPY rust/Cargo.toml rust/Cargo.lock ./
COPY rust/server/Cargo.toml server/Cargo.toml
COPY rust/cli/Cargo.toml cli/Cargo.toml
COPY rust/desktop/Cargo.toml desktop/Cargo.toml
RUN mkdir server/src cli/src desktop/src \
 && touch server/src/lib.rs desktop/src/lib.rs \
 && echo 'fn main() {}' > cli/src/main.rs
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    cargo build --release --locked -p cpi-log-lens

# 2. The sources. The server crate embeds a few files of the Python backend (the shared SQL migrations and the
#    synthetic sample log, see rust/server/src/db/migrations.rs and cpi/fake.rs), two directories up from rust/.
COPY backend/mock/trace_sample.log /build/backend/mock/trace_sample.log
COPY backend/app/migrations/ /build/backend/app/migrations/
COPY rust/ ./
# COPY keeps the mtimes of the files, which can be older than the stand-ins compiled above: cargo would then keep
# the stand-ins. Touching the sources makes it rebuild exactly the workspace crates.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    find server/src cli/src -name '*.rs' -exec touch {} + \
 && cargo build --release --locked -p cpi-log-lens

# ── Runtime ───────────────────────────────────────────────────────────────────
# Debian 12 slim, like the build stage (the binary links glibc dynamically). Needs libstdc++ (DuckDB is C++) and the
# CA certificates (reqwest reads those of the operating system for the HTTPS calls to CPI); nothing else.
# Not distroless: its packages lag behind Debian's security updates (when this was written Trivy reported fixable HIGH
# findings in its libc6 and libssl3), while the `apt-get upgrade` below has them: the Trivy gate in CI and release.
FROM debian:bookworm-slim
ARG VERSION=0.0.0-dev
ARG REVISION=unknown
LABEL org.opencontainers.image.title="CPI Log Lens" \
      org.opencontainers.image.description="Self-hosted tool to fetch, store and search SAP Cloud Integration logs" \
      org.opencontainers.image.source="https://github.com/FinkeFlo/cpi-log-lens" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}"

# Security updates for the Debian base packages (the slim base image lags behind), the two runtime libraries, then an
# unprivileged user that can only write /data.
RUN apt-get update \
 && apt-get upgrade -y --no-install-recommends \
 && apt-get install -y --no-install-recommends ca-certificates libstdc++6 \
 && rm -rf /var/lib/apt/lists/*
RUN groupadd --system --gid 10001 app \
 && useradd --system --uid 10001 --gid app --home-dir /app --shell /usr/sbin/nologin app \
 && mkdir -p /data /config \
 && chown app:app /data

COPY --from=rust-builder /build/rust/target/release/cpi-log-lens /usr/local/bin/cpi-log-lens
COPY frontend/ /app/frontend/
COPY --from=css-builder /build/frontend/tailwind.css /app/frontend/tailwind.css

ENV APP_VERSION=${VERSION} \
    DB_PATH=/data/cpi_logs.duckdb \
    LOGS_DIR=/data/logs \
    TENANTS_CONFIG=/config/tenants.jsonc \
    FRONTEND_DIR=/app/frontend \
    # glibc creates up to 8 malloc arenas per CPU; with DuckDB's worker threads the fragmented heap grew far beyond
    # memory_limit (seen with the Python backend, which has the same C++ engine). Two keep RSS close to it.
    MALLOC_ARENA_MAX=2

WORKDIR /app
USER app:app
VOLUME ["/data"]
EXPOSE 8080

# Liveness only (no database access). `healthcheck` is a subcommand of the binary because this image has no curl or
# Python. Docker marks a hanging app unhealthy; it does not restart it.
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
  CMD ["/usr/local/bin/cpi-log-lens", "healthcheck", "--port", "8080"]

# The server is PID 1 (exec form, no shell wrapper): SIGTERM from `docker stop` reaches it, it cancels a running fetch and
# closes the database, and a crashed server ends the container so that the restart policy brings it back.
ENTRYPOINT ["/usr/local/bin/cpi-log-lens"]
CMD ["serve", "--host", "0.0.0.0", "--port", "8080"]
