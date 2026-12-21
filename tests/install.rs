//! Coordinator tests: fake services and injected temporary account homes only.
use ssh_port_forwarder::install::{InstallError, InstallReport, install, uninstall};
use ssh_port_forwarder::paths::{AppPaths, LinuxEnv, LogDestination};
use ssh_port_forwarder::platform::instance::{
    ControlPaths, InstanceLock, LockError, MaintenanceLock,
};
use ssh_port_forwarder::platform::service::{
    ServiceError, ServiceManager, ServiceState, StopOutcome,
};
use std::collections::VecDeque;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Hook = Box<dyn Fn(&AppPaths) + Send>;
struct FakeService {
    previous: ServiceState,
    stop_outcomes: Mutex<VecDeque<StopOutcome>>,
    stop_budget: Duration,
    calls: Mutex<Vec<&'static str>>,
    failures: Arc<Mutex<Vec<&'static str>>>,
    hook: Mutex<Option<(&'static str, Hook)>>,
    unit: Vec<u8>,
}
impl FakeService {
    fn new(previous: ServiceState, failures: &[&'static str]) -> Self {
        Self {
            previous,
            stop_outcomes: Mutex::new(VecDeque::new()),
            stop_budget: Duration::from_secs(8),
            calls: Mutex::new(Vec::new()),
            failures: Arc::new(Mutex::new(failures.to_vec())),
            hook: Mutex::new(None),
            unit: b"new unit".to_vec(),
        }
    }
    fn step(&self, name: &'static str, paths: &AppPaths) -> Result<(), ServiceError> {
        self.calls.lock().unwrap().push(name);
        let mut hook = self.hook.lock().unwrap();
        if hook.as_ref().is_some_and(|(at, _)| *at == name) {
            let (_, action) = hook.take().unwrap();
            action(paths);
        }
        let mut failures = self.failures.lock().unwrap();
        if failures.first() == Some(&name) {
            failures.remove(0);
            return Err(ServiceError::Conflict {
                reason: format!("injected {name}"),
            });
        }
        Ok(())
    }
    fn on(&self, name: &'static str, action: impl Fn(&AppPaths) + Send + 'static) {
        *self.hook.lock().unwrap() = Some((name, Box::new(action)));
    }
    fn stops(&self, outcomes: &[StopOutcome]) {
        self.stop_outcomes.lock().unwrap().extend(outcomes);
    }
    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
}
impl ServiceManager for FakeService {
    fn inspect(&self, p: &AppPaths) -> Result<ServiceState, ServiceError> {
        let initial = !self.calls.lock().unwrap().contains(&"stop");
        self.step("inspect", p)?;
        Ok(if initial {
            self.previous.clone()
        } else if p.service_file.exists() {
            ServiceState::Owned {
                enabled: false,
                running: false,
            }
        } else {
            ServiceState::Absent
        })
    }
    fn preflight(&self, p: &AppPaths) -> Result<(), ServiceError> {
        self.step("preflight", p)
    }
    fn render(&self, p: &AppPaths, _: u16, _: &Path) -> Result<Vec<u8>, ServiceError> {
        self.step("render", p)?;
        Ok(self.unit.clone())
    }
    fn stop_budget(&self) -> Duration {
        self.stop_budget
    }
    fn stop(&self, p: &AppPaths) -> Result<StopOutcome, ServiceError> {
        self.step("stop", p)?;
        let next = self.stop_outcomes.lock().unwrap().pop_front();
        Ok(next.unwrap_or(StopOutcome::NotRunning))
    }
    fn enable(&self, p: &AppPaths) -> Result<(), ServiceError> {
        self.step("enable", p)
    }
    fn start(&self, p: &AppPaths) -> Result<(), ServiceError> {
        self.step("start", p)
    }
    fn disable(&self, p: &AppPaths) -> Result<(), ServiceError> {
        self.step("disable", p)
    }
    fn reload(&self) -> Result<(), ServiceError> {
        self.step(
            "reload",
            &AppPaths::for_home(Path::new("/unused-fake-path")),
        )
    }
    fn log_hint(&self, _: &AppPaths) -> String {
        "fake logs".into()
    }
}
struct Fixture {
    home: tempfile::TempDir,
    paths: AppPaths,
    control: ControlPaths,
    source: PathBuf,
}
impl Fixture {
    fn new(linux: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        let paths = if linux {
            AppPaths::for_linux(home.path(), &LinuxEnv::default(), None).unwrap()
        } else {
            AppPaths::for_home(home.path())
        };
        let control = ControlPaths::for_account_home(home.path());
        let source = home.path().join("source");
        fs::write(&source, b"new binary").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            home,
            paths,
            control,
            source,
        }
    }
    fn previous(&self) {
        for dir in [
            &self.paths.config_dir,
            &self.paths.bin_dir,
            &self.paths.state_dir,
            self.paths.service_file.parent().unwrap(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(&self.paths.installed_binary, b"old binary").unwrap();
        fs::set_permissions(
            &self.paths.installed_binary,
            fs::Permissions::from_mode(0o751),
        )
        .unwrap();
        fs::write(&self.paths.service_file, b"old unit").unwrap();
        fs::set_permissions(&self.paths.service_file, fs::Permissions::from_mode(0o640)).unwrap();
        fs::write(
            &self.paths.config_file,
            br#"{"version":1,"user":"untouched"}"#,
        )
        .unwrap();
        if let LogDestination::File(log) = &self.paths.log {
            fs::create_dir_all(log.parent().unwrap()).unwrap();
            fs::write(log, b"old log").unwrap();
        }
    }
    fn install(&self, s: &FakeService) -> Result<InstallReport, InstallError> {
        install(
            &self.paths,
            &self.control,
            s,
            &self.source,
            &self.source,
            8787,
        )
    }
    fn assert_old(&self) {
        assert_eq!(
            fs::read(&self.paths.installed_binary).unwrap(),
            b"old binary"
        );
        assert_eq!(fs::read(&self.paths.service_file).unwrap(), b"old unit");
        assert_eq!(mode(&self.paths.installed_binary), 0o751);
        assert_eq!(mode(&self.paths.service_file), 0o640);
        self.assert_config();
    }
    fn assert_config(&self) {
        assert_eq!(
            fs::read(&self.paths.config_file).unwrap(),
            br#"{"version":1,"user":"untouched"}"#
        );
    }
    fn recoveries(&self) -> Vec<PathBuf> {
        fs::read_dir(&self.paths.data_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("recovery-"))
            .map(|e| e.path())
            .collect()
    }
}
fn owned() -> ServiceState {
    ServiceState::Owned {
        enabled: true,
        running: true,
    }
}
fn mode(p: &Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[test]
fn install_orders_locks_publish_validation_and_start() {
    let f = Fixture::new(true);
    let s = FakeService::new(ServiceState::Absent, &[]);
    let control = f.control.clone();
    s.on("start", move |_| {
        assert!(MaintenanceLock::acquire(&control).is_err());
        assert!(InstanceLock::acquire(&control).is_ok());
    });
    let report = f.install(&s).unwrap();
    assert_eq!(report.url, "http://127.0.0.1:8787");
    assert_eq!(report.log_hint, "fake logs");
    assert_eq!(
        s.calls(),
        [
            "inspect",
            "preflight",
            "render",
            "stop",
            "reload",
            "inspect",
            "enable",
            "start"
        ]
    );
    assert_eq!(fs::read(&f.paths.installed_binary).unwrap(), b"new binary");
    assert_eq!(fs::read(&f.paths.service_file).unwrap(), b"new unit");
    assert_eq!(mode(&f.paths.installed_binary), 0o755);
    assert_eq!(mode(&f.paths.service_file), 0o644);
    for dir in [
        &f.paths.config_dir,
        &f.paths.data_dir,
        &f.paths.state_dir,
        &f.paths.bin_dir,
    ] {
        assert_eq!(mode(dir), 0o700);
    }
    assert!(f.recoveries().is_empty());
}
#[test]
fn plain_uninstall_preserves_macos_log_and_config() {
    let f = Fixture::new(false);
    f.previous();
    let s = FakeService::new(owned(), &[]);
    let r = uninstall(&f.paths, &f.control, &s, false).unwrap();
    assert!(!r.purged);
    assert_eq!(r.config_file, f.paths.config_file);
    f.assert_config();
    let LogDestination::File(log) = &f.paths.log else {
        panic!("file log")
    };
    assert_eq!(fs::read(log).unwrap(), b"old log");
    assert!(!f.paths.service_file.exists());
    assert!(!f.paths.installed_binary.exists());
    assert_eq!(
        s.calls(),
        ["inspect", "preflight", "stop", "disable", "reload"]
    );
    assert!(r.retained.contains(log));
    assert!(r.retained.contains(&f.control.dir));
}
#[test]
fn delayed_release_after_owned_stop_install() {
    delayed_release_after_owned_stop("install");
}

#[test]
fn delayed_release_after_owned_stop_uninstall() {
    delayed_release_after_owned_stop("uninstall");
}

#[test]
fn delayed_release_after_owned_stop_recovery() {
    delayed_release_after_owned_stop("recovery");
}

fn release_after_delay(control: &ControlPaths) -> std::thread::JoinHandle<()> {
    let lock = InstanceLock::acquire(control).unwrap();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        drop(lock);
    })
}

fn delayed_release_after_owned_stop(operation: &str) {
    let f = Fixture::new(true);
    f.previous();
    let recovery = operation == "recovery";
    let s = FakeService::new(
        ServiceState::Owned {
            enabled: true,
            running: false,
        },
        if recovery { &["start"] } else { &[] },
    );
    if recovery {
        s.stops(&[StopOutcome::NotRunning, StopOutcome::StoppedOwned]);
    } else {
        s.stops(&[StopOutcome::StoppedOwned]);
    }
    drop(InstanceLock::acquire(&f.control).unwrap());
    let inode = fs::metadata(&f.control.instance).unwrap().ino();
    let control = f.control.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    // On recovery, the failed start has already taken the instance lock.
    s.on(if recovery { "start" } else { "stop" }, move |_| {
        tx.send(release_after_delay(&control)).unwrap();
    });
    let result = if operation == "uninstall" {
        uninstall(&f.paths, &f.control, &s, false).map(|_| ())
    } else {
        f.install(&s).map(|_| ())
    };
    rx.try_recv().unwrap().join().unwrap();
    match operation {
        "install" => {
            result.unwrap();
            assert_eq!(fs::read(&f.paths.installed_binary).unwrap(), b"new binary");
            assert_eq!(fs::read(&f.paths.service_file).unwrap(), b"new unit");
        }
        "uninstall" => {
            result.unwrap();
            assert!(!f.paths.installed_binary.exists());
            assert!(!f.paths.service_file.exists());
        }
        _ => {
            assert!(
                matches!(result, Err(InstallError::Restored { .. })),
                "{result:?}"
            );
            f.assert_old();
        }
    }
    assert_eq!(fs::metadata(&f.control.instance).unwrap().ino(), inode);
    assert!(f.recoveries().is_empty());
    f.assert_config();
}

#[test]
fn busy_foreground_does_not_wait() {
    for operation in ["install", "purge"] {
        let f = Fixture::new(true);
        f.previous();
        let _fg = InstanceLock::acquire(&f.control).unwrap();
        let inode = fs::metadata(&f.control.instance).unwrap().ino();
        let s = FakeService::new(owned(), &[]);
        let start = Instant::now();
        let result = if operation == "install" {
            f.install(&s).map(|_| ())
        } else {
            uninstall(&f.paths, &f.control, &s, true).map(|_| ())
        };
        let error = result.unwrap_err().to_string();
        assert!(start.elapsed() < Duration::from_secs(1), "{operation}");
        assert!(
            error.contains("stop") || error.contains("останов"),
            "{error}"
        );
        f.assert_old();
        assert_eq!(fs::metadata(&f.control.instance).unwrap().ino(), inode);
        assert_eq!(s.calls().iter().filter(|&&v| v == "stop").count(), 1);
        assert!(!s.calls().contains(&"disable"));
        assert!(f.recoveries().is_empty());
    }
}

#[test]
fn expired_stop_budget_never_publishes() {
    let budget = Duration::from_millis(100);
    for operation in ["install", "purge"] {
        let f = Fixture::new(true);
        f.previous();
        let _held = InstanceLock::acquire(&f.control).unwrap();
        let inode = fs::metadata(&f.control.instance).unwrap().ino();
        let mut s = FakeService::new(owned(), &[]);
        s.stops(&[StopOutcome::StoppedOwned]);
        s.stop_budget = budget;
        let start = Instant::now();
        let error = if operation == "install" {
            f.install(&s).unwrap_err()
        } else {
            uninstall(&f.paths, &f.control, &s, true).unwrap_err()
        };
        let elapsed = start.elapsed();
        assert!(
            elapsed >= budget && elapsed < Duration::from_secs(1),
            "{elapsed:?}"
        );
        assert!(matches!(error, InstallError::Stopped(_)), "{error}");
        assert!(error.to_string().contains("instance.lock"));
        assert!(!s.calls().contains(&"disable"));
        f.assert_old();
        assert_eq!(fs::metadata(&f.control.instance).unwrap().ino(), inode);
        assert!(f.recoveries().is_empty());
    }
}

#[test]
fn stop_time_counts_against_the_budget_but_always_try_once() {
    for busy in [true, false] {
        let f = Fixture::new(true);
        f.previous();
        let mut s = FakeService::new(owned(), &[]);
        s.stop_budget = Duration::from_millis(300);
        s.stops(&[StopOutcome::StoppedOwned]);
        let control = f.control.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        s.on("stop", move |_| {
            std::thread::sleep(Duration::from_millis(310));
            if busy {
                tx.send(release_after_delay(&control)).unwrap();
            }
        });
        let result = f.install(&s);
        if busy {
            rx.try_recv().unwrap().join().unwrap();
            assert!(
                matches!(result, Err(InstallError::Stopped(_))),
                "{result:?}"
            );
            f.assert_old();
        } else {
            result.unwrap();
            assert_eq!(fs::read(&f.paths.installed_binary).unwrap(), b"new binary");
        }
    }
}

#[test]
fn unsafe_lock_after_owned_stop_fails_without_waiting() {
    let f = Fixture::new(true);
    f.previous();
    let s = FakeService::new(owned(), &[]);
    s.stops(&[StopOutcome::StoppedOwned]);
    drop(InstanceLock::acquire(&f.control).unwrap());
    fs::set_permissions(&f.control.instance, fs::Permissions::from_mode(0o644)).unwrap();
    let start = Instant::now();
    let error = f.install(&s).unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(matches!(error, InstallError::Stopped(inner)
        if matches!(*inner, InstallError::Lock(LockError::Io { .. }))));
    f.assert_old();
}

#[test]
fn purge_after_absent_unit_still_checks_instance() {
    let f = Fixture::new(true);
    f.previous();
    fs::remove_file(&f.paths.service_file).unwrap();
    let _fg = InstanceLock::acquire(&f.control).unwrap();
    assert!(
        uninstall(
            &f.paths,
            &f.control,
            &FakeService::new(ServiceState::Absent, &[]),
            true
        )
        .is_err()
    );
    f.assert_config();
    assert!(f.paths.installed_binary.exists());
}
#[test]
fn concurrent_install_and_uninstall_fail_maintenance() {
    let f = Fixture::new(true);
    f.previous();
    let _m = MaintenanceLock::acquire(&f.control).unwrap();
    let s = FakeService::new(owned(), &[]);
    assert!(f.install(&s).is_err());
    assert!(uninstall(&f.paths, &f.control, &s, true).is_err());
    assert!(s.calls().is_empty());
    f.assert_old();
}
#[test]
fn prepublication_faults_never_stop_or_restore() {
    for fault in ["inspect", "preflight", "render"] {
        let f = Fixture::new(true);
        f.previous();
        let s = FakeService::new(owned(), &[fault]);
        assert!(f.install(&s).unwrap_err().to_string().contains(fault));
        assert!(!s.calls().contains(&"stop"));
        f.assert_old();
        assert!(f.recoveries().is_empty());
    }
}
#[test]
fn conflicting_service_never_stopped_or_overwritten() {
    let f = Fixture::new(true);
    f.previous();
    let s = FakeService::new(
        ServiceState::Conflict {
            reason: "foreign profile".into(),
        },
        &[],
    );
    assert!(
        f.install(&s)
            .unwrap_err()
            .to_string()
            .contains("foreign profile")
    );
    assert!(uninstall(&f.paths, &f.control, &s, true).is_err());
    f.assert_old();
    assert!(!s.calls().contains(&"stop"));
}
#[test]
fn snapshot_failure_never_stops_service() {
    let f = Fixture::new(true);
    f.previous();
    fs::remove_file(&f.paths.installed_binary).unwrap();
    std::os::unix::fs::symlink(&f.source, &f.paths.installed_binary).unwrap();
    let s = FakeService::new(owned(), &[]);
    assert!(f.install(&s).is_err());
    assert!(!s.calls().contains(&"stop"));
    assert!(f.paths.installed_binary.is_symlink());
    assert!(f.recoveries().is_empty());
}
#[test]
fn stop_faults_never_mutate_files_or_attempt_recovery() {
    for purge in [false, true] {
        let f = Fixture::new(true);
        f.previous();
        let s = FakeService::new(owned(), &["stop"]);
        assert!(uninstall(&f.paths, &f.control, &s, purge).is_err());
        f.assert_old();
        assert!(!s.calls().contains(&"disable"));
    }
    let f = Fixture::new(true);
    f.previous();
    let s = FakeService::new(owned(), &["stop"]);
    assert!(f.install(&s).is_err());
    f.assert_old();
    assert_eq!(s.calls().iter().filter(|&&v| v == "stop").count(), 1);
    assert!(f.recoveries().is_empty());
}
#[test]
fn failed_start_rolls_back_only_owned_installation() {
    let f = Fixture::new(true);
    f.previous();
    let s = FakeService::new(owned(), &["start"]);
    assert!(f.install(&s).unwrap_err().to_string().contains("start"));
    f.assert_old();
    assert!(f.recoveries().is_empty());
    assert_eq!(
        s.calls(),
        [
            "inspect",
            "preflight",
            "render",
            "stop",
            "reload",
            "inspect",
            "enable",
            "start",
            "stop",
            "disable",
            "reload",
            "enable",
            "start"
        ]
    );
}
#[test]
fn postpublication_fault_matrix_restores_files() {
    for fault in ["reload", "inspect", "enable", "start"] {
        let f = Fixture::new(true);
        f.previous();
        let s = FakeService::new(owned(), &[]);
        if fault == "inspect" {
            let target = f.paths.service_file.clone();
            s.on("reload", move |_| {
                fs::remove_file(&target).unwrap();
            });
        } else {
            *s.failures.lock().unwrap() = vec![fault];
        }
        assert!(f.install(&s).is_err(), "{fault}");
        f.assert_old();
        assert!(f.recoveries().is_empty(), "{fault}");
    }
}
#[test]
fn fresh_failed_install_removes_only_its_files_and_preserves_user_config() {
    let f = Fixture::new(true);
    f.previous();
    fs::remove_file(&f.paths.service_file).unwrap();
    fs::remove_file(&f.paths.installed_binary).unwrap();
    let s = FakeService::new(ServiceState::Absent, &["start"]);
    assert!(f.install(&s).is_err());
    assert!(!f.paths.service_file.exists());
    assert!(!f.paths.installed_binary.exists());
    f.assert_config();
    assert!(f.recoveries().is_empty());
    assert_eq!(s.calls().iter().filter(|&&v| v == "start").count(), 1);
}
#[test]
fn rollback_stop_failure_retains_private_snapshot_and_both_errors() {
    let f = Fixture::new(true);
    f.previous();
    let s = FakeService::new(owned(), &["start", "stop"]);
    let error = f.install(&s).unwrap_err().to_string();
    assert!(
        error.contains("injected start") && error.contains("injected stop"),
        "{error}"
    );
    assert_eq!(fs::read(&f.paths.installed_binary).unwrap(), b"new binary");
    f.assert_config();
    let snapshots = f.recoveries();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(mode(&snapshots[0]), 0o700);
    assert!(error.contains(snapshots[0].to_str().unwrap()), "{error}");
    for entry in fs::read_dir(&snapshots[0]).unwrap() {
        assert_eq!(mode(&entry.unwrap().path()), 0o600);
    }
    let metadata = fs::read_to_string(snapshots[0].join("metadata.json")).unwrap();
    assert!(metadata.contains("enabled") && metadata.contains("running"));
    assert!(!metadata.contains("untouched"));
    let record: serde_json::Value = serde_json::from_str(&metadata).unwrap();
    assert_eq!(record["enabled"], true);
    assert_eq!(record["running"], true);
    assert_eq!(record["files"][0]["mode"], 0o751);
    assert_eq!(record["files"][0]["absent"], false);
    let instructions = fs::read_to_string(snapshots[0].join("RECOVERY.txt")).unwrap();
    assert!(
        instructions.contains("systemctl --user stop ssh-port-forwarder.service"),
        "{instructions}"
    );
    assert!(
        instructions.contains("install -m 751") && instructions.contains("install -m 640"),
        "{instructions}"
    );
    assert!(
        instructions.contains("maintenance.lock") && instructions.contains("instance.lock"),
        "{instructions}"
    );
    let again = f
        .install(&FakeService::new(owned(), &[]))
        .unwrap_err()
        .to_string();
    assert!(again.contains(snapshots[0].to_str().unwrap()), "{again}");
    assert_eq!(fs::read(&f.paths.installed_binary).unwrap(), b"new binary");
}
#[test]
fn foreground_wins_restart_gap_no_unsafe_rollback() {
    assert_busy_recovery(StopOutcome::NotRunning);
}

#[test]
fn expired_recovery_stop_budget_keeps_snapshot() {
    assert_busy_recovery(StopOutcome::StoppedOwned);
}

fn assert_busy_recovery(outcome: StopOutcome) {
    let f = Fixture::new(true);
    f.previous();
    let mut s = FakeService::new(owned(), &["start"]);
    s.stops(&[StopOutcome::NotRunning, outcome]);
    if outcome == StopOutcome::StoppedOwned {
        s.stop_budget = Duration::from_millis(100);
    }
    let fg = Arc::new(Mutex::new(None));
    let held = fg.clone();
    let control = f.control.clone();
    s.on("start", move |_| {
        *held.lock().unwrap() = Some(InstanceLock::acquire(&control).unwrap());
    });
    let start = Instant::now();
    let error = f.install(&s).unwrap_err().to_string();
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    if outcome == StopOutcome::StoppedOwned {
        assert!(elapsed >= s.stop_budget, "{elapsed:?}");
    }
    assert!(
        error.contains("injected start") && error.contains("instance.lock"),
        "{error}"
    );
    assert_eq!(fs::read(&f.paths.installed_binary).unwrap(), b"new binary");
    assert_eq!(fs::read(&f.paths.service_file).unwrap(), b"new unit");
    f.assert_config();
    assert_eq!(f.recoveries().len(), 1);
    assert!(!s.calls().contains(&"disable"));
}
#[test]
fn rollback_restore_or_restart_failure_keeps_snapshot_and_original_error() {
    for secondary in ["restore", "disable", "reload", "enable", "start"] {
        let f = Fixture::new(true);
        f.previous();
        let s = FakeService::new(owned(), &["start", secondary]);
        if secondary == "restore" {
            *s.failures.lock().unwrap() = vec!["start"];
            let target = f.paths.installed_binary.clone();
            s.on("disable", move |_| {
                fs::remove_file(&target).unwrap();
                fs::create_dir(&target).unwrap();
            });
        }
        let error = f.install(&s).unwrap_err().to_string();
        assert!(error.contains("injected start"), "{error}");
        assert_eq!(f.recoveries().len(), 1, "{secondary}: {error}");
        assert!(error.contains("recovery-"), "{error}");
        f.assert_config();
    }
}
#[test]
fn uninstall_errors_do_not_continue_cleanup() {
    for fault in ["inspect", "preflight", "disable", "reload"] {
        let f = Fixture::new(true);
        f.previous();
        let s = FakeService::new(owned(), &[fault]);
        assert!(uninstall(&f.paths, &f.control, &s, true).is_err());
        f.assert_config();
        assert_eq!(fs::read(&f.paths.installed_binary).unwrap(), b"old binary");
        assert_eq!(f.paths.service_file.exists(), fault != "reload");
    }
}
#[test]
fn purge_removes_corrupt_backups_but_not_shared_sibling_or_control() {
    for linux in [false, true] {
        let f = Fixture::new(linux);
        f.previous();
        fs::write(f.paths.config_dir.join("config.json.corrupt-123"), b"bad").unwrap();
        fs::write(f.paths.config_dir.join("environment"), b"private").unwrap();
        fs::write(&f.paths.ssh_config_file, b"sanitized").unwrap();
        let sibling = f.paths.data_dir.parent().unwrap().join("other-app");
        fs::write(&sibling, b"keep").unwrap();
        let instance = InstanceLock::acquire(&f.control).unwrap();
        drop(instance);
        let inode = fs::metadata(&f.control.instance).unwrap().ino();
        let r = uninstall(&f.paths, &f.control, &FakeService::new(owned(), &[]), true).unwrap();
        assert!(r.purged);
        assert!(r.retained.contains(&f.control.dir));
        for dir in [&f.paths.config_dir, &f.paths.data_dir, &f.paths.state_dir] {
            assert!(!dir.exists());
        }
        if let LogDestination::File(log) = &f.paths.log {
            assert!(!log.exists());
        }
        assert_eq!(fs::read(sibling).unwrap(), b"keep");
        assert_eq!(fs::metadata(&f.control.instance).unwrap().ino(), inode);
    }
}
#[test]
fn serve_cannot_start_during_purge() {
    let f = Fixture::new(true);
    f.previous();
    let s = FakeService::new(owned(), &[]);
    let control = f.control.clone();
    s.on("disable", move |_| {
        assert!(InstanceLock::acquire(&control).is_err());
    });
    uninstall(&f.paths, &f.control, &s, true).unwrap();
    assert!(InstanceLock::acquire(&f.control).is_ok());
}
#[test]
fn custom_roots_conflict_with_control_rejected_before_stop() {
    for change in ["root", "unit", "binary"] {
        let mut f = Fixture::new(true);
        f.previous();
        match change {
            "root" => f.paths.state_dir = f.control.dir.join("ssh-port-forwarder"),
            "unit" => f.paths.service_file = f.control.dir.join("unit"),
            _ => f.paths.installed_binary = f.control.instance.clone(),
        }
        let s = FakeService::new(owned(), &[]);
        assert!(f.install(&s).is_err(), "{change}");
        assert!(
            uninstall(&f.paths, &f.control, &s, true).is_err(),
            "{change}"
        );
        assert!(!s.calls().contains(&"stop"));
        f.assert_config();
    }
}
#[test]
fn shared_parent_permissions_are_untouched() {
    let f = Fixture::new(false);
    let parent = f.home.path().join("Library/Logs");
    fs::create_dir_all(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o750)).unwrap();
    f.install(&FakeService::new(ServiceState::Absent, &[]))
        .unwrap();
    assert_eq!(mode(&parent), 0o750);
}
#[test]
fn root_commands_refused() {
    if ssh_port_forwarder::platform::user::effective_uid() != 0 {
        eprintln!("SKIP root CLI subprocess: non-root host; validate_uid covered by unit tests");
        return;
    }
    for args in [vec!["serve"], vec!["install"], vec!["uninstall", "--purge"]] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_ssh-port-forwarder"))
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("root"));
    }
}

