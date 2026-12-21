#![cfg(unix)]

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use ssh_port_forwarder::platform::fs::ensure_private_dir;
use ssh_port_forwarder::platform::instance::{
    ControlPaths, InstanceLock, LockError, MaintenanceLock,
};

// These private fixture variables are consumed only by this test executable.
const HOME: &str = "SPF_TEST_ACCOUNT_HOME";
const KIND: &str = "SPF_TEST_LOCK_KIND";
const ROLE: &str = "SPF_TEST_LOCK_ROLE";

struct LockChild {
    child: Child,
    messages: Receiver<String>,
}

impl LockChild {
    fn spawn(home: &Path, fixture: &Path, kind: &str, role: &str) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "lock_child", "--nocapture"])
            .env(HOME, home)
            .env(KIND, kind)
            .env(ROLE, role)
            .env("HOME", fixture.join("shell-home"))
            .env("XDG_RUNTIME_DIR", fixture.join("runtime"))
            .env("XDG_CONFIG_HOME", fixture.join("config"))
            .env("XDG_DATA_HOME", fixture.join("data"))
            .env("XDG_STATE_HOME", fixture.join("state"))
            .env(
                "SPF_TEST_PORT",
                if role == "hold" { "8787" } else { "9898" },
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, messages) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if sender.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self { child, messages }
    }

    fn outcome(&self) -> String {
        loop {
            let line = self
                .messages
                .recv_timeout(Duration::from_secs(10))
                .expect("child handshake");
            if let Some(outcome) = line.strip_prefix("LOCK:") {
                return outcome.to_owned();
            }
        }
    }

    fn finish(&mut self) {
        self.child.stdin.take();
        assert!(self.child.wait().unwrap().success());
    }

    fn crash(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for LockChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn signal(message: &str) {
    println!("LOCK:{message}");
    std::io::stdout().flush().unwrap();
}

fn wait_for_parent() {
    let _ = std::io::stdin().read(&mut [0]).unwrap();
}

#[test]
#[ignore = "child process helper; invoked with synthetic account-home only"]
fn lock_child() {
    let home = PathBuf::from(std::env::var_os(HOME).expect("synthetic account-home required"));
    let role = std::env::var(ROLE).unwrap();
    if role == "after-exec" {
        signal("exec-ready");
        wait_for_parent();
        return;
    }
    let paths = ControlPaths::for_account_home(&home);
    let kind = std::env::var(KIND).unwrap();
    let guard: Result<Box<dyn std::any::Any>, _> = match kind.as_str() {
        "instance" => {
            InstanceLock::acquire(&paths).map(|lock| Box::new(lock) as Box<dyn std::any::Any>)
        }
        "maintenance" => {
            MaintenanceLock::acquire(&paths).map(|lock| Box::new(lock) as Box<dyn std::any::Any>)
        }
        _ => panic!("unknown lock kind"),
    };
    let _guard = match guard {
        Ok(guard) => guard,
        Err(error @ LockError::Busy { .. }) => {
            signal(&format!("locked:{error}"));
            return;
        }
        Err(error) => {
            signal(&format!("error:{error}"));
            return;
        }
    };
    if role == "exec" {
        let error = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "lock_child", "--nocapture"])
            .env(ROLE, "after-exec")
            .exec();
        panic!("exec failed: {error}");
    }
    signal("ready");
    if role == "hold" {
        wait_for_parent();
    }
}

#[test]
fn same_user_different_runtime_cannot_bypass_instance() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("account");
    let mut first = LockChild::spawn(&home, &temp.path().join("first"), "instance", "hold");
    assert_eq!(first.outcome(), "ready");
    let mut second = LockChild::spawn(&home, &temp.path().join("second"), "instance", "try");
    let outcome = second.outcome();
    assert!(outcome.starts_with("locked:"), "{outcome}");
    assert!(
        outcome.contains(
            ControlPaths::for_account_home(&home)
                .instance
                .to_str()
                .unwrap()
        )
    );
    second.finish();
    first.finish();
}

