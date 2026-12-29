#!/bin/bash
# Build the native libtorrent bridge for macOS from crates/hydra-torrent/bridge,
# pinned to the vcpkg baseline and libtorrent version in bridge/vcpkg.json.
#
# Requirements:
#   - macOS 13+ with Xcode Command Line Tools (clang, make, SDK, otool,
#     install_name_tool, lipo): xcode-select --install
#   - Git, curl, tar, unzip and zip (for vcpkg and its source archives), unless
#     --prefix-path uses preinstalled dependencies
#   - CMake 3.24+ on PATH, or let vcpkg fetch its pinned CMake bundle
#   - Network access on the first vcpkg build (checkout and dependency sources)
# Optional Homebrew packages: cmake, ninja, pkg-config.
set -euo pipefail

usage() {
  cat <<'USAGE'
Build the native libtorrent bridge for macOS from crates/hydra-torrent/bridge,
pinned to the vcpkg baseline and libtorrent version in bridge/vcpkg.json.

Requirements:
  - macOS 13+ with Xcode Command Line Tools (clang, make, SDK, otool,
    install_name_tool, lipo): xcode-select --install
  - Git, curl, tar, unzip and zip (for vcpkg and its source archives), unless
    --prefix-path uses preinstalled dependencies
  - CMake 3.24+ on PATH, or let vcpkg fetch its pinned CMake bundle
  - Network access on the first vcpkg build (checkout and dependency sources)
Optional Homebrew packages: cmake, ninja, pkg-config.

Usage:
  packaging/macos/build-bridge.sh [--arch arm64|x86_64|all] [--out DIR]
                                   [--prefix-path DIR_OR_CMAKE_LIST] [--sanitize]

  --arch ARCH      Target architecture: arm64, x86_64 or all (default: host)
  --out DIR        Install to DIR/lib (DIR/<arch>/lib with --arch all)
  --prefix-path DIR_OR_CMAKE_LIST
                   Use preinstalled CMake dependencies through
                   CMAKE_PREFIX_PATH instead of the vcpkg checkout/toolchain
  --sanitize       Build with address and undefined behavior sanitizers
  --help           Show this help

Defaults to crates/hydra-torrent/bridge/build/macos-<arch>/stage/lib, where
hydra-torrent/build.rs finds it. With --out, point HYDRA_TORRENT_LIB_DIR at the
lib folder when building the app.

Environment: HYDRA_NATIVE_CACHE (default ~/.cache/hydra),
HYDRA_GIT_EXECUTABLE, CMAKE, CMAKE_GENERATOR, MACOSX_DEPLOYMENT_TARGET
(default 13.0), JOBS, HYDRA_TORRENT_SANITIZE=1.
USAGE
}

die() {
  printf 'build-bridge: %s\n' "$*" >&2
  exit 1
}

arch_all=0
arch=""
out=""
prefix_path=""
sanitize="${HYDRA_TORRENT_SANITIZE:-0}"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --arch|-a)
      [ "$#" -ge 2 ] || die "--arch needs a value"
      arch="$2"
      shift 2
      ;;
    --out|-o)
      [ "$#" -ge 2 ] || die "--out needs a value"
      out="$2"
      shift 2
      ;;
    --prefix-path)
      [ "$#" -ge 2 ] || die "--prefix-path needs a value"
      prefix_path="$2"
      shift 2
      ;;
    --sanitize)
      sanitize=1
      shift
      ;;
    --help|-h)
      usage
      exit 0
      ;;
    *)
      die "unknown argument: $1 (try --help)"
      ;;
  esac
done

if [ -z "$arch" ]; then
  arch="$(uname -m)"
fi
case "$arch" in
  arm64|aarch64)
    arch="arm64"
    ;;
  x86_64|amd64)
    arch="x86_64"
    ;;
  all)
    arch_all=1
    ;;
  *)
    die "unsupported architecture: $arch (use arm64, x86_64 or all)"
    ;;
esac
if [ "$(uname -s)" != "Darwin" ]; then
  die "this script builds the macOS bridge and must run on macOS"
fi

host_arch="$(uname -m)"
case "$host_arch" in
  arm64|aarch64) host_arch="arm64" ;;
  x86_64|amd64) host_arch="x86_64" ;;
  *) die "unsupported host architecture: $host_arch" ;;
esac

script_dir="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$script_dir/../.." && pwd)"
source_dir="$repo/crates/hydra-torrent/bridge"
[ -d "$source_dir" ] || die "missing $source_dir"

vcpkg_dir=""
vcpkg=""
short=""
cache=""
if [ -n "$prefix_path" ]; then
  if [ -n "${CMAKE:-}" ]; then
    cmake_bin="$CMAKE"
  elif cmake_bin="$(command -v cmake 2>/dev/null)"; then
    :
  else
    die "--prefix-path requires CMake on PATH or CMAKE to point at it"
  fi
