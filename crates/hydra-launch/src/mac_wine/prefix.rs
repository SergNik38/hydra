//! Per-prefix setup: `wineboot --init` only for an uninitialized prefix,
//! DXVK DLL copies and registry overrides, and the Visual C++/OpenAL
//! redistributables. Every external command has a timeout, runs directly
//! with an argument vector (no shell), and is serialized per prefix.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::mac_wine::archive::{has_dxvk_layout, is_file_contained, sha256_matches_file};
use crate::mac_wine::manifest::{WineRedistInstaller, redist_manifest};
use crate::mac_wine::state::write_atomic;

pub const WINEBOOT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
pub const REGISTRY_TIMEOUT: Duration = Duration::from_secs(60);
pub const REDIST_TIMEOUT: Duration = Duration::from_secs(5 * 60);

const DXVK_MARKER_FILE_NAME: &str = ".hydra-dxvk";
const REDIST_MARKER_FILE_NAME: &str = ".hydra-redist";
const WINESERVER_BINARY_NAME: &str = "wineserver";
const DLL_OVERRIDES: [&str; 2] = ["d3d11", "d3d10core"];
const DLL_OVERRIDE_KEY: &str = "HKCU\\Software\\Wine\\DllOverrides";

#[derive(Clone, Debug)]
pub(crate) struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
}

pub(crate) type CommandRunner<'a> = dyn FnMut(&CommandSpec) -> Result<i32, String> + 'a;

/// Runs a command with no shell, no inherited stdio, and a hard timeout.
pub(crate) fn run_command(spec: &CommandSpec) -> Result<i32, String> {
    let mut command = hydra_core::process::command(&spec.program);
    command.args(&spec.args);
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    for (name, value) in &spec.env {
        command.env(name, value);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command
        .spawn()
        .map_err(|error| format!("Failed to run {}: {error}", spec.program.display()))?;
    let deadline = Instant::now() + spec.timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.code().unwrap_or(1)),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{} timed out", spec.program.display()));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "Failed to wait for {}: {error}",
                    spec.program.display()
                ));
            }
        }
    }
}

fn lock_for_prefix(prefix: &Path) -> Arc<Mutex<()>> {
    static PREFIX_LOCKS: Mutex<Option<HashMap<PathBuf, Arc<Mutex<()>>>>> = Mutex::new(None);
    let key = std::fs::canonicalize(prefix).unwrap_or_else(|_| prefix.to_path_buf());
    let mut locks = PREFIX_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks
        .get_or_insert_with(HashMap::new)
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

pub(crate) fn with_prefix_lock<T>(prefix: &Path, task: impl FnOnce() -> T) -> T {
    let lock = lock_for_prefix(prefix);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    task()
}

fn wine_environment(prefix: &Path) -> Vec<(String, String)> {
    vec![
        ("WINEPREFIX".into(), prefix.to_string_lossy().into_owned()),
        ("WINEDEBUG".into(), "-all".into()),
    ]
}

fn read_marker(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
}

// ---- wineboot -------------------------------------------------------------

pub fn is_wine_prefix_initialized(prefix: &Path) -> bool {
    std::fs::metadata(prefix.join("system.reg")).is_ok_and(|metadata| metadata.is_file())
}

pub(crate) fn ensure_wine_prefix_inner(
    wine_binary_path: &Path,
    prefix_path: &Path,
    run: &mut CommandRunner<'_>,
) -> Result<(), String> {
    if is_wine_prefix_initialized(prefix_path) {
        return Ok(());
    }
    std::fs::create_dir_all(prefix_path)
        .map_err(|error| format!("Failed to create the Wine prefix folder: {error}"))?;
    let spec = CommandSpec {
        program: wine_binary_path.to_path_buf(),
        args: vec!["wineboot".into(), "--init".into()],
        cwd: None,
        env: wine_environment(prefix_path),
        timeout: WINEBOOT_TIMEOUT,
    };
    let exit_code = run(&spec)?;
    if exit_code != 0 {
        return Err(format!("wineboot --init failed with exit code {exit_code}"));
    }
    if !is_wine_prefix_initialized(prefix_path) {
        return Err("wineboot --init did not initialize the Wine prefix".into());
    }
    Ok(())
}

pub fn ensure_wine_prefix(wine_binary_path: &Path, prefix_path: &Path) -> Result<(), String> {
    with_prefix_lock(prefix_path, || {
        let mut run = |spec: &CommandSpec| run_command(spec);
        ensure_wine_prefix_inner(wine_binary_path, prefix_path, &mut run)
    })
}

// ---- DXVK in a prefix -----------------------------------------------------

pub fn is_prefix_dxvk_installed(prefix_path: &Path, version: &str) -> bool {
    read_marker(&prefix_path.join(DXVK_MARKER_FILE_NAME)).as_deref() == Some(version)
}

fn is_directory(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

/// Walks the destination under the prefix, refusing any symlinked or
/// non-directory ancestor (or destination). Missing directories are created
/// one at a time only after their parent has been checked, so a link can
/// never redirect the DLL copy outside the prefix.
fn ensure_real_destination_directory(
    prefix_root: &Path,
    target_directory: &Path,
) -> Result<(), String> {
    let root_real = prefix_root
        .canonicalize()
        .map_err(|error| format!("Failed to resolve the Wine prefix: {error}"))?;
    let relative = target_directory.strip_prefix(prefix_root).map_err(|_| {
        format!(
            "Destination {} is outside the Wine prefix",
            target_directory.display()
        )
    })?;
    let mut components = relative.components();
    let first = components.next();
    if !matches!(first, Some(std::path::Component::Normal(_)))
        || components.any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(format!(
            "Destination {} is not under the Wine prefix",
            target_directory.display()
        ));
    }
    let mut current = prefix_root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!(
                    "Refusing a symlinked Wine prefix directory: {}",
                    current.display()
                ));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(format!(
                    "Wine prefix destination is not a directory: {}",
                    current.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&current)
                    .map_err(|error| format!("Failed to create {}: {error}", current.display()))?;
            }
            Err(error) => {
                return Err(format!("Failed to inspect {}: {error}", current.display()));
            }
        }
    }
    let target_real = target_directory
        .canonicalize()
        .map_err(|error| format!("Failed to resolve {}: {error}", target_directory.display()))?;
    if !target_real.starts_with(&root_real) {
        return Err(format!(
            "Refusing a Wine prefix destination outside the prefix: {}",
            target_directory.display()
        ));
    }
    Ok(())
}