#[test]
fn stale_file_and_crash_release() {
    let temp = tempfile::tempdir().unwrap();
    let paths = ControlPaths::for_account_home(temp.path());
    ensure_private_dir(&paths.dir).unwrap();
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&paths.instance)
        .unwrap()
        .write_all(b"stale sentinel")
        .unwrap();
    let inode = fs::metadata(&paths.instance).unwrap().ino();
    let mut child = LockChild::spawn(temp.path(), temp.path(), "instance", "hold");
    assert_eq!(child.outcome(), "ready");
    child.crash();
    let _lock = InstanceLock::acquire(&paths).unwrap();
    assert_eq!(fs::metadata(&paths.instance).unwrap().ino(), inode);
    assert_eq!(fs::read(&paths.instance).unwrap(), b"stale sentinel");
}

#[test]
fn maintenance_and_instance_are_independent() {
    let temp = tempfile::tempdir().unwrap();
    let paths = ControlPaths::for_account_home(temp.path());
    let maintenance = MaintenanceLock::acquire(&paths).unwrap();
    let instance = InstanceLock::acquire(&paths).unwrap();
    assert!(MaintenanceLock::acquire(&paths).is_err());
    assert!(InstanceLock::acquire(&paths).is_err());
    let mut child = LockChild::spawn(temp.path(), temp.path(), "maintenance", "try");
    assert!(child.outcome().starts_with("locked:"));
    child.finish();
    drop(instance);
    assert!(InstanceLock::acquire(&paths).is_ok());
    assert!(MaintenanceLock::acquire(&paths).is_err());
    drop(maintenance);
    assert!(MaintenanceLock::acquire(&paths).is_ok());
}

#[test]
fn lock_symlink_rejected() {
    for kind in ["instance", "maintenance"] {
        let temp = tempfile::tempdir().unwrap();
        let paths = ControlPaths::for_account_home(temp.path());
        ensure_private_dir(&paths.dir).unwrap();
        let target = temp.path().join("sentinel");
        fs::write(&target, b"keep").unwrap();
        let path = if kind == "instance" {
            &paths.instance
        } else {
            &paths.maintenance
        };
        symlink(&target, path).unwrap();
        assert!(match kind {
            "instance" => InstanceLock::acquire(&paths).is_err(),
            _ => MaintenanceLock::acquire(&paths).is_err(),
        });
        assert_eq!(fs::read(&target).unwrap(), b"keep");
    }
}

#[test]
fn lock_fd_is_cloexec() {
    for kind in ["instance", "maintenance"] {
        let temp = tempfile::tempdir().unwrap();
        let paths = ControlPaths::for_account_home(temp.path());
        let mut child = LockChild::spawn(temp.path(), temp.path(), kind, "exec");
        assert_eq!(child.outcome(), "exec-ready");
        if kind == "instance" {
            let _guard = InstanceLock::acquire(&paths).expect("lock fd must not survive exec");
        } else {
            let _guard = MaintenanceLock::acquire(&paths).expect("lock fd must not survive exec");
        }
        child.finish();
    }
}

#[test]
fn lock_inode_persists_after_drop() {
    let temp = tempfile::tempdir().unwrap();
    let paths = ControlPaths::for_account_home(temp.path());
    let instance = InstanceLock::acquire(&paths).unwrap();
    let maintenance = MaintenanceLock::acquire(&paths).unwrap();
    let before =
        [&paths.dir, &paths.instance, &paths.maintenance].map(|p| fs::metadata(p).unwrap());
    drop(instance);
    drop(maintenance);
    let _instance = InstanceLock::acquire(&paths).unwrap();
    let _maintenance = MaintenanceLock::acquire(&paths).unwrap();
    for (path, before) in [&paths.dir, &paths.instance, &paths.maintenance]
        .into_iter()
        .zip(before)
    {
        let after = fs::metadata(path).unwrap();
        assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
        assert_eq!(
            after.mode() & 0o7777,
            if path == &paths.dir { 0o700 } else { 0o600 }
        );
    }
}

