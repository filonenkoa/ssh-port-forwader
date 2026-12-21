use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nix::sys::signal::kill;
use nix::unistd::Pid;
use ssh_port_forwarder::manager::{
    ManagerError, ManagerOptions, TunnelManager, TunnelState, TunnelView,
};
use ssh_port_forwarder::model::TunnelInput;
use ssh_port_forwarder::store::{AppConfig, ConfigStore};
use tempfile::TempDir;
use tokio::time::sleep;
use uuid::Uuid;

#[path = "support/listener.rs"]
mod listener;

fn input(name: &str, enabled: bool, local_port: u16) -> TunnelInput {
    TunnelInput {
        name: name.to_string(),
        enabled,
        ssh_host: "demo".to_string(),
        ssh_user: None,
        ssh_port: None,
        identity_file: None,
        local_bind: "127.0.0.1".to_string(),
        local_port,
        remote_host: "127.0.0.1".to_string(),
        remote_port: local_port,
    }
}

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
    path
}

fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn sleep_script(pid_file: &Path) -> String {
    format!(
        "#!/bin/sh\necho $$ > {}\ntrap 'exit 0' TERM\nsleep 30\n",
        quoted(pid_file)
    )
}

fn transient_script(count_file: &Path) -> String {
    format!(
        "#!/bin/sh\necho started >> {}\necho 'ssh: connect to host demo port 2222: Connection refused' >&2\nexit 255\n",
        quoted(count_file)
    )
}

fn fatal_script(count_file: &Path) -> String {
    format!(
        "#!/bin/sh\necho started >> {}\necho 'bind [127.0.0.1]:5901: Address already in use' >&2\nexit 255\n",
        quoted(count_file)
    )
}

fn attempts_script(count_file: &Path) -> String {
    listener::script(&format!(
        "count_file={}\nn=$(cat \"$count_file\" 2>/dev/null || echo 0)\nn=$((n+1))\necho \"$n\" > \"$count_file\"\necho \"attempt $n\" >&2\necho 'ssh: connect to host demo port 2222: Connection refused' >&2\nif [ \"$n\" -lt 3 ]; then\n  exit 255\nfi",
        quoted(count_file)
    ))
}

async fn manager_for(dir: &Path, script: PathBuf) -> (ConfigStore, Arc<TunnelManager>) {
    let store = ConfigStore::new(dir.join("config.json"));
    let options = ManagerOptions::for_tests(script);
    let manager = TunnelManager::new(store.clone(), options)
        .await
        .expect("manager");
    (store, manager)
}

