//! macOS Finder shortcuts: a tiny app bundle whose executable hands the deep
//! link back to Hydra through `/usr/bin/open` (Finder refuses `.webloc` files
//! with a custom scheme).
//!
//! Std-only on purpose, so the helper can be tested with
//! `rustc --test --edition 2024 mac.rs`.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MARKER_KEY: &str = "HydraLauncherShortcut";
const BUNDLE_ID_PREFIX: &str = "gg.hydralauncher.shortcut";
const SHORTCUT_EXECUTABLE_NAME: &str = "launch";
const SHORTCUT_ICON_FILE_NAME: &str = "icon.icns";
const ICON_RESOURCE_NAME: &str = "icon";
const SIPS_PATH: &str = "/usr/bin/sips";
const STANDARD_ICON_SIZES: [u32; 5] = [16, 32, 128, 256, 512];

static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Creates `output/<name>.app`, replacing an existing Hydra shortcut bundle
/// but never an unrelated file, folder or symlink.
pub fn write_shortcut(
    output: &Path,
    name: &str,
    deep_link: &str,
    icon: Option<&Path>,
) -> Result<PathBuf, ()> {
    if deep_link.contains('\0') {
        return Err(());
    }

    fs::create_dir_all(output).map_err(|_| ())?;
    let safe_name = safe_shortcut_name(name);
    let display_name = if name.is_empty() { &safe_name } else { name };
    let app_path = output.join(format!("{safe_name}.app"));

    match fs::symlink_metadata(&app_path) {
        Ok(meta) => {
            if !meta.file_type().is_dir() || !is_hydra_shortcut_bundle(&app_path) {
                return Err(());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(()),
    }

    let temp_dir = create_temp_dir(output, &safe_name).map_err(|_| ())?;
    let prepared = (|| -> Result<(), ()> {
        fs::set_permissions(&temp_dir, fs::Permissions::from_mode(0o755)).map_err(|_| ())?;
        write_bundle(
            &temp_dir,
            display_name,
            &build_shortcut_bundle_id(display_name),
            deep_link,
            icon,
        )
    })();
    if prepared.is_err() {
        remove_path_quietly(&temp_dir);
        return Err(());
    }

    if install_prepared_bundle(output, &safe_name, &app_path, &temp_dir).is_err() {
        remove_path_quietly(&temp_dir);
        return Err(());
    }
    Ok(app_path)
}

/// Swaps the prepared bundle into `app_path`. An existing bundle is checked
/// again and revalidated after being moved aside, so an unrelated item that
/// appeared while the bundle was built is restored untouched instead of
/// replaced.
fn install_prepared_bundle(
    output: &Path,
    safe_name: &str,
    app_path: &Path,
    temp_dir: &Path,
) -> Result<(), ()> {
    let existing = match fs::symlink_metadata(app_path) {
        Ok(meta) => {
            if !meta.file_type().is_dir() || !is_hydra_shortcut_bundle(app_path) {
                return Err(());
            }
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(_) => return Err(()),
    };

    let backup_path = if existing {
        let backup = unique_sibling_path(output, safe_name, "old");
        if fs::rename(app_path, &backup).is_err() {
            return Err(());
        }
        if !is_hydra_shortcut_bundle(&backup) {
            let _ = fs::rename(&backup, app_path);
            return Err(());
        }
        Some(backup)
    } else {
        None
    };

    if fs::rename(temp_dir, app_path).is_err() {
        if let Some(backup) = &backup_path {
            let _ = fs::rename(backup, app_path);
        }
        return Err(());
    }

    if let Some(backup) = backup_path {
        remove_path_quietly(&backup);
    }
    Ok(())
}

fn write_bundle(
    bundle_dir: &Path,
    name: &str,
    bundle_id: &str,
    deep_link: &str,
    icon: Option<&Path>,
) -> Result<(), ()> {
    let contents_dir = bundle_dir.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    let resources_dir = contents_dir.join("Resources");
    fs::create_dir_all(&macos_dir).map_err(|_| ())?;
    fs::create_dir_all(&resources_dir).map_err(|_| ())?;

    let mut has_icon = false;
    if let Some(icon_path) = icon.filter(|path| is_shortcut_icon_source(path)) {
        let icns_path = resources_dir.join(SHORTCUT_ICON_FILE_NAME);
        has_icon = convert_shortcut_icon(icon_path, &icns_path);
        if !has_icon {
            let _ = fs::remove_file(&icns_path);
        }
    }

    fs::write(
        contents_dir.join("Info.plist"),
        build_shortcut_info_plist(name, bundle_id, has_icon),
    )
    .map_err(|_| ())?;

    let launcher_path = macos_dir.join(SHORTCUT_EXECUTABLE_NAME);
    fs::write(&launcher_path, build_shortcut_launcher_script(deep_link)).map_err(|_| ())?;
    fs::set_permissions(&launcher_path, fs::Permissions::from_mode(0o755)).map_err(|_| ())?;
    Ok(())
}

fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let count = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}-{}", std::process::id(), nanos, count)
}

fn create_temp_dir(output: &Path, safe_name: &str) -> io::Result<PathBuf> {
    for _ in 0..64 {
        let path = output.join(format!("{safe_name}.app.tmp-{}", unique_suffix()));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a temporary shortcut folder",
    ))
}

