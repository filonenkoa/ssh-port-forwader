use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use tempfile::NamedTempFile;
use thiserror::Error;

use crate::paths::{APP_NAME, AppPaths, LogDestination};
use crate::platform::user;

/// Only for application-owned directories, never for shared parents.
pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        ensure_shared_parent(parent)?;
    }
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    // Pin the checked directory before chmod, rather than following a path that
    // could have been replaced with a symlink since creation.
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(path)?;
    if directory.metadata()?.uid() != user::effective_uid() {
        return Err(unsafe_path("application directory belongs to another user"));
    }
    directory.set_permissions(fs::Permissions::from_mode(0o700))
}

/// Creates missing shared ancestors without changing existing permissions.
pub fn ensure_shared_parent(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    if !fs::metadata(path)?.is_dir() {
        return Err(unsafe_path("shared parent is not a directory"));
    }
    Ok(())
}

/// Publishes a synchronized, randomly named sibling with its final mode set.
/// The caller is responsible for preparing private application directories.
pub fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    sync_parent(publish(path, bytes, mode)?)
}

/// Returns the directory still needing sync. Once this succeeds, the new
/// contents are visible even if that final durability step fails.
pub(crate) fn publish<'a>(path: &'a Path, bytes: &[u8], mode: u32) -> io::Result<&'a Path> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    ensure_shared_parent(parent)?;
    // NamedTempFile starts private (0600). Keep it private while writing, then
    // apply the final mode: an unprivileged write can clear set-ID bits.
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.flush()?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(parent)
}

/// Installs into an application-owned binary directory. Callers must prepare
/// their own app roots before this call; only the immediate parent is made private.
pub fn install_binary(source: &Path, destination: &Path) -> io::Result<()> {
    let bytes = fs::read(source)?;
    let parent = destination
        .parent()
        .ok_or_else(|| unsafe_path("binary has no parent"))?;
    ensure_private_dir(parent)?;
    atomic_write(destination, &bytes, 0o755)
}

pub fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
pub(crate) mod sync_fixture {
    use super::*;
    use std::{
        collections::HashMap,
        sync::{LazyLock, Mutex},
    };

    type SyncHook = Box<dyn FnOnce() -> io::Result<()> + Send>;
    pub(crate) static ON_SYNC: LazyLock<Mutex<HashMap<PathBuf, SyncHook>>> =
        LazyLock::new(Mutex::default);
}

pub(crate) fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    {
        let hook = sync_fixture::ON_SYNC.lock().unwrap().remove(path);
        if let Some(hook) = hook {
            return hook();
        }
    }
    match File::open(path)?.sync_all() {
        // Some filesystems do not implement directory fsync.
        Err(error)
            if error.kind() == io::ErrorKind::Unsupported
                || error.raw_os_error() == Some(nix::libc::EINVAL) =>
        {
            Ok(())
        }
        result => result,
    }
}

fn unsafe_path(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

pub(crate) fn validate_owned(path: &Path, directory: bool) -> io::Result<Option<Metadata>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if metadata.uid() != user::effective_uid()
        || metadata.file_type().is_symlink()
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
    {
        return Err(unsafe_path(
            "expected an owned, non-symlink application path",
        ));
    }
    Ok(Some(metadata))
}

/// Resolves shared-parent symlinks, including the intended suffix of absent roots.
/// Does not create anything and rejects dangling symlinks and non-directory ancestry.
pub(crate) fn intended_path(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(unsafe_path(
            "expected an absolute path without parent traversal",
        ));
    }
    match fs::symlink_metadata(path) {
        Ok(_) => fs::canonicalize(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or_else(|| unsafe_path("missing root"))?;
            let resolved = intended_path(parent)?;
            if fs::symlink_metadata(parent).is_ok() && !fs::metadata(parent)?.is_dir() {
                return Err(unsafe_path("ancestor is not a directory"));
            }
            Ok(resolved.join(
                path.file_name()
                    .ok_or_else(|| unsafe_path("missing filename"))?,
            ))
        }
        Err(error) => Err(error),
    }
}

