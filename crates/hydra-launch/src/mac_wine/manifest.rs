//! The pinned Wine, DXVK and redistributable artifacts, copied unchanged
//! from the v4 manifest and validated before use.

use std::sync::OnceLock;

use serde_json::Value;

const MANIFEST_JSON: &str = include_str!("wine-runtime-manifest.json");

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WineRuntimeArtifact {
    pub file_name: String,
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WineRuntimeManifest {
    pub version: String,
    pub license: String,
    pub source_url: String,
    pub artifact: WineRuntimeArtifact,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WineRedistInstaller {
    pub file_name: String,
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub args: Vec<String>,
}

impl WineRedistInstaller {
    pub fn artifact(&self) -> WineRuntimeArtifact {
        WineRuntimeArtifact {
            file_name: self.file_name.clone(),
            url: self.url.clone(),
            sha256: self.sha256.clone(),
            size_bytes: self.size_bytes,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WineRedistManifest {
    pub version: String,
    pub installers: Vec<WineRedistInstaller>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifests {
    pub wine: WineRuntimeManifest,
    pub dxvk: WineRuntimeManifest,
    pub redist: WineRedistManifest,
}

fn non_empty(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_https_url(value: &str) -> bool {
    value.starts_with("https://")
        && value.len() > "https://".len()
        && !value.chars().any(char::is_whitespace)
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn is_safe_file_name(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains('/')
        && !value.contains('\\')
        && !value.contains('\0')
}

fn parse_artifact(value: Option<&Value>, label: &str) -> Result<WineRuntimeArtifact, String> {
    let Some(object) = value.and_then(Value::as_object) else {
        return Err(format!("{label} is missing an artifact"));
    };
    let file_name = non_empty(object.get("fileName"))
        .filter(|name| is_safe_file_name(name))
        .ok_or_else(|| format!("{label} artifact has no fileName"))?;
    let url = non_empty(object.get("url"))
        .filter(|url| is_https_url(url))
        .ok_or_else(|| format!("{label} artifact url must be https"))?;
    let sha256 = non_empty(object.get("sha256"))
        .filter(|sha| is_sha256(sha))
        .ok_or_else(|| format!("{label} artifact sha256 is invalid"))?;
    let size_bytes = object
        .get("sizeBytes")
        .and_then(Value::as_u64)
        .filter(|size| *size > 0)
        .ok_or_else(|| format!("{label} artifact sizeBytes is invalid"))?;
    Ok(WineRuntimeArtifact {
        file_name: file_name.to_string(),
        url: url.to_string(),
        sha256: sha256.to_ascii_lowercase(),
        size_bytes,
    })
}

fn parse_runtime_value(value: Option<&Value>, label: &str) -> Result<WineRuntimeManifest, String> {
    let Some(object) = value.and_then(Value::as_object) else {
        return Err(format!("{label} is invalid"));
    };
    let version = non_empty(object.get("version"))
        .filter(|version| is_safe_file_name(version))
        .ok_or_else(|| format!("{label} has no version"))?;
    let license =
        non_empty(object.get("license")).ok_or_else(|| format!("{label} has no license"))?;
    let source_url = non_empty(object.get("sourceUrl"))
        .filter(|url| is_https_url(url))
        .ok_or_else(|| format!("{label} sourceUrl must be https"))?;
    let artifact = parse_artifact(object.get("artifact"), label)?;
    Ok(WineRuntimeManifest {
        version: version.to_string(),
        license: license.to_string(),
        source_url: source_url.to_string(),
        artifact,
    })
}

fn parse_redist_value(value: Option<&Value>) -> Result<WineRedistManifest, String> {
    const LABEL: &str = "Redistributable manifest";
    let Some(object) = value.and_then(Value::as_object) else {
        return Err(format!("{LABEL} is invalid"));
    };
    let version = non_empty(object.get("version"))
        .filter(|version| is_safe_file_name(version))
        .ok_or_else(|| format!("{LABEL} has no version"))?;
    let Some(entries) = object.get("installers").and_then(Value::as_array) else {
        return Err(format!("{LABEL} has no installers"));
    };
    if entries.is_empty() {
        return Err(format!("{LABEL} has no installers"));
    }
    let mut installers = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(installer) = entry.as_object() else {
            return Err(format!("{LABEL} is invalid"));
        };
        let Some(args) = installer.get("args").and_then(Value::as_array) else {
            return Err(format!("{LABEL} installer args are invalid"));
        };
        let mut parsed_args = Vec::with_capacity(args.len());
        for arg in args {
            let Some(arg) = arg.as_str().map(str::trim).filter(|arg| !arg.is_empty()) else {
                return Err(format!("{LABEL} installer args are invalid"));
            };
            parsed_args.push(arg.to_string());
        }
        let artifact = parse_artifact(Some(entry), LABEL)?;
        installers.push(WineRedistInstaller {
            file_name: artifact.file_name,
            url: artifact.url,
            sha256: artifact.sha256,
            size_bytes: artifact.size_bytes,
            args: parsed_args,
        });
    }
    Ok(WineRedistManifest {
        version: version.to_string(),
        installers,
    })
}

pub fn parse_wine_runtime_manifest(value: &Value) -> Result<WineRuntimeManifest, String> {
    parse_runtime_value(Some(value), "Wine runtime manifest")
}

pub fn parse_dxvk_manifest(value: &Value) -> Result<WineRuntimeManifest, String> {
    parse_runtime_value(Some(value), "DXVK runtime manifest")
}

pub fn parse_redist_manifest(value: &Value) -> Result<WineRedistManifest, String> {
    parse_redist_value(Some(value))
}

pub fn parse_manifests(text: &str) -> Result<Manifests, String> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| format!("Wine runtime manifest is invalid: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "Wine runtime manifest is invalid".to_string())?;
    Ok(Manifests {
        wine: parse_runtime_value(Some(&value), "Wine runtime manifest")?,
        dxvk: parse_runtime_value(object.get("dxvk"), "DXVK runtime manifest")?,
        redist: parse_redist_value(object.get("redist"))?,
    })
}

fn loaded() -> &'static Manifests {
    static MANIFESTS: OnceLock<Manifests> = OnceLock::new();
    MANIFESTS.get_or_init(|| {
        parse_manifests(MANIFEST_JSON).expect("the bundled Wine runtime manifest is valid")
    })
}

pub fn manifests() -> &'static Manifests {
    loaded()
}

pub fn wine_runtime_manifest() -> &'static WineRuntimeManifest {
    &loaded().wine
}

pub fn dxvk_manifest() -> &'static WineRuntimeManifest {
    &loaded().dxvk
}

pub fn redist_manifest() -> &'static WineRedistManifest {
    &loaded().redist
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pinned_manifest_is_valid() {
        let manifests = manifests();
        assert_eq!(manifests.wine.version, "staging-11.18");
        assert_eq!(
            manifests.wine.artifact.file_name,
            "wine-staging-11.18-osx64.tar.xz"
        );
        assert_eq!(
            manifests.wine.artifact.sha256,
            "b63704b91af269bc026a87f12bd297c4a50caaf570c322e600b6621ef918f127"
        );
        assert_eq!(manifests.dxvk.version, "1.10.3-20230507-repack");
        assert_eq!(manifests.redist.version, "vcaio-openal-1");
        assert_eq!(
            manifests
                .redist
                .installers
                .iter()
                .map(|i| i.file_name.as_str())
                .collect::<Vec<_>>(),
            ["VisualCppRedist_AIO_x86_x64.exe", "oalinst.exe"]
        );
        assert_eq!(manifests.redist.installers[0].args, ["/ai", "/gm2"]);
        assert_eq!(manifests.redist.installers[1].args, ["/silent"]);
    }

    #[test]
    fn manifest_validation_rejects_unsafe_artifacts() {
        let root: Value = serde_json::from_str(MANIFEST_JSON).unwrap();

        let mut bad_sha = root.clone();
        bad_sha["artifact"]["sha256"] = Value::String("abc".into());
        assert!(
            parse_wine_runtime_manifest(&bad_sha)
                .unwrap_err()
                .contains("sha256 is invalid")
        );

        let mut http_url = root.clone();
        http_url["artifact"]["url"] = Value::String("http://github.com/Gcenx/wine.tar.xz".into());
        assert!(
            parse_wine_runtime_manifest(&http_url)
                .unwrap_err()
                .contains("url must be https")
        );

        let mut traversal_name = root.clone();
        traversal_name["artifact"]["fileName"] = Value::String("../wine.tar.xz".into());
        assert!(parse_wine_runtime_manifest(&traversal_name).is_err());

        let mut bad_args = root["redist"].clone();
        bad_args["installers"][0]["args"] = serde_json::json!(["/ai", ""]);
        assert!(
            parse_redist_manifest(&bad_args)
                .unwrap_err()
                .contains("args are invalid")
        );

        assert!(
            parse_redist_manifest(&serde_json::json!({ "version": "v1", "installers": [] }))
                .is_err()
        );
        assert!(parse_dxvk_manifest(&serde_json::json!({})).is_err());
    }
}
