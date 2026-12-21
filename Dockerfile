# Dockerfile for twitch-1337 bot
# Uses cargo-chef for efficient dependency caching
# Final image is FROM scratch with statically linked musl binary

# Tag + digest so Dependabot can bump the hash when the chef image for
# this Rust version rebuilds. rust-toolchain.toml is the real pin — it is
# copied in below so every stage resolves the same toolchain regardless of
# which Rust the base image ships.
FROM docker.io/lukemathwalker/cargo-chef:latest-rust-1.100.1@sha256:ce8f4df3c7cf9175bb96447497a6a9548554b7e4368cfaac3cee490f3d37a893 AS base

WORKDIR /app
# Before `rustup target add`: the musl std must land on the pinned toolchain,
# not whatever the base image defaults to.
COPY rust-toolchain.toml .
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=clang
ENV RUSTFLAGS="-C link-arg=-fuse-ld=mold"
ARG TARGETPLATFORM
# hadolint ignore=DL3008
RUN test "${TARGETPLATFORM}" = linux/amd64 \
  && apt-get update \
  && apt-get install --no-install-recommends --assume-yes musl-tools mold clang ca-certificates \
  && rm -rf /var/lib/apt/lists/* \
  && rustup target add x86_64-unknown-linux-musl

# cargo-auditable embeds the resolved dependency tree in a `.dep-v0` section
# of the binary so Trivy/Grype can scan the FROM scratch image. Installed in
# the base stage (before any source COPY) so its layer stays cached.
# Bump CARGO_AUDITABLE_VERSION deliberately; --locked pins its own deps.
ARG CARGO_AUDITABLE_VERSION=0.7.8
RUN cargo install --locked cargo-auditable --version "${CARGO_AUDITABLE_VERSION}" \
  && rm -rf /usr/local/cargo/registry

# Include the workspace targets so cargo-chef can discover them from the manifests.
FROM base AS planner
COPY Cargo.toml Cargo.lock ./
COPY .cargo/config.toml .cargo/
COPY crates crates
RUN cargo chef prepare --recipe-path recipe.json

# Cook in place; only the recipe, not the source tree, keys the dependency layer.
FROM base AS builder

COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --locked -p twitch-1337 --release --target x86_64-unknown-linux-musl --recipe-path recipe.json

# Replace cargo-chef's workspace skeleton with the real manifests and sources.
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY .cargo/config.toml .cargo/
COPY crates crates

# Pass the full revision and build number to the core and web build scripts.
ARG GIT_SHA=unknown
ARG BUILD_NUM=dev
RUN cargo auditable build --locked -p twitch-1337 --release --target x86_64-unknown-linux-musl

# Minimal runtime with a statically linked, auditable binary.
FROM scratch

# Re-declare the build arguments for the OCI labels.
ARG GIT_SHA=unknown
ARG BUILD_NUM=dev
ARG CREATED=

LABEL org.opencontainers.image.title="twitch-1337" \
  org.opencontainers.image.description="A Twitch bot for one channel, with a mind of its own: the 13:37 race, AI chat, flight tracking, alerts and a web dashboard. One static Rust binary, FROM scratch." \
  org.opencontainers.image.source="https://github.com/Chronophylos/twitch-1337" \
  org.opencontainers.image.url="https://github.com/Chronophylos/twitch-1337" \
  org.opencontainers.image.documentation="https://github.com/Chronophylos/twitch-1337#readme" \
  org.opencontainers.image.licenses="MIT OR Apache-2.0" \
  org.opencontainers.image.authors="https://github.com/Chronophylos" \
  org.opencontainers.image.vendor="Chronophylos" \
  org.opencontainers.image.revision="${GIT_SHA}" \
  org.opencontainers.image.version="${BUILD_NUM}" \
  org.opencontainers.image.created="${CREATED}"

ENV DATA_DIR=/data

# The only trust store: every TLS client (reqwest, IRC, WebSockets) loads its
# roots from this bundle, so SSL_CERT_FILE overrides all of them.
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt

# Copy the static binary
COPY --from=builder /app/target/x86_64-unknown-linux-musl/release/twitch-1337 /twitch-1337

USER 65532:65532

HEALTHCHECK --interval=30s --timeout=3s --start-period=30s --retries=3 \
  CMD ["/twitch-1337", "--healthcheck"]

# Run the bot
ENTRYPOINT ["/twitch-1337"]
