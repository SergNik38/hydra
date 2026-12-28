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
    if !safe_relative_path(relative) {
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

fn candidate_managed_directories() -> Vec<PathBuf> {
    let mut directories = Vec::new();
    if let Some(base) = hydra_db::paths::native_user_data() {
        directories.push(managed_directory_under(&base));
    }
    if let Some(base) = hydra_db::paths::electron_user_data() {
        let electron = managed_directory_under(&base);
        if !directories.contains(&electron) {
            directories.push(electron);
        }
    }
    directories
}

fn native_managed_directory() -> Option<PathBuf> {
    Some(managed_directory_under(
        &hydra_db::paths::native_user_data()?
    ))
}

fn find_installed_runtime() -> Option<(PathBuf, PathBuf)> {
    for managed_directory in candidate_managed_directories() {
        if let Some(binary) = resolve_installed_binary(&managed_directory) {
            return Some((managed_directory, binary));
        }
    }
    None
}

/// The installed managed Wine binary for the pinned version, from Hydra's
/// own data folder or the Electron app's, without downloading anything.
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

fn remove_other_directories(root: &Path, kept: &str) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) && name != kept {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn remove_other_wine_versions(managed_directory: &Path, kept_version: &str) {
    let Ok(entries) = std::fs::read_dir(managed_directory) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().is_ok_and(|kind| kind.is_dir())
            && name != kept_version
            && name != DXVK_DIRECTORY_NAME
            && name != REDIST_DIRECTORY_NAME
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn install_wine_runtime(managed_directory: &Path) -> Result<(), String> {
    let manifest = wine_runtime_manifest();
    let version = manifest.version.clone();
    let artifact = manifest.artifact.clone();
    if !is_safe_component(&version) {
        return Err("Wine runtime manifest has an unsafe version".into());
    }
    std::fs::create_dir_all(managed_directory)
        .map_err(|error| format!("Failed to create {}: {error}", managed_directory.display()))?;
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
        remove_other_directories(&managed_directory.join(DXVK_DIRECTORY_NAME), &version);
        return Ok(installed);
    }
    let dxvk_root = managed_directory.join(DXVK_DIRECTORY_NAME);
    std::fs::create_dir_all(&dxvk_root)
        .map_err(|error| format!("Failed to create {}: {error}", dxvk_root.display()))?;
    let archive_path = dxvk_root.join(format!(
        ".{}.{}.download",
        artifact.file_name,
        Uuid::new_v4()
    ));
    let stage = dxvk_root.join(format!(".extract-{}", Uuid::new_v4()));
    let version_directory = dxvk_root.join(&version);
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
        state::write_state(managed_directory, &updated)?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&archive_path);
    let _ = std::fs::remove_dir_all(&stage);
    result?;
    remove_other_directories(&dxvk_root, &version);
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
        remove_other_directories(
            &managed_directory.join(REDIST_DIRECTORY_NAME),
            &manifest.version,
        );
        return Ok(installed);
    }
    let version_directory = managed_directory
        .join(REDIST_DIRECTORY_NAME)
        .join(&manifest.version);
    std::fs::create_dir_all(&version_directory)
        .map_err(|error| format!("Failed to create {}: {error}", version_directory.display()))?;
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
    state::write_state(managed_directory, &updated)?;
    remove_other_directories(
        &managed_directory.join(REDIST_DIRECTORY_NAME),
        &manifest.version,
    );
    Ok(version_directory)
}

struct InstalledRuntime {
    managed_dir: PathBuf,
    binary: PathBuf,
}

fn ensure_installed_internal() -> Result<InstalledRuntime, String> {
    rosetta_preflight()?;
    let _guard = setup_lock();
    if let Some((managed_dir, binary)) = find_installed_runtime() {
        ensure_dxvk_installed_inner(&managed_dir)?;
        remove_other_wine_versions(&managed_dir, &wine_runtime_manifest().version);
        let binary = resolve_installed_binary(&managed_dir).unwrap_or(binary);
        return Ok(InstalledRuntime {
            managed_dir,
            binary,
        });
    }
    let managed_dir = native_managed_directory()
        .ok_or_else(|| "Could not resolve Hydra's data folder".to_string())?;
    install_wine_runtime(&managed_dir)?;
    ensure_dxvk_installed_inner(&managed_dir)?;
    remove_other_wine_versions(&managed_dir, &wine_runtime_manifest().version);
    let binary = resolve_installed_binary(&managed_dir)
        .ok_or_else(|| "Wine runtime is not installed".to_string())?;
    Ok(InstalledRuntime {
        managed_dir,
        binary,
    })
}

/// Ensures the pinned Wine runtime and DXVK are downloaded and installed,
/// downloading only if they are missing. Returns the Wine binary path.
pub fn ensure_installed() -> Result<PathBuf, String> {
    Ok(ensure_installed_internal()?.binary)
}

fn ensure_redist_installed_internal() -> Result<PathBuf, String> {
    let _guard = setup_lock();
    let Some((managed_dir, _)) = find_installed_runtime() else {
        return Err("Redistributables cannot be installed before the Wine runtime".into());
    };
    ensure_redist_installed_inner(&managed_dir)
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
        match ensure_redist_installed_internal() {
            Ok(redist_dir) => {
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
            }
            Err(error) => {
                log::warn!(
                    "Windows redistributables are unavailable for {}: {error}",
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
        assert_eq!(
            find_installed_dxvk_directory(&managed, Some(manifest.version.as_str())),
            Some(dxvk_dir.clone())
        );
        // No download is attempted when the cached layout is valid.
        assert_eq!(ensure_dxvk_installed_inner(&managed).unwrap(), dxvk_dir);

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
}