#[derive(Debug, Error)]
#[error("cannot safely clean up {path}: {source}")]
pub struct CleanupError {
    pub path: PathBuf,
    #[source]
    pub source: io::Error,
}

fn cleanup_error(path: &Path, source: io::Error) -> CleanupError {
    CleanupError {
        path: path.to_path_buf(),
        source,
    }
}

#[derive(Debug)]
pub struct CleanupPlan {
    pub dirs: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    paths: AppPaths,
    protected_roots: Vec<PathBuf>,
    resolved: Vec<PathBuf>,
}

impl CleanupPlan {
    pub fn for_purge(paths: &AppPaths, protected_roots: &[PathBuf]) -> Result<Self, CleanupError> {
        let mut shared = vec![
            paths.home.clone(),
            paths.home.join("Library"),
            paths.home.join("Library/Application Support"),
            paths.home.join("Library/Logs"),
            paths.home.join("Library/LaunchAgents"),
        ];
        if let Some(xdg) = &paths.xdg {
            shared.extend([
                xdg.config_home.clone(),
                xdg.data_home.clone(),
                xdg.state_home.clone(),
                xdg.config_home.join("systemd"),
                xdg.config_home.join("systemd/user"),
            ]);
        }
        let resolve = |path: &Path| intended_path(path).map_err(|error| cleanup_error(path, error));
        let shared = shared
            .iter()
            .map(|p| resolve(p))
            .collect::<Result<Vec<_>, _>>()?;
        let protected = protected_roots
            .iter()
            .map(|p| resolve(p))
            .collect::<Result<Vec<_>, _>>()?;
        let mut entries: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut resolved = Vec::new();
        for root in [&paths.config_dir, &paths.data_dir, &paths.state_dir] {
            if root.file_name().is_none_or(|name| name != APP_NAME) {
                return Err(cleanup_error(
                    root,
                    unsafe_path("root lacks the application suffix"),
                ));
            }
            validate_owned(root, true).map_err(|error| cleanup_error(root, error))?;
            let canonical = resolve(root)?;
            if shared.iter().any(|p| p.starts_with(&canonical))
                || protected
                    .iter()
                    .any(|p| p.starts_with(&canonical) || canonical.starts_with(p))
            {
                return Err(cleanup_error(
                    root,
                    unsafe_path("root intersects a protected or shared path"),
                ));
            }
            resolved.push(canonical.clone());
            // Keep original order, but remove both duplicates and nested roots.
            if !entries
                .iter()
                .any(|(_, existing)| canonical.starts_with(existing))
            {
                entries.retain(|(_, existing)| !existing.starts_with(&canonical));
                entries.push((root.clone(), canonical));
            }
        }
        let mut files = Vec::new();
        if let LogDestination::File(log) = &paths.log {
            if *log
                != paths
                    .home
                    .join("Library/Logs")
                    .join(format!("{APP_NAME}.log"))
            {
                return Err(cleanup_error(
                    log,
                    unsafe_path("unexpected application log path"),
                ));
            }
            validate_owned(log, false).map_err(|error| cleanup_error(log, error))?;
            let canonical = resolve(log)?;
            if protected
                .iter()
                .any(|p| p.starts_with(&canonical) || canonical.starts_with(p))
                || shared.iter().any(|p| p.starts_with(&canonical))
            {
                return Err(cleanup_error(
                    log,
                    unsafe_path("log intersects a protected path"),
                ));
            }
            resolved.push(canonical);
            files.push(log.clone());
        }
        Ok(Self {
            dirs: entries.into_iter().map(|(path, _)| path).collect(),
            files,
            paths: paths.clone(),
            protected_roots: protected_roots.to_vec(),
            resolved,
        })
    }

    pub fn execute(&self) -> Result<(), CleanupError> {
        // Validate all roots before the first deletion, then again before each removal.
        self.revalidate()?;
        for dir in &self.dirs {
            self.revalidate()?;
            match fs::remove_dir_all(dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(cleanup_error(dir, error)),
            }
        }
        for file in &self.files {
            self.revalidate()?;
            remove_if_exists(file).map_err(|error| cleanup_error(file, error))?;
        }
        Ok(())
    }