fn copy_dlls(
    source_directory: &Path,
    target_directory: &Path,
    prefix_root: &Path,
) -> Result<(), String> {
    let entries = std::fs::read_dir(source_directory)
        .map_err(|_| format!("DXVK directory is missing: {}", source_directory.display()))?;
    let mut dlls: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_file())
                && entry
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(".dll")
        })
        .map(|entry| entry.path())
        .collect();
    if dlls.is_empty() {
        return Err(format!(
            "DXVK directory has no DLLs: {}",
            source_directory.display()
        ));
    }
    dlls.sort();
    ensure_real_destination_directory(prefix_root, target_directory)?;
    for source in dlls {
        let Some(name) = source.file_name() else {
            continue;
        };
        let target = target_directory.join(name);
        let bytes = std::fs::read(&source)
            .map_err(|error| format!("Failed to copy {}: {error}", source.display()))?;
        write_atomic(&target, &bytes)
            .map_err(|error| format!("Failed to copy {}: {error}", source.display()))?;
    }
    Ok(())
}

pub(crate) fn ensure_prefix_dxvk_inner(
    wine_binary_path: &Path,
    prefix_path: &Path,
    dxvk_dir: &Path,
    version: &str,
    run: &mut CommandRunner<'_>,
) -> Result<(), String> {
    if is_prefix_dxvk_installed(prefix_path, version) {
        return Ok(());
    }
    if !has_dxvk_layout(dxvk_dir) {
        return Err(format!(
            "DXVK directory is missing the expected DLL layout: {}",
            dxvk_dir.display()
        ));
    }
    copy_dlls(
        &dxvk_dir.join("x64"),
        &prefix_path.join("drive_c").join("windows").join("system32"),
        prefix_path,
    )?;
    let syswow64 = prefix_path.join("drive_c").join("windows").join("syswow64");
    if is_directory(&syswow64) {
        copy_dlls(&dxvk_dir.join("x32"), &syswow64, prefix_path)?;
    }
    for dll in DLL_OVERRIDES {
        let spec = CommandSpec {
            program: wine_binary_path.to_path_buf(),
            args: [
                "reg",
                "add",
                DLL_OVERRIDE_KEY,
                "/v",
                dll,
                "/t",
                "REG_SZ",
                "/d",
                "native",
                "/f",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
            cwd: None,
            env: wine_environment(prefix_path),
            timeout: REGISTRY_TIMEOUT,
        };
        let exit_code = run(&spec)?;
        if exit_code != 0 {
            return Err(format!(
                "Failed to set the {dll} DLL override (exit code {exit_code})"
            ));
        }
    }
    write_atomic(&prefix_path.join(DXVK_MARKER_FILE_NAME), version.as_bytes())
}

pub fn ensure_prefix_dxvk(
    wine_binary_path: &Path,
    prefix_path: &Path,
    dxvk_dir: &Path,
    version: &str,
) -> Result<(), String> {
    with_prefix_lock(prefix_path, || {
        let mut run = |spec: &CommandSpec| run_command(spec);
        ensure_prefix_dxvk_inner(wine_binary_path, prefix_path, dxvk_dir, version, &mut run)
    })
}

// ---- redistributables in a prefix -----------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrefixRedistResult {
    pub installed: bool,
    pub error: Option<String>,
}

