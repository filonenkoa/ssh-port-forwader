# Linux Support and macOS Preservation Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Добавить проверяемую пользовательскую установку Linux/systemd, устранив риски блокировок, purge и shutdown без регрессий macOS.

**Architecture:** Общие paths, файловые операции, процессное владение и runtime; небольшой compile-time `ServiceManager` для launchd/systemd. Установщик координирует постоянные locks, замену файлов и recovery. Linux подтверждает readiness через systemd notify; конфиг и UI остаются прежними.

**Tech Stack:** Rust 1.88 / edition 2024, Tokio, Axum 0.8, serde_json, tempfile, Unix-only nix 0.31; OpenSSH; systemd >= 249; GitLab CI.

**Spec:** `docs/superpowers/specs/2026-11-09-linux-support-design.md` (ревизия 2026-11-10). Читать spec вместе с планом.

## Global Constraints

- Rust 1.88, edition 2024. Новые Rust-зависимости не нужны; существующий `nix` становится Unix-only и получает feature `fs`.
- Целевое Linux-окружение: systemd >= 249, пользовательская сессия с user manager, systemctl/busctl, OpenSSH; приёмка на Ubuntu 24.04.
- Сохранить macOS-пути, plist bytes для тех же home/port, launchd label, формат JSON `version: 1` и VNC workaround.
- UI/модель/SSH-parser/retry не перепроектировать; HTTP security guards и SSH argv без shell сохранить.
- WebUI только `127.0.0.1`; default port `8787`; CLI-порт `1..65535`.
- Режимы: app dirs `0700`, JSON/sanitized/locks/recovery `0600`, binary `0755`, plist/unit `0644`; shared-parent permissions не менять.
- Один экземпляр на effective UID; instance/maintenance locks постоянные, без runtime fallback, вне purge.
- Shutdown budget `8 s`, TERM grace `5 s`, force/reap до `1 s`, stderr cleanup `250 ms`, HTTP drain `1 s`; systemd stop timeout `10 s`, startup timeout `15 s`.
- Tools: deadline `30 s`, stdout/stderr до `64 KiB` каждый; настоящий ExitStatus, без shell.
- Linux READY от main process; чужой `/healthz` не доказывает успешную установку.
- Не менять linger, глобальное окружение user manager, пользовательские SSH-ключи и `~/.ssh/config`.
- Windows/не-systemd Linux/пакеты вне scope. Не переустанавливать рабочий macOS-сервис, не трогать живой конфиг и VNC без отдельного разрешения.
- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked` на доступном host перед каждым коммитом; фактическую Linux-проверку фиксировать отдельно.

## Review Focus

- Разные HOME/XDG/runtime у одного UID: второй процесс не обходит locks даже на другом HTTP-порту — Task 3, cross-process test.
- Foreground/process-start во время purge/recovery: никакого unlink активного lock или удаления живых данных — Task 8, fault/race tests.
- Stalled HTTP и потомок, удерживающий stderr: завершение укладывается в общий budget и убирает managed process groups — Tasks 4–5, subprocess tests.
- Shell и systemd manager имеют разные пути; EnvironmentFile переопределяет XDG: либо тот же явно заданный конфиг, либо preflight-отказ до изменений — Tasks 1, 7–8.
- Неудачный запуск/rollback при чужом unit или listener: не сообщать успех, не терять прежние файлы/логи и оставлять понятный recovery — Tasks 6–8.

## File Map and Execution Order

| Task | Файлы | Ответственность |
|---|---|---|
| 1 | `src/paths.rs`, `src/platform/{mod,paths,user}.rs` | пути/UID/служебные overrides |
| 2 | `src/platform/fs.rs`, `src/{store,ssh_config}.rs` | safe IO и точные cleanup roots |
| 3 | `src/platform/instance.rs`, `tests/instance.rs` | permanent locks |
| 4 | `src/platform/process.rs`, `src/manager.rs`, `tests/manager.rs` | группы SSH и concurrent closing |
| 5 | `src/platform/{ssh,notify}.rs`, `src/web/runtime.rs`, `tests/runtime.rs` | bind-before-spawn, readiness, shutdown |
| 6 | `src/platform/service/{mod,command,macos}.rs`, `src/launchd.rs` | trait/runner/launchd adapter |
| 7 | `src/platform/service/{linux,systemd_unit}.rs`, `tests/systemd.rs` | настоящий systemd contract |
| 8 | `src/install.rs`, `src/{main,cli,lib}.rs`, `tests/install.rs` | CLI integration, recovery, purge |
| 9 | `.gitlab-ci.yml`, `README.md`, `docs/testing/linux-smoke.md` | CI и ручная cross-platform приёмка |

Все новые модули экспортируются через `src/platform/mod.rs` и `src/lib.rs` по мере появления. Для старых AppPaths consumers обновлять ссылки в том же task, не оставлять некомпилируемые промежуточные коммиты. Backend cfg-gates и новый CLI dispatch включить вместе в Task 8; до него Linux install не объявляется готовым.

## Progress / Review Checklist

- [x] Повторный review исходного spec прочитан; решения внесены в ревизию 2026-11-10.
- [x] План включает файлы/интерфейсы/RED–GREEN проверки и mapping всех замечаний review.
- [x] Inline self-review: coverage, сигнатуры, числа budget, порядок locks и отсутствие premature Windows abstraction.
- [ ] Пользователь прочитал исправленный spec и план и выбрал способ исполнения.
- [ ] Выполнены Tasks 1–9, code review и документирована реальная Linux/macOS приёмка.

---

### Task 1: Platform paths and user identity

**Files:** Create `src/platform/{mod,paths,user}.rs`; modify `src/{paths,lib}.rs`, `Cargo.toml`, consumers `src/{launchd,main}.rs` и их тесты только для новых полей.

**Interfaces:**
- `paths::AppPaths` и `LogDestination` с полями из spec §3; `pub xdg: Option<ResolvedXdg>`.
- `platform::paths::LinuxEnv { config_home: Option<OsString>, data_home: Option<OsString>, state_home: Option<OsString> }`.
- `ResolvedXdg { config_home: PathBuf, data_home: PathBuf, state_home: PathBuf }`.
- `ServePaths { config_dir: PathBuf, data_dir: PathBuf, state_dir: PathBuf }`.
- `AppPaths::for_home(home: &Path) -> Self` сохраняет macOS layout для прежних tests; `AppPaths::for_linux(home: &Path, env: &LinuxEnv, overrides: Option<&ServePaths>) -> Result<Self, PathError>`.
- `AppPaths::discover() -> Result<Self, PathError>` и `AppPaths::discover_for_serve(overrides: Option<&ServePaths>) -> Result<Self, PathError>`.
- `user::effective_uid() -> u32`, `user::account_home(uid: u32) -> Result<PathBuf, UserError>`, `user::validate_uid(uid: u32) -> Result<(), UserError>`; production вызывает с actual UID.

- [ ] **Step 1 — RED: добавить pure unit tests.** Следующие имена и утверждения обязательны; fixtures home/XDG создаются аргументами, не глобальным env:

```rust
// macos_paths_unchanged
assert_eq!(p.config_file, home.join("Library/Application Support/ssh-port-forwarder/config.json"));
assert_eq!(p.service_file, home.join("Library/LaunchAgents/dev.darkspire.ssh-port-forwarder.plist"));
// linux_xdg_defaults_and_invalid_fallback: None, "", "relative" дают одинаковые roots
assert_eq!(p.config_file, home.join(".config/ssh-port-forwarder/config.json"));
// explicit_roots_override_all_xdg: overrides побеждают каждое значение LinuxEnv
assert_eq!(p.config_dir, overrides.config_dir);
// root_is_rejected / normal_uid_is_allowed
assert!(validate_uid(0).is_err());
assert!(validate_uid(1000).is_ok());
```

Добавить `linux_custom_xdg_roots`, `sanitized_output_keeps_macos_filename`, `nonabsolute_overrides_rejected`. CLI grouping тестировать в Task 8, здесь валидировать сами paths.

- [ ] **Step 2 — проверить RED.** `cargo test --locked platform::paths` и `cargo test --locked platform::user`; новые assertions/импорты должны провалиться, не считая отсутствие тестов успехом.
- [ ] **Step 3 — реализовать интерфейсы.** AppPaths остаётся в `src/paths.rs`; platform paths вычисляет значения. Unix `nix` перенести в target dependencies с features `fs,signal,user`. Для log enum обновить существующие macOS consumers с явным File match, сохранив текст вывода. Linux overrides не менять macOS plist. Не вводить ControlPaths в AppPaths.
- [ ] **Step 4 — GREEN.** Запустить новые tests и host gate из Global Constraints. Существующие paths/launchd tests должны сохранить прежние значения; на Linux shared tests не должны зависеть от `/Users/test` как текущего home.
- [ ] **Step 5 — commit.** `git add Cargo.toml Cargo.lock src`; `git commit -m "refactor: isolate platform paths and user identity"` (Cargo.lock добавлять только если изменён).

### Task 2: Safe atomic IO and bounded cleanup roots

**Files:** Create `src/platform/fs.rs`; modify `src/{store,ssh_config}.rs`; inline tests в этих файлах. Не менять JSON recovery semantics.

**Interfaces:**
- Consumes Task 1 `AppPaths`, `LogDestination`.
- `fs::ensure_private_dir(path: &Path) -> io::Result<()>`, `ensure_shared_parent(path: &Path) -> io::Result<()>`.
- `atomic_write(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()>`, `install_binary(source: &Path, destination: &Path) -> io::Result<()>`, `remove_if_exists(path: &Path) -> io::Result<()>`.
- `CleanupPlan::for_purge(paths: &AppPaths, protected_roots: &[PathBuf]) -> Result<CleanupPlan, CleanupError>`; `CleanupPlan { pub dirs: Vec<PathBuf>, pub files: Vec<PathBuf> }`; `execute(&self) -> Result<(), CleanupError>`.
- `ssh_config::prepare_config(paths: &AppPaths, system_config: &Path, user_config: &Path) -> Result<PathBuf, SshConfigError>`; existing `prepare_default_config` временно делегирует ему до Task 5.

- [ ] **Step 1 — RED: IO и purge cases.** В tempdir проверить:

```rust
// shared_parent_permissions_preserved: parent до операции 0750
assert_eq!(mode(&shared_parent), 0o750);
// atomic_write_replaces_private_file
assert_eq!(std::fs::read(&target).unwrap(), b"new");
assert_eq!(mode(&target), 0o600);
// purge_deduplicates_macos_roots
assert_eq!(plan.dirs, vec![paths.data_dir.clone()]);
assert_eq!(plan.files, vec![mac_log.clone()]);
// purge_never_includes_control_or_shared_parents
assert!(CleanupPlan::for_purge(&dangerous_paths, &[control.clone()]).is_err());
```

`mode` — local test helper `(metadata.permissions().mode() & 0o777)`. Дополнительно: `atomic_failure_preserves_previous_bytes` (target parent не directory либо injected failure до persist), `temp_files_removed_on_error`, `app_root_symlink_rejected`, `purge_linux_removes_corrupt_backups_and_environment`, `purge_preserves_siblings`, `purge_overlapping_xdg_roots_once`, `purge_rejects_ancestor_of_control`. Создать literal corrupt-backup/environment, не вызывать live recover пользователя.

- [ ] **Step 2 — проверить RED.** `cargo test --locked platform::fs`; наличие новых failing assertions обязательно.
- [ ] **Step 3 — реализовать helpers.** NamedTempFile в target parent; private perms до publish; sync file и parent (не ослаблять текущий store). Не применять private helper к Library/Logs, LaunchAgents/systemd user parents. Cleanup валидирует app suffix/absolute ownership и protected intersections, повторяет проверку перед удалением. Обычный uninstall не вызывает CleanupPlan. Перевести ConfigStore и sanitized writer на общий atomic helper.
- [ ] **Step 4 — GREEN.** `cargo test --locked platform::fs`, `cargo test --locked store`, `cargo test --locked ssh_config`, затем host gate. Убедиться, что старые store backups и Include/glob tests проходят.
- [ ] **Step 5 — commit.** Добавить только файлы task; `git commit -m "refactor: centralize safe file writes and purge boundaries"`.

### Task 3: Permanent per-user instance and maintenance locks

**Files:** Create `src/platform/instance.rs`, `tests/instance.rs`; modify platform exports. Cross-process harness — integration-test executable, без нового production CLI-флага.

**Interfaces:**
- Consumes `account_home`, `ensure_private_dir`.
- `ControlPaths { pub dir: PathBuf, pub instance: PathBuf, pub maintenance: PathBuf }`; `ControlPaths::for_account_home(home: &Path) -> Self` по host OS; `discover() -> Result<Self, LockError>` использует actual UID/account home.
- `InstanceLock::acquire(paths: &ControlPaths) -> Result<Self, LockError>`; `MaintenanceLock::acquire(paths: &ControlPaths) -> Result<Self, LockError>`; RAII owns `Flock<File>`, nonblocking.

- [ ] **Step 1 — RED: cross-process tests.** `tests/instance.rs` содержит ignored child helper `lock_child`; parent запускает собственный `current_exe()` с `--ignored --exact lock_child` и приватными fixture env только у child. Child вызывает реальные lock APIs на injected account-home; сигнал готовности — pipe/file handshake, не произвольный sleep.

```rust
// same_user_different_runtime_cannot_bypass_instance
assert!(first_child_ready()); // держит instance.lock
assert_eq!(second_child_outcome(), "locked"); // другие HOME/XDG/runtime/port fixture
// stale_file_and_crash_release
assert!(InstanceLock::acquire(&control).is_ok()); // после kill/reap первого child
// maintenance_and_instance_are_independent
let _m = MaintenanceLock::acquire(&control).unwrap();
let _i = InstanceLock::acquire(&control).unwrap();
assert!(MaintenanceLock::acquire(&control).is_err());
```

Названные handshake helpers принадлежат этому test-файлу: они spawn test child, ждут marker и возвращают его stdout/exit; не production API. Дополнительно `lock_symlink_rejected`, `lock_fd_is_cloexec`, `lock_inode_persists_after_drop`, `control_does_not_depend_on_xdg`.

- [ ] **Step 2 — проверить RED.** `cargo test --locked --test instance -- --test-threads=1`.
- [ ] **Step 3 — реализовать locks.** Никаких PID-based stale-lock удалений, unlink при Drop или runtime fallback. Постоянные paths из spec §4.1; accounts в tests внедряются, не переписывать системную учётную запись. Внутренний opener создаёт `0600`, O_NOFOLLOW/CLOEXEC и проверяет regular file/UID/mode.
- [ ] **Step 4 — GREEN.** Cross-process suite и host gate; parent всегда kill/reap test child даже при assertion failure.
- [ ] **Step 5 — commit.** `git commit -m "feat: enforce persistent per-user instance locks"`.

### Task 4: Owned SSH process groups and concurrent manager shutdown

**Files:** Create `src/platform/process.rs`; modify `src/manager.rs`, `src/web/handlers.rs`; extend `tests/manager.rs`, `tests/http.rs`.

**Interfaces:**
- `process::ManagedChild::spawn(command: &mut tokio::process::Command) -> io::Result<Self>` создаёт собственную process group; sync `take_stderr(&mut self) -> Option<ChildStderr>`, `take_stdout(&mut self) -> Option<ChildStdout>`; `async fn wait(&mut self) -> io::Result<ExitStatus>`, `async fn terminate(&mut self, grace: Duration) -> io::Result<()>`; Drop kills только собственную group, direct child kill_on_drop. stdout accessor нужен runner из Task 6; оба типа ChildStdout/ChildStderr из tokio::process.
- `TunnelManager::begin_shutdown(&self)` синхронно посылает `watch<bool>` closing; `is_closing(&self) -> bool`; существующий `pub async fn shutdown(&self)` — concurrent cleanup.
- Добавить `ManagerError::ShuttingDown`, mapping HTTP `503 SERVICE_UNAVAILABLE`.
- `ManagerOptions` сохраняет stop_grace `5 s`; добавить `stderr_grace: Duration` default `250 ms`, tests override. Force/reap limit `1 s`; stop waiting/joins используют общий deadline, не последовательные grace.

- [ ] **Step 1 — RED: manager/HTTP tests.** Использовать существующие `input`, `write_script`, `manager_for`, `wait_for_pid` fixtures. Добавить TERM-resistant shell scripts и child с унаследованным stderr, PID/PGID markers.

```rust
// closing_rejects_mutations_without_saving
manager.begin_shutdown();
assert!(matches!(manager.create(input("new", true, 5902)).await,
    Err(ManagerError::ShuttingDown)));
assert_eq!(store.load().unwrap().config, saved_before);
// shutdown_stops_multiple_groups_concurrently
assert!(elapsed < total_budget); // test grace 100 ms, общий budget 1 s, >=3 groups
assert!(!any_fixture_process_alive());
// http_mutation_during_closing
assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
```

Повторить closing для update/toggle/retry/delete; `closing_during_update_cannot_spawn_replacement`, `stderr_holder_does_not_block_stop`, `abort_actor_kills_group`, `stop_does_not_kill_parent_group`. Test-only process inspection остаётся в tests.

- [ ] **Step 2 — проверить RED.** `cargo test --locked --test manager` и `cargo test --locked --test http`.
- [ ] **Step 3 — реализовать process wrapper и broadcast.** Вынести raw nix из manager. Каждый actor получает watch receiver; stop выбирается во всех ожиданиях, включая fatal/retry/start и bounded stderr cleanup. `begin_shutdown` не ждёт inner mutex; mutations проверяют closing под lock и перед spawn. Сбор/ожидание actor joins параллельные; channel-send включён в budget. Drop handles не оставляет reader tasks; explicit abort затем await их отмены. Сохранить stderr history 200 строк и прежнюю retry-классификацию.
- [ ] **Step 4 — GREEN.** Обе integration suites, process unit tests, host gate. Проверять отсутствие живых fixture PGID, не только состояние UI.
- [ ] **Step 5 — commit.** `git commit -m "fix: bound concurrent tunnel shutdown and own SSH groups"`.

### Task 5: Runtime startup ordering, notify and bounded exit

**Files:** Create `src/platform/{ssh,notify}.rs`, `src/web/runtime.rs`, `tests/runtime.rs`; modify `src/web/mod.rs`, manager options construction; add `docs/testing/fixtures` только если нужны test data.

**Interfaces:**
- `ssh::resolve_program(explicit: Option<&Path>, override_env: Option<&OsStr>, path_env: Option<&OsStr>) -> Result<PathBuf, SshError>` (macOS без overrides default `/usr/bin/ssh`); `system_config() -> PathBuf`, `user_config(home: &Path) -> PathBuf`.
- `notify::ready(socket: Option<&OsStr>) -> io::Result<()>`: Linux sends `READY=1`, supports pathname/abstract; macOS no-op. Budget datagram send `1 s`; missing socket no-op, supplied invalid socket error.
- `RuntimeOptions { paths: AppPaths, control: ControlPaths, system_ssh_config: PathBuf, user_ssh_config: PathBuf, manager: ManagerOptions, shutdown_budget: Duration, http_drain: Duration, notify_socket: Option<OsString> }`. Единственный SSH executable — `manager.ssh_program`, установленный resolver в production wrapper; не дублировать это поле.
- `pub async fn web::runtime::run(port: u16, options: RuntimeOptions, stop: impl Future<Output = ()> + Send + 'static) -> Result<(), WebError>` — library coordinator для tests, не новый public remote-control API. RuntimeOptions и его поля доступны integration tests.
- `pub async fn web::serve(port: u16) -> Result<(), WebError>` остаётся совместимой обёрткой; `pub async fn serve_with_paths(port: u16, overrides: Option<ServePaths>, ssh: Option<PathBuf>) -> Result<(), WebError>` для CLI Task 8. `web::build_router` и AppState поля UI сохраняются.

- [ ] **Step 1 — RED: targeted startup/notify tests.** `tests/runtime.rs` строит RuntimeOptions на tempdir и fake SSH; tests могут работать от root, production wrapper — нет.

```rust
// occupied_http_port_starts_zero_ssh
assert!(result.is_err());
assert_eq!(ssh_start_count, 0);
assert!(!received_ready);
// ready_follows_bind_and_instance_lock
assert_eq!(datagram, b"READY=1");
assert!(second_instance_result.is_err());
// explicit_bad_ssh_does_not_fallback
assert!(resolve_program(Some(&missing), None, Some(&path)).is_err());
```

Дополнительно `notify_abstract_socket` Linux-only, `manual_run_without_notify`, `serving_error_still_stops_groups`, `stalled_request_exit_releases_listener`. Для stalled HTTP integration helper запускается в отдельном test subprocess со своим Tokio runtime; parent посылает stop и проверяет exit в пределах test budget, закрытие listener и dead fixture PGIDs. Не считать drop Axum future полным teardown detached connections. Private injectable serving-result seam в `web/runtime.rs` unit tests моделирует error без fake production flag.

- [ ] **Step 2 — проверить RED.** `cargo test --locked --test runtime`, `cargo test --locked platform::notify`, `cargo test --locked platform::ssh`.
- [ ] **Step 3 — реализовать coordinator.** Instance-lock до ConfigStore load/recover и sanitized write; bind перед start_enabled; зарегистрировать Unix signals до actors. Linux notify только после инициализации; удалить NOTIFY_SOCKET/WATCHDOG_* из SSH child env. Один shutdown path для stop/error/notify failure: begin_shutdown немедленно, concurrent actors/drain, 8 s outer budget. CLI runtime завершается после coordinator; library helper не обещает reusable HTTP server ownership. Ошибку cleanup не скрывать, lock не отпускать раньше cleanup. SSH resolution strict regular executable/absolute path; не искать пустые PATH элементы.
- [ ] **Step 4 — GREEN.** Runtime + notify/ssh tests, прежние HTTP/manager suites и host gate. Linux-only abstract test не отмечать проверенным на macOS.
- [ ] **Step 5 — commit.** `git commit -m "fix: verify runtime readiness and bound service exit"`.

### Task 6: Service interface, bounded command runner and launchd adapter

**Files:** Create `src/platform/service/{mod,command,macos}.rs`; modify `src/launchd.rs`; create `tests/fixtures/launchd/default.plist`; inline runner/backend tests.

**Interfaces:**
- `ServiceManager` methods — **ровно** spec §6 signatures: inspect/preflight/render/stop/enable/start/disable/reload/log_hint.
- `ServiceState::{Absent, Owned { enabled: bool, running: bool }, Conflict { reason: String }}`.
- `CommandRunner: Send + Sync { fn run(&self, program: &Path, args: &[OsString], timeout: Duration) -> Result<std::process::Output, CommandError>; }`.
- `RealCommandRunner`; `MacService::new(runner: Arc<dyn CommandRunner>, launchctl: PathBuf, uid: u32) -> Self`.
- `ServiceError`/`CommandError`: IO, timeout, output limit, failed ExitStatus with stderr, conflict; `Display` не теряет команду/вторичные причины.

- [ ] **Step 1 — RED: runner и macOS regression tests.** Снять golden fixture из текущего `render_plist` на synthetic `/Users/test`, port8787; не из живого installed plist.

```rust
// macos_plist_bytes_unchanged
assert_eq!(rendered, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/launchd/default.plist")));
// bounded_runner_retains_real_exit_status
assert_eq!(output.status.code(), Some(23));
assert_eq!(output.stderr, b"failure\n");
// shared_logs_parent_is_untouched: 0750 до и после create service parents
assert_eq!(mode(&logs_parent), 0o750);
```

Дополнительно `command_timeout_kills_and_reaps`, `stdout_limit_rejects_65537_bytes`, `stderr_limit_rejects_65537_bytes`, `reads_both_pipes_without_deadlock`, `launchd_absent_is_not_bus_error`, `launchd_bootstrap_retries_are_bounded`. Fake runner records exact OsString argv. Fixtures статусов launchctl сверить read-only вызовом для **несуществующего synthetic label**, не выгружая реальный job; не угадывать missing по любой ошибке.

- [ ] **Step 2 — проверить RED.** `cargo test --locked platform::service`, `cargo test --locked launchd` на macOS.
- [ ] **Step 3 — реализовать runner/adapter.** Синхронный RealCommandRunner использует собственный current-thread Tokio runtime, вызываемый вне async context; async supervision одновременно читает bounded pipes/ожидает child/deadline. При лимите/timeout убить/reap process group, отменить чтения. MacService render сохраняет plist, stop=проверенный bootout, start=bootstrap+existing retry+kickstart; enable/disable/reload — явные no-op для этого backend, удаление plist делает coordinator. Shared parents и atomic writes выполняются Task 8, не дублировать копирование бинарника в adapter.
- [ ] **Step 4 — GREEN.** Runner tests выполняются обычными `#[test]`, Mac tests — macOS-only; host gate. Linux backend появится Task 7. Legacy main/launchd entrypoints переключаются вместе в Task 8.
- [ ] **Step 5 — commit.** `git commit -m "refactor: add bounded service runner and launchd adapter"`.

### Task 7: Systemd user adapter with verified readiness

**Files:** Create `src/platform/service/{linux,systemd_unit}.rs`, `tests/systemd.rs`, `tests/fixtures/systemd/{unit-paths.json,default.service}`; platform exports.

**Interfaces:**
- Consumes Tasks 1, 5, 6.
- `SystemdService::new(runner: Arc<dyn CommandRunner>, systemctl: PathBuf, busctl: PathBuf) -> Self`.
- `systemd_unit::render(paths: &AppPaths, port: u16, ssh: &Path) -> Result<Vec<u8>, ServiceError>`.
- `linux::parse_unit_paths(bytes: &[u8]) -> Result<Vec<PathBuf>, ServiceError>`: busctl property JSON `{"type":"as","data":["/path/with space/systemd/user", "..."]}`.
- Context-specific escaping helpers private в renderer, не публиковать shell-quote API.

- [ ] **Step 1 — RED: fake-runner/unit tests.** Проверки literal unit:

```rust
assert!(unit.contains("Type=notify\nNotifyAccess=main\n"));
assert!(unit.contains("TimeoutStartSec=15\nTimeoutStopSec=10\nKillMode=mixed\n"));
assert!(unit.contains("WantedBy=default.target"));
assert!(!unit.contains("PassEnvironment="));
assert!(unit.contains("--config-dir"));
// install_profile_mismatch_rejected_before_stop: только read-only inspect calls
assert!(!calls.iter().any(|call| call.args.contains(&OsString::from("stop"))));
```

Named cases: `parses_unitpath_with_spaces`, `rejects_wrong_busctl_type`, `rejects_wrong_fragment`, `rejects_mask_or_foreign_unit`, `rejects_critical_dropin`, `not_found_does_not_hide_bus_failure`, `environment_file_cannot_change_pinned_paths`, `all_default_xdg_values_are_written`. Renderer fixtures с пробелами, `%`, `$`, quotes/backslash; отдельно glob characters EnvironmentFile (safe literal либо explicit rejection), CR/LF и invalid UTF8 rejected before publish.

- [ ] **Step 2 — проверить RED.** На Linux `cargo test --locked --test systemd` и unit tests `platform::service::linux`; на macOS renderer pure tests допустимы, но это не runtime backend verification.
- [ ] **Step 3 — реализовать backend.** Read-only preflight bus/version/UnitPath/profile; service ownership проверяет marker/path и effective critical properties. Не изменять environment user manager и не выполнять systemctl link в чужой профиль. start ждёт READY через `systemctl --user start`; runner failure/timeout сохраняются. Inspect использует LoadState/FragmentPath/ActiveState/UnitFileState, а не localized error text. Проверку render unit проводить после reload до enable/start, чтобы drop-in не обходил Type=notify.
- [ ] **Step 4 — GREEN и реальный parser.** `cargo test --locked --test systemd`; отдельный ignored `verify_rendered_units` запускает `systemd-analyze verify` на настоящих generated fixtures (temporary tree с stub executable, без user manager); exit0 и отсутствие invalid-directive diagnostics. Host gate. Запуск verify с отсутствующим systemd-analyze — failure, не skip-as-pass. Проверить версию/форму busctl JSON на целевой Linux-платформе.
- [ ] **Step 5 — commit.** `git commit -m "feat: add verified systemd user service backend"`.

### Task 8: Common install/uninstall, recovery and CLI integration

**Files:** Create `src/install.rs`, `tests/install.rs`; modify `src/{main,cli,lib,launchd}.rs`, `src/platform/service/mod.rs`; run existing launchd/store/runtime suites.

**Interfaces:**
- `install::install(paths: &AppPaths, control: &ControlPaths, service: &dyn ServiceManager, source: &Path, ssh: &Path, port: u16) -> Result<InstallReport, InstallError>`.
- `install::uninstall(paths: &AppPaths, control: &ControlPaths, service: &dyn ServiceManager, purge: bool) -> Result<UninstallReport, InstallError>`.
- `InstallReport { url: String, log_hint: String }`; `UninstallReport { config_file: PathBuf, purged: bool, retained: Vec<PathBuf>, log_hint: String }`.
- Private `RecoverySnapshot::capture(paths: &AppPaths, previous: &ServiceState) -> Result<Self, InstallError>`, `restore_files(&self, guard: &InstanceLock) -> Result<(), InstallError>`; restore требует lock-token типом. Persisted snapshot metadata содержит old paths/modes/absent/enabled/running, не пользовательский JSON.
- `platform::service::current(uid: u32) -> Result<Box<dyn ServiceManager>, ServiceError>` resolves native service tools и создаёт backend.
- Clap Serve добавляет скрытые `Option<PathBuf>` config_dir/data_dir/state_dir/ssh_program; группа трёх directories требует all-or-none. Install/Serve port parser `clap::value_parser!(u16).range(1..)`. Существующий синтаксис install/uninstall/serve остаётся.

- [ ] **Step 1 — RED: CLI/coordination acceptance cases.** Tests используют tempdir account-home и FakeService, не реальный launchctl/systemctl. Root-policy тестирует `validate_uid`, business coordinator fixtures внедряет native data paths без production bypass flag.

```rust
// plain_uninstall_preserves_macos_log_and_config
assert_eq!(std::fs::read(&config).unwrap(), config_before);
assert_eq!(std::fs::read(&log).unwrap(), log_before);
// foreground_prevents_purge
assert!(result.is_err());
assert_eq!(std::fs::read(&config).unwrap(), config_before);
assert_eq!(inode(&control.instance), inode_before);
// failed_start_rolls_back_only_owned_installation
assert_eq!(std::fs::read(&binary).unwrap(), previous_binary);
assert_eq!(std::fs::read(&unit).unwrap(), previous_unit);
assert_eq!(std::fs::read(&config).unwrap(), user_config_before);
```

Fault matrix: inspect/preflight, snapshot, stop, instance contention, binary persist, unit persist, reload, effective-unit validation, enable, start, rollback-stop, rollback-lock, rollback-restore, restart-old. Assert exact no-delete/no-success behavior; when rollback blocked assert recovery path still exists and original+secondary errors printed. `purge_after_absent_unit_still_checks_instance`, `concurrent_install_and_uninstall_fail_maintenance`, `serve_cannot_start_during_purge`, `foreground_wins_restart_gap_no_unsafe_rollback`, `purge_removes_corrupt_backups_but_not_shared_sibling`, `custom_roots_conflict_with_control_rejected`.

CLI cases `port_zero_rejected`, `partial_serve_overrides_rejected`, `complete_overrides_accepted`, `legacy_cli_unchanged`, `root_commands_refused` (actual CLI subprocess only in root CI; skip reason recorded on non-root host).

- [ ] **Step 2 — проверить RED.** `cargo test --locked --test install`, `cargo test --locked cli`. Ни один test не вызывает install рабочего сервиса.
- [ ] **Step 3 — реализовать coordinator и wiring.** Следовать spec §6.1–6.3 буквально: maintenance → preflight/snapshot → stop → instance → atomic publish/reload/enable → release instance → start при сохранённом maintenance. Ошибки preflight/capture не останавливают старый сервис. Recovery повторно проверяет stop/instance; без proof ownership не трогает файлы. Uninstall строит/валидирует CleanupPlan до stop/удаления и при любой stop/bus/reload ошибке не продолжает purge. Snapshot временный, сохранение пути только для failed recovery; orphan snapshot не применяется автоматически.

В main перед production operation — validate actual UID. **Final controller ruling supersedes the original spawn_blocking instruction:** main и install/uninstall синхронны, вне Tokio context; runtime создаётся только для serve. `spawn_blocking` сохраняет entered handle и не является допустимой границей для RealCommandRunner. Serve вызывает Task 5 wrapper. С этого коммита gate `pub mod launchd` через `cfg(target_os="macos")`; backend selection compile-time. Удалить/делегировать старые дублирующие launchd install_files/uninstall_files, сохранив regression tests в подходящем модуле, не публичную конкурирующую реализацию очистки. Cargo/CLI descriptions сделать macOS+Linux, UI assets не менять.

- [ ] **Step 4 — GREEN.** Полный host gate и Linux `cargo test --locked` без live systemd. `git diff` проверяет, что plist golden и README VNC workaround неизменны. Запрещено считать fake-runner start доказательством реального systemd READY — это Task 9 smoke.
- [ ] **Step 5 — commit.** `git commit -m "feat: coordinate safe user service installation and recovery"`.

### Task 9: GitLab CI, operator docs and real platform acceptance

**Files:** Create `.gitlab-ci.yml`, `docs/testing/linux-smoke.md`; modify `README.md`; verification record create `docs/testing/2026-11-10-linux-support-verification.md` (если выполнение в другую дату — фактическая дата).

**Interfaces:** Consumes весь spec; generated verify test `cargo test --locked --test systemd verify_rendered_units -- --ignored --exact` из Task 7. Никаких production интерфейсов.

- [ ] **Step 1 — RED: проверка CI до создания файла.** Зафиксировать, что workflow/merge gate ещё отсутствуют. В checklist CI нужны MR/default-branch/no-duplicate rules и fmt/clippy/test/real renderer-verify. Не имитировать TDD несуществующим тестом на prose: для документации проверка — executable commands + review against spec.
- [ ] **Step 2 — написать CI.** Workflow — точный пример spec §11. `rust:1.88`; установить systemd toolset (`apt-get update`, `apt-get install -y --no-install-recommends systemd`) для systemd-analyze без запуска systemd; добавить verify command после cargo tests. Нет live user manager в Docker. `allow_failure` не включать, lockfile соблюдать. В README вынести ручные GitLab settings: Pipelines must succeed + main protection; не менять сервер автоматически.
- [ ] **Step 3 — проверить CI.** GitLab CI Lint целевого instance, затем реальный MR/default-branch pipeline на Docker runner. Ожидается: Linux unit/integration suites и ignored verify прошли, MR pipeline действительно создан. Если нет доступа к GitLab/runner — явно BLOCKED в verification record, не выдавать локальный YAML parse за CI acceptance.
- [ ] **Step 4 — написать operator smoke doc и README.** Точные пути/примеры SSH_AUTH_SOCK (literal absolute, не `$HOME` expansion), manager UnitPath/mismatch, linger-оговорка, постоянные lock exceptions, recovery commands. Smoke doc по spec §10: disposable non-root user, loopback test sshd и marker endpoint, persisted enabled -L, reinstall/new port, foreign listener failure, полный logout/login, marker снова, plain uninstall, foreground purge refusal, final purge, custom XDG. Не использовать VNC/`nc -z`. Полный logout — все sessions закрыты, linger disabled в disposable профиле оператором, не просто закрытие одного shell.
- [ ] **Step 5 — выполнить platform gates.** На macOS: `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`, `cargo build --locked --release`. На Ubuntu 24.04: те же команды + systemd unit verify + реальный smoke doc. Установку рабочего macOS LaunchAgent делать только после отдельного разрешения; до этого указать live smoke NOT RUN, а не PASS. Записать OS/systemd/Rust versions, команды/exit statuses, реальный marker, сохранность файлов, blocked steps.
- [ ] **Step 6 — commit и handoff.** `git commit -m "ci: verify Linux support and document platform operations"`. Whole-branch review перед merge: все review fixes, cleanup/lock invariants, реальные Linux evidence, отсутствие изменения VNC. Никакого push/deploy/merge без запроса пользователя.

## Spec Coverage / Final Acceptance

| Spec | Tasks / проверка |
|---|---|
| §1–3 platforms, paths, unchanged schema | 1, 8, 9; macOS golden и Linux paths |
| §4 permanent locks / command races | 3, 8; межпроцессные guards и race matrix |
| §5 private/shared IO / exact purge | 2, 8; backups/environment/siblings/modes |
| §6 ServiceManager / partial update recovery | 6, 8; real ExitStatus и fault matrix |
| §7.1 launchd preservation | 1, 6, 8, 9; plist golden + разрешённый smoke |
| §7.2 systemd/UnitPath/notify | 5, 7, 8, 9; JSON, verify, READY, real start |
| §7.3 SSH/agent | 5, 7, 9; strict resolver и operator instructions |
| §8 startup/shutdown | 4–5; zero starts, concurrent stop, stalled HTTP subprocess |
| §9 security/errors | 1–8; UID, guards regressions, no shell, error provenance |
| §10–12 testing/CI/docs | 9; actual platform verification, explicit blockers |

Implementation не начат этим планом. Следующий gate: пользователь читает оба документа и выбирает native либо subagent-driven execution. Для этой работы рекомендуется **subagent-driven**: девять связанных задач с опасными файловыми/процессными переходами выигрывают от независимого review каждого интерфейса и lifecycle-контракта.