fn unique_sibling_path(output: &Path, safe_name: &str, tag: &str) -> PathBuf {
    for _ in 0..64 {
        let path = output.join(format!("{safe_name}.app.{tag}-{}", unique_suffix()));
        if fs::symlink_metadata(&path).is_err() {
            return path;
        }
    }
    output.join(format!("{safe_name}.app.{tag}-{}", unique_suffix()))
}

fn remove_path_quietly(path: &Path) {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() && !meta.file_type().is_symlink() => {
            let _ = fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = fs::remove_file(path);
        }
        Err(_) => {}
    }
}

fn is_hydra_shortcut_bundle(app_path: &Path) -> bool {
    let Ok(app_meta) = fs::symlink_metadata(app_path) else {
        return false;
    };
    if !app_meta.file_type().is_dir() || app_meta.file_type().is_symlink() {
        return false;
    }

    let contents_dir = app_path.join("Contents");
    let Ok(contents_meta) = fs::symlink_metadata(&contents_dir) else {
        return false;
    };
    if !contents_meta.file_type().is_dir() || contents_meta.file_type().is_symlink() {
        return false;
    }

    let plist_path = contents_dir.join("Info.plist");
    let Ok(plist_meta) = fs::symlink_metadata(&plist_path) else {
        return false;
    };
    if !plist_meta.file_type().is_file() || plist_meta.file_type().is_symlink() {
        return false;
    }

    fs::read_to_string(plist_path).is_ok_and(|plist| is_hydra_shortcut_plist(&plist))
}

fn is_hydra_shortcut_plist(plist: &str) -> bool {
    let key = format!("<key>{MARKER_KEY}</key>");
    let mut rest = plist;
    while let Some(index) = rest.find(&key) {
        let after_key = &rest[index + key.len()..];
        let after_key = after_key.trim_start();
        if let Some(after_true) = after_key.strip_prefix("<true") {
            if after_true.trim_start().starts_with("/>") {
                return true;
            }
        }
        rest = after_key;
    }
    false
}

fn safe_shortcut_name(name: &str) -> String {
    let mut cleaned = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '\0') {
            cleaned.push('-');
        } else {
            cleaned.push(ch);
        }
    }
    let trimmed = cleaned.trim_matches(|ch: char| ch == '.' || ch.is_whitespace());
    let capped: String = trimmed.chars().take(48).collect();
    let result = capped
        .trim_end_matches(|ch: char| ch == '.' || ch.is_whitespace())
        .to_string();
    if result.is_empty() {
        "Hydra Shortcut".to_string()
    } else {
        result
    }
}

fn xml_text(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '\t' | '\n' | '\r' => escaped.push(ch),
            _ if is_xml_char(ch) => escaped.push(ch),
            _ => {}
        }
    }
    escaped
}

fn is_xml_char(ch: char) -> bool {
    let code = ch as u32;
    code == 0x9
        || code == 0xA
        || code == 0xD
        || (0x20..=0xD7FF).contains(&code)
        || (0xE000..=0xFFFD).contains(&code)
        || (0x10000..=0x10FFFF).contains(&code)
}

