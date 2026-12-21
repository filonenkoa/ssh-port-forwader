//! Synchronous service management, called outside an async runtime.
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use thiserror::Error;

use crate::paths::AppPaths;

pub mod command;
#[cfg(any(target_os = "linux", test))]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod systemd_unit;

pub use command::{CommandError, CommandRunner, RealCommandRunner};

/// Resolve native tools without invoking them or modifying the user manager.
pub fn current(uid: u32) -> Result<Box<dyn ServiceManager>, ServiceError> {
    crate::platform::user::validate_uid(uid).map_err(|error| ServiceError::Conflict {
        reason: error.to_string(),
    })?;
    let runner = std::sync::Arc::new(RealCommandRunner);
    #[cfg(target_os = "macos")]
    {
        let launchctl = tool("launchctl", &["/bin/launchctl"])?;
        Ok(Box::new(macos::MacService::new(runner, launchctl, uid)))
    }
    #[cfg(target_os = "linux")]
    {
        let systemctl = tool("systemctl", &["/usr/bin/systemctl", "/bin/systemctl"])?;
        let busctl = tool("busctl", &["/usr/bin/busctl", "/bin/busctl"])?;
        Ok(Box::new(linux::SystemdService::new(
            runner, systemctl, busctl,
        )))
    }
}

fn tool(name: &str, candidates: &[&str]) -> Result<PathBuf, ServiceError> {
    let search = std::env::var_os("PATH");
    let paths = candidates.iter().map(PathBuf::from).chain(
        search
            .as_deref()
            .into_iter()
            .flat_map(std::env::split_paths)
            .filter(|path| path.is_absolute())
            .map(|path| path.join(name)),
    );
    for path in paths {
        if crate::platform::ssh::resolve_program(Some(&path), None, None).is_ok() {
            return Ok(path);
        }
    }
    Err(ServiceError::Conflict {
        reason: format!("cannot find executable service tool {name}"),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceState {
    Absent,
    Owned { enabled: bool, running: bool },
    Conflict { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    NotRunning,
    StoppedOwned,
}

impl StopOutcome {
    /// Only a running job verified immediately before a successful stop can
    /// still be releasing the instance lock. A file alone is never evidence.
    fn after_stop(state: ServiceState) -> Self {
        match state {
            ServiceState::Owned { running: true, .. } => Self::StoppedOwned,
            _ => Self::NotRunning,
        }
    }
}

pub trait ServiceManager: Send + Sync {
    fn inspect(&self, paths: &AppPaths) -> Result<ServiceState, ServiceError>;
    fn preflight(&self, paths: &AppPaths) -> Result<(), ServiceError>;
    fn render(&self, paths: &AppPaths, port: u16, ssh: &Path) -> Result<Vec<u8>, ServiceError>;
    /// Shared by the stop operation and the subsequent instance-lock handoff.
    fn stop_budget(&self) -> Duration {
        Duration::from_secs(8)
    }
    fn stop(&self, paths: &AppPaths) -> Result<StopOutcome, ServiceError>;
    fn enable(&self, paths: &AppPaths) -> Result<(), ServiceError>;
    fn start(&self, paths: &AppPaths) -> Result<(), ServiceError>;
    fn disable(&self, paths: &AppPaths) -> Result<(), ServiceError>;
    fn reload(&self) -> Result<(), ServiceError>;
    fn log_hint(&self, paths: &AppPaths) -> String;
}

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error("cannot access {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Command(#[from] CommandError),
    #[error("service conflict: {reason}")]
    Conflict { reason: String },
    #[error("{primary}; additionally: {secondary}")]
    Secondary {
        primary: Box<ServiceError>,
        secondary: Box<ServiceError>,
    },
}