    pub(crate) fn revalidate(&self) -> Result<(), CleanupError> {
        let current = Self::for_purge(&self.paths, &self.protected_roots)?;
        if self.dirs != current.dirs
            || self.files != current.files
            || self.resolved != current.resolved
        {
            return Err(cleanup_error(
                &self.paths.config_dir,
                unsafe_path("cleanup paths changed since planning"),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::{APP_NAME, LinuxEnv, LogDestination};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn linux(home: &Path) -> AppPaths {
        AppPaths::for_linux(home, &LinuxEnv::default(), None).unwrap()
    }

    fn create_roots(paths: &AppPaths) {
        for root in [&paths.config_dir, &paths.data_dir, &paths.state_dir] {
            fs::create_dir_all(root).unwrap();
        }
    }

    #[test]
    fn shared_parent_permissions_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("shared");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o750)).unwrap();
        ensure_shared_parent(&shared).unwrap();
        ensure_private_dir(&shared.join(APP_NAME)).unwrap();
        atomic_write(&shared.join("unit"), b"unit", 0o644).unwrap();
        assert_eq!(mode(&shared), 0o750);
        assert_eq!(mode(&shared.join(APP_NAME)), 0o700);
        assert_eq!(mode(&shared.join("unit")), 0o644);
    }

    #[test]
    fn atomic_write_replaces_private_file() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("config");
        fs::write(&target, b"old").unwrap();
        atomic_write(&target, b"new", 0o600).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(mode(&target), 0o600);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn atomic_write_preserves_set_id_bits_after_writing() {
        if user::effective_uid() == 0 {
            eprintln!(
                "SKIP set-ID write regression: root may retain bits on write; requires non-root"
            );
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("binary");
        fs::write(&target, b"old").unwrap();
        atomic_write(&target, b"replacement bytes", 0o6751).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"replacement bytes");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
            0o6751
        );
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn atomic_failure_preserves_previous_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let blocker = temp.path().join("previous");
        fs::write(&blocker, b"old").unwrap();
        assert!(atomic_write(&blocker.join("config"), b"new", 0o600).is_err());
        assert_eq!(fs::read(&blocker).unwrap(), b"old");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn temp_files_removed_on_error() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("directory");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("previous"), b"old").unwrap();
        assert!(atomic_write(&target, b"new", 0o600).is_err());
        assert_eq!(fs::read(target.join("previous")).unwrap(), b"old");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn installs_binary_atomically_and_removes_idempotently() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let target = temp.path().join("bin/app");
        fs::write(&source, b"binary").unwrap();
        install_binary(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"binary");
        assert_eq!(mode(&target), 0o755);
        assert_eq!(mode(target.parent().unwrap()), 0o700);
        assert!(install_binary(&temp.path().join("missing"), &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"binary");
        remove_if_exists(&target).unwrap();
        remove_if_exists(&target).unwrap();
        assert!(!target.exists());
    }

