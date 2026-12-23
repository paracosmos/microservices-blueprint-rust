# syntax=docker/dockerfile:1
#
# One Dockerfile for every service. Pick the binary with build args:
#
#   docker build -f deploy/docker/Dockerfile \
#     --build-arg PACKAGE=user-app --build-arg BIN=user -t mbr-user .
#
# PACKAGE / BIN pairs: user-app/user, board-app/board. The edge proxy is
# Envoy and has its own image (deploy/envoy).
#
# The image targets linux/amd64 (fly.io and most clusters). On Apple Silicon,
# build with `--platform linux/amd64` (Rosetta emulation), or let `fly deploy`
# use fly's remote builder, which is amd64 already.

ARG RUST_VERSION=1.100.1

# cargo-chef caches dependency builds in their own layer, so a code change
# does not rebuild every crate.
FROM rust:${RUST_VERSION}-trixie AS chef
RUN cargo install cargo-chef --locked --version 0.1.78
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
ARG PACKAGE
ARG BIN
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json -p "${PACKAGE}"
COPY . .
RUN cargo build --release --locked -p "${PACKAGE}" --bin "${BIN}" \
 && cp "target/release/${BIN}" /app/server

# distroless/cc: glibc, libgcc and CA certificates, no shell, non-root user.
FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=builder /app/server /usr/local/bin/server
# Numeric UID so Kubernetes runAsNonRoot can verify it (65532 = nonroot).
USER 65532:65532
# APP_PROFILE has no default on purpose: the platform must set it.
ENTRYPOINT ["/usr/local/bin/server"]
