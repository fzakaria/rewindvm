#!/usr/bin/env bash
# Builds and signs Rewind VM.app for macOS (Apple Silicon, macOS 15+) with:
#   - Contents/MacOS/rewind-app            (GPUI desktop app, exposes gRPC UDS API)
#   - Contents/MacOS/rewind                (full CLI, signed with com.apple.security.hypervisor)
#   - Contents/Resources/guest/            (ARM64 Linux guest Image + initrd)
#   - Contents/Resources/proto/            (rewind.cluster.v1 gRPC protobuf schema)
#   - Contents/Resources/AppIcon.icns      (generated from surf.lunchtime.Rewind.svg)
#
# Usage:
#   tools/build-macos-app.sh [options]
#
# Options:
#   --out <path>            Output .app bundle path (default: dist/Rewind VM.app)
#   --sign <identity>       codesign identity (default: auto-detect Developer ID Application)
#   --dev-sign              Sign with local Apple Development identity (non-distributable)
#   --adhoc                 Sign ad-hoc (`-`) instead of Developer ID
#   --guest-dir <dir>       Directory holding guest `Image` and `initrd`
#   --allow-missing-guest   Allow building without guest Image/initrd (dev only)
#   --fonts-dir <dir>       Optional directory of .ttf/.otf fonts to bundle
#   --dmg                   Also build and sign dist/Rewind-VM-<version>-arm64.dmg
#   --install               Also copy the signed Rewind VM.app to /Applications/Rewind VM.app
#   --skip-build            Skip cargo release builds and package existing binaries

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="$(tr -d '[:space:]' < "$ROOT/VERSION")"
EXPECTED_BUNDLE_ID="surf.lunchtime.Rewind"
OUT="$ROOT/dist/Rewind VM.app"
SIGN_IDENTITY="${REWIND_SIGN_IDENTITY:-}"
DEV_SIGN=0
ADHOC=0
GUEST_DIR=""
ALLOW_MISSING_GUEST=0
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
        --dev-sign)
            DEV_SIGN=1
            shift
            ;;
        --adhoc)
            ADHOC=1
            shift
            ;;
        --guest-dir)
            GUEST_DIR="$2"
            shift 2
            ;;
        --allow-missing-guest)
            ALLOW_MISSING_GUEST=1
            shift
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
            sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//'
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

verify_replaceable_bundle() {
    local target="$1"
    if [[ ! -e "$target" ]]; then
        return 0
    fi
    if [[ ! -d "$target" || -L "$target" ]]; then
        echo "error: refusing to overwrite non-directory output path: $target" >&2
        exit 2
    fi
    local entries
    if ! entries="$(ls -A "$target")"; then
        echo "error: refusing to overwrite unreadable directory: $target" >&2
        exit 2
    fi
    if [[ -z "$entries" ]]; then
        return 0
    fi
    local plist="$target/Contents/Info.plist"
    if [[ ! -f "$plist" ]]; then
        echo "error: refusing to overwrite non-bundle directory (missing Contents/Info.plist): $target" >&2
        exit 2
    fi
    local bundle_id
    bundle_id="$(plutil -extract CFBundleIdentifier raw "$plist" 2>/dev/null || true)"
    if [[ "$bundle_id" != "$EXPECTED_BUNDLE_ID" ]]; then
        echo "error: refusing to overwrite unrelated app bundle '$target' (CFBundleIdentifier='$bundle_id', expected '$EXPECTED_BUNDLE_ID')" >&2
        exit 2
    fi
}

# Validate --out so we never erase an unrelated directory or unrelated .app bundle.
OUT="${OUT%/}"
if [[ -z "$OUT" || "$OUT" == "/" || "$OUT" != *.app ]]; then
    echo "error: --out must be a path ending in .app (got: '$OUT')" >&2
    exit 2
fi
verify_replaceable_bundle "$OUT"

# Resolve signing identity. Distributable default strictly requires a
# Developer ID Application certificate; local development signing must be
# explicitly opted into via --dev-sign, --sign, or --adhoc.
if [[ "$ADHOC" -eq 1 ]]; then
    SIGN_IDENTITY="-"