else
  manifest="$source_dir/vcpkg.json"
  [ -f "$manifest" ] || die "missing $manifest"
  baseline="$(sed -n 's/.*"builtin-baseline"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$manifest" | head -n 1)"
  [ -n "$baseline" ] || die "could not read builtin-baseline from $manifest"
  short="${baseline:0:8}"

  cache="${HYDRA_NATIVE_CACHE:-$HOME/.cache/hydra}"
  vcpkg_dir="$cache/v-$short"
  mkdir -p "$cache"

  if [ -n "${HYDRA_GIT_EXECUTABLE:-}" ]; then
    git_bin="$HYDRA_GIT_EXECUTABLE"
  elif [ -x /usr/bin/git ]; then
    git_bin=/usr/bin/git
  elif [ -x /usr/local/bin/git ]; then
    git_bin=/usr/local/bin/git
  elif [ -x /opt/homebrew/bin/git ]; then
    git_bin=/opt/homebrew/bin/git
  else
    die "Git was not found; set HYDRA_GIT_EXECUTABLE to its absolute path"
  fi
  [ -x "$git_bin" ] || die "Git is not executable: $git_bin"

  if [ ! -d "$vcpkg_dir/.git" ]; then
    mkdir -p "$vcpkg_dir"
    "$git_bin" init "$vcpkg_dir" >/dev/null
  fi
  current="$("$git_bin" -C "$vcpkg_dir" rev-parse HEAD 2>/dev/null || true)"
  if [ "$current" != "$baseline" ]; then
    "$git_bin" -C "$vcpkg_dir" fetch --depth=1 https://github.com/microsoft/vcpkg.git "$baseline"
    "$git_bin" -C "$vcpkg_dir" checkout --detach "$baseline"
  fi
  vcpkg="$vcpkg_dir/vcpkg"
  if [ ! -x "$vcpkg" ]; then
    (cd "$vcpkg_dir" && ./bootstrap-vcpkg.sh -disableMetrics)
  fi
  [ -x "$vcpkg" ] || die "vcpkg bootstrap did not produce $vcpkg"

  if [ -n "${CMAKE:-}" ]; then
    cmake_bin="$CMAKE"
  elif cmake_bin="$(command -v cmake 2>/dev/null)"; then
    :
  else
    printf 'Resolving CMake through vcpkg...\n'
    cmake_bin="$(cd "$vcpkg_dir" && "$vcpkg" fetch cmake | tail -n 1 | tr -d '\r')"
  fi
fi
[ -n "$cmake_bin" ] && [ -x "$cmake_bin" ] || die "CMake was not found; install cmake or set CMAKE"
ctest_bin="${CTEST:-$(dirname "$cmake_bin")/ctest}"
deployment_target="${MACOSX_DEPLOYMENT_TARGET:-13.0}"
# vcpkg ports run their own CMake builds and otherwise use the host SDK's
# default deployment target. Export it so the statically linked libtorrent,
# OpenSSL and other bridge dependencies also target $deployment_target.
export MACOSX_DEPLOYMENT_TARGET="$deployment_target"

build_arch() {
  build_arch_value="$1"
  out_arg="$2"
  case "$build_arch_value" in
    arm64) triplet="arm64-osx" ;;
    x86_64) triplet="x64-osx" ;;
    *) die "unsupported architecture: $build_arch_value" ;;
  esac

  build_root="$source_dir/build/macos-$build_arch_value"
  cmake_build="$build_root/cmake"
  if [ -z "$out_arg" ]; then
    out_dir="$build_root/stage"
  else
    out_dir="$out_arg"
  fi
  mkdir -p "$cmake_build" "$out_dir"
  out_dir="$(cd "$out_dir" && pwd)"

  sanitize_cmake="$sanitize"
  case "$sanitize_cmake" in
    1|ON|on|true|TRUE) sanitize_cmake=ON ;;
    *) sanitize_cmake=OFF ;;
  esac

  args=(
    --fresh
    -S "$source_dir"
    -B "$cmake_build"
    "-DCMAKE_BUILD_TYPE=Release"
    "-DCMAKE_OSX_ARCHITECTURES=$build_arch_value"
    "-DCMAKE_OSX_DEPLOYMENT_TARGET=$deployment_target"
    "-DHYDRA_TORRENT_SANITIZE=$sanitize_cmake"
    "-DBUILD_TESTING=ON"
    "-DCMAKE_INSTALL_PREFIX=$out_dir"
  )
  if [ -n "$prefix_path" ]; then
    args+=("-DCMAKE_PREFIX_PATH=$prefix_path")
    notices_mode="prefix"
    notices_source="$prefix_path"
    printf 'Configuring bridge for %s with CMAKE_PREFIX_PATH=%s...\n' "$build_arch_value" "$prefix_path"
  else
    installed="$cache/i-$short-$triplet"
    mkdir -p "$installed"
    args+=(
      "-DCMAKE_TOOLCHAIN_FILE=$vcpkg_dir/scripts/buildsystems/vcpkg.cmake"
      "-DVCPKG_INSTALLED_DIR=$installed"
      "-DVCPKG_TARGET_TRIPLET=$triplet"
    )
    notices_mode="vcpkg"
    notices_source="$installed/$triplet/share"
    printf 'Configuring %s bridge for %s...\n' "$triplet" "$build_arch_value"
  fi
  if [ -n "${CMAKE_GENERATOR:-}" ]; then
    args+=("-G" "$CMAKE_GENERATOR")
  fi
  if [ -n "${CMAKE_MAKE_PROGRAM:-}" ]; then
    args+=("-DCMAKE_MAKE_PROGRAM=$CMAKE_MAKE_PROGRAM")
  fi

  "$cmake_bin" "${args[@]}"
  if [ -n "${JOBS:-}" ]; then
    "$cmake_bin" --build "$cmake_build" --config Release --parallel "$JOBS"
  else
    "$cmake_bin" --build "$cmake_build" --config Release --parallel
  fi
  if [ "$build_arch_value" = "$host_arch" ]; then
    [ -x "$ctest_bin" ] || die "CTest was not found next to $cmake_bin"
    "$ctest_bin" --test-dir "$cmake_build" -C Release --output-on-failure
  else
    printf 'Skipping CTest for cross-compiled %s (host is %s)\n' "$build_arch_value" "$host_arch"
  fi
  "$cmake_bin" --install "$cmake_build" --config Release

  python3 - "$triplet" "$out_dir/lib/THIRD_PARTY_NOTICES.txt" "$notices_mode" "$notices_source" <<'PY'