#[test]
fn persist_fault_matrix_uses_isolated_file_size_limit() {
    for fault in ["snapshot", "binary", "unit"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "persist_fault_subprocess", "--nocapture"])
            .env("TASK8_PERSIST_FAULT", fault)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{fault}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn persist_fault_subprocess() {
    let Some(fault) = std::env::var_os("TASK8_PERSIST_FAULT") else {
        return;
    };
    let f = Fixture::new(true);
    f.previous();
    let mut s = FakeService::new(owned(), &[]);
    if fault == "snapshot" {
        fs::write(&f.paths.installed_binary, vec![b'o'; 2048]).unwrap();
        restrict_file_size();
        let error = f.install(&s).unwrap_err().to_string();
        assert!(
            error.contains("File too large") || error.contains("os error 27"),
            "{error}"
        );
        assert!(!s.calls().contains(&"stop"));
        assert!(f.recoveries().is_empty());
        assert_eq!(
            fs::read(&f.paths.installed_binary).unwrap(),
            vec![b'o'; 2048]
        );
        assert_eq!(fs::read(&f.paths.service_file).unwrap(), b"old unit");
        f.assert_config();
        return;
    }
    let target = if fault == "binary" {
        fs::write(&f.source, vec![b'b'; 2048]).unwrap();
        &f.paths.installed_binary
    } else {
        s.unit = vec![b'u'; 2048];
        &f.paths.service_file
    };
    s.on("stop", |_| restrict_file_size());
    let error = f.install(&s).unwrap_err().to_string();
    assert!(error.contains(target.to_str().unwrap()), "{error}");
    assert!(
        error.contains("File too large") || error.contains("os error 27"),
        "{error}"
    );
    f.assert_old();
    assert!(f.recoveries().is_empty());
    assert_eq!(
        s.calls(),
        [
            "inspect",
            "preflight",
            "render",
            "stop",
            "stop",
            "disable",
            "reload",
            "enable",
            "start"
        ]
    );
}

