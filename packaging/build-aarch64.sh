#!/bin/bash
# SPDX-License-Identifier: MIT
# Cross-build capstan-stream for Capstan on NW-WM1AM2 / NW-WM1ZM2 (Arch Linux ARM aarch64) on an x86_64 Debian box and package it with
# makepkg. Needs: rustup target aarch64-unknown-linux-gnu, gcc-aarch64-linux-gnu, libasound2-dev:arm64, makepkg,
# qemu-aarch64-static (runs the aarch64 unit tests). Output: packaging/out/capstan-stream-<ver>-aarch64.pkg.tar.zst
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_LIBDIR=/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/share/pkgconfig
export CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER=qemu-aarch64-static
T=aarch64-unknown-linux-gnu
cargo test --locked --target "$T"
cargo build --release --locked --target "$T"
BIN="$PWD/target/$T/release/capstan-stream"
max=$(aarch64-linux-gnu-objdump -T "$BIN" | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -1)
echo "highest glibc symbol: $max (the player has 2.43)"
python3 -m unittest discover -s ui/tests
mkdir -p packaging/out
conf=$(mktemp); trap 'rm -f "$conf"' EXIT
cat /etc/makepkg.conf > "$conf"
cat >> "$conf" <<CONF
CARCH="aarch64"
CHOST="aarch64-unknown-linux-gnu"
PKGEXT=".pkg.tar.zst"
OPTIONS=(!strip !debug !lto !libtool !staticlibs emptydirs zipman purge)
CONF
cd packaging
CAPSTAN_PREBUILT="$BIN" PKGDEST="$PWD/out" BUILDDIR="$PWD/../target/makepkg" \
  PACKAGER="z1d0v <142060150+z1d0v@users.noreply.github.com>" makepkg --config "$conf" -f --nodeps --nosign --noconfirm --nocheck --skipinteg
ls -la out/
