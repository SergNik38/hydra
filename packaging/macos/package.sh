#!/usr/bin/env bash
# Build a self-contained Hydra.app and a Hydra-<version>-<arch>.zip in dist/
# for a target architecture. Usage:
#   packaging/macos/package.sh [--arch arm64|x86_64] [--debug] [--media-prefix DIR]
#
# --arch defaults to the host architecture. A host-architecture build keeps
# the native flow (cargo runs without --target). A different target is a cross
# build: it uses the <target>-apple-darwin Rust target and
# CARGO_TARGET_DIR/<triple>/<profile> for cargo output. Cross builds default
# MACOSX_DEPLOYMENT_TARGET to 13.0, set PKG_CONFIG_ALLOW_CROSS=1, and provide
# target-specific clang CC/CXX/AR/RANLIB environment for C dependencies.
#
# HYDRA_TORRENT_LIB_DIR defaults to
# crates/hydra-torrent/bridge/build/macos-<target-arch>/stage/lib and must
# contain libhydra_torrent_bridge.dylib; cargo's build script copies it into
# the profile beside hydra. Build it for a cross target with
# `bash packaging/macos/build-bridge.sh --arch <target-arch>`. A local Legendary
# is bundled when legendary/darwin/<legendary-arch>/legendary
# (or $HYDRA_LEGENDARY_DIR/legendary) exists and matches the pinned SHA-256 in
# the Legendary manifest. Nothing is downloaded.
#
# FFmpeg and dav1d come from the private media prefix, not from Homebrew. Its
# location is, in order: --media-prefix DIR, HYDRA_MEDIA_PREFIX, or
# $HOME/.cache/hydra/media-macos-<target-arch>. Build it first with
# `bash tools/package/build-media-deps-macos.sh` (add --arch <target-arch>
# when cross-compiling). package.sh prepends the prefix's lib/pkgconfig to
# PKG_CONFIG_PATH, verifies that pkg-config resolves every FFmpeg/dav1d package
# inside the prefix, forces their sys crates to re-run their pkg-config probes,
# and bundles every non-system dylib into Contents/Frameworks with
# bundle-dylibs.py. After signing, it verifies that every non-system dependency
# of every Mach-O in the app resolves inside the bundle. The app binary and
# every bundled dylib must also contain the target architecture. The resulting
# app has no runtime dependency on Homebrew dylibs.
set -euo pipefail

die() { echo "package.sh: $*" >&2; exit 1; }

usage() {
  cat <<EOF
usage: $0 [--arch arm64|x86_64] [--debug] [--media-prefix DIR]

  --arch ARCH         target architecture (default: host architecture)
  --debug             build and package the debug profile
  --media-prefix DIR  FFmpeg/dav1d prefix (default: HYDRA_MEDIA_PREFIX or
                      \$HOME/.cache/hydra/media-macos-<arch>)
EOF
}

DEBUG=0
ARCH=""
ARCH_SET=0
MEDIA_PREFIX_CLI=""
MEDIA_PREFIX_CLI_SET=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --arch)
      [ "$#" -ge 2 ] || die "--arch requires an architecture argument (arm64 or x86_64)"
      ARCH=$2
      ARCH_SET=1
      shift 2
      ;;
    --arch=*)
      ARCH=${1#--arch=}
      ARCH_SET=1
      shift
      ;;
    --debug)
      DEBUG=1
      shift
      ;;
    --media-prefix)
      [ "$#" -ge 2 ] || die "--media-prefix requires a directory argument"
      MEDIA_PREFIX_CLI=$2
      MEDIA_PREFIX_CLI_SET=1
      shift 2
      ;;
    --media-prefix=*)
      MEDIA_PREFIX_CLI=${1#--media-prefix=}
      MEDIA_PREFIX_CLI_SET=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown argument: $1 (usage: $0 [--arch arm64|x86_64] [--debug] [--media-prefix DIR])"
      ;;
  esac
done

case "$ARCH" in
  "") ;;
  arm64|aarch64) ARCH=arm64 ;;
  x86_64|amd64) ARCH=x86_64 ;;
  *) die "unsupported architecture: $ARCH (use arm64 or x86_64)" ;;
esac
if [ "$ARCH_SET" = 1 ] && [ -z "$ARCH" ]; then
  die "the --arch value must not be empty (use arm64 or x86_64)"
