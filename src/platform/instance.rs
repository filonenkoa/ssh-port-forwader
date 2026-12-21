use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use nix::fcntl::{Flock, FlockArg, OFlag, openat};
use nix::sys::stat::Mode;
use thiserror::Error;

use super::{fs::ensure_private_dir, service::StopOutcome, user};

/// Permanent per-account coordination paths, independent of shell/XDG settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlPaths {
    pub dir: PathBuf,
    pub instance: PathBuf,
    pub maintenance: PathBuf,
}

impl ControlPaths {
    pub fn discover() -> Result<Self, LockError> {
        let uid = user::effective_uid();
        user::validate_uid(uid)?;
        Ok(Self::for_account_home(&user::account_home(uid)?))
    }

    pub fn for_account_home(home: &Path) -> Self {
        #[cfg(target_os = "macos")]
        let dir = home.join("Library/Application Support/ssh-port-forwarder-control");
        #[cfg(not(target_os = "macos"))]
        let dir = home.join(".local/state/ssh-port-forwarder-control");
        Self {
            instance: dir.join("instance.lock"),
            maintenance: dir.join("maintenance.lock"),
            dir,
        }
    }
}

#[derive(Debug, Error)]
pub enum LockError {
    #[error(transparent)]
    Account(#[from] user::UserError),
    #[error(
        "Блокировка {path} занята. Остановите другой экземпляр приложения или дождитесь завершения административной команды; не удаляйте lock-файл."
    )]
    Busy { path: PathBuf },
    #[error(
        "Не удалось безопасно получить блокировку {path}: {source}. Проверьте владельца, права и поддержку flock в постоянном control-каталоге; не удаляйте lock-файлы."
    )]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Releases only the kernel lock on drop; the permanent inode is never removed.
#[derive(Debug)]
pub struct InstanceLock {
    _lock: Flock<File>,
}

impl InstanceLock {
    pub fn acquire(paths: &ControlPaths) -> Result<Self, LockError> {
        Ok(Self {
            _lock: acquire(paths, &paths.instance)?,
        })
    }
}

/// Called under the maintenance lock. Even a slow stop gets one nonblocking
/// attempt; only a confirmed managed shutdown justifies waiting for release.
pub(crate) fn acquire_after_stop(
    control: &ControlPaths,
    outcome: StopOutcome,
    deadline: Instant,
) -> Result<InstanceLock, LockError> {
    loop {
        let busy = match InstanceLock::acquire(control) {
            Err(error @ LockError::Busy { .. }) if outcome == StopOutcome::StoppedOwned => error,
            result => return result,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(busy);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
        if Instant::now() >= deadline {
            return Err(busy);
        }
    }
}

#[derive(Debug)]
pub struct MaintenanceLock {
    _lock: Flock<File>,
}

impl MaintenanceLock {
    pub fn acquire(paths: &ControlPaths) -> Result<Self, LockError> {
        Ok(Self {
            _lock: acquire(paths, &paths.maintenance)?,
        })
    }
}

fn acquire(paths: &ControlPaths, path: &Path) -> Result<Flock<File>, LockError> {
    let error = |source| LockError::Io {
        path: path.to_path_buf(),
        source,
    };
    validate_paths(paths).map_err(error)?;
    ensure_private_dir(&paths.dir).map_err(error)?;
    // Anchor creation to a checked directory descriptor, not mutable ancestry.
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
        .open(&paths.dir)
        .map_err(error)?;
    validate_directory(&directory.metadata().map_err(error)?).map_err(error)?;
    // Reject special files before opening them; O_NONBLOCK also prevents a
    // substituted FIFO from hanging acquisition between this check and openat.
    match fs::symlink_metadata(path) {
        Ok(metadata) => validate_file(&metadata, user::effective_uid()).map_err(error)?,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {}
        Err(source) => return Err(error(source)),
    }
    let fd = openat(
        &directory,
        path.file_name().expect("validated lock filename"),
        OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::S_IRUSR | Mode::S_IWUSR,
    )
    .map_err(|source| error(source.into()))?;
    let file = File::from(fd);
    verify_namespace(paths, path, &directory, &file).map_err(error)?;
    let lock = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, source)| {
        if source == nix::errno::Errno::EWOULDBLOCK {
            LockError::Busy {
                path: path.to_path_buf(),
            }
        } else {
            error(source.into())
        }
    })?;
    // A lock on an unlinked/replaced inode cannot establish per-user exclusion.
    verify_namespace(paths, path, &directory, &lock).map_err(error)?;
    Ok(lock)
}

