# ddp release builder image.
#
# Debian 11 (Bullseye) pins the glibc floor at 2.31, so the binary built
# here installs and runs on every mainstream Linux still in support:
# RHEL 9+, SLES 15 SP3+, Debian 12+, Ubuntu 24.04+, and newer.
#
# Used by release/release.sh (and the GitHub Actions release workflow) to
# produce the .deb / .rpm / .tar.gz artifacts.
FROM debian:11

ENV DEBIAN_FRONTEND=noninteractive
ENV CARGO_TERM_COLOR=always
ENV RUSTUP_HOME=/opt/rust
ENV CARGO_HOME=/opt/cargo
ENV PATH=/opt/cargo/bin:$PATH

# build-essential gives gcc/as for blake3's SIMD assembly and for the
# C bits of cargo-deb's / cargo-generate-rpm's compression deps.
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        build-essential \
    && rm -rf /var/lib/apt/lists/*

# Pinned stable Rust. ddp needs edition 2024 (Rust 1.85+); this also has
# to be recent enough to cargo-install the two packagers below.
ARG RUST_VERSION=1.92.0
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
        | sh -s -- -y --default-toolchain ${RUST_VERSION} --profile minimal --no-modify-path \
    && rustc --version && cargo --version

# Pure-Rust packagers — no dpkg / rpm tooling needed on the image.
RUN cargo install --locked cargo-deb \
    && cargo install --locked cargo-generate-rpm

WORKDIR /work
