//! Process-scoped runtime coordinator. The caller owns the Tokio runtime and
//! must tear it down after return to cancel any undrained HTTP connections.
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;
use std::{io, net::Ipv4Addr, sync::Arc};

use super::{AppState, WebError, build_router, generate_csrf_token};
use crate::manager::{ManagerOptions, TunnelManager};
use crate::paths::AppPaths;
use crate::platform::{
    fs::{intended_path, validate_owned},
    instance::{ControlPaths, InstanceLock},
    notify,
};
use crate::{ssh_config, store::ConfigStore};

#[derive(Debug, Clone)]
pub struct RuntimeOptions {
    pub paths: AppPaths,
    pub control: ControlPaths,
    pub system_ssh_config: PathBuf,
    pub user_ssh_config: PathBuf,
    pub manager: ManagerOptions,
    pub shutdown_budget: Duration,
    pub http_drain: Duration,
    pub notify_socket: Option<OsString>,
}

/// Own the production serve runtime, including its teardown.
pub fn run_owned(serve: impl Future<Output = Result<(), WebError>>) -> Result<(), WebError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(WebError::Serve)?;
    let result = runtime.block_on(serve);
    // The coordinator already spent the shared shutdown budget. Runtime
    // Drop would wait indefinitely for blocking syscalls even on error.
    // A running save owns its instance guard through the last filesystem op.
    runtime.shutdown_background();
    result
}

pub async fn run(
    port: u16,
    options: RuntimeOptions,
    stop: impl Future<Output = ()> + Send + 'static,
) -> Result<(), WebError> {
    run_with_server(port, options, stop, |listener, router, drain| async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = drain.await;
            })
            .await
    })
    .await
}

async fn run_with_server<F, S>(
    port: u16,
    mut options: RuntimeOptions,
    stop: impl Future<Output = ()> + Send + 'static,
    server: S,
) -> Result<(), WebError>
where
    S: FnOnce(tokio::net::TcpListener, axum::Router, tokio::sync::oneshot::Receiver<()>) -> F,
    F: Future<Output = io::Result<()>>,
{
    // Keep this guard in scope through every graceful/forced cleanup branch.
    let instance = Arc::new(InstanceLock::acquire(&options.control)?);
    // Check every own root before any JSON read/recovery or sanitized write.
    // Resolve shared-parent aliases without rejecting them or changing modes;
    // absent app roots are valid (prepare_config creates only its private root).
    for root in [
        &options.paths.config_dir,
        &options.paths.data_dir,
        &options.paths.state_dir,
    ] {
        validate_owned(root, true)
            .and_then(|_| intended_path(root))
            .map_err(|source| WebError::ApplicationRoot {
                path: root.clone(),
                source,
            })?;
    }
    options.manager.ssh_config = Some(ssh_config::prepare_config(
        &options.paths,
        &options.system_ssh_config,
        &options.user_ssh_config,
    )?);
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|source| WebError::Bind { port, source })?;
    // Register synchronously, BEFORE spawning actors (not lazily when polled).
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt()).map_err(WebError::Signal)?;
    let mut terminate = signal(SignalKind::terminate()).map_err(WebError::Signal)?;
    // Loading may move corrupt JSON aside. Bind first so a port conflict
    // cannot consume the only startup warning about the backup.
    let manager = TunnelManager::with_instance(
        ConfigStore::new_with_paths(&options.paths),
        options.manager,
        Arc::downgrade(&instance),
    )?;
    let state = AppState {
        home: options.paths.home,
        startup_warning: manager.startup_warning(),
        manager: Arc::clone(&manager),
        csrf: generate_csrf_token(),
        port,
    };
    let (drain, drained) = tokio::sync::oneshot::channel();
    let serving = server(listener, build_router(state), drained);
    tokio::pin!(serving);
    manager.start_enabled().await;
    let mut serving_done = false;
    let primary = match notify::ready(options.notify_socket.as_deref()) {
        Err(error) => Some(WebError::Notify(error)),
        Ok(()) => {
            tracing::info!(%port, "WebUI listening on http://127.0.0.1:{port}");
            tokio::select! {
                _ = stop => None,
                _ = interrupt.recv() => None,
                _ = terminate.recv() => None,
                result = &mut serving => {
                    serving_done = true;
                    result.err().map(WebError::Serve)
                }
            }
        }
    };
    let http = async {
        let _ = drain.send(());
        if serving_done {
            return Ok(());
        }
        match tokio::time::timeout(options.http_drain, &mut serving).await {
            Ok(result) => result,
            // Undrained handlers are cancelled by the process-owned runtime.
            Err(_) => Ok(()),
        }
    };
    if let Some(cleanup) = finish_shutdown(&manager, instance, options.shutdown_budget, http).await
    {
        return Err(WebError::Cleanup {
            primary: primary.map(Box::new),
            cleanup,
        });
    }
    primary.map_or(Ok(()), Err)
}

