//! The managed macOS Wine runtime and per-prefix setup, ported from the
//! Electron app's v4 `wine-runtime` service.
//!
//! The runtime lives in `<userData>/wine-runtime/<version>` (or the Electron
//! app's folder, reused as it is) with the same `state.json` format, DXVK and
//! redistributable layout as v4. Downloads happen only when a user starts a
//! Windows game or installer, are pinned by SHA256, and are extracted into a
//! temporary stage before being published.

mod archive;
mod manifest;
mod prefix;
mod state;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use uuid::Uuid;

use archive::{
    Compression, VerifiedDownload, download_verified, extract_archive, find_dxvk_root,
    find_wine_binary, has_dxvk_layout, is_executable_file, is_file_contained, max_download_bytes,
    publish_directory, safe_relative_path, sha256_matches_file,
};
use manifest::{dxvk_manifest, redist_manifest, wine_runtime_manifest};
use prefix::CommandSpec;

pub use manifest::{
    Manifests, WineRedistInstaller, WineRedistManifest, WineRuntimeArtifact, WineRuntimeManifest,
    dxvk_manifest as dxvk, manifests, parse_dxvk_manifest, parse_manifests, parse_redist_manifest,
    parse_wine_runtime_manifest, redist_manifest as redist, wine_runtime_manifest as wine,
};
pub use prefix::{
    PrefixRedistResult, ensure_prefix_dxvk, ensure_prefix_redist, ensure_wine_prefix,
    is_prefix_dxvk_installed, is_prefix_redist_installed, is_wine_prefix_initialized,
};
pub use state::{WineRuntimeState, read_state, write_state};

const MANAGED_DIRECTORY_NAME: &str = "wine-runtime";
const DXVK_DIRECTORY_NAME: &str = "dxvk";
const REDIST_DIRECTORY_NAME: &str = "redist";
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const ROSETTA_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

static SETUP_LOCK: Mutex<()> = Mutex::new(());

fn setup_lock() -> MutexGuard<'static, ()> {
    SETUP_LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis() as u64)
        .filter(|value| *value > 0)
        .unwrap_or(1)
}

fn is_safe_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

/// v4 records the Wine loader as `.../bin/wine` or `.../bin/wine64`.
fn binary_relative_path_is_supported(path: &Path) -> bool {
    if !safe_relative_path(path) {
        return false;
    }
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if name != "wine" && name != "wine64" {
        return false;
    }
    path.parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("bin")
}

/// Whether the binary named by `state.json` is an executable safely inside
/// `managed_directory/<version>`. A stale state, absolute or `..` relative
/// path, or symlink escaping the version folder is refused.
pub fn resolve_installed_binary(managed_directory: &Path) -> Option<PathBuf> {
    let state = state::read_state(managed_directory)?;
    let manifest = wine_runtime_manifest();
    if state.version != manifest.version || !is_safe_component(&state.version) {
        return None;
    }
    let managed_real = managed_directory.canonicalize().ok()?;
    let version_directory = managed_directory.join(&state.version);
    let version_metadata = std::fs::symlink_metadata(&version_directory).ok()?;
    if !version_metadata.file_type().is_dir() {
        return None;
    }
    let version_real = version_directory.canonicalize().ok()?;
    if !version_real.starts_with(&managed_real) || version_real == managed_real {
        return None;
    }
    let relative = Path::new(&state.binary_relative_path);
    if !binary_relative_path_is_supported(relative) {
        return None;
    }
    let candidate = version_directory.join(relative);
    let candidate_real = candidate.canonicalize().ok()?;
    if !candidate_real.starts_with(&version_real) || candidate_real == version_real {
        return None;
    }
    if !is_executable_file(&candidate_real) {
        return None;
    }
    Some(candidate)
}

fn managed_directory_under(base: &Path) -> PathBuf {
    base.join(MANAGED_DIRECTORY_NAME)
}

fn native_managed_directory() -> Option<PathBuf> {
    Some(managed_directory_under(
        &hydra_db::paths::native_user_data()?
    ))
}

/// The Electron app's runtime folder, when it is distinct from Hydra's own.
/// It is only ever read: its state and caches must be left exactly as they
/// were for the Electron app.
fn legacy_managed_directories() -> Vec<PathBuf> {
    let native = native_managed_directory();
    hydra_db::paths::electron_user_data()
        .map(|base| managed_directory_under(&base))
        .filter(|directory| Some(directory) != native.as_ref())
        .into_iter()
        .collect()
}