fn restrict_file_size() {
    // Process-global resource/signal changes are confined to a disposable test
    // subprocess. No privilege or filesystem mount is needed.
    unsafe {
        nix::sys::signal::signal(
            nix::sys::signal::Signal::SIGXFSZ,
            nix::sys::signal::SigHandler::SigIgn,
        )
        .unwrap();
        let mut limit = std::mem::zeroed::<nix::libc::rlimit>();
        assert_eq!(nix::libc::getrlimit(nix::libc::RLIMIT_FSIZE, &mut limit), 0);
        limit.rlim_cur = 1024;
        assert_eq!(nix::libc::setrlimit(nix::libc::RLIMIT_FSIZE, &limit), 0);
    }
}

#[test]
fn snapshot_cleanup_failure_keeps_primary_and_secondary_errors() {
    if ssh_port_forwarder::platform::user::effective_uid() == 0 {
        eprintln!("SKIP chmod cleanup fault: root bypasses directory permissions");
        return;
    }
    let f = Fixture::new(true);
    f.previous();
    let s = FakeService::new(owned(), &["stop"]);
    let data = f.paths.data_dir.clone();
    s.on("stop", move |_| {
        let snapshot = fs::read_dir(&data)
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().starts_with("recovery-"))
            .unwrap();
        fs::set_permissions(snapshot.path(), fs::Permissions::from_mode(0o0)).unwrap();
    });
    let error = f.install(&s).unwrap_err().to_string();
    let leftovers = f.recoveries();
    for dir in &leftovers {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert!(
        error.contains("injected stop") && error.contains("snapshot cleanup also failed"),
        "{error}"
    );
    assert_eq!(leftovers.len(), 1);
    f.assert_old();
}

