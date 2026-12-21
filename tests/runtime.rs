use std::fs;
use std::future::pending;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
use ssh_port_forwarder::manager::ManagerOptions;
use ssh_port_forwarder::model::TunnelInput;
use ssh_port_forwarder::paths::{AppPaths, LinuxEnv};
use ssh_port_forwarder::platform::instance::{ControlPaths, InstanceLock};
use ssh_port_forwarder::store::{AppConfig, ConfigStore};
use ssh_port_forwarder::web::runtime::{RuntimeOptions, run, run_owned};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

fn free_port() -> u16 {
    static USED: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());
    loop {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut used = USED.lock().unwrap();
        if !used.contains(&port) {
            used.push(port);
            return port;
        }
    }
}

fn options(root: &Path) -> RuntimeOptions {
    let ssh = root.join("fake-ssh");
    fs::write(
        &ssh,
        format!(
            "#!/bin/sh\ntrap '' TERM\nprintf '%s\\n' \"${{NOTIFY_SOCKET-unset}}\" \"${{WATCHDOG_PID-unset}}\" \"${{WATCHDOG_USEC-unset}}\" \"${{WATCHDOG_CUSTOM-unset}}\" \"${{SSH_AUTH_SOCK-unset}}\" > '{}'\necho $$ >> '{}'\nexec sleep 30\n",
            root.join("child-env").display(), root.join("pids").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    RuntimeOptions {
        paths: AppPaths::for_home(root),
        control: ControlPaths::for_account_home(&root.join("synthetic-account")),
        system_ssh_config: root.join("system-config"),
        user_ssh_config: root.join("user-config"),
        manager: ManagerOptions::for_tests(ssh),
        shutdown_budget: Duration::from_secs(3),
        http_drain: Duration::from_millis(100),
        notify_socket: None,
    }
}

fn enable_tunnel(options: &RuntimeOptions) {
    let input = TunnelInput {
        name: "fixture".into(),
        enabled: true,
        ssh_host: "fixture".into(),
        ssh_user: None,
        ssh_port: None,
        identity_file: None,
        local_bind: "127.0.0.1".into(),
        local_port: 5919,
        remote_host: "127.0.0.1".into(),
        remote_port: 5919,
    };
    ConfigStore::new_with_paths(&options.paths)
        .save(&AppConfig {
            version: 1,
            tunnels: vec![input.into_tunnel(uuid::Uuid::new_v4())],
        })
        .unwrap();
}

async fn wait_file(path: &Path) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = fs::read_to_string(path)
                && !text.is_empty()
            {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fixture did not start")
}

async fn wait_http(port: u16) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(mut stream) = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
                stream.write_all(format!("GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).await.unwrap();
                assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("HTTP did not become ready");
}

async fn disconnect_after_publish(port: u16, store: &ConfigStore) {
    let id = store.load().unwrap().config.tunnels[0].id;
    let connect = || tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port));
    let mut edit = connect().await.unwrap();
    edit.write_all(
        format!(
            "GET /tunnels/{id}/edit HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut html = String::new();
    edit.read_to_string(&mut html).await.unwrap();
    assert!(html.starts_with("HTTP/1.1 200"), "{html}");
    let hidden = |name: &str| {
        html.split_once(&format!("name=\"{name}\" value=\""))
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
    };
    let csrf = hidden("csrf");
    let version = hidden("version");
    let body = format!(
        "csrf={csrf}&version={version}&name=edited&enabled=1&ssh_host=fixture&local_port=5921&remote_port=5919"
    );
    let mut request = connect().await.unwrap();
    let post = format!(
        "POST /tunnels/{id} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
         Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    request.write_all(post.as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let saved = store.load().unwrap().config;
            if saved.tunnels[0].local_port == 5921 {
                assert!(saved.tunnels[0].enabled);
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("POST did not publish updated JSON");
    drop(request);
}

#[tokio::test]
async fn disconnect_after_commit_finishes_update() {
    let dir = tempfile::tempdir().unwrap();
    let options = options(dir.path());
    enable_tunnel(&options);
    let store = ConfigStore::new_with_paths(&options.paths);
    let port = free_port();
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(run(port, options, async { stopped.await.unwrap() }));
    wait_http(port).await;
    let pids = dir.path().join("pids");
    let first = Pid::from_raw(wait_file(&pids).await.trim().parse().unwrap());
    disconnect_after_publish(port, &store).await;
    assert!(
        kill(first, None).is_ok(),
        "disconnect missed cleanup window"
    );
    let replacement = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(pid) = fs::read_to_string(&pids).unwrap().lines().nth(1) {
                break Pid::from_raw(pid.parse().unwrap());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("saved enabled route has no replacement process");
    assert_ne!(replacement, first);
    assert!(killpg(first, None).is_err());
    assert!(kill(replacement, None).is_ok());
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
    assert!(killpg(replacement, None).is_err());
    assert_eq!(fs::read_to_string(pids).unwrap().lines().count(), 2);
}

#[tokio::test]
async fn forced_shutdown_owns_retiring_group() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = options(dir.path());
    options.manager.stop_grace = Duration::from_secs(10);
    options.shutdown_budget = Duration::from_millis(300);
    enable_tunnel(&options);
    let store = ConfigStore::new_with_paths(&options.paths);
    let control = options.control.clone();
    let port = free_port();
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(run(port, options, async { stopped.await.unwrap() }));
    wait_http(port).await;
    let pids = dir.path().join("pids");
    let first = Pid::from_raw(wait_file(&pids).await.trim().parse().unwrap());
    disconnect_after_publish(port, &store).await;
    let start = std::time::Instant::now();
    stop.send(()).unwrap();
    assert!(task.await.unwrap().is_err());
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(killpg(first, None), Err(nix::errno::Errno::ESRCH));
    assert_eq!(fs::read_to_string(pids).unwrap().lines().count(), 1);
    assert!(InstanceLock::acquire(&control).is_ok());
}

#[tokio::test]
async fn occupied_port_preserves_recovery_warning_for_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let options = options(dir.path());
    let store = ConfigStore::new_with_paths(&options.paths);
    fs::create_dir_all(&options.paths.config_dir).unwrap();
    fs::write(store.path(), b"broken config").unwrap();
    let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = occupied.local_addr().unwrap().port();
    assert!(matches!(
        run(port, options, pending()).await,
        Err(ssh_port_forwarder::web::WebError::Bind { .. })
    ));
    assert_eq!(fs::read(store.path()).unwrap(), b"broken config");
    assert!(store.load().unwrap().warning.unwrap().contains(".corrupt-"));
}

#[tokio::test]
async fn occupied_http_port_starts_zero_ssh() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = options(dir.path());
    enable_tunnel(&options);
    let notify = tokio::net::UnixDatagram::bind(dir.path().join("notify")).unwrap();
    options.notify_socket = Some(dir.path().join("notify").into_os_string());
    let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = occupied.local_addr().unwrap().port();
    let control = options.control.clone();
    assert!(run(port, options, pending()).await.is_err());
    assert!(!dir.path().join("pids").exists());
    assert!(
        tokio::time::timeout(Duration::from_millis(50), notify.recv(&mut [0; 32]))
            .await
            .is_err()
    );
    assert!(InstanceLock::acquire(&control).is_ok());
}

#[tokio::test]
async fn restart_refreshes_sanitized_includes() {
    let dir = tempfile::tempdir().unwrap();
    let options = options(dir.path());
    fs::write(&options.user_ssh_config, "Include child\nPort 2222\n").unwrap();
    for user in ["before", "after"] {
        fs::write(
            dir.path().join("child"),
            format!("User {user}\nHost work\n"),
        )
        .unwrap();
        run(free_port(), options.clone(), async {}).await.unwrap();
        let result = std::process::Command::new("ssh")
            .args(["-G", "-F"])
            .arg(&options.paths.ssh_config_file)
            .arg("other")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let config = String::from_utf8(result.stdout).unwrap();
        assert!(config.lines().any(|line| line == format!("user {user}")));
        assert!(config.lines().any(|line| line == "port 2222"));
    }
}

#[tokio::test]
async fn instance_lock_precedes_config_recovery_and_sanitized_write() {
    let dir = tempfile::tempdir().unwrap();
    let options = options(dir.path());
    let _lock = InstanceLock::acquire(&options.control).unwrap();
    let store = ConfigStore::new_with_paths(&options.paths);
    fs::create_dir_all(options.paths.config_file.parent().unwrap()).unwrap();
    fs::write(store.path(), b"broken config").unwrap();
    let config = options.paths.config_file.clone();
    let sanitized = options.paths.ssh_config_file.clone();
    assert!(run(free_port(), options, pending()).await.is_err());
    assert_eq!(fs::read(config).unwrap(), b"broken config");
    assert!(!sanitized.exists());
}

fn linux_options(root: &Path) -> RuntimeOptions {
    let mut options = options(root);
    options.paths = AppPaths::for_linux(root, &LinuxEnv::default(), None).unwrap();
    assert_ne!(options.paths.config_dir, options.paths.state_dir);
    options
}

async fn rejected_root_starts_nothing(root: &Path, mut options: RuntimeOptions, bad: &Path) {
    let notify = tokio::net::UnixDatagram::bind(root.join("notify")).unwrap();
    options.notify_socket = Some(root.join("notify").into_os_string());
    let sanitized = options.paths.ssh_config_file.clone();
    let config = options.paths.config_file.clone();
    let before = fs::read(&config).ok();
    let control = options.control.clone();
    let result = run(free_port(), options, async {}).await;
    assert!(result.is_err(), "unsafe root {} accepted", bad.display());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains(&*bad.to_string_lossy())
    );
    assert!(!root.join("pids").exists(), "SSH started from unsafe roots");
    assert!(
        !sanitized.exists(),
        "sanitized state written before validation"
    );
    assert_eq!(fs::read(config).ok(), before);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), notify.recv(&mut [0; 32]))
            .await
            .is_err()
    );
    assert!(InstanceLock::acquire(&control).is_ok());
}