fn native_installed_runtime() -> Option<(PathBuf, PathBuf)> {
    let managed_directory = native_managed_directory()?;
    resolve_installed_binary(&managed_directory).map(|binary| (managed_directory, binary))
}

fn runtime_has_dxvk(managed_directory: &Path) -> bool {
    state::read_state(managed_directory).is_some_and(|state| {
        find_installed_dxvk_directory(managed_directory, state.dxvk_version.as_deref()).is_some()
    })
}

fn legacy_ready_runtime_in(managed_directory: &Path) -> Option<(PathBuf, PathBuf)> {
    let binary = resolve_installed_binary(managed_directory)?;
    runtime_has_dxvk(managed_directory).then(|| (managed_directory.to_path_buf(), binary))
}

/// Picks the runtime to use: Hydra's own complete install first, then a
/// complete Electron install read-only, then Hydra's own incomplete install
/// (whose DXVK is installed into Hydra's folder, never the Electron one).
fn installed_runtime_from_directories(
    native: Option<PathBuf>,
    legacy: &[PathBuf],
) -> Option<InstalledRuntime> {
    let native_runtime = native.and_then(|managed_directory| {
        resolve_installed_binary(&managed_directory).map(|binary| (managed_directory, binary))
    });
    if let Some((managed_directory, binary)) = &native_runtime
        && runtime_has_dxvk(managed_directory)
    {
        return Some(InstalledRuntime {
            managed_dir: managed_directory.clone(),
            binary: binary.clone(),
            legacy: false,
        });
    }
    for managed_directory in legacy {
        if let Some((managed_directory, binary)) = legacy_ready_runtime_in(managed_directory) {
            return Some(InstalledRuntime {
                managed_dir: managed_directory,
                binary,
                legacy: true,
            });
        }
    }
    native_runtime.map(|(managed_dir, binary)| InstalledRuntime {
        managed_dir,
        binary,
        legacy: false,
    })
}

fn find_installed_runtime() -> Option<(PathBuf, PathBuf)> {
    installed_runtime_from_directories(native_managed_directory(), &legacy_managed_directories())
        .map(|runtime| (runtime.managed_dir, runtime.binary))
}

/// The installed managed Wine binary for the pinned version, from Hydra's
/// own data folder or a complete Electron install, without downloading
/// anything or changing either folder.
pub fn installed_binary() -> Option<PathBuf> {
    find_installed_runtime().map(|(_, binary)| binary)
}

fn needs_rosetta_for_arch(arch: &str) -> bool {
    matches!(arch, "aarch64" | "arm64")
}

fn rosetta_available() -> bool {
    let probe = CommandSpec {
        program: PathBuf::from("/usr/bin/arch"),
        args: vec!["-x86_64".into(), "/usr/bin/true".into()],
        cwd: None,
        env: Vec::new(),
        timeout: ROSETTA_PROBE_TIMEOUT,
    };
    prefix::run_command(&probe).is_ok_and(|exit_code| exit_code == 0)
}

fn rosetta_preflight() -> Result<(), String> {
    if needs_rosetta_for_arch(std::env::consts::ARCH) && !rosetta_available() {
        return Err("Rosetta 2 is required to run the macOS Wine runtime on Apple Silicon".into());
    }
    Ok(())
}

/// Ensures a directory we are about to write into is a real directory, not
/// a symlink (which would redirect the write to someone else's files).
fn ensure_real_directory(directory: &Path, label: &str) -> Result<(), String> {
    match std::fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "Refusing the symlinked {label}: {}",
            directory.display()
        )),
        Ok(metadata) if !metadata.is_dir() => Err(format!(
            "The {label} is not a directory: {}",
            directory.display()
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(directory)
                .map_err(|error| format!("Failed to create {}: {error}", directory.display()))?;
            let metadata = std::fs::symlink_metadata(directory)
                .map_err(|error| format!("Failed to inspect {}: {error}", directory.display()))?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(format!(
                    "The {label} is not a real directory: {}",
                    directory.display()
                ));
            }
            Ok(())
        }
        Err(error) => Err(format!(
            "Failed to inspect {}: {error}",
            directory.display()
        )),
    }
}

