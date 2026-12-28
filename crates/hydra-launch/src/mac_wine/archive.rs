//! Verified downloads, archive extraction with the system tar, and safe
//! publication of extracted runtime directories.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use sha2::{Digest, Sha256};
use uuid::Uuid;

const READ_BUFFER_BYTES: usize = 64 * 1024;
const WINE_BINARY_NAMES: [&str; 2] = ["wine64", "wine"];
const MAX_WINE_SEARCH_DEPTH: usize = 6;
const MAX_DXVK_SEARCH_DEPTH: usize = 2;
const DXVK_DIRECTORIES: [&str; 2] = ["x64", "x32"];
const DXVK_DLLS: [&str; 2] = ["d3d11.dll", "d3d10core.dll"];

pub(crate) fn max_download_bytes(size_bytes: u64) -> u64 {
    (size_bytes as f64 * 1.25).ceil() as u64
}

#[cfg(test)]
pub(crate) fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit())
}

pub(crate) fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; READ_BUFFER_BYTES];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub(crate) fn sha256_matches_file(path: &Path, expected: &str) -> bool {
    is_sha256(expected)
        && sha256_file(path).is_ok_and(|actual| actual.eq_ignore_ascii_case(expected))
}

pub(crate) struct VerifiedDownload<'a> {
    pub url: &'a str,
    pub sha256: &'a str,
    pub max_bytes: u64,
    pub destination: &'a Path,
    pub timeout: Duration,
    pub on_progress: Option<&'a mut dyn FnMut(u64, Option<u64>)>,
}

/// Streams `url` into a temporary file beside `destination`, enforcing the
/// response status, the body length ceiling and the expected SHA256 before
/// renaming it into place. Nothing is left behind on failure.
pub(crate) fn download_verified(options: VerifiedDownload<'_>) -> Result<(), String> {
    let VerifiedDownload {
        url,
        sha256,
        max_bytes,
        destination,
        timeout,
        mut on_progress,
    } = options;
    if !is_sha256(sha256) {
        return Err("Wine runtime download has an invalid sha256".into());
    }
    if !url.starts_with("https://") {
        return Err(format!("Refusing a non-https download: {url}"));
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .user_agent("HydraLauncher")
        .build()
        .map_err(|error| format!("Failed to create the download client: {error}"))?;
    let mut response = client
        .get(url)
        .send()
        .map_err(|error| format!("Failed to download {url}: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Failed to download {url}: HTTP {}",
            response.status().as_u16()
        ));
    }
    let total = response.content_length();
    if total.is_some_and(|length| length > max_bytes) {
        return Err(format!("Download exceeds {max_bytes} bytes"));
    }
    let parent = destination
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", destination.display()))?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temporary = parent.join(format!(".download-{}.tmp", Uuid::new_v4()));
    let result = (|| -> Result<(), String> {
        let mut file = File::create(&temporary).map_err(|error| error.to_string())?;
        let mut hasher = Sha256::new();
        let mut received = 0u64;
        let mut buffer = [0u8; READ_BUFFER_BYTES];
        loop {
            let read = response
                .read(&mut buffer)
                .map_err(|error| format!("Failed to download {url}: {error}"))?;
            if read == 0 {
                break;
            }
            received += read as u64;
            if received > max_bytes {
                return Err(format!("Download exceeds {max_bytes} bytes"));
            }
            hasher.update(&buffer[..read]);
            file.write_all(&buffer[..read])
                .map_err(|error| error.to_string())?;
            if let Some(progress) = on_progress.as_deref_mut() {
                progress(received, total);
            }
        }
        file.sync_all().map_err(|error| error.to_string())?;
        drop(file);
        let digest = format!("{:x}", hasher.finalize());
        if !digest.eq_ignore_ascii_case(sha256) {
            return Err("Wine runtime download failed the sha256 check".into());
        }
        std::fs::rename(&temporary, destination).map_err(|error| error.to_string())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Compression {
    Xz,
    Gzip,
}

/// Extracts an archive with `/usr/bin/tar` directly (never through a shell).
pub(crate) fn extract_archive(
    archive: &Path,
    destination: &Path,
    compression: Compression,
) -> Result<(), String> {
    std::fs::create_dir_all(destination).map_err(|error| error.to_string())?;
    let flag = match compression {
        Compression::Xz => "-xJf",
        Compression::Gzip => "-xzf",
    };
    let output = Command::new("/usr/bin/tar")
        .arg(flag)
        .arg(archive)
        .arg("-C")
        .arg(destination)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("Failed to run /usr/bin/tar: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "Failed to extract {}: {}",
            archive.display(),
            stderr.trim()
        ))
    }
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && (metadata.permissions().mode() & 0o111) != 0)
}

