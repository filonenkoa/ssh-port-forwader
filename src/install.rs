//! Synchronous administrative coordinator. Call from a blocking thread.
//! User configuration is never part of an installation snapshot or rollback.
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
use tempfile::TempDir;
use thiserror::Error;

use crate::paths::{APP_NAME, AppPaths, LAUNCH_AGENT_LABEL, LogDestination};
use crate::platform::fs::{self as files, CleanupPlan};
use crate::platform::instance::{
    ControlPaths, InstanceLock, LockError, MaintenanceLock, acquire_after_stop,
};
use crate::platform::service::{ServiceError, ServiceManager, ServiceState, StopOutcome};

#[derive(Debug)]
pub struct InstallReport {
    pub url: String,
    pub log_hint: String,
}

#[derive(Debug)]
pub struct UninstallReport {
    pub config_file: PathBuf,
    pub purged: bool,
    pub retained: Vec<PathBuf>,
    pub log_hint: String,
}

#[derive(Debug, Error)]
pub enum InstallError {
    #[error("cannot access {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Service(#[from] ServiceError),
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Cleanup(#[from] files::CleanupError),
    #[error("{0}")]
    Unsafe(String),
    #[error("managed service stop completed; files were not replaced or deleted: {0}")]
    Stopped(Box<InstallError>),
    #[error("{primary}; previous service files/state restored (user configuration unchanged)")]
    Restored { primary: Box<InstallError> },
    #[error(
        "{primary}; recovery failed: {recovery}; recovery snapshot retained at {directory}. {instructions}"
    )]
    Recovery {
        primary: Box<InstallError>,
        recovery: Box<InstallError>,
        directory: PathBuf,
        instructions: String,
    },
    #[error("{primary}; snapshot cleanup also failed at {directory}: {source}")]
    SnapshotCleanup {
        primary: Box<InstallError>,
        directory: PathBuf,
        source: io::Error,
    },
    #[error(
        "completed recovery steps: {completed:?}; failed step {step}: {source}; subsequent recovery steps were not performed"
    )]
    RecoveryStep {
        completed: Vec<&'static str>,
        step: &'static str,
        source: Box<InstallError>,
    },
}

