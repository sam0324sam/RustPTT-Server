# Toolchain image for rust/cargo-linux.sh: Rust plus the system libraries the crates link.
FROM rust:1-bookworm
RUN rustup component add clippy rustfmt \
    && apt-get update \
    && apt-get install -y --no-install-recommends libopus-dev \
    && rm -rf /var/lib/apt/lists/*
