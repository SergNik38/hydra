//! Verified downloads, validated archive extraction, and safe publication of
//! extracted runtime directories.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use flate2::read::GzDecoder;
use lzma_rust2::XzReader;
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
        .https_only(true)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if !redirect_is_allowed(attempt.url().scheme(), attempt.previous().len()) {
                attempt.error("Refusing a non-https or excessive redirect")
            } else {
                attempt.follow()
            }
        }))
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
    write_verified_stream(
        &mut response,
        destination,
        sha256,
        max_bytes,
        total,
        &mut |received, total| {
            if let Some(progress) = on_progress.as_deref_mut() {
                progress(received, total);
            }
        },
    )
}

fn redirect_is_allowed(scheme: &str, previous: usize) -> bool {
    scheme == "https" && previous < 10
}

/// Reads `reader` into memory-safe bounds, checking both the length ceiling
/// and the SHA256 before the caller publishes the destination file.
pub(crate) fn copy_verified(
    reader: &mut impl Read,
    writer: &mut impl Write,
    sha256: &str,
    max_bytes: u64,
    total: Option<u64>,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), String> {
    if !is_sha256(sha256) {
        return Err("Download has an invalid sha256".into());
    }
    let mut hasher = Sha256::new();
    let mut received = 0u64;
    let mut buffer = [0u8; READ_BUFFER_BYTES];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| format!("Failed to download: {error}"))?;
        if read == 0 {
            break;
        }
        received += read as u64;
        if received > max_bytes {
            return Err(format!("Download exceeds {max_bytes} bytes"));
        }
        hasher.update(&buffer[..read]);
        writer
            .write_all(&buffer[..read])
            .map_err(|error| format!("Failed to write the download: {error}"))?;
        on_progress(received, total);
    }
    let digest = format!("{:x}", hasher.finalize());
    if !digest.eq_ignore_ascii_case(sha256) {
        return Err("Download failed the sha256 check".into());
    }
    Ok(())
}