fn io_at<T>(path: &Path, result: io::Result<T>) -> Result<T, InstallError> {
    result.map_err(|source| InstallError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn no_conflict(state: ServiceState) -> Result<ServiceState, InstallError> {
    match state {
        ServiceState::Conflict { reason } => Err(ServiceError::Conflict { reason }.into()),
        state => Ok(state),
    }
}

/// Validate *all* cleanup roots even for plain uninstall/install, and validate
/// the exact published filenames before any destructive service or file action.
fn validate_paths(
    paths: &AppPaths,
    control: &ControlPaths,
) -> Result<ValidatedPaths, InstallError> {
    let cleanup = CleanupPlan::for_purge(paths, std::slice::from_ref(&control.dir))?;
    let expected_service = if let Some(xdg) = &paths.xdg {
        xdg.config_home
            .join("systemd/user/ssh-port-forwarder.service")
    } else {
        paths
            .home
            .join("Library/LaunchAgents")
            .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
    };
    if paths.bin_dir != paths.data_dir.join("bin")
        || paths.installed_binary != paths.bin_dir.join(APP_NAME)
        || paths.config_file != paths.config_dir.join("config.json")
        || paths.service_file != expected_service
    {
        return Err(InstallError::Unsafe(
            "inconsistent application file paths".into(),
        ));
    }
    let protected = io_at(&control.dir, files::intended_path(&control.dir))?;
    let mut targets = vec![protected.clone()];
    for path in [&paths.bin_dir, &paths.installed_binary, &paths.service_file] {
        let resolved = io_at(path, files::intended_path(path))?;
        if resolved.starts_with(&protected) || protected.starts_with(&resolved) {
            return Err(InstallError::Unsafe(format!(
                "{} intersects permanent control directory {}",
                path.display(),
                control.dir.display()
            )));
        }
        io_at(path, files::validate_owned(path, *path == paths.bin_dir))?;
        targets.push(resolved);
    }
    Ok(ValidatedPaths { cleanup, targets })
}

struct ValidatedPaths {
    cleanup: CleanupPlan,
    targets: Vec<PathBuf>,
}

impl ValidatedPaths {
    fn revalidate(&self, paths: &AppPaths, control: &ControlPaths) -> Result<(), InstallError> {
        self.cleanup.revalidate()?;
        let current = validate_paths(paths, control)?;
        if self.targets != current.targets {
            return Err(InstallError::Unsafe(
                "installation/control paths changed since planning".into(),
            ));
        }
        Ok(())
    }
}

/// An orphan is diagnostic evidence, never an instruction to replay old files.
fn reject_orphans(paths: &AppPaths) -> Result<(), InstallError> {
    let entries = match fs::read_dir(&paths.data_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(InstallError::Io {
                path: paths.data_dir.clone(),
                source,
            });
        }
    };
    let mut orphans = Vec::new();
    for entry in entries {
        let entry = io_at(&paths.data_dir, entry)?;
        if entry.file_name().to_string_lossy().starts_with("recovery-") {
            orphans.push(entry.path());
        }
    }
    if !orphans.is_empty() {
        orphans.sort();
        return Err(InstallError::Unsafe(format!(
            "unresolved recovery snapshots: {}; inspect metadata.json and RECOVERY.txt manually before retrying; no snapshot has been applied",
            orphans
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    Ok(())
}

fn stop_for_handoff(
    paths: &AppPaths,
    service: &dyn ServiceManager,
) -> Result<(StopOutcome, Instant), ServiceError> {
    let deadline = Instant::now() + service.stop_budget();
    Ok((service.stop(paths)?, deadline))
}

pub fn install(
    paths: &AppPaths,
    control: &ControlPaths,
    service: &dyn ServiceManager,
    source: &Path,
    ssh: &Path,
    port: u16,
) -> Result<InstallReport, InstallError> {
    if port == 0 {
        return Err(InstallError::Unsafe("port must be in 1..65535".into()));
    }
    let _maintenance = MaintenanceLock::acquire(control)?;
    let validated = validate_paths(paths, control)?;
    reject_orphans(paths)?;
    crate::platform::ssh::resolve_program(Some(ssh), None, None)
        .map_err(|error| InstallError::Unsafe(error.to_string()))?;
    // Read the source before stopping anything (including reinstall from self).
    let binary = io_at(source, fs::read(source))?;
    let previous = no_conflict(service.inspect(paths)?)?;
    service.preflight(paths)?;
    let unit = service.render(paths, port, ssh)?;
    validated.revalidate(paths, control)?;
    let snapshot = RecoverySnapshot::capture(paths, &previous)?;
    let instructions = snapshot.directory.path().join("RECOVERY.txt");
    if let Err(error) = io_at(
        &instructions,
        files::atomic_write(
            &instructions,
            recovery_instructions(paths, control, &snapshot).as_bytes(),
            0o600,
        ),
    ) {
        return Err(snapshot.discard_error(error));
    }
    let (outcome, deadline) = match stop_for_handoff(paths, service) {
        Ok(stop) => stop,
        Err(error) => return Err(snapshot.discard_error(error.into())),
    };
    let instance = match acquire_after_stop(control, outcome, deadline) {
        Ok(guard) => guard,
        Err(error) => {
            return Err(snapshot.discard_error(InstallError::Stopped(Box::new(error.into()))));
        }
    };
    let mut replacement_started = false;
    let publish = (|| {
        validated.revalidate(paths, control)?;
        for dir in [
            &paths.config_dir,
            &paths.data_dir,
            &paths.state_dir,
            &paths.bin_dir,
        ] {
            io_at(dir, files::ensure_private_dir(dir))?;
        }
        if let LogDestination::File(log) = &paths.log {
            let parent = log.parent().expect("validated log path");
            io_at(parent, files::ensure_shared_parent(parent))?;
        }
        validated.revalidate(paths, control)?;
        // A persist can publish bytes and then fail its parent fsync. Mark the
        // phase before the attempt, but never roll back a preparation failure.
        replacement_started = true;
        io_at(
            &paths.installed_binary,
            files::atomic_write(&paths.installed_binary, &binary, 0o755),
        )?;
        io_at(
            &paths.service_file,
            files::atomic_write(&paths.service_file, &unit, 0o644),
        )?;
        service.reload()?;
        validated.revalidate(paths, control)?;
        match no_conflict(service.inspect(paths)?)? {
            ServiceState::Owned { .. } => {}
            _ => {
                return Err(InstallError::Unsafe(
                    "managed service absent after publication/reload".into(),
                ));
            }
        }
        validated.revalidate(paths, control)?;
        service.enable(paths)?;
        Ok(())
    })();
    drop(instance);
    if !replacement_started {
        return Err(snapshot.discard_error(InstallError::Stopped(Box::new(
            publish.expect_err("preparation did not reach binary publication"),
        ))));
    }
    let result = publish.and_then(|()| service.start(paths).map_err(Into::into));
    match result {
        Ok(()) => {
            snapshot.discard()?;
            Ok(InstallReport {
                url: format!("http://127.0.0.1:{port}"),
                log_hint: service.log_hint(paths),
            })
        }
        Err(primary) => match recover(paths, control, service, &snapshot, &validated) {
            Ok(()) => Err(snapshot.discard_error(InstallError::Restored {
                primary: Box::new(primary),
            })),
            Err(recovery) => {
                let instructions = format!(
                    "Manual recovery instructions: cat {}. No automatic replay is permitted.",
                    quote(&snapshot.directory.path().join("RECOVERY.txt"))
                );
                let directory = snapshot.directory.keep();
                Err(InstallError::Recovery {
                    primary: Box::new(primary),
                    recovery: Box::new(recovery),
                    directory,
                    instructions,
                })
            }
        },
    }
}

fn recover(
    paths: &AppPaths,
    control: &ControlPaths,
    service: &dyn ServiceManager,
    snapshot: &RecoverySnapshot,
    validated: &ValidatedPaths,
) -> Result<(), InstallError> {
    let mut completed = Vec::new();
    // Backend stop rechecks ownership. Failure here must not touch any files.
    let (outcome, deadline) = recovery_step(
        &mut completed,
        "stop owned managed service",
        stop_for_handoff(paths, service).map_err(Into::into),
    )?;
    let instance = recovery_step(
        &mut completed,
        "acquire exclusive instance lock",
        acquire_after_stop(control, outcome, deadline).map_err(Into::into),
    )?;
    recovery_step(
        &mut completed,
        "validate recovery paths",
        validated.revalidate(paths, control),
    )?;
    // Remove any enablement created by this attempt while the unit still exists.
    // This also handles a partially successful enable command.
    recovery_step(
        &mut completed,
        "disable attempted installation",
        service.disable(paths).map_err(Into::into),
    )?;
    recovery_step(
        &mut completed,
        "revalidate after disable",
        validated.revalidate(paths, control),
    )?;
    recovery_step(
        &mut completed,
        "restore binary/service files (may be partial on failure)",
        snapshot.restore_files(&instance),
    )?;
    recovery_step(
        &mut completed,
        "reload previous service files",
        service.reload().map_err(Into::into),
    )?;
    recovery_step(
        &mut completed,
        "revalidate after recovery reload",
        validated.revalidate(paths, control),
    )?;
    if snapshot.enabled {
        recovery_step(
            &mut completed,
            "restore enabled flag",
            service.enable(paths).map_err(Into::into),
        )?;
    }
    drop(instance);
    completed.push("release instance lock");
    if snapshot.running {
        recovery_step(
            &mut completed,
            "restart previous service",
            service.start(paths).map_err(Into::into),
        )?;
    }
    Ok(())
}

fn recovery_step<T>(
    completed: &mut Vec<&'static str>,
    step: &'static str,
    result: Result<T, InstallError>,
) -> Result<T, InstallError> {
    match result {
        Ok(value) => {
            completed.push(step);
            Ok(value)
        }
        Err(source) => Err(InstallError::RecoveryStep {
            completed: completed.clone(),
            step,
            source: Box::new(source),
        }),
    }
}

pub fn uninstall(
    paths: &AppPaths,
    control: &ControlPaths,
    service: &dyn ServiceManager,
    purge: bool,
) -> Result<UninstallReport, InstallError> {
    let _maintenance = MaintenanceLock::acquire(control)?;
    let validated = validate_paths(paths, control)?;
    reject_orphans(paths)?;
    no_conflict(service.inspect(paths)?)?;
    service.preflight(paths)?;
    let (outcome, deadline) = stop_for_handoff(paths, service)?;
    let _instance = acquire_after_stop(control, outcome, deadline)
        .map_err(|error| InstallError::Stopped(Box::new(error.into())))?;
    validated.revalidate(paths, control)?;
    service.disable(paths)?;
    validated.revalidate(paths, control)?;
    io_at(
        &paths.service_file,
        files::remove_if_exists(&paths.service_file),
    )?;
    service.reload()?;
    validated.revalidate(paths, control)?;
    io_at(
        &paths.installed_binary,
        files::remove_if_exists(&paths.installed_binary),
    )?;
    match fs::remove_dir(&paths.bin_dir) {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) => {}
        Err(source) => {
            return Err(InstallError::Io {
                path: paths.bin_dir.clone(),
                source,
            });
        }
    }
    if purge {
        validated.cleanup.execute()?;
    }
    let mut retained = vec![control.dir.clone()];
    if !purge {
        for root in [&paths.config_dir, &paths.data_dir, &paths.state_dir] {
            if !retained.contains(root) {
                retained.push(root.clone());
            }
        }
        if let LogDestination::File(log) = &paths.log {
            retained.push(log.clone());
        }
    }
    let log_hint = match &paths.log {
        LogDestination::Journald { .. } => format!(
            "{} (journald logs and permanent control locks are retained)",
            service.log_hint(paths)
        ),
        _ => service.log_hint(paths),
    };
    Ok(UninstallReport {
        config_file: paths.config_file.clone(),
        purged: purge,
        retained,
        log_hint,
    })
}

#[derive(Serialize)]
struct SavedFile {
    path: PathBuf,
    backup: &'static str,
    absent: bool,
    mode: Option<u32>,
    #[serde(skip)]
    bytes: Option<Vec<u8>>,
}

impl SavedFile {
    fn capture(path: &Path, backup: &'static str) -> Result<Self, InstallError> {
        let metadata = io_at(path, files::validate_owned(path, false))?;
        let (mode, bytes) = if let Some(metadata) = metadata {
            let mut file = io_at(
                path,
                OpenOptions::new()
                    .read(true)
                    .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                    .open(path),
            )?;
            let opened = io_at(path, file.metadata())?;
            if opened.ino() != metadata.ino() || opened.dev() != metadata.dev() {
                return Err(InstallError::Unsafe(format!(
                    "{} changed during snapshot",
                    path.display()
                )));
            }
            let mut bytes = Vec::new();
            io_at(path, file.read_to_end(&mut bytes))?;
            (Some(metadata.mode() & 0o7777), Some(bytes))
        } else {
            (None, None)
        };
        Ok(Self {
            path: path.to_path_buf(),
            backup,
            absent: bytes.is_none(),
            mode,
            bytes,
        })
    }
    fn restore(&self, _guard: &InstanceLock) -> Result<(), InstallError> {
        match (&self.bytes, self.mode) {
            (Some(bytes), Some(mode)) => {
                io_at(&self.path, files::atomic_write(&self.path, bytes, mode))
            }
            _ => io_at(&self.path, files::remove_if_exists(&self.path)),
        }
    }
}

struct RecoverySnapshot {
    directory: TempDir,
    files: [SavedFile; 2],
    enabled: bool,
    running: bool,
}

impl RecoverySnapshot {
    fn capture(paths: &AppPaths, previous: &ServiceState) -> Result<Self, InstallError> {
        // Capture both before creating a temporary snapshot, so unsafe old
        // files cannot leave behind a misleading, incomplete recovery record.
        let saved = [
            SavedFile::capture(&paths.installed_binary, "binary")?,
            SavedFile::capture(&paths.service_file, "service")?,
        ];
        io_at(&paths.data_dir, files::ensure_private_dir(&paths.data_dir))?;
        // Keep the snapshot reachable even if a shared-parent symlink is later
        // retargeted. It is diagnostic evidence, not part of the publish target.
        let recovery_root = io_at(&paths.data_dir, fs::canonicalize(&paths.data_dir))?;
        let directory = io_at(
            &paths.data_dir,
            tempfile::Builder::new()
                .prefix("recovery-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(&recovery_root),
        )?;
        let (enabled, running) = match previous {
            ServiceState::Owned { enabled, running } => (*enabled, *running),
            _ => (false, false),
        };
        let snapshot = Self {
            directory,
            files: saved,
            enabled,
            running,
        };
        let persist = (|| {
            for file in &snapshot.files {
                if let Some(bytes) = &file.bytes {
                    let path = snapshot.directory.path().join(file.backup);
                    io_at(&path, files::atomic_write(&path, bytes, 0o600))?;
                }
            }
            #[derive(Serialize)]
            struct Metadata<'a> {
                files: &'a [SavedFile],
                enabled: bool,
                running: bool,
            }
            let metadata = serde_json::to_vec_pretty(&Metadata {
                files: &snapshot.files,
                enabled,
                running,
            })
            .map_err(|error| InstallError::Unsafe(error.to_string()))?;
            let path = snapshot.directory.path().join("metadata.json");
            io_at(&path, files::atomic_write(&path, &metadata, 0o600))?;
            Ok(())
        })();
        if let Err(error) = persist {
            return Err(snapshot.discard_error(error));
        }
        Ok(snapshot)
    }

    fn restore_files(&self, guard: &InstanceLock) -> Result<(), InstallError> {
        // Validate both targets before the first restore, including absent files.
        for file in &self.files {
            io_at(&file.path, files::validate_owned(&file.path, false))?;
        }
        for file in &self.files {
            file.restore(guard)?;
        }
        Ok(())
    }
    fn discard(self) -> Result<(), InstallError> {
        let path = self.directory.path().to_path_buf();
        io_at(&path, self.directory.close())
    }
    fn discard_error(self, primary: InstallError) -> InstallError {
        let directory = self.directory.path().to_path_buf();
        match self.directory.close() {
            Ok(()) => primary,
            Err(source) => InstallError::SnapshotCleanup {
                primary: Box::new(primary),
                directory,
                source,
            },
        }
    }
}

fn recovery_instructions(
    paths: &AppPaths,
    control: &ControlPaths,
    snapshot: &RecoverySnapshot,
) -> String {
    let directory = snapshot.directory.path();
    let mut text = format!(
        "MANUAL DIAGNOSIS ONLY; never replay an orphan snapshot automatically.\nInspect: cat {}\nConfirm these are still the owned installation paths and identify the failure.\nHold an exclusive flock on {} throughout maintenance.\nStop ONLY the owned managed service; refuse conflicts/bus/stop errors:\n",
        quote(&directory.join("metadata.json")),
        quote(&control.maintenance)
    );
    let linux = paths.xdg.is_some();
    let target = format!(
        "gui/{}/{LAUNCH_AGENT_LABEL}",
        crate::platform::user::effective_uid()
    );
    text.push_str(&if linux {
        "systemctl --user stop ssh-port-forwarder.service\n".into()
    } else {
        format!("launchctl bootout '{target}'\n")
    });
    text.push_str(&format!("Then acquire an exclusive flock on {}; if busy, STOP: do not kill a foreground instance or restore/delete files. Never unlink either lock.\nWhile holding BOTH locks, disable the attempted installation (Linux: systemctl --user disable ssh-port-forwarder.service), then revalidate all paths before these file operations:\n", quote(&control.instance)));
    for file in &snapshot.files {
        if let Some(mode) = file.mode {
            text.push_str(&format!(
                "install -m {mode:o} {} {}\n",
                quote(&directory.join(file.backup)),
                quote(&file.path)
            ));
        } else {
            text.push_str(&format!(
                "rm -f -- {} # absent before this attempt\n",
                quote(&file.path)
            ));
        }
    }
    if linux {
        text.push_str("systemctl --user daemon-reload\n");
        if snapshot.enabled {
            text.push_str("systemctl --user enable ssh-port-forwarder.service\n");
        }
    }
    text.push_str("Release instance lock only after files/reload/enablement succeed; keep maintenance lock.\n");
    if snapshot.running {
        text.push_str(&if linux {
            "systemctl --user start ssh-port-forwarder.service\n".into()
        } else {
            format!(
                "launchctl bootstrap 'gui/{}' {}\nlaunchctl kickstart -k '{target}'\n",
                crate::platform::user::effective_uid(),
                quote(&paths.service_file)
            )
        });
    }
    text.push_str("Only after confirming recovery, remove this snapshot directory manually and release maintenance lock. Never restore config.json, SSH keys, or user SSH config. Do not change manager environment or linger.\n");
    text
}

fn quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}