fn is_within(root: &Path, candidate: &Path) -> bool {
    let (Ok(root_real), Ok(candidate_real)) = (root.canonicalize(), candidate.canonicalize())
    else {
        return false;
    };
    candidate_real.starts_with(&root_real) && candidate_real != root_real
}

/// A regular file whose real path stays under `root`.
pub(crate) fn is_file_contained(root: &Path, path: &Path) -> bool {
    is_within(root, path) && std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

pub(crate) fn safe_relative_path(path: &Path) -> bool {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return false;
    }
    let mut components = path.components();
    let mut any = false;
    for component in &mut components {
        if !matches!(component, Component::Normal(_)) {
            return false;
        }
        any = true;
    }
    any
}

/// Finds `bin/wine64` (or `bin/wine`) in an extracted tree, breadth first,
/// accepting only an executable inside the tree.
pub(crate) fn find_wine_binary(root: &Path) -> Option<PathBuf> {
    let mut queue = VecDeque::from([(root.to_path_buf(), 0usize)]);
    while let Some((directory, depth)) = queue.pop_front() {
        let bin = directory.join("bin");
        for name in WINE_BINARY_NAMES {
            let candidate = bin.join(name);
            if is_executable_file(&candidate) && is_file_contained(root, &candidate) {
                return candidate.strip_prefix(root).ok().map(Path::to_path_buf);
            }
        }
        if depth == MAX_WINE_SEARCH_DEPTH {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        let mut directories: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .collect();
        directories.sort();
        for path in directories {
            queue.push_back((path, depth + 1));
        }
    }
    None
}

pub(crate) fn has_dxvk_layout(directory: &Path) -> bool {
    std::fs::metadata(directory).is_ok_and(|metadata| metadata.is_dir())
        && DXVK_DIRECTORIES.iter().all(|architecture| {
            let architecture = directory.join(architecture);
            DXVK_DLLS
                .iter()
                .all(|dll| is_file_contained(&architecture, &architecture.join(dll)))
        })
}

pub(crate) fn find_dxvk_root(root: &Path) -> Option<PathBuf> {
    let mut queue = VecDeque::from([(root.to_path_buf(), 0usize)]);
    while let Some((directory, depth)) = queue.pop_front() {
        if has_dxvk_layout(&directory) {
            return Some(directory);
        }
        if depth == MAX_DXVK_SEARCH_DEPTH {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        let mut directories: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .collect();
        directories.sort();
        for path in directories {
            queue.push_back((path, depth + 1));
        }
    }
    None
}

/// Publishes a fully extracted directory at `target`. An existing target is
/// moved aside first and put back if the rename fails, so a failed install
/// never destroys what was already there.
pub(crate) fn publish_directory(staged: &Path, target: &Path) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", target.display()))?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let backup = match std::fs::symlink_metadata(target) {
        Ok(_) => {
            let backup = parent.join(format!(".previous-{}", Uuid::new_v4()));
            std::fs::rename(target, &backup)
                .map_err(|error| format!("Failed to move aside {}: {error}", target.display()))?;
            Some(backup)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(format!("Failed to inspect {}: {error}", target.display()));
        }
    };
    match std::fs::rename(staged, target) {
        Ok(()) => {
            if let Some(backup) = backup {
                if backup.is_dir() {
                    let _ = std::fs::remove_dir_all(&backup);
                } else {
                    let _ = std::fs::remove_file(&backup);
                }
            }
            Ok(())
        }
        Err(error) => {
            if let Some(backup) = backup {
                let _ = std::fs::rename(&backup, target);
            }
            Err(format!("Failed to publish {}: {error}", target.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hydra-mac-wine-archive-{name}-{}",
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

    fn write_file(path: &Path, mode: u32) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"fixture").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn sha256_matches_known_bytes_and_files() {
        let folder = Folder::new("sha");
        let path = folder.0.join("payload");
        std::fs::write(&path, b"wine runtime fixture payload").unwrap();
        let digest = sha256_bytes(b"wine runtime fixture payload");
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(digest.len(), 64);
        assert_eq!(sha256_file(&path).unwrap(), digest);
        assert!(sha256_matches_file(&path, &digest.to_uppercase()));
        assert!(!sha256_matches_file(&path, &"0".repeat(64)));
        assert!(!sha256_matches_file(&path, "abc"));
        assert_eq!(max_download_bytes(100), 125);
        assert_eq!(max_download_bytes(3), 4);
    }

    #[test]
    fn finds_wine_binaries_breadth_first_and_ignores_unsafe_ones() {
        let folder = Folder::new("wine-binary");
        let shallow = folder.0.join("shallow");
        write_file(
            &shallow.join("Wine.app/Contents/Resources/wine/bin/wine"),
            0o755,
        );
        let deep = folder.0.join("deep");
        write_file(&deep.join("a/b/c/d/e/f/g/bin/wine64"), 0o755);
        write_file(&deep.join("x/bin/wine64"), 0o644);
        assert_eq!(
            find_wine_binary(&shallow).unwrap(),
            PathBuf::from("Wine.app/Contents/Resources/wine/bin/wine")
        );
        assert_eq!(find_wine_binary(&deep), None);

        let preferred = folder.0.join("preferred");
        write_file(&preferred.join("wine/bin/wine"), 0o755);
        write_file(&preferred.join("wine/bin/wine64"), 0o755);
        assert_eq!(
            find_wine_binary(&preferred).unwrap(),
            PathBuf::from("wine/bin/wine64")
        );

        let outside = folder.0.join("outside");
        write_file(&outside.join("wine64"), 0o755);
        let escaping = folder.0.join("escaping");
        std::fs::create_dir_all(escaping.join("wine/bin")).unwrap();
        std::os::unix::fs::symlink(outside.join("wine64"), escaping.join("wine/bin/wine64"))
            .unwrap();
        assert_eq!(find_wine_binary(&escaping), None);
    }

    #[test]
    fn finds_the_dxvk_layout_and_rejects_escaping_dlls() {
        let folder = Folder::new("dxvk");
        let root = folder.0.join("root");
        for architecture in DXVK_DIRECTORIES {
            for dll in DXVK_DLLS {
                write_file(
                    &root.join("nested/DXVK").join(architecture).join(dll),
                    0o644,
                );
            }
        }
        assert_eq!(find_dxvk_root(&root).unwrap(), root.join("nested/DXVK"));
        assert!(has_dxvk_layout(&root.join("nested/DXVK")));

        let outside = folder.0.join("outside.dll");
        std::fs::write(&outside, b"fixture").unwrap();
        std::fs::remove_file(root.join("nested/DXVK/x64/d3d11.dll")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("nested/DXVK/x64/d3d11.dll")).unwrap();
        assert!(find_dxvk_root(&root).is_none());
    }

    #[test]
    fn publishing_restores_the_previous_install_when_it_fails() {
        let folder = Folder::new("publish");
        let target = folder.0.join("managed/version");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("old"), b"kept").unwrap();

        let staged = folder.0.join("managed/.extract-new");
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("new"), b"fresh").unwrap();
        publish_directory(&staged, &target).unwrap();
        assert_eq!(std::fs::read(target.join("new")).unwrap(), b"fresh");
        assert!(!target.join("old").exists());

        let missing = folder.0.join("managed/.extract-missing");
        assert!(publish_directory(&missing, &target).is_err());
        assert_eq!(std::fs::read(target.join("new")).unwrap(), b"fresh");
        assert_eq!(
            std::fs::read_dir(folder.0.join("managed"))
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            vec!["version".to_string()]
        );
    }
}