fn build_shortcut_bundle_id(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    if slug.is_empty() {
        BUNDLE_ID_PREFIX.to_string()
    } else {
        format!("{BUNDLE_ID_PREFIX}.{slug}")
    }
}

fn shell_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn build_shortcut_launcher_script(deep_link: &str) -> String {
    format!("#!/bin/sh\nexec /usr/bin/open {}\n", shell_quote(deep_link))
}

fn build_shortcut_info_plist(name: &str, bundle_id: &str, has_icon: bool) -> String {
    let mut entries: Vec<(&str, &str)> = vec![
        ("CFBundleExecutable", SHORTCUT_EXECUTABLE_NAME),
        ("CFBundleIdentifier", bundle_id),
        ("CFBundleName", name),
        ("CFBundlePackageType", "APPL"),
    ];
    if has_icon {
        entries.push(("CFBundleIconFile", ICON_RESOURCE_NAME));
    }

    let mut lines = vec![
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>".to_string(),
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">".to_string(),
        "<plist version=\"1.0\">".to_string(),
        "<dict>".to_string(),
    ];
    for (key, value) in entries {
        lines.push(format!("\t<key>{}</key>", xml_text(key)));
        lines.push(format!("\t<string>{}</string>", xml_text(value)));
    }
    lines.push(format!("\t<key>{MARKER_KEY}</key>"));
    lines.push("\t<true/>".to_string());
    lines.push("\t<key>LSUIElement</key>".to_string());
    lines.push("\t<true/>".to_string());
    lines.push("</dict>".to_string());
    lines.push("</plist>".to_string());
    lines.push(String::new());
    lines.join("\n")
}

fn is_shortcut_icon_source(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("ico") || extension.eq_ignore_ascii_case("png")
        })
}

fn pick_shortcut_icon_size(width: u32, height: u32) -> u32 {
    let longest_side = width.max(height);
    STANDARD_ICON_SIZES
        .iter()
        .copied()
        .find(|size| *size >= longest_side)
        .unwrap_or(*STANDARD_ICON_SIZES.last().unwrap_or(&512))
}

