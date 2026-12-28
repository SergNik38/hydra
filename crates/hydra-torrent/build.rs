//! Links the libtorrent bridge (bridge/prebuilt, rebuilt by
//! bridge/prebuilt.ps1, or the local macOS build from
//! packaging/macos/build-bridge.sh) and copies its shared library next to
//! the binaries.
use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let prebuilt = manifest.join("bridge/prebuilt");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let (lib_dir, shared) = match target_os.as_str() {
        "windows" => (
            prebuilt.join("x64-windows-static/lib"),
            prebuilt.join("x64-windows-static/bin/hydra_torrent_bridge.dll"),
        ),
        "linux" => (
            prebuilt.join("x64-linux/lib"),
            prebuilt.join("x64-linux/lib/libhydra_torrent_bridge.so"),
        ),
        "macos" => macos_bridge(&manifest, &prebuilt),
        other => panic!("no prebuilt torrent bridge for {other}"),
    };
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rerun-if-changed={}", shared.display());
    if target_os == "linux" {
        println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN");
    } else if target_os == "macos" {
        println!("cargo:rustc-link-arg=-Wl,-rpath,@loader_path");
    }
    // target/<profile>: the parent of OUT_DIR's `build` folder, in both
    // layouts (target/<profile>/build/<pkg>-<hash>/out and
    // target/<profile>/build/<pkg>/<hash>/out).
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let build_dir = out
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "build"));
    if let Some(profile_dir) = build_dir.and_then(|dir| dir.parent()) {
        let name = shared.file_name().unwrap();
        copy_bridge(&shared, &profile_dir.join(name), target_os == "macos");
        let deps_dir = profile_dir.join("deps");
        if target_os == "macos" {
            // target/<profile>/deps is optional before any test target is built.
            if deps_dir.is_dir() {
                copy_bridge(&shared, &deps_dir.join(name), true);
            }
        } else {
            copy_bridge(&shared, &deps_dir.join(name), false);
        }
    }
}

fn copy_bridge(shared: &std::path::Path, destination: &std::path::Path, strict: bool) {
    if let Err(error) = std::fs::copy(shared, destination) {
        if strict {
            panic!(
                "failed to copy {} to {}: {error}",
                shared.display(),
                destination.display()
            );
        }
    }
}

/// Finds the macOS bridge built by packaging/macos/build-bridge.sh, a local
/// prebuilt bundle, or `HYDRA_TORRENT_LIB_DIR` (the folder holding the dylib).
fn macos_bridge(manifest: &std::path::Path, prebuilt: &std::path::Path) -> (PathBuf, PathBuf) {
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let arch = match target_arch.as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        other => panic!("no prebuilt torrent bridge for macos {other}"),
    };
    let name = "libhydra_torrent_bridge.dylib";
    println!("cargo:rerun-if-env-changed=HYDRA_TORRENT_LIB_DIR");
    if let Some(dir) = std::env::var_os("HYDRA_TORRENT_LIB_DIR").filter(|v| !v.is_empty()) {
        let dir = PathBuf::from(dir);
        if !dir.is_dir() {
            panic!(
                "HYDRA_TORRENT_LIB_DIR is not a directory: {}",
                dir.display()
            );
        }
        let library = dir.join(name);
        if !library.is_file() {
            panic!(
                "macOS torrent bridge not found at {} (HYDRA_TORRENT_LIB_DIR must contain {name})",
                library.display()
            );
        }
        return (dir, library);
    }
    let triplet = if arch == "x86_64" {
        "x64-osx"
    } else {
        "arm64-osx"
    };
    let dirs = [
        prebuilt.join(triplet).join("lib"),
        manifest
            .join("bridge/build")
            .join(format!("macos-{arch}"))
            .join("stage/lib"),
    ];
    for dir in &dirs {
        let library = dir.join(name);
        if library.is_file() {
            return (dir.clone(), library);
        }
    }
    let default = &dirs[1];
    panic!(
        "macOS torrent bridge not found at {} (run packaging/macos/build-bridge.sh or set HYDRA_TORRENT_LIB_DIR)",
        default.join(name).display()
    );
}
