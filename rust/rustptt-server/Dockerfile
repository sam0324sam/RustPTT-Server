# syntax=docker/dockerfile:1.7
# Pure-Rust RustPTT-Server. Build from the repository root (needs src/Mumble.proto):
#   docker build -f rust/rustptt-server/Dockerfile -t rustptt-server-rs .
# Multi-arch: the build stage runs natively and cross-compiles for arm64.
FROM --platform=$BUILDPLATFORM rust:1-bookworm AS build
ARG TARGETARCH
# libopus for server-side denoising (the `denoise` feature), for the target architecture.
RUN if [ "$TARGETARCH" = arm64 ]; then \
        dpkg --add-architecture arm64 && apt-get update \
        && apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross libopus-dev:arm64 \
        && rustup target add aarch64-unknown-linux-gnu; \
    else \
        apt-get update && apt-get install -y --no-install-recommends libopus-dev; \
    fi && rm -rf /var/lib/apt/lists/*
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc
WORKDIR /src
COPY src/Mumble.proto src/Mumble.proto
COPY rust/rustptt-denoise rust/rustptt-denoise
COPY rust/rustptt-server rust/rustptt-server
WORKDIR /src/rust/rustptt-server
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/src/rust/rustptt-server/target,id=rs-target-$TARGETARCH \
    case "$TARGETARCH" in arm64) T=aarch64-unknown-linux-gnu ;; *) T=x86_64-unknown-linux-gnu ;; esac \
    && cargo build --release --locked --features denoise --target "$T" \
    && cp "target/$T/release/rustptt-server" /rustptt-server

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends libopus0 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10000 --home-dir /data rustptt \
    && mkdir -p /data && chown rustptt /data
COPY --from=build /rustptt-server /usr/local/bin/rustptt-server
USER rustptt
VOLUME /data
EXPOSE 64738/tcp 64738/udp
ENV RUSTPTT_DATA_DIR=/data
# Legacy server-info UDP ping (12 bytes in, 24 out), same as the C++ image.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
    CMD bash -c 'exec 3<>/dev/udp/127.0.0.1/${MUMBLE_CONFIG_PORT:-64738}; printf "\0\0\0\0\0\0\0\0\0\0\0\1" >&3; timeout 3 head -c 24 <&3 | wc -c | grep -q 24'
ENTRYPOINT ["/usr/local/bin/rustptt-server"]