pub fn is_prefix_redist_installed(prefix_path: &Path, version: &str) -> bool {
    read_marker(&prefix_path.join(REDIST_MARKER_FILE_NAME)).as_deref() == Some(version)
}

fn redist_failure(message: String) -> PrefixRedistResult {
    PrefixRedistResult {
        installed: false,
        error: Some(message),
    }
}

pub(crate) fn ensure_prefix_redist_inner(
    wine_binary_path: &Path,
    prefix_path: &Path,
    redist_dir: &Path,
    version: &str,
    installers: &[WineRedistInstaller],
    run: &mut CommandRunner<'_>,
) -> PrefixRedistResult {
    if is_prefix_redist_installed(prefix_path, version) {
        return PrefixRedistResult {
            installed: false,
            error: None,
        };
    }
    // Every installer is verified before the first one runs in the prefix.
    for installer in installers {
        let path = redist_dir.join(&installer.file_name);
        if !is_file_contained(redist_dir, &path) || !sha256_matches_file(&path, &installer.sha256) {
            return redist_failure(format!(
                "{} failed verification before installation",
                installer.file_name
            ));
        }
    }
    let environment = wine_environment(prefix_path);
    for installer in installers {
        let mut args = Vec::with_capacity(1 + installer.args.len());
        args.push(installer.file_name.clone());
        args.extend(installer.args.iter().cloned());
        let spec = CommandSpec {
            program: wine_binary_path.to_path_buf(),
            args,
            cwd: Some(redist_dir.to_path_buf()),
            env: environment.clone(),
            timeout: REDIST_TIMEOUT,
        };
        let exit_code = match run(&spec) {
            Ok(code) => code,
            Err(error) => return redist_failure(error),
        };
        if exit_code != 0 {
            return redist_failure(format!(
                "{} failed with exit code {exit_code}",
                installer.file_name
            ));
        }
    }
    let wineserver = wine_binary_path
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(WINESERVER_BINARY_NAME);
    let flush = CommandSpec {
        program: wineserver,
        args: vec!["-w".into()],
        cwd: Some(redist_dir.to_path_buf()),
        env: environment,
        timeout: REDIST_TIMEOUT,
    };
    let flush_exit = match run(&flush) {
        Ok(code) => code,
        Err(error) => return redist_failure(error),
    };
    if flush_exit != 0 {
        return redist_failure(format!("wineserver -w failed with exit code {flush_exit}"));
    }
    if let Err(error) = write_atomic(
        &prefix_path.join(REDIST_MARKER_FILE_NAME),
        version.as_bytes(),
    ) {
        return redist_failure(error);
    }
    PrefixRedistResult {
        installed: true,
        error: None,
    }
}