fi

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
case "$HOST_ARCH" in
  arm64|aarch64) HOST_ARCH=arm64 ;;
  x86_64|amd64) HOST_ARCH=x86_64 ;;
  *) die "unsupported host architecture: $HOST_ARCH" ;;
esac
TARGET_ARCH=${ARCH:-$HOST_ARCH}
CROSS=0
if [ "$TARGET_ARCH" != "$HOST_ARCH" ]; then
  CROSS=1
fi
case "$TARGET_ARCH" in
  arm64)
    CARGO_TARGET_TRIPLE=aarch64-apple-darwin
    LEGENDARY_ARCH=arm64
    ARTIFACT_ARCH=arm64
    ;;
  x86_64)
    CARGO_TARGET_TRIPLE=x86_64-apple-darwin
    LEGENDARY_ARCH=x64
    ARTIFACT_ARCH=x64
    ;;
  *) die "unsupported target architecture: $TARGET_ARCH (use arm64 or x86_64)" ;;
esac
if [ "$CROSS" = 1 ]; then
  MEDIA_BUILD_COMMAND="bash tools/package/build-media-deps-macos.sh --arch $TARGET_ARCH"
  BRIDGE_BUILD_COMMAND="bash packaging/macos/build-bridge.sh --arch $TARGET_ARCH"
else
  MEDIA_BUILD_COMMAND="bash tools/package/build-media-deps-macos.sh"
  BRIDGE_BUILD_COMMAND="bash packaging/macos/build-bridge.sh"
fi

command -v lipo >/dev/null 2>&1 \
  || die "lipo is required to verify the target architecture of Mach-O files"
check_target_arch() {
  local file=$1 label=$2 archs
  if ! archs=$(lipo -archs "$file" 2>&1); then
    die "cannot determine the architectures of $label: $file
  lipo -archs: $archs"
  fi
  archs=$(printf '%s\n' "$archs" | tr '\n' ' ')
  archs=${archs% }
  case " $archs " in
    *" $TARGET_ARCH "*) ;;
    *) die "$label is not built for $TARGET_ARCH: $file (lipo -archs: $archs)" ;;
  esac
}

# Resolve the private FFmpeg/dav1d prefix before doing any expensive work.
if [ "$MEDIA_PREFIX_CLI_SET" = 1 ]; then
  MEDIA_PREFIX=$MEDIA_PREFIX_CLI
elif [ -n "${HYDRA_MEDIA_PREFIX:-}" ]; then
  MEDIA_PREFIX=$HYDRA_MEDIA_PREFIX
else
  [ -n "${HOME:-}" ] || die "HOME is not set; pass --media-prefix DIR"
  MEDIA_PREFIX="$HOME/.cache/hydra/media-macos-$TARGET_ARCH"
