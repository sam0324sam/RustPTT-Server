# Toolchain image for rust/cargo-linux.sh: Rust plus the system libraries the crates link.
# Builds for the machine it runs on: x86_64 (this PC, CI) or aarch64 (CI's arm runner). The
# musl target and the static libopus below are for that same architecture.
FROM rust:1-bookworm

ARG OPUS_VERSION=1.5.2
ARG OPUS_SHA256=65c1d2f78b9f2fb20082c38cbe47c951ad5839345876e46941612ee87f9a7ce1

RUN rustup component add clippy rustfmt \
    && rustup target add "$(uname -m)-unknown-linux-musl" \
    && apt-get update \
    && apt-get install -y --no-install-recommends libopus-dev musl-tools \
    && rm -rf /var/lib/apt/lists/*

# Static libopus for the fully static musl server binary (VPS deployments without Docker).
RUN curl -fsSL -o /tmp/opus.tar.gz "https://downloads.xiph.org/releases/opus/opus-${OPUS_VERSION}.tar.gz" \
    && echo "${OPUS_SHA256}  /tmp/opus.tar.gz" | sha256sum -c - \
    && mkdir /tmp/opus && tar -xzf /tmp/opus.tar.gz -C /tmp/opus --strip-components=1 \
    && cd /tmp/opus \
    && ./configure --host="$(uname -m)-linux-musl" CC=musl-gcc --prefix=/opt/opus-musl \
        --enable-static --disable-shared --disable-doc --disable-extra-programs \
    && make -j"$(nproc)" install \
    && rm -rf /tmp/opus /tmp/opus.tar.gz

# Both architectures are listed; only the one matching the machine is used.
ENV CC_x86_64_unknown_linux_musl=musl-gcc \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-L native=/opt/opus-musl/lib" \
    CC_aarch64_unknown_linux_musl=musl-gcc \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-L native=/opt/opus-musl/lib"