#[test]
fn native_backend_factory_refuses_root_without_tools() {
    let error = ssh_port_forwarder::platform::service::current(0)
        .err()
        .expect("root refused");
    assert!(error.to_string().contains("root"));
}

#[test]
fn uninstall_revalidates_all_roots_after_disable_and_reload() {
    for at in ["disable", "reload"] {
        let f = Fixture::new(true);
        f.previous();
        let s = FakeService::new(owned(), &[]);
        let state = f.paths.state_dir.clone();
        let other = f.home.path().join("unrelated");
        fs::create_dir(&other).unwrap();
        s.on(at, move |_| {
            fs::remove_dir(&state).unwrap();
            std::os::unix::fs::symlink(&other, &state).unwrap();
        });
        assert!(uninstall(&f.paths, &f.control, &s, true).is_err());
        f.assert_config();
        assert!(f.paths.installed_binary.exists());
        assert_eq!(f.paths.service_file.exists(), at == "disable");
    }
}

#[test]
fn rollback_revalidates_roots_after_disable_before_any_restore() {
    let f = Fixture::new(true);
    f.previous();
    let s = FakeService::new(owned(), &["start"]);
    let state = f.paths.state_dir.clone();
    let other = f.home.path().join("unrelated");
    fs::create_dir(&other).unwrap();
    s.on("disable", move |_| {
        fs::remove_dir(&state).unwrap();
        std::os::unix::fs::symlink(&other, &state).unwrap();
    });
    let error = f.install(&s).unwrap_err().to_string();
    assert!(error.contains("injected start"), "{error}");
    assert_eq!(fs::read(&f.paths.installed_binary).unwrap(), b"new binary");
    assert_eq!(fs::read(&f.paths.service_file).unwrap(), b"new unit");
    f.assert_config();
    assert_eq!(f.recoveries().len(), 1);
}