#[tokio::test]
async fn linux_layout_symlink_app_roots_rejected_before_config_or_state_io() {
    for which in ["config", "data", "state"] {
        let dir = tempfile::tempdir().unwrap();
        let options = linux_options(dir.path());
        enable_tunnel(&options);
        let bad = match which {
            "config" => &options.paths.config_dir,
            "data" => &options.paths.data_dir,
            _ => &options.paths.state_dir,
        }
        .clone();
        let other = dir.path().join("other-app-root");
        fs::create_dir_all(bad.parent().unwrap()).unwrap();
        if bad.exists() {
            // The symlinked config root contains valid enabled version-1 JSON.
            fs::rename(&bad, &other).unwrap();
        } else {
            fs::create_dir(&other).unwrap();
        }
        symlink(&other, &bad).unwrap();
        rejected_root_starts_nothing(dir.path(), options, &bad).await;
    }
}

#[tokio::test]
async fn linux_layout_non_directory_app_roots_rejected_before_state_write() {
    for which in ["config", "data", "state"] {
        let dir = tempfile::tempdir().unwrap();
        let options = linux_options(dir.path());
        let bad = match which {
            "config" => &options.paths.config_dir,
            "data" => &options.paths.data_dir,
            _ => &options.paths.state_dir,
        }
        .clone();
        fs::create_dir_all(bad.parent().unwrap()).unwrap();
        fs::write(&bad, b"not a directory").unwrap();
        rejected_root_starts_nothing(dir.path(), options, &bad).await;
        assert_eq!(fs::read(bad).unwrap(), b"not a directory");
    }
}