pub fn ensure_prefix_redist(
    wine_binary_path: &Path,
    prefix_path: &Path,
    redist_dir: &Path,
    version: &str,
) -> PrefixRedistResult {
    with_prefix_lock(prefix_path, || {
        let installers = &redist_manifest().installers;
        let mut run = |spec: &CommandSpec| run_command(spec);
        ensure_prefix_redist_inner(
            wine_binary_path,
            prefix_path,
            redist_dir,
            version,
            installers,
            &mut run,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mac_wine::archive::sha256_bytes;
    use crate::mac_wine::manifest::WineRedistInstaller;
    use std::cell::Cell;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hydra-mac-wine-prefix-{name}-{}",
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

    fn write_file(path: &Path, contents: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn wineboot_runs_only_for_an_uninitialized_prefix() {
        let folder = Folder::new("wineboot");
        let prefix = folder.0.join("prefix");
        let wine = PathBuf::from("/managed/wine/bin/wine64");

        let calls = Cell::new(0);
        let mut run = |spec: &CommandSpec| -> Result<i32, String> {
            calls.set(calls.get() + 1);
            assert_eq!(spec.program, wine);
            assert_eq!(spec.args, ["wineboot", "--init"]);
            assert_eq!(
                spec.env,
                vec![
                    (
                        "WINEPREFIX".to_string(),
                        prefix.to_string_lossy().into_owned()
                    ),
                    ("WINEDEBUG".to_string(), "-all".to_string()),
                ]
            );
            assert_eq!(spec.timeout, WINEBOOT_TIMEOUT);
            write_file(&prefix.join("system.reg"), b"");
            Ok(0)
        };
        ensure_wine_prefix_inner(&wine, &prefix, &mut run).unwrap();
        assert_eq!(calls.get(), 1);

        ensure_wine_prefix_inner(&wine, &prefix, &mut run).unwrap();
        assert_eq!(calls.get(), 1);

        let failing = folder.0.join("failing");
        let mut run = |_spec: &CommandSpec| -> Result<i32, String> { Ok(1) };
        assert_eq!(
            ensure_wine_prefix_inner(&wine, &failing, &mut run).unwrap_err(),
            "wineboot --init failed with exit code 1"
        );

        let uninitialized = folder.0.join("uninitialized");
        let mut run = |_spec: &CommandSpec| -> Result<i32, String> { Ok(0) };
        assert_eq!(
            ensure_wine_prefix_inner(&wine, &uninitialized, &mut run).unwrap_err(),
            "wineboot --init did not initialize the Wine prefix"
        );
    }

    fn create_dxvk(directory: &Path) {
        for architecture in ["x64", "x32"] {
            for dll in ["d3d11.dll", "d3d10core.dll"] {
                write_file(&directory.join(architecture).join(dll), b"fixture");
            }
        }
    }

    fn create_prefix(prefix: &Path, syswow64: bool) {
        std::fs::create_dir_all(prefix.join("drive_c/windows/system32")).unwrap();
        if syswow64 {
            std::fs::create_dir_all(prefix.join("drive_c/windows/syswow64")).unwrap();
        }
    }

    #[test]
    fn prefix_dxvk_copies_dlls_and_applies_overrides() {
        let folder = Folder::new("dxvk");
        let dxvk = folder.0.join("dxvk");
        create_dxvk(&dxvk);
        let prefix = folder.0.join("prefix");
        create_prefix(&prefix, true);
        let wine = PathBuf::from("/managed/wine/bin/wine64");
        let version = "1.10.3-20230507-repack";

        let mut specs = Vec::new();
        let mut run = |spec: &CommandSpec| -> Result<i32, String> {
            specs.push(spec.clone());
            Ok(0)
        };
        ensure_prefix_dxvk_inner(&wine, &prefix, &dxvk, version, &mut run).unwrap();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].program, wine);
        assert_eq!(
            specs[0].args,
            [
                "reg",
                "add",
                "HKCU\\Software\\Wine\\DllOverrides",
                "/v",
                "d3d11",
                "/t",
                "REG_SZ",
                "/d",
                "native",
                "/f",
            ]
        );
        assert_eq!(specs[1].args[4], "d3d10core");
        assert_eq!(specs[0].timeout, REGISTRY_TIMEOUT);
        assert_eq!(
            specs[0].env,
            vec![
                (
                    "WINEPREFIX".to_string(),
                    prefix.to_string_lossy().into_owned()
                ),
                ("WINEDEBUG".to_string(), "-all".to_string()),
            ]
        );
        for directory in ["system32", "syswow64"] {
            let mut names: Vec<_> =
                std::fs::read_dir(prefix.join("drive_c/windows").join(directory))
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect();
            names.sort();
            assert_eq!(names, ["d3d10core.dll", "d3d11.dll"]);
        }
        assert!(is_prefix_dxvk_installed(&prefix, version));
        assert_eq!(
            std::fs::read_to_string(prefix.join(DXVK_MARKER_FILE_NAME))
                .unwrap()
                .trim(),
            version
        );

        let mut calls = 0;
        let mut no_run = |_spec: &CommandSpec| -> Result<i32, String> {
            calls += 1;
            Ok(0)
        };
        ensure_prefix_dxvk_inner(&wine, &prefix, &dxvk, version, &mut no_run).unwrap();
        assert_eq!(calls, 0);

        // A failed registry override leaves no marker.
        let other = folder.0.join("other");
        create_prefix(&other, false);
        let mut failing = |_spec: &CommandSpec| -> Result<i32, String> { Ok(1) };
        let error =
            ensure_prefix_dxvk_inner(&wine, &other, &dxvk, version, &mut failing).unwrap_err();
        assert_eq!(error, "Failed to set the d3d11 DLL override (exit code 1)");
        assert!(!other.join(DXVK_MARKER_FILE_NAME).exists());
        assert!(!other.join("drive_c/windows/syswow64").exists());
    }

    fn redist_installer(file_name: &str, contents: &[u8], args: &[&str]) -> WineRedistInstaller {
        WineRedistInstaller {
            file_name: file_name.into(),
            url: "https://example.invalid/installer.exe".into(),
            sha256: sha256_bytes(contents),
            size_bytes: contents.len() as u64,
            args: args.iter().map(|arg| arg.to_string()).collect(),
        }
    }

    #[test]
    fn prefix_redist_verifies_then_runs_installers_and_flushes() {
        let folder = Folder::new("redist");
        let redist = folder.0.join("redist");
        let first_bytes = b"installer one";
        let second_bytes = b"installer two";
        write_file(&redist.join("first.exe"), first_bytes);
        write_file(&redist.join("second.exe"), second_bytes);
        let installers = vec![
            redist_installer("first.exe", first_bytes, &["/ai", "/gm2"]),
            redist_installer("second.exe", second_bytes, &["/silent"]),
        ];
        let prefix = folder.0.join("prefix");
        std::fs::create_dir_all(&prefix).unwrap();
        let wine = PathBuf::from("/managed/wine/bin/wine64");
        let version = "v-test";

        let mut specs = Vec::new();
        let mut run = |spec: &CommandSpec| -> Result<i32, String> {
            specs.push(spec.clone());
            Ok(0)
        };
        let result =
            ensure_prefix_redist_inner(&wine, &prefix, &redist, version, &installers, &mut run);
        assert_eq!(
            result,
            PrefixRedistResult {
                installed: true,
                error: None
            }
        );
        assert_eq!(
            specs.iter().map(|s| s.args.clone()).collect::<Vec<_>>(),
            vec![
                vec!["first.exe", "/ai", "/gm2"],
                vec!["second.exe", "/silent"],
                vec!["-w"],
            ]
        );
        assert_eq!(
            specs[2].program,
            PathBuf::from("/managed/wine/bin/wineserver")
        );
        for spec in &specs {
            assert_eq!(spec.cwd.as_deref(), Some(redist.as_path()));
            assert_eq!(
                spec.env,
                vec![
                    (
                        "WINEPREFIX".to_string(),
                        prefix.to_string_lossy().into_owned()
                    ),
                    ("WINEDEBUG".to_string(), "-all".to_string()),
                ]
            );
            assert_eq!(spec.timeout, REDIST_TIMEOUT);
        }
        assert!(is_prefix_redist_installed(&prefix, version));
        assert_eq!(
            std::fs::read_to_string(prefix.join(REDIST_MARKER_FILE_NAME))
                .unwrap()
                .trim(),
            version
        );

        let mut calls = 0;
        let mut no_run = |_spec: &CommandSpec| -> Result<i32, String> {
            calls += 1;
            Ok(0)
        };
        assert_eq!(
            ensure_prefix_redist_inner(&wine, &prefix, &redist, version, &installers, &mut no_run,),
            PrefixRedistResult {
                installed: false,
                error: None
            }
        );
        assert_eq!(calls, 0);

        // Verification happens for every installer before any of them runs.
        let unverified = folder.0.join("unverified");
        std::fs::create_dir_all(&unverified).unwrap();
        let bad_installers = vec![
            redist_installer("first.exe", first_bytes, &["/ai"]),
            redist_installer("second.exe", b"different", &["/silent"]),
        ];
        let mut calls = 0;
        let mut no_run = |_spec: &CommandSpec| -> Result<i32, String> {
            calls += 1;
            Ok(0)
        };
        let result = ensure_prefix_redist_inner(
            &wine,
            &unverified,
            &redist,
            version,
            &bad_installers,
            &mut no_run,
        );
        assert!(!result.installed);
        assert!(result.error.unwrap().contains("failed verification"));
        assert_eq!(calls, 0);

        // A failing installer leaves no marker.
        let failing = folder.0.join("failing");
        std::fs::create_dir_all(&failing).unwrap();
        let mut fail_run = |spec: &CommandSpec| -> Result<i32, String> {
            if spec.args.first().is_some_and(|arg| arg == "first.exe") {
                Ok(1)
            } else {
                Ok(0)
            }
        };
        let result = ensure_prefix_redist_inner(
            &wine,
            &failing,
            &redist,
            version,
            &installers,
            &mut fail_run,
        );
        assert!(!result.installed);
        assert_eq!(
            result.error.as_deref(),
            Some("first.exe failed with exit code 1")
        );
        assert!(!failing.join(REDIST_MARKER_FILE_NAME).exists());
    }

    #[test]
    fn matching_redist_marker_skips_verification_and_execution() {
        let folder = Folder::new("redist-marker");
        let prefix = folder.0.join("prefix");
        std::fs::create_dir_all(&prefix).unwrap();
        let wine = PathBuf::from("/managed/wine/bin/wine64");
        let version = "v-test";
        write_file(&prefix.join(REDIST_MARKER_FILE_NAME), version.as_bytes());
        let installers = vec![redist_installer(
            "missing.exe",
            b"never downloaded",
            &["/ai"],
        )];
        let redist = folder.0.join("missing-redist");
        let calls = Cell::new(0);
        let mut run = |_spec: &CommandSpec| -> Result<i32, String> {
            calls.set(calls.get() + 1);
            Ok(0)
        };
        let result =
            ensure_prefix_redist_inner(&wine, &prefix, &redist, version, &installers, &mut run);
        assert_eq!(
            result,
            PrefixRedistResult {
                installed: false,
                error: None
            }
        );
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn dxvk_copy_replaces_a_destination_symlink_without_touching_its_target() {
        let folder = Folder::new("dxvk-symlink-target");
        let dxvk = folder.0.join("dxvk");
        create_dxvk(&dxvk);
        let prefix = folder.0.join("prefix");
        create_prefix(&prefix, true);
        let outside = folder.0.join("outside.dll");
        write_file(&outside, b"outside sentinel");
        let target = prefix.join("drive_c/windows/system32/d3d11.dll");
        std::os::unix::fs::symlink(&outside, &target).unwrap();
        let wine = PathBuf::from("/managed/wine/bin/wine64");
        let version = "1.10.3-20230507-repack";
        let mut run = |_spec: &CommandSpec| -> Result<i32, String> { Ok(0) };

        ensure_prefix_dxvk_inner(&wine, &prefix, &dxvk, version, &mut run).unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside sentinel");
        let metadata = std::fs::symlink_metadata(&target).unwrap();
        assert!(!metadata.file_type().is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"fixture");
    }

    #[test]
    fn dxvk_copy_refuses_a_symlinked_destination_parent() {
        let folder = Folder::new("dxvk-symlink-parent");
        let dxvk = folder.0.join("dxvk");
        create_dxvk(&dxvk);
        let prefix = folder.0.join("prefix");
        create_prefix(&prefix, false);
        let system32 = prefix.join("drive_c/windows/system32");
        std::fs::remove_dir(&system32).unwrap();
        let outside = folder.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, &system32).unwrap();
        let wine = PathBuf::from("/managed/wine/bin/wine64");
        let version = "1.10.3-20230507-repack";
        let mut calls = 0;
        let mut run = |_spec: &CommandSpec| -> Result<i32, String> {
            calls += 1;
            Ok(0)
        };

        let error = ensure_prefix_dxvk_inner(&wine, &prefix, &dxvk, version, &mut run).unwrap_err();
        assert!(error.contains("symlinked Wine prefix directory"), "{error}");
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
        assert_eq!(calls, 0);
        assert!(!prefix.join(DXVK_MARKER_FILE_NAME).exists());
    }
}
