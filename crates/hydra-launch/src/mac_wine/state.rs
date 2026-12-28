//! The managed Wine runtime's `state.json`, in the v4 format so an install
//! made by the Electron app is reused as it is.

use std::path::Path;

use serde_json::Value;
use uuid::Uuid;

const STATE_FILE_NAME: &str = "state.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WineRuntimeState {
    pub version: String,
    pub binary_relative_path: String,
    pub installed_at: u64,
    pub dxvk_version: Option<String>,
    pub redist_version: Option<String>,
}

fn non_empty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn optional_string(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, ()> {
    match object.get(key) {
        None => Ok(None),
        Some(value) => non_empty_string(Some(value)).map(Some).ok_or(()),
    }
}

pub fn parse_state_value(value: &Value) -> Option<WineRuntimeState> {
    let object = value.as_object()?;
    let version = non_empty_string(object.get("version"))?;
    let binary_relative_path = non_empty_string(object.get("binaryRelativePath"))?;
    let installed_at = object
        .get("installedAt")
        .and_then(Value::as_u64)
        .filter(|at| *at > 0)?;
    let dxvk_version = optional_string(object, "dxvkVersion").ok()?;
    let redist_version = optional_string(object, "redistVersion").ok()?;
    Some(WineRuntimeState {
        version,
        binary_relative_path,
        installed_at,
        dxvk_version,
        redist_version,
    })
}

pub fn parse_state(text: &str) -> Option<WineRuntimeState> {
    let value: Value = serde_json::from_str(text).ok()?;
    parse_state_value(&value)
}

fn state_path(managed_directory: &Path) -> std::path::PathBuf {
    managed_directory.join(STATE_FILE_NAME)
}

pub fn read_state(managed_directory: &Path) -> Option<WineRuntimeState> {
    let text = std::fs::read_to_string(state_path(managed_directory)).ok()?;
    parse_state(&text)
}

/// Writes `data` through a temporary sibling and renames it into place, so a
/// failure never leaves a half-written file behind.
pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let name = path
        .file_name()
        .ok_or_else(|| format!("{} has no file name", path.display()))?
        .to_string_lossy();
    let temporary = parent.join(format!(".{name}.{}.tmp", Uuid::new_v4()));
    let result = (|| {
        std::fs::write(&temporary, data).map_err(|error| error.to_string())?;
        std::fs::rename(&temporary, path).map_err(|error| error.to_string())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

pub fn write_state(managed_directory: &Path, state: &WineRuntimeState) -> Result<(), String> {
    let mut object = serde_json::Map::new();
    object.insert("version".into(), Value::String(state.version.clone()));
    object.insert(
        "binaryRelativePath".into(),
        Value::String(state.binary_relative_path.clone()),
    );
    object.insert("installedAt".into(), Value::from(state.installed_at));
    if let Some(version) = &state.dxvk_version {
        object.insert("dxvkVersion".into(), Value::String(version.clone()));
    }
    if let Some(version) = &state.redist_version {
        object.insert("redistVersion".into(), Value::String(version.clone()));
    }
    let text = Value::Object(object).to_string();
    write_atomic(&state_path(managed_directory), text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(std::path::PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hydra-mac-wine-state-{name}-{}",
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

    #[test]
    fn round_trips_the_v4_state_and_optional_versions() {
        let folder = Folder::new("round-trip");
        let state = WineRuntimeState {
            version: "staging-11.18".into(),
            binary_relative_path: "Wine Staging.app/Contents/Resources/wine/bin/wine64".into(),
            installed_at: 1_700_000_000_000,
            dxvk_version: Some("1.10.3-20230507-repack".into()),
            redist_version: Some("vcaio-openal-1".into()),
        };
        write_state(&folder.0, &state).unwrap();
        assert_eq!(read_state(&folder.0), Some(state));
        let mut names: Vec<_> = std::fs::read_dir(&folder.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["state.json"]);
    }

    #[test]
    fn rejects_invalid_states_and_missing_files() {
        let folder = Folder::new("invalid");
        assert_eq!(read_state(&folder.0), None);
        std::fs::write(folder.0.join("state.json"), "{nope").unwrap();
        assert_eq!(read_state(&folder.0), None);

        let valid = serde_json::json!({
            "version": "staging-11.18",
            "binaryRelativePath": "wine/bin/wine64",
            "installedAt": 1,
        });
        assert!(parse_state_value(&valid).is_some());
        assert!(parse_state_value(&Value::Null).is_none());
        assert!(
            parse_state_value(&serde_json::json!({
                "version": "",
                "binaryRelativePath": "wine/bin/wine64",
                "installedAt": 1,
            }))
            .is_none()
        );
        assert!(
            parse_state_value(&serde_json::json!({
                "version": "staging-11.18",
                "binaryRelativePath": "wine/bin/wine64",
                "installedAt": 0,
            }))
            .is_none()
        );
        assert!(
            parse_state_value(&serde_json::json!({
                "version": "staging-11.18",
                "binaryRelativePath": "wine/bin/wine64",
                "installedAt": 1,
                "dxvkVersion": "",
            }))
            .is_none()
        );
        assert!(
            parse_state_value(&serde_json::json!({
                "version": "staging-11.18",
                "binaryRelativePath": "wine/bin/wine64",
                "installedAt": 1,
                "redistVersion": null,
            }))
            .is_none()
        );
    }
}