#[tokio::test]
async fn linux_layout_foreign_app_roots_rejected_before_state_write() {
    if !nix::unistd::geteuid().is_root() {
        let dir = tempfile::tempdir().unwrap();
        let mut options = linux_options(dir.path());
        enable_tunnel(&options);
        // Runtime never reads/writes data-root contents. Use only read-only
        // metadata of a known foreign directory when chown is unavailable;
        // JSON, sanitized state, control locks and SSH stay in the temp fixture.
        let foreign = Path::new("/");
        let before = fs::metadata(foreign).unwrap();
        assert_ne!(before.uid(), nix::unistd::geteuid().as_raw());
        options.paths.data_dir = foreign.to_path_buf();
        rejected_root_starts_nothing(dir.path(), options, foreign).await;
        let after = fs::metadata(foreign).unwrap();
        assert_eq!(after.uid(), before.uid());
        assert_eq!(after.permissions().mode(), before.permissions().mode());
        eprintln!(
            "SKIP chowned temp config/state cases: requires root; read-only foreign data-root rejection executed"
        );
        return;
    }
    for which in ["config", "data", "state"] {
        let dir = tempfile::tempdir().unwrap();
        let options = linux_options(dir.path());
        enable_tunnel(&options);
        let bad = match which {
            "config" => &options.paths.config_dir,
            "data" => &options.paths.data_dir,
            _ => &options.paths.state_dir,
        }
        .clone();
        fs::create_dir_all(&bad).unwrap();
        nix::unistd::chown(&bad, Some(nix::unistd::Uid::from_raw(65534)), None).unwrap();
        rejected_root_starts_nothing(dir.path(), options, &bad).await;
        assert_eq!(fs::metadata(&bad).unwrap().uid(), 65534);
    }
}

