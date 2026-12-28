//! macOS process evidence: native executables are matched by their true
//! executable path, and Wine games by their WINEPREFIX and the PE binary the
//! Wine loader runs. Only those two fields leave this module.

use std::collections::{HashMap, HashSet};
#[cfg(any(target_os = "macos", test))]
use std::io::Read;
use std::path::Path;
#[cfg(any(target_os = "macos", test))]
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use crate::linux_match::{self, LinuxProcess};

/// What the macOS Wine inspection keeps from a process.
#[cfg(target_os = "macos")]
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Inspection {
    pub(crate) wine_prefix: Option<String>,
    pub(crate) wine_prefix_path: Option<String>,
    pub(crate) pe_executable_path: Option<String>,
}

/// The parts of `KERN_PROCARGS2` we need: the first two arguments and
/// `WINEPREFIX`. Everything else is dropped immediately.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Default, PartialEq)]
pub(crate) struct ProcArgs {
    pub(crate) arguments: Vec<String>,
    pub(crate) wine_prefix: Option<String>,
}

#[cfg(any(target_os = "macos", test))]
fn wine_loader_name(value: &str) -> bool {
    matches!(
        value,
        "wine"
            | "wine64"
            | "wine32"
            | "wine32on64"
            | "wineloader"
            | "wine-preloader"
            | "wine64-preloader"
            | "wine32-preloader"
            | "wine64e-preloader"
    )
}

#[cfg(any(target_os = "macos", test))]
fn is_wine_candidate(host_executable: Option<&Path>, name: &str) -> bool {
    let executable_name = host_executable
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_lowercase();
    let name = name.to_lowercase();
    wine_loader_name(&executable_name) || wine_loader_name(&name) || name.ends_with(".exe")
}

#[cfg(any(target_os = "macos", test))]
fn parse_procargs(data: &[u8]) -> Option<ProcArgs> {
    const HEADER_BYTES: usize = std::mem::size_of::<i32>();
    if data.len() < HEADER_BYTES {
        return None;
    }
    let argc_bytes: [u8; HEADER_BYTES] = data[..HEADER_BYTES].try_into().ok()?;
    let argc = i32::from_ne_bytes(argc_bytes);
    if !(1..=4096).contains(&argc) {
        return None;
    }
    let mut position = HEADER_BYTES;
    // The executable path is followed by NUL padding before argv.
    let end = data[position..].iter().position(|byte| *byte == 0)? + position;
    position = end + 1;
    let mut arguments = Vec::new();
    for index in 0..argc as usize {
        while position < data.len() && data[position] == 0 {
            position += 1;
        }
        if position >= data.len() {
            return None;
        }
        let end = data[position..]
            .iter()
            .position(|byte| *byte == 0)
            .map_or(data.len(), |offset| position + offset);
        if index < 2 {
            arguments.push(String::from_utf8_lossy(&data[position..end]).into_owned());
        }
        position = if end < data.len() {
            end + 1
        } else {
            data.len()
        };
    }
    let mut wine_prefix = None;
    while position < data.len() {
        while position < data.len() && data[position] == 0 {
            position += 1;
        }
        if position >= data.len() {
            break;
        }
        let end = data[position..]
            .iter()
            .position(|byte| *byte == 0)
            .map_or(data.len(), |offset| position + offset);
        let entry = &data[position..end];
        if let Some(value) = entry.strip_prefix(b"WINEPREFIX=")
            && !value.is_empty()
        {
            wine_prefix = Some(String::from_utf8_lossy(value).into_owned());
            break;
        }
        position = if end < data.len() {
            end + 1
        } else {
            data.len()
        };
    }
    Some(ProcArgs {
        arguments,
        wine_prefix,
    })
}

#[cfg(any(target_os = "macos", test))]
fn wine_pe_argument(arguments: &[String]) -> Option<&str> {
    let first = arguments.first()?.as_str();
    if first.is_empty() {
        return None;
    }
    let name = first
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(first)
        .to_lowercase();
    if wine_loader_name(&name) {
        arguments
            .get(1)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    } else {
        Some(first)
    }
}

#[cfg(any(target_os = "macos", test))]
fn is_pe_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
}