#[test]
fn control_does_not_depend_on_xdg() {
    let temp = tempfile::tempdir().unwrap();
    let paths = ControlPaths::for_account_home(temp.path());
    #[cfg(target_os = "macos")]
    let expected = temp
        .path()
        .join("Library/Application Support/ssh-port-forwarder-control");
    #[cfg(not(target_os = "macos"))]
    let expected = temp.path().join(".local/state/ssh-port-forwarder-control");
    assert_eq!(paths.dir, expected);
    assert_eq!(paths.instance, expected.join("instance.lock"));
    assert_eq!(paths.maintenance, expected.join("maintenance.lock"));
    let fixture = temp.path().join("unrelated");
    let mut child = LockChild::spawn(temp.path(), &fixture, "instance", "try");
    assert_eq!(child.outcome(), "ready");
    child.finish();
    assert!(paths.instance.exists());
    assert!(
        !fixture.exists(),
        "must not create runtime/environment fallback paths"
    );
}

#[test]
fn unsafe_lock_modes_and_types_rejected_without_repair() {
    for mode in [0o644, 0o660, 0o666, 0o700, 0o4600] {
        let temp = tempfile::tempdir().unwrap();
        let paths = ControlPaths::for_account_home(temp.path());
        ensure_private_dir(&paths.dir).unwrap();
        fs::write(&paths.instance, b"keep").unwrap();
        fs::set_permissions(&paths.instance, fs::Permissions::from_mode(mode)).unwrap();
        assert!(InstanceLock::acquire(&paths).is_err(), "mode {mode:o}");
        assert_eq!(fs::metadata(&paths.instance).unwrap().mode() & 0o7777, mode);
        assert_eq!(fs::read(&paths.instance).unwrap(), b"keep");
    }
    let temp = tempfile::tempdir().unwrap();
    let paths = ControlPaths::for_account_home(temp.path());
    ensure_private_dir(&paths.dir).unwrap();
    fs::create_dir(&paths.instance).unwrap();
    assert!(InstanceLock::acquire(&paths).is_err());
    fs::remove_dir(&paths.instance).unwrap();
    nix::unistd::mkfifo(
        &paths.instance,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .unwrap();
    assert!(
        InstanceLock::acquire(&paths).is_err(),
        "FIFO must fail without blocking"
    );
}

#[test]
fn hardlinked_lock_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let paths = ControlPaths::for_account_home(temp.path());
    ensure_private_dir(&paths.dir).unwrap();
    let target = temp.path().join("sentinel");
    fs::write(&target, b"keep").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    fs::hard_link(&target, &paths.instance).unwrap();
    assert!(InstanceLock::acquire(&paths).is_err());
    assert_eq!(fs::read(target).unwrap(), b"keep");
}

#[test]
fn unsafe_control_directory_fails_without_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let paths = ControlPaths::for_account_home(temp.path());
    fs::create_dir_all(paths.dir.parent().unwrap()).unwrap();
    let target = temp.path().join("other");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o750)).unwrap();
    symlink(&target, &paths.dir).unwrap();
    let error = InstanceLock::acquire(&paths).unwrap_err().to_string();
    assert!(error.contains(paths.instance.to_str().unwrap()));
    assert_eq!(fs::metadata(target).unwrap().mode() & 0o777, 0o750);
    assert_eq!(fs::read_dir(&paths.dir).unwrap().count(), 0);
}

#[test]
fn shared_parent_mode_preserved() {
    let temp = tempfile::tempdir().unwrap();
    let paths = ControlPaths::for_account_home(temp.path());
    let parent = paths.dir.parent().unwrap();
    fs::create_dir_all(parent).unwrap();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o750)).unwrap();
    let _guard = InstanceLock::acquire(&paths).unwrap();
    assert_eq!(fs::metadata(parent).unwrap().mode() & 0o777, 0o750);
}

#[test]
fn malformed_control_paths_rejected_before_creation() {
    let temp = tempfile::tempdir().unwrap();
    let mut paths = ControlPaths::for_account_home(temp.path());
    paths.instance = temp.path().join("outside.lock");
    assert!(InstanceLock::acquire(&paths).is_err());
    assert!(!paths.dir.exists());
    assert!(!paths.instance.exists());
    let paths = ControlPaths::for_account_home(&temp.path().join("missing/../account"));
    assert!(InstanceLock::acquire(&paths).is_err());
    assert!(!temp.path().join("missing").exists());
}