#[tokio::test]
async fn linux_layout_shared_parent_aliases_and_absent_app_roots_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = linux_options(dir.path());
    let shared = dir.path().join("shared");
    let alias = dir.path().join("shared-alias");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o750)).unwrap();
    symlink(&shared, &alias).unwrap();
    options.paths = AppPaths::for_linux(
        dir.path(),
        &LinuxEnv {
            config_home: Some(alias.join("config").into_os_string()),
            data_home: Some(alias.join("data").into_os_string()),
            state_home: Some(alias.join("state").into_os_string()),
        },
        None,
    )
    .unwrap();
    assert!(!options.paths.config_dir.exists());
    assert!(!options.paths.data_dir.exists());
    assert!(!options.paths.state_dir.exists());
    let paths = options.paths.clone();
    run(free_port(), options.clone(), async {}).await.unwrap();
    assert!(paths.ssh_config_file.is_file());
    // The same shared alias also remains usable with existing enabled JSON.
    enable_tunnel(&options);
    let config_before = fs::read(&paths.config_file).unwrap();
    let port = free_port();
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(run(port, options, async {
        let _ = stopped.await;
    }));
    wait_http(port).await;
    let pid: i32 = wait_file(&dir.path().join("pids"))
        .await
        .trim()
        .parse()
        .unwrap();
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
    assert!(kill(Pid::from_raw(pid), None).is_err());
    assert_eq!(fs::read(&paths.config_file).unwrap(), config_before);
    assert_eq!(
        fs::metadata(&shared).unwrap().permissions().mode() & 0o777,
        0o750
    );
    assert_eq!(
        fs::metadata(&paths.state_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[tokio::test]
async fn manual_run_without_notify() {
    let dir = tempfile::tempdir().unwrap();
    let options = options(dir.path());
    enable_tunnel(&options);
    let control = options.control.clone();
    let port = free_port();
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(run(port, options, async {
        let _ = stopped.await;
    }));
    wait_http(port).await;
    let pid: i32 = wait_file(&dir.path().join("pids"))
        .await
        .trim()
        .parse()
        .unwrap();
    assert!(InstanceLock::acquire(&control).is_err());
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
    assert!(kill(Pid::from_raw(pid), None).is_err());
    assert!(InstanceLock::acquire(&control).is_ok());
    assert!(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn ready_follows_bind_and_instance_lock() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = options(dir.path());
    let notify = tokio::net::UnixDatagram::bind(dir.path().join("notify")).unwrap();
    options.notify_socket = Some(dir.path().join("notify").into_os_string());
    let mut second = options.clone();
    second.paths = AppPaths::for_home(&dir.path().join("other-state"));
    let port = free_port();
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(run(port, options, async {
        let _ = stopped.await;
    }));
    let mut datagram = [0; 32];
    let n = tokio::time::timeout(Duration::from_secs(5), notify.recv(&mut datagram))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&datagram[..n], b"READY=1");
    wait_http(port).await;
    assert!(run(free_port(), second, pending()).await.is_err());
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn outer_budget_forces_groups_and_reports_incomplete_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = options(dir.path());
    options.manager.stop_grace = Duration::from_secs(10);
    options.shutdown_budget = Duration::from_millis(300);
    enable_tunnel(&options);
    let control = options.control.clone();
    let port = free_port();
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(run(port, options, async {
        let _ = stopped.await;
    }));
    wait_http(port).await;
    let pid: i32 = wait_file(&dir.path().join("pids"))
        .await
        .trim()
        .parse()
        .unwrap();
    let start = std::time::Instant::now();
    stop.send(()).unwrap();
    assert!(task.await.unwrap().is_err());
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(
        killpg(Pid::from_raw(pid), None),
        Err(nix::errno::Errno::ESRCH)
    );
    assert!(InstanceLock::acquire(&control).is_ok());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn notify_failure_stops_groups_and_releases_lock() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = options(dir.path());
    enable_tunnel(&options);
    options.notify_socket = Some(dir.path().join("missing-socket").into_os_string());
    let control = options.control.clone();
    let port = free_port();
    assert!(run(port, options, pending()).await.is_err());
    if let Ok(pids) = fs::read_to_string(dir.path().join("pids")) {
        for pid in pids.lines() {
            assert!(kill(Pid::from_raw(pid.parse().unwrap()), None).is_err());
        }
    }
    assert!(InstanceLock::acquire(&control).is_ok());
    assert!(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok());
}

// Child owns its runtime: dropping the Axum future is not connection teardown.
#[test]
fn stalled_request_exit_releases_listener() {
    const CHILD: &str = "SPF_RUNTIME_STALLED_CHILD";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let port: u16 = std::env::var("SPF_RUNTIME_PORT").unwrap().parse().unwrap();
        run_owned(async {
            let options = options(&root);
            enable_tunnel(&options);
            run(port, options, async move {
                while !root.join("stop").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
        })
        .unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "stalled_request_exit_releases_listener",
            "--nocapture",
        ])
        .env(CHILD, dir.path())
        .env("SPF_RUNTIME_PORT", port.to_string())
        .env("NOTIFY_SOCKET", "/fixture-notify-must-not-leak")
        .env("WATCHDOG_PID", "123")
        .env("WATCHDOG_USEC", "456")
        .env("WATCHDOG_CUSTOM", "future-variable")
        .env("SSH_AUTH_SOCK", "/fixture-agent")
        .spawn()
        .unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let pid = runtime.block_on(async {
        wait_http(port).await;
        let pid: i32 = wait_file(&dir.path().join("pids")).await.trim().parse().unwrap();
        let mut stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        stream.write_all(format!("POST /tunnels HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 99999\r\nContent-Type: application/x-www-form-urlencoded\r\n\r\nname=").as_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        fs::write(dir.path().join("stop"), b"stop").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().unwrap() { assert!(status.success()); break; }
            if std::time::Instant::now() > deadline {
                child.kill().unwrap(); let _ = child.wait();
                let _ = killpg(Pid::from_raw(pid), Signal::SIGKILL);
                panic!("owned runtime failed to exit within budget");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        pid
    });
    assert!(killpg(Pid::from_raw(pid), None).is_err());
    assert_eq!(
        fs::read_to_string(dir.path().join("child-env")).unwrap(),
        "unset\nunset\nunset\nunset\n/fixture-agent\n"
    );
    assert!(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok());
    assert!(
        InstanceLock::acquire(&ControlPaths::for_account_home(
            &dir.path().join("synthetic-account")
        ))
        .is_ok()
    );
}