#[cfg(any(target_os = "macos", test))]
fn canonical_pe(path: &Path) -> Option<PathBuf> {
    if !is_pe_path(path) {
        return None;
    }
    let canonical = path.canonicalize().ok()?;
    if !std::fs::metadata(&canonical).ok()?.file_type().is_file() {
        return None;
    }
    let mut file = {
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&canonical)
                .ok()?
        }
        #[cfg(not(target_os = "macos"))]
        {
            std::fs::File::open(&canonical).ok()?
        }
    };
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut header = [0u8; 2];
    file.read_exact(&mut header).ok()?;
    (header == *b"MZ").then_some(canonical)
}

#[cfg(any(target_os = "macos", test))]
fn resolve_case_insensitive(base: &Path, remainder: &str) -> Option<PathBuf> {
    let mut current = base.to_path_buf();
    for segment in remainder
        .split(['/', '\\'])
        .filter(|segment| !segment.is_empty())
    {
        if segment == ".." {
            return None;
        }
        if segment == "." {
            continue;
        }
        let exact = current.join(segment);
        if exact.exists() {
            current = exact;
            continue;
        }
        let mut matches = std::fs::read_dir(&current)
            .ok()?
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(segment)
            });
        let first = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        current = first.path();
    }
    current.canonicalize().ok()
}

#[cfg(any(target_os = "macos", test))]
fn resolve_wine_pe_argument(
    value: &str,
    prefix: Option<&str>,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    if value.starts_with('/') {
        return canonical_pe(Path::new(value));
    }
    let bytes = value.as_bytes();
    if bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let prefix = Path::new(prefix?);
        let drive = value[..2].to_ascii_lowercase();
        let base = prefix
            .join("dosdevices")
            .join(&drive)
            .canonicalize()
            .ok()
            .or_else(|| {
                (drive == "c:")
                    .then(|| prefix.join("drive_c").canonicalize().ok())
                    .flatten()
            })?;
        let host = resolve_case_insensitive(&base, &value[2..])?;
        return canonical_pe(&host);
    }
    let host = resolve_case_insensitive(cwd?, value)?;
    canonical_pe(&host)
}

#[cfg(target_os = "macos")]
const MAX_PROCARGS_BYTES: usize = 256 * 1024;

#[cfg(target_os = "macos")]
fn read_procargs(pid: u32) -> Option<ProcArgs> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size: libc::size_t = 0;
    // SAFETY: sysctl writes only to the provided length and buffer.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0
        || size <= std::mem::size_of::<i32>() as libc::size_t
        || size > MAX_PROCARGS_BYTES as libc::size_t
    {
        return None;
    }
    let mut data = vec![0u8; size];
    let mut actual = size;
    // SAFETY: `data` is writable for `actual` bytes.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            data.as_mut_ptr().cast(),
            &mut actual,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || actual > data.len() {
        return None;
    }
    data.truncate(actual);
    parse_procargs(&data)
}

#[cfg(target_os = "macos")]
pub(crate) fn process_executable_path(pid: u32) -> Option<String> {
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is valid for the given length.
    let length = unsafe {
        libc::proc_pidpath(
            pid as libc::c_int,
            buffer.as_mut_ptr().cast(),
            libc::PROC_PIDPATHINFO_MAXSIZE as u32,
        )
    };
    if length <= 0 {
        return None;
    }
    buffer.truncate(length as usize);
    let path = String::from_utf8_lossy(&buffer).into_owned();
    (!path.is_empty()).then_some(path)
}

#[cfg(target_os = "macos")]
pub(crate) fn inspect_process(
    pid: u32,
    host_executable: Option<&Path>,
    name: &str,
    cwd: Option<&Path>,
) -> Inspection {
    let mut inspection = Inspection::default();
    if !is_wine_candidate(host_executable, name) {
        return inspection;
    }
    let Some(args) = read_procargs(pid) else {
        return inspection;
    };
    if let Some(prefix) = args.wine_prefix.filter(|value| !value.is_empty()) {
        let canonical = Path::new(&prefix)
            .canonicalize()
            .ok()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| prefix.clone());
        inspection.wine_prefix = Some(prefix);
        inspection.wine_prefix_path = Some(canonical);
    }
    if let Some(argument) = wine_pe_argument(&args.arguments)
        && let Some(pe) =
            resolve_wine_pe_argument(argument, inspection.wine_prefix_path.as_deref(), cwd)
    {
        inspection.pe_executable_path = Some(pe.to_string_lossy().into_owned());
    }
    inspection
}