elif [[ -z "$SIGN_IDENTITY" ]]; then
    if [[ "$DEV_SIGN" -eq 1 ]]; then
        SIGN_IDENTITY="$(security find-identity -v -p codesigning | awk -F'"' '/Apple Development:/ { print $2; exit }')"
        if [[ -z "$SIGN_IDENTITY" ]]; then
            echo "error: no 'Apple Development' codesigning identity found in Keychain (pass --sign <identity> or --adhoc)" >&2
            exit 1
        fi
    else
        SIGN_IDENTITY="$(security find-identity -v -p codesigning | awk -F'"' '/Developer ID Application:/ { print $2; exit }')"
        if [[ -z "$SIGN_IDENTITY" ]]; then
            echo "error: no 'Developer ID Application' codesigning identity found in Keychain (pass --sign <identity>, --dev-sign for Apple Development, or --adhoc)" >&2
            exit 1
        fi
    fi
fi

# Resolve guest kernel & initrd consistently without mixing explicit inputs.
GUEST_KERNEL=""
GUEST_INITRD=""
GUEST_NESTED=""

if [[ -n "$GUEST_DIR" ]]; then
    if [[ ! -d "$GUEST_DIR" ]]; then
        echo "error: --guest-dir does not exist or is not a directory: $GUEST_DIR" >&2
        exit 1
    fi
    if [[ -f "$GUEST_DIR/Image" ]]; then
        GUEST_KERNEL="$GUEST_DIR/Image"
    fi
    if [[ -f "$GUEST_DIR/initrd" ]]; then
        GUEST_INITRD="$GUEST_DIR/initrd"
    fi
    if [[ -f "$GUEST_DIR/Image-nested" ]]; then
        GUEST_NESTED="$GUEST_DIR/Image-nested"
    fi
    if [[ -z "$GUEST_KERNEL" || -z "$GUEST_INITRD" ]]; then
        echo "error: --guest-dir '$GUEST_DIR' must contain both Image and initrd" >&2
        exit 1
    fi
else
    GUEST_KERNEL="${REWIND_KERNEL:-}"
    GUEST_INITRD="${REWIND_INITRD:-}"
    if [[ -n "$GUEST_KERNEL" && ! -f "$GUEST_KERNEL" ]]; then
        echo "error: REWIND_KERNEL does not exist: $GUEST_KERNEL" >&2
        exit 1
    fi
    if [[ -n "$GUEST_INITRD" && ! -f "$GUEST_INITRD" ]]; then
        echo "error: REWIND_INITRD does not exist: $GUEST_INITRD" >&2
        exit 1
    fi
    if [[ -z "$GUEST_KERNEL" || -z "$GUEST_INITRD" ]]; then
        candidates=()
        # If one component was given explicitly via env, check its sibling dir first.
        [[ -n "$GUEST_KERNEL" ]] && candidates+=("$(dirname "$GUEST_KERNEL")")
        [[ -n "$GUEST_INITRD" ]] && candidates+=("$(dirname "$GUEST_INITRD")")
        candidates+=(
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
            local_k="${GUEST_KERNEL:-$dir/Image}"
            local_i="${GUEST_INITRD:-$dir/initrd}"
            if [[ -f "$local_k" && -f "$local_i" ]]; then
                GUEST_KERNEL="$local_k"
                GUEST_INITRD="$local_i"
                [[ -f "$dir/Image-nested" ]] && GUEST_NESTED="$dir/Image-nested"
                break
            fi
        done
    fi
fi

echo "==> Version:  $VERSION"
echo "==> Output:   $OUT"
echo "==> Signing:  $SIGN_IDENTITY"
if [[ -n "$GUEST_KERNEL" && -n "$GUEST_INITRD" ]]; then
    echo "==> Kernel:   $GUEST_KERNEL"
    echo "==> Initrd:   $GUEST_INITRD"
elif [[ "$ALLOW_MISSING_GUEST" -eq 1 && -z "$GUEST_KERNEL" && -z "$GUEST_INITRD" ]]; then
    echo "warning: building without guest Image/initrd (--allow-missing-guest); bundled CLI will require REWIND_KERNEL and REWIND_INITRD" >&2
else
    echo "error: missing guest Image and/or initrd (pass --guest-dir <dir>, set both REWIND_KERNEL & REWIND_INITRD, or pass --allow-missing-guest for dev builds)" >&2
    exit 1
fi

# Resolve Cargo target directories (honoring CARGO_TARGET_DIR and .cargo/config.toml).
cargo_target_dir() {
    local manifest="$1"
    cargo metadata --no-deps --format-version 1 --manifest-path "$manifest" \
        | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])'
}