fn unsafe_path(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

fn validate_paths(paths: &ControlPaths) -> io::Result<()> {
    if !paths.dir.is_absolute()
        || paths
            .dir
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        || paths.instance != paths.dir.join("instance.lock")
        || paths.maintenance != paths.dir.join("maintenance.lock")
    {
        return Err(unsafe_path(
            "expected absolute control directory and its permanent lock filenames",
        ));
    }
    Ok(())
}

fn validate_directory(metadata: &Metadata) -> io::Result<()> {
    if !metadata.is_dir()
        || metadata.uid() != user::effective_uid()
        || metadata.mode() & 0o7777 != 0o700
    {
        return Err(unsafe_path(
            "control directory must be owned by the effective UID with mode 0700",
        ));
    }
    Ok(())
}

fn validate_file(metadata: &Metadata, uid: u32) -> io::Result<()> {
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.mode() & 0o7777 != 0o600
        || metadata.nlink() != 1
    {
        return Err(unsafe_path(
            "lock must be a singly linked regular file owned by the effective UID with mode 0600",
        ));
    }
    Ok(())
}

fn same_inode(first: &Metadata, second: &Metadata) -> bool {
    first.dev() == second.dev() && first.ino() == second.ino()
}

fn verify_namespace(
    paths: &ControlPaths,
    path: &Path,
    directory: &File,
    file: &File,
) -> io::Result<()> {
    let opened_file = file.metadata()?;
    let named_file = fs::symlink_metadata(path)?;
    validate_file(&opened_file, user::effective_uid())?;
    validate_file(&named_file, user::effective_uid())?;
    let opened_dir = directory.metadata()?;
    let named_dir = fs::symlink_metadata(&paths.dir)?;
    validate_directory(&opened_dir)?;
    validate_directory(&named_dir)?;
    if !same_inode(&opened_file, &named_file) || !same_inode(&opened_dir, &named_dir) {
        return Err(unsafe_path(
            "permanent control path changed during lock acquisition",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn foreign_owner_rejected_even_with_safe_mode_and_type() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lock");
        fs::write(&path, b"").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let metadata = fs::metadata(path).unwrap();
        assert!(validate_file(&metadata, metadata.uid()).is_ok());
        assert!(validate_file(&metadata, metadata.uid().wrapping_add(1)).is_err());
    }

    #[test]
    fn namespace_rejects_replaced_lock_inode() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ControlPaths::for_account_home(temp.path());
        let lock = InstanceLock::acquire(&paths).unwrap();
        let directory = File::open(&paths.dir).unwrap();
        let replacement = paths.dir.join("replacement");
        fs::write(&replacement, b"").unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o600)).unwrap();
        fs::rename(&paths.instance, paths.dir.join("old-inode")).unwrap();
        fs::rename(&replacement, &paths.instance).unwrap();
        assert!(verify_namespace(&paths, &paths.instance, &directory, &lock._lock).is_err());
    }

    #[test]
    fn namespace_rejects_replaced_directory_even_when_lock_inode_matches() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ControlPaths::for_account_home(temp.path());
        let lock = InstanceLock::acquire(&paths).unwrap();
        let directory = File::open(&paths.dir).unwrap();
        let moved = paths.dir.with_file_name("moved");
        fs::rename(&paths.dir, &moved).unwrap();
        ensure_private_dir(&paths.dir).unwrap();
        fs::rename(moved.join("instance.lock"), &paths.instance).unwrap();
        assert!(verify_namespace(&paths, &paths.instance, &directory, &lock._lock).is_err());
    }

    #[test]
    fn discover_uses_effective_account_without_creating_control_paths() {
        let uid = user::effective_uid();
        if uid == 0 {
            assert!(matches!(
                ControlPaths::discover(),
                Err(LockError::Account(user::UserError::RootNotAllowed))
            ));
        } else {
            // Read-only account lookup/path resolution; never open the real control directory.
            let expected = ControlPaths::for_account_home(&user::account_home(uid).unwrap());
            assert_eq!(ControlPaths::discover().unwrap(), expected);
        }
    }
}
