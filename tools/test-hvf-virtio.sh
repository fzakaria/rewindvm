#!/usr/bin/env bash
# One-command Apple Silicon HVF + Nested L2 VirtIO verification runner.
# Not wired into CI because CI runners lack Apple Silicon HVF hardware.
#
# Usage:
#   ./tools/test-hvf-virtio.sh
#
# Optional overrides (skip hotbed artifact preparation when already present):
#   REWIND_KERNEL=/path/to/Image
#   REWIND_INITRD=/path/to/initrd
#   REWIND_LINUX_BIN=/path/to/rewind-linux-aarch64
#   REWIND_TEST_EROFS=/path/to/busybox.erofs
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

if [ "$(uname -s)" != "Darwin" ] || [ "$(uname -m)" != "arm64" ]; then
  echo "error: test-hvf-virtio.sh requires Apple Silicon macOS (HVF)" >&2
  exit 1
fi

ARTIFACT_DIR="$REPO_ROOT/target/hvf-test-artifacts"
mkdir -p "$ARTIFACT_DIR"

echo "=== Building and signing macOS rewind binary ==="
cargo build --locked -p rewind
REWIND_BIN="$REPO_ROOT/target/debug/rewind"
codesign --entitlements "$REPO_ROOT/crates/rewind/entitlements.plist" --force -s - "$REWIND_BIN"

REWIND_KERNEL="${REWIND_KERNEL:-$ARTIFACT_DIR/Image}"
REWIND_INITRD="${REWIND_INITRD:-$ARTIFACT_DIR/initrd}"
REWIND_LINUX_BIN="${REWIND_LINUX_BIN:-$ARTIFACT_DIR/rewind-linux-aarch64}"
REWIND_TEST_EROFS="${REWIND_TEST_EROFS:-$ARTIFACT_DIR/busybox.erofs}"

if [ ! -f "$REWIND_KERNEL" ] || [ ! -f "$REWIND_INITRD" ] || [ ! -f "$REWIND_LINUX_BIN" ] || [ ! -f "$REWIND_TEST_EROFS" ]; then
  if ! command -v hotbed >/dev/null 2>&1; then
    echo "error: missing ARM64 guest artifacts in $ARTIFACT_DIR and hotbed is not on PATH" >&2
    exit 1
  fi
  echo "=== Building ARM64 guest artifacts (Image, initrd, static Linux rewind, busybox.erofs) via hotbed ==="
  hotbed run --arch arm64 -- bash -c '
    set -euo pipefail
    nix build .#kernel -o /work/hvf-arm64-kernel
    nix build .#initrd -o /work/hvf-arm64-initrd
    cargo build --locked --release -p rewind --target aarch64-unknown-linux-musl 2>/dev/null || {
      rustup target add aarch64-unknown-linux-musl
      cargo build --locked --release -p rewind --target aarch64-unknown-linux-musl
    }
    rm -rf /work/hvf-busybox-root /work/hvf-busybox.erofs
    mkdir -p /work/hvf-busybox-root/{bin,dev,proc,sys,tmp}
    (cd /work/hvf-busybox-root && cpio -id --quiet < /work/hvf-arm64-initrd/initrd "rewind/tools/busybox" "./rewind/tools/busybox" 2>/dev/null || true)
    mv /work/hvf-busybox-root/rewind/tools/busybox /work/hvf-busybox-root/bin/busybox
    rm -rf /work/hvf-busybox-root/rewind
    for cmd in sh cat echo test ls stat dd od tr ping mkdir rm grep sed sleep basename; do
      ln -sf busybox /work/hvf-busybox-root/bin/$cmd
    done
    mkfs.erofs /work/hvf-busybox.erofs /work/hvf-busybox-root >/dev/null 2>&1
    TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
    cp "$TARGET_DIR/aarch64-unknown-linux-musl/release/rewind" /work/rewind-linux-aarch64
    strip /work/rewind-linux-aarch64 2>/dev/null || true
    tar -chzf /work/hvf-artifacts.tar.gz \
      -C /work/hvf-arm64-kernel Image \
      -C /work/hvf-arm64-initrd initrd \
      -C /work rewind-linux-aarch64 hvf-busybox.erofs
  '
  hotbed run --arch arm64 -- cat /work/hvf-artifacts.tar.gz > "$ARTIFACT_DIR/hvf-artifacts.tar.gz"
  tar -xzf "$ARTIFACT_DIR/hvf-artifacts.tar.gz" -C "$ARTIFACT_DIR"
  mv "$ARTIFACT_DIR/hvf-busybox.erofs" "$REWIND_TEST_EROFS"
  rm -f "$ARTIFACT_DIR/hvf-artifacts.tar.gz"
fi

export REWIND_BIN REWIND_KERNEL REWIND_INITRD REWIND_LINUX_BIN REWIND_TEST_EROFS
echo "=== Running Apple Silicon HVF + Nested L2 VirtIO suites ==="
uv run --directory "$REPO_ROOT/sdk/python" python "$REPO_ROOT/tools/hvf_virtio_test.py"