cargo_build_bin() {
    local manifest="$1" bin="$2"
    cargo build --release --manifest-path "$manifest" --bin "$bin" --message-format=json-render-diagnostics \
        | python3 -c 'import json,sys; name=sys.argv[1]; out=[m["executable"] for line in sys.stdin if (m:=json.loads(line)).get("reason")=="compiler-artifact" and m.get("target",{}).get("name")==name and m.get("executable")]; print(out[-1] if out else "")' "$bin"
}

extract_cargo_build_target() {
    awk '/^[[:space:]]*\[build\][[:space:]]*(#.*)?$/ { in_build=1; next } /^[[:space:]]*\[/ { in_build=0 } in_build && /^[[:space:]]*target[[:space:]]*=/ { sub(/^[^=]*=[[:space:]]*/, ""); sub(/[[:space:]]*(#.*)?$/, ""); gsub(/^["\x27]|["\x27]$/, ""); if (length($0) > 0) { print; exit } }' "$1"
}

cargo_configured_target() {
    local manifest_dir="$1"
    if [[ -n "${CARGO_BUILD_TARGET:-}" ]]; then
        printf '%s\n' "$CARGO_BUILD_TARGET"
        return 0
    fi
    local dir="$manifest_dir"
    local cfg found
    while true; do
        for cfg in "$dir/.cargo/config.toml" "$dir/.cargo/config"; do
            if [[ -f "$cfg" ]]; then
                found="$(extract_cargo_build_target "$cfg")"
                if [[ -n "$found" ]]; then
                    printf '%s\n' "$found"
                    return 0
                fi
            fi
        done
        local parent
        parent="$(dirname "$dir")"
        if [[ "$parent" == "$dir" ]]; then
            break
        fi
        dir="$parent"
    done
    local cargo_home="${CARGO_HOME:-$HOME/.cargo}"
    for cfg in "$cargo_home/config.toml" "$cargo_home/config"; do
        if [[ -f "$cfg" ]]; then
            found="$(extract_cargo_build_target "$cfg")"
            if [[ -n "$found" ]]; then
                printf '%s\n' "$found"
                return 0
            fi
        fi
    done
}