pub(crate) async fn finish_shutdown(
    manager: &TunnelManager,
    _instance: Arc<InstanceLock>,
    budget: Duration,
    http: impl Future<Output = io::Result<()>>,
) -> Option<String> {
    // No await, HTTP drain, or manager mutex precedes this broadcast.
    manager.begin_shutdown();
    let deadline = tokio::time::Instant::now() + budget;
    // Keep the post-KILL check inside the same budget, even in short fixtures.
    let reserve = crate::platform::process::FORCE_REAP_LIMIT.min(budget / 2);
    let graceful_deadline = deadline - reserve;
    // Keep the original JoinSet alive into the force phase. Losing an actor's
    // lifecycle subscription alone cannot distinguish a clean exit from panic.
    let shutdown = manager.shutdown();
    tokio::pin!(shutdown);
    let (graceful, http) = tokio::join!(
        tokio::time::timeout_at(graceful_deadline, &mut shutdown),
        tokio::time::timeout_at(graceful_deadline, http)
    );
    let actors = match graceful {
        Ok(result) => Ok(result),
        Err(_) => {
            manager.request_force();
            tokio::time::timeout_at(deadline, shutdown).await
        }
    };
    let mut errors = Vec::new();
    match actors {
        Ok(Ok(())) if manager.term_interrupted() => {
            errors.push("SSH cleanup forced after graceful shutdown deadline".into());
        }
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            // A failed join is not proof of group disappearance. Keep the
            // instance guard through the original deadline, even on early error.
            tokio::time::sleep_until(deadline).await;
            errors.push(error.to_string());
        }
        Err(_) => errors.push("shutdown budget exhausted; managed work still pending".into()),
    }
    if let Ok(Err(error)) = http {
        errors.push(error.to_string());
    }
    (!errors.is_empty()).then(|| errors.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::TunnelInput,
        store::{AppConfig, ConfigStore},
    };
    use nix::{sys::signal::killpg, unistd::Pid};
    use std::os::unix::fs::PermissionsExt;
    use std::{fs, io, net::TcpListener};

    #[test]
    fn owned_runtime_teardown_respects_deadline_with_stalled_save() {
        shutdown_with_pending_save(false);
    }

    #[test]
    fn save_finishing_in_shutdown_reserve_is_not_a_timeout() {
        shutdown_with_pending_save(true);
    }

    fn shutdown_with_pending_save(finish_in_reserve: bool) {
        use crate::platform::fs::sync_fixture::ON_SYNC;
        use axum::{body::Body, http::Request};
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let paths = AppPaths::for_home(dir.path());
        let store = ConfigStore::new_with_paths(&paths);
        let control = ControlPaths::for_account_home(&dir.path().join("account"));
        let options = RuntimeOptions {
            paths,
            control: control.clone(),
            system_ssh_config: dir.path().join("system"),
            user_ssh_config: dir.path().join("user"),
            manager: ManagerOptions::for_tests(dir.path().join("unused")),
            shutdown_budget: Duration::from_millis(if finish_in_reserve { 800 } else { 250 }),
            http_drain: Duration::from_millis(50),
            notify_socket: None,
        };
        let (release, stalled) = std::sync::mpsc::channel();
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let parent = store.path().parent().unwrap().to_owned();
        let mut started = None;
        let result = run_owned(run_with_server(
            0,
            options,
            async { stopped.await.unwrap() },
            |listener, router, drain| async {
                let _listener = listener;
                let get = Request::get("/tunnels/new")
                    .header("Host", "127.0.0.1:0")
                    .body(Body::empty())
                    .unwrap();
                let page = router
                    .clone()
                    .oneshot(get)
                    .await
                    .unwrap()
                    .into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes();
                let html = std::str::from_utf8(&page).unwrap();
                let csrf = html
                    .split_once("name=\"csrf\" value=\"")
                    .unwrap()
                    .1
                    .split('"')
                    .next()
                    .unwrap();
                ON_SYNC.lock().unwrap().insert(
                    parent,
                    Box::new(move || {
                        entered.send(()).unwrap();
                        stalled
                            .recv_timeout(Duration::from_secs(2))
                            .map_err(io::Error::other)
                    }),
                );
                let post = Request::post("/tunnels")
                    .header("Host", "127.0.0.1:0")
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "csrf={csrf}&create_id={}&name=saved&ssh_host=fixture&local_port=6120&remote_port=6121", uuid::Uuid::new_v4()
                    )))
                    .unwrap();
                let request = tokio::spawn(router.oneshot(post));
                tokio::time::timeout(Duration::from_secs(3), waiting)
                    .await
                    .unwrap()
                    .unwrap();
                request.abort();
                started = Some(std::time::Instant::now());
                stop.send(()).unwrap();
                if finish_in_reserve {
                    drain.await.unwrap();
                    // This fixture reserves the last 400 ms for group cleanup.
                    // Only the published save is pending; there is no SSH child.
                    let release = release.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(550)).await;
                        release.send(()).unwrap();
                    });
                    return Ok(());
                }
                std::future::pending().await
            },
        ));
        let elapsed = started.unwrap().elapsed();
        if finish_in_reserve {
            result.unwrap();
            assert!(InstanceLock::acquire(&control).is_ok());
            assert_eq!(store.load().unwrap().config.tunnels[0].name, "saved");
            return;
        }
        assert!(
            matches!(&result, Err(WebError::Cleanup { cleanup, .. }) if cleanup.contains("budget exhausted")),
            "{result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "runtime teardown waited for save: {elapsed:?}"
        );
        assert!(InstanceLock::acquire(&control).is_err());
        assert_eq!(store.load().unwrap().config.tunnels[0].name, "saved");
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while InstanceLock::acquire(&control).is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "save retained instance after sync"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[tokio::test]
    async fn serving_error_still_stops_groups() {
        serving_error_case(false).await;
    }

    #[tokio::test]
    async fn forced_cleanup_preserves_serving_error() {
        serving_error_case(true).await;
    }

    async fn serving_error_case(force_cleanup: bool) {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let ssh = dir.path().join("ssh");
        fs::write(
            &ssh,
            format!(
                "#!/bin/sh\ntrap '' TERM\necho $$ > '{}'\nexec sleep 30\n",
                pid_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
        let paths = AppPaths::for_home(dir.path());
        let input = TunnelInput {
            name: "fixture".into(),
            enabled: true,
            ssh_host: "fixture".into(),
            ssh_user: None,
            ssh_port: None,
            identity_file: None,
            local_bind: "127.0.0.1".into(),
            local_port: 5920,
            remote_host: "127.0.0.1".into(),
            remote_port: 5920,
        };
        ConfigStore::new_with_paths(&paths)
            .save(&AppConfig {
                version: 1,
                tunnels: vec![input.into_tunnel(uuid::Uuid::new_v4())],
            })
            .unwrap();
        let control = ControlPaths::for_account_home(&dir.path().join("synthetic-account"));
        let mut options = RuntimeOptions {
            paths,
            control: control.clone(),
            system_ssh_config: dir.path().join("system"),
            user_ssh_config: dir.path().join("user"),
            manager: ManagerOptions::for_tests(ssh),
            shutdown_budget: Duration::from_secs(3),
            http_drain: Duration::from_millis(100),
            notify_socket: None,
        };
        if force_cleanup {
            options.manager.stop_grace = Duration::from_secs(10);
            options.shutdown_budget = Duration::from_millis(300);
        }
        let port = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let result = run_with_server(
            port,
            options,
            std::future::pending(),
            |listener, _router, _drain| async {
                tokio::time::timeout(Duration::from_secs(3), async {
                    while !pid_file.exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                assert!(crate::platform::instance::InstanceLock::acquire(&control).is_err());
                drop(listener);
                Err(io::Error::other("injected serving failure"))
            },
        )
        .await;
        if force_cleanup {
            match &result {
                Err(WebError::Cleanup {
                    primary: Some(primary),
                    cleanup,
                }) => {
                    assert!(matches!(primary.as_ref(), WebError::Serve(_)));
                    assert!(cleanup.contains("SSH cleanup forced"));
                    assert!(!cleanup.contains("budget exhausted"));
                }
                _ => panic!("primary/cleanup errors lost: {result:?}"),
            }
        } else {
            assert!(matches!(result, Err(WebError::Serve(_))), "{result:?}");
        }
        let pid: i32 = fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            killpg(Pid::from_raw(pid), None),
            Err(nix::errno::Errno::ESRCH)
        );
        assert!(crate::platform::instance::InstanceLock::acquire(&control).is_ok());
        assert!(TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).is_ok());
    }
}
