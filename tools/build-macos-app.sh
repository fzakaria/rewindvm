#!/usr/bin/env bash
# Builds and signs Rewind VM.app for macOS (Apple Silicon) with:
#   - Contents/MacOS/rewind-app            (GPUI desktop app, exposes gRPC UDS API)
#   - Contents/MacOS/rewind                (full CLI, signed with com.apple.security.hypervisor)
#   - Contents/Resources/guest/            (ARM64 Linux guest Image + initrd)
#   - Contents/Resources/sdk/              (Python async SDK + C/Go/Java/Rust/Shell SDKs)
#   - Contents/Resources/proto/            (rewind.cluster.v1 gRPC protobuf schema)
#   - Contents/Resources/AppIcon.icns      (generated from surf.lunchtime.Rewind.svg)
#
# Usage:
#   tools/build-macos-app.sh [options]
#
# Options:
#   --out <path>         Output .app bundle path (default: dist/Rewind VM.app)
#   --sign <identity>    codesign identity (default: auto-detect Developer ID Application)
#   --adhoc              Sign ad-hoc (`-`) instead of Developer ID
#   --guest-dir <dir>    Directory holding guest `Image` and `initrd`
#   --fonts-dir <dir>    Optional directory of .ttf/.otf fonts to bundle
#   --dmg                Also build and sign dist/Rewind-VM-<version>-arm64.dmg
#   --install            Also copy the signed Rewind VM.app to /Applications/Rewind VM.app
#   --skip-build         Skip cargo release builds and package existing binaries

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="$(tr -d '[:space:]' < "$ROOT/VERSION")"
OUT="$ROOT/dist/Rewind VM.app"
SIGN_IDENTITY="${REWIND_SIGN_IDENTITY:-}"
ADHOC=0
GUEST_DIR=""
FONTS_DIR=""
MAKE_DMG=0
INSTALL_APP=0
SKIP_BUILD=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --out)
            OUT="$2"
            shift 2
            ;;
        --sign)
            SIGN_IDENTITY="$2"
            shift 2
            ;;
        --adhoc)
            ADHOC=1
            shift
            ;;
        --guest-dir)
            GUEST_DIR="$2"
            shift 2
            ;;
        --fonts-dir)
            FONTS_DIR="$2"
            shift 2
            ;;
        --dmg)
            MAKE_DMG=1
            shift
            ;;
        --install)
            INSTALL_APP=1
            shift
            ;;
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        -h|--help)
            sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            exit 2
            ;;
    esac
done

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "error: build-macos-app.sh must run on macOS" >&2
    exit 1
fi

# Resolve signing identity.
if [[ "$ADHOC" -eq 1 ]]; then
    SIGN_IDENTITY="-"
elif [[ -z "$SIGN_IDENTITY" ]]; then
    SIGN_IDENTITY="$(security find-identity -v -p codesigning | awk -F'"' '/Developer ID Application:/ { print $2; exit }')"
    if [[ -z "$SIGN_IDENTITY" ]]; then
        SIGN_IDENTITY="$(security find-identity -v -p codesigning | awk -F'"' '/Apple Development:/ { print $2; exit }')"
    fi
    if [[ -z "$SIGN_IDENTITY" ]]; then
        echo "error: no codesigning identity found in Keychain (pass --sign <identity> or --adhoc)" >&2
        exit 1
    fi
fi

# Resolve guest kernel & initrd if not explicitly given.
GUEST_KERNEL="${REWIND_KERNEL:-}"
GUEST_INITRD="${REWIND_INITRD:-}"
GUEST_NESTED=""

if [[ -n "$GUEST_DIR" ]]; then
    [[ -f "$GUEST_DIR/Image" ]] && GUEST_KERNEL="$GUEST_DIR/Image"
    [[ -f "$GUEST_DIR/initrd" ]] && GUEST_INITRD="$GUEST_DIR/initrd"
    [[ -f "$GUEST_DIR/Image-nested" ]] && GUEST_NESTED="$GUEST_DIR/Image-nested"