fn path_equals(left: &str, right: &str) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left.eq_ignore_ascii_case(right) {
        return true;
    }
    if left.to_lowercase() == right.to_lowercase() {
        return true;
    }
    let paths = linux_match::PathCache::global();
    paths.canonical_executable(left).to_lowercase()
        == paths.canonical_executable(right).to_lowercase()
}

fn is_windows_executable(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
}

fn bundle_cache() -> &'static Mutex<HashMap<String, Vec<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Vec<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A `.app` executable resolves to the binaries in `Contents/MacOS`; a
/// plain binary stays as it is.
pub(crate) fn expand_executable(executable_path: &str) -> Vec<String> {
    let bundle_path = executable_path.trim_end_matches('/');
    if bundle_path.is_empty() || !bundle_path.to_lowercase().ends_with(".app") {
        return vec![executable_path.to_string()];
    }
    let cache_key = bundle_path.to_lowercase();
    if let Some(cached) = bundle_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&cache_key)
    {
        return cached.clone();
    }
    let binaries_dir = Path::new(bundle_path).join("Contents").join("MacOS");
    let Ok(entries) = std::fs::read_dir(&binaries_dir) else {
        return Vec::new();
    };
    let bundle_name = Path::new(bundle_path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name[..name.len().saturating_sub(4)].to_string())
        .unwrap_or_default();
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let matching = names
        .iter()
        .find(|name| name.eq_ignore_ascii_case(&bundle_name))
        .cloned();
    let selected: Vec<String> = match matching {
        Some(name) => vec![name],
        None => names
            .into_iter()
            .filter(|name| !name.starts_with('.'))
            .collect(),
    };
    let binaries: Vec<String> = selected
        .into_iter()
        .map(|name| binaries_dir.join(name).to_string_lossy().into_owned())
        .collect();
    if binaries.is_empty() {
        return Vec::new();
    }
    bundle_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(cache_key, binaries.clone());
    binaries
}

/// The native executable paths a close candidate stands for: a plain binary
/// stays as it is and a `.app` bundle expands to its `Contents/MacOS`
/// binaries. Windows executables are never native candidates.
pub(crate) fn native_candidates(candidates: &[String]) -> Vec<String> {
    candidates
        .iter()
        .filter(|candidate| !is_windows_executable(candidate))
        .flat_map(|candidate| expand_executable(candidate))
        .collect()
}

/// A native macOS game matches a process by full executable path (a `.app`
/// bundle is expanded to its inner binary first).
pub(crate) fn match_native(
    candidates: &[String],
    process_map: &HashMap<String, HashSet<String>>,
) -> Option<String> {
    for candidate in candidates {
        if is_windows_executable(candidate) {
            continue;
        }
        for path in expand_executable(candidate) {
            let Some(name) = Path::new(&path).file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(paths) = process_map.get(&name.to_lowercase()) else {
                continue;
            };
            if paths
                .iter()
                .any(|process_path| path_equals(process_path, &path))
            {
                return Some(candidate.clone());
            }
        }
    }
    None
}

fn prefix_matches(expected_prefix: Option<&str>, process_prefix: Option<&str>) -> bool {
    let Some(expected) = expected_prefix.filter(|value| !value.is_empty()) else {
        return false;
    };
    let Some(prefix) = process_prefix.filter(|value| !value.is_empty()) else {
        return false;
    };
    let paths = linux_match::PathCache::global();
    let canonical = |value: &str| {
        let path = paths.canonical_directory(value);
        linux_match::normalize(&path)
            .trim_end_matches('/')
            .to_lowercase()
    };
    canonical(prefix) == canonical(expected)
}

fn wine_process_matches(
    process: &LinuxProcess,
    target: &str,
    expected_prefix: Option<&str>,
) -> bool {
    if !is_windows_executable(target) {
        return false;
    }
    let Some(pe) = process
        .pe_executable_path
        .as_deref()
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    path_equals(pe, target) && prefix_matches(expected_prefix, process.wine_prefix_path.as_deref())
}