#[test]
fn rollback_restores_disabled_and_stopped_flags_without_unwanted_start() {
    let f = Fixture::new(true);
    f.previous();
    let s = FakeService::new(
        ServiceState::Owned {
            enabled: false,
            running: false,
        },
        &["start"],
    );
    assert!(f.install(&s).is_err());
    f.assert_old();
    assert!(f.recoveries().is_empty());
    assert_eq!(
        s.calls().iter().filter(|&&call| call == "enable").count(),
        1
    );
    assert_eq!(s.calls().iter().filter(|&&call| call == "start").count(), 1);
}

#[test]
fn invalid_source_ssh_or_port_fails_before_stop() {
    for invalid in ["source", "ssh", "port"] {
        let f = Fixture::new(true);
        f.previous();
        let s = FakeService::new(owned(), &[]);
        let missing = f.home.path().join("missing");
        let result = install(
            &f.paths,
            &f.control,
            &s,
            if invalid == "source" {
                &missing
            } else {
                &f.source
            },
            if invalid == "ssh" {
                &missing
            } else {
                &f.source
            },
            if invalid == "port" { 0 } else { 8787 },
        );
        assert!(result.is_err());
        assert!(!s.calls().contains(&"stop"));
        f.assert_old();
    }
}

#[test]
fn path_failure_after_stop_before_publish_does_not_enter_rollback() {
    let f = Fixture::new(true);
    f.previous();
    let s = FakeService::new(owned(), &[]);
    let state = f.paths.state_dir.clone();
    let other = f.home.path().join("other");
    fs::create_dir(&other).unwrap();
    s.on("stop", move |_| {
        fs::remove_dir(&state).unwrap();
        std::os::unix::fs::symlink(&other, &state).unwrap();
    });
    let error = f.install(&s).unwrap_err().to_string();
    assert!(error.contains("stop completed"), "{error}");
    assert_eq!(s.calls().iter().filter(|&&call| call == "stop").count(), 1);
    assert!(!s.calls().contains(&"disable"));
    f.assert_old();
    assert!(f.recoveries().is_empty());
}