elif [[ -z "$GUEST_KERNEL" || -z "$GUEST_INITRD" ]]; then
    candidates=(
        "$ROOT/target/arm64-guest"
        "$HOME/.local/share/rewind/guest"
    )
    # Also probe sibling git worktrees when building inside a worktree,
    # picking the newest Image by mtime if multiple exist.
    parent_dir="$(dirname "$ROOT")"
    if [[ -d "$parent_dir" ]]; then
        while IFS= read -r img; do
            [[ -n "$img" ]] && candidates+=("$(dirname "$img")")
        done < <(ls -t "$parent_dir"/*/target/arm64-guest/Image 2>/dev/null || true)
    fi
    for dir in "${candidates[@]}"; do
        if [[ -f "$dir/Image" && -f "$dir/initrd" ]]; then
            GUEST_KERNEL="$dir/Image"
            GUEST_INITRD="$dir/initrd"
            [[ -f "$dir/Image-nested" ]] && GUEST_NESTED="$dir/Image-nested"
            break
        fi
    done
fi

echo "==> Version:  $VERSION"
echo "==> Output:   $OUT"
echo "==> Signing:  $SIGN_IDENTITY"
if [[ -n "$GUEST_KERNEL" && -n "$GUEST_INITRD" ]]; then
    echo "==> Kernel:   $GUEST_KERNEL"
    echo "==> Initrd:   $GUEST_INITRD"
else
    echo "warning: no guest Image/initrd found; bundled CLI will require REWIND_KERNEL and REWIND_INITRD" >&2
fi

if [[ "$SKIP_BUILD" -eq 0 ]]; then
    echo "==> Building rewind CLI (release)..."
    cargo build --release --manifest-path "$ROOT/Cargo.toml" --bin rewind
    echo "==> Building rewind-app desktop UI (release)..."
    cargo build --release --manifest-path "$ROOT/crates/rewind-app/Cargo.toml" --bin rewind-app
fi

REWIND_BIN="$ROOT/target/release/rewind"
APP_BIN="$ROOT/crates/rewind-app/target/release/rewind-app"

if [[ ! -x "$REWIND_BIN" ]]; then
    echo "error: missing CLI binary at $REWIND_BIN" >&2
    exit 1
fi
if [[ ! -x "$APP_BIN" ]]; then
    echo "error: missing app binary at $APP_BIN" >&2
    exit 1
fi

TMPDIR_WORK="$(mktemp -d)"
trap 'chmod -R u+w "$TMPDIR_WORK" 2>/dev/null || true; rm -rf "$TMPDIR_WORK"' EXIT

echo "==> Generating AppIcon.icns..."
ICONSET="$TMPDIR_WORK/AppIcon.iconset"
ICNS="$TMPDIR_WORK/AppIcon.icns"
swift "$ROOT/tools/make-macos-icon.swift" "$ICONSET"
iconutil -c icns "$ICONSET" -o "$ICNS"

echo "==> Assembling $OUT..."
if [[ -e "$OUT" ]]; then
    chmod -R u+w "$OUT" 2>/dev/null || true
    rm -rf "$OUT"
fi
mkdir -p \
    "$OUT/Contents/MacOS" \
    "$OUT/Contents/Resources/sdk" \
    "$OUT/Contents/Resources/proto/rewind/cluster/v1"

sed "s/@VERSION@/$VERSION/g" "$ROOT/macos/Info.plist.in" > "$OUT/Contents/Info.plist"
cp "$APP_BIN" "$OUT/Contents/MacOS/rewind-app"
cp "$REWIND_BIN" "$OUT/Contents/MacOS/rewind"
chmod 755 "$OUT/Contents/MacOS/rewind-app" "$OUT/Contents/MacOS/rewind"

cp "$ICNS" "$OUT/Contents/Resources/AppIcon.icns"
cp "$ROOT/LICENSE" "$OUT/Contents/Resources/LICENSE"
cp "$ROOT/crates/rewind-app/LICENSE" "$OUT/Contents/Resources/LICENSE-APP"
cp "$ROOT/proto/rewind/cluster/v1/cluster.proto" "$OUT/Contents/Resources/proto/rewind/cluster/v1/cluster.proto"

# Bundle all SDKs cleanly (excluding caches/build artifacts).
rsync -a \
    --exclude='__pycache__' \
    --exclude='*.pyc' \
    --exclude='*.pyo' \
    --exclude='*.egg-info' \
    --exclude='.pytest_cache' \
    --exclude='target' \
    --exclude='.DS_Store' \
    "$ROOT/sdk/" "$OUT/Contents/Resources/sdk/"

if [[ -n "$GUEST_KERNEL" && -n "$GUEST_INITRD" ]]; then
    mkdir -p "$OUT/Contents/Resources/guest"
    cp "$GUEST_KERNEL" "$OUT/Contents/Resources/guest/Image"
    cp "$GUEST_INITRD" "$OUT/Contents/Resources/guest/initrd"
    if [[ -n "$GUEST_NESTED" && -f "$GUEST_NESTED" ]]; then
        cp "$GUEST_NESTED" "$OUT/Contents/Resources/guest/Image-nested"
    fi
fi

if [[ -n "$FONTS_DIR" && -d "$FONTS_DIR" ]]; then
    mkdir -p "$OUT/Contents/Resources/fonts"
    cp "$FONTS_DIR"/*.ttf "$FONTS_DIR"/*.otf "$OUT/Contents/Resources/fonts/" 2>/dev/null || true
fi

# Strip extended attributes / resource forks before freezing permissions & signing.
xattr -cr "$OUT"

# Mark bundled SDK read-only so importing the Python SDK directly from
# Rewind.app/Contents/Resources/sdk/python never writes __pycache__/*.pyc
# inside the signed bundle (which would break the sealed code signature).
chmod -R a-w "$OUT/Contents/Resources/sdk"

SIGN_FLAGS=(--force --sign "$SIGN_IDENTITY")
if [[ "$SIGN_IDENTITY" != "-" ]]; then
    SIGN_FLAGS+=(--options runtime --timestamp)
fi

echo "==> Signing bundled rewind CLI (with com.apple.security.hypervisor)..."
codesign "${SIGN_FLAGS[@]}" \
    --entitlements "$ROOT/crates/rewind/entitlements.plist" \
    "$OUT/Contents/MacOS/rewind"

echo "==> Signing Rewind VM.app bundle..."
codesign "${SIGN_FLAGS[@]}" \
    --entitlements "$ROOT/macos/rewind-app.entitlements.plist" \
    "$OUT"

echo "==> Verifying signature..."
codesign --verify --deep --strict --verbose=2 "$OUT"
echo "==> Bundled CLI entitlements:"
codesign -d --entitlements - "$OUT/Contents/MacOS/rewind" 2>&1 | sed 's/^/    /'

if [[ "$MAKE_DMG" -eq 1 ]]; then
    DMG_PATH="$(dirname "$OUT")/Rewind-VM-${VERSION}-arm64.dmg"
    DMG_STAGE="$TMPDIR_WORK/dmg"
    mkdir -p "$DMG_STAGE"
    cp -R "$OUT" "$DMG_STAGE/Rewind VM.app"
    ln -s /Applications "$DMG_STAGE/Applications"
    rm -f "$DMG_PATH"
    echo "==> Creating DMG at $DMG_PATH..."
    hdiutil create \
        -volname "Rewind VM $VERSION" \
        -srcfolder "$DMG_STAGE" \
        -ov -format UDZO \
        "$DMG_PATH"
    if [[ "$SIGN_IDENTITY" != "-" ]]; then
        codesign --force --timestamp --sign "$SIGN_IDENTITY" "$DMG_PATH"
        codesign --verify --verbose=2 "$DMG_PATH"
    fi
fi

if [[ "$INSTALL_APP" -eq 1 ]]; then
    echo "==> Installing to /Applications/Rewind VM.app..."
    if [[ -e "/Applications/Rewind VM.app" ]]; then
        chmod -R u+w "/Applications/Rewind VM.app" 2>/dev/null || true
        rm -rf "/Applications/Rewind VM.app"
    fi
    cp -R "$OUT" "/Applications/Rewind VM.app"
fi

echo "==> Done: $OUT"
