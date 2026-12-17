# syntax=docker/dockerfile:1.7

# Stage 1: Build Rust DeepFilterNet3-LL server denoiser (librustptt_denoise.so)
FROM rust:bookworm AS rust-builder

ARG RUST_TARGET_CPU=x86-64

RUN apt-get update && apt-get install -y --no-install-recommends \
    libopus-dev pkg-config ca-certificates git \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src/rust/rustptt-denoise
COPY rust/rustptt-denoise/Cargo.toml ./Cargo.toml
COPY rust/rustptt-denoise/src ./src
COPY rust/rustptt-denoise/include ./include

RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=rustptt-target-${RUST_TARGET_CPU},target=/src/rust/rustptt-denoise/target \
    RUSTFLAGS="-C target-cpu=${RUST_TARGET_CPU}" cargo build --release \
    && mkdir -p /out \
    && cp target/release/librustptt_denoise.so /out/librustptt_denoise.so

# Stage 2: Build Mumble Server (mumble-server) linked with librustptt_denoise.so
FROM ubuntu:24.04 AS cpp-builder

ENV DEBIAN_FRONTEND=noninteractive
ENV CCACHE_DIR=/root/.cache/ccache
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential ccache cmake ninja-build pkg-config git ca-certificates python3 \
    qt6-base-dev qt6-base-dev-tools libqt6sql6-sqlite \
    libssl-dev libprotobuf-dev protobuf-compiler libboost-dev \
    libspdlog-dev libfmt-dev libcli11-dev nlohmann-json3-dev \
    libsqlite3-dev libbz2-dev \
    libopus-dev libcap-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY . .
COPY --from=rust-builder /out/librustptt_denoise.so \
    /src/rust/rustptt-denoise/target/release/librustptt_denoise.so

RUN --mount=type=cache,id=rustptt-ccache,target=/root/.cache/ccache \
    cmake -B build -G Ninja \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_C_COMPILER_LAUNCHER=ccache \
    -DCMAKE_CXX_COMPILER_LAUNCHER=ccache \
    -DCMAKE_PROJECT_TOP_LEVEL_INCLUDES=cmake/mumble_dependency_provider.cmake \
    -Dclient=OFF \
    -Dserver=ON \
    -Dlto=OFF \
    -Dzeroconf=OFF \
    -Dice=OFF \
    -Ddbus=OFF \
    -Dtests=OFF \
    -Dgrpc=OFF \
    -Denable-sqlite=ON \
    -Denable-mysql=OFF \
    -Denable-postgresql=OFF \
    -DWITH_BOOST=OFF \
    -DBoost_NO_BOOST_CMAKE=ON \
    -DSOCI_TESTS=OFF \
    -DSOCI_STATIC=ON \
    -DSOCI_SHARED=OFF \
    -Dwarnings-as-errors=OFF \
    -DRUSTPTT_SERVER_DENOISE=ON \
    -DRUSTPTT_DENOISE_LIB=/src/rust/rustptt-denoise/target/release/librustptt_denoise.so \
    && cmake --build build --target mumble-server -j "$(nproc)" \
    && ccache -s

# Stage 3: Minimal Ubuntu 24.04 runtime image (drop-in compatible with mumblevoip/mumble-server)
FROM ubuntu:24.04 AS runtime

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates gosu sqlite3 tzdata \
    libqt6core6t64 libqt6network6t64 libqt6sql6t64 libqt6sql6-sqlite libqt6xml6t64 \
    libssl3t64 libprotobuf32t64 libspdlog1.12 libfmt9 libsqlite3-0 libbz2-1.0 \
    libopus0 libcap2 \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /data /etc/mumble

COPY --from=cpp-builder /src/build/mumble-server /usr/bin/mumble-server
COPY --from=rust-builder /out/librustptt_denoise.so /usr/lib/librustptt_denoise.so
COPY auxiliary_files/mumble-server.ini /etc/mumble/bare_config.ini
COPY deploy/docker/entrypoint.sh /entrypoint.sh

RUN sed -i 's/\r$//' /entrypoint.sh && chmod +x /entrypoint.sh && ldconfig \
    && ! ldd /usr/bin/mumble-server | grep -q "not found" \
    && ! ldd /usr/lib/librustptt_denoise.so | grep -q "not found"

ENV RUSTPTT_DENOISE_ENABLED=true
ENV RUSTPTT_DENOISE_ATTEN_LIMIT_DB=30
ENV RUSTPTT_DENOISE_BITRATE=32000
ENV RUSTPTT_DENOISE_POST_FILTER=0.0

VOLUME ["/data"]
EXPOSE 64738/tcp 64738/udp

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD bash -c 'exec 3<>/dev/udp/127.0.0.1/64738 && printf "\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00\x02" >&3 && timeout 2 head -c 24 <&3 | wc -c | grep -q "^24$"' || exit 1

ENTRYPOINT ["/entrypoint.sh"]
CMD ["/usr/bin/mumble-server"]
