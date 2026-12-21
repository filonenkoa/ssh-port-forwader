use std::collections::{HashMap, HashSet, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant as Deadline, timeout_at};
use uuid::Uuid;

use crate::model::{Tunnel, TunnelInput};
use crate::platform::instance::InstanceLock;
use crate::platform::listener;
use crate::platform::process::{FORCE_REAP_LIMIT, ManagedChild};
use crate::retry::RetryPolicy;
use crate::ssh::{build_ssh_spec, is_fatal_line};
use crate::store::{AppConfig, ConfigStore, StoreError};

mod mutations;

pub(crate) enum Change {
    Create(TunnelInput),
    Update(TunnelInput),
    SetEnabled(bool),
    Retry,
    Recheck,
    Delete,
}

const STDERR_TAIL_LINES: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelState {
    Disabled,
    Starting,
    Unconfirmed,
    Connected,
    Retrying { attempt: u32, retry_at: Instant },
    Error,
}

impl TunnelState {
    pub(crate) fn retry_in_secs(&self) -> Option<u64> {
        match self {
            Self::Retrying { retry_at, .. } => {
                Some(retry_at.saturating_duration_since(Instant::now()).as_secs())
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TunnelView {
    pub tunnel: Tunnel,
    pub state: TunnelState,
    pub last_error: Option<String>,
    pub stderr_tail: Vec<String>,
    pub retry_in_secs: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct ManagerOptions {
    pub ssh_program: std::path::PathBuf,
    pub ssh_config: Option<std::path::PathBuf>,
    pub retry_policy: RetryPolicy,
    pub connect_grace: Duration,
    pub stop_grace: Duration,
    pub stderr_grace: Duration,
}

impl Default for ManagerOptions {
    fn default() -> Self {
        Self {
            ssh_program: std::path::PathBuf::from("/usr/bin/ssh"),
            ssh_config: None,
            retry_policy: RetryPolicy::default(),
            connect_grace: Duration::from_secs(30),
            stop_grace: Duration::from_secs(5),
            stderr_grace: Duration::from_millis(250),
        }
    }
}

impl ManagerOptions {
    pub fn for_tests(ssh_program: std::path::PathBuf) -> Self {
        Self {
            ssh_program,
            ssh_config: None,
            retry_policy: RetryPolicy::for_tests(),
            connect_grace: Duration::from_secs(2),
            stop_grace: Duration::from_millis(500),
            stderr_grace: Duration::from_millis(50),
        }
    }
}

#[derive(Debug, Error)]
pub enum ManagerError {
    #[error("сервис завершает работу")]
    ShuttingDown,
    #[error("проброс не найден")]
    NotFound,
    #[error("проброс выключен")]
    Disabled,
    #[error("локальный порт уже используется другим включённым пробросом")]
    Conflict,
    #[error("проброс был изменён")]
    Stale,
    #[error("Изменения сохранены, но не применены: {0}")]
    Apply(String),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("внутренняя ошибка: {0}")]
    Internal(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Startup {
    Pending,
    Fatal,
    Confirmed,
}

#[derive(Debug, Clone)]
struct RuntimeSnapshot {
    state: TunnelState,
    last_error: Option<String>,
    stderr_tail: VecDeque<String>,
    attempt_lines: usize,
    startup: Startup,
}

impl Default for RuntimeSnapshot {
    fn default() -> Self {
        Self {
            state: TunnelState::Disabled,
            last_error: None,
            stderr_tail: VecDeque::new(),
            attempt_lines: 0,
            startup: Startup::Pending,
        }
    }
}

type Runtime = Arc<StdMutex<RuntimeSnapshot>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RouteState {
    Active,
    Publishing,
    Unverified,
    Retired,
}

impl RouteState {
    fn resolve_publication(&mut self, next: Self) -> bool {
        // Shutdown can retire the actor while the filesystem call is pending.
        if *self != Self::Publishing {
            return false;
        }
        *self = next;
        true
    }
}

struct RuntimeHandle {
    runtime: Runtime,
    tx: mpsc::Sender<ActorCommand>,
    route: watch::Sender<RouteState>,
    join: JoinHandle<Result<(), ManagerError>>,
}

impl Drop for RuntimeHandle {
    fn drop(&mut self) {
        // A cancelled shutdown may drop its join set. Leave the actor alive
        // to reap its group, with its instance guard and lifecycle subscription.
        self.route.send_replace(RouteState::Retired);
    }
}

struct Lifecycle {
    closing: watch::Sender<bool>,
    listener: listener::Observer,
    // Undrained HTTP connections must not pin the instance. Actors and
    // non-cancellable filesystem work individually take strong references.
    instance: Weak<InstanceLock>,
    force: watch::Sender<bool>,
    term_interrupted: AtomicBool,
    // This small synchronous gate orders begin_shutdown against actual OS
    // spawn, not just actor creation. It is never held across an await.
    shutdown_started: StdMutex<Option<Deadline>>,
    cleanup_errors: StdMutex<Vec<String>>,
}

impl Lifecycle {
    fn record_error(&self, error: &ManagerError) {
        let message = error.to_string();
        let mut errors = self.cleanup_errors.lock().unwrap();
        if !errors.contains(&message) {
            errors.push(message);
        }
    }

    async fn drain_probes(&self) {
        if let Err(error) = self.listener.drain().await {
            self.record_error(&ManagerError::Internal(error.to_string()));
        }
    }
}

struct Inner {
    config: AppConfig,
    // The session CSRF token outlives a deleted row. An old create form
    // must not recreate its ID, even after the process has been reaped.
    deleted_ids: HashSet<Uuid>,
    handles: HashMap<Uuid, RuntimeHandle>,
    retiring: HashMap<Uuid, Retirement>,
}

struct Retirement {
    port: u16,
    snapshot: RuntimeSnapshot,
}

impl Inner {
    fn with_snapshot<T>(&self, id: Uuid, read: impl FnOnce(&RuntimeSnapshot) -> T) -> T {
        if let Some(handle) = self.handles.get(&id) {
            let snapshot = handle.runtime.lock().unwrap_or_else(|e| e.into_inner());
            read(&snapshot)
        } else if let Some(retiring) = self.retiring.get(&id) {
            read(&retiring.snapshot)
        } else {
            read(&RuntimeSnapshot::default())
        }
    }
}

pub struct TunnelManager {
    inner: Mutex<Inner>,
    operations: StdMutex<mutations::Operations>,
    unverified: OnceLock<String>,
    writer: Mutex<()>,
    store: ConfigStore,
    options: ManagerOptions,
    startup_warning: Option<String>,
    lifecycle: Arc<Lifecycle>,
    // Remains true if a shutdown future is cancelled while owning cleanup.
    shutdown_serial: Mutex<bool>,
}

impl TunnelManager {
    pub async fn new(
        store: ConfigStore,
        options: ManagerOptions,
    ) -> Result<Arc<Self>, ManagerError> {
        Self::with_instance(store, options, Weak::new())
    }

    pub(crate) fn with_instance(
        store: ConfigStore,
        options: ManagerOptions,
        instance: Weak<InstanceLock>,
    ) -> Result<Arc<Self>, ManagerError> {
        let loaded = store.load()?;
        Ok(Arc::new(Self {
            inner: Mutex::new(Inner {
                config: loaded.config,
                deleted_ids: HashSet::new(),
                handles: HashMap::new(),
                retiring: HashMap::new(),
            }),
            operations: StdMutex::default(),
            unverified: OnceLock::new(),
            writer: Mutex::new(()),
            store,
            options,
            startup_warning: loaded.warning,
            lifecycle: Arc::new(Lifecycle {
                closing: watch::channel(false).0,
                listener: listener::Observer::default(),
                instance,
                force: watch::channel(false).0,
                term_interrupted: AtomicBool::new(false),
                shutdown_started: StdMutex::new(None),
                cleanup_errors: StdMutex::new(Vec::new()),
            }),
            shutdown_serial: Mutex::new(false),
        }))
    }

    pub fn startup_warning(&self) -> Option<String> {
        self.startup_warning.clone()
    }

    pub async fn start_enabled(&self) {
        // Do not register a previously absent actor from a snapshot being replaced.
        let _writer = self.writer.lock().await;
        let mut inner = self.inner.lock().await;
        if self.check_admission().is_err() {
            return;
        }
        let tunnels: Vec<Tunnel> = inner
            .config
            .tunnels
            .iter()
            .filter(|tunnel| tunnel.enabled)
            .cloned()
            .collect();

        for tunnel in tunnels {
            if self.start_actor(&mut inner, &tunnel).is_err() {
                break;
            }
        }
    }

    fn start_actor(&self, inner: &mut Inner, tunnel: &Tunnel) -> Result<(), ManagerError> {
        // A later unverified write fences new requests, not application of
        // an already verified route. Shutdown still excludes all spawns.
        let shutdown = self.lifecycle.shutdown_started.lock().unwrap();
        if shutdown.is_some() {
            return Err(ManagerError::ShuttingDown);
        }
        if !inner.retiring.contains_key(&tunnel.id) {
            inner
                .handles
                .entry(tunnel.id)
                .or_insert_with(|| spawn_actor(tunnel, &self.options, &self.lifecycle));
        }
        Ok(())
    }

    pub async fn list(&self) -> Vec<TunnelView> {
        let inner = self.inner.lock().await;
        inner
            .config
            .tunnels
            .iter()
            .map(|tunnel| build_view(tunnel, snapshot_for(&inner, tunnel.id)))
            .collect()
    }

    /// Project the dashboard's live fields without cloning any SSH log buffers.
    pub(crate) async fn visit_statuses(
        &self,
        mut visit: impl FnMut(&Tunnel, &TunnelState, Option<&str>, usize),
    ) {
        let inner = self.inner.lock().await;
        for tunnel in &inner.config.tunnels {
            inner.with_snapshot(tunnel.id, |snapshot| {
                visit(
                    tunnel,
                    &snapshot.state,
                    snapshot.last_error.as_deref(),
                    snapshot.stderr_tail.len(),
                );
            });
        }
    }

    pub(crate) async fn inspect_log<T>(
        &self,
        id: Uuid,
        read: impl FnOnce(&Tunnel, &TunnelState, Option<&str>, &VecDeque<String>) -> T,
    ) -> Option<T> {
        let inner = self.inner.lock().await;
        let tunnel = inner.config.tunnels.iter().find(|tunnel| tunnel.id == id)?;
        Some(inner.with_snapshot(id, |snapshot| {
            read(
                tunnel,
                &snapshot.state,
                snapshot.last_error.as_deref(),
                &snapshot.stderr_tail,
            )
        }))
    }

    pub async fn view(&self, id: Uuid) -> Option<TunnelView> {
        let inner = self.inner.lock().await;
        inner
            .config
            .tunnels
            .iter()
            .find(|tunnel| tunnel.id == id)
            .map(|tunnel| build_view(tunnel, snapshot_for(&inner, tunnel.id)))
    }

    pub async fn get(&self, id: Uuid) -> Option<Tunnel> {
        let inner = self.inner.lock().await;
        inner
            .config
            .tunnels
            .iter()
            .find(|tunnel| tunnel.id == id)
            .cloned()
    }

    pub fn begin_shutdown(&self) {
        let mut started = self.lifecycle.shutdown_started.lock().unwrap();
        if started.is_none() {
            *started = Some(Deadline::now());
            self.lifecycle.closing.send_replace(true);
        }
    }

    pub fn is_closing(&self) -> bool {
        *self.lifecycle.closing.borrow()
    }

    /// Skip the remaining TERM grace. The caller must continue polling
    /// shutdown() so every actor's join result is still accounted for.
    pub(crate) fn request_force(&self) {
        self.begin_shutdown();
        self.lifecycle.force.send_replace(true);
    }

    pub(crate) fn term_interrupted(&self) -> bool {
        self.lifecycle.term_interrupted.load(Ordering::Relaxed)
    }

    fn check_admission(&self) -> Result<(), ManagerError> {
        if self.is_closing() {
            Err(ManagerError::ShuttingDown)
        } else if let Some(reason) = self.unverified.get() {
            Err(StoreError::Unverified(reason.clone()).into())
        } else {
            Ok(())
        }
    }

    fn cleanup_budget(&self) -> Duration {
        self.options.stop_grace
            + FORCE_REAP_LIMIT
            + self.options.stderr_grace
            + Duration::from_millis(100)
    }

    pub async fn shutdown(&self) -> Result<(), ManagerError> {
        self.begin_shutdown();
        let deadline =
            self.lifecycle.shutdown_started.lock().unwrap().unwrap() + self.cleanup_budget();
        let mut incomplete = timeout_at(deadline, self.shutdown_serial.lock())
            .await
            .map_err(|_| {
                ManagerError::Internal("timed out waiting for concurrent shutdown".into())
            })?;
        if *incomplete {
            self.lifecycle.record_error(&ManagerError::Internal(
                "previous shutdown cleanup was cancelled".into(),
            ));
        }
        *incomplete = true;
        let handles: Vec<RuntimeHandle> = {
            let mut inner = timeout_at(deadline, self.inner.lock()).await.map_err(|_| {
                ManagerError::Internal("shutdown timed out waiting for manager mutex".into())
            })?;
            inner.handles.drain().map(|(_, handle)| handle).collect()
        };

        let mut joins = JoinSet::new();
        for mut handle in handles {
            joins.spawn(async move { stop_handle(&mut handle, deadline).await });
        }
        while let Some(result) = joins.join_next().await {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self.lifecycle.record_error(&error),
                Err(error) => self
                    .lifecycle
                    .record_error(&ManagerError::Internal(error.to_string())),
            }
        }
        // Acceptance subscribes synchronously. This includes operations that
        // removed a handle from the dashboard and are still joining it.
        self.lifecycle.closing.closed().await;
        if timeout_at(deadline, self.lifecycle.drain_probes())
            .await
            .is_err()
        {
            self.lifecycle.record_error(&ManagerError::Internal(
                "shutdown timed out reaping listener helpers".into(),
            ));
        }
        *incomplete = false;
        self.cleanup_result()
    }

    fn cleanup_result(&self) -> Result<(), ManagerError> {
        let errors = self.lifecycle.cleanup_errors.lock().unwrap();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(ManagerError::Internal(errors.join("; ")))
        }
    }
}

#[derive(Debug)]
enum ActorCommand {
    Retry,
    Recheck,
}

struct ActorStop {
    closing: watch::Receiver<bool>,
    route: watch::Receiver<RouteState>,
}

impl ActorStop {
    async fn wait(&mut self) {
        tokio::select! {
            _ = wait_closing(&mut self.closing) => {}
            _ = self.route.wait_for(|state| *state == RouteState::Retired) => {}
        }
    }

    fn requested(&self) -> bool {
        *self.closing.borrow() || *self.route.borrow() == RouteState::Retired
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitAction {
    Exited,
    Stop,
    Retry,
}

fn spawn_actor(
    tunnel: &Tunnel,
    options: &ManagerOptions,
    lifecycle: &Arc<Lifecycle>,
) -> RuntimeHandle {
    let runtime: Runtime = Arc::new(StdMutex::new(RuntimeSnapshot {
        state: TunnelState::Starting,
        ..Default::default()
    }));
    let (tx, rx) = mpsc::channel(8);
    let (route, state) = watch::channel(RouteState::Active);
    // Register under the spawn gate, before shutdown can start draining.
    let mut stop = ActorStop {
        closing: lifecycle.closing.subscribe(),
        route: state,
    };
    let task_runtime = Arc::clone(&runtime);
    let task_options = options.clone();
    let task_tunnel = tunnel.clone();
    let task_lifecycle = Arc::clone(lifecycle);
    let instance = lifecycle.instance.upgrade();
    let join = tokio::spawn(async move {
        let _instance = instance;
        let lifecycle = task_lifecycle;
        let result = run_tunnel(
            task_tunnel,
            Arc::clone(&task_runtime),
            task_options,
            rx,
            &mut stop,
            &lifecycle,
        )
        .await;
        if let Err(error) = &result {
            update_runtime(&task_runtime, |snapshot| {
                snapshot.state = TunnelState::Error;
                snapshot.last_error = Some(error.to_string());
            });
            lifecycle.record_error(error);
        }
        result
    });
    RuntimeHandle {
        runtime,
        tx,
        route,
        join,
    }
}

async fn run_tunnel(
    tunnel: Tunnel,
    runtime: Runtime,
    options: ManagerOptions,
    mut rx: mpsc::Receiver<ActorCommand>,
    stop: &mut ActorStop,
    lifecycle: &Lifecycle,
) -> Result<(), ManagerError> {
    let mut attempts = 0_u32;

    while !stop.requested() {
        // Coalesce retries queued during cleanup. A pending stop wins even
        // when the automatic retry deadline has already passed.
        while let Ok(command) = rx.try_recv() {
            match command {
                ActorCommand::Retry => attempts = 0,
                ActorCommand::Recheck => {} // the previous attempt has ended
            }
        }
        update_runtime(&runtime, |snapshot| {
            snapshot.state = TunnelState::Starting;
            snapshot.last_error = None;
            snapshot.attempt_lines = 0;
            snapshot.startup = Startup::Pending;
        });

        tracing::info!(
            tunnel = %tunnel.id,
            host = %tunnel.ssh_host,
            local_port = tunnel.local_port,
            "starting SSH tunnel"
        );

        let spec = build_ssh_spec(&tunnel, &options.ssh_program, options.ssh_config.as_deref());
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // systemd notification credentials belong to the main process only.
        for (key, _) in std::env::vars_os() {
            if key == "NOTIFY_SOCKET" || key.to_string_lossy().starts_with("WATCHDOG_") {
                command.env_remove(key);
            }
        }

        let spawned = {
            // A route change pauses only new launches, not the live child.
            // Keep the watch read guard through spawn so the writer cannot
            // begin publishing between our check and the OS call.
            let route = tokio::select! {
                biased;
                _ = wait_closing(&mut stop.closing) => break,
                result = stop.route.wait_for(|state| *state != RouteState::Publishing) => {
                    let Ok(route) = result else { break };
                    route
                }
            };
            let started = lifecycle.shutdown_started.lock().unwrap();
            if started.is_some() || *route == RouteState::Retired {
                break;
            }
            if *route == RouteState::Unverified {
                update_runtime(&runtime, |snapshot| {
                    snapshot.state = TunnelState::Error;
                    snapshot.last_error = Some(
                        "Не удалось подтвердить запись конфигурации. Проверьте файл и перезапустите сервис.".into(),
                    );
                });
                return Ok(());
            }
            ManagedChild::spawn(&mut command)
        };
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                let message = format!("Не удалось запустить ssh: {error}");
                tracing::error!(tunnel = %tunnel.id, %message);
                update_runtime(&runtime, |snapshot| {
                    snapshot.state = TunnelState::Error;
                    snapshot.last_error = Some(message);
                });
                if wait_for_manual_retry(&mut rx, stop).await {
                    attempts = 0;
                    continue;
                }
                break;
            }
        };

        let stderr_task = ReaderTask(child.take_stderr().map(|stderr| {
            let task_runtime = Arc::clone(&runtime);
            tokio::spawn(async move {
                read_stderr(stderr, task_runtime).await;
            })
        }));

        let action = monitor_attempt(&mut child, &runtime, &mut rx, stop, &mut attempts, |pid| {
            probe_listener(pid, &tunnel, options.connect_grace, &lifecycle.listener)
        })
        .await;

        let exited_at = Instant::now();
        update_runtime(&runtime, |snapshot| snapshot.state = TunnelState::Starting);
        let retry_at = finish_attempt(&mut child, stderr_task, &options, lifecycle, || {
            if action != WaitAction::Exited {
                return None;
            }
            attempts = attempts.saturating_add(1);
            record_exit(&runtime, attempts, exited_at, &options.retry_policy)
        })
        .await?;
        if action == WaitAction::Stop {
            break;
        }
        if action == WaitAction::Exited {
            let manual = wait_for_manual_retry(&mut rx, stop);
            let retry = if let Some(deadline) = retry_at {
                tokio::select! {
                    biased;
                    retry = manual => retry,
                    _ = tokio::time::sleep_until(deadline.into()) => continue,
                }
            } else {
                // A terminal error means the failed group has stopped.
                update_runtime(&runtime, |snapshot| snapshot.state = TunnelState::Error);
                manual.await
            };
            if !retry {
                break;
            }
        }
        attempts = 0;
    }
    update_runtime(&runtime, |snapshot| snapshot.state = TunnelState::Disabled);
    Ok(())
}

// Publish the countdown as soon as stderr reaches EOF, even during TERM grace.
// If descendants hold the pipe open, allow the normal bounded drain after KILL.
// In either case the caller cannot restart until group cleanup is confirmed.
async fn finish_attempt(
    child: &mut ManagedChild,
    mut stderr: ReaderTask,
    options: &ManagerOptions,
    lifecycle: &Lifecycle,
    on_drained: impl FnOnce() -> Option<Instant>,
) -> Result<Option<Instant>, ManagerError> {
    let mut force = lifecycle.force.subscribe();
    let cleanup = child.terminate_or_force(options.stop_grace, async {
        wait_closing(&mut force).await;
        lifecycle.term_interrupted.store(true, Ordering::Relaxed);
    });
    tokio::pin!(cleanup);
    let (result, retry_at) = tokio::select! {
        biased;
        result = &mut cleanup => {
            stderr.finish(options.stderr_grace, &mut lifecycle.closing.subscribe()).await?;
            (result, on_drained())
        }
        drained = stderr.wait() => {
            let retry_at = drained.map(|()| on_drained());
            (cleanup.await, retry_at?)
        }
    };
    result.map_err(|error| ManagerError::Internal(format!("SSH group cleanup failed: {error}")))?;
    Ok(retry_at)
}

// A dropped JoinHandle detaches its task. Readers instead abort on actor abort;
// normal cleanup explicitly aborts AND joins cancellation inside one budget.
struct ReaderTask(Option<JoinHandle<()>>);

impl ReaderTask {
    async fn wait(&mut self) -> Result<(), ManagerError> {
        if let Some(task) = &mut self.0 {
            task.await.map_err(|error| {
                ManagerError::Internal(format!("stderr reader failed: {error}"))
            })?;
        }
        Ok(())
    }

    async fn finish(
        mut self,
        grace: Duration,
        closing: &mut watch::Receiver<bool>,
    ) -> Result<(), ManagerError> {
        let deadline = Deadline::now() + grace;
        let drain_deadline = deadline - grace.min(Duration::from_millis(10));
        tokio::select! {
            biased;
            result = self.wait() => return result,
            _ = wait_closing(closing) => {}
            _ = tokio::time::sleep_until(drain_deadline) => {}
        }
        if let Some(task) = self.0.as_mut() {
            task.abort();
            timeout_at(deadline, task)
                .await
                .map_err(|_| ManagerError::Internal("stderr reader cancellation timed out".into()))?
                .or_else(|error| {
                    if error.is_cancelled() {
                        Ok(())
                    } else {
                        Err(error)
                    }
                })
                .map_err(|error| {
                    ManagerError::Internal(format!("stderr reader failed: {error}"))
                })?;
        }
        Ok(())
    }
}

impl Drop for ReaderTask {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

fn record_exit(
    runtime: &Runtime,
    attempt: u32,
    exited_at: Instant,
    policy: &RetryPolicy,
) -> Option<Instant> {
    let (message, retry_at) = update_runtime(runtime, |snapshot| {
        let message = if snapshot.attempt_lines == 0 {
            "SSH-процесс завершился".to_string()
        } else {
            snapshot.stderr_tail.back().unwrap().clone()
        };
        let retry_at = if snapshot.startup == Startup::Fatal {
            None
        } else {
            let retry_at = exited_at + policy.delay_for_attempt(attempt);
            snapshot.state = TunnelState::Retrying { attempt, retry_at };
            Some(retry_at)
        };
        snapshot.last_error = Some(message.clone());
        (message, retry_at)
    });
    if let Some(deadline) = retry_at {
        tracing::warn!(
            %message,
            attempt,
            delay_ms = (deadline - exited_at).as_millis(),
            "SSH tunnel failed; scheduling retry"
        );
    } else {
        tracing::warn!(%message, "SSH tunnel failed permanently");
    }
    retry_at
}

async fn wait_closing(closing: &mut watch::Receiver<bool>) {
    let _ = closing.wait_for(|value| *value).await;
}

async fn wait_for_manual_retry(
    rx: &mut mpsc::Receiver<ActorCommand>,
    stop: &mut ActorStop,
) -> bool {
    loop {
        tokio::select! {
            biased;
            _ = stop.wait() => return false,
            command = rx.recv() => match command {
                Some(ActorCommand::Recheck) => continue,
                Some(ActorCommand::Retry) => return true,
                None => return false,
            },
        }
    }
}

async fn monitor_attempt<F: Future<Output = Result<(), String>>>(
    child: &mut ManagedChild,
    runtime: &Runtime,
    rx: &mut mpsc::Receiver<ActorCommand>,
    stop: &mut ActorStop,
    attempts: &mut u32,
    start_probe: impl Fn(u32) -> F,
) -> WaitAction {
    let Some(pid) = child.pid() else {
        return WaitAction::Exited;
    };
    // The probe belongs to this unreaped child only. A restart, stop or exit
    // drops it before group cleanup; a recheck just starts another window.
    let probe = start_probe(pid);
    tokio::pin!(probe);
    let mut checking = true;
    loop {
        tokio::select! {
            biased;
            _ = stop.wait() => return WaitAction::Stop,
            _ = child.wait() => return WaitAction::Exited,
            command = rx.recv() => match command {
                Some(ActorCommand::Retry) => return WaitAction::Retry,
                None => return WaitAction::Stop,
                Some(ActorCommand::Recheck) => {
                    if update_runtime(runtime, |snapshot| {
                        if snapshot.state != TunnelState::Unconfirmed {
                            return false;
                        }
                        snapshot.state = TunnelState::Starting;
                        snapshot.last_error = None;
                        true
                    }) {
                        probe.set(start_probe(pid));
                        checking = true;
                    }
                }
            },
            result = &mut probe, if checking => {
                checking = false;
                if stop.requested() {
                    return WaitAction::Stop;
                }
                if !publish_readiness(runtime, child, pid, result, attempts) {
                    return WaitAction::Exited;
                }
            }
        }
    }
}

fn publish_readiness(
    runtime: &Runtime,
    child: &ManagedChild,
    pid: u32,
    result: Result<(), String>,
    attempts: &mut u32,
) -> bool {
    update_runtime(runtime, |snapshot| {
        // SIGCHLD may still be pending even when the probe completed first.
        // Check under the publication lock before changing state or backoff.
        if child.pid() != Some(pid) || child.has_exited().unwrap_or(true) {
            return false;
        }
        match result {
            Ok(()) => {
                snapshot.state = TunnelState::Connected;
                // A partial bind warning belongs in the history, but cannot
                // explain a later disconnect from a confirmed listener.
                snapshot.attempt_lines = 0;
                snapshot.startup = Startup::Confirmed;
                *attempts = 0;
            }
            Err(reason) => {
                snapshot.state = TunnelState::Unconfirmed;
                snapshot.last_error = Some(reason);
            }
        }
        true
    })
}

async fn probe_listener(
    pid: u32,
    tunnel: &Tunnel,
    grace: Duration,
    observer: &listener::Observer,
) -> Result<(), String> {
    let deadline = Deadline::now() + grace;
    let bind = &tunnel.local_bind;
    if bind != "*" && !bind.eq_ignore_ascii_case("localhost") && listener::bind_ip(bind).is_none() {
        tokio::time::sleep_until(deadline).await;
        return Err("Для проверки слушателя укажите локальный IP-адрес, localhost или *".into());
    }
    let mut interval = Duration::from_millis(50);
    let mut reason = None;
    while Deadline::now() < deadline {
        let check = observer.owns(pid, &tunnel.local_bind, tunnel.local_port);
        match timeout_at(deadline, check).await {
            Ok(Ok(true)) if Deadline::now() < deadline => return Ok(()),
            Ok(Ok(_)) => reason = None,
            Ok(Err(error)) => reason = Some(format!("Не удалось проверить TCP-слушатель: {error}")),
            Err(_) => return Err("Истекло время проверки TCP-слушателя".into()),
        }
        tokio::time::sleep_until(deadline.min(Deadline::now() + interval)).await;
        interval = (interval * 2).min(Duration::from_secs(1));
    }
    Err(reason.unwrap_or_else(|| {
        format!(
            "У SSH-процесса нет TCP-слушателя на порту {}",
            tunnel.local_port
        )
    }))
}

async fn read_stderr(stderr: tokio::process::ChildStderr, runtime: Runtime) {
    let mut lines = BufReader::new(stderr).split(b'\n');
    while let Ok(Some(bytes)) = lines.next_segment().await {
        let line = String::from_utf8_lossy(&bytes).trim_end().to_string();
        if line.is_empty() {
            continue;
        }
        tracing::debug!(%line, "ssh stderr");
        update_runtime(&runtime, |snapshot| {
            push_log_line(snapshot, line);
        });
    }
}

fn push_log_line(snapshot: &mut RuntimeSnapshot, line: String) {
    // Accumulate before eviction: a fatal line still counts if this attempt
    // alone produces more than the entire visible history.
    // The independent pipe reader may see a partial bind warning after
    // readiness, including during the final drain when state is Starting.
    if snapshot.startup == Startup::Pending && is_fatal_line(&line) {
        snapshot.startup = Startup::Fatal;
    }
    snapshot.attempt_lines = (snapshot.attempt_lines + 1).min(STDERR_TAIL_LINES);
    if snapshot.stderr_tail.len() == STDERR_TAIL_LINES {
        snapshot.stderr_tail.pop_front();
    }
    snapshot.stderr_tail.push_back(line);
}

async fn stop_handle(handle: &mut RuntimeHandle, deadline: Deadline) -> Result<(), ManagerError> {
    handle.route.send_replace(RouteState::Retired);
    match timeout_at(deadline, &mut handle.join).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(ManagerError::Internal(format!("SSH actor failed: {error}"))),
        // The retiring port stays reserved; the lifecycle subscription keeps
        // shutdown accountable for cleanup even after this caller times out.
        Err(_) => Err(ManagerError::Internal("SSH actor cleanup timed out".into())),
    }
}

fn snapshot_for(inner: &Inner, id: Uuid) -> RuntimeSnapshot {
    inner.with_snapshot(id, Clone::clone)
}

fn build_view(tunnel: &Tunnel, snapshot: RuntimeSnapshot) -> TunnelView {
    let retry_in_secs = snapshot.state.retry_in_secs();

    TunnelView {
        tunnel: tunnel.clone(),
        state: snapshot.state,
        last_error: snapshot.last_error,
        stderr_tail: snapshot.stderr_tail.into(),
        retry_in_secs,
    }
}

fn update_runtime<T>(runtime: &Runtime, update: impl FnOnce(&mut RuntimeSnapshot) -> T) -> T {
    let mut snapshot = runtime
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    update(&mut snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::fs::sync_fixture::ON_SYNC;
    use std::os::unix::fs::PermissionsExt;

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn shutdown_immediately_after_probe_cancellation_reaps_helper() {
        for forced in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let manager = TunnelManager::new(
                ConfigStore::new(dir.path().join("config.json")),
                ManagerOptions::default(),
            )
            .await
            .unwrap();
            let pid = manager.lifecycle.listener.cancel_fixture().await;
            if forced {
                manager.request_force();
            }
            manager.shutdown().await.unwrap();
            assert_eq!(
                nix::sys::signal::kill(pid, None),
                Err(nix::errno::Errno::ESRCH)
            );
        }
    }

    #[tokio::test]
    async fn unsupported_hostname_explains_readiness_limit() {
        let mut tunnel = fixture_input().into_tunnel(Uuid::new_v4());
        tunnel.local_bind = "host.invalid".into();
        let reason = probe_listener(
            std::process::id(),
            &tunnel,
            Duration::ZERO,
            &listener::Observer::default(),
        )
        .await
        .unwrap_err();
        assert!(
            reason.contains("IP") && reason.contains("localhost"),
            "{reason}"
        );
    }

    #[tokio::test]
    async fn delayed_bind_warning_during_stderr_drain_cannot_cancel_retry() {
        let mut child = ManagedChild::spawn(Command::new("/bin/sleep").arg("30")).unwrap();
        let runtime = Arc::new(StdMutex::new(RuntimeSnapshot::default()));
        let mut attempts = 2;
        assert!(publish_readiness(
            &runtime,
            &child,
            child.pid().unwrap(),
            Ok(()),
            &mut attempts
        ));
        child.terminate(Duration::ZERO).await.unwrap();
        update_runtime(&runtime, |snapshot| {
            // monitor_attempt has returned, but the pipe is still draining.
            snapshot.state = TunnelState::Starting;
            push_log_line(snapshot, "bind [::1]: Address already in use".into());
            push_log_line(snapshot, "Connection reset by peer".into());
        });
        assert!(record_exit(&runtime, 1, Instant::now(), &RetryPolicy::default()).is_some());
        let snapshot = runtime.lock().unwrap();
        assert_eq!(snapshot.stderr_tail.len(), 2);
        assert_eq!(
            snapshot.last_error.as_deref(),
            Some("Connection reset by peer")
        );
    }

    #[tokio::test]
    async fn completed_probe_cannot_publish_or_reset_after_exit() {
        let mut child =
            ManagedChild::spawn(Command::new("/bin/sh").args(["-c", "exit 1"])).unwrap();
        let pid = child.pid().unwrap();
        let runtime = Arc::new(StdMutex::new(RuntimeSnapshot {
            state: TunnelState::Starting,
            ..Default::default()
        }));
        let mut attempts = 3;
        child.wait().await.unwrap(); // exited, still anchored with this same PID
        assert_eq!(child.pid(), Some(pid));
        for result in [Ok(()), Err("metadata unavailable".into())] {
            assert!(!publish_readiness(
                &runtime,
                &child,
                pid,
                result,
                &mut attempts
            ));
            assert_eq!(runtime.lock().unwrap().state, TunnelState::Starting);
            assert_eq!(attempts, 3);
        }
        child.terminate(Duration::ZERO).await.unwrap();
    }

    fn fixture_input() -> TunnelInput {
        TunnelInput {
            name: "fixture".into(),
            enabled: true,
            ssh_host: "fixture".into(),
            ssh_user: None,
            ssh_port: None,
            identity_file: None,
            local_bind: "127.0.0.1".into(),
            local_port: 5901,
            remote_host: "127.0.0.1".into(),
            remote_port: 5901,
        }
    }

    fn block_sync(
        path: &std::path::Path,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        ON_SYNC.lock().unwrap().insert(
            path.to_owned(),
            Box::new(move || {
                entered.send(()).unwrap();
                blocked
                    .recv_timeout(Duration::from_secs(3))
                    .map_err(std::io::Error::other)
            }),
        );
        (waiting, release)
    }

    #[tokio::test]
    async fn stale_change_checks_version_after_previous_operation() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.json"));
        let manager = TunnelManager::new(
            store.clone(),
            ManagerOptions::for_tests(dir.path().join("unused")),
        )
        .await
        .unwrap();
        let mut input = fixture_input();
        input.enabled = false;
        let id = manager.create(input.clone()).await.unwrap();
        let version = manager.get(id).await.unwrap().config_tag();
        input.name = "saved".into();
        let (first, stale) = tokio::join!(
            biased;
            manager.change(id, Some(version.clone()), Change::Update(input)),
            manager.change(id, Some(version), Change::Delete),
        );
        first.unwrap();
        assert!(matches!(stale, Err(ManagerError::Stale)));
        assert_eq!(store.load().unwrap().config.tunnels[0].name, "saved");
        manager.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn forced_shutdown_pins_instance_through_blocking_save() {
        use crate::platform::instance::ControlPaths;
        let dir = tempfile::tempdir().unwrap();
        let control = ControlPaths::for_account_home(dir.path());
        let instance = Arc::new(InstanceLock::acquire(&control).unwrap());
        let store = ConfigStore::new(dir.path().join("config.json"));
        let manager = TunnelManager::with_instance(
            store.clone(),
            ManagerOptions::for_tests(dir.path().join("unused")),
            Arc::downgrade(&instance),
        )
        .unwrap();
        let (waiting, release) = block_sync(dir.path());
        let request = tokio::spawn({
            let manager = manager.clone();
            async move { manager.create(fixture_input()).await }
        });
        waiting.await.unwrap();
        request.abort();
        manager.request_force();
        let shutdown = manager.shutdown();
        tokio::pin!(shutdown);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut shutdown)
                .await
                .is_err()
        );
        drop(instance);
        assert!(InstanceLock::acquire(&control).is_err());
        release.send(()).unwrap();
        shutdown.await.unwrap();
        assert!(InstanceLock::acquire(&control).is_ok());
        assert_eq!(
            manager.list().await[0].tunnel,
            store.load().unwrap().config.tunnels[0]
        );
    }

    #[tokio::test]
    async fn saturated_retries_cannot_restart_a_retiring_route() {
        for action in ["disable", "delete", "replace"] {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("ssh");
            std::fs::write(&script, "#!/bin/sh\necho \"$@\" >> \"$0.starts\"\nexit 1\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let options = ManagerOptions::for_tests(script);
            let store = ConfigStore::new(dir.path().join("config"));
            let manager = TunnelManager::new(store.clone(), options).await.unwrap();
            let id = manager.create(fixture_input()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while !matches!(
                    manager.view(id).await.unwrap().state,
                    TunnelState::Retrying { .. }
                ) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            let capacity = manager.inner.lock().await.handles[&id].tx.capacity();
            for _ in 0..capacity {
                manager.retry(id).await.unwrap();
            }
            assert_eq!(manager.inner.lock().await.handles[&id].tx.capacity(), 0);
            // Hold directory sync after the rename, until the first cleanup
            // and backoff have both expired. The old route must not respawn.
            let (waiting, release) = block_sync(dir.path());
            let request = tokio::spawn({
                let manager = manager.clone();
                async move {
                    match action {
                        "disable" => manager.set_enabled(id, false).await,
                        "delete" => manager.delete(id).await,
                        _ => {
                            let mut replacement = fixture_input();
                            replacement.ssh_host = "replacement".into();
                            replacement.local_port += 1;
                            manager.update(id, replacement).await
                        }
                    }
                }
            });
            waiting.await.unwrap();
            let saved = store.load().unwrap().config.tunnels;
            match action {
                "disable" => assert!(!saved[0].enabled),
                "delete" => assert!(saved.is_empty()),
                _ => assert_eq!(saved[0].ssh_host, "replacement"),
            }
            let starts_file = dir.path().join("ssh.starts");
            tokio::time::sleep(Duration::from_secs(1)).await;
            let starts_during_sync = std::fs::read_to_string(&starts_file).unwrap();
            release.send(()).unwrap();
            request.await.unwrap().unwrap();
            assert_eq!(
                starts_during_sync.lines().count(),
                1,
                "{action}: old route restarted during sync"
            );
            if action == "replace" {
                tokio::time::timeout(Duration::from_secs(3), async {
                    while !std::fs::read_to_string(&starts_file)
                        .unwrap()
                        .contains("replacement")
                    {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
            }
            assert!(manager.inner.lock().await.retiring.is_empty());
            manager.shutdown().await.unwrap();
            let starts = std::fs::read_to_string(&starts_file).unwrap();
            assert_eq!(
                starts
                    .lines()
                    .filter(|line| line.ends_with(" fixture"))
                    .count(),
                1,
                "{starts}"
            );
            assert_eq!(
                starts.lines().count(),
                if action == "replace" { 2 } else { 1 }
            );
        }
    }

    #[tokio::test]
    async fn only_prepublication_failure_restores_old_route_retries() {
        for published in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("ssh");
            std::fs::write(&script, "#!/bin/sh\necho $$ >> \"$0.starts\"\nexit 1\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let store = ConfigStore::new(dir.path().join("config"));
            let manager = TunnelManager::new(store.clone(), ManagerOptions::for_tests(script))
                .await
                .unwrap();
            let id = manager.create(fixture_input()).await.unwrap();
            let starts = dir.path().join("ssh.starts");
            tokio::time::timeout(Duration::from_secs(3), async {
                while !matches!(
                    manager.view(id).await.unwrap().state,
                    TunnelState::Retrying { .. }
                ) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let path = store.path().to_owned();
            if published {
                ON_SYNC.lock().unwrap().insert(
                    dir.path().to_owned(),
                    Box::new(move || {
                        std::fs::remove_file(path)?;
                        Err(std::io::Error::other("sync failed"))
                    }),
                );
                assert!(matches!(
                    manager.delete(id).await,
                    Err(ManagerError::Store(StoreError::Unverified(_)))
                ));
            } else {
                std::fs::rename(&path, dir.path().join("backup")).unwrap();
                std::fs::create_dir(&path).unwrap();
                assert!(matches!(
                    manager.delete(id).await,
                    Err(ManagerError::Store(StoreError::Persist { .. }))
                ));
            }
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let view = manager.view(id).await.unwrap();
                    let count = std::fs::read_to_string(&starts).unwrap().lines().count();
                    if published {
                        assert_eq!(count, 1, "unverified route restarted");
                        if view.state == TunnelState::Error {
                            assert!(view.last_error.unwrap().contains("перезапустите"));
                            break;
                        }
                    } else if count >= 2 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            manager.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn forced_shutdown_joins_group_cleanup_before_instance_handoff() {
        use crate::platform::instance::ControlPaths;
        use nix::{errno::Errno, sys::signal::killpg, unistd::Pid};
        let dir = tempfile::tempdir().unwrap();
        let control = ControlPaths::for_account_home(dir.path());
        let instance = Arc::new(InstanceLock::acquire(&control).unwrap());
        let script = dir.path().join("ssh");
        std::fs::write(
            &script,
            "#!/bin/sh\ntrap '' TERM\nsleep 30 &\necho $$ > \"$0.pid\"\nwait\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut options = ManagerOptions::for_tests(script);
        options.stop_grace = Duration::from_secs(10);
        let manager = TunnelManager::with_instance(
            ConfigStore::new(dir.path().join("config")),
            options,
            Arc::downgrade(&instance),
        )
        .unwrap();
        let id = manager.create(fixture_input()).await.unwrap();
        let pid = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(dir.path().join("ssh.pid"))
                    .unwrap_or_default()
                    .trim()
                    .parse()
                {
                    break Pid::from_raw(pid);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let mut actor = manager.inner.lock().await.handles.remove(&id).unwrap();
        drop(instance);
        assert!(InstanceLock::acquire(&control).is_err());
        manager.request_force();
        tokio::time::timeout(Duration::from_secs(2), manager.shutdown())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(killpg(pid, None), Err(Errno::ESRCH));
        (&mut actor.join)
            .await
            .expect("cleanup owner was aborted")
            .unwrap();
        assert!(InstanceLock::acquire(&control).is_ok());
    }

    #[tokio::test]
    async fn uncertain_cleanup_keeps_port_reserved() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.json"));
        let id = Uuid::new_v4();
        store
            .save(&AppConfig {
                version: 1,
                tunnels: vec![fixture_input().into_tunnel(id)],
            })
            .unwrap();
        let manager = TunnelManager::new(
            store.clone(),
            ManagerOptions::for_tests(dir.path().join("unused")),
        )
        .await
        .unwrap();
        let (tx, _) = mpsc::channel(1);
        manager.inner.lock().await.handles.insert(
            id,
            RuntimeHandle {
                runtime: Arc::new(StdMutex::new(RuntimeSnapshot::default())),
                tx,
                route: watch::channel(RouteState::Active).0,
                join: tokio::spawn(async { Err(ManagerError::Internal("uncertain group".into())) }),
            },
        );
        let mut edited = fixture_input();
        edited.local_port += 1;
        ON_SYNC.lock().unwrap().insert(
            dir.path().to_owned(),
            Box::new(|| Err(std::io::Error::other("sync failed"))),
        );
        let error = manager.update(id, edited.clone()).await.unwrap_err();
        assert!(matches!(error, ManagerError::Apply(_)));
        assert!(error.to_string().contains("uncertain group"));
        assert!(error.to_string().contains("sync failed"), "{error}");
        assert_eq!(
            store.load().unwrap().config.tunnels[0].local_port,
            edited.local_port
        );
        assert!(matches!(
            manager.create(fixture_input()).await,
            Err(ManagerError::Conflict)
        ));
        manager.start_enabled().await;
        assert!(manager.retry(id).await.is_err());
        let view = manager.view(id).await.unwrap();
        assert_eq!(view.state, TunnelState::Error);
        assert!(view.last_error.unwrap().contains("uncertain group"));
        // Deleting this already-failed route publishes the removal, but the
        // HTTP action must surface the outstanding cleanup failure.
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let version = manager.get(id).await.unwrap().config_tag();
        let router = crate::web::build_router(crate::web::AppState {
            home: dir.path().to_owned(),
            manager: manager.clone(),
            csrf: "fixture".into(),
            port: 8787,
            startup_warning: None,
        });
        let request = Request::post(format!("/tunnels/{id}/delete"))
            .header("Host", "127.0.0.1:8787")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("csrf=fixture&version={version}")))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.headers()["location"], "/?error=apply");
        assert!(store.load().unwrap().config.tunnels.is_empty());
        assert!(matches!(
            manager.create(fixture_input()).await,
            Err(ManagerError::Conflict)
        ));
        assert!(manager.shutdown().await.is_err());
    }

    #[tokio::test]
    async fn published_forms_redirect_on_sync_failure_and_cannot_replay_create() {
        use crate::web::{AppState, build_router};
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.json"));
        let manager = TunnelManager::new(
            store.clone(),
            ManagerOptions::for_tests(dir.path().join("unused")),
        )
        .await
        .unwrap();
        let router = build_router(AppState {
            home: dir.path().to_owned(),
            manager: manager.clone(),
            csrf: "fixture".into(),
            port: 8787,
            startup_warning: None,
        });
        let page = router
            .clone()
            .oneshot(
                Request::get("/tunnels/new")
                    .header("Host", "localhost:8787")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let page = page.into_body().collect().await.unwrap().to_bytes();
        let create_id = std::str::from_utf8(&page)
            .unwrap()
            .split_once("name=\"create_id\" value=\"")
            .map(|(_, rest)| rest.split('"').next().unwrap())
            .unwrap_or_default();
        let post = |path: &str, name: &str, extra: &str| {
            router.clone().oneshot(Request::post(path)
                .header("Host", "localhost:8787")
                .header("Content-Type","application/x-www-form-urlencoded")
                .body(Body::from(format!("csrf=fixture&name={name}&ssh_host=fixture&local_port=6120&remote_port=6121&{extra}"))).unwrap())
        };
        let fail_sync = || {
            ON_SYNC.lock().unwrap().insert(
                dir.path().to_owned(),
                Box::new(|| Err(std::io::Error::other("sync failed"))),
            );
        };
        fail_sync();
        let create = format!("create_id={create_id}");
        let response = post("/tunnels", "new", &create).await.unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()["location"], "/?error=durability");
        let replay = post("/tunnels", "new", &create).await.unwrap();
        assert_eq!(replay.status(), StatusCode::CONFLICT);
        let rows = store.load().unwrap().config.tunnels;
        assert_eq!(rows.len(), 1);
        fail_sync();
        let response = post(
            &format!("/tunnels/{}", rows[0].id),
            "edited",
            &format!("version={}", rows[0].config_tag()),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()["location"], "/?error=durability");
        assert_eq!(store.load().unwrap().config.tunnels[0].name, "edited");
        manager.delete(rows[0].id).await.unwrap();
        let replay = post("/tunnels", "new", &create).await.unwrap();
        assert_eq!(replay.status(), StatusCode::CONFLICT);
        assert!(store.load().unwrap().config.tunnels.is_empty());
        manager.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn directory_sync_failure_keeps_published_change() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.json"));
        let manager = TunnelManager::new(
            store.clone(),
            ManagerOptions::for_tests(dir.path().join("unused")),
        )
        .await
        .unwrap();
        let mut input = fixture_input();
        input.enabled = false;
        let id = manager.create(input.clone()).await.unwrap();
        ON_SYNC.lock().unwrap().insert(
            dir.path().to_owned(),
            Box::new(|| Err(std::io::Error::other("sync failed"))),
        );
        input.name = "published".into();
        let error = manager.update(id, input).await.unwrap_err();
        assert!(matches!(
            error,
            ManagerError::Store(StoreError::Durability(_))
        ));
        assert!(error.to_string().contains("sync failed"));
        assert_eq!(store.load().unwrap().config.tunnels[0].name, "published");
        assert_eq!(manager.get(id).await.unwrap().name, "published");
        // A failed sync does not by itself prove which bytes are visible.
        let saved = std::fs::read(store.path()).unwrap();
        let path = store.path().to_owned();
        ON_SYNC.lock().unwrap().insert(
            dir.path().to_owned(),
            Box::new(move || {
                std::fs::write(path, saved)?;
                Err(std::io::Error::other("sync failed"))
            }),
        );
        assert!(matches!(
            manager.delete(id).await,
            Err(ManagerError::Store(StoreError::Unverified(_)))
        ));
        assert_eq!(manager.get(id).await.unwrap().name, "published");
        assert!(
            manager.delete(id).await.is_err(),
            "unverified bytes must block later writes"
        );
        manager.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn unverified_write_does_not_strand_committed_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.json"));
        let id = Uuid::new_v4();
        store
            .save(&AppConfig {
                version: 1,
                tunnels: vec![fixture_input().into_tunnel(id)],
            })
            .unwrap();
        let script = dir.path().join("ssh");
        std::fs::write(&script, "#!/bin/sh\necho replacement >&2\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let manager = TunnelManager::new(store.clone(), ManagerOptions::for_tests(script))
            .await
            .unwrap();

        // Hold the old actor precisely between the verified commit and replacement.
        let (tx, _rx) = mpsc::channel(1);
        let (route, mut state) = watch::channel(RouteState::Active);
        let (stopping, stopped) = tokio::sync::oneshot::channel();
        let (release, retiring) = tokio::sync::oneshot::channel();
        manager.inner.lock().await.handles.insert(
            id,
            RuntimeHandle {
                runtime: Arc::new(StdMutex::new(RuntimeSnapshot::default())),
                tx,
                route,
                join: tokio::spawn(async move {
                    state.wait_for(|s| *s == RouteState::Retired).await.unwrap();
                    stopping.send(()).unwrap();
                    retiring.await.unwrap();
                    Ok(())
                }),
            },
        );
        let update = tokio::spawn({
            let manager = manager.clone();
            async move {
                let mut next = fixture_input();
                next.local_port = 6081;
                manager.update(id, next).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), stopped)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(store.load().unwrap().config.tunnels[0].local_port, 6081);
        let path = store.path().to_owned();
        let committed = std::fs::read(&path).unwrap();
        ON_SYNC.lock().unwrap().insert(
            dir.path().to_owned(),
            Box::new(move || {
                std::fs::write(path, committed)?;
                Err(std::io::Error::other("sync failed"))
            }),
        );
        let mut unrelated = fixture_input();
        unrelated.enabled = false;
        assert!(matches!(
            manager.create(unrelated).await,
            Err(ManagerError::Store(StoreError::Unverified(_)))
        ));
        release.send(()).unwrap();
        update
            .await
            .unwrap()
            .expect("verified replacement must finish");
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let view = manager.view(id).await.unwrap();
                assert_ne!(view.state, TunnelState::Disabled);
                if view.stderr_tail == ["replacement"] {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("replacement did not start");
        assert!(matches!(
            manager.retry(id).await,
            Err(ManagerError::Store(StoreError::Unverified(_)))
        ));
        manager.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn unreadable_publication_blocks_unrelated_writes_until_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.json"));
        let options = ManagerOptions::for_tests(dir.path().join("unused"));
        let manager = TunnelManager::new(store.clone(), options.clone())
            .await
            .unwrap();
        let mut input = fixture_input();
        input.enabled = false;
        let edited = manager.create(input.clone()).await.unwrap();
        let other = manager.create(input.clone()).await.unwrap();
        let path = store.path().to_owned();
        let hidden = dir.path().join("published");
        let published = hidden.clone();
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (release, stalled) = std::sync::mpsc::channel();
        ON_SYNC.lock().unwrap().insert(
            dir.path().to_owned(),
            Box::new(move || {
                std::fs::rename(path, published)?;
                entered.send(()).unwrap();
                stalled
                    .recv_timeout(Duration::from_secs(3))
                    .map_err(std::io::Error::other)?;
                Err(std::io::Error::other("sync failed"))
            }),
        );
        input.name = "published".into();
        let update = tokio::spawn({
            let manager = manager.clone();
            async move { manager.update(edited, input).await }
        });
        waiting.await.unwrap();
        let mut queued = Box::pin(manager.delete(other));
        tokio::select! {
            biased;
            result = &mut queued => panic!("expected queued delete: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        release.send(()).unwrap();
        let failure = update.await.unwrap().unwrap_err();
        let queued_error = queued.await.unwrap_err();
        assert!(
            !store.path().exists(),
            "queued edit recreated unverified file"
        );
        std::fs::rename(hidden, store.path()).unwrap();
        let bytes = std::fs::read(store.path()).unwrap();
        let later = manager.delete(other).await;
        assert!(
            later.is_err(),
            "a stale snapshot overwrote the published change"
        );
        assert_eq!(std::fs::read(store.path()).unwrap(), bytes);
        for error in [failure, queued_error, later.unwrap_err()] {
            assert!(error.to_string().contains("перезапустите"), "{error}");
        }
        manager.shutdown().await.unwrap();
        let restarted = TunnelManager::new(store.clone(), options).await.unwrap();
        restarted.delete(other).await.unwrap();
        assert_eq!(store.load().unwrap().config.tunnels[0].name, "published");
        restarted.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_during_commit_never_respawns() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.json"));
        let script = dir.path().join("ssh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho $$ >> \"$0.pids\"\nexec sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let manager = TunnelManager::new(store.clone(), ManagerOptions::for_tests(script))
            .await
            .unwrap();
        let mut input = fixture_input();
        input.enabled = false;
        let id = manager.create(input).await.unwrap();
        let (waiting, release) = block_sync(dir.path());
        let request = tokio::spawn({
            let manager = manager.clone();
            async move { manager.set_enabled(id, true).await }
        });
        waiting.await.unwrap();
        assert!(store.load().unwrap().config.tunnels[0].enabled);
        request.abort();
        manager.begin_shutdown();
        let shutdown = tokio::spawn({
            let manager = manager.clone();
            async move { manager.shutdown().await }
        });
        let read = tokio::time::timeout(Duration::from_millis(200), manager.get(id)).await;
        assert!(!shutdown.is_finished());
        release.send(()).unwrap();
        shutdown.await.unwrap().unwrap();
        assert!(read.is_ok(), "blocking save held the dashboard lock");
        assert!(manager.get(id).await.unwrap().enabled);
        assert!(!dir.path().join("ssh.pids").exists());
    }

    #[tokio::test]
    async fn disable_during_shutdown_does_not_confirm_pending_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.json"));
        let id = Uuid::new_v4();
        store
            .save(&AppConfig {
                version: 1,
                tunnels: vec![fixture_input().into_tunnel(id)],
            })
            .unwrap();
        let manager = TunnelManager::new(
            store.clone(),
            ManagerOptions::for_tests(dir.path().join("unused")),
        )
        .await
        .unwrap();
        let (tx, _) = mpsc::channel(1);
        let (finish, finished) = tokio::sync::oneshot::channel();
        manager.inner.lock().await.handles.insert(
            id,
            RuntimeHandle {
                runtime: Arc::new(StdMutex::new(RuntimeSnapshot::default())),
                tx,
                route: watch::channel(RouteState::Active).0,
                join: tokio::spawn(async move {
                    finished.await.unwrap();
                    Ok(())
                }),
            },
        );
        let (waiting, release) = block_sync(dir.path());
        let disable = tokio::spawn({
            let manager = manager.clone();
            async move { manager.set_enabled(id, false).await }
        });
        waiting.await.unwrap();
        let shutdown = tokio::spawn({
            let manager = manager.clone();
            async move { manager.shutdown().await }
        });
        while !manager.inner.lock().await.handles.is_empty() {
            tokio::task::yield_now().await;
        }
        release.send(()).unwrap();
        let result = disable.await.unwrap();
        finish.send(()).unwrap();
        shutdown.await.unwrap().unwrap();
        assert!(!store.load().unwrap().config.tunnels[0].enabled);
        assert!(!manager.get(id).await.unwrap().enabled);
        assert!(matches!(result, Err(ManagerError::Apply(_))), "{result:?}");
    }

    #[tokio::test]
    async fn abort_actor_kills_group() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("pids");
        let script = dir.path().join("ssh");
        std::fs::write(&script, format!(
            "#!/bin/sh\ntrap '' TERM\necho $$ > '{}'\n/bin/sh -c 'trap \"\" TERM; echo $$ >> \"$1\"; exec sleep 30' sh '{}' &\nwait\n",
            marker.display(), marker.display()
        )).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let manager = TunnelManager::new(
            ConfigStore::new(dir.path().join("config.json")),
            ManagerOptions::for_tests(script),
        )
        .await
        .unwrap();
        let id = manager.create(fixture_input()).await.unwrap();
        let pids = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let pids: Vec<i32> = std::fs::read_to_string(&marker)
                    .unwrap_or_default()
                    .lines()
                    .filter_map(|line| line.parse().ok())
                    .collect();
                if pids.len() == 2 {
                    break pids;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let mut handle = manager.inner.lock().await.handles.remove(&id).unwrap();
        handle.join.abort();
        assert!(
            (&mut handle.join)
                .await
                .as_ref()
                .unwrap_err()
                .is_cancelled()
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while pids
                .iter()
                .any(|pid| nix::sys::signal::kill(nix::unistd::Pid::from_raw(*pid), None).is_ok())
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        manager.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn actor_panic_after_force_cannot_release_instance_early() {
        use crate::platform::instance::ControlPaths;
        use crate::web::runtime::finish_shutdown;
        let dir = tempfile::tempdir().unwrap();
        let control = ControlPaths::for_account_home(dir.path());
        let instance = Arc::new(InstanceLock::acquire(&control).unwrap());
        let manager = TunnelManager::with_instance(
            ConfigStore::new(dir.path().join("config.json")),
            ManagerOptions::default(),
            Arc::downgrade(&instance),
        )
        .unwrap();
        let (tx, _) = mpsc::channel(1);
        let mut force = manager.lifecycle.force.subscribe();
        let closing = manager.lifecycle.closing.subscribe();
        manager.inner.lock().await.handles.insert(
            Uuid::new_v4(),
            RuntimeHandle {
                runtime: Arc::new(StdMutex::new(RuntimeSnapshot::default())),
                tx,
                route: watch::channel(RouteState::Active).0,
                join: tokio::spawn(async move {
                    let _guard = closing;
                    wait_closing(&mut force).await;
                    panic!("fixture panic during force");
                }),
            },
        );
        let budget = Duration::from_millis(200);
        let started = Deadline::now();
        let result = finish_shutdown(&manager, instance, budget, std::future::ready(Ok(()))).await;
        assert!(
            result
                .as_deref()
                .is_some_and(|error| error.contains("SSH actor failed")),
            "{result:?}"
        );
        assert!(started.elapsed() >= budget);
        assert!(InstanceLock::acquire(&control).is_ok());
    }

    #[tokio::test]
    async fn uncertain_cleanup_keeps_instance_until_shutdown_deadline() {
        use crate::platform::instance::ControlPaths;
        use crate::web::runtime::finish_shutdown;
        let dir = tempfile::tempdir().unwrap();
        let control = ControlPaths::for_account_home(dir.path());
        let instance = Arc::new(InstanceLock::acquire(&control).unwrap());
        let manager = TunnelManager::with_instance(
            ConfigStore::new(dir.path().join("config.json")),
            ManagerOptions::default(),
            Arc::downgrade(&instance),
        )
        .unwrap();
        manager
            .lifecycle
            .record_error(&ManagerError::Internal("unconfirmed group".into()));
        let budget = Duration::from_millis(150);
        let started = Deadline::now();
        let cleanup = finish_shutdown(&manager, instance, budget, std::future::ready(Ok(())));
        tokio::pin!(cleanup);
        if let Ok(result) = timeout_at(started + budget / 2, &mut cleanup).await {
            panic!(
                "early return: {result:?}, lock released: {}",
                InstanceLock::acquire(&control).is_ok()
            );
        }
        assert!(InstanceLock::acquire(&control).is_err());
        let error = timeout_at(started + Duration::from_secs(2), cleanup)
            .await
            .unwrap()
            .unwrap();
        assert!(error.contains("unconfirmed group"));
        assert!(started.elapsed() >= budget);
        assert!(InstanceLock::acquire(&control).is_ok());
    }

    #[tokio::test]
    async fn shutdown_reports_actor_failure_instead_of_success() {
        let dir = tempfile::tempdir().unwrap();
        let manager = TunnelManager::new(
            ConfigStore::new(dir.path().join("config.json")),
            ManagerOptions::default(),
        )
        .await
        .unwrap();
        let (tx, _rx) = mpsc::channel(1);
        manager
            .lifecycle
            .record_error(&ManagerError::Internal("fixture cleanup failure".into()));
        manager.inner.lock().await.handles.insert(
            Uuid::new_v4(),
            RuntimeHandle {
                runtime: Arc::new(StdMutex::new(RuntimeSnapshot::default())),
                tx,
                route: watch::channel(RouteState::Active).0,
                join: tokio::spawn(async {
                    Err(ManagerError::Internal("fixture cleanup failure".into()))
                }),
            },
        );
        let message = manager.shutdown().await.unwrap_err().to_string();
        assert_eq!(
            message.matches("fixture cleanup failure").count(),
            1,
            "{message}"
        );
        assert!(manager.shutdown().await.is_err());
    }

    #[tokio::test]
    async fn cancelled_shutdown_cannot_later_report_success() {
        let dir = tempfile::tempdir().unwrap();
        let manager = TunnelManager::new(
            ConfigStore::new(dir.path().join("config.json")),
            ManagerOptions::default(),
        )
        .await
        .unwrap();
        let (tx, _rx) = mpsc::channel(1);
        manager.inner.lock().await.handles.insert(
            Uuid::new_v4(),
            RuntimeHandle {
                runtime: Arc::new(StdMutex::new(RuntimeSnapshot::default())),
                tx,
                route: watch::channel(RouteState::Active).0,
                join: tokio::spawn(std::future::pending()),
            },
        );
        let shutdown = tokio::spawn({
            let manager = Arc::clone(&manager);
            async move { manager.shutdown().await }
        });
        while !manager.inner.lock().await.handles.is_empty() {
            tokio::task::yield_now().await;
        }
        shutdown.abort();
        assert!(shutdown.await.unwrap_err().is_cancelled());
        assert!(
            manager.shutdown().await.is_err(),
            "cancelled cleanup must not become success"
        );
    }

    #[tokio::test]
    async fn cancelled_mutations_preserve_cleanup_failure_for_shutdown() {
        for operation in ["update", "delete", "disable", "retry"] {
            let dir = tempfile::tempdir().unwrap();
            let store = ConfigStore::new(dir.path().join("config.json"));
            let mut input = fixture_input();
            let id = Uuid::new_v4();
            store
                .save(&AppConfig {
                    version: 1,
                    tunnels: vec![input.clone().into_tunnel(id)],
                })
                .unwrap();
            let manager = TunnelManager::new(store, ManagerOptions::default())
                .await
                .unwrap();
            let (tx, rx) = mpsc::channel(1);
            drop(rx); // Forces retry through the replacement/stop path.
            let (finish, finished) = tokio::sync::oneshot::channel::<()>();
            manager.inner.lock().await.handles.insert(
                id,
                RuntimeHandle {
                    runtime: Arc::new(StdMutex::new(RuntimeSnapshot::default())),
                    tx,
                    route: watch::channel(RouteState::Active).0,
                    join: tokio::spawn(async move {
                        finished.await.unwrap();
                        Err(ManagerError::Internal(
                            "cancelled mutation fixture cleanup failure".into(),
                        ))
                    }),
                },
            );
            input.remote_port += 1;
            let mut mutation = Box::pin(async {
                match operation {
                    "update" => manager.update(id, input).await,
                    "delete" => manager.delete(id).await,
                    "disable" => manager.set_enabled(id, false).await,
                    "retry" => manager.retry(id).await,
                    _ => unreachable!(),
                }
            });
            tokio::select! {
                biased;
                result = &mut mutation => panic!("expected pending {operation}: {result:?}"),
                _ = std::future::ready(()) => {}
            }
            drop(mutation);
            finish.send(()).unwrap();
            let error = manager.shutdown().await.expect_err(operation);
            assert!(
                error
                    .to_string()
                    .contains("cancelled mutation fixture cleanup failure"),
                "{operation}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn stop_bounds_full_channel_without_aborting_cleanup_owner() {
        let (tx, _rx) = mpsc::channel(1);
        tx.send(ActorCommand::Retry).await.unwrap();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            released.await.unwrap();
            Ok(())
        });
        tokio::task::yield_now().await;
        let mut handle = RuntimeHandle {
            runtime: Arc::new(StdMutex::new(RuntimeSnapshot::default())),
            tx,
            route: watch::channel(RouteState::Active).0,
            join,
        };
        let started = Deadline::now();
        assert!(
            stop_handle(&mut handle, started + Duration::from_millis(100))
                .await
                .is_err()
        );
        assert!(started.elapsed() < Duration::from_millis(200));
        release.send(()).expect("cleanup owner was aborted");
        (&mut handle.join).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn stderr_cleanup_aborts_and_joins_stalled_reader() {
        let (dropped, mut cancelled) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _guard = dropped;
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        // Keep the sender alive: channel closure is itself a shutdown signal.
        let (sender, mut closing) = watch::channel(false);
        let started = Deadline::now();
        ReaderTask(Some(task))
            .finish(Duration::from_millis(50), &mut closing)
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(
            cancelled.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        );
        drop(sender);
    }

    #[test]
    fn keeps_only_the_last_200_log_lines() {
        let mut snapshot = RuntimeSnapshot::default();
        for index in 0..205 {
            push_log_line(&mut snapshot, format!("line {index}"));
        }

        assert_eq!(snapshot.stderr_tail.len(), 200);
        assert_eq!(snapshot.stderr_tail.front().unwrap(), "line 5");
        assert_eq!(snapshot.stderr_tail.back().unwrap(), "line 204");
    }
}