/// A macOS Wine game requires both its PE executable path and WINEPREFIX.
pub(crate) fn match_wine(
    candidates: &[String],
    expected_prefix: Option<&str>,
    processes: &[LinuxProcess],
) -> Option<String> {
    candidates
        .iter()
        .find(|candidate| {
            let candidate = candidate.as_str();
            is_windows_executable(candidate)
                && processes
                    .iter()
                    .any(|process| wine_process_matches(process, candidate, expected_prefix))
        })
        .cloned()
}

fn process_exe_matches(process: &LinuxProcess, target: &str) -> bool {
    !process.exe.is_empty() && path_equals(&process.exe, target)
}

/// The fallback for a game Hydra launched itself: only a proven executable
/// path (native) or PE path plus WINEPREFIX (Wine), never a file name.
pub(crate) fn match_launched_pid(
    launched_pid: Option<u32>,
    candidates: &[String],
    expected_prefix: Option<&str>,
    by_pid: &HashMap<u32, &LinuxProcess>,
) -> Option<String> {
    let process: &LinuxProcess = *by_pid.get(&launched_pid?)?;
    for candidate in candidates {
        if is_windows_executable(candidate) {
            if wine_process_matches(process, candidate, expected_prefix) {
                return Some(candidate.clone());
            }
            continue;
        }
        if expand_executable(candidate)
            .iter()
            .any(|path| process_exe_matches(process, path))
        {
            return Some(candidate.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("hydra-macos-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn procargs_bytes(arguments: &[&str], environment: &[&str]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&(arguments.len() as i32).to_ne_bytes());
        data.extend_from_slice(b"/opt/wine/bin/wine64\0\0");
        for argument in arguments {
            data.extend_from_slice(argument.as_bytes());
            data.push(0);
        }
        data.push(0);
        for entry in environment {
            data.extend_from_slice(entry.as_bytes());
            data.push(0);
        }
        data
    }

    fn linux_process(
        pid: u32,
        exe: &str,
        pe_executable_path: Option<&str>,
        wine_prefix_path: Option<&str>,
    ) -> LinuxProcess {
        LinuxProcess {
            name: "wine64".into(),
            cwd: "/".into(),
            exe: exe.into(),
            pid,
            app_image_path: None,
            steam_compat_data_path: None,
            wine_prefix_path: wine_prefix_path.map(str::to_string),
            pe_executable_path: pe_executable_path.map(str::to_string),
        }
    }

    #[test]
    fn procargs_keeps_only_the_first_two_arguments_and_wineprefix() {
        let data = procargs_bytes(
            &["wine64", "/Games/Demo/Game.exe", "--secret-argument"],
            &[
                "SOME_TOKEN=secret",
                "WINEPREFIX=/Users/me/Prefixes/demo",
                "ANOTHER_SECRET=hidden",
            ],
        );
        let parsed = parse_procargs(&data).unwrap();
        assert_eq!(parsed.arguments, vec!["wine64", "/Games/Demo/Game.exe"]);
        assert_eq!(
            parsed.wine_prefix.as_deref(),
            Some("/Users/me/Prefixes/demo")
        );
    }

    #[test]
    fn procargs_without_wineprefix_and_malformed_input() {
        let data = procargs_bytes(&["wine64", "/Games/Demo/Game.exe"], &["HOME=/Users/me"]);
        assert_eq!(parse_procargs(&data).unwrap().wine_prefix, None);
        assert!(parse_procargs(&[]).is_none());
        assert!(parse_procargs(&0i32.to_ne_bytes()).is_none());
        assert!(parse_procargs(&[4, 0, 0, 0]).is_none());
    }

    #[test]
    fn wine_pe_argument_follows_only_a_wine_loader() {
        let with_loader = [
            "/Applications/Wine/bin/wine64".to_string(),
            "/Games/Demo/Game.exe".to_string(),
        ];
        assert_eq!(wine_pe_argument(&with_loader), Some("/Games/Demo/Game.exe"));
        let direct = ["C:\\Games\\Demo.exe".to_string()];
        assert_eq!(wine_pe_argument(&direct), Some("C:\\Games\\Demo.exe"));
        assert_eq!(wine_pe_argument(&["wine64".to_string()]), None);
        assert_eq!(wine_pe_argument(&[]), None);
    }

    #[test]
    fn resolves_pe_argument_only_for_an_mz_file() {
        let dir = TempDir::new("pe-argument");
        let exe = dir.path().join("Game.exe");
        std::fs::write(&exe, b"MZrest").unwrap();
        assert_eq!(
            resolve_wine_pe_argument(exe.to_str().unwrap(), None, None),
            Some(exe.canonicalize().unwrap())
        );

        let fake = dir.path().join("Fake.exe");
        std::fs::write(&fake, b"not-mz").unwrap();
        assert_eq!(
            resolve_wine_pe_argument(fake.to_str().unwrap(), None, None),
            None
        );

        let text = dir.path().join("Game.txt");
        std::fs::write(&text, b"MZrest").unwrap();
        assert_eq!(
            resolve_wine_pe_argument(text.to_str().unwrap(), None, None),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolves_a_windows_path_under_the_prefix() {
        let dir = TempDir::new("windows-path");
        let prefix = dir.path().join("prefix");
        let drive = prefix.join("dosdevices").join("c:");
        let games = drive.join("Games");
        std::fs::create_dir_all(&games).unwrap();
        let exe = games.join("Demo.exe");
        std::fs::write(&exe, b"MZrest").unwrap();

        assert_eq!(
            resolve_wine_pe_argument("C:\\games\\DEMO.EXE", Some(prefix.to_str().unwrap()), None),
            Some(exe.canonicalize().unwrap())
        );
    }

    #[cfg(unix)]
    #[test]
    fn canonical_pe_rejects_non_regular_files() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = TempDir::new("pe-non-regular");
        let fifo = dir.path().join("pipe.exe");
        let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(canonical_pe(&fifo), None);

        let directory = dir.path().join("Dir.exe");
        std::fs::create_dir(&directory).unwrap();
        assert_eq!(canonical_pe(&directory), None);
    }

    #[test]
    fn prefix_match_compares_only_the_exact_canonical_path() {
        let dir = TempDir::new("prefix-exact");
        let parent = dir.path().join("prefix");
        let child = parent.join("pfx");
        std::fs::create_dir_all(&child).unwrap();
        let parent = parent.to_string_lossy().into_owned();
        let child = child.to_string_lossy().into_owned();

        assert!(prefix_matches(Some(&parent), Some(&parent)));
        assert!(!prefix_matches(Some(&parent), Some(&child)));
        assert!(!prefix_matches(Some(&child), Some(&parent)));
    }

    #[test]
    fn expands_app_bundles_to_the_bundle_binary() {
        let dir = TempDir::new("bundle");
        let app = dir.path().join("Game.app");
        let binaries = app.join("Contents").join("MacOS");
        std::fs::create_dir_all(&binaries).unwrap();
        std::fs::write(binaries.join("helper"), b"").unwrap();
        std::fs::write(binaries.join("Game"), b"").unwrap();

        let app_path = app.to_str().unwrap().to_string();
        assert_eq!(
            expand_executable(&app_path),
            vec![binaries.join("Game").to_string_lossy().into_owned()]
        );
        assert_eq!(
            expand_executable(&format!("{app_path}/")),
            vec![binaries.join("Game").to_string_lossy().into_owned()]
        );
        assert_eq!(
            expand_executable("/plain/game-bin"),
            vec!["/plain/game-bin"]
        );
    }

    #[test]
    fn expands_app_bundles_with_another_binary_or_hidden_entries() {
        let dir = TempDir::new("bundle-names");
        let app = dir.path().join("Foo.app");
        let binaries = app.join("Contents").join("MacOS");
        std::fs::create_dir_all(&binaries).unwrap();
        std::fs::write(binaries.join(".DS_Store"), b"").unwrap();
        std::fs::write(binaries.join("foo-bin"), b"").unwrap();
        std::fs::write(binaries.join("foo-helper"), b"").unwrap();

        let app_path = app.to_str().unwrap().to_string();
        assert_eq!(
            expand_executable(&app_path),
            vec![
                binaries.join("foo-bin").to_string_lossy().into_owned(),
                binaries.join("foo-helper").to_string_lossy().into_owned(),
            ]
        );

        let missing = dir.path().join("Missing.app");
        assert!(expand_executable(missing.to_str().unwrap()).is_empty());
    }

    #[test]
    fn native_match_requires_the_full_case_insensitive_path() {
        let dir = TempDir::new("native-match");
        let app = dir.path().join("Game.app");
        let binaries = app.join("Contents").join("MacOS");
        std::fs::create_dir_all(&binaries).unwrap();
        let binary = binaries.join("Game");
        std::fs::write(&binary, b"").unwrap();
        let binary_text = binary.to_string_lossy().into_owned();
        let app_text = app.to_string_lossy().into_owned();
        let map = HashMap::from([(
            "game".to_string(),
            HashSet::from([binary_text.to_lowercase()]),
        )]);

        assert_eq!(
            match_native(&[app_text.clone()], &map),
            Some(app_text.clone())
        );
        assert_eq!(
            match_native(std::slice::from_ref(&binary_text), &map),
            Some(binary_text)
        );

        let other = HashMap::from([(
            "game".to_string(),
            HashSet::from(["/Applications/Other.app/Contents/MacOS/Game".to_string()]),
        )]);
        assert_eq!(match_native(&[app_text], &other), None);
    }

    #[test]
    fn wine_match_requires_a_matching_pe_path_and_wineprefix() {
        let target = "/Games/Demo/Game.exe";
        let prefix = "/Users/me/Prefixes/demo";
        let candidates = vec![target.to_string()];
        let matches = vec![linux_process(
            10,
            "/opt/wine/bin/wine64",
            Some(target),
            Some(prefix),
        )];
        assert_eq!(
            match_wine(&candidates, Some(prefix), &matches),
            Some(target.to_string())
        );

        let wrong_prefix = vec![linux_process(
            10,
            "/opt/wine/bin/wine64",
            Some(target),
            Some("/Users/me/Prefixes/other"),
        )];
        assert_eq!(match_wine(&candidates, Some(prefix), &wrong_prefix), None);
        assert_eq!(
            match_wine(
                &candidates,
                Some(prefix),
                &[linux_process(10, "", Some(target), None)]
            ),
            None
        );
        assert_eq!(match_wine(&candidates, None, &matches), None);

        let other_pe = vec![linux_process(
            10,
            "/opt/wine/bin/wine64",
            Some("/Games/Other/Game.exe"),
            Some(prefix),
        )];
        assert_eq!(match_wine(&candidates, Some(prefix), &other_pe), None);

        let no_pe = vec![linux_process(
            10,
            "/opt/wine/bin/wine64",
            None,
            Some(prefix),
        )];
        assert_eq!(match_wine(&candidates, Some(prefix), &no_pe), None);
    }

    #[test]
    fn launched_pid_fallback_requires_exact_paths_or_wine_evidence() {
        let native_target = "/Applications/Games/Demo/Demo";
        let native = linux_process(77, &native_target.to_lowercase(), None, None);
        let by_pid = HashMap::from([(77, &native)]);
        assert_eq!(
            match_launched_pid(Some(77), &[native_target.to_string()], None, &by_pid),
            Some(native_target.to_string())
        );
        assert_eq!(
            match_launched_pid(
                Some(77),
                &["/Applications/Other/Demo".to_string()],
                None,
                &by_pid
            ),
            None
        );
        assert_eq!(
            match_launched_pid(Some(78), &[native_target.to_string()], None, &by_pid),
            None
        );

        let wine_target = "/Games/Demo/Game.exe";
        let prefix = "/Users/me/Prefixes/demo";
        let wine = linux_process(88, "/opt/wine/bin/wine64", Some(wine_target), Some(prefix));
        let wine_by_pid = HashMap::from([(88, &wine)]);
        assert_eq!(
            match_launched_pid(
                Some(88),
                &[wine_target.to_string()],
                Some(prefix),
                &wine_by_pid
            ),
            Some(wine_target.to_string())
        );
        assert_eq!(
            match_launched_pid(
                Some(88),
                &[wine_target.to_string()],
                Some("/Users/me/Prefixes/other"),
                &wine_by_pid
            ),
            None
        );
        let no_pe = linux_process(88, "/opt/wine/bin/wine64", None, Some(prefix));
        let no_pe_by_pid = HashMap::from([(88, &no_pe)]);
        assert_eq!(
            match_launched_pid(
                Some(88),
                &[wine_target.to_string()],
                Some(prefix),
                &no_pe_by_pid
            ),
            None
        );
    }
}
