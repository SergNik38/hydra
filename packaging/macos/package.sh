#!/usr/bin/env bash
# Build a macOS Hydra.app and a Hydra-<version>-<arch>.zip for the host
# architecture in dist/. Usage: packaging/macos/package.sh [--debug]
# HYDRA_TORRENT_LIB_DIR defaults to
# crates/hydra-torrent/bridge/build/macos-<arch>/stage/lib and must contain
# libhydra_torrent_bridge.dylib; cargo's build script copies it into the profile
# beside hydra. A local Legendary is bundled when
# legendary/darwin/<arch>/legendary (or $HYDRA_LEGENDARY_DIR/legendary) exists
# and matches the pinned SHA-256 in the Legendary manifest. Nothing is
# downloaded. The app links the build machine's Homebrew FFmpeg and dav1d
# (and their transitive dylibs); they are not bundled yet.
set -euo pipefail

die() { echo "package.sh: $*" >&2; exit 1; }

DEBUG=0
for arg in "$@"; do
  case "$arg" in
    --debug) DEBUG=1 ;;
    -h|--help) echo "usage: $0 [--debug]"; exit 0 ;;
    *) die "unknown argument: $arg (usage: $0 [--debug])" ;;
  esac
done

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
OUT_BASE="$REPO/dist"
APP_OUT="$OUT_BASE/Hydra.app"
if [ -L "$OUT_BASE" ] || [ -L "$APP_OUT" ]; then
  die "refusing symlinked output path: $APP_OUT"
fi
if [ -e "$APP_OUT" ]; then
  [ -d "$APP_OUT" ] || die "refusing non-directory output: $APP_OUT"
  die "refusing to overwrite existing $APP_OUT; move it aside first"
fi

HOST_ARCH=$(uname -m)
BRIDGE_DIR="${HYDRA_TORRENT_LIB_DIR:-$REPO/crates/hydra-torrent/bridge/build/macos-$HOST_ARCH/stage/lib}"
[ -d "$BRIDGE_DIR" ] \
  || die "missing torrent bridge directory: $BRIDGE_DIR (set HYDRA_TORRENT_LIB_DIR)"
HYDRA_TORRENT_LIB_DIR=$(cd "$BRIDGE_DIR" && pwd)
[ -f "$HYDRA_TORRENT_LIB_DIR/libhydra_torrent_bridge.dylib" ] \
  || die "missing $HYDRA_TORRENT_LIB_DIR/libhydra_torrent_bridge.dylib"
export HYDRA_TORRENT_LIB_DIR

[ -f "$REPO/VERSION" ] || die "missing VERSION"
VERSION=$(tr -d '[:space:]' < "$REPO/VERSION")
[ -n "$VERSION" ] || die "empty VERSION"
[[ "$VERSION" =~ ^[0-9A-Za-z._-]+$ ]] || die "unsupported VERSION: $VERSION"

case "$HOST_ARCH" in
  arm64|aarch64) LEGENDARY_ARCH=arm64; ARTIFACT_ARCH=arm64 ;;
  x86_64) LEGENDARY_ARCH=x64; ARTIFACT_ARCH=x64 ;;
  *) die "unsupported host architecture: $HOST_ARCH" ;;
esac
ZIP_OUT="$OUT_BASE/Hydra-$VERSION-$ARTIFACT_ARCH.zip"
if [ -L "$ZIP_OUT" ] || [ -e "$ZIP_OUT" ]; then
  die "refusing to overwrite existing $ZIP_OUT; move it aside first"
fi

TARGET="${CARGO_TARGET_DIR:-$REPO/target}"
mkdir -p "$TARGET"
TARGET=$(cd "$TARGET" && pwd)
export CARGO_TARGET_DIR="$TARGET"
PROFILE=release
BUILD_ARGS=(--locked -p hydra-gpui)
if [ "$DEBUG" = 1 ]; then
  PROFILE=debug
else
  BUILD_ARGS+=(--release)
fi
PROFILE_DIR="$TARGET/$PROFILE"

echo "Building hydra ($PROFILE) for $HOST_ARCH..."
(
  cd "$REPO"
  HYDRA_UPDATE_RELEASES_FEED=off cargo build "${BUILD_ARGS[@]}"
)

HYDRA="$PROFILE_DIR/hydra"
BRIDGE="$PROFILE_DIR/libhydra_torrent_bridge.dylib"
for file in "$HYDRA" "$BRIDGE" \
  "$REPO/binaries/7zz" "$REPO/packaging/macos/icon.icns" \
  "$REPO/packaging/macos/Info.plist"; do
  [ -f "$file" ] || die "missing $file"
done
[ -x "$HYDRA" ] || die "not executable: $HYDRA"

STAGE=$(mktemp -d "${TMPDIR:-/tmp}/hydra-macos.XXXXXX")
touch "$STAGE/.hydra-stage"
ZIP_TMP=""
cleanup() {
  if [ -n "${ZIP_TMP:-}" ] && [ -f "$ZIP_TMP" ]; then
    rm -f -- "$ZIP_TMP"
  fi
  if [ -n "${STAGE:-}" ] && [ -f "$STAGE/.hydra-stage" ]; then
    rm -rf -- "$STAGE"
  fi
}
trap cleanup EXIT

APP="$STAGE/Hydra.app"
MACOS="$APP/Contents/MacOS"
RESOURCES="$APP/Contents/Resources"
mkdir -p "$MACOS" "$RESOURCES/licenses"