fn install_wine_runtime(managed_directory: &Path) -> Result<(), String> {
    let manifest = wine_runtime_manifest();
    let version = manifest.version.clone();
    let artifact = manifest.artifact.clone();
    if !is_safe_component(&version) {
        return Err("Wine runtime manifest has an unsafe version".into());
    }
    ensure_real_directory(managed_directory, "Wine runtime folder")?;
    let archive_path = managed_directory.join(format!(
        ".{}.{}.download",
        artifact.file_name,
        Uuid::new_v4()
    ));
    let stage = managed_directory.join(format!(".extract-{}", Uuid::new_v4()));
    let result = (|| -> Result<(), String> {
        download_verified(VerifiedDownload {
            url: &artifact.url,
            sha256: &artifact.sha256,
            max_bytes: max_download_bytes(artifact.size_bytes),
            destination: &archive_path,
            timeout: DOWNLOAD_TIMEOUT,
            on_progress: None,
        })?;
        extract_archive(&archive_path, &stage, Compression::Xz)?;
        let binary_relative = find_wine_binary(&stage)
            .ok_or_else(|| "Wine runtime archive does not contain a Wine binary".to_string())?;
        let version_directory = managed_directory.join(&version);
        publish_directory(&stage, &version_directory)?;
        let installed = version_directory.join(&binary_relative);
        if !is_executable_file(&installed) {
            return Err("Wine runtime binary is missing after installation".into());
        }
        let state = WineRuntimeState {
            version: version.clone(),
            binary_relative_path: binary_relative.to_string_lossy().into_owned(),
            installed_at: now_ms(),
            dxvk_version: None,
            redist_version: None,
        };
        ensure_real_directory(managed_directory, "Wine runtime folder")?;
        state::write_state(managed_directory, &state)?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&archive_path);
    let _ = std::fs::remove_dir_all(&stage);
    result?;
    if resolve_installed_binary(managed_directory).is_none() {
        return Err("Wine runtime is not installed".into());
    }
    Ok(())
}

fn find_installed_dxvk_directory(
    managed_directory: &Path,
    dxvk_version: Option<&str>,
) -> Option<PathBuf> {
    let manifest = dxvk_manifest();
    if dxvk_version != Some(manifest.version.as_str()) {
        return None;
    }
    let directory = managed_directory
        .join(DXVK_DIRECTORY_NAME)
        .join(&manifest.version);
    has_dxvk_layout(&directory).then_some(directory)
}

fn ensure_dxvk_installed_inner(managed_directory: &Path) -> Result<PathBuf, String> {
    let current = state::read_state(managed_directory)
        .ok_or_else(|| "DXVK cannot be installed before the Wine runtime".to_string())?;
    let manifest = dxvk_manifest();
    let version = manifest.version.clone();
    let artifact = manifest.artifact.clone();
    if let Some(installed) =
        find_installed_dxvk_directory(managed_directory, current.dxvk_version.as_deref())
    {
        return Ok(installed);
    }
    ensure_real_directory(managed_directory, "Wine runtime folder")?;
    let dxvk_root = managed_directory.join(DXVK_DIRECTORY_NAME);
    ensure_real_directory(&dxvk_root, "DXVK folder")?;
    let archive_path = dxvk_root.join(format!(
        ".{}.{}.download",
        artifact.file_name,
        Uuid::new_v4()
    ));
    let stage = dxvk_root.join(format!(".extract-{}", Uuid::new_v4()));
    let version_directory = dxvk_root.join(&version);
    ensure_real_directory(&version_directory, "DXVK version folder")?;
    let result = (|| -> Result<(), String> {
        download_verified(VerifiedDownload {
            url: &artifact.url,
            sha256: &artifact.sha256,
            max_bytes: max_download_bytes(artifact.size_bytes),
            destination: &archive_path,
            timeout: DOWNLOAD_TIMEOUT,
            on_progress: None,
        })?;
        extract_archive(&archive_path, &stage, Compression::Gzip)?;
        let extracted_root = find_dxvk_root(&stage)
            .ok_or_else(|| "DXVK archive does not contain the expected DLL layout".to_string())?;
        publish_directory(&extracted_root, &version_directory)?;
        if !has_dxvk_layout(&version_directory) {
            return Err("DXVK archive did not install the expected DLL layout".into());
        }
        let mut updated = state::read_state(managed_directory)
            .ok_or_else(|| "DXVK cannot be installed before the Wine runtime".to_string())?;
        updated.dxvk_version = Some(version.clone());
        ensure_real_directory(managed_directory, "Wine runtime folder")?;
        state::write_state(managed_directory, &updated)?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&archive_path);
    let _ = std::fs::remove_dir_all(&stage);
    result?;
    Ok(version_directory)
}

fn redist_ready_marker(directory: &Path, installer: &WineRedistInstaller) -> PathBuf {
    directory.join(format!("{}.ok", installer.file_name))
}

fn is_installer_ready(directory: &Path, installer: &WineRedistInstaller) -> bool {
    let file = directory.join(&installer.file_name);
    if !is_file_contained(directory, &file) {
        return false;
    }
    let marker = redist_ready_marker(directory, installer);
    let marked = std::fs::read_to_string(marker)
        .ok()
        .is_some_and(|content| content.trim().eq_ignore_ascii_case(&installer.sha256));
    marked && sha256_matches_file(&file, &installer.sha256)
}

fn find_installed_redist_directory(
    managed_directory: &Path,
    redist_version: Option<&str>,
) -> Option<PathBuf> {
    let manifest = redist_manifest();
    if redist_version != Some(manifest.version.as_str()) {
        return None;
    }
    let directory = managed_directory
        .join(REDIST_DIRECTORY_NAME)
        .join(&manifest.version);
    if !std::fs::metadata(&directory).is_ok_and(|metadata| metadata.is_dir()) {
        return None;
    }
    manifest
        .installers
        .iter()
        .all(|installer| is_installer_ready(&directory, installer))
        .then_some(directory)
}

fn ensure_redist_installed_inner(managed_directory: &Path) -> Result<PathBuf, String> {
    let current = state::read_state(managed_directory).ok_or_else(|| {
        "Redistributables cannot be installed before the Wine runtime".to_string()
    })?;
    let manifest = redist_manifest();
    if let Some(installed) =
        find_installed_redist_directory(managed_directory, current.redist_version.as_deref())
    {
        return Ok(installed);
    }
    ensure_real_directory(managed_directory, "Wine runtime folder")?;
    let redist_root = managed_directory.join(REDIST_DIRECTORY_NAME);
    ensure_real_directory(&redist_root, "Redistributable folder")?;
    let version_directory = redist_root.join(&manifest.version);
    ensure_real_directory(&version_directory, "Redistributable version folder")?;
    for installer in &manifest.installers {
        if is_installer_ready(&version_directory, installer) {
            continue;
        }
        let artifact = installer.artifact();
        let destination = version_directory.join(&installer.file_name);
        download_verified(VerifiedDownload {
            url: &artifact.url,
            sha256: &artifact.sha256,
            max_bytes: max_download_bytes(artifact.size_bytes),
            destination: &destination,
            timeout: DOWNLOAD_TIMEOUT,
            on_progress: None,
        })?;
        let marker = redist_ready_marker(&version_directory, installer);
        state::write_atomic(&marker, installer.sha256.as_bytes())?;
    }
    if !manifest
        .installers
        .iter()
        .all(|installer| is_installer_ready(&version_directory, installer))
    {
        return Err("Windows redistributables failed verification".into());
    }
    let mut updated = state::read_state(managed_directory).ok_or_else(|| {
        "Redistributables cannot be installed before the Wine runtime".to_string()
    })?;
    updated.redist_version = Some(manifest.version.clone());
    ensure_real_directory(managed_directory, "Wine runtime folder")?;
    state::write_state(managed_directory, &updated)?;
    Ok(version_directory)
}

struct InstalledRuntime {
    managed_dir: PathBuf,
    binary: PathBuf,
    legacy: bool,
}

fn ensure_installed_internal() -> Result<InstalledRuntime, String> {
    rosetta_preflight()?;
    let _guard = setup_lock();
    let native_directory = native_managed_directory()
        .ok_or_else(|| "Could not resolve Hydra's data folder".to_string())?;
    if let Some(mut runtime) = installed_runtime_from_directories(
        Some(native_directory.clone()),
        &legacy_managed_directories(),
    ) {
        if !runtime.legacy && !runtime_has_dxvk(&runtime.managed_dir) {
            ensure_dxvk_installed_inner(&runtime.managed_dir)?;
            runtime.binary = resolve_installed_binary(&runtime.managed_dir)
                .ok_or_else(|| "Wine runtime is not installed".to_string())?;
        }
        return Ok(runtime);
    }
    install_wine_runtime(&native_directory)?;
    ensure_dxvk_installed_inner(&native_directory)?;
    let binary = resolve_installed_binary(&native_directory)
        .ok_or_else(|| "Wine runtime is not installed".to_string())?;
    Ok(InstalledRuntime {
        managed_dir: native_directory,
        binary,
        legacy: false,
    })
}

/// Ensures the pinned Wine runtime and DXVK are downloaded and installed,
/// downloading only if they are missing. Returns the Wine binary path.
pub fn ensure_installed() -> Result<PathBuf, String> {
    Ok(ensure_installed_internal()?.binary)
}

fn ensure_redist_installed_internal() -> Result<PathBuf, String> {
    let _guard = setup_lock();
    let (managed_dir, _) = native_installed_runtime().ok_or_else(|| {
        "Redistributables cannot be installed before the Wine runtime".to_string()
    })?;
    ensure_redist_installed_inner(&managed_dir)
}

fn legacy_redist_directory(managed_directory: &Path) -> Option<PathBuf> {
    let state = state::read_state(managed_directory)?;
    find_installed_redist_directory(managed_directory, state.redist_version.as_deref())
}

/// Ensures the pinned Windows redistributable installers are downloaded and
/// verified, downloading only what is missing.
pub fn ensure_redist_installed() -> Result<PathBuf, String> {
    ensure_redist_installed_internal()
}

/// Prepares one prefix for a user launch: the runtime, `wineboot --init`
/// only when needed, DXVK, and the redistributables (best effort, as in v4).
/// One setup runs at a time per prefix. Returns the Wine binary path.
pub fn prepare_prefix(prefix_path: &Path) -> Result<PathBuf, String> {
    prefix::with_prefix_lock(prefix_path, || {
        let runtime = ensure_installed_internal()?;
        let mut run = |spec: &CommandSpec| prefix::run_command(spec);
        prefix::ensure_wine_prefix_inner(&runtime.binary, prefix_path, &mut run)?;
        let current = state::read_state(&runtime.managed_dir)
            .ok_or_else(|| "Wine runtime state is missing".to_string())?;
        let dxvk_dir =
            find_installed_dxvk_directory(&runtime.managed_dir, current.dxvk_version.as_deref())
                .ok_or_else(|| "DXVK runtime is not installed".to_string())?;
        prefix::ensure_prefix_dxvk_inner(
            &runtime.binary,
            prefix_path,
            &dxvk_dir,
            &dxvk_manifest().version,
            &mut run,
        )?;
        // A prefix that already has the redistributable marker needs neither
        // the cache rehashed nor any download, so it works offline as in v4.
        if !prefix::is_prefix_redist_installed(prefix_path, &redist_manifest().version) {
            let redist_dir = if runtime.legacy {
                legacy_redist_directory(&runtime.managed_dir)
            } else {
                match ensure_redist_installed_internal() {
                    Ok(redist_dir) => Some(redist_dir),
                    Err(error) => {
                        log::warn!(
                            "Windows redistributables are unavailable for {}: {error}",
                            prefix_path.display()
                        );
                        None
                    }
                }
            };
            if let Some(redist_dir) = redist_dir {
                let result = prefix::ensure_prefix_redist_inner(
                    &runtime.binary,
                    prefix_path,
                    &redist_dir,
                    &redist_manifest().version,
                    &redist_manifest().installers,
                    &mut run,
                );
                if let Some(error) = result.error {
                    log::warn!(
                        "Failed to install the Windows redistributables in {}: {error}",
                        prefix_path.display()
                    );
                }
            } else if runtime.legacy {
                log::warn!(
                    "The reused Electron Wine runtime has no verified redistributables; skipping them for {}",
                    prefix_path.display()
                );
            }
        }
        Ok(runtime.binary)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hydra-mac-wine-runtime-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Folder(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_executable(path: &Path, mode: u32) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"fixture").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn write_runtime_state(managed: &Path, version: &str, relative: &str, dxvk: Option<&str>) {
        write_state(
            managed,
            &WineRuntimeState {
                version: version.into(),
                binary_relative_path: relative.into(),
                installed_at: 1_700_000_000_000,
                dxvk_version: dxvk.map(str::to_string),
                redist_version: None,
            },
        )
        .unwrap();
    }

    #[test]
    fn installed_binary_accepts_only_executables_contained_in_the_version() {
        let folder = Folder::new("contained");
        let version = &wine_runtime_manifest().version;
        let managed = folder.0.join("managed");
        let binary = managed.join(version).join("wine/bin/wine64");
        write_executable(&binary, 0o755);
        write_runtime_state(&managed, version, "wine/bin/wine64", None);
        assert_eq!(resolve_installed_binary(&managed), Some(binary));

        // Wrong pinned version.
        let stale = Folder::new("stale");
        let managed = stale.0.join("managed");
        write_executable(&managed.join("old-version/wine/bin/wine64"), 0o755);
        write_runtime_state(&managed, "old-version", "wine/bin/wine64", None);
        assert_eq!(resolve_installed_binary(&managed), None);

        // Missing executable bit.
        let not_executable = Folder::new("not-executable");
        let managed = not_executable.0.join("managed");
        write_executable(&managed.join(version).join("wine/bin/wine64"), 0o644);
        write_runtime_state(&managed, version, "wine/bin/wine64", None);
        assert_eq!(resolve_installed_binary(&managed), None);

        // Relative traversal and absolute paths.
        for (name, relative) in [
            ("traversal", "../escape"),
            ("absolute", "/bin/sh"),
            ("nested-traversal", "wine/../../escape"),
            ("not-in-bin", "wine/wine64"),
            ("not-a-wine-loader", "wine/bin/other"),
        ] {
            let folder = Folder::new(name);
            let managed = folder.0.join("managed");
            write_executable(&managed.join(version).join("wine/bin/wine64"), 0o755);
            write_runtime_state(&managed, version, relative, None);
            assert_eq!(resolve_installed_binary(&managed), None, "{name}");
        }

        // Symlinks escaping the version folder.
        let symlinked = Folder::new("symlink");
        let managed = symlinked.0.join("managed");
        let outside = symlinked.0.join("outside-wine64");
        write_executable(&outside, 0o755);
        std::fs::create_dir_all(managed.join(version).join("wine/bin")).unwrap();
        std::os::unix::fs::symlink(&outside, managed.join(version).join("wine/bin/wine64"))
            .unwrap();
        write_runtime_state(&managed, version, "wine/bin/wine64", None);
        assert_eq!(resolve_installed_binary(&managed), None);

        let version_symlink = Folder::new("version-symlink");
        let managed = version_symlink.0.join("managed");
        let outside_version = version_symlink.0.join("outside-version");
        write_executable(&outside_version.join("wine/bin/wine64"), 0o755);
        std::fs::create_dir_all(&managed).unwrap();
        std::os::unix::fs::symlink(&outside_version, managed.join(version)).unwrap();
        write_runtime_state(&managed, version, "wine/bin/wine64", None);
        assert_eq!(resolve_installed_binary(&managed), None);
    }

    #[test]
    fn rosetta_is_only_required_on_arm() {
        assert!(needs_rosetta_for_arch("aarch64"));
        assert!(needs_rosetta_for_arch("arm64"));
        assert!(!needs_rosetta_for_arch("x86_64"));
    }

    #[test]
    fn dxvk_cache_is_reused_only_with_a_valid_layout() {
        let folder = Folder::new("dxvk-cache");
        let managed = folder.0.join("managed");
        let manifest = dxvk_manifest();
        let version = &wine_runtime_manifest().version;
        write_runtime_state(
            &managed,
            version,
            "wine/bin/wine64",
            Some(manifest.version.as_str()),
        );
        let dxvk_dir = managed.join("dxvk").join(&manifest.version);
        for architecture in ["x64", "x32"] {
            for dll in ["d3d11.dll", "d3d10core.dll"] {
                write_executable(&dxvk_dir.join(architecture).join(dll), 0o644);
            }
        }
        let unrelated = managed.join("unrelated-user-folder");
        std::fs::create_dir_all(&unrelated).unwrap();
        std::fs::write(unrelated.join("kept"), b"sentinel").unwrap();
        let old_dxvk = managed.join("dxvk").join("old-version");
        std::fs::create_dir_all(&old_dxvk).unwrap();
        std::fs::write(old_dxvk.join("kept"), b"sentinel").unwrap();
        let old_wine = managed.join("old-wine-version");
        std::fs::create_dir_all(&old_wine).unwrap();
        std::fs::write(old_wine.join("kept"), b"sentinel").unwrap();
        assert_eq!(
            find_installed_dxvk_directory(&managed, Some(manifest.version.as_str())),
            Some(dxvk_dir.clone())
        );
        // No download is attempted when the cached layout is valid.
        assert_eq!(ensure_dxvk_installed_inner(&managed).unwrap(), dxvk_dir);
        // Reusing the cache never prunes unrelated folders or old versions.
        assert_eq!(std::fs::read(unrelated.join("kept")).unwrap(), b"sentinel");
        assert_eq!(std::fs::read(old_dxvk.join("kept")).unwrap(), b"sentinel");
        assert_eq!(std::fs::read(old_wine.join("kept")).unwrap(), b"sentinel");

        std::fs::remove_file(dxvk_dir.join("x32/d3d10core.dll")).unwrap();
        assert_eq!(
            find_installed_dxvk_directory(&managed, Some(manifest.version.as_str())),
            None
        );
        assert_eq!(find_installed_dxvk_directory(&managed, Some("old")), None);
    }

    #[test]
    fn redist_cache_markers_are_checked_against_the_file_hash() {
        let folder = Folder::new("redist-cache");
        let directory = folder.0.join("redist");
        std::fs::create_dir_all(&directory).unwrap();
        let bytes = b"redistributable fixture";
        let installer = WineRedistInstaller {
            file_name: "installer.exe".into(),
            url: "https://example.invalid/installer.exe".into(),
            sha256: archive::sha256_bytes(bytes),
            size_bytes: bytes.len() as u64,
            args: vec!["/silent".into()],
        };
        let file = directory.join(&installer.file_name);
        std::fs::write(&file, bytes).unwrap();
        assert!(!is_installer_ready(&directory, &installer));
        std::fs::write(
            redist_ready_marker(&directory, &installer),
            &installer.sha256,
        )
        .unwrap();
        assert!(is_installer_ready(&directory, &installer));
        std::fs::write(&file, b"tampered").unwrap();
        assert!(!is_installer_ready(&directory, &installer));

        // A marker pointing at a symlink outside the cache is refused.
        let outside = folder.0.join("outside.exe");
        std::fs::write(&outside, bytes).unwrap();
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&outside, &file).unwrap();
        assert!(!is_installer_ready(&directory, &installer));
    }

    #[test]
    fn managed_directories_use_the_wine_runtime_name() {
        assert_eq!(
            managed_directory_under(Path::new("/tmp/data")),
            PathBuf::from("/tmp/data/wine-runtime")
        );
    }

    fn write_dxvk_cache(managed: &Path, version: &str) -> PathBuf {
        let dxvk_dir = managed.join("dxvk").join(version);
        for architecture in ["x64", "x32"] {
            for dll in ["d3d11.dll", "d3d10core.dll"] {
                write_executable(&dxvk_dir.join(architecture).join(dll), 0o644);
            }
        }
        dxvk_dir
    }

    #[test]
    fn legacy_runtime_is_reused_read_only_only_when_wine_and_dxvk_are_ready() {
        let folder = Folder::new("legacy-runtime");
        let version = wine_runtime_manifest().version.clone();
        let dxvk_version = dxvk_manifest().version.clone();
        let legacy = folder.0.join("electron/wine-runtime");
        write_executable(&legacy.join(&version).join("wine/bin/wine64"), 0o755);
        write_runtime_state(
            &legacy,
            &version,
            "wine/bin/wine64",
            Some(dxvk_version.as_str()),
        );
        write_dxvk_cache(&legacy, &dxvk_version);

        // Siblings that the old installer used to delete must survive.
        let unrelated = legacy.join("unrelated-user-folder");
        std::fs::create_dir_all(&unrelated).unwrap();
        std::fs::write(unrelated.join("kept"), b"sentinel").unwrap();
        let old_dxvk = legacy.join("dxvk/old-version");
        std::fs::create_dir_all(&old_dxvk).unwrap();
        std::fs::write(old_dxvk.join("kept"), b"sentinel").unwrap();
        let old_wine = legacy.join("old-wine-version");
        std::fs::create_dir_all(&old_wine).unwrap();
        std::fs::write(old_wine.join("kept"), b"sentinel").unwrap();
        let state_before = std::fs::read(legacy.join("state.json")).unwrap();

        let runtime =
            installed_runtime_from_directories(None, std::slice::from_ref(&legacy)).unwrap();
        assert!(runtime.legacy);
        assert_eq!(runtime.managed_dir, legacy);
        assert_eq!(
            runtime.binary,
            legacy.join(&version).join("wine/bin/wine64")
        );
        // The Electron state and caches are byte-for-byte untouched.
        assert_eq!(
            std::fs::read(legacy.join("state.json")).unwrap(),
            state_before
        );
        assert_eq!(std::fs::read(unrelated.join("kept")).unwrap(), b"sentinel");
        assert_eq!(std::fs::read(old_dxvk.join("kept")).unwrap(), b"sentinel");
        assert_eq!(std::fs::read(old_wine.join("kept")).unwrap(), b"sentinel");

        // Wine without the pinned DXVK layout is not reused.
        let incomplete = folder.0.join("electron-incomplete/wine-runtime");
        write_executable(&incomplete.join(&version).join("wine/bin/wine64"), 0o755);
        write_runtime_state(
            &incomplete,
            &version,
            "wine/bin/wine64",
            Some(dxvk_version.as_str()),
        );
        let incomplete_state = std::fs::read(incomplete.join("state.json")).unwrap();
        assert!(
            installed_runtime_from_directories(None, std::slice::from_ref(&incomplete)).is_none()
        );
        assert_eq!(
            std::fs::read(incomplete.join("state.json")).unwrap(),
            incomplete_state
        );
    }

    #[test]
    fn symlinked_managed_root_is_refused_for_writes() {
        let folder = Folder::new("managed-root-symlink");
        let target = folder.0.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("kept"), b"sentinel").unwrap();
        let managed = folder.0.join("managed");
        std::os::unix::fs::symlink(&target, &managed).unwrap();

        let error = install_wine_runtime(&managed).unwrap_err();
        assert!(error.contains("symlinked Wine runtime folder"), "{error}");
        assert_eq!(std::fs::read(target.join("kept")).unwrap(), b"sentinel");
        assert!(!target.join("state.json").exists());
    }

    #[test]
    fn symlinked_dxvk_and_redist_folders_are_refused_for_writes() {
        let folder = Folder::new("subfolder-symlink");
        let managed = folder.0.join("managed");
        let version = wine_runtime_manifest().version.clone();
        write_executable(&managed.join(&version).join("wine/bin/wine64"), 0o755);
        write_runtime_state(&managed, &version, "wine/bin/wine64", None);

        let dxvk_target = folder.0.join("dxvk-target");
        std::fs::create_dir_all(&dxvk_target).unwrap();
        std::fs::write(dxvk_target.join("kept"), b"sentinel").unwrap();
        std::os::unix::fs::symlink(&dxvk_target, managed.join("dxvk")).unwrap();
        let error = ensure_dxvk_installed_inner(&managed).unwrap_err();
        assert!(error.contains("symlinked DXVK folder"), "{error}");
        assert_eq!(
            std::fs::read(dxvk_target.join("kept")).unwrap(),
            b"sentinel"
        );
        assert!(!dxvk_target.join("state.json").exists());

        let redist_target = folder.0.join("redist-target");
        std::fs::create_dir_all(&redist_target).unwrap();
        std::fs::write(redist_target.join("kept"), b"sentinel").unwrap();
        std::os::unix::fs::symlink(&redist_target, managed.join("redist")).unwrap();
        let error = ensure_redist_installed_inner(&managed).unwrap_err();
        assert!(
            error.contains("symlinked Redistributable folder"),
            "{error}"
        );
        assert_eq!(
            std::fs::read(redist_target.join("kept")).unwrap(),
            b"sentinel"
        );
    }
}