    #[test]
    fn app_root_symlink_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let paths = linux(temp.path());
        fs::create_dir_all(paths.config_dir.parent().unwrap()).unwrap();
        let other = temp.path().join("other");
        fs::create_dir(&other).unwrap();
        symlink(&other, &paths.config_dir).unwrap();
        assert!(ensure_private_dir(&paths.config_dir).is_err());
        assert!(CleanupPlan::for_purge(&paths, &[]).is_err());
    }

    #[test]
    fn purge_deduplicates_macos_roots() {
        let temp = tempfile::tempdir().unwrap();
        let paths = AppPaths::for_home(temp.path());
        create_roots(&paths);
        let LogDestination::File(mac_log) = &paths.log else {
            panic!("file log")
        };
        let plan = CleanupPlan::for_purge(&paths, &[]).unwrap();
        assert_eq!(plan.dirs, vec![paths.data_dir.clone()]);
        assert_eq!(plan.files, vec![mac_log.clone()]);
    }

    #[test]
    fn purge_linux_removes_corrupt_backups_and_environment() {
        let temp = tempfile::tempdir().unwrap();
        let paths = linux(temp.path());
        create_roots(&paths);
        fs::write(paths.config_dir.join("config.json.corrupt-123"), b"bad").unwrap();
        fs::write(paths.config_dir.join("environment"), b"SSH_AUTH_SOCK=test").unwrap();
        fs::write(&paths.ssh_config_file, b"sanitized").unwrap();
        let plan = CleanupPlan::for_purge(&paths, &[]).unwrap();
        assert!(plan.files.is_empty());
        plan.execute().unwrap();
        for root in [&paths.config_dir, &paths.data_dir, &paths.state_dir] {
            assert!(!root.exists(), "{} survived", root.display());
        }
    }

    #[test]
    fn purge_preserves_siblings() {
        let temp = tempfile::tempdir().unwrap();
        let paths = linux(temp.path());
        create_roots(&paths);
        let sibling = paths.config_dir.parent().unwrap().join("another-app");
        fs::write(&sibling, b"keep").unwrap();
        let control = temp.path().join("control");
        fs::create_dir(&control).unwrap();
        fs::write(control.join("instance.lock"), b"keep").unwrap();
        CleanupPlan::for_purge(&paths, std::slice::from_ref(&control))
            .unwrap()
            .execute()
            .unwrap();
        assert_eq!(fs::read(&sibling).unwrap(), b"keep");
        assert_eq!(fs::read(control.join("instance.lock")).unwrap(), b"keep");
        assert!(!paths.config_dir.exists());
    }

    #[test]
    fn purge_overlapping_xdg_roots_once() {
        let temp = tempfile::tempdir().unwrap();
        let mut paths = linux(temp.path());
        paths.data_dir = paths.config_dir.join("nested").join(APP_NAME);
        paths.state_dir = paths.config_dir.clone();
        create_roots(&paths);
        let plan = CleanupPlan::for_purge(&paths, &[]).unwrap();
        assert_eq!(plan.dirs, vec![paths.config_dir]);
        plan.execute().unwrap();
    }

    #[test]
    fn purge_never_includes_control_or_shared_parents() {
        let temp = tempfile::tempdir().unwrap();
        let paths = linux(temp.path());
        create_roots(&paths);
        let control = paths.config_dir.clone();
        assert!(CleanupPlan::for_purge(&paths, &[control]).is_err());
        for root in [
            temp.path().to_path_buf(),
            temp.path().join(".config"),
            temp.path().join("Library"),
            PathBuf::from("/"),
            PathBuf::from("relative/ssh-port-forwarder"),
        ] {
            let mut dangerous = paths.clone();
            dangerous.config_dir = root;
            assert!(CleanupPlan::for_purge(&dangerous, &[]).is_err());
        }
    }

    #[test]
    fn purge_rejects_ancestor_of_control() {
        let temp = tempfile::tempdir().unwrap();
        let paths = linux(temp.path());
        create_roots(&paths);
        let control = paths.data_dir.join("control");
        assert!(CleanupPlan::for_purge(&paths, &[control]).is_err());
    }

    #[test]
    fn purge_rejects_roots_inside_control_and_shared_roots_with_app_suffix() {
        let temp = tempfile::tempdir().unwrap();
        let control = temp.path().join("control");
        let mut paths = linux(temp.path());
        paths.config_dir = control.join(APP_NAME);
        assert!(CleanupPlan::for_purge(&paths, &[control]).is_err());

        let env = LinuxEnv {
            config_home: Some(temp.path().join(APP_NAME).into_os_string()),
            ..LinuxEnv::default()
        };
        let mut paths = AppPaths::for_linux(temp.path(), &env, None).unwrap();
        paths.config_dir = temp.path().join(APP_NAME);
        assert!(CleanupPlan::for_purge(&paths, &[]).is_err());

        let home = temp.path().join("home").join(APP_NAME);
        let mut paths = linux(&home);
        paths.data_dir = home;
        assert!(CleanupPlan::for_purge(&paths, &[]).is_err());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[test]
    fn purge_absent_roots_are_idempotent_without_creation() {
        let temp = tempfile::tempdir().unwrap();
        let paths = linux(temp.path());
        let plan = CleanupPlan::for_purge(&paths, &[]).unwrap();
        assert_eq!(plan.dirs.len(), 3);
        plan.execute().unwrap();
        plan.execute().unwrap();
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[test]
    fn purge_rechecks_roots_before_any_deletion() {
        let temp = tempfile::tempdir().unwrap();
        let paths = linux(temp.path());
        create_roots(&paths);
        let plan = CleanupPlan::for_purge(&paths, &[]).unwrap();
        fs::remove_dir(&paths.state_dir).unwrap();
        symlink(&paths.data_dir, &paths.state_dir).unwrap();
        assert!(plan.execute().is_err());
        assert!(paths.config_dir.exists());
        assert!(paths.data_dir.exists());
    }

    #[test]
    fn purge_validates_absent_ancestry_and_canonical_protection() {
        let temp = tempfile::tempdir().unwrap();
        let actual = temp.path().join("actual");
        fs::create_dir(&actual).unwrap();
        let alias = temp.path().join("alias");
        symlink(&actual, &alias).unwrap();
        let mut paths = linux(temp.path());
        paths.config_dir = alias.join(APP_NAME);
        assert!(CleanupPlan::for_purge(&paths, &[actual.join(APP_NAME).join("control")]).is_err());
        let plan = CleanupPlan::for_purge(&paths, &[]).unwrap();
        fs::remove_file(&alias).unwrap();
        symlink(temp.path(), &alias).unwrap();
        assert!(plan.execute().is_err());
    }

    #[test]
    fn private_directory_refuses_non_directory_and_foreign_owner() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("file");
        fs::write(&file, b"keep").unwrap();
        assert!(ensure_private_dir(&file).is_err());
        assert_eq!(fs::read(file).unwrap(), b"keep");
        if user::effective_uid() != 0 {
            // Read-only ownership check; never chmod a real shared directory.
            assert!(validate_owned(Path::new("/"), true).is_err());
        }
    }

    #[test]
    fn shared_symlink_parent_is_allowed_without_chmod() {
        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("shared");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o750)).unwrap();
        let alias = temp.path().join("alias");
        symlink(&shared, &alias).unwrap();
        ensure_private_dir(&alias.join(APP_NAME)).unwrap();
        assert_eq!(mode(&shared), 0o750);
        assert_eq!(mode(&shared.join(APP_NAME)), 0o700);
    }

    #[test]
    fn purge_rejects_log_symlink_and_file_root() {
        let temp = tempfile::tempdir().unwrap();
        let paths = AppPaths::for_home(temp.path());
        let LogDestination::File(log) = &paths.log else {
            panic!("file log")
        };
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let sibling = temp.path().join("sibling");
        fs::write(&sibling, b"keep").unwrap();
        symlink(&sibling, log).unwrap();
        assert!(CleanupPlan::for_purge(&paths, &[]).is_err());
        assert_eq!(fs::read(&sibling).unwrap(), b"keep");
        fs::remove_file(log).unwrap();
        fs::create_dir_all(paths.data_dir.parent().unwrap()).unwrap();
        fs::write(&paths.data_dir, b"not a directory").unwrap();
        assert!(CleanupPlan::for_purge(&paths, &[]).is_err());
    }

    #[test]
    fn purge_deletes_only_own_macos_log_and_rejects_plan_tampering() {
        let temp = tempfile::tempdir().unwrap();
        let paths = AppPaths::for_home(temp.path());
        let LogDestination::File(log) = &paths.log else {
            panic!("file log")
        };
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(log, b"log").unwrap();
        let sibling = log.with_file_name("another-app.log");
        fs::write(&sibling, b"keep").unwrap();
        let mut plan = CleanupPlan::for_purge(&paths, &[]).unwrap();
        plan.files.push(sibling.clone());
        assert!(plan.execute().is_err());
        assert!(log.exists());
        plan.files.pop();
        plan.execute().unwrap();
        plan.execute().unwrap();
        assert!(!log.exists());
        assert_eq!(fs::read(sibling).unwrap(), b"keep");
    }
}
