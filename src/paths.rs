use std::path::{Path, PathBuf};

use thiserror::Error;

pub use crate::platform::paths::{LinuxEnv, ResolvedXdg, ServePaths};
use crate::platform::{paths as platform_paths, user};

pub const APP_NAME: &str = "ssh-port-forwarder";
pub const LAUNCH_AGENT_LABEL: &str = "dev.darkspire.ssh-port-forwarder";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub home: PathBuf,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub config_file: PathBuf,
    pub bin_dir: PathBuf,
    pub installed_binary: PathBuf,
    pub state_dir: PathBuf,
    pub ssh_config_file: PathBuf,
    pub service_file: PathBuf,
    pub log: LogDestination,
    pub xdg: Option<ResolvedXdg>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogDestination {
    File(PathBuf),
    Journald { unit: String },
}

impl AppPaths {
    pub fn for_home(home: &Path) -> Self {
        platform_paths::for_macos(home)
    }

    pub fn for_linux(
        home: &Path,
        env: &LinuxEnv,
        overrides: Option<&ServePaths>,
    ) -> Result<Self, PathError> {
        platform_paths::for_linux(home, env, overrides)
    }

    pub fn discover() -> Result<Self, PathError> {
        Self::discover_for_serve(None)
    }

    pub fn discover_for_serve(overrides: Option<&ServePaths>) -> Result<Self, PathError> {
        let uid = user::effective_uid();
        user::validate_uid(uid)?;

        #[cfg(target_os = "linux")]
        {
            let home = user::account_home(uid)?;
            Self::for_linux(&home, &LinuxEnv::from_env(), overrides)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = overrides;
            let home = dirs::home_dir().ok_or(PathError::NoHomeDirectory)?;
            Ok(Self::for_home(&home))
        }
    }
}

#[derive(Debug, Error)]
pub enum PathError {
    #[error("cannot determine the current user's home directory")]
    NoHomeDirectory,
    #[error(transparent)]
    User(#[from] user::UserError),
    #[error("unsupported path {path:?}: paths must be absolute UTF-8 without control characters")]
    InvalidPath { path: PathBuf },
}

#[cfg(test)]
mod tests {
    use super::{AppPaths, LogDestination};
    use std::path::Path;

    #[test]
    fn paths_match_macos_layout() {
        let p = AppPaths::for_home(Path::new("/Users/test"));

        assert_eq!(
            p.config_file,
            Path::new("/Users/test/Library/Application Support/ssh-port-forwarder/config.json")
        );
        assert_eq!(
            p.installed_binary,
            Path::new(
                "/Users/test/Library/Application Support/ssh-port-forwarder/bin/ssh-port-forwarder"
            )
        );
        assert_eq!(
            p.service_file,
            Path::new("/Users/test/Library/LaunchAgents/dev.darkspire.ssh-port-forwarder.plist")
        );
        assert_eq!(
            p.log,
            LogDestination::File("/Users/test/Library/Logs/ssh-port-forwarder.log".into())
        );
    }
}
