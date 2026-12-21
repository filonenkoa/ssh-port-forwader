use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::model::Tunnel;
use crate::paths::AppPaths;
use crate::platform::fs::{ensure_private_dir, publish, sync_parent};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppConfig {
    pub version: u32,
    #[serde(default)]
    pub tunnels: Vec<Tunnel>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            tunnels: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: AppConfig,
    pub warning: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn new_with_paths(paths: &AppPaths) -> Self {
        Self::new(paths.config_file.clone())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<LoadedConfig, StoreError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(LoadedConfig {
                    config: AppConfig::default(),
                    warning: None,
                });
            }
            Err(error) => {
                return Err(StoreError::Io {
                    path: self.path.clone(),
                    source: error,
                });
            }
        };

        let mut config = match serde_json::from_slice::<AppConfig>(&bytes) {
            Ok(config) if config.version == SCHEMA_VERSION => config,
            Ok(config) => {
                return self.recover(format!(
                    "Неподдерживаемая версия конфигурации {}.",
                    config.version
                ));
            }
            Err(error) => {
                return self.recover(format!("Файл конфигурации повреждён ({error})."));
            }
        };

        // Reserve even the IDs later in the file. The first occurrence keeps
        // its settings; repairs are persisted only by the next real edit.
        let mut reserved: HashSet<_> = config.tunnels.iter().map(|row| row.id).collect();
        let duplicates = config.tunnels.len() - reserved.len();
        let warning = (duplicates > 0).then(|| {
            let mut seen = HashSet::new();
            for row in &mut config.tunnels {
                if !seen.insert(row.id) {
                    loop {
                        row.id = uuid::Uuid::new_v4();
                        if reserved.insert(row.id) {
                            break;
                        }
                    }
                    row.enabled = false;
                }
            }
            format!("При запуске обнаружены повторяющиеся UUID. Повторные записи ({duplicates}) выключены и получили новые UUID. Проверьте их перед включением. Исправления записываются при следующем сохранении.")
        });
        Ok(LoadedConfig { config, warning })
    }

    pub fn save(&self, config: &AppConfig) -> Result<(), StoreError> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        ensure_private_dir(parent).map_err(|source| StoreError::Io {
            path: parent.to_path_buf(),
            source,
        })?;

        let json = serde_json::to_vec_pretty(config)?;
        let parent = publish(&self.path, &json, 0o600).map_err(|source| StoreError::Persist {
            path: self.path.clone(),
            source,
        })?;
        sync_parent(parent).map_err(|source| {
            // Never call load here: recovery would rename a file while we
            // are trying to establish what was actually published.
            match fs::read(&self.path) {
                Ok(bytes) if bytes == json => StoreError::Durability(source),
                Ok(_) => StoreError::Unverified(format!(
                    "содержимое файла отличается; ошибка синхронизации: {source}"
                )),
                Err(read) => StoreError::Unverified(format!(
                    "ошибка чтения: {read}; ошибка синхронизации: {source}"
                )),
            }
        })
    }

    fn recover(&self, reason: String) -> Result<LoadedConfig, StoreError> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        ensure_private_dir(parent).map_err(|source| StoreError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        // Keep rename-only recovery and exact backup bytes, but make even a
        // manually created corrupt file private. Never chmod through a symlink.
        let original = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&self.path)
            .map_err(|source| StoreError::Io {
                path: self.path.clone(),
                source,
            })?;
        original
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|source| StoreError::Io {
                path: self.path.clone(),
                source,
            })?;
        let backup = self.backup_path();
        fs::rename(&self.path, &backup).map_err(|source| StoreError::Io {
            path: self.path.clone(),
            source,
        })?;

        let warning = format!(
            "{reason} Исходный файл сохранён как {}. \
             Загружена пустая конфигурация. Новый файл появится после сохранения. \
             Проверьте настройки пробросов.",
            backup.display()
        );

        Ok(LoadedConfig {
            config: AppConfig::default(),
            warning: Some(warning),
        })
    }

    fn backup_path(&self) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or_default();
        let name = self
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();

        let mut candidate = self.path.with_file_name(format!("{name}.corrupt-{stamp}"));
        let mut suffix = 2;
        while candidate.exists() {
            candidate = self
                .path
                .with_file_name(format!("{name}.corrupt-{stamp}-{suffix}"));
            suffix += 1;
        }
        candidate
    }
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("cannot access {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot serialize configuration: {0}")]
    Json(#[from] serde_json::Error),
    #[error("cannot persist {path}: {source}")]
    Persist {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(
        "Изменения сохранены, но синхронизация каталога не удалась. При сбое системы данные могут быть потеряны: {0}"
    )]
    Durability(#[source] io::Error),
    #[error(
        "После публикации не удалось подтвердить содержимое файла ({0}). Изменения заблокированы. Проверьте конфигурацию и перезапустите сервис."
    )]
    Unverified(String),
}