cp "$HYDRA" "$MACOS/hydra"
cp "$BRIDGE" "$MACOS/libhydra_torrent_bridge.dylib"
cp "$REPO/binaries/7zz" "$MACOS/7zz"
chmod 755 "$MACOS/hydra" "$MACOS/7zz" "$MACOS/libhydra_torrent_bridge.dylib"

cp "$REPO/packaging/macos/icon.icns" "$RESOURCES/icon.icns"
cp "$REPO/packaging/macos/Info.plist" "$APP/Contents/Info.plist"
plutil -replace CFBundleShortVersionString -string "$VERSION" "$APP/Contents/Info.plist"
plutil -replace CFBundleVersion -string "$VERSION" "$APP/Contents/Info.plist"
plutil -lint "$APP/Contents/Info.plist" >/dev/null

cp "$REPO/LICENSE" "$REPO/NOTICE" "$RESOURCES/"
cp "$REPO/binaries/7-Zip-License-24.09.txt" "$RESOURCES/licenses/7-Zip-License.txt"
cp "$REPO/binaries/7-Zip-NOTICE.txt" "$REPO/binaries/LGPL-2.1.txt" "$RESOURCES/licenses/"
cp "$REPO/crates/hydra-archive/LICENSE-UNRAR" "$RESOURCES/licenses/"
cp "$REPO/crates/hydra-gpui/assets/fonts/OFL.txt" "$RESOURCES/licenses/OFL-NotoSans.txt"
cp "$REPO/crates/hydra-gpui/assets/fonts/OFL-SpaceGrotesk.txt" "$RESOURCES/licenses/"
BRIDGE_NOTICE="$HYDRA_TORRENT_LIB_DIR/THIRD_PARTY_NOTICES.txt"
[ -f "$BRIDGE_NOTICE" ] || BRIDGE_NOTICE="$PROFILE_DIR/THIRD_PARTY_NOTICES.txt"
if [ -f "$BRIDGE_NOTICE" ]; then
  cp "$BRIDGE_NOTICE" "$RESOURCES/licenses/torrent-bridge-THIRD_PARTY_NOTICES.txt"
else
  echo "warning: no torrent bridge THIRD_PARTY_NOTICES.txt found; licenses/ omits it" >&2
fi

LEGENDARY_SRC="${HYDRA_LEGENDARY_DIR:-$REPO/legendary/darwin/$LEGENDARY_ARCH}"
if [ -f "$LEGENDARY_SRC/legendary" ]; then
  MANIFEST="$REPO/crates/hydra-epic/data/legendary-manifest.json"
  expected_sha=$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1], encoding="utf-8"))["artifacts"]["darwin"][sys.argv[2]]["sha256"])' \
    "$MANIFEST" "$LEGENDARY_ARCH") \
    || die "could not read Legendary manifest: $MANIFEST"
  actual_sha=$(shasum -a 256 "$LEGENDARY_SRC/legendary" | awk '{print $1}')
  [ -n "$expected_sha" ] && [ "$actual_sha" = "$expected_sha" ] \
    || die "Legendary SHA-256 mismatch for $LEGENDARY_SRC/legendary (expected $expected_sha, got $actual_sha)"
  mkdir -p "$MACOS/legendary" "$RESOURCES/licenses/legendary"
  cp "$LEGENDARY_SRC/legendary" "$MACOS/legendary/legendary"
  chmod 755 "$MACOS/legendary/legendary"
  cp "$REPO/resources/legendary/LICENSE" "$REPO/resources/legendary/NOTICE.md" \
    "$REPO/resources/legendary/THIRD_PARTY_NOTICES.txt" "$RESOURCES/licenses/legendary/"
else
  echo "note: no local Legendary at $LEGENDARY_SRC/legendary; Epic sign-in stays unavailable" >&2
fi

# Sign nested code first, then seal the bundle (no --deep signing).
codesign_nested() {
  codesign --force --sign - "$1"
  codesign --verify --strict "$1"
}
codesign_nested "$MACOS/libhydra_torrent_bridge.dylib"
codesign_nested "$MACOS/7zz"
if [ -f "$MACOS/legendary/legendary" ]; then
  codesign_nested "$MACOS/legendary/legendary"
fi
codesign --force --sign - "$APP"
codesign --verify --deep --strict --verbose=2 "$APP"

mkdir -p "$OUT_BASE"
if [ -e "$APP_OUT" ] || [ -L "$APP_OUT" ]; then
  die "output appeared while packaging: $APP_OUT"
fi
if [ -e "$ZIP_OUT" ] || [ -L "$ZIP_OUT" ]; then
  die "output appeared while packaging: $ZIP_OUT"
fi
mv "$APP" "$APP_OUT"
ZIP_TMP=$(mktemp "$OUT_BASE/.Hydra-zip.XXXXXX")
ditto -c -k --keepParent "$APP_OUT" "$ZIP_TMP"
if [ -e "$ZIP_OUT" ] || [ -L "$ZIP_OUT" ]; then
  die "output appeared while packaging: $ZIP_OUT"
fi
mv "$ZIP_TMP" "$ZIP_OUT"
chmod 644 "$ZIP_OUT"
ZIP_TMP=""
echo "$APP_OUT"
echo "$ZIP_OUT"