#[test]
fn rollback_preserves_complete_previous_permission_modes() {
    if ssh_port_forwarder::platform::user::effective_uid() == 0 {
        eprintln!(
            "SKIP set-ID recovery regression: root may retain bits on write; requires non-root"
        );
        return;
    }
    for previous_mode in [0o1751, 0o6751] {
        let f = Fixture::new(true);
        f.previous();
        fs::set_permissions(
            &f.paths.installed_binary,
            fs::Permissions::from_mode(previous_mode),
        )
        .unwrap();
        assert_eq!(
            fs::metadata(&f.paths.installed_binary)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            previous_mode
        );
        let error = f
            .install(&FakeService::new(owned(), &["start"]))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("previous service files/state restored"),
            "{error}"
        );
        assert_eq!(fs::read(&f.paths.installed_binary).unwrap(), b"old binary");
        assert_eq!(
            fs::metadata(&f.paths.installed_binary)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            previous_mode
        );
        assert!(f.recoveries().is_empty());
        f.assert_config();
    }
}

#[test]
fn plain_linux_uninstall_preserves_backups_environment_sanitized_and_nonempty_bin() {
    let f = Fixture::new(true);
    f.previous();
    let backup = f.paths.config_dir.join("config.json.corrupt-123");
    let environment = f.paths.config_dir.join("environment");
    let sibling = f.paths.bin_dir.join("user-file");
    for path in [&backup, &environment, &f.paths.ssh_config_file, &sibling] {
        fs::write(path, b"keep").unwrap();
    }
    let report = uninstall(&f.paths, &f.control, &FakeService::new(owned(), &[]), false).unwrap();
    f.assert_config();
    for path in [&backup, &environment, &f.paths.ssh_config_file, &sibling] {
        assert_eq!(fs::read(path).unwrap(), b"keep");
    }
    assert!(report.log_hint.contains("journald") && report.log_hint.contains("retained"));
    assert!(!f.paths.installed_binary.exists());
    assert!(!f.paths.service_file.exists());
}