fi
[ -n "$MEDIA_PREFIX" ] || die "the media prefix must not be empty"
case "$MEDIA_PREFIX" in
  /*) ;;
  *) MEDIA_PREFIX="$PWD/$MEDIA_PREFIX" ;;
esac
while [ "$MEDIA_PREFIX" != "/" ] && [ "${MEDIA_PREFIX%/}" != "$MEDIA_PREFIX" ]; do
  MEDIA_PREFIX=${MEDIA_PREFIX%/}
done
[ "$MEDIA_PREFIX" != "/" ] || die "refusing the filesystem root as the media prefix"
if [ ! -d "$MEDIA_PREFIX" ]; then
  die "media prefix not found: $MEDIA_PREFIX
  build it first with: $MEDIA_BUILD_COMMAND
  (for another location: $MEDIA_BUILD_COMMAND --prefix DIR)"
fi
MEDIA_PREFIX=$(cd "$MEDIA_PREFIX" && pwd -P)
MEDIA_LIB_DIR="$MEDIA_PREFIX/lib"
MEDIA_PC_DIR="$MEDIA_LIB_DIR/pkgconfig"
MEDIA_PACKAGES=(libavcodec libavformat libavutil libavfilter libavdevice libswscale libswresample dav1d)
MEDIA_LIBRARY_FILES=(libavcodec libavformat libavutil libavfilter libavdevice libswscale libswresample libdav1d)
MEDIA_LICENSES=(FFmpeg-LGPL-2.1.txt FFmpeg-NOTICE.txt dav1d-COPYING.txt)
for package in "${MEDIA_PACKAGES[@]}"; do
  [ -f "$MEDIA_PC_DIR/$package.pc" ] \
    || die "incomplete media prefix: missing $MEDIA_PC_DIR/$package.pc (run $MEDIA_BUILD_COMMAND first)"
done
for lib in "${MEDIA_LIBRARY_FILES[@]}"; do
  [ -e "$MEDIA_LIB_DIR/$lib.dylib" ] \
    || die "incomplete media prefix: missing $MEDIA_LIB_DIR/$lib.dylib (run $MEDIA_BUILD_COMMAND first)"
done
for license in "${MEDIA_LICENSES[@]}"; do
  [ -f "$MEDIA_PREFIX/licenses/$license" ] \
    || die "incomplete media prefix: missing $MEDIA_PREFIX/licenses/$license (run $MEDIA_BUILD_COMMAND first)"
done
for lib in "${MEDIA_LIBRARY_FILES[@]}"; do
  check_target_arch "$MEDIA_LIB_DIR/$lib.dylib" "media library $lib.dylib"
done

export PKG_CONFIG_PATH="$MEDIA_PC_DIR${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
command -v pkg-config >/dev/null 2>&1 \
  || die "pkg-config is required to build with the media prefix (for example: brew install pkg-config)"
verify_media_package() {
  local package=$1 prefix
  prefix=$(pkg-config --variable=prefix "$package") \
    || die "pkg-config cannot find $package after setting PKG_CONFIG_PATH=$PKG_CONFIG_PATH"
  [ -n "$prefix" ] || die "pkg-config returned an empty prefix for $package"
  [ -d "$prefix" ] || die "pkg-config prefix for $package does not exist: $prefix"
  prefix=$(cd "$prefix" && pwd -P)
  case "$prefix/" in
    "$MEDIA_PREFIX"/*) ;;
    *)
      die "$package resolves to $prefix, outside the media prefix $MEDIA_PREFIX (check PKG_CONFIG_PATH=$PKG_CONFIG_PATH)"
      ;;
  esac
}
for package in "${MEDIA_PACKAGES[@]}"; do
  verify_media_package "$package"
done
echo "Using media prefix: $MEDIA_PREFIX"

[ -f "$REPO/VERSION" ] || die "missing VERSION"
VERSION=$(tr -d '[:space:]' < "$REPO/VERSION")
[ -n "$VERSION" ] || die "empty VERSION"
[[ "$VERSION" =~ ^[0-9A-Za-z._-]+$ ]] || die "unsupported VERSION: $VERSION"
ZIP_OUT="$OUT_BASE/Hydra-$VERSION-$ARTIFACT_ARCH.zip"
if [ -L "$ZIP_OUT" ] || [ -e "$ZIP_OUT" ]; then
  die "refusing to overwrite existing $ZIP_OUT; move it aside first"
fi

BRIDGE_DIR="${HYDRA_TORRENT_LIB_DIR:-$REPO/crates/hydra-torrent/bridge/build/macos-$TARGET_ARCH/stage/lib}"
[ -d "$BRIDGE_DIR" ] \
  || die "missing torrent bridge directory: $BRIDGE_DIR (build it with: $BRIDGE_BUILD_COMMAND, or set HYDRA_TORRENT_LIB_DIR)"
HYDRA_TORRENT_LIB_DIR=$(cd "$BRIDGE_DIR" && pwd)
[ -f "$HYDRA_TORRENT_LIB_DIR/libhydra_torrent_bridge.dylib" ] \
  || die "missing $HYDRA_TORRENT_LIB_DIR/libhydra_torrent_bridge.dylib (build the bridge with: $BRIDGE_BUILD_COMMAND, or set HYDRA_TORRENT_LIB_DIR)"
check_target_arch "$HYDRA_TORRENT_LIB_DIR/libhydra_torrent_bridge.dylib" "torrent bridge"
export HYDRA_TORRENT_LIB_DIR

if [ "$CROSS" = 1 ]; then
  # pkg-config's Rust wrapper refuses to use the host pkg-config for a
  # different target unless this is set; the media prefix's .pc files point at
  # the target libraries, so cross-compilation is intentional here.
  export PKG_CONFIG_ALLOW_CROSS=1
  export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-13.0}"
  case "$TARGET_ARCH" in
    arm64)
      export CC_aarch64_apple_darwin="${CC_aarch64_apple_darwin:-clang}"
      export CXX_aarch64_apple_darwin="${CXX_aarch64_apple_darwin:-clang++}"
      export AR_aarch64_apple_darwin="${AR_aarch64_apple_darwin:-ar}"
      export RANLIB_aarch64_apple_darwin="${RANLIB_aarch64_apple_darwin:-ranlib}"
      export CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER="${CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER:-clang}"
      ;;
    x86_64)
      export CC_x86_64_apple_darwin="${CC_x86_64_apple_darwin:-clang}"
      export CXX_x86_64_apple_darwin="${CXX_x86_64_apple_darwin:-clang++}"
      export AR_x86_64_apple_darwin="${AR_x86_64_apple_darwin:-ar}"
      export RANLIB_x86_64_apple_darwin="${RANLIB_x86_64_apple_darwin:-ranlib}"
      export CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER="${CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER:-clang}"
      ;;
  esac
  echo "Cross-compiling for $TARGET_ARCH ($CARGO_TARGET_TRIPLE) from $HOST_ARCH"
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
if [ "$CROSS" = 1 ]; then
  BUILD_ARGS+=(--target "$CARGO_TARGET_TRIPLE")
  PROFILE_DIR="$TARGET/$CARGO_TARGET_TRIPLE/$PROFILE"
fi

# ffmpeg-sys-next and dav1d-sys embed pkg-config results in their build-script
# output. Cargo may keep that output across a PKG_CONFIG_PATH change, so drop
# just these packages first: a target cache built against Homebrew must not
# leak into this build.
echo "Refreshing FFmpeg/dav1d pkg-config probes..."
CLEAN_ARGS=(-p ffmpeg-sys-next -p dav1d-sys)
if [ "$CROSS" = 1 ]; then
  CLEAN_ARGS+=(--target "$CARGO_TARGET_TRIPLE")
fi
(
  cd "$REPO"
  cargo clean "${CLEAN_ARGS[@]}"
)
echo "Building hydra ($PROFILE) for $TARGET_ARCH..."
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
check_target_arch "$HYDRA" "app binary"
check_target_arch "$BRIDGE" "torrent bridge"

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
FRAMEWORKS="$APP/Contents/Frameworks"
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
for license in "${MEDIA_LICENSES[@]}"; do
  cp "$MEDIA_PREFIX/licenses/$license" "$RESOURCES/licenses/$license"
done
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

# Copy FFmpeg/dav1d (and any other non-system dylibs) from the media prefix,
# rewrite their install names to @rpath, and fail if anything is left pointing
# outside the app.
echo "Bundling FFmpeg/dav1d and transitive dylibs..."
python3 -I "$REPO/packaging/macos/bundle-dylibs.py" \
  --app "$APP" \
  --main-executable "Contents/MacOS/hydra" \
  --lib-dir "$MEDIA_LIB_DIR"
for stem in "${MEDIA_LIBRARY_FILES[@]}"; do
  [ -n "$(find "$FRAMEWORKS" -maxdepth 1 -type f -name "$stem*.dylib" -print -quit)" ] \
    || die "bundled app is missing $stem*.dylib in $FRAMEWORKS"
done
check_target_arch "$MACOS/hydra" "app binary"
check_target_arch "$MACOS/libhydra_torrent_bridge.dylib" "torrent bridge"
while IFS= read -r -d '' dylib; do
  check_target_arch "$dylib" "bundled dylib"
done < <(find "$FRAMEWORKS" -type f -name '*.dylib' -print0)
for file in "$MACOS/hydra" "$MACOS/7zz" "$MACOS/libhydra_torrent_bridge.dylib"; do
  [ -x "$file" ] || die "not executable: $file"
done
while IFS= read -r -d '' dylib; do
  [ -x "$dylib" ] || die "not executable: $dylib"
done < <(find "$FRAMEWORKS" -type f -name '*.dylib' -print0)

# Sign nested code first, then seal the bundle (no --deep signing).
codesign_nested() {
  codesign --force --sign - "$1"
  codesign --verify --strict "$1"
}
codesign_nested "$MACOS/libhydra_torrent_bridge.dylib"
codesign_nested "$MACOS/7zz"
while IFS= read -r -d '' dylib; do
  codesign_nested "$dylib"
done < <(find "$FRAMEWORKS" -type f -name '*.dylib' -print0)
if [ -f "$MACOS/legendary/legendary" ]; then
  codesign_nested "$MACOS/legendary/legendary"
fi
codesign --force --sign - "$APP"
codesign --verify --deep --strict --verbose=2 "$APP"
python3 -I "$REPO/packaging/macos/bundle-dylibs.py" \
  --app "$APP" --main-executable "Contents/MacOS/hydra" --check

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