#[cfg(test)]
mod tests {
    use super::{AppConfig, ConfigStore};
    use crate::model::Tunnel;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use uuid::Uuid;

    fn tunnel(name: &str, port: u16) -> Tunnel {
        Tunnel {
            id: Uuid::new_v4(),
            name: name.to_string(),
            enabled: true,
            ssh_host: "demo".to_string(),
            ssh_user: None,
            ssh_port: None,
            identity_file: None,
            local_bind: "127.0.0.1".to_string(),
            local_port: port,
            remote_host: "127.0.0.1".to_string(),
            remote_port: port,
        }
    }

    #[test]
    fn missing_file_is_empty_config_without_warning() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        let store = ConfigStore::new(path.clone());

        let loaded = store.load().expect("load");

        assert_eq!(loaded.config, AppConfig::default());
        assert!(loaded.warning.is_none());
        assert!(!path.exists());
    }

    #[test]
    fn saves_and_loads_tunnels_in_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ConfigStore::new(dir.path().join("config.json"));
        let first = tunnel("first", 5901);
        let second = tunnel("second", 8080);
        let config = AppConfig {
            version: 1,
            tunnels: vec![first.clone(), second.clone()],
        };

        store.save(&config).expect("save");
        let loaded = store.load().expect("load");

        assert_eq!(loaded.config.tunnels, vec![first, second]);
        assert!(loaded.warning.is_none());
    }

    #[test]
    fn saves_private_file_and_directory_permissions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("app/config.json");
        let store = ConfigStore::new(path.clone());

        store.save(&AppConfig::default()).expect("save");

        let file_mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        let dir_mode = fs::metadata(path.parent().expect("parent"))
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
    }

    #[test]
    fn save_rejects_symlink_app_root_without_touching_destination() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let other = temp.path().join("other");
        fs::create_dir(&other).unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o750)).unwrap();
        let root = temp.path().join("app");
        symlink(&other, &root).unwrap();
        let store = ConfigStore::new(root.join("config.json"));
        assert!(store.save(&AppConfig::default()).is_err());
        assert_eq!(
            fs::metadata(&other).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
    }

    #[test]
    fn recovery_rejects_symlink_app_root_without_renaming_external_file() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let other = temp.path().join("other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("config.json"), b"invalid").unwrap();
        let root = temp.path().join("app");
        symlink(&other, &root).unwrap();
        assert!(ConfigStore::new(root.join("config.json")).load().is_err());
        assert_eq!(fs::read(other.join("config.json")).unwrap(), b"invalid");
        assert_eq!(fs::read_dir(&other).unwrap().count(), 1);
    }

    #[test]
    fn recovers_from_corrupt_json_and_preserves_backup() {
        let original = b"{ not valid json";
        let error = serde_json::from_slice::<AppConfig>(original).unwrap_err();
        assert_recovery(original, &format!("Файл конфигурации повреждён ({error})"));
    }

    #[test]
    fn recovers_from_unsupported_version() {
        assert_recovery(
            br#"{"version":2,"tunnels":[]}"#,
            "Неподдерживаемая версия конфигурации 2",
        );
    }

    fn assert_recovery(original: &[u8], reason: &str) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        fs::write(&path, original).expect("write config");
        let store = ConfigStore::new(path.clone());

        let loaded = store.load().expect("load");

        assert_eq!(loaded.config, AppConfig::default());
        assert!(!path.exists());
        let backup = fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("config.json.corrupt-")
            })
            .expect("backup file")
            .path();
        assert_eq!(fs::read(&backup).expect("read backup"), original);
        assert_eq!(
            fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let warning = loaded.warning.expect("recovery warning");
        assert!(warning.contains(reason), "{warning}");
        assert!(
            warning.contains(backup.to_string_lossy().as_ref()),
            "{warning}"
        );
        assert!(!warning.contains("Создан новый файл"), "{warning}");
        assert!(
            warning.contains("Загружена пустая конфигурация. Новый файл появится после сохранения"),
            "{warning}"
        );

        store.save(&loaded.config).expect("save after recovery");
        assert!(path.is_file());
        assert_eq!(fs::read(&backup).expect("read backup after save"), original);
    }

    #[test]
    fn leaves_no_temporary_files_after_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ConfigStore::new(dir.path().join("config.json"));

        store.save(&AppConfig::default()).expect("save");

        let names: Vec<String> = fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["config.json"]);
    }
}
