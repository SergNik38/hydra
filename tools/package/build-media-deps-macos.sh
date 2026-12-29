#!/usr/bin/env bash
# Build the private macOS media dependency prefix used by Hydra 5 for the
# target architecture (host by default; arm64 can be cross-compiled):
#   - dav1d 1.5.3 (BSD-2-Clause), shared library
#   - FFmpeg 8.1.2 configured LGPL-2.1-or-later, shared libraries, no programs
# Both are installed into one prefix with a macOS 13.0 deployment target.
set -euo pipefail

FFMPEG_VERSION=8.1.2
FFMPEG_SHA256=464beb5e7bf0c311e68b45ae2f04e9cc2af88851abb4082231742a74d97b524c
FFMPEG_URL="https://ffmpeg.org/releases/ffmpeg-$FFMPEG_VERSION.tar.xz"
DAV1D_VERSION=1.5.3
DAV1D_SHA256=732010aa5ef461fa93355ed2c6c5fedb48ddc4b74e697eaabe8907eaeb943011
DAV1D_URL="https://downloads.videolan.org/pub/videolan/dav1d/$DAV1D_VERSION/dav1d-$DAV1D_VERSION.tar.xz"

HOST_UNAME_ARCH=$(uname -m)
case "$HOST_UNAME_ARCH" in
  arm64|aarch64) HOST_ARCH=arm64 ;;
  x86_64|amd64) HOST_ARCH=x86_64 ;;
  *) HOST_ARCH=$HOST_UNAME_ARCH ;;
esac
# BUILD_ARCH is the target. It defaults to the host architecture and can be
# changed with --arch below.
BUILD_ARCH=$HOST_ARCH
TARGET_ARCH=
MACOS_MIN=13.0
DOWNLOAD_RETRIES=3

MARKER_NAME=.hydra-media-managed
MARKER_LEGACY_CONTENT="Hydra macOS media dependency prefix v1 (FFmpeg + dav1d)"
BUILD_ID_NAME=.build-id

# Shell libraries that the Rust media crate links against, plus dav1d.
REQUIRED_LIBS=(libavcodec libavformat libavutil libswscale libswresample libavfilter libavdevice libdav1d)
REQUIRED_PC=(libavcodec libavformat libavutil libswscale libswresample libavfilter libavdevice dav1d)

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

# Quote a string for a Meson file. Used when generating the dav1d cross file.
meson_quote() {
  local value=$1
  value=${value//\\/\\\\}
  value=${value//\'/\\\'}
  printf "'%s'" "$value"
}

usage() {
  cat <<'EOF'
Usage: tools/package/build-media-deps-macos.sh [--arch ARCH] [--prefix DIR] [-h|--help]

Builds LGPL FFmpeg 8.1.2 and dav1d 1.5.3 from pinned source tarballs as
shared libraries for the selected target architecture, targeting macOS 13.0,
into one private prefix. The default target is the host architecture; arm64
can also be cross-compiled from an x86_64 host.

Options:
  --arch ARCH    Target architecture: x86_64 or arm64 (default: host).
  --prefix DIR   Install prefix. Overrides HYDRA_MEDIA_PREFIX and the default.
  -h, --help     Show this help.

Default prefix:
  ${HYDRA_MEDIA_PREFIX:-$HOME/.cache/hydra/media-macos-<target-arch>}

Requirements on PATH: curl, shasum, tar, make, clang (Xcode command line
tools), xcrun, nasm, meson, ninja, pkg-config, lipo, otool, vtool.
If the Homebrew tools are missing: brew install nasm meson ninja pkg-config
For a userspace build-tools install, add its bin and venv/bin directories to
PATH before running this script.

The prefix is owned by this script (marker .hydra-media-managed). A non-empty
unmanaged directory, or a symlinked prefix/install path, is refused.
EOF
}

PREFIX=
while [ "$#" -gt 0 ]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    --arch)
      [ "$#" -ge 2 ] || die "--arch requires x86_64 or arm64"
      TARGET_ARCH=$2
      shift 2
      ;;
    --arch=*)
      TARGET_ARCH=${1#--arch=}
      shift
      ;;
    --prefix)
      [ "$#" -ge 2 ] || die "--prefix requires a directory argument"
      PREFIX=$2
      shift 2
      ;;
    --prefix=*)
      PREFIX=${1#--prefix=}
      shift
      ;;
    *)
      usage >&2
      die "unknown argument: $1"
      ;;
  esac
