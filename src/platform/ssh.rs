use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SshError {
    #[error("SSH executable must be an absolute regular executable file: {0}")]
    InvalidProgram(PathBuf),
    #[error(
        "cannot find an SSH executable; set --ssh-program or SSH_PORT_FORWARDER_SSH to an absolute executable path"
    )]
    NotFound,
}

pub fn resolve_program(
    explicit: Option<&Path>,
    override_env: Option<&OsStr>,
    path_env: Option<&OsStr>,
) -> Result<PathBuf, SshError> {
    if let Some(path) = explicit.or_else(|| override_env.map(Path::new)) {
        return executable(path)
            .then(|| path.to_path_buf())
            .ok_or_else(|| SshError::InvalidProgram(path.to_path_buf()));
    }
    #[cfg(target_os = "macos")]
    let candidates = ["/usr/bin/ssh"];
    #[cfg(not(target_os = "macos"))]
    let candidates = ["/usr/bin/ssh", "/usr/local/bin/ssh"];
    for candidate in candidates {
        if executable(Path::new(candidate)) {
            return Ok(PathBuf::from(candidate));
        }
    }
    #[cfg(target_os = "macos")]
    let _ = path_env;
    #[cfg(not(target_os = "macos"))]
    if let Some(path) = search_path(path_env) {
        return Ok(path);
    }
    Err(SshError::NotFound)
}

fn executable(path: &Path) -> bool {
    path.is_absolute()
        && std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
        && nix::unistd::faccessat(
            nix::fcntl::AT_FDCWD,
            path,
            nix::unistd::AccessFlags::X_OK,
            nix::fcntl::AtFlags::AT_EACCESS,
        )
        .is_ok()
}

#[cfg(any(not(target_os = "macos"), test))]
fn search_path(path: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path?)
        .filter(|entry| entry.is_absolute())
        .map(|entry| entry.join("ssh"))
        .find(|candidate| executable(candidate))
}
pub fn system_config() -> PathBuf {
    PathBuf::from("/etc/ssh/ssh_config")
}
pub fn user_config(home: &Path) -> PathBuf {
    home.join(".ssh/config")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::{ffi::OsStr, fs, path::Path};

    #[test]
    fn explicit_bad_ssh_does_not_fallback() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            resolve_program(
                Some(&dir.path().join("missing")),
                None,
                Some(dir.path().as_os_str())
            )
            .is_err()
        );
        assert!(resolve_program(None, Some(dir.path().join("missing").as_os_str()), None).is_err());
    }

    #[test]
    fn overrides_must_be_absolute_regular_executables() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join("ssh");
        fs::write(&ssh, "#!/bin/sh\nexit 0\n").unwrap();
        assert!(resolve_program(Some(&ssh), None, None).is_err());
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            resolve_program(Some(&ssh), Some(OsStr::new("/missing")), None).unwrap(),
            ssh
        );
        assert_eq!(
            resolve_program(None, Some(ssh.as_os_str()), None).unwrap(),
            ssh
        );
        assert!(resolve_program(Some(dir.path()), None, None).is_err());
        assert!(resolve_program(Some(Path::new("ssh")), None, None).is_err());
        assert!(resolve_program(None, Some(OsStr::new("")), None).is_err());
    }

    #[test]
    fn path_search_skips_empty_and_relative_entries() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join("ssh");
        fs::write(&ssh, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
        let path =
            std::env::join_paths([Path::new(""), Path::new("relative"), dir.path()]).unwrap();
        assert_eq!(search_path(Some(&path)).unwrap(), ssh);
        assert!(search_path(Some(OsStr::new(":relative:"))).is_none());
    }

    #[test]
    fn executable_permission_must_apply_to_current_account() {
        // Root can execute when *any* execute bit is set; this fixture catches
        // the unprivileged-owner case without modifying account ownership.
        if crate::platform::user::effective_uid() == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join("ssh");
        fs::write(&ssh, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o001)).unwrap();
        assert!(resolve_program(Some(&ssh), None, None).is_err());
    }

    #[test]
    fn config_paths_keep_openssh_defaults() {
        assert_eq!(system_config(), Path::new("/etc/ssh/ssh_config"));
        assert_eq!(
            user_config(Path::new("/fixture")),
            Path::new("/fixture/.ssh/config")
        );
    }
}