#[test]
fn fresh_failed_recovery_metadata_records_absent_files_without_config_bytes() {
    let f = Fixture::new(true);
    let s = FakeService::new(ServiceState::Absent, &["start", "stop"]);
    let error = f.install(&s).unwrap_err().to_string();
    assert!(error.contains("injected start") && error.contains("injected stop"));
    let snapshot = f.recoveries().pop().unwrap();
    let metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(snapshot.join("metadata.json")).unwrap()).unwrap();
    assert_eq!(metadata["enabled"], false);
    assert_eq!(metadata["running"], false);
    for file in metadata["files"].as_array().unwrap() {
        assert_eq!(file["absent"], true);
        assert!(file["mode"].is_null());
    }
    assert!(!snapshot.join("binary").exists());
    assert!(!snapshot.join("service").exists());
    assert!(!f.paths.config_file.exists());
}

#[test]
fn effective_inspection_and_reload_errors_need_fresh_stop_proof_before_restore() {
    for primary in ["inspect", "reload"] {
        let f = Fixture::new(true);
        f.previous();
        let s = FakeService::new(owned(), &[]);
        let failures = s.failures.clone();
        s.on("reload", move |_| {
            *failures.lock().unwrap() = vec![primary, "stop"];
        });
        let error = f.install(&s).unwrap_err().to_string();
        assert!(
            error.contains(&format!("injected {primary}")) && error.contains("injected stop"),
            "{error}"
        );
        assert!(!s.calls().contains(&"disable"));
        assert_eq!(fs::read(&f.paths.installed_binary).unwrap(), b"new binary");
        assert_eq!(fs::read(&f.paths.service_file).unwrap(), b"new unit");
        f.assert_config();
        assert_eq!(f.recoveries().len(), 1);
    }
}

