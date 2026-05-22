#!/usr/bin/env bash
#
# Copyright (c) 2026 Mete Balci
# SPDX-License-Identifier: Apache-2.0
#
# release.sh — build ddp's .deb / .rpm / .tar.gz release artifacts.
#
# The build runs inside a Debian 11 container (release/Containerfile.builder)
# so the binary's glibc floor is 2.31 — it then installs cleanly on RHEL 9+,
# SLES 15+, Debian 12+, Ubuntu 24.04+, and newer.
#
# Artifacts land in release-artifacts/:
#   ddp_<ver>-1_amd64.deb        Debian / Ubuntu
#   ddp-<ver>-1.x86_64.rpm       RHEL / SLES / openSUSE / Fedora
#   ddp-<ver>-x86_64.tar.gz      portable binary + README + LICENSE
#
# Usage:
#   release/release.sh           # podman or docker must be on PATH
#
# The GitHub Actions release workflow (.github/workflows/release.yml) runs
# this same script when a v* tag is pushed.

set -euo pipefail
cd "$(dirname "$0")/.."

IMAGE="ddp-builder:latest"

# ---- outer stage (host): build the builder image, re-exec inside it ----
if [ -z "${DDP_IN_BUILDER:-}" ]; then
    if command -v podman >/dev/null 2>&1; then
        RT=podman
    elif command -v docker >/dev/null 2>&1; then
        RT=docker
    else
        echo "error: need podman or docker on PATH" >&2
        exit 1
    fi

    echo "==> $RT build $IMAGE"
    "$RT" build -t "$IMAGE" -f release/Containerfile.builder .

    echo "==> $RT run $IMAGE"
    exec "$RT" run --rm \
        -v "$PWD:/work" -w /work \
        -e DDP_IN_BUILDER=1 \
        "$IMAGE" bash release/release.sh
fi

# ---- inner stage (inside the builder container) ----
OUT_DIR="release-artifacts"
rm -rf -- "$OUT_DIR"
mkdir -p "$OUT_DIR"

VERSION=$(awk -F\" '/^version = / { print $2; exit }' Cargo.toml)
ARCH=$(uname -m)

# RPM Version tags disallow '-', so a SemVer pre-release like 0.1.0-rc.1
# splits across the Fedora-convention Version / Release fields:
#   0.1.0       -> Version 0.1.0,  Release 1
#   0.1.0-rc.1  -> Version 0.1.0,  Release 0.rc.1
# The leading 0. sorts the pre-release before the eventual GA Release 1.
# cargo-deb does the equivalent '-' -> '~' translation on its own.
if [[ "$VERSION" == *-* ]]; then
    RPM_VERSION="${VERSION%%-*}"
    RPM_RELEASE="0.${VERSION#*-}"
else
    RPM_VERSION="$VERSION"
    RPM_RELEASE="1"
fi

echo "==> cargo test --release"
cargo test --release

echo "==> cargo build --release"
cargo build --release

echo "==> cargo deb"
cargo deb --no-build --output "$OUT_DIR/"

echo "==> cargo generate-rpm"
cargo generate-rpm --output "$OUT_DIR/" \
    --set-metadata "version = \"$RPM_VERSION\"" \
    --set-metadata "release = \"$RPM_RELEASE\""

echo "==> tarball ddp-${VERSION}-${ARCH}.tar.gz"
TARDIR="ddp-${VERSION}-${ARCH}"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/$TARDIR"
install -m 755 target/release/ddp "$STAGE/$TARDIR/ddp"
install -m 644 README.md          "$STAGE/$TARDIR/README.md"
install -m 644 LICENSE            "$STAGE/$TARDIR/LICENSE"
tar --owner=0 --group=0 -czf "$OUT_DIR/$TARDIR.tar.gz" -C "$STAGE" "$TARDIR"

echo
echo "==> artifacts:"
ls -lh "$OUT_DIR"
