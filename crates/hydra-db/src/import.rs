//! First run: copy the Electron app's data into Hydra's folder.
//!
//! Users who switch keep their library, downloads, preferences, session and
//! UI state without doing anything. The Electron app's database is only read
//! (copied without its `LOCK`), so the Electron app keeps working.

use std::path::{Component, Path, PathBuf};

use crate::local_storage::{self, copy_dir_without_lock};
use crate::{Db, Error, Result, keys};

/// What [`open_or_import`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// Hydra's database already existed.
    Existing,
    /// Copied from the Electron app's `<userData>/<db name>`.
    Imported {
        from: PathBuf,
        local_storage_entries: usize,
    },
    /// No Electron data found: a fresh install.
    Fresh,
}

fn has_data(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|ext| ext == "ldb" || ext == "log")
        })
    })
}

/// Rejects anything that isn't a single, plain path component, so a name can
/// never escape the directories it is joined to.
fn validate_db_name(db_name: &str) -> Result<()> {
    let mut components = Path::new(db_name).components();
    let valid = !db_name.is_empty()
        && !db_name.contains(['/', '\\', '\0'])
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none();
    if valid {
        Ok(())
    } else {
        Err(Error(format!("invalid database name: {db_name:?}")))
    }
}

/// Opens `<native>/<db name>`, importing from `<electron>/<db name>` first
/// when Hydra has no database yet.
///
/// `db_name` must be a single, plain path component; names that could escape
/// the passed directories are rejected before anything is read, written or
/// removed.
pub fn open_or_import(
    native_dir: &Path,
    electron_dir: Option<&Path>,
    db_name: &str,
) -> Result<(Db, Origin)> {
    validate_db_name(db_name)?;
    let target = native_dir.join(db_name);
    if target.join("CURRENT").exists() || has_data(&target) {
        return Ok((Db::open(&target)?, Origin::Existing));
    }

    let source = electron_dir.map(|dir| dir.join(db_name));
    let Some(source) = source.filter(|s| s.join("CURRENT").exists()) else {
        return Ok((Db::open(&target)?, Origin::Fresh));
    };

    // Copy into a temporary folder and rename, so a crash mid-copy never
    // leaves a half-imported database that would be taken as "Existing".
    let staging = native_dir.join(format!("{db_name}.importing"));
    let _ = std::fs::remove_dir_all(&staging);
    copy_dir_without_lock(&source, &staging)?;
    std::fs::rename(&staging, &target).map_err(|e| Error(format!("{}: {e}", target.display())))?;
    let db = Db::open(&target)?;

    let mut local_storage_entries = 0;
    if let Some(electron_dir) = electron_dir {
        let dir = electron_dir.join("Local Storage").join("leveldb");
        if dir.exists() {
            // The Electron app's packaged builds load `file://`, its development
            // builds `http://localhost:5173`.
            for origin in ["file://", "http://localhost:5173"] {
                match local_storage::read(&dir, origin) {
                    Ok(entries) if !entries.is_empty() => {
                        for (key, value) in &entries {
                            db.put_in(keys::LOCAL_STORAGE, key, value)?;
                        }
                        local_storage_entries = entries.len();
                        break;
                    }
                    Ok(_) => {}
                    Err(err) => log::info!("hydra-db: localStorage import ({origin}): {err}"),
                }
            }
        }
    }

    Ok((
        db,
        Origin::Imported {
            from: source,
            local_storage_entries,
        },
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::{Value, json};

    use super::{Origin, open_or_import};
    use crate::keys;

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "hydra-db-import-test-{}-{unique}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&root).unwrap();
            Self { root }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn seed_db(dir: &Path, entries: &[(Vec<u8>, Vec<u8>)]) {
        std::fs::create_dir_all(dir).unwrap();
        let options = rusty_leveldb::Options {
            create_if_missing: true,
            ..Default::default()
        };
        let mut db = rusty_leveldb::DB::open(dir, options).unwrap();
        for (key, value) in entries {
            db.put(key, value).unwrap();
        }
        db.flush().unwrap();
    }

    fn json_bytes(value: &Value) -> Vec<u8> {
        serde_json::to_vec(value).unwrap()
    }

    fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else {
                    let relative = path.strip_prefix(root).unwrap().to_path_buf();
                    out.insert(relative, std::fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    #[test]
    fn rejects_database_names_that_escape_the_passed_directories() {
        let fixture = Fixture::new();
        let electron = fixture.root.join("hydralauncher");
        let native = fixture.root.join("hydralauncher-native");
        std::fs::create_dir_all(&electron).unwrap();
        std::fs::create_dir_all(&native).unwrap();

        // A `..` name would point at these siblings of the native directory;
        // the import must reject the name before touching either of them.
        let escaped_target = fixture.root.join("value");
        let escaped_staging = fixture.root.join("value.importing");
        std::fs::create_dir_all(&escaped_target).unwrap();
        std::fs::create_dir_all(&escaped_staging).unwrap();
        std::fs::write(escaped_target.join("keep"), b"target").unwrap();
        std::fs::write(escaped_staging.join("keep"), b"staging").unwrap();
        let source_before = snapshot(&electron);
        let target_before = snapshot(&native);

        for db_name in [
            "",
            ".",
            "..",
            "../value",
            "nested/db",
            "nested\\db",
            "/absolute",
            "c:\\absolute",
            "nul\0name",
        ] {
            assert!(
                open_or_import(&native, Some(&electron), db_name).is_err(),
                "expected {db_name:?} to be rejected"
            );
        }

        assert_eq!(
            std::fs::read(escaped_target.join("keep")).unwrap(),
            b"target"
        );
        assert_eq!(
            std::fs::read(escaped_staging.join("keep")).unwrap(),
            b"staging"
        );
        assert_eq!(snapshot(&electron), source_before);
        assert_eq!(snapshot(&native), target_before);
    }

    #[test]
    fn imports_electron_data_once_without_touching_the_source() {
        let fixture = Fixture::new();
        let electron = fixture.root.join("hydralauncher");
        let native = fixture.root.join("hydralauncher-native");
        let electron_db = electron.join("hydra-db");
        let native_db = native.join("hydra-db");
        let electron_local_storage = electron.join("Local Storage").join("leveldb");

        let preferences = json!({
            "language": "pt-BR",
            "downloadsPath": "/fixture/downloads"
        });
        let game = json!({
            "id": "1030300",
            "shop": "steam",
            "objectId": "1030300",
            "title": "Fixture Game",
            "winePrefixPath": "/fixture/wine-prefixes/1030300"
        });
        let download = json!({
            "id": "1030300",
            "shop": "steam",
            "objectId": "1030300",
            "status": "paused",
            "progress": 0.5
        });
        let game_key = crate::sublevel_key(keys::GAMES, &keys::game("steam", "1030300"));
        let download_key = crate::sublevel_key(keys::DOWNLOADS, &keys::game("steam", "1030300"));
        seed_db(
            &electron_db,
            &[
                (b"userPreferences".to_vec(), json_bytes(&preferences)),
                (game_key.into_bytes(), json_bytes(&game)),
                (download_key.into_bytes(), json_bytes(&download)),
            ],
        );

        let lock_sentinel = b"electron-lock-sentinel".to_vec();
        std::fs::write(electron_db.join("LOCK"), &lock_sentinel).unwrap();

        let mut user_details = vec![0u8];
        user_details.extend("Player One".encode_utf16().flat_map(u16::to_le_bytes));
        seed_db(
            &electron_local_storage,
            &[
                (b"_file://\0\x01sidebarWidth".to_vec(), b"\x01420".to_vec()),
                (b"_file://\0\x01userDetails".to_vec(), user_details),
            ],
        );

        let source_before = snapshot(&electron);

        let (db, origin) = open_or_import(&native, Some(&electron), "hydra-db").unwrap();
        assert_eq!(
            origin,
            Origin::Imported {
                from: electron_db.clone(),
                local_storage_entries: 2,
            }
        );
        assert_eq!(
            db.get::<Value>(keys::USER_PREFERENCES),
            Some(preferences.clone())
        );
        assert_eq!(
            db.get_in::<Value>(keys::GAMES, "steam:1030300"),
            Some(game.clone())
        );
        assert_eq!(
            db.get_in::<Value>(keys::DOWNLOADS, "steam:1030300"),
            Some(download.clone())
        );
        assert_eq!(
            db.get_in::<String>(keys::LOCAL_STORAGE, "sidebarWidth")
                .as_deref(),
            Some("420")
        );
        assert_eq!(
            db.get_in::<String>(keys::LOCAL_STORAGE, "userDetails")
                .as_deref(),
            Some("Player One")
        );
        assert_eq!(
            std::fs::read(electron_db.join("LOCK")).unwrap(),
            lock_sentinel
        );
        assert_ne!(
            std::fs::read(native_db.join("LOCK")).ok(),
            Some(lock_sentinel.clone())
        );
        assert_eq!(snapshot(&electron), source_before);

        let native_preferences = json!({
            "language": "en-US",
            "downloadsPath": "/native/downloads"
        });
        let native_game = json!({
            "id": "1030300",
            "shop": "steam",
            "objectId": "1030300",
            "title": "Fixture Game",
            "winePrefixPath": "/native/wine-prefixes/1030300"
        });
        db.put(keys::USER_PREFERENCES, &native_preferences).unwrap();
        db.put_in(keys::GAMES, "steam:1030300", &native_game)
            .unwrap();
        db.put_in(
            keys::GAMES,
            "gog:123",
            &json!({
                "id": "123",
                "shop": "gog",
                "objectId": "123",
                "title": "Native Only"
            }),
        )
        .unwrap();
        drop(db);
        assert_eq!(snapshot(&electron), source_before);

        let (reopened, origin) = open_or_import(&native, Some(&electron), "hydra-db").unwrap();
        assert_eq!(origin, Origin::Existing);
        assert_eq!(
            reopened.get::<Value>(keys::USER_PREFERENCES),
            Some(native_preferences)
        );
        assert_eq!(
            reopened.get_in::<Value>(keys::GAMES, "steam:1030300"),
            Some(native_game)
        );
        assert_eq!(
            reopened.get_in::<Value>(keys::DOWNLOADS, "steam:1030300"),
            Some(download)
        );
        assert_eq!(
            reopened.get_in::<Value>(keys::GAMES, "gog:123").unwrap()["title"].as_str(),
            Some("Native Only")
        );
        assert_eq!(
            reopened
                .get_in::<String>(keys::LOCAL_STORAGE, "sidebarWidth")
                .as_deref(),
            Some("420")
        );
        drop(reopened);
        assert_eq!(snapshot(&electron), source_before);
    }
}