#[test]
fn shared_parent_retarget_cannot_publish_delete_or_restore_another_installation() {
    for operation in ["install", "uninstall", "recovery"] {
        let mut f = Fixture::new(true);
        let original = f.home.path().join("original");
        let replacement = f.home.path().join("replacement");
        let alias = f.home.path().join("alias");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&replacement).unwrap();
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        let env = LinuxEnv {
            data_home: Some(alias.clone().into_os_string()),
            ..LinuxEnv::default()
        };
        f.paths = AppPaths::for_linux(f.home.path(), &env, None).unwrap();
        f.previous();
        let other_binary = replacement.join("ssh-port-forwarder/bin/ssh-port-forwarder");
        fs::create_dir_all(other_binary.parent().unwrap()).unwrap();
        fs::write(&other_binary, b"unrelated binary").unwrap();
        let failures = if operation == "recovery" {
            vec!["start"]
        } else {
            vec![]
        };
        let s = FakeService::new(owned(), &failures);
        s.on(
            if operation == "install" {
                "stop"
            } else {
                "disable"
            },
            move |_| {
                fs::remove_file(&alias).unwrap();
                std::os::unix::fs::symlink(&replacement, &alias).unwrap();
            },
        );
        let result = if operation == "uninstall" {
            uninstall(&f.paths, &f.control, &s, true).map(|_| ())
        } else {
            f.install(&s).map(|_| ())
        };
        assert!(result.is_err(), "{operation}");
        assert_eq!(
            fs::read(&other_binary).unwrap(),
            b"unrelated binary",
            "{operation}"
        );
        let old_binary = original.join("ssh-port-forwarder/bin/ssh-port-forwarder");
        assert_eq!(
            fs::read(&old_binary).unwrap(),
            if operation == "recovery" {
                b"new binary"
            } else {
                b"old binary"
            }
        );
        let snapshots: Vec<_> = fs::read_dir(original.join("ssh-port-forwarder"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("recovery-"))
            .collect();
        assert_eq!(
            snapshots.len(),
            usize::from(operation == "recovery"),
            "{operation}"
        );
        if operation == "recovery" {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains(snapshots[0].path().to_str().unwrap())
            );
        }
        f.assert_config();
    }
}

#[test]
fn service_parent_retarget_cannot_replace_or_delete_a_foreign_unit() {
    for operation in ["install", "uninstall", "recovery"] {
        let f = Fixture::new(true);
        f.previous();
        let alias = f.paths.service_file.parent().unwrap().to_path_buf();
        let original = alias.with_file_name("original");
        let replacement = alias.with_file_name("replacement");
        fs::rename(&alias, &original).unwrap();
        fs::create_dir(&replacement).unwrap();
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        let foreign = replacement.join("ssh-port-forwarder.service");
        fs::write(&foreign, b"foreign unit").unwrap();
        let failures = if operation == "recovery" {
            vec!["start"]
        } else {
            vec![]
        };
        let s = FakeService::new(owned(), &failures);
        s.on(
            if operation == "install" {
                "stop"
            } else {
                "disable"
            },
            move |_| {
                fs::remove_file(&alias).unwrap();
                std::os::unix::fs::symlink(&replacement, &alias).unwrap();
            },
        );
        let result = if operation == "uninstall" {
            uninstall(&f.paths, &f.control, &s, true).map(|_| ())
        } else {
            f.install(&s).map(|_| ())
        };
        assert!(result.is_err());
        assert_eq!(fs::read(&foreign).unwrap(), b"foreign unit");
        assert_eq!(
            fs::read(original.join("ssh-port-forwarder.service")).unwrap(),
            if operation == "recovery" {
                b"new unit"
            } else {
                b"old unit"
            }
        );
        assert_eq!(f.recoveries().len(), usize::from(operation == "recovery"));
        f.assert_config();
    }
}