/// Copies a stream into a temporary sibling of `destination` and renames it
/// into place only after the digest and length checks pass.
pub(crate) fn write_verified_stream(
    reader: &mut impl Read,
    destination: &Path,
    sha256: &str,
    max_bytes: u64,
    total: Option<u64>,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), String> {
    if !is_sha256(sha256) {
        return Err("Download has an invalid sha256".into());
    }
    let parent = destination
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", destination.display()))?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temporary = parent.join(format!(".download-{}.tmp", Uuid::new_v4()));
    let result = (|| -> Result<(), String> {
        let mut file = File::create(&temporary).map_err(|error| error.to_string())?;
        copy_verified(reader, &mut file, sha256, max_bytes, total, on_progress)?;
        file.sync_all().map_err(|error| error.to_string())?;
        drop(file);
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

fn archive_reader(archive: &Path, compression: Compression) -> Result<Box<dyn Read>, String> {
    let file = File::open(archive).map_err(|error| format!("{}: {error}", archive.display()))?;
    Ok(match compression {
        Compression::Xz => Box::new(XzReader::new(file, true)),
        Compression::Gzip => Box::new(GzDecoder::new(file)),
    })
}

fn member_path_is_safe(path: &Path) -> bool {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return false;
    }
    let mut components = path.components();
    let mut any = false;
    for component in &mut components {
        match component {
            Component::Normal(_) => any = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    any
}

/// Relative links are resolved from the entry's parent directory (symlinks)
/// or the archive root (hard links); neither may escape the extraction root.
fn link_target_is_safe(entry: &Path, target: &Path, hard_link: bool) -> bool {
    if target.as_os_str().is_empty() || target.is_absolute() {
        return false;
    }
    let mut depth = if hard_link {
        0usize
    } else {
        entry
            .parent()
            .map(|parent| {
                parent
                    .components()
                    .filter(|component| matches!(component, Component::Normal(_)))
                    .count()
            })
            .unwrap_or(0)
    };
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

fn validate_tar_members<R: Read>(reader: R) -> Result<(), String> {
    let mut archive = tar::Archive::new(reader);
    for entry in archive
        .entries()
        .map_err(|error| format!("Failed to read the archive: {error}"))?
    {
        let entry = entry.map_err(|error| format!("Failed to read the archive: {error}"))?;
        let path = entry
            .path()
            .map_err(|error| format!("Archive member has an invalid path: {error}"))?;
        if !member_path_is_safe(&path) {
            return Err(format!(
                "Refusing an unsafe archive member path: {}",
                path.display()
            ));
        }
        let kind = entry.header().entry_type();
        if kind.is_file() || kind.is_dir() {
            continue;
        }
        if kind.is_symlink() || kind.is_hard_link() {
            let target = entry
                .link_name()
                .map_err(|error| format!("Archive link has an invalid target: {error}"))?
                .ok_or_else(|| "Archive link has no target".to_string())?;
            if !link_target_is_safe(&path, &target, kind.is_hard_link()) {
                return Err(format!(
                    "Refusing an archive link that escapes the extraction root: {}",
                    path.display()
                ));
            }
            continue;
        }
        return Err(format!(
            "Refusing an unsupported archive member type: {}",
            path.display()
        ));
    }
    Ok(())
}

fn validate_archive_members(archive: &Path, compression: Compression) -> Result<(), String> {
    let reader = archive_reader(archive, compression)?;
    validate_tar_members(reader)
        .map_err(|error| format!("Failed to validate {}: {error}", archive.display()))
}

/// Extracts an archive into a fresh directory after validating every member
/// path and link target. Never runs a shell.
pub(crate) fn extract_archive(
    archive: &Path,
    destination: &Path,
    compression: Compression,
) -> Result<(), String> {
    validate_archive_members(archive, compression)?;
    std::fs::create_dir_all(destination).map_err(|error| error.to_string())?;
    let reader = archive_reader(archive, compression)?;
    let mut tar_archive = tar::Archive::new(reader);
    for entry in tar_archive
        .entries()
        .map_err(|error| format!("Failed to extract {}: {error}", archive.display()))?
    {
        let mut entry =
            entry.map_err(|error| format!("Failed to extract {}: {error}", archive.display()))?;
        if !entry
            .unpack_in(destination)
            .map_err(|error| format!("Failed to extract {}: {error}", archive.display()))?
        {
            return Err(format!(
                "Refusing an archive member that escapes {}",
                destination.display()
            ));
        }
    }
    Ok(())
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
    use std::io::Cursor;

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

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        use flate2::Compression as GzipCompression;
        use flate2::write::GzEncoder;
        let mut encoder = GzEncoder::new(Vec::new(), GzipCompression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn raw_tar(entries: &[(&str, u8, &str)]) -> Vec<u8> {
        let mut archive = Vec::new();
        for (name, entry_type, link) in entries {
            let mut header = tar::Header::new_ustar();
            {
                let bytes = header.as_mut_bytes();
                bytes[..100].fill(0);
                bytes[157..257].fill(0);
                bytes[..name.len()].copy_from_slice(name.as_bytes());
                bytes[157..157 + link.len()].copy_from_slice(link.as_bytes());
                bytes[156] = *entry_type;
            }
            header.set_size(0);
            header.set_cksum();
            archive.extend_from_slice(header.as_bytes());
        }
        archive.extend_from_slice(&[0u8; 1024]);
        archive
    }

    fn folder_names(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn verified_streams_only_publish_validated_content() {
        let folder = Folder::new("verified-stream");
        let bytes = b"wine runtime fixture payload";
        let digest = sha256_bytes(bytes);
        let destination = folder.0.join("good.bin");
        let mut progress_calls = 0;
        write_verified_stream(
            &mut Cursor::new(bytes),
            &destination,
            &digest,
            1024,
            Some(bytes.len() as u64),
            &mut |received, total| {
                progress_calls += 1;
                assert_eq!(total, Some(bytes.len() as u64));
                assert!(received > 0);
            },
        )
        .unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), bytes);
        assert!(progress_calls > 0);

        let malformed = folder.0.join("malformed.bin");
        let mut no_progress = |_, _| {};
        let error = write_verified_stream(
            &mut Cursor::new(bytes),
            &malformed,
            "not-a-sha256",
            1024,
            None,
            &mut no_progress,
        )
        .unwrap_err();
        assert!(error.contains("invalid sha256"));
        assert!(!malformed.exists());

        let wrong = folder.0.join("wrong.bin");
        let error = write_verified_stream(
            &mut Cursor::new(bytes),
            &wrong,
            &"0".repeat(64),
            1024,
            None,
            &mut no_progress,
        )
        .unwrap_err();
        assert!(error.contains("sha256"));
        assert!(!wrong.exists());

        let overrun = folder.0.join("overrun.bin");
        let error = write_verified_stream(
            &mut Cursor::new(bytes),
            &overrun,
            &digest,
            bytes.len() as u64 - 1,
            None,
            &mut no_progress,
        )
        .unwrap_err();
        assert!(error.contains("exceeds"));
        assert!(!overrun.exists());

        // Only the successfully published file remains; no temporary files.
        assert_eq!(folder_names(&folder.0), ["good.bin"]);
    }

    #[test]
    fn malicious_tar_members_are_refused_before_extraction() {
        let traversal = raw_tar(&[("../escape.txt", b'0', "")]);
        assert!(
            validate_tar_members(Cursor::new(traversal))
                .unwrap_err()
                .contains("unsafe archive member path")
        );
        let absolute = raw_tar(&[("/absolute.txt", b'0', "")]);
        assert!(
            validate_tar_members(Cursor::new(absolute))
                .unwrap_err()
                .contains("unsafe archive member path")
        );
        let escaping_symlink = raw_tar(&[("dir/link", b'2', "../../outside")]);
        assert!(
            validate_tar_members(Cursor::new(escaping_symlink))
                .unwrap_err()
                .contains("escapes the extraction root")
        );
        let absolute_symlink = raw_tar(&[("link", b'2', "/tmp/outside")]);
        assert!(
            validate_tar_members(Cursor::new(absolute_symlink))
                .unwrap_err()
                .contains("escapes the extraction root")
        );
        let escaping_hardlink = raw_tar(&[("link", b'1', "../outside")]);
        assert!(
            validate_tar_members(Cursor::new(escaping_hardlink))
                .unwrap_err()
                .contains("escapes the extraction root")
        );
        let device = raw_tar(&[("device", b'3', "")]);
        assert!(
            validate_tar_members(Cursor::new(device))
                .unwrap_err()
                .contains("unsupported archive member type")
        );

        // Internal links are still accepted.
        let safe_symlink = raw_tar(&[("dir/link", b'2', "../other")]);
        assert!(validate_tar_members(Cursor::new(safe_symlink)).is_ok());
        let safe_hardlink = raw_tar(&[("dir/link", b'1', "target")]);
        assert!(validate_tar_members(Cursor::new(safe_hardlink)).is_ok());

        // The extraction path refuses the archive and writes nothing outside.
        let folder = Folder::new("malicious-extract");
        let archive = folder.0.join("malicious.tar.gz");
        std::fs::write(&archive, gzip(&raw_tar(&[("../escaped.txt", b'0', "")]))).unwrap();
        let destination = folder.0.join("stage");
        let error = extract_archive(&archive, &destination, Compression::Gzip).unwrap_err();
        assert!(error.contains("unsafe archive member path"));
        assert!(!folder.0.join("escaped.txt").exists());
        assert!(!destination.exists());
    }

    #[test]
    fn safe_archives_extract_files_and_internal_links() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut file = tar::Header::new_gnu();
        file.set_size(7);
        file.set_mode(0o644);
        file.set_mtime(0);
        file.set_cksum();
        builder
            .append_data(&mut file, "dir/file.txt", &b"content"[..])
            .unwrap();
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        link.set_mode(0o777);
        link.set_mtime(0);
        link.set_link_name("file.txt").unwrap();
        link.set_cksum();
        builder
            .append_data(&mut link, "dir/link.txt", std::io::empty())
            .unwrap();
        let archive_bytes = builder.into_inner().unwrap();

        let folder = Folder::new("safe-extract");
        let archive = folder.0.join("safe.tar.gz");
        std::fs::write(&archive, gzip(&archive_bytes)).unwrap();
        let destination = folder.0.join("stage");
        extract_archive(&archive, &destination, Compression::Gzip).unwrap();
        assert_eq!(
            std::fs::read(destination.join("dir/file.txt")).unwrap(),
            b"content"
        );
        let link = destination.join("dir/link.txt");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            PathBuf::from("file.txt")
        );

        // The redirect guard also rejects downgrades and loops.
        assert!(redirect_is_allowed("https", 0));
        assert!(!redirect_is_allowed("http", 0));
        assert!(!redirect_is_allowed("https", 10));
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