import os, sys
triplet, output, mode, source = sys.argv[1:5]
ports = {}
if mode == "prefix":
    for prefix in [p for p in source.split(";") if p]:
        share = os.path.join(prefix, "share")
        if not os.path.isdir(share):
            continue
        for name in os.listdir(share):
            if name.startswith("vcpkg-") or name in ports:
                continue
            path = os.path.join(share, name, "copyright")
            if os.path.isfile(path):
                ports[name] = path
else:
    if os.path.isdir(source):
        for name in os.listdir(source):
            if name.startswith("vcpkg-"):
                continue
            path = os.path.join(source, name, "copyright")
            if os.path.isfile(path):
                ports[name] = path
if mode == "prefix" and not ports:
    print("build-bridge: warning: no copyright files found under " + source, file=sys.stderr)
texts, groups = [], {}
for name in sorted(ports):
    with open(ports[name], encoding="utf-8-sig", errors="replace") as f:
        text = f.read().replace("\r\n", "\n").replace("\r", "\n").strip()
    if text not in groups:
        texts.append(text)
        groups[text] = []
    groups[text].append(name)
rule = "=" * 72
parts = [f"Third-party notices for the libtorrent bridge ({triplet}).\n"]
for text in texts:
    parts.append(f"{rule}\n{', '.join(groups[text])}\n{rule}\n\n{text}\n")
with open(output, "w", encoding="utf-8", newline="\n") as f:
    f.write("\n".join(parts))
PY

  library="$out_dir/lib/libhydra_torrent_bridge.dylib"
  [ -f "$library" ] || die "installation did not produce $library"
  expected_id="@rpath/libhydra_torrent_bridge.dylib"
  actual_id="$(otool -D "$library" | sed -n '2p')"
  if [ "$actual_id" != "$expected_id" ]; then
    install_name_tool -id "$expected_id" "$library"
    if command -v codesign >/dev/null 2>&1; then
      codesign --force --sign - "$library" >/dev/null 2>&1 || true
    fi
    actual_id="$(otool -D "$library" | sed -n '2p')"
  fi
  [ "$actual_id" = "$expected_id" ] || die "unexpected dylib install name: $actual_id"
  if ! lipo -archs "$library" | tr ' ' '\n' | grep -qx "$build_arch_value"; then
    die "$library does not contain architecture $build_arch_value"
  fi
  bridge_minos="$(vtool -show-build "$library" 2>/dev/null | awk '$1 == "minos" { print $2; exit }')"
  if [ "$bridge_minos" != "$deployment_target" ]; then
    die "$library targets macOS ${bridge_minos:-unknown}, expected $deployment_target"
  fi

  printf 'Built %s (%s, macOS %s)\n' "$library" "$build_arch_value" "$deployment_target"
  printf 'Use it with: HYDRA_TORRENT_LIB_DIR=%s\n' "$out_dir/lib"
}

if [ "$arch_all" -eq 1 ]; then
  for current_arch in arm64 x86_64; do
    if [ -n "$out" ]; then
      build_arch "$current_arch" "$out/$current_arch"
    else
      build_arch "$current_arch" ""
    fi
  done
else
  build_arch "$arch" "$out"
fi
