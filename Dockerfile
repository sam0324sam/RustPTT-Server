# Stage 1: Build Rust DeepFilterNet3-LL server denoiser (librustptt_denoise.so)
FROM rust:bookworm AS rust-builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    libopus-dev pkg-config ca-certificates git \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src/rust/rustptt-denoise
COPY rust/rustptt-denoise/Cargo.toml ./Cargo.toml
COPY rust/rustptt-denoise/src ./src
COPY rust/rustptt-denoise/include ./include

RUN cargo build --release

# Stage 2: Build Mumble Server (mumble-server) linked with librustptt_denoise.so
FROM ubuntu:24.04 AS cpp-builder

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential cmake ninja-build pkg-config git ca-certificates python3 \
    qt6-base-dev qt6-base-dev-tools libqt6sql6-sqlite \
    libssl-dev libprotobuf-dev protobuf-compiler libboost-dev \
    libspdlog-dev libfmt-dev libcli11-dev nlohmann-json3-dev \
    libsqlite3-dev libbz2-dev \
    libopus-dev libcap-dev libavahi-compat-libdnssd-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY . .
COPY --from=rust-builder /src/rust/rustptt-denoise/target/release/librustptt_denoise.so \
    /src/rust/rustptt-denoise/target/release/librustptt_denoise.so

RUN cmake -B build -G Ninja \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_PROJECT_TOP_LEVEL_INCLUDES=cmake/mumble_dependency_provider.cmake \
    -Dclient=OFF \
    -Dserver=ON \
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
    && cmake --build build --target mumble-server -j "$(nproc)"

# Stage 3: Minimal Ubuntu 24.04 runtime image (drop-in compatible with mumblevoip/mumble-server)
FROM ubuntu:24.04 AS runtime

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates gosu sqlite3 tzdata \
    libqt6core6t64 libqt6network6t64 libqt6sql6t64 libqt6sql6-sqlite libqt6xml6t64 \
    libssl3t64 libprotobuf32t64 libspdlog1.12 libfmt9 libsqlite3-0 libbz2-1.0 \
    libopus0 libcap2 libavahi-compat-libdnssd1 \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /data /etc/mumble

COPY --from=cpp-builder /src/build/mumble-server /usr/bin/mumble-server
COPY --from=rust-builder /src/rust/rustptt-denoise/target/release/librustptt_denoise.so /usr/lib/librustptt_denoise.so
COPY auxiliary_files/mumble-server.ini /etc/mumble/bare_config.ini
COPY deploy/docker/entrypoint.sh /entrypoint.sh

RUN sed -i 's/\r$//' /entrypoint.sh && chmod +x /entrypoint.sh && ldconfig \
    && ! ldd /usr/bin/mumble-server | grep -q "not found" \
    && ! ldd /usr/lib/librustptt_denoise.so | grep -q "not found"

ENV RUSTPTT_DENOISE_ENABLED=true
ENV RUSTPTT_DENOISE_ATTEN_LIMIT_DB=60
ENV RUSTPTT_DENOISE_BITRATE=32000
ENV RUSTPTT_DENOISE_POST_FILTER=0.02

VOLUME ["/data"]
EXPOSE 64738/tcp 64738/udp

ENTRYPOINT ["/entrypoint.sh"]
CMD ["/usr/bin/mumble-server"]