done

if [ -n "$TARGET_ARCH" ]; then
  case "$TARGET_ARCH" in
    x86_64|arm64) BUILD_ARCH=$TARGET_ARCH ;;
    *) die "unsupported target architecture: $TARGET_ARCH (use x86_64 or arm64)" ;;
  esac
fi
MARKER_CONTENT="$MARKER_LEGACY_CONTENT; target $BUILD_ARCH"

if [ -z "$PREFIX" ]; then
  PREFIX=${HYDRA_MEDIA_PREFIX:-"$HOME/.cache/hydra/media-macos-$BUILD_ARCH"}
fi
[ -n "$PREFIX" ] || die "the install prefix must not be empty"
[ -n "${HOME:-}" ] || die "HOME is not set"

# Normalize to an absolute path and reject the filesystem root. The prefix
# itself may not be a symlink; child paths are checked after the marker check.
case "$PREFIX" in
  /*) ;;
  *) PREFIX="$PWD/$PREFIX" ;;
esac
while [ "${PREFIX%/}" != "$PREFIX" ]; do PREFIX=${PREFIX%/}; done
[ -n "$PREFIX" ] || die "refusing to use the filesystem root as a prefix"
if [ -L "$PREFIX" ]; then
  die "refusing symlinked prefix: $PREFIX"
fi
if [ -e "$PREFIX" ] && [ ! -d "$PREFIX" ]; then
  die "prefix exists and is not a directory: $PREFIX"
fi

[ "$(uname -s)" = Darwin ] || die "this script builds the macOS release and must run on macOS"
case "$HOST_ARCH" in
  arm64|aarch64|x86_64|amd64) ;;
  *) die "unsupported host architecture: $HOST_ARCH (use macOS on arm64 or x86_64)" ;;
esac

missing=()
for tool in curl shasum tar make meson ninja nasm pkg-config lipo otool vtool; do
  command -v "$tool" >/dev/null 2>&1 || missing+=("$tool")
done
command -v xcrun >/dev/null 2>&1 || missing+=(xcrun)
if [ "${#missing[@]}" -gt 0 ]; then
  die "missing required tools: ${missing[*]}. Install them with: brew install nasm meson ninja pkg-config"
fi

# Keep the build independent of the caller's compiler/linker flags and make
# sure the deployment target is at least macOS 13.0.
unset CFLAGS CPPFLAGS CXXFLAGS OBJCFLAGS LDFLAGS
unset PKG_CONFIG_PATH PKG_CONFIG_LIBDIR PKG_CONFIG_SYSROOT_DIR PKG_CONFIG_ALLOW_SYSTEM_CFLAGS PKG_CONFIG_ALLOW_SYSTEM_LIBS
CLANG=$(xcrun --find clang) || die "clang was not found; install the Xcode command line tools"
SDKROOT=$(xcrun --show-sdk-path) || die "could not locate the macOS SDK; install the Xcode command line tools"
CROSS_COMPILING=0
if [ "$BUILD_ARCH" != "$HOST_ARCH" ]; then
  CROSS_COMPILING=1
fi
case "$BUILD_ARCH" in
  arm64) MESON_CPU_FAMILY=aarch64 ;;
  x86_64) MESON_CPU_FAMILY=x86_64 ;;
  *) die "unsupported target architecture: $BUILD_ARCH" ;;
esac
export CC="$CLANG"
if [ "$CROSS_COMPILING" -eq 1 ]; then
  # FFmpeg takes CC as a command plus flags. dav1d gets the target flags via
  # its Meson cross file and the -Dc_args/-Dc_link_args below.
  export CC="$CLANG -arch $BUILD_ARCH"
fi
export SDKROOT
export MACOSX_DEPLOYMENT_TARGET="$MACOS_MIN"
JOBS=$(sysctl -n hw.ncpu 2>/dev/null || echo 4)

TARGET_CFLAGS="-mmacosx-version-min=$MACOS_MIN"
TARGET_LDFLAGS="-mmacosx-version-min=$MACOS_MIN"
if [ "$CROSS_COMPILING" -eq 1 ]; then
  TARGET_CFLAGS="-arch $BUILD_ARCH $TARGET_CFLAGS"
  TARGET_LDFLAGS="-arch $BUILD_ARCH $TARGET_LDFLAGS"
fi

FFMPEG_CONFIGURE=(
  "--arch=$BUILD_ARCH"
  --target-os=darwin
  --enable-shared
  --disable-static
  --disable-programs
  --disable-doc
  --disable-debug
  --disable-autodetect
  --disable-gpl
  --disable-version3
  --disable-nonfree
  --enable-zlib
  --enable-securetransport
  --enable-libdav1d
  --enable-videotoolbox
  --enable-audiotoolbox
  --install-name-dir=@rpath
  "--extra-cflags=$TARGET_CFLAGS"
  "--extra-ldflags=$TARGET_LDFLAGS"
)
if [ "$CROSS_COMPILING" -eq 1 ]; then
  FFMPEG_CONFIGURE+=(
    --enable-cross-compile
    "--host-cc=$CLANG"
    "--cc=$CLANG -arch $BUILD_ARCH"
  )
fi

DAV1D_MESON=(
  --buildtype=release
  --default-library=shared
  --libdir=lib
  --wrap-mode=nodownload
  -Denable_asm=true
  -Denable_tools=false
  -Denable_tests=false
  -Denable_examples=false
  -Denable_docs=false
  "-Dc_args=$TARGET_CFLAGS"
  "-Dc_link_args=$TARGET_LDFLAGS"
)

mkdir -p "$PREFIX"
PREFIX=$(cd "$PREFIX" && pwd -P)

MARKER="$PREFIX/$MARKER_NAME"
for path in "$MARKER_NAME" "$BUILD_ID_NAME" src lib include share licenses; do
  if [ -L "$PREFIX/$path" ]; then
    die "refusing prefix with symlinked path: $PREFIX/$path"
  fi
done

if [ -e "$MARKER" ]; then
  [ -f "$MARKER" ] || die "invalid media prefix marker: $MARKER"
  MARKER_VALUE=$(cat "$MARKER")
  if [ "$MARKER_VALUE" != "$MARKER_CONTENT" ]; then
    # Prefixes created before target support have a generic marker. Accept
    # those only for a native build, so a cross build can never overwrite a
    # prefix that may belong to another architecture.
    if [ "$MARKER_VALUE" != "$MARKER_LEGACY_CONTENT" ] || [ "$BUILD_ARCH" != "$HOST_ARCH" ]; then
      die "media prefix marker does not match target $BUILD_ARCH: $MARKER"
    fi
  fi
else
  CONTENTS=$(find "$PREFIX" -mindepth 1 -maxdepth 1 -print -quit)
  if [ -n "$CONTENTS" ]; then
    die "refusing non-empty unmanaged media prefix: $PREFIX; choose a dedicated empty directory"
  fi
fi

BUILD_ID="$FFMPEG_VERSION $FFMPEG_SHA256 $DAV1D_VERSION $DAV1D_SHA256 $BUILD_ARCH $MACOS_MIN"
BUILD_ID+=" ${FFMPEG_CONFIGURE[*]}"
BUILD_ID+=" -- ${DAV1D_MESON[*]}"

# Verify the deployment target of an installed Mach-O file is exactly
# MACOS_MIN. Both vtool and otool are part of the command line tools.
check_minos() {
  local lib=$1 minos
  minos=$(vtool -show-build "$lib" 2>/dev/null | awk '$1 == "minos" { print $2; exit }')
  [ -n "$minos" ] || { printf 'error: no LC_BUILD_VERSION minos in %s\n' "$lib" >&2; return 1; }
  if [ "$minos" != "$MACOS_MIN" ]; then
    printf 'error: %s targets macOS %s, expected %s\n' "$lib" "$minos" "$MACOS_MIN" >&2
    return 1
  fi
}

# Returns success only when the prefix looks complete and sane. Used both to
# skip an up-to-date rebuild and to validate a fresh install.
verify_prefix() {
  local ok=0 lib pc dylib name minos dep archs
  for lib in "${REQUIRED_LIBS[@]}"; do
    [ -e "$PREFIX/lib/$lib.dylib" ] || { printf 'error: missing %s\n' "$PREFIX/lib/$lib.dylib" >&2; ok=1; }
  done
  for pc in "${REQUIRED_PC[@]}"; do
    [ -f "$PREFIX/lib/pkgconfig/$pc.pc" ] || { printf 'error: missing %s\n' "$PREFIX/lib/pkgconfig/$pc.pc" >&2; ok=1; }
  done
  for lib in "$PREFIX/licenses/FFmpeg-LGPL-2.1.txt" "$PREFIX/licenses/FFmpeg-NOTICE.txt" \
             "$PREFIX/licenses/FFmpeg-configure.log" "$PREFIX/licenses/FFmpeg-CONFIGURATION.txt" \
             "$PREFIX/licenses/dav1d-COPYING.txt" "$PREFIX/licenses/dav1d-NOTICE.txt"; do
    [ -f "$lib" ] || { printf 'error: missing license file %s\n' "$lib" >&2; ok=1; }
  done
  [ "$ok" -eq 0 ] || return 1

  if ! env PKG_CONFIG_PATH="$PREFIX/lib/pkgconfig" PKG_CONFIG_LIBDIR="$PREFIX/lib/pkgconfig" \
       pkg-config --exists "${REQUIRED_PC[@]}"; then
    printf 'error: pkg-config cannot resolve all media .pc files in %s\n' "$PREFIX/lib/pkgconfig" >&2
    return 1
  fi

  for lib in "${REQUIRED_LIBS[@]}"; do
    dylib="$PREFIX/lib/$lib.dylib"
    archs=$(lipo -archs "$dylib" 2>/dev/null | tr -s '[:space:]' ' ' || true)
    archs=${archs# }
    archs=${archs% }
    if [ "$archs" != "$BUILD_ARCH" ]; then
      printf 'error: %s has architecture(s) "%s", expected %s\n' "$dylib" "$archs" "$BUILD_ARCH" >&2
      ok=1
    fi
    name=$(otool -D "$dylib" | awk 'NR == 2 { print; exit }')
    [ -n "$name" ] || { printf 'error: no install name for %s\n' "$dylib" >&2; ok=1; }
    if [ "$lib" != libdav1d ]; then
      case "$name" in
        @rpath/lib*) ;;
        *) printf 'error: %s has unexpected install name %s\n' "$dylib" "$name" >&2; ok=1 ;;
      esac
    fi
    check_minos "$dylib" || ok=1
    while IFS= read -r dep; do
      case "$dep" in
        *'@rpath/'*|/usr/lib/*|/System/Library/*) ;;
        "$PREFIX/lib/"*) ;;
        *)
          printf 'error: %s has unexpected dependency %s\n' "$dylib" "$dep" >&2
          ok=1
          ;;
      esac
    done < <(otool -L "$dylib" | awk 'NR > 1 { print $1 }')
  done

  grep -q -- '^License: LGPL version 2.1 or later$' "$PREFIX/licenses/FFmpeg-configure.log" \
    || { printf 'error: FFmpeg configure log does not report LGPL version 2.1 or later\n' >&2; ok=1; }
  grep -q -- '--disable-gpl' "$PREFIX/licenses/FFmpeg-NOTICE.txt" \
    || { printf 'error: FFmpeg-NOTICE.txt does not record --disable-gpl\n' >&2; ok=1; }
  grep -q -- 'GNU Lesser General Public License' "$PREFIX/licenses/FFmpeg-NOTICE.txt" \
    || { printf 'error: FFmpeg-NOTICE.txt is missing the LGPL statement\n' >&2; ok=1; }
  grep -q -- '--disable-gpl' "$PREFIX/licenses/FFmpeg-CONFIGURATION.txt" \
    || { printf 'error: FFmpeg-CONFIGURATION.txt does not record --disable-gpl\n' >&2; ok=1; }
  return "$ok"
}

if [ -f "$PREFIX/$BUILD_ID_NAME" ] && [ "$(cat "$PREFIX/$BUILD_ID_NAME" 2>/dev/null)" = "$BUILD_ID" ]; then
  if verify_prefix; then
    printf 'media dependency prefix is up to date: %s\n' "$PREFIX"
    exit 0
  fi
  printf 'installed media prefix is incomplete or invalid; rebuilding it\n' >&2
fi

# The prefix marker is written before building, so an interrupted build leaves
# an owned (but incomplete) prefix that a later run may rebuild.
printf '%s\n' "$MARKER_CONTENT" > "$MARKER"
mkdir -p "$PREFIX/src"

ARCHIVE_FFMPEG="$PREFIX/src/ffmpeg-$FFMPEG_VERSION.tar.xz"
ARCHIVE_DAV1D="$PREFIX/src/dav1d-$DAV1D_VERSION.tar.xz"
for archive in "$ARCHIVE_FFMPEG" "$ARCHIVE_FFMPEG.part" "$ARCHIVE_DAV1D" "$ARCHIVE_DAV1D.part"; do
  if [ -L "$archive" ]; then
    die "refusing symlinked source archive: $archive"
  fi
done

sha256() {
  shasum -a 256 "$1" | awk '{ print $1 }'
}

verify_sha256() {
  local file=$1 expected=$2 actual
  actual=$(sha256 "$file")
  if [ "$actual" != "$expected" ]; then
    die "SHA-256 mismatch for $file: expected $expected, got $actual"
  fi
}

# Download a pinned archive unless a matching local copy is already present.
fetch_archive() {
  local url=$1 dest=$2 expected=$3 actual tmp="$2.part"
  if [ -f "$dest" ] && [ "$(sha256 "$dest")" = "$expected" ]; then
    printf 'using cached %s\n' "$dest"
    return 0
  fi
  rm -f "$tmp"
  printf 'downloading %s\n' "$url"
  if ! curl -fL --retry "$DOWNLOAD_RETRIES" --retry-delay 2 --proto '=https' "$url" -o "$tmp"; then
    rm -f "$tmp"
    die "failed to download $url"
  fi
  verify_sha256 "$tmp" "$expected"
  mv -f "$tmp" "$dest"
}

fetch_archive "$FFMPEG_URL" "$ARCHIVE_FFMPEG" "$FFMPEG_SHA256"
fetch_archive "$DAV1D_URL" "$ARCHIVE_DAV1D" "$DAV1D_SHA256"

BUILD=$(mktemp -d "${TMPDIR:-/tmp}/hydra-media-build.XXXXXX")
trap 'rm -rf "$BUILD"' EXIT
mkdir -p "$BUILD/ffmpeg-src" "$BUILD/dav1d-src"
tar -xf "$ARCHIVE_FFMPEG" -C "$BUILD/ffmpeg-src" --strip-components=1
tar -xf "$ARCHIVE_DAV1D" -C "$BUILD/dav1d-src" --strip-components=1

DAV1D_CROSS_FILE=
if [ "$CROSS_COMPILING" -eq 1 ]; then
  DAV1D_CROSS_FILE="$BUILD/dav1d-cross-file.ini"
  CLANG_Q=$(meson_quote "$CLANG")
  SDK_Q=$(meson_quote "$SDKROOT")
  cat >"$DAV1D_CROSS_FILE" <<EOF
# Generated by tools/package/build-media-deps-macos.sh for target $BUILD_ARCH.
[binaries]
c = [$CLANG_Q, '-arch', '$BUILD_ARCH', '-mmacosx-version-min=$MACOS_MIN', '-isysroot', $SDK_Q]
ar = '/usr/bin/ar'
strip = '/usr/bin/strip'

[properties]
needs_exe_wrapper = true

[host_machine]
system = 'darwin'
cpu_family = '$MESON_CPU_FAMILY'
cpu = '$BUILD_ARCH'
endian = 'little'
EOF
fi

dav1d_setup() {
  if [ -n "$DAV1D_CROSS_FILE" ]; then
    meson setup "$BUILD/dav1d-build" "$BUILD/dav1d-src" --prefix="$PREFIX" \
      --cross-file "$DAV1D_CROSS_FILE" "${DAV1D_MESON[@]}"
  else
    meson setup "$BUILD/dav1d-build" "$BUILD/dav1d-src" --prefix="$PREFIX" \
      "${DAV1D_MESON[@]}"
  fi
}

# Remove only the paths this script owns inside the managed prefix. Source
# archives in $PREFIX/src are kept so a rebuild can work offline.
rm -rf "$PREFIX/lib" "$PREFIX/include" "$PREFIX/share" "$PREFIX/licenses" "$PREFIX/$BUILD_ID_NAME"

# ---------------------------------------------------------------- dav1d ----
printf '==> Configuring dav1d %s\n' "$DAV1D_VERSION"
if ! dav1d_setup >"$BUILD/dav1d-meson.log" 2>&1; then
  tail -n 80 "$BUILD/dav1d-meson.log" >&2
  die "dav1d meson setup failed"
fi
printf '==> Building dav1d %s\n' "$DAV1D_VERSION"
if ! ninja -C "$BUILD/dav1d-build" -j "$JOBS" >"$BUILD/dav1d-build.log" 2>&1; then
  tail -n 80 "$BUILD/dav1d-build.log" >&2
  die "dav1d build failed"
fi
if ! ninja -C "$BUILD/dav1d-build" install >"$BUILD/dav1d-install.log" 2>&1; then
  tail -n 80 "$BUILD/dav1d-install.log" >&2
  die "dav1d install failed"
fi
[ -f "$PREFIX/lib/pkgconfig/dav1d.pc" ] || die "dav1d did not install lib/pkgconfig/dav1d.pc"

# --------------------------------------------------------------- FFmpeg ----
export PKG_CONFIG_PATH="$PREFIX/lib/pkgconfig"
export PKG_CONFIG_LIBDIR="$PREFIX/lib/pkgconfig"

printf '==> Configuring FFmpeg %s\n' "$FFMPEG_VERSION"
cd "$BUILD/ffmpeg-src"
if ! ./configure --prefix="$PREFIX" --libdir="$PREFIX/lib" "${FFMPEG_CONFIGURE[@]}" \
    >"$BUILD/ffmpeg-configure.log" 2>&1; then
  tail -n 100 "$BUILD/ffmpeg-configure.log" >&2
  die "FFmpeg configure failed"
fi

grep -q -- '^License: LGPL version 2.1 or later$' "$BUILD/ffmpeg-configure.log" \
  || die "FFmpeg configure did not report LGPL version 2.1 or later"
for flag in CONFIG_GPL CONFIG_VERSION3 CONFIG_NONFREE; do
  grep -qx "#define $flag 0" config.h || die "FFmpeg config.h does not have $flag=0"
done
for flag in CONFIG_LIBDAV1D CONFIG_ZLIB CONFIG_SECURETRANSPORT CONFIG_VIDEOTOOLBOX CONFIG_AUDIOTOOLBOX; do
  grep -qx "#define $flag 1" config.h || die "FFmpeg config.h does not have $flag=1"
done

printf '==> Building FFmpeg %s\n' "$FFMPEG_VERSION"
if ! make -j"$JOBS" >"$BUILD/ffmpeg-build.log" 2>&1; then
  tail -n 100 "$BUILD/ffmpeg-build.log" >&2
  die "FFmpeg build failed"
fi
if ! make install >"$BUILD/ffmpeg-install.log" 2>&1; then
  tail -n 100 "$BUILD/ffmpeg-install.log" >&2
  die "FFmpeg install failed"
fi

# ------------------------------------------------------ licenses/evidence ----
mkdir -p "$PREFIX/licenses"
cp "$BUILD/ffmpeg-src/COPYING.LGPLv2.1" "$PREFIX/licenses/FFmpeg-LGPL-2.1.txt"
cp "$BUILD/dav1d-src/COPYING" "$PREFIX/licenses/dav1d-COPYING.txt"
cp "$BUILD/ffmpeg-configure.log" "$PREFIX/licenses/FFmpeg-configure.log"
{
  printf 'FFmpeg %s, unmodified, is distributed under the GNU Lesser General Public License version 2.1 or later.\n' "$FFMPEG_VERSION"
  printf 'This build was configured with --disable-gpl --disable-version3 --disable-nonfree, so it contains no GPL-only, LGPLv3-only or nonfree components.\n'
  printf 'Source: %s\nSHA-256: %s\n' "$FFMPEG_URL" "$FFMPEG_SHA256"
  printf 'Configure flags: %s\n' "${FFMPEG_CONFIGURE[*]}"
  printf 'dav1d %s (BSD-2-Clause) is linked as an LGPL-compatible external library; see dav1d-COPYING.txt.\n' "$DAV1D_VERSION"
  printf 'The shared libraries in this prefix may be replaced with compatible builds.\n'
} > "$PREFIX/licenses/FFmpeg-NOTICE.txt"
{
  printf 'FFmpeg %s build configuration evidence\n' "$FFMPEG_VERSION"
  printf 'Source: %s\nSHA-256: %s\n' "$FFMPEG_URL" "$FFMPEG_SHA256"
  printf 'Configure flags: %s\n' "${FFMPEG_CONFIGURE[*]}"
  printf '\nConfigure summary (license and enabled libraries):\n'
  grep -E '^(License:|External libraries:|Libraries:|Programs:)' "$BUILD/ffmpeg-configure.log" || true
  printf '\nGenerated config.h license and dependency macros:\n'
  grep -E '^#define CONFIG_(GPL|VERSION3|NONFREE|LIBDAV1D|ZLIB|SECURETRANSPORT|VIDEOTOOLBOX|AUDIOTOOLBOX) ' config.h
} > "$PREFIX/licenses/FFmpeg-CONFIGURATION.txt"
{
  printf 'dav1d %s, unmodified, is distributed under the BSD-2-Clause license; see dav1d-COPYING.txt.\n' "$DAV1D_VERSION"
  printf 'Source: %s\nSHA-256: %s\n' "$DAV1D_URL" "$DAV1D_SHA256"
  printf 'Built with meson options: %s\n' "${DAV1D_MESON[*]}"
} > "$PREFIX/licenses/dav1d-NOTICE.txt"

if ! verify_prefix; then
  die "installed media dependency prefix failed verification"
fi
printf '%s\n' "$BUILD_ID" > "$PREFIX/$BUILD_ID_NAME"
printf 'media dependency prefix ready: %s\n' "$PREFIX"
for pc in "${REQUIRED_PC[@]}"; do
  printf '  %-14s %s\n' "$pc" "$(env PKG_CONFIG_PATH="$PREFIX/lib/pkgconfig" PKG_CONFIG_LIBDIR="$PREFIX/lib/pkgconfig" pkg-config --modversion "$pc")"
done