resolve_prebuilt_bin() {
    local target_dir="$1" bin="$2"
    local configured_target
    # Discover Cargo [build].target from the caller's working directory ($PWD),
    # matching how `cargo build --manifest-path` resolves Cargo config.
    configured_target="$(cargo_configured_target "$PWD")"
    if [[ -n "$configured_target" ]]; then
        printf '%s\n' "$target_dir/$configured_target/release/$bin"
        return 0
    fi
    local candidates=()
    [[ -x "$target_dir/release/$bin" ]] && candidates+=("$target_dir/release/$bin")
    local triple_bin
    for triple_bin in "$target_dir"/*/release/"$bin"; do
        [[ -x "$triple_bin" ]] && candidates+=("$triple_bin")
    done
    if [[ "${#candidates[@]}" -gt 1 ]]; then
        echo "error: ambiguous prebuilt '$bin' binaries (${candidates[*]}); set CARGO_BUILD_TARGET=<triple> or omit --skip-build" >&2
        exit 1
    elif [[ "${#candidates[@]}" -eq 1 ]]; then
        printf '%s\n' "${candidates[0]}"
    else
        printf '%s\n' "$target_dir/release/$bin"
    fi
}

verify_arm64_binary() {
    local bin="$1"
    local archs
    archs="$(lipo -archs "$bin" 2>/dev/null || true)"
    if [[ "$archs" != "arm64" ]]; then
        echo "error: expected single-architecture arm64 Mach-O binary at $bin (found archs: '${archs:-unknown}')" >&2
        exit 1
    fi
}

# Match Info.plist LSMinimumSystemVersion (15.0+) for Hypervisor.framework EL2 / GIC symbols.
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-15.0}"

if [[ "$SKIP_BUILD" -eq 0 ]]; then
    echo "==> Building rewind CLI (release, macOS $MACOSX_DEPLOYMENT_TARGET+)..."
    REWIND_BIN="$(cargo_build_bin "$ROOT/Cargo.toml" rewind)"
    echo "==> Building rewind-app desktop UI (release, macOS $MACOSX_DEPLOYMENT_TARGET+)..."
    APP_BIN="$(cargo_build_bin "$ROOT/crates/rewind-app/Cargo.toml" rewind-app)"
else
    REWIND_TARGET_DIR="$(cargo_target_dir "$ROOT/Cargo.toml")"
    APP_TARGET_DIR="$(cargo_target_dir "$ROOT/crates/rewind-app/Cargo.toml")"
    REWIND_BIN="$(resolve_prebuilt_bin "$REWIND_TARGET_DIR" rewind)"
    APP_BIN="$(resolve_prebuilt_bin "$APP_TARGET_DIR" rewind-app)"
fi

if [[ -z "$REWIND_BIN" || ! -x "$REWIND_BIN" ]]; then
    echo "error: missing CLI binary at '${REWIND_BIN:-<empty>}'" >&2
    exit 1
fi
if [[ -z "$APP_BIN" || ! -x "$APP_BIN" ]]; then
    echo "error: missing app binary at '${APP_BIN:-<empty>}'" >&2
    exit 1
fi

verify_arm64_binary "$REWIND_BIN"
verify_arm64_binary "$APP_BIN"

# Derive Info.plist LSMinimumSystemVersion from the actual Mach-O binaries (at least 15.0).
macho_minos() {
    otool -l "$1" | awk '/cmd LC_BUILD_VERSION/{f=1} f && /minos /{print $2; exit}'
}
REWIND_MINOS="$(macho_minos "$REWIND_BIN")"
APP_MINOS="$(macho_minos "$APP_BIN")"
MIN_MACOS="$(printf '%s\n' "15.0" "$REWIND_MINOS" "$APP_MINOS" | awk 'NF' | sort -V | tail -n1)"
echo "==> Min OS:   macOS $MIN_MACOS (rewind=$REWIND_MINOS, rewind-app=$APP_MINOS)"

OUT_DIR="$(dirname "$OUT")"
mkdir -p "$OUT_DIR"

TMPDIR_WORK="$(mktemp -d)"
STAGE_PARENT="$(mktemp -d "$OUT_DIR/.rewind-stage.XXXXXX")"
BACKUP=""
OUT_PUBLISHED=0
APP_DEST="/Applications/Rewind VM.app"
INSTALL_STAGE=""
INSTALL_BACKUP=""
INSTALL_PUBLISHED=0

cleanup() {
    local rc=$?
    local keep_stage=0
    local keep_install_stage=0

    # If publishing $OUT was interrupted or failed verification, restore the
    # previous bundle before cleaning up. Never delete $BACKUP if rollback fails.
    if [[ -n "$BACKUP" && -e "$BACKUP" && "$OUT_PUBLISHED" -eq 0 ]]; then
        if [[ ! -e "$OUT" ]]; then
            if ! mv "$BACKUP" "$OUT"; then
                echo "warning: failed to restore previous bundle from '$BACKUP' to '$OUT'; backup preserved" >&2
                keep_stage=1
            fi
        else
            local bad="$STAGE_PARENT/failed.app"
            if mv "$OUT" "$bad" && mv "$BACKUP" "$OUT"; then
                chmod -R u+w "$bad" 2>/dev/null || true
                rm -rf "$bad" 2>/dev/null || true
            else
                echo "warning: failed to restore previous bundle from '$BACKUP' to '$OUT'; backup preserved" >&2
                keep_stage=1
            fi
        fi
    fi

    if [[ -n "$INSTALL_BACKUP" && -e "$INSTALL_BACKUP" && "$INSTALL_PUBLISHED" -eq 0 ]]; then
        if [[ ! -e "$APP_DEST" ]]; then
            if ! mv "$INSTALL_BACKUP" "$APP_DEST"; then
                echo "warning: failed to restore previous bundle from '$INSTALL_BACKUP' to '$APP_DEST'; backup preserved" >&2
                keep_install_stage=1
            fi
        else
            local bad_inst="$INSTALL_STAGE/failed.app"
            if mv "$APP_DEST" "$bad_inst" && mv "$INSTALL_BACKUP" "$APP_DEST"; then
                chmod -R u+w "$bad_inst" 2>/dev/null || true
                rm -rf "$bad_inst" 2>/dev/null || true
            else
                echo "warning: failed to restore previous bundle from '$INSTALL_BACKUP' to '$APP_DEST'; backup preserved" >&2
                keep_install_stage=1
            fi
        fi
    fi

    if [[ -n "$TMPDIR_WORK" ]]; then
        chmod -R u+w "$TMPDIR_WORK" 2>/dev/null || true
        rm -rf "$TMPDIR_WORK"
    fi
    if [[ "$keep_stage" -eq 0 && -n "$STAGE_PARENT" ]]; then
        chmod -R u+w "$STAGE_PARENT" 2>/dev/null || true
        rm -rf "$STAGE_PARENT"
    fi
    if [[ "$keep_install_stage" -eq 0 && -n "$INSTALL_STAGE" ]]; then
        chmod -R u+w "$INSTALL_STAGE" 2>/dev/null || true
        rm -rf "$INSTALL_STAGE"
    fi
    return "$rc"
}
trap 'exit 130' INT
trap 'exit 143' TERM
trap cleanup EXIT

echo "==> Generating AppIcon.icns..."
ICONSET="$TMPDIR_WORK/AppIcon.iconset"
ICNS="$TMPDIR_WORK/AppIcon.icns"
swift "$ROOT/tools/make-macos-icon.swift" "$ICONSET"
iconutil -c icns "$ICONSET" -o "$ICNS"

# Assemble, sign, and verify on the destination filesystem before replacing $OUT.
STAGE="$STAGE_PARENT/Rewind VM.app"
echo "==> Assembling staged bundle..."
mkdir -p \
    "$STAGE/Contents/MacOS" \
    "$STAGE/Contents/Resources/proto/rewind/cluster/v1"

sed -e "s/@VERSION@/$VERSION/g" -e "s/@MIN_MACOS@/$MIN_MACOS/g" \
    "$ROOT/macos/Info.plist.in" > "$STAGE/Contents/Info.plist"
cp "$APP_BIN" "$STAGE/Contents/MacOS/rewind-app"
cp "$REWIND_BIN" "$STAGE/Contents/MacOS/rewind"
chmod 755 "$STAGE/Contents/MacOS/rewind-app" "$STAGE/Contents/MacOS/rewind"

cp "$ICNS" "$STAGE/Contents/Resources/AppIcon.icns"
cp "$ROOT/LICENSE" "$STAGE/Contents/Resources/LICENSE"
cp "$ROOT/crates/rewind-app/LICENSE" "$STAGE/Contents/Resources/LICENSE-APP"
cp "$ROOT/proto/rewind/cluster/v1/cluster.proto" "$STAGE/Contents/Resources/proto/rewind/cluster/v1/cluster.proto"

if [[ -n "$GUEST_KERNEL" && -n "$GUEST_INITRD" ]]; then
    mkdir -p "$STAGE/Contents/Resources/guest"
    cp "$GUEST_KERNEL" "$STAGE/Contents/Resources/guest/Image"
    cp "$GUEST_INITRD" "$STAGE/Contents/Resources/guest/initrd"
    if [[ -n "$GUEST_NESTED" && -f "$GUEST_NESTED" ]]; then
        cp "$GUEST_NESTED" "$STAGE/Contents/Resources/guest/Image-nested"
    fi
fi

if [[ -n "$FONTS_DIR" && -d "$FONTS_DIR" ]]; then
    mkdir -p "$STAGE/Contents/Resources/fonts"
    cp "$FONTS_DIR"/*.ttf "$FONTS_DIR"/*.otf "$STAGE/Contents/Resources/fonts/" 2>/dev/null || true
fi

# Strip extended attributes / resource forks before signing.
xattr -cr "$STAGE"

SIGN_FLAGS=(--force --sign "$SIGN_IDENTITY")
if [[ "$SIGN_IDENTITY" != "-" ]]; then
    SIGN_FLAGS+=(--options runtime --timestamp)
fi

echo "==> Signing bundled rewind CLI (with com.apple.security.hypervisor)..."
codesign "${SIGN_FLAGS[@]}" \
    --entitlements "$ROOT/crates/rewind/entitlements.plist" \
    "$STAGE/Contents/MacOS/rewind"

echo "==> Signing Rewind VM.app bundle..."
codesign "${SIGN_FLAGS[@]}" \
    --entitlements "$ROOT/macos/rewind-app.entitlements.plist" \
    "$STAGE"

echo "==> Verifying staged signature..."
codesign --verify --deep --strict --verbose=2 "$STAGE"
echo "==> Bundled CLI entitlements:"
codesign -d --entitlements - "$STAGE/Contents/MacOS/rewind" 2>&1 | sed 's/^/    /'

echo "==> Publishing staged bundle to $OUT..."
if [[ -e "$OUT" ]]; then
    BACKUP="$STAGE_PARENT/prev.app"
    mv "$OUT" "$BACKUP"
fi
mv "$STAGE" "$OUT"
codesign --verify --deep --strict "$OUT"
OUT_PUBLISHED=1

if [[ "$MAKE_DMG" -eq 1 ]]; then
    DMG_PATH="$OUT_DIR/Rewind-VM-${VERSION}-arm64.dmg"
    DMG_STAGE="$TMPDIR_WORK/dmg"
    STAGED_DMG="$STAGE_PARENT/Rewind-VM-${VERSION}-arm64.dmg"
    mkdir -p "$DMG_STAGE"
    cp -R "$OUT" "$DMG_STAGE/Rewind VM.app"
    ln -s /Applications "$DMG_STAGE/Applications"
    echo "==> Creating staged DMG..."
    hdiutil create \
        -volname "Rewind VM $VERSION" \
        -srcfolder "$DMG_STAGE" \
        -ov -format UDZO \
        "$STAGED_DMG"
    if [[ "$SIGN_IDENTITY" != "-" ]]; then
        codesign --force --timestamp --sign "$SIGN_IDENTITY" "$STAGED_DMG"
        codesign --verify --verbose=2 "$STAGED_DMG"
    fi
    echo "==> Publishing DMG to $DMG_PATH..."
    mv -f "$STAGED_DMG" "$DMG_PATH"
fi

if [[ "$INSTALL_APP" -eq 1 ]]; then
    OUT_REAL="$(realpath "$OUT")"
    DEST_REAL="$(realpath "$APP_DEST" 2>/dev/null || printf '%s\n' "$APP_DEST")"
    if [[ "$OUT_REAL" == "$DEST_REAL" ]]; then
        echo "==> Output is already at $APP_DEST; skipping redundant install copy."
    else
        echo "==> Installing to $APP_DEST..."
        verify_replaceable_bundle "$APP_DEST"
        INSTALL_STAGE="$(mktemp -d "/Applications/.rewind-install.XXXXXX")"
        cp -R "$OUT" "$INSTALL_STAGE/Rewind VM.app"
        if [[ -e "$APP_DEST" ]]; then
            INSTALL_BACKUP="$INSTALL_STAGE/prev.app"
            mv "$APP_DEST" "$INSTALL_BACKUP"
        fi
        mv "$INSTALL_STAGE/Rewind VM.app" "$APP_DEST"
        codesign --verify --deep --strict "$APP_DEST"
        INSTALL_PUBLISHED=1
    fi
fi

echo "==> Done: $OUT"