async fn wait_for<F>(
    manager: &TunnelManager,
    id: Uuid,
    timeout: Duration,
    predicate: F,
) -> TunnelView
where
    F: Fn(&TunnelView) -> bool,
{
    tokio::time::timeout(timeout, async {
        loop {
            if let Some(view) = manager
                .list()
                .await
                .into_iter()
                .find(|view| view.tunnel.id == id)
                && predicate(&view)
            {
                return view;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for tunnel state")
}

fn is_alive(pid: i32) -> bool {
    kill(Pid::from_raw(pid), None).is_ok()
}

async fn wait_for_pid(path: &Path) -> i32 {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(contents) = fs::read_to_string(path)
                && let Ok(pid) = contents.trim().parse::<i32>()
            {
                return pid;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for pid file")
}

fn count_lines(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|contents| contents.lines().count())
        .unwrap_or_default()
}

// Ignoring TERM (including in the inherited-stderr child) exercises group KILL,
// not just direct-child termination. Markers are written only after traps exist.
fn resistant_group_script(dir: &Path) -> String {
    format!(
        "#!/bin/sh\ntrap '' TERM\necho $$ >> {}\n/bin/sh -c 'trap \"\" TERM; echo $$ >> \"$1\"; exec sleep 30' sh {} &\nwait\n",
        quoted(&dir.join("leaders")),
        quoted(&dir.join("children")),
    )
}

async fn fixture_pids(dir: &Path, count: usize) -> Vec<i32> {
    wait_for_count(&dir.join("leaders"), count).await;
    wait_for_count(&dir.join("children"), count).await;
    ["leaders", "children"]
        .into_iter()
        .flat_map(|name| {
            fs::read_to_string(dir.join(name))
                .unwrap()
                .lines()
                .map(|line| line.parse::<i32>().unwrap())
                .collect::<Vec<_>>()
        })
        .collect()
}

async fn wait_for_config(store: &ConfigStore, ready: impl Fn(&AppConfig) -> bool) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !ready(&store.load().unwrap().config) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("change was not published");
}

#[tokio::test]
async fn slow_stop_does_not_block_other_rows() {
    let dir = TempDir::new().unwrap();
    let script = write_script(dir.path(), "ssh", &resistant_group_script(dir.path()));
    let (store, manager) = manager_for(dir.path(), script).await;
    let id = manager.create(input("before", true, 6001)).await.unwrap();
    let other = manager.create(input("other", false, 6002)).await.unwrap();
    let pids = fixture_pids(dir.path(), 1).await;
    let updating = tokio::spawn({
        let manager = manager.clone();
        async move { manager.update(id, input("after", true, 6003)).await }
    });
    wait_for_config(&store, |cfg| cfg.tunnels[0].name == "after").await;
    assert_eq!(manager.view(other).await.unwrap().tunnel.name, "other");
    assert!(is_alive(pids[0]), "status read waited for the old process");
    manager
        .update(other, input("edited", false, 6002))
        .await
        .unwrap();
    let view = manager.view(id).await.unwrap();
    assert_eq!(view.tunnel.local_port, 6003);
    assert_eq!(view.state, TunnelState::Starting);
    assert!(
        is_alive(pids[0]),
        "unrelated save waited for the old process"
    );
    updating.await.unwrap().unwrap();
    assert_eq!(store.load().unwrap().config.tunnels[1].name, "edited");
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn old_port_reserved_until_reaped() {
    let dir = TempDir::new().unwrap();
    let script = write_script(dir.path(), "ssh", &resistant_group_script(dir.path()));
    let (store, manager) = manager_for(dir.path(), script).await;
    let id = manager.create(input("before", true, 6011)).await.unwrap();
    let pids = fixture_pids(dir.path(), 1).await;
    let updating = tokio::spawn({
        let manager = manager.clone();
        async move { manager.update(id, input("after", true, 6012)).await }
    });
    wait_for_config(&store, |cfg| cfg.tunnels[0].local_port == 6012).await;
    for port in [6011, 6012] {
        assert!(matches!(
            manager.create(input("conflict", true, port)).await,
            Err(ManagerError::Conflict)
        ));
    }
    assert!(is_alive(pids[0]));
    manager.start_enabled().await;
    updating.await.unwrap().unwrap();
    assert!(pids.iter().all(|pid| !is_alive(*pid)));
    manager.create(input("reuse", true, 6011)).await.unwrap();
    fixture_pids(dir.path(), 3).await;
    manager.shutdown().await.unwrap();
    assert_eq!(count_lines(&dir.path().join("leaders")), 3);
}

#[tokio::test]
async fn pending_claim_cannot_block_current_port_owners_rename() {
    let dir = TempDir::new().unwrap();
    let script = write_script(dir.path(), "ssh", &resistant_group_script(dir.path()));
    let (store, manager) = manager_for(dir.path(), script).await;
    let owner = manager.create(input("owner", true, 6091)).await.unwrap();
    let owner_pids = fixture_pids(dir.path(), 1).await;
    let other = manager.create(input("other", true, 6092)).await.unwrap();
    fixture_pids(dir.path(), 2).await;
    let retiring = tokio::spawn({
        let manager = manager.clone();
        async move { manager.set_enabled(other, false).await }
    });
    wait_for_config(&store, |cfg| !cfg.tunnels[1].enabled).await;
    let mut claim = Box::pin(manager.update(other, input("claim", true, 6091)));
    tokio::select! {
        biased;
        result = &mut claim => panic!("expected pending claim: {result:?}"),
        _ = std::future::ready(()) => {}
    }
    manager
        .update(owner, input("renamed", true, 6091))
        .await
        .expect("owner retains its port");
    assert!(!retiring.is_finished(), "rename waited for another row");
    assert!(matches!(claim.await, Err(ManagerError::Conflict)));
    retiring.await.unwrap().unwrap();
    let saved = store.load().unwrap().config;
    assert_eq!(saved.tunnels[0].name, "renamed");
    assert!(!saved.tunnels[1].enabled);
    assert!(owner_pids.iter().all(|pid| is_alive(*pid)));
    manager.shutdown().await.unwrap();
    assert_eq!(count_lines(&dir.path().join("leaders")), 2);
}

#[tokio::test]
async fn queued_row_change_reserves_port_before_competing_create() {
    queued_port_case(false).await;
}

#[tokio::test]
async fn queued_enable_reserves_port_of_preceding_disabled_edit() {
    queued_port_case(true).await;
}

async fn queued_port_case(enable_separately: bool) {
    let dir = TempDir::new().unwrap();
    let script = write_script(dir.path(), "ssh", &resistant_group_script(dir.path()));
    let (store, manager) = manager_for(dir.path(), script).await;
    let id = manager.create(input("before", true, 6071)).await.unwrap();
    let pids = fixture_pids(dir.path(), 1).await;
    let first = tokio::spawn({
        let manager = manager.clone();
        async move { manager.set_enabled(id, false).await }
    });
    wait_for_config(&store, |cfg| !cfg.tunnels[0].enabled).await;
    // Poll through admission, then drop the reply while this row is still retiring.
    let mut queued = Box::pin(manager.update(id, input("queued", !enable_separately, 6072)));
    tokio::select! {
        biased;
        result = &mut queued => panic!("expected queued update: {result:?}"),
        _ = std::future::ready(()) => {}
    }
    drop(queued);
    if enable_separately {
        tokio::select! {
            biased;
            result = manager.set_enabled(id, true) => panic!("expected queued enable: {result:?}"),
            _ = std::future::ready(()) => {}
        }
    }
    assert!(matches!(
        manager.create(input("competing", true, 6072)).await,
        Err(ManagerError::Conflict)
    ));
    manager
        .create(input("unrelated", false, 6073))
        .await
        .unwrap();
    assert!(is_alive(pids[0]), "unrelated row waited for cleanup");
    first.await.unwrap().unwrap();
    wait_for_config(&store, |cfg| cfg.tunnels[0].local_port == 6072).await;
    fixture_pids(dir.path(), 2).await;
    manager.shutdown().await.unwrap();
    assert_eq!(count_lines(&dir.path().join("leaders")), 2);
}

#[tokio::test]
async fn concurrent_edits_keep_both_rows() {
    let dir = TempDir::new().unwrap();
    let (store, manager) = manager_for(dir.path(), dir.path().join("unused")).await;
    let a = manager.create(input("A", false, 6021)).await.unwrap();
    let b = manager.create(input("B", false, 6022)).await.unwrap();
    let (one, two) = tokio::join!(
        manager.update(a, input("edited A", false, 6023)),
        manager.update(b, input("edited B", false, 6024)),
    );
    one.unwrap();
    two.unwrap();
    let saved = store.load().unwrap().config;
    assert_eq!(
        saved.tunnels[0],
        input("edited A", false, 6023).into_tunnel(a)
    );
    assert_eq!(
        saved.tunnels[1],
        input("edited B", false, 6024).into_tunnel(b)
    );
    assert_eq!(manager.get(a).await.unwrap(), saved.tunnels[0]);
    assert_eq!(manager.get(b).await.unwrap(), saved.tunnels[1]);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn rename_keeps_pid_and_history() {
    let dir = TempDir::new().unwrap();
    let script = write_script(dir.path(), "ssh", "#!/bin/sh\necho $$ >&2\nexec sleep 30\n");
    let (store, manager) = manager_for(dir.path(), script).await;
    let id = manager.create(input("before", true, 6031)).await.unwrap();
    let before = wait_for(&manager, id, Duration::from_secs(3), |v| {
        !v.stderr_tail.is_empty()
    })
    .await;
    let pid = before.stderr_tail[0].parse().unwrap();
    manager
        .update(id, input("after", true, 6031))
        .await
        .unwrap();
    let after = manager.view(id).await.unwrap();
    assert_eq!(store.load().unwrap().config.tunnels[0].name, "after");
    assert_eq!(after.tunnel.name, "after");
    assert!(is_alive(pid), "renaming stopped the original process");
    assert_eq!(after.stderr_tail, before.stderr_tail);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn no_op_keeps_config_inode() {
    let dir = TempDir::new().unwrap();
    let (store, manager) = manager_for(dir.path(), dir.path().join("unused")).await;
    let row = input("same", false, 6041);
    let id = manager.create(row.clone()).await.unwrap();
    let before = fs::metadata(store.path()).unwrap().ino();
    manager.update(id, row).await.unwrap();
    assert_eq!(fs::metadata(store.path()).unwrap().ino(), before);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_publish_preserves_actor() {
    let dir = TempDir::new().unwrap();
    let pid_file = dir.path().join("pid");
    let script = write_script(dir.path(), "ssh", &sleep_script(&pid_file));
    let (store, manager) = manager_for(dir.path(), script).await;
    let id = manager.create(input("before", true, 6051)).await.unwrap();
    let pid = wait_for_pid(&pid_file).await;
    let backup = dir.path().join("old");
    fs::rename(store.path(), &backup).unwrap();
    fs::create_dir(store.path()).unwrap();
    assert!(matches!(
        manager.update(id, input("after", true, 6052)).await,
        Err(ManagerError::Store(_))
    ));
    fs::remove_dir(store.path()).unwrap();
    fs::rename(&backup, store.path()).unwrap();
    assert_eq!(manager.get(id).await.unwrap().local_port, 6051);
    manager.create(input("reuse", true, 6052)).await.unwrap();
    assert!(is_alive(pid));
    assert_eq!(store.load().unwrap().config.tunnels[0].local_port, 6051);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelled_delete_and_disable_finish_without_shutdown() {
    for delete in [false, true] {
        let dir = TempDir::new().unwrap();
        let script = write_script(dir.path(), "ssh", &resistant_group_script(dir.path()));
        let (store, manager) = manager_for(dir.path(), script).await;
        let id = manager.create(input("old", true, 6061)).await.unwrap();
        let pids = fixture_pids(dir.path(), 1).await;
        let request = tokio::spawn({
            let manager = manager.clone();
            async move {
                if delete {
                    manager.delete(id).await
                } else {
                    manager.set_enabled(id, false).await
                }
            }
        });
        wait_for_config(&store, |cfg| {
            cfg.tunnels.is_empty() || !cfg.tunnels[0].enabled
        })
        .await;
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        for pid in pids {
            wait_for_dead(pid).await;
        }
        assert_eq!(
            manager.get(id).await.map(|row| row.enabled),
            (!delete).then_some(false)
        );
        manager.shutdown().await.unwrap();
        assert_eq!(count_lines(&dir.path().join("leaders")), 1);
    }
}

#[tokio::test]
async fn closing_rejects_mutations_without_saving() {
    let dir = TempDir::new().unwrap();
    let script = write_script(dir.path(), "ssh", "#!/bin/sh\nexit 0\n");
    let (store, manager) = manager_for(dir.path(), script).await;
    let id = manager.create(input("saved", false, 5901)).await.unwrap();
    let saved = fs::read(store.path()).unwrap();
    manager.begin_shutdown();
    assert!(manager.is_closing());
    assert!(matches!(
        manager.create(input("new", true, 5902)).await,
        Err(ManagerError::ShuttingDown)
    ));
    assert!(matches!(
        manager.update(id, input("changed", true, 5902)).await,
        Err(ManagerError::ShuttingDown)
    ));
    assert!(matches!(
        manager.set_enabled(id, true).await,
        Err(ManagerError::ShuttingDown)
    ));
    assert!(matches!(
        manager.retry(id).await,
        Err(ManagerError::ShuttingDown)
    ));
    assert!(matches!(
        manager.delete(id).await,
        Err(ManagerError::ShuttingDown)
    ));
    manager.start_enabled().await;
    assert_eq!(fs::read(store.path()).unwrap(), saved);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn closing_before_actor_start_does_not_launch_ssh() {
    let dir = TempDir::new().unwrap();
    let marker = dir.path().join("pid");
    let script = write_script(dir.path(), "ssh", &sleep_script(&marker));
    let store = ConfigStore::new(dir.path().join("config.json"));
    store
        .save(&AppConfig {
            version: 1,
            tunnels: vec![input("saved", true, 5901).into_tunnel(Uuid::new_v4())],
        })
        .unwrap();
    let manager = TunnelManager::new(store, ManagerOptions::for_tests(script))
        .await
        .unwrap();
    manager.start_enabled().await;
    // No yield since actor creation: its first poll must observe closing.
    manager.begin_shutdown();
    manager.start_enabled().await;
    manager.shutdown().await.unwrap();
    assert!(!marker.exists());
}

#[tokio::test]
async fn shutdown_stops_multiple_groups_concurrently() {
    let dir = TempDir::new().unwrap();
    let script = write_script(dir.path(), "ssh", &resistant_group_script(dir.path()));
    let mut options = ManagerOptions::for_tests(script);
    options.stop_grace = Duration::from_millis(100);
    let manager = TunnelManager::new(ConfigStore::new(dir.path().join("config.json")), options)
        .await
        .unwrap();
    for port in 5901..5905 {
        manager.create(input("group", true, port)).await.unwrap();
    }
    let pids = fixture_pids(dir.path(), 4).await;
    for leader in &pids[..4] {
        assert_eq!(
            nix::unistd::getpgid(Some(Pid::from_raw(*leader)))
                .unwrap()
                .as_raw(),
            *leader
        );
    }
    let started = std::time::Instant::now();
    manager.shutdown().await.unwrap();
    assert!(started.elapsed() < Duration::from_millis(350));
    for pid in pids {
        wait_for_dead(pid).await;
    }
    for leader in fs::read_to_string(dir.path().join("leaders"))
        .unwrap()
        .lines()
    {
        assert!(nix::sys::signal::killpg(Pid::from_raw(leader.parse().unwrap()), None).is_err());
    }
}

#[tokio::test]
async fn closing_during_update_cannot_spawn_replacement() {
    let dir = TempDir::new().unwrap();
    let script = write_script(dir.path(), "ssh", &resistant_group_script(dir.path()));
    let (_, manager) = manager_for(dir.path(), script).await;
    let id = manager.create(input("old", true, 5901)).await.unwrap();
    manager.create(input("other", true, 5902)).await.unwrap();
    let pids = fixture_pids(dir.path(), 2).await;
    let updating = {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move { manager.update(id, input("new", true, 5903)).await })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while ConfigStore::new(dir.path().join("config.json"))
            .load()
            .unwrap()
            .config
            .tunnels[0]
            .name
            != "new"
        {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let started = std::time::Instant::now();
    manager.begin_shutdown();
    assert!(matches!(
        updating.await.unwrap(),
        Err(ManagerError::ShuttingDown)
    ));
    manager.shutdown().await.unwrap();
    assert!(started.elapsed() < Duration::from_millis(850));
    assert_eq!(count_lines(&dir.path().join("leaders")), 2);
    for pid in pids {
        wait_for_dead(pid).await;
    }
}

#[tokio::test]
async fn stderr_holder_does_not_block_stop() {
    let dir = TempDir::new().unwrap();
    let pid_file = dir.path().join("pid");
    let script = write_script(
        dir.path(),
        "ssh",
        &format!(
            "#!/bin/sh\n/bin/sh -c 'trap \"\" TERM; echo $$ > \"$1\"; exec sleep 30' sh {} &\nwhile [ ! -s {} ]; do sleep 0.01; done\necho 'Permission denied' >&2\nexit 255\n",
            quoted(&pid_file),
            quoted(&pid_file)
        ),
    );
    let (_, manager) = manager_for(dir.path(), script).await;
    manager.create(input("stderr", true, 5901)).await.unwrap();
    let pid = wait_for_pid(&pid_file).await;
    let started = std::time::Instant::now();
    manager.shutdown().await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    wait_for_dead(pid).await;
}

#[tokio::test]
async fn exited_parent_with_inherited_stderr_does_not_stall_fatal_classification() {
    let dir = TempDir::new().unwrap();
    let pid_file = dir.path().join("pid");
    let script = write_script(
        dir.path(),
        "ssh",
        &format!(
            "#!/bin/sh\n/bin/sh -c 'trap \"\" TERM; echo $$ > \"$1\"; exec sleep 30' sh {} &\nwhile [ ! -s {} ]; do sleep 0.01; done\necho 'Permission denied' >&2\nexit 255\n",
            quoted(&pid_file),
            quoted(&pid_file)
        ),
    );
    let (_, manager) = manager_for(dir.path(), script).await;
    let id = manager.create(input("stderr", true, 5901)).await.unwrap();
    let pid = wait_for_pid(&pid_file).await;
    wait_for(&manager, id, Duration::from_secs(3), |view| {
        matches!(view.state, TunnelState::Error)
    })
    .await;
    assert!(!is_alive(pid));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn stop_does_not_kill_parent_group() {
    let dir = TempDir::new().unwrap();
    let pid_file = dir.path().join("pid");
    let script = write_script(dir.path(), "ssh", &sleep_script(&pid_file));
    let (_, manager) = manager_for(dir.path(), script).await;
    manager
        .create(input("own group", true, 5901))
        .await
        .unwrap();
    let pid = wait_for_pid(&pid_file).await;
    let parent_group = nix::unistd::getpgrp();
    assert_ne!(
        nix::unistd::getpgid(Some(Pid::from_raw(pid))).unwrap(),
        parent_group
    );
    manager.shutdown().await.unwrap();
    assert_eq!(nix::unistd::getpgrp(), parent_group);
    assert!(kill(Pid::from_raw(std::process::id() as i32), None).is_ok());
    wait_for_dead(pid).await;
}

#[tokio::test]
async fn simultaneous_shutdown_callers_both_wait_for_cleanup() {
    let dir = TempDir::new().unwrap();
    let script = write_script(dir.path(), "ssh", &resistant_group_script(dir.path()));
    let (_, manager) = manager_for(dir.path(), script).await;
    manager.create(input("group", true, 5901)).await.unwrap();
    let pids = fixture_pids(dir.path(), 1).await;
    let stop = || async {
        manager.shutdown().await.unwrap();
        assert!(
            pids.iter().all(|pid| !is_alive(*pid)),
            "shutdown returned before group cleanup"
        );
    };
    tokio::join!(stop(), stop());
}

#[tokio::test]
async fn cancelled_mutations_leave_group_cleanup_for_shutdown() {
    for operation in ["update", "delete", "disable"] {
        let dir = TempDir::new().unwrap();
        let script = write_script(dir.path(), "ssh", &resistant_group_script(dir.path()));
        let mut options = ManagerOptions::for_tests(script);
        options.stop_grace = Duration::from_millis(100);
        let manager = TunnelManager::new(ConfigStore::new(dir.path().join("config.json")), options)
            .await
            .unwrap();
        let id = manager.create(input("old", true, 5901)).await.unwrap();
        let pids = fixture_pids(dir.path(), 1).await;
        let mut mutation = Box::pin(async {
            match operation {
                "update" => manager.update(id, input("new", true, 5902)).await,
                "delete" => manager.delete(id).await,
                "disable" => manager.set_enabled(id, false).await,
                _ => unreachable!(),
            }
        });
        // Poll the mutation through acceptance without scheduling the worker.
        // Cancellation must not remove the manager's cleanup ownership.
        tokio::select! {
            biased;
            result = &mut mutation => panic!("expected pending mutation: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        drop(mutation);
        manager.shutdown().await.unwrap();
        assert!(
            pids.iter().all(|pid| !is_alive(*pid)),
            "{operation}: shutdown returned with live fixture processes"
        );
        assert!(nix::sys::signal::killpg(Pid::from_raw(pids[0]), None).is_err());
    }
}

async fn wait_for_count(path: &Path, expected: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while count_lines(path) < expected {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for process starts");
}

async fn wait_for_dead(pid: i32) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while is_alive(pid) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("process did not stop");
}

#[tokio::test]
async fn sleep_never_connects() {
    let dir = TempDir::new().unwrap();
    let path = dir.path();
    let script = write_script(path, "ssh", &sleep_script(&path.join("pid")));
    let (_, manager) = manager_for(path, script).await;
    let id = manager
        .create(input("sleep", true, listener::port()))
        .await
        .unwrap();
    let pid = wait_for_pid(&path.join("pid")).await;
    let view = wait_for(&manager, id, Duration::from_secs(5), |v| {
        v.state != TunnelState::Starting
    })
    .await;
    assert!(is_alive(pid));
    manager.shutdown().await.unwrap();
    assert_eq!(view.state, TunnelState::Unconfirmed);
    assert!(view.last_error.is_some());
}

#[tokio::test]
async fn other_pid_is_not_ready() {
    let dir = TempDir::new().unwrap();
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = other.local_addr().unwrap().port();
    let script = write_script(dir.path(), "ssh", "#!/bin/sh\nexec sleep 30\n");
    let (_, manager) = manager_for(dir.path(), script).await;
    let id = manager.create(input("foreign", true, port)).await.unwrap();
    let view = wait_for(&manager, id, Duration::from_secs(5), |v| {
        v.state != TunnelState::Starting
    })
    .await;
    manager.shutdown().await.unwrap();
    other.set_nonblocking(true).unwrap();
    assert_eq!(
        other.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(view.state, TunnelState::Unconfirmed);
}

#[tokio::test]
async fn exit_during_probe_wins() {
    let dir = TempDir::new().unwrap();
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let script = write_script(
        dir.path(),
        "ssh",
        "#!/bin/sh\nsleep 0.2\necho 'Permission denied' >&2\nexit 255\n",
    );
    let (_, manager) = manager_for(dir.path(), script).await;
    let id = manager
        .create(input("exit", true, other.local_addr().unwrap().port()))
        .await
        .unwrap();
    let view = wait_for(&manager, id, Duration::from_secs(5), |v| {
        v.state != TunnelState::Starting
    })
    .await;
    manager.shutdown().await.unwrap();
    assert_eq!(view.state, TunnelState::Error);
    assert_eq!(view.last_error.as_deref(), Some("Permission denied"));
    other.set_nonblocking(true).unwrap();
    assert_eq!(
        other.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn unconfirmed_does_not_reset_backoff() {
    let dir = TempDir::new().unwrap();
    let path = dir.path();
    let script = write_script(
        path,
        "ssh",
        r#"#!/bin/sh
if [ ! -f "$0.first" ]; then touch "$0.first"; exit 255; fi
echo $$ > "$0.pid"
exec sleep 30
"#,
    );
    let (_, manager) = manager_for(path, script).await;
    let id = manager
        .create(input("timeout", true, listener::port()))
        .await
        .unwrap();
    let pid = wait_for_pid(&path.join("ssh.pid")).await;
    let view = wait_for(&manager, id, Duration::from_secs(5), |v| {
        v.state != TunnelState::Starting
    })
    .await;
    assert_eq!(view.state, TunnelState::Unconfirmed);
    kill(Pid::from_raw(pid), nix::sys::signal::Signal::SIGTERM).unwrap();
    let failure = wait_for(&manager, id, Duration::from_secs(5), |v| {
        matches!(v.state, TunnelState::Retrying { .. })
    })
    .await;
    manager.shutdown().await.unwrap();
    assert!(matches!(
        failure.state,
        TunnelState::Retrying { attempt: 2, .. }
    ));
    assert_eq!(
        failure.last_error.as_deref(),
        Some("SSH-процесс завершился")
    );
}

#[tokio::test]
async fn loopback_listener_matches_ipv6_and_localhost() {
    for host in ["::1", "localhost"] {
        let dir = TempDir::new().unwrap();
        let path = dir.path();
        let script = write_script(path, "ssh", &listener::script(""));
        let (_, manager) = manager_for(path, script).await;
        let address = if host == "localhost" {
            "127.0.0.1"
        } else {
            host
        };
        let port = std::net::TcpListener::bind((address, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut row = input("loopback", true, port);
        row.local_bind = host.to_string();
        let id = manager.create(row).await.unwrap();
        let view = wait_for(&manager, id, Duration::from_secs(5), |v| {
            v.state != TunnelState::Starting
        })
        .await;
        manager.shutdown().await.unwrap();
        assert_eq!(view.state, TunnelState::Connected, "{view:?}");
        assert!(!path.join("unexpected-connection").exists());
    }
}

#[tokio::test]
async fn connected_session_retries_despite_partial_bind_warning() {
    let dir = TempDir::new().unwrap();
    let script = write_script(
        dir.path(),
        "ssh",
        &listener::script("echo 'bind [::1]: Address already in use' >&2"),
    );
    let (_, manager) = manager_for(dir.path(), script).await;
    let mut tunnel = input("partial", true, listener::port());
    tunnel.local_bind = "localhost".into();
    let id = manager.create(tunnel).await.unwrap();
    wait_for(&manager, id, Duration::from_secs(5), |v| {
        v.state == TunnelState::Connected && !v.stderr_tail.is_empty()
    })
    .await;
    let pid = wait_for_pid(&dir.path().join("listening")).await;
    kill(Pid::from_raw(pid), nix::sys::signal::Signal::SIGTERM).unwrap();
    let failure = wait_for(&manager, id, Duration::from_secs(5), |v| {
        matches!(v.state, TunnelState::Error | TunnelState::Retrying { .. })
    })
    .await;
    manager.shutdown().await.unwrap();
    assert!(
        matches!(failure.state, TunnelState::Retrying { attempt: 1, .. }),
        "{failure:?}"
    );
    assert_eq!(
        failure.last_error.as_deref(),
        Some("SSH-процесс завершился")
    );
    assert_eq!(failure.stderr_tail, ["bind [::1]: Address already in use"]);
}

#[tokio::test]
async fn invalid_utf8_does_not_hide_later_fatal_diagnostic() {
    let dir = TempDir::new().unwrap();
    let script = write_script(
        dir.path(),
        "ssh",
        "#!/bin/sh\nprintf 'helper: \\377\\nPermission denied (publickey).\\n' >&2\nexit 255\n",
    );
    let (_, manager) = manager_for(dir.path(), script).await;
    let id = manager
        .create(input("encoding", true, listener::port()))
        .await
        .unwrap();
    let failure = wait_for(&manager, id, Duration::from_secs(4), |v| {
        matches!(v.state, TunnelState::Error | TunnelState::Retrying { .. })
    })
    .await;
    manager.shutdown().await.unwrap();
    assert_eq!(failure.state, TunnelState::Error);
    assert_eq!(
        failure.stderr_tail,
        ["helper: �", "Permission denied (publickey)."]
    );
    assert_eq!(
        failure.last_error.as_deref(),
        Some("Permission denied (publickey).")
    );
}

#[tokio::test]
async fn duplicate_ids_are_isolated_until_next_save() {
    let dir = TempDir::new().unwrap();
    let store = ConfigStore::new(dir.path().join("config.json"));
    let id = Uuid::new_v4();
    let first = input("first", false, 6000).into_tunnel(id);
    let other = input("other", false, 6001).into_tunnel(Uuid::new_v4());
    store
        .save(&AppConfig {
            version: 1,
            tunnels: vec![
                first.clone(),
                input("second", true, 6002).into_tunnel(id),
                other.clone(),
                input("third", true, 6003).into_tunnel(id),
            ],
        })
        .unwrap();
    let original = fs::read(store.path()).unwrap();
    let (_, manager) = manager_for(dir.path(), dir.path().join("unused")).await;
    let rows = manager.list().await;
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].tunnel, first);
    assert_eq!(rows[2].tunnel, other);
    assert!(rows.iter().all(|row| !row.tunnel.enabled));
    assert_eq!(
        rows.iter()
            .map(|v| v.tunnel.id)
            .collect::<std::collections::HashSet<_>>()
            .len(),
        4
    );
    assert!(manager.startup_warning().unwrap().contains("UUID"));
    assert_eq!(fs::read(store.path()).unwrap(), original);
    manager.delete(id).await.unwrap();
    let saved = store.load().unwrap();
    assert!(saved.warning.is_none());
    assert_eq!(
        saved.config.tunnels,
        rows.into_iter()
            .skip(1)
            .map(|row| row.tunnel)
            .collect::<Vec<_>>()
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn confirmed_connection_resets_backoff() {
    let dir = TempDir::new().unwrap();
    let path = dir.path();
    let script = write_script(path, "ssh", &attempts_script(&path.join("attempts")));
    let (_, manager) = manager_for(path, script).await;
    let id = manager
        .create(input("reset", true, listener::port()))
        .await
        .unwrap();
    wait_for(&manager, id, Duration::from_secs(5), |v| {
        v.state == TunnelState::Connected
    })
    .await;
    let pid = wait_for_pid(&path.join("listening")).await;
    kill(Pid::from_raw(pid), nix::sys::signal::Signal::SIGTERM).unwrap();
    let failure = wait_for(&manager, id, Duration::from_secs(5), |v| {
        matches!(v.state, TunnelState::Retrying { .. })
    })
    .await;
    manager.shutdown().await.unwrap();
    assert!(!path.join("unexpected-connection").exists());
    assert!(
        matches!(failure.state, TunnelState::Retrying { attempt: 1, .. }),
        "{failure:?}"
    );
}

#[tokio::test]
async fn starts_enabled_tunnel_from_saved_config() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("pid");
    let script = write_script(dir.path(), "ssh", &listener::script(""));
    let store = ConfigStore::new(dir.path().join("config.json"));
    let tunnel = input("saved", true, listener::port()).into_tunnel(Uuid::new_v4());
    store
        .save(&AppConfig {
            version: 1,
            tunnels: vec![tunnel.clone()],
        })
        .expect("save config");

    let manager = TunnelManager::new(store, ManagerOptions::for_tests(script))
        .await
        .expect("manager");
    manager.start_enabled().await;

    wait_for(&manager, tunnel.id, Duration::from_secs(5), |view| {
        matches!(view.state, TunnelState::Connected)
    })
    .await;
    let pid = wait_for_pid(&pid_file).await;
    assert!(is_alive(pid));

    manager.shutdown().await.unwrap();
    wait_for_dead(pid).await;
}

#[tokio::test]
async fn transient_failure_enters_retrying_and_retries() {
    let dir = TempDir::new().expect("tempdir");
    let count_file = dir.path().join("starts");
    let script = write_script(dir.path(), "ssh", &transient_script(&count_file));
    let (_store, manager) = manager_for(dir.path(), script).await;
    let id = manager
        .create(input("retry", true, 5901))
        .await
        .expect("create");

    wait_for(&manager, id, Duration::from_secs(5), |view| {
        matches!(view.state, TunnelState::Retrying { .. })
    })
    .await;
    wait_for_count(&count_file, 2).await;

    let view = wait_for(&manager, id, Duration::from_secs(5), |view| {
        matches!(view.state, TunnelState::Retrying { .. })
    })
    .await;
    assert!(
        view.last_error
            .as_deref()
            .is_some_and(|error| error.contains("Connection refused"))
    );

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn old_fatal_does_not_poison_retry() {
    let dir = TempDir::new().unwrap();
    let script = write_script(
        dir.path(),
        "ssh",
        r#"#!/bin/sh
if [ ! -f "$0.first" ]; then
    touch "$0.first"
    echo 'Permission denied' >&2
else
    echo 'Connection refused' >&2
fi
exit 255
"#,
    );
    let mut options = ManagerOptions::for_tests(script);
    options.stop_grace = Duration::from_millis(50);
    options.retry_policy.delays = vec![Duration::from_millis(400), Duration::from_secs(5)];
    let manager = TunnelManager::new(ConfigStore::new(dir.path().join("config.json")), options)
        .await
        .unwrap();
    let id = manager.create(input("history", true, 5901)).await.unwrap();
    wait_for(&manager, id, Duration::from_secs(3), |v| {
        v.state == TunnelState::Error
    })
    .await;
    manager.retry(id).await.unwrap();
    let failure = |lines| {
        wait_for(&manager, id, Duration::from_secs(3), move |v| {
            v.stderr_tail.len() >= lines
                && matches!(v.state, TunnelState::Retrying { .. } | TunnelState::Error)
        })
    };
    let second = failure(2).await;
    assert_eq!(
        second.stderr_tail,
        ["Permission denied", "Connection refused"]
    );
    assert!(
        matches!(second.state, TunnelState::Retrying { attempt: 1, .. }),
        "{second:?}"
    );
    assert_eq!(second.last_error.as_deref(), Some("Connection refused"));
    assert!(matches!(
        failure(3).await.state,
        TunnelState::Retrying { attempt: 2, .. }
    ));
    manager.retry(id).await.unwrap();
    assert!(matches!(
        failure(4).await.state,
        TunnelState::Retrying { attempt: 1, .. }
    ));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn current_fatal_survives_log_rollover() {
    let dir = TempDir::new().unwrap();
    let script = write_script(
        dir.path(),
        "ssh",
        "#!/bin/sh\necho 'Permission denied' >&2\ni=0\nwhile [ \"$i\" -lt 200 ]; do echo \"line-$i\" >&2; i=$((i+1)); done\nexit 255\n",
    );
    let (_, manager) = manager_for(dir.path(), script).await;
    let id = manager.create(input("rollover", true, 5901)).await.unwrap();
    let failure = wait_for(&manager, id, Duration::from_secs(3), |v| {
        matches!(v.state, TunnelState::Retrying { .. } | TunnelState::Error)
    })
    .await;
    assert_eq!(failure.state, TunnelState::Error);
    assert_eq!(failure.last_error.as_deref(), Some("line-199"));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn silent_exit_has_own_reason() {
    let dir = TempDir::new().unwrap();
    let script = write_script(
        dir.path(),
        "ssh",
        r#"#!/bin/sh
if [ ! -f "$0.first" ]; then
    touch "$0.first"
    echo 'Connection refused' >&2
fi
exit 255
"#,
    );
    let mut options = ManagerOptions::for_tests(script);
    options.stop_grace = Duration::from_millis(50);
    options.retry_policy.delays = vec![Duration::from_millis(300), Duration::from_secs(2)];
    let manager = TunnelManager::new(ConfigStore::new(dir.path().join("config.json")), options)
        .await
        .unwrap();
    let id = manager.create(input("silent", true, 5901)).await.unwrap();
    let view = wait_for(&manager, id, Duration::from_secs(3), |v| {
        matches!(v.state, TunnelState::Retrying { attempt: 2, .. })
    })
    .await;
    assert_eq!(view.stderr_tail, ["Connection refused"]);
    assert_eq!(view.last_error.as_deref(), Some("SSH-процесс завершился"));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn retry_deadline_overlaps_cleanup() {
    let dir = TempDir::new().unwrap();
    let starts = dir.path().join("starts");
    let script = write_script(dir.path(), "ssh", &transient_script(&starts));
    let mut options = ManagerOptions::for_tests(script);
    options.retry_policy.delays = vec![Duration::from_millis(800)];
    let manager = TunnelManager::new(ConfigStore::new(dir.path().join("config.json")), options)
        .await
        .unwrap();
    manager.create(input("deadline", true, 5901)).await.unwrap();
    wait_for_count(&starts, 1).await;
    let started = std::time::Instant::now();
    wait_for_count(&starts, 2).await;
    let elapsed = started.elapsed();
    manager.shutdown().await.unwrap();
    // 500 ms TERM grace must overlap the delay, without skipping its remainder.
    assert!(
        (Duration::from_millis(700)..Duration::from_millis(1150)).contains(&elapsed),
        "{elapsed:?}"
    );
}

#[tokio::test]
async fn manual_retry_during_cleanup_replaces_due_retry_once() {
    let dir = TempDir::new().unwrap();
    let script = write_script(
        dir.path(),
        "ssh",
        &listener::script(
            r#"
echo 'Connection refused' >&2
echo $$ >> "$0.starts"
if [ -f "$0.exit" ]; then exit 255; fi
"#,
        ),
    );
    let (_, manager) = manager_for(dir.path(), script).await;
    let id = manager
        .create(input("manual", true, listener::port()))
        .await
        .unwrap();
    let starts = dir.path().join("ssh.starts");
    let first = wait_for_pid(&starts).await;
    wait_for(&manager, id, Duration::from_secs(3), |v| {
        v.state == TunnelState::Connected
    })
    .await;
    fs::write(dir.path().join("ssh.exit"), "").unwrap();
    kill(Pid::from_raw(first), nix::sys::signal::Signal::SIGTERM).unwrap();
    wait_for(&manager, id, Duration::from_secs(3), |v| {
        v.state != TunnelState::Connected
    })
    .await;
    assert!(
        is_alive(first),
        "Connected persisted through cleanup of the anchored leader"
    );
    manager.retry(id).await.unwrap();
    manager.retry(id).await.unwrap();
    wait_for_count(&starts, 2).await;
    assert!(!is_alive(first), "retry bypassed cleanup");
    let second = wait_for(&manager, id, Duration::from_secs(3), |v| {
        v.stderr_tail.len() >= 2 && matches!(v.state, TunnelState::Retrying { .. })
    })
    .await;
    assert!(matches!(
        second.state,
        TunnelState::Retrying { attempt: 1, .. }
    ));
    manager.shutdown().await.unwrap();
    assert_eq!(count_lines(&starts), 2);
}

#[tokio::test]
async fn fatal_failure_stops_automatic_retries() {
    let dir = TempDir::new().expect("tempdir");
    let count_file = dir.path().join("starts");
    let script = write_script(dir.path(), "ssh", &fatal_script(&count_file));
    let (_store, manager) = manager_for(dir.path(), script).await;
    let id = manager
        .create(input("fatal", true, 5901))
        .await
        .expect("create");

    wait_for(&manager, id, Duration::from_secs(5), |view| {
        matches!(view.state, TunnelState::Error)
    })
    .await;
    wait_for_count(&count_file, 1).await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(count_lines(&count_file), 1);

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn manual_retry_starts_failed_tunnel_immediately() {
    let dir = TempDir::new().expect("tempdir");
    let count_file = dir.path().join("starts");
    let script = write_script(dir.path(), "ssh", &fatal_script(&count_file));
    let (_store, manager) = manager_for(dir.path(), script).await;
    let id = manager
        .create(input("manual", true, 5901))
        .await
        .expect("create");

    wait_for(&manager, id, Duration::from_secs(5), |view| {
        matches!(view.state, TunnelState::Error)
    })
    .await;
    wait_for_count(&count_file, 1).await;

    manager.retry(id).await.expect("retry");
    wait_for_count(&count_file, 2).await;
    wait_for(&manager, id, Duration::from_secs(5), |view| {
        matches!(view.state, TunnelState::Error)
    })
    .await;

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn disabling_tunnel_stops_process_and_persists() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("pid");
    let script = write_script(dir.path(), "ssh", &listener::script(""));
    let (store, manager) = manager_for(dir.path(), script).await;
    let id = manager
        .create(input("disable", true, listener::port()))
        .await
        .expect("create");

    let view = wait_for(&manager, id, Duration::from_secs(5), |view| {
        matches!(view.state, TunnelState::Connected)
    })
    .await;
    assert!(view.tunnel.enabled);
    let pid = wait_for_pid(&pid_file).await;

    manager.set_enabled(id, false).await.expect("disable");
    let view = wait_for(&manager, id, Duration::from_secs(5), |view| {
        matches!(view.state, TunnelState::Disabled)
    })
    .await;
    assert!(!view.tunnel.enabled);
    wait_for_dead(pid).await;

    let loaded = store.load().expect("load config");
    assert!(!loaded.config.tunnels[0].enabled);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn creates_enabled_and_disabled_tunnels() {
    let dir = TempDir::new().expect("tempdir");
    let script = write_script(dir.path(), "ssh", &listener::script(""));
    let (store, manager) = manager_for(dir.path(), script).await;

    let enabled_id = manager
        .create(input("enabled", true, listener::port()))
        .await
        .expect("create enabled");
    let disabled_id = manager
        .create(input("disabled", false, 8080))
        .await
        .expect("create disabled");

    wait_for(&manager, enabled_id, Duration::from_secs(5), |view| {
        matches!(view.state, TunnelState::Connected)
    })
    .await;
    let disabled = manager
        .list()
        .await
        .into_iter()
        .find(|view| view.tunnel.id == disabled_id)
        .expect("disabled view");
    assert!(matches!(disabled.state, TunnelState::Disabled));

    let loaded = store.load().expect("load config");
    assert_eq!(loaded.config.tunnels.len(), 2);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn updating_active_tunnel_restarts_process() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("pid");
    let script = write_script(dir.path(), "ssh", &listener::script(""));
    let (_store, manager) = manager_for(dir.path(), script).await;
    let id = manager
        .create(input("before", true, listener::port()))
        .await
        .expect("create");
    wait_for(&manager, id, Duration::from_secs(5), |view| {
        matches!(view.state, TunnelState::Connected)
    })
    .await;
    let first_pid = wait_for_pid(&pid_file).await;

    manager
        .update(id, input("after", true, listener::port()))
        .await
        .expect("update");

    let second_pid = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(pid) = fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok())
                && pid != first_pid
                && manager
                    .list()
                    .await
                    .iter()
                    .any(|view| matches!(view.state, TunnelState::Connected))
            {
                return pid;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("tunnel did not restart");
    assert_ne!(first_pid, second_pid);
    wait_for_dead(first_pid).await;

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn deleting_tunnel_stops_process_and_removes_config() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("pid");
    let script = write_script(dir.path(), "ssh", &listener::script(""));
    let (store, manager) = manager_for(dir.path(), script).await;
    let id = manager
        .create(input("delete", true, listener::port()))
        .await
        .expect("create");
    wait_for(&manager, id, Duration::from_secs(5), |view| {
        matches!(view.state, TunnelState::Connected)
    })
    .await;
    let pid = wait_for_pid(&pid_file).await;

    manager.delete(id).await.expect("delete");

    assert!(manager.list().await.is_empty());
    assert!(store.load().expect("load").config.tunnels.is_empty());
    wait_for_dead(pid).await;
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_stops_all_processes() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("pid");
    let script = write_script(dir.path(), "ssh", &listener::script(""));
    let (_store, manager) = manager_for(dir.path(), script).await;
    let id = manager
        .create(input("shutdown", true, listener::port()))
        .await
        .expect("create");
    wait_for(&manager, id, Duration::from_secs(5), |view| {
        matches!(view.state, TunnelState::Connected)
    })
    .await;
    let pid = wait_for_pid(&pid_file).await;

    manager.shutdown().await.unwrap();

    wait_for_dead(pid).await;
}

#[tokio::test]
async fn retains_log_history_across_retries_and_views_single_tunnel() {
    let dir = TempDir::new().expect("tempdir");
    let count_file = dir.path().join("attempts");
    let script = write_script(dir.path(), "ssh", &attempts_script(&count_file));
    let (_store, manager) = manager_for(dir.path(), script).await;
    let id = manager
        .create(input("logs", true, listener::port()))
        .await
        .expect("create");

    let view = wait_for(&manager, id, Duration::from_secs(5), |view| {
        matches!(view.state, TunnelState::Connected)
            && view
                .stderr_tail
                .iter()
                .any(|line| line.contains("attempt 2"))
    })
    .await;

    assert!(
        view.stderr_tail
            .iter()
            .any(|line| line.contains("attempt 1"))
    );
    assert!(
        view.stderr_tail
            .iter()
            .any(|line| line.contains("attempt 2"))
    );

    let single = manager.view(id).await.expect("view existing tunnel");
    assert_eq!(single.tunnel.id, id);
    assert!(manager.view(Uuid::new_v4()).await.is_none());

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejects_duplicate_enabled_local_port() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("pid");
    let script = write_script(dir.path(), "ssh", &sleep_script(&pid_file));
    let (_store, manager) = manager_for(dir.path(), script).await;

    manager
        .create(input("first", true, 5901))
        .await
        .expect("first create");
    let error = manager
        .create(input("second", true, 5901))
        .await
        .expect_err("duplicate");

    assert!(matches!(error, ManagerError::Conflict));
    manager.shutdown().await.unwrap();
}
