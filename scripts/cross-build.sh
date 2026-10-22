#!/usr/bin/env bash
# Cross-build Tayama for the Orange Pi (aarch64) from this x86_64 machine.
#
# Two paths:
#   1. cargo-zigbuild + zig   (preferred: no Docker, no system packages)
#   2. cross                  (Docker image with a full aarch64 toolchain)
#
# Neither needs root. The Pi's glibc is 2.35, so pin that.
set -euo pipefail

cd "$(dirname "$0")/../tayama"

TARGET=aarch64-unknown-linux-gnu
GLIBC=2.35
BIN="target/${TARGET}/release/tayama"

if command -v cargo-zigbuild >/dev/null 2>&1 && command -v zig >/dev/null 2>&1; then
    echo "==> building with cargo-zigbuild (glibc ${GLIBC})"
    cargo zigbuild --release --target "${TARGET}.${GLIBC}"
elif command -v cross >/dev/null 2>&1; then
    echo "==> building with cross (Docker)"
    cross build --release --target "${TARGET}"
else
    echo "error: neither cargo-zigbuild+zig nor cross is installed" >&2
    echo "  zig route:  pipx install ziglang && cargo install cargo-zigbuild" >&2
    echo "  cross route: cargo install cross --locked" >&2
    exit 1
fi

if [[ ! -f "$BIN" ]]; then
    echo "error: expected binary at $BIN" >&2
    find target -name tayama -type f 2>/dev/null | head -5 >&2
    exit 1
fi

echo "==> $(file -b "$BIN")"
echo "==> size: $(du -h "$BIN" | cut -f1)"
echo "==> highest required glibc symbols:"
if command -v aarch64-linux-gnu-objdump >/dev/null 2>&1; then
    aarch64-linux-gnu-objdump -T "$BIN" | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -3
else
    echo "    (install binutils-aarch64-linux-gnu to inspect)"
fi
echo "==> done: $BIN"
