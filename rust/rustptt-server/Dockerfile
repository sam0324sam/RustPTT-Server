# syntax=docker/dockerfile:1.7
# Pure-Rust RustPTT-Server. Build from the repository root (needs src/Mumble.proto):
#   docker build -f rust/rustptt-server/Dockerfile -t rustptt-server-rs .
FROM rust:1-bookworm AS build
WORKDIR /src
COPY src/Mumble.proto src/Mumble.proto
COPY rust/rustptt-server rust/rustptt-server
WORKDIR /src/rust/rustptt-server
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/rust/rustptt-server/target \
    cargo build --release --locked && cp target/release/rustptt-server /rustptt-server

FROM debian:bookworm-slim
RUN useradd --system --uid 10000 --home-dir /data rustptt \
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
