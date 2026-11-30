# OpenProject RS - Multi-stage Dockerfile
# Optimized for small image size and fast builds

# =============================================================================
# Stage 1: Build
# =============================================================================
# The toolchain comes from rust-toolchain.toml (1.100.1), copied below: rustup in
# the base image installs that exact channel on the first cargo call, so the
# build follows the pin even while no `rust:1.100.1-*` image is published (the
# newest official image is 1.100.0). The base only needs to be close enough
# that the install is small.
FROM rust:1.100-slim-bookworm AS builder

# Install build dependencies. `git` lets cargo fetch the AdaWorldAPI git
# dependencies (OGAR, a2ui-rs, lance-graph, ndarray, ...) with the system git
# client; they are public, so no credentials are used or needed.
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libssl-dev \
    git \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*
ENV CARGO_NET_GIT_FETCH_WITH_CLI=true

WORKDIR /app

# Copy the whole workspace. The previous per-crate dummy-lib.rs cache
# scaffolding hardcoded a 16-crate list that drifted out of sync with the
# 24 workspace members (op-generated, op-canon, op-codegen-*, op-surreal-ast,
# ruff_openproject were all missing → the toml-only cache layer was already
# broken). A single COPY is correct and drift-proof; Railway's layer cache
# still skips this step when nothing under the build context changed.
#
# There is no Cargo.lock in the repository (it is gitignored on purpose: the
# workspace compiles from the latest resolution, commit 27f2c1b), so only
# Cargo.toml is copied. Copying Cargo.lock would fail on a fresh clone.
COPY Cargo.toml rust-toolchain.toml ./
# Install the pinned toolchain in its own layer, so a source change does not
# download it again.
RUN rustup show active-toolchain || rustup toolchain install
COPY crates/ crates/
# The crypto backends cfgs (curve25519_dalek_backend="serial", poly1305_force_soft)
# live in .cargo/config.toml; without it the image would build the AVX2 backends.
COPY .cargo/ .cargo/

# SQLx is used in *offline* mode (no DB reachable at build time). The query
# metadata is embedded via `sqlx::migrate!`, which is compile-time-checked
# against the checked-in ./crates/op-db/migrations, not a live DB.
ENV SQLX_OFFLINE=true

# Build the server binary (release) and strip its debug symbols.
RUN cargo build --release --package op-server \
    && strip target/release/openproject-server

# =============================================================================
# Stage 2: Runtime
# =============================================================================
FROM debian:bookworm-slim AS runtime

# Install runtime dependencies
RUN apt-get update && apt-get install -y \
    ca-certificates \
    libssl3 \
    curl \
    tini \
    && rm -rf /var/lib/apt/lists/*

# Create non-root user
RUN useradd -m -u 1000 -s /bin/bash openproject

WORKDIR /app

# Copy binary from builder
COPY --from=builder /app/target/release/openproject-server /app/openproject-server

# Create directories for attachments and logs
RUN mkdir -p /var/openproject/assets /var/log/openproject && \
    chown -R openproject:openproject /var/openproject /var/log/openproject /app

# Switch to non-root user
USER openproject

# Environment defaults
ENV RUST_LOG=info,op_server=debug,op_api=debug \
    HOST=0.0.0.0 \
    PORT=8080 \
    OPENPROJECT_ATTACHMENTS_STORAGE_PATH=/var/openproject/assets

# Expose port
EXPOSE 8080

# Container LIVENESS probe — `/health` is the plain "is the process up" string.
# This is intentionally NOT `/health/ready`: readiness (DB reachability) is
# Railway's job via `railway.toml` healthcheckPath, and coupling container
# liveness to the DB would make the container restart-loop during a transient
# DB blip instead of staying up to serve `/health/ready` = not-ready.
# It probes `$PORT`, the port the server binds when Railway injects one, and
# falls back to 8080 for a local `docker run`.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS "http://localhost:${PORT:-8080}/health" || exit 1

# Use tini as init process for proper signal handling
ENTRYPOINT ["/usr/bin/tini", "--"]

# Run the server
CMD ["/app/openproject-server"]