fn parse_sips_dimension(output: &str, key: &str) -> Option<u32> {
    let index = output.find(key)?;
    let rest = output[index + key.len()..].trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn parse_sips_dimensions(output: &str) -> Option<(u32, u32)> {
    let width = parse_sips_dimension(output, "pixelWidth:")?;
    let height = parse_sips_dimension(output, "pixelHeight:")?;
    Some((width, height))
}

fn os_arg(value: &str) -> OsString {
    OsString::from(value)
}

fn run_sips(args: &[OsString]) -> Option<String> {
    let output = Command::new(SIPS_PATH)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn create_icon_temp_dir() -> io::Result<PathBuf> {
    let root = std::env::temp_dir();
    for _ in 0..64 {
        let path = root.join(format!("hydra-shortcut-icon-{}", unique_suffix()));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a temporary icon folder",
    ))
}

fn convert_shortcut_icon(source_path: &Path, icns_path: &Path) -> bool {
    let Ok(temp_dir) = create_icon_temp_dir() else {
        return false;
    };
    let converted = (|| -> bool {
        let png_path = temp_dir.join("icon.png");
        if run_sips(&[
            os_arg("-s"),
            os_arg("format"),
            os_arg("png"),
            source_path.as_os_str().to_os_string(),
            os_arg("--out"),
            png_path.as_os_str().to_os_string(),
        ])
        .is_none()
        {
            return false;
        }

        let info = match run_sips(&[
            os_arg("-g"),
            os_arg("pixelWidth"),
            os_arg("-g"),
            os_arg("pixelHeight"),
            png_path.as_os_str().to_os_string(),
        ]) {
            Some(info) => info,
            None => return false,
        };
        let Some((width, height)) = parse_sips_dimensions(&info) else {
            return false;
        };
        let size = pick_shortcut_icon_size(width, height);
        let resized_path = temp_dir.join(format!("icon-{size}.png"));
        let size_arg = size.to_string();
        if run_sips(&[
            os_arg("-z"),
            os_arg(&size_arg),
            os_arg(&size_arg),
            png_path.as_os_str().to_os_string(),
            os_arg("--out"),
            resized_path.as_os_str().to_os_string(),
        ])
        .is_none()
        {
            return false;
        }

        if run_sips(&[
            os_arg("-s"),
            os_arg("format"),
            os_arg("icns"),
            resized_path.as_os_str().to_os_string(),
            os_arg("--out"),
            icns_path.as_os_str().to_os_string(),
        ])
        .is_none()
        {
            return false;
        }

        fs::metadata(icns_path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    })();
    let _ = fs::remove_dir_all(&temp_dir);
    converted
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        path: PathBuf,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("hydra-shortcut-test-{label}-{}", unique_suffix()));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn read_script(path: &Path) -> String {
        fs::read_to_string(path.join("Contents/MacOS/launch")).unwrap()
    }

    #[test]
    fn shell_quoting_handles_special_characters() {
        let sample = "hydralauncher://run?shop=steam&objectId=it's a $(test); `cmd`\nnext";
        let quoted = shell_quote(sample);
        assert_eq!(shell_quote("it's"), "'it'\\''s'");

        let output = Command::new("/bin/sh")
            .args(["-c", &format!("printf '%s' {quoted}")])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), sample);
    }

    #[test]
    fn shortcut_bundle_has_plist_marker_executable_and_launcher() {
        let fixture = Fixture::new("bundle");
        let output = fixture.path.join("Desktop");
        let link = "hydralauncher://run?shop=steam&objectId=1&x=it's";
        let app = write_shortcut(&output, "My Game", link, None).unwrap();
        assert_eq!(app, output.join("My Game.app"));
        assert!(app.is_dir());

        let plist = fs::read_to_string(app.join("Contents/Info.plist")).unwrap();
        assert!(plist.contains("<key>HydraLauncherShortcut</key>\n\t<true/>"));
        assert!(plist.contains("<string>My Game</string>"));
        assert!(plist.contains("<key>LSUIElement</key>"));
        assert!(!plist.contains("CFBundleIconFile"));

        let script = read_script(&app);
        assert_eq!(
            script,
            format!("#!/bin/sh\nexec /usr/bin/open {}\n", shell_quote(link))
        );
        let mode = fs::metadata(app.join("Contents/MacOS/launch"))
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0);
    }

    #[test]
    fn plist_escapes_xml_and_keeps_control_characters_out() {
        let plist = build_shortcut_info_plist(
            "A & <B> \"C\" 'D'\u{1}",
            "gg.hydralauncher.shortcut.a",
            true,
        );
        assert!(plist.contains("<string>A &amp; &lt;B&gt; &quot;C&quot; &apos;D&apos;</string>"));
        assert!(!plist.contains('\u{1}'));
        assert!(plist.contains("<key>CFBundleIconFile</key>\n\t<string>icon</string>"));
        assert!(is_hydra_shortcut_plist(&plist));
    }

    #[test]
    fn writing_the_same_shortcut_again_replaces_it_idempotently() {
        let fixture = Fixture::new("idempotent");
        let output = fixture.path.join("Desktop");
        let app = write_shortcut(&output, "Game", "hydralauncher://one", None).unwrap();
        let app2 = write_shortcut(&output, "Game", "hydralauncher://two", None).unwrap();
        assert_eq!(app, app2);
        assert_eq!(
            read_script(&app),
            "#!/bin/sh\nexec /usr/bin/open 'hydralauncher://two'\n"
        );

        let names: Vec<String> = fs::read_dir(&output)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["Game.app"]);
    }

    #[test]
    fn unrelated_files_directories_and_symlinks_are_never_clobbered() {
        let fixture = Fixture::new("collisions");
        let output = fixture.path.join("Desktop");
        fs::create_dir_all(&output).unwrap();

        let file_app = output.join("File Game.app");
        fs::write(&file_app, "user data").unwrap();
        assert_eq!(
            write_shortcut(&output, "File Game", "hydralauncher://x", None),
            Err(())
        );
        assert_eq!(fs::read_to_string(&file_app).unwrap(), "user data");

        let dir_app = output.join("Folder Game.app");
        fs::create_dir_all(&dir_app).unwrap();
        fs::write(dir_app.join("keep.txt"), "user").unwrap();
        assert_eq!(
            write_shortcut(&output, "Folder Game", "hydralauncher://x", None),
            Err(())
        );
        assert_eq!(
            fs::read_to_string(dir_app.join("keep.txt")).unwrap(),
            "user"
        );

        let target = fixture.path.join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep.txt"), "target").unwrap();
        let link_app = output.join("Link Game.app");
        std::os::unix::fs::symlink(&target, &link_app).unwrap();
        assert_eq!(
            write_shortcut(&output, "Link Game", "hydralauncher://x", None),
            Err(())
        );
        assert!(
            fs::symlink_metadata(&link_app)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(target.join("keep.txt")).unwrap(),
            "target"
        );

        let fake_app = output.join("Fake.app");
        let fake_contents = fake_app.join("Contents");
        fs::create_dir_all(&fake_contents).unwrap();
        let outside_plist = fixture.path.join("outside.plist");
        fs::write(&outside_plist, build_shortcut_info_plist("x", "y", false)).unwrap();
        std::os::unix::fs::symlink(&outside_plist, fake_contents.join("Info.plist")).unwrap();
        let before = fs::read_to_string(&outside_plist).unwrap();
        assert_eq!(
            write_shortcut(&output, "Fake", "hydralauncher://x", None),
            Err(())
        );
        assert_eq!(fs::read_to_string(&outside_plist).unwrap(), before);
    }

    #[test]
    fn unrelated_item_appearing_while_building_is_preserved() {
        let fixture = Fixture::new("appeared");
        let output = fixture.path.join("Desktop");
        fs::create_dir_all(&output).unwrap();
        let temp = create_temp_dir(&output, "Game").unwrap();
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o755)).unwrap();
        write_bundle(
            &temp,
            "Game",
            "gg.hydralauncher.shortcut.game",
            "hydralauncher://new",
            None,
        )
        .unwrap();

        let app = output.join("Game.app");
        fs::create_dir_all(app.join("Contents")).unwrap();
        fs::write(app.join("Contents/user.txt"), "unrelated").unwrap();
        assert_eq!(
            install_prepared_bundle(&output, "Game", &app, &temp),
            Err(())
        );
        assert_eq!(
            fs::read_to_string(app.join("Contents/user.txt")).unwrap(),
            "unrelated"
        );
        remove_path_quietly(&temp);
        let names: Vec<String> = fs::read_dir(&output)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["Game.app"]);
    }

    #[test]
    fn unsafe_names_stay_inside_the_output_folder() {
        assert_eq!(safe_shortcut_name("../Outside/Name"), "-Outside-Name");
        assert_eq!(safe_shortcut_name(".."), "Hydra Shortcut");
        assert_eq!(safe_shortcut_name("a:b\\c\u{0}d"), "a-b-c-d");
        assert!(safe_shortcut_name(&"x".repeat(200)).len() <= 48);

        let fixture = Fixture::new("names");
        let output = fixture.path.join("Desktop");
        let app = write_shortcut(&output, "../Outside/Name", "hydralauncher://x", None).unwrap();
        assert_eq!(app.parent(), Some(output.as_path()));
        assert!(!fixture.path.join("Outside").exists());
        assert_eq!(
            write_shortcut(&output, "Nul", "hydralauncher://a\0b", None),
            Err(())
        );
    }

    #[test]
    fn icon_helpers_filter_sources_and_pick_standard_sizes() {
        assert!(is_shortcut_icon_source(Path::new("icon.ico")));
        assert!(is_shortcut_icon_source(Path::new("icon.PNG")));
        assert!(!is_shortcut_icon_source(Path::new("icon.jpg")));
        assert_eq!(pick_shortcut_icon_size(30, 30), 32);
        assert_eq!(pick_shortcut_icon_size(300, 100), 512);
        assert_eq!(
            parse_sips_dimensions("  pixelWidth: 256\n  pixelHeight: 128\n"),
            Some((256, 128))
        );
        assert_eq!(parse_sips_dimensions("nothing"), None);
    }
}
