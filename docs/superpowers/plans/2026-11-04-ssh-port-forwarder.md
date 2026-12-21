# SSH Port Forwarder Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Собрать и установить на macOS лёгкий Rust-сервис с WebUI для управления локальными SSH-пробросами, автозапуском и автопереподключением.

**Architecture:** Один бинарник Axum/Askama/HTMX управляет отдельными процессами `/usr/bin/ssh`, хранит конфигурацию в атомарно записываемом JSON и устанавливается как пользовательский `LaunchAgent`. Runtime-состояние каждого туннеля обслуживается отдельной tokio-задачей с backoff и ручным retry.

**Tech Stack:** Rust 1.99, Axum 0.8, Askama 0.16, HTMX 2.0.11, Tokio, Serde/JSON, Clap, Nix, Tempfile, UUID.

**Spec:** `docs/superpowers/specs/2026-11-04-ssh-port-forwarder-design.md`

## Global Constraints

- Платформа: macOS, Apple Silicon, `/usr/bin/ssh`.
- WebUI слушает только `127.0.0.1`, порт по умолчанию `8787`.
- Первая версия поддерживает только локальные пробросы `-L`.
- Пароли и содержимое SSH-ключей не хранятся.
- Пользовательские значения никогда не передаются через shell.
- UI на русском языке, светлая и тёмная темы.
- Внешние CDN и Node.js не используются; HTMX, CSS и JS встроены в бинарник.
- Форматирование: `cargo fmt`; линт: `cargo clippy -- -D warnings`; тесты: `cargo test`.
- Автозапуск только после входа пользователя.

## Review Focus

- SSH-хост или пользователь с ведущим `-`: не должен попадать в аргументы как опция; ожидается ошибка валидации.
- Порты `0`, `65536`, нечисловые значения: не должны приниматься; ожидается ошибка у соответствующего поля.
- Одинаковый локальный порт у двух включённых туннелей: второй не должен запускаться; ожидается конфликт.
- Повреждённый JSON: сервис не должен перезаписывать его молча; ожидается резервная копия, пустой старт и предупреждение.
- POST с чужим `Host` или без правильного CSRF-токена: должен быть отклонён до изменения конфигурации.

---

### Task 1: Каркас crate, CLI и пути macOS

**Files:**
- Create: `Cargo.toml`
- Create: `.gitignore`
- Create: `src/lib.rs`
- Create: `src/main.rs`
- Create: `src/cli.rs`
- Create: `src/paths.rs`

**Interfaces:**
- Consumes: nothing.
- Produces:
  - `pub struct Cli { pub command: Command }` with `Command::{Serve { port: u16 }, Install { port: u16 }, Uninstall { purge: bool }}`
  - `Cli::try_parse_from` via Clap.
  - `pub struct AppPaths { data_dir, config_file, bin_dir, installed_binary, launch_agent, log_file }`
  - `AppPaths::for_home(home: &Path) -> AppPaths`
  - `AppPaths::discover() -> Result<AppPaths, PathError>`

- [ ] **Step 1: Создать `Cargo.toml`, `.gitignore` и пустые модули.**

Зависимости: `askama = "0.16"`, `axum = "0.8"`, `clap = { version = "4", features = ["derive"] }`, `dirs = "6"`, `nix = { version = "0.31", features = ["signal", "user"] }`, `rand = "0.9"`, `serde = { version = "1", features = ["derive"] }`, `serde_json = "1"`, `tempfile = "3"`, `thiserror = "2"`, `tokio = { version = "1", features = ["full"] }`, `tower-http = { version = "0.6", features = ["trace"] }`, `tracing = "0.1"`, `tracing-subscriber = { version = "0.3", features = ["env-filter"] }`, `uuid = { version = "1", features = ["v4", "serde"] }`.

Dev: `http-body-util = "0.1"`, `tower = { version = "0.5", features = ["util"] }`.

`.gitignore`: `/target`, `.DS_Store`, `*.log`.

- [ ] **Step 2: Написать падающие тесты путей и CLI.**

В `src/paths.rs` проверить:

```rust
#[test]
fn paths_match_macos_layout() {
    let p = AppPaths::for_home(Path::new("/Users/test"));
    assert_eq!(p.config_file, Path::new("/Users/test/Library/Application Support/ssh-port-forwarder/config.json"));
    assert_eq!(p.installed_binary, Path::new("/Users/test/Library/Application Support/ssh-port-forwarder/bin/ssh-port-forwarder"));
    assert_eq!(p.launch_agent, Path::new("/Users/test/Library/LaunchAgents/dev.darkspire.ssh-port-forwarder.plist"));
    assert_eq!(p.log_file, Path::new("/Users/test/Library/Logs/ssh-port-forwarder.log"));
}
```

В `src/cli.rs` проверить `serve --port 9000`, `install`, `uninstall --purge`, `--version`.

- [ ] **Step 3: Запустить тесты и увидеть ошибку компиляции отсутствующих типов.**

Run: `cargo test paths cli`
Expected: FAIL из-за отсутствующих `AppPaths`/`Cli`.

- [ ] **Step 4: Реализовать пути и CLI.**

`main` пока диспетчеризует команды в заглушки, возвращающие `Ok(())`; `lib.rs` экспортирует `cli` и `paths`.

- [ ] **Step 5: Проверить и закоммитить.**

Run: `cargo test && cargo fmt --check`
Expected: PASS.

```bash
git add Cargo.toml Cargo.lock .gitignore src
git commit -m "chore: scaffold Rust service and macOS paths"
```

---

### Task 2: Модель, форма и валидация

**Files:**
- Create: `src/model.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes: `AppPaths` не требуется.
- Produces:
  - `pub struct Tunnel` с полями из спецификации; `Uuid` для `id`.
  - `pub struct TunnelForm` (десериализуемая HTML-форма) с `csrf: String`.
  - `pub struct TunnelInput` с нормализованными значениями.
  - `pub struct ValidationErrors { pub fields: BTreeMap<&'static str, String> }`.
  - `pub struct NewTunnel { pub input: TunnelInput, pub id: Uuid, pub enabled: bool }` либо методы преобразования в `Tunnel`.
  - `TunnelInput::from_form(form: &TunnelForm) -> Result<TunnelInput, ValidationErrors>`.
  - `TunnelInput::into_tunnel(self, id: Uuid) -> Tunnel`.
  - `validate_unique_enabled_port(tunnels: &[Tunnel], candidate: &Tunnel, exclude: Option<Uuid>) -> Result<(), ValidationErrors>`.
  - `format_forward_spec(local_bind: &str, local_port: u16, remote_host: &str, remote_port: u16) -> String`.

- [ ] **Step 1: Написать падающие тесты.**

Покрыть:
- минимальный проброс `demo` + `5901` + `127.0.0.1:5901` проходит;
- пустые имя/host/порты дают ошибки полей;
- `ssh_host = "-oProxyCommand=bad"` отклоняется;
- host/user с пробелом отклоняются;
- порты `0`, `65536`, `abc` отклоняются;
- пустые `ssh_port`, `ssh_user`, `identity_file` превращаются в `None`;
- `identity_file = "~/missing"` отклоняется, существующий временный файл принимается;
- пустой `local_bind` становится `127.0.0.1`, пустой `remote_host` — `127.0.0.1`;
- дубликат local port среди enabled отклоняется, а при `exclude` редактируемой записи — нет;
- IPv6 bind форматируется как `[::1]:8080:127.0.0.1:80`;
- IPv4 bind форматируется как `127.0.0.1:8080:127.0.0.1:80`.

- [ ] **Step 2: Запустить и убедиться в падении.**

Run: `cargo test model`
Expected: FAIL.

- [ ] **Step 3: Реализовать модель и валидацию.**

Сообщения об ошибках — короткие русские фразы. `csrf` не участвует в доменной валидации. `enabled` в форме — `Option<String>`: наличие означает `true`.

- [ ] **Step 4: Прогнать тесты.**

Run: `cargo test model`
Expected: PASS.

- [ ] **Step 5: Коммит.**

```bash
git add src/lib.rs src/model.rs
git commit -m "feat: add tunnel model and validation"
```

---

### Task 3: SSH-команда, классификация ошибок и backoff

**Files:**
- Create: `src/ssh.rs`
- Create: `src/retry.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes: `Tunnel`.
- Produces:
  - `pub struct SshSpec { pub program: PathBuf, pub args: Vec<String> }`
  - `pub fn build_ssh_spec(tunnel: &Tunnel, program: &Path) -> SshSpec`
  - `pub enum ErrorKind { Transient, Fatal }`
  - `pub fn classify_ssh_error(lines: &[String]) -> ErrorKind`
  - `pub struct RetryPolicy { pub delays: Vec<Duration> }`
  - `RetryPolicy::default()` → `[5, 10, 20, 40, 60]` секунд.
  - `RetryPolicy::delay_for_attempt(attempt: u32) -> Duration`
  - `RetryPolicy::for_tests() -> RetryPolicy` → `[50, 100, 200]` мс.

- [ ] **Step 1: Написать падающие тесты `ssh`.**

Проверить точный порядок аргументов для минимального туннеля и для туннеля с `ssh_user`, `ssh_port`, `identity_file`. Проверить, что host идёт последним, `-L` присутствует, `BatchMode=yes`, `ClearAllForwardings=yes`, `ExitOnForwardFailure=yes`, `ServerAliveInterval=15`, `ServerAliveCountMax=3`.

Классификация:
- `Connection refused` → Transient;
- `Could not resolve hostname` → Transient;
- `bind: Address already in use` → Fatal;
- `Permission denied (publickey)` → Fatal;
- `Host key verification failed` → Fatal;
- `Bad configuration option` → Fatal;
- пустой срез → Transient.

- [ ] **Step 2: Написать падающие тесты backoff.**

Проверить `5s, 10s, 20s, 40s, 60s, 60s`, `attempt = 0` трактуется как первая попытка, `for_tests` использует миллисекунды.

- [ ] **Step 3: Запустить тесты и увидеть падение.**

Run: `cargo test ssh retry`
Expected: FAIL.

- [ ] **Step 4: Реализовать `ssh.rs` и `retry.rs`.**

`build_ssh_spec` не добавляет `-p`, `-l`, `-i`, если поля `None`. Классификация ищет подстроки без учёта регистра. Приоритет у Fatal-паттернов.

- [ ] **Step 5: Проверить и закоммитить.**

Run: `cargo test ssh retry`
Expected: PASS.

```bash
git add src/lib.rs src/ssh.rs src/retry.rs
git commit -m "feat: build SSH commands and classify retryable errors"
```

---

### Task 4: Атомарное JSON-хранилище

**Files:**
- Create: `src/store.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes: `Tunnel`, `AppPaths`.
- Produces:
  - `pub struct AppConfig { pub version: u32, pub tunnels: Vec<Tunnel> }`, `AppConfig::default()` с `version = 1`.
  - `pub struct LoadedConfig { pub config: AppConfig, pub warning: Option<String> }`
  - `pub struct ConfigStore { path: PathBuf }`
  - `ConfigStore::new(path: PathBuf) -> ConfigStore`
  - `ConfigStore::new_with_paths(paths: &AppPaths) -> ConfigStore`
  - `ConfigStore::load(&self) -> Result<LoadedConfig, StoreError>`
  - `ConfigStore::save(&self, config: &AppConfig) -> Result<(), StoreError>`
  - `pub enum StoreError { Io, Json, UnsupportedVersion, ... }`

- [ ] **Step 1: Написать падающие тесты хранилища.**

Использовать `tempfile::tempdir()`:
- отсутствующий файл → пустой конфиг без warning;
- save/load roundtrip сохраняет порядок;
- файл имеет mode `0600` на Unix;
- директория создаётся с mode `0700`;
- повреждённый JSON → пустой конфиг, warning, файл `config.json.corrupt-*` существует и содержит исходные байты;
- `version: 2` → recovery и warning;
- после save в директории не остаётся временных файлов.

- [ ] **Step 2: Запустить и убедиться в падении.**

Run: `cargo test store`
Expected: FAIL.

- [ ] **Step 3: Реализовать хранилище.**

Атомарная запись через `NamedTempFile::new_in(parent)`, `write_all`, `flush`, `sync_all`, установка прав, `persist`. Для восстановления использовать `std::fs::rename`; имя копии — `config.json.corrupt-<unix_seconds>`, при коллизии добавить суффикс.

- [ ] **Step 4: Проверить и закоммитить.**

Run: `cargo test store`
Expected: PASS.

```bash
git add src/lib.rs src/store.rs
git commit -m "feat: persist configuration atomically"
```

---

### Task 5: Менеджер туннелей и супервизор процессов

**Files:**
- Create: `src/manager.rs`
- Create: `tests/manager.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes: `ConfigStore`, `Tunnel`, `TunnelInput`, `build_ssh_spec`, `classify_ssh_error`, `RetryPolicy`, `ValidationErrors`.
- Produces:
  - `pub enum TunnelState { Disabled, Starting, Connected, Retrying { attempt: u32, retry_at: Instant }, Error }`
  - `pub struct TunnelView { pub tunnel: Tunnel, pub state: TunnelState, pub last_error: Option<String>, pub stderr_tail: Vec<String>, pub retry_in_secs: Option<u64> }`
  - `pub struct ManagerOptions { pub ssh_program: PathBuf, pub retry_policy: RetryPolicy, pub connect_grace: Duration, pub stop_grace: Duration }`
  - `TunnelManager::new(store: ConfigStore, options: ManagerOptions) -> Result<Arc<TunnelManager>, ManagerError>` (async, загружает конфиг)
  - `TunnelManager::start_enabled(&self)`
  - `list(&self) -> Vec<TunnelView>`
  - `get(&self, id: Uuid) -> Option<Tunnel>`
  - `create(&self, input: TunnelInput) -> Result<Uuid, ManagerError>`
  - `update(&self, id: Uuid, input: TunnelInput) -> Result<(), ManagerError>`
  - `set_enabled(&self, id: Uuid, enabled: bool) -> Result<(), ManagerError>`
  - `retry(&self, id: Uuid) -> Result<(), ManagerError>`
  - `delete(&self, id: Uuid) -> Result<(), ManagerError>`
  - `shutdown(&self)`
  - `startup_warning(&self) -> Option<String>`
  - `ManagerError::{NotFound, Disabled, Conflict, Store, ...}`

- [ ] **Step 1: Написать тесты менеджера с fake SSH.**

Тестовый helper создаёт shell-скрипт в tempdir и `ManagerOptions` с `for_tests()` и короткими grace-интервалами:
- скрипт `sleep 30` → после `start_enabled` состояние `Connected`;
- скрипт с `echo "Connection refused" >&2; exit 255` → `Retrying`, счётчик запусков растёт;
- скрипт с `echo "bind: Address already in use" >&2; exit 255` → `Error`, после паузы счётчик не растёт;
- `retry()` на Retrying/Error запускает процесс немедленно;
- `set_enabled(false)` завершает `sleep`-процесс и даёт `Disabled`;
- create с enabled пишет конфиг и запускает; disabled — только пишет;
- update активного туннеля перезапускает его;
- delete удаляет из конфига и останавливает;
- после `shutdown` дочерние процессы не живы;
- дубликат local port среди enabled даёт `Conflict`.

Проверка процесса: скрипт пишет PID в файл; тест проверяет `kill(pid, 0)` до/после.

- [ ] **Step 2: Запустить и увидеть падение.**

Run: `cargo test --test manager`
Expected: FAIL.

- [ ] **Step 3: Реализовать runtime-задачу.**

Одна tokio-задача на туннель, команды `Stop`, `Retry`. При старте: `Starting`, spawn, grace period, `Connected`. Stderr читается в кольцевой буфер (20 строк). На выходе — классификация, `Retrying` с `tokio::time::sleep` или `Error` с ожиданием команды. SIGTERM через `nix`, затем SIGKILL через grace timeout. `kill_on_drop(true)`.

- [ ] **Step 4: Реализовать CRUD и сохранение.**

Все мутации сериализуются `tokio::sync::Mutex`. Сначала валидация, затем сохранение, затем применение runtime. При ошибке сохранения runtime не меняется. При update/disable/delete активный процесс останавливается.

- [ ] **Step 5: Прогнать тесты.**

Run: `cargo test --test manager`
Expected: PASS.

- [ ] **Step 6: Коммит.**

```bash
git add src/lib.rs src/manager.rs tests/manager.rs
git commit -m "feat: supervise SSH tunnels with automatic retries"
```

---

### Task 6: WebUI, безопасность и HTTP-тесты

**Files:**
- Create: `src/web/mod.rs`
- Create: `src/web/handlers.rs`
- Create: `src/views.rs`
- Create: `src/assets.rs`
- Create: `templates/base.html`
- Create: `templates/dashboard.html`
- Create: `templates/form.html`
- Create: `templates/_tunnel_rows.html`
- Create: `assets/app.css`
- Create: `assets/app.js`
- Create: `assets/htmx.min.js`
- Create: `tests/http.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes: `Arc<TunnelManager>`, `TunnelForm`, `TunnelInput`, `ValidationErrors`.
- Produces:
  - `pub struct AppState { pub manager: Arc<TunnelManager>, pub csrf: String, pub port: u16, pub startup_warning: Option<String> }`
  - `pub fn build_router(state: AppState) -> Router`
  - `pub async fn serve(port: u16) -> anyhow-like Result<(), Box<dyn Error>>` или `Result<(), AppError>`.
  - Routes из спецификации.
  - `pub fn generate_csrf_token() -> String`.

- [ ] **Step 1: Скачать pinned HTMX 2.0.11 и лицензию.**

```bash
curl -fsSL https://unpkg.com/htmx.org@2.0.11/dist/htmx.min.js -o assets/htmx.min.js
curl -fsSL https://unpkg.com/htmx.org@2.0.11/LICENSE -o assets/htmx.LICENSE
```

Проверить, что файл не пустой и содержит `htmx`.

- [ ] **Step 2: Написать падающие HTTP-тесты.**

Helper создаёт `AppState` с временным конфигом, fake SSH `sleep 30`, тестовым CSRF, портом `8787`, собирает router. Проверить:
- `GET /` → 200, заголовки CSP, X-Frame-Options, содержимое «SSH Port Forwarder»;
- `GET /healthz` → 200;
- POST без/с неверным CSRF → 403, конфиг не изменён;
- POST с `Host: evil.example` → 421;
- создание валидной формы → 303 и запись в конфиге;
- невалидная форма → 422 и текст ошибки;
- редактирование, toggle, retry, delete → 303 и ожидаемые изменения;
- дубликат локального порта через toggle → redirect с `error=conflict`;
- `GET /partials/tunnels` → 200 и HTML строк;
- `GET /assets/app.css`, `/assets/app.js`, `/assets/htmx.min.js` → 200 с правильным Content-Type;
- без CSRF в action-форме → 403.

- [ ] **Step 3: Запустить и убедиться в падении.**

Run: `cargo test --test http`
Expected: FAIL.

- [ ] **Step 4: Реализовать шаблоны и дашборд.**

Шаблоны Askama наследуют `base.html`. HTMX polling: `hx-get="/partials/tunnels"`, `hx-trigger="every 2s"`, `hx-swap="innerHTML"`. Все действия — обычные POST-формы с hidden `csrf`. Кнопка удаления использует `data-confirm`; `app.js` показывает `confirm`. Статусы и ошибки — на русском. CSS: системные шрифты, адаптивная таблица, светлая/тёмная темы.

- [ ] **Step 5: Реализовать обработчики и безопасность.**

Проверка CSRF helper в каждом POST. Host-middleware: разрешены `127.0.0.1:<port>` и `localhost:<port>`, иначе 421. Security headers middleware. Redirect 303 с кодами уведомлений. Ошибки валидации рендерят форму 422 с сохранёнными значениями.

- [ ] **Step 6: Реализовать `serve`.**

`AppPaths::discover`, `ConfigStore`, `TunnelManager::new`, `start_enabled`, `build_router`, bind `(Ipv4Addr::LOCALHOST, port)`, graceful shutdown по Ctrl-C/SIGTERM, затем `manager.shutdown()`.

- [ ] **Step 7: Проверить тесты и вручную открыть UI.**

Run: `cargo test --test http && cargo run -- serve --port 8787`
Expected: тесты PASS; `curl -s http://127.0.0.1:8787/healthz` возвращает `ok`, главная страница рендерится.

- [ ] **Step 8: Коммит.**

```bash
git add src/lib.rs src/web src/views.rs src/assets.rs templates assets tests/http.rs
git commit -m "feat: add local WebUI for managing tunnels"
```

---

### Task 7: LaunchAgent, install/uninstall и README

**Files:**
- Create: `src/launchd.rs`
- Modify: `src/main.rs`
- Modify: `src/lib.rs`
- Modify: `README.md`

**Interfaces:**
- Consumes: `AppPaths`, `Cli`.
- Produces:
  - `pub fn render_plist(paths: &AppPaths, port: u16) -> String`
  - `pub fn install_files(paths: &AppPaths, port: u16, current_exe: &Path) -> Result<(), InstallError>`
  - `pub fn uninstall_files(paths: &AppPaths, purge: bool) -> Result<(), InstallError>`
  - `pub fn load_agent(paths: &AppPaths) -> Result<(), InstallError>`
  - `pub fn unload_agent(paths: &AppPaths) -> Result<(), InstallError>`

- [ ] **Step 1: Написать падающие тесты plist и файловой установки.**

Проверить:
- plist содержит label, `RunAtLoad`, `KeepAlive`, `SuccessfulExit=false`, `ProcessType=Background`, `ThrottleInterval=10`, порт, путь к логу;
- XML-экранирование пути с `&`;
- `install_files` во временном home создаёт каталоги, копирует executable, выставляет mode `0755`, пишет plist `0644`;
- `uninstall_files(purge=false)` удаляет plist и установленный бинарник, но оставляет config;
- `uninstall_files(purge=true)` удаляет data dir и лог.

- [ ] **Step 2: Запустить и увидеть падение.**

Run: `cargo test launchd`
Expected: FAIL.

- [ ] **Step 3: Реализовать установку.**

`install`: `install_files`, `unload_agent` (игнорировать отсутствие), `load_agent`, вывод URL. `uninstall`: `unload_agent`, `uninstall_files`. Использовать `launchctl bootout gui/<uid>/<label>`, `bootstrap gui/<uid> <plist>`, `kickstart -k gui/<uid>/<label>`. UID — `nix::unistd::Uid::current()`.

- [ ] **Step 4: Обновить README.**

Разделы: возможности, требования, сборка и установка, использование, поля формы, автозапуск, логи и диагностика, удаление, ограничения, разработка и тесты, безопасность. Отметить, что автозапуск происходит после входа, и что статус `Connected` не проверяет сервис на удалённой стороне.

- [ ] **Step 5: Проверить тесты.**

Run: `cargo test launchd`
Expected: PASS.

- [ ] **Step 6: Коммит.**

```bash
git add Cargo.toml Cargo.lock src src/main.rs README.md
git commit -m "feat: install service as macOS LaunchAgent"
```

---

### Task 8: Полная проверка, установка и приёмка

**Files:**
- Modify: `README.md` при обнаружении неточностей.

**Interfaces:**
- Consumes: всё приложение.
- Produces: работающий сервис на macOS.

- [ ] **Step 1: Прогнать все автоматические проверки.**

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Expected: всё PASS без предупреждений.

- [ ] **Step 2: Собрать release.**

```bash
cargo build --release
```

Expected: бинарник `target/release/ssh-port-forwarder`.

- [ ] **Step 3: Установить сервис.**

```bash
./target/release/ssh-port-forwarder install
launchctl print gui/$(id -u)/dev.darkspire.ssh-port-forwarder
```

Expected: LaunchAgent в состоянии running; `curl -s http://127.0.0.1:8787/healthz` → `ok`.

- [ ] **Step 4: Проверить WebUI и CRUD через HTTP.**

Получить главную, извлечь CSRF-токен, создать тестовый disabled-туннель, проверить отображение, изменить, удалить. Убедиться, что конфиг меняется только после успешных запросов.

- [ ] **Step 5: Проверить реальный проброс.**

Настроить через UI или POST один локальный проброс к доступному SSH-хосту (например, `demo:2222` → `127.0.0.1:5901`), дождаться статуса `Подключён`, проверить `nc -z 127.0.0.1 5901`, затем удалить тестовую запись, если она не нужна пользователю. Если хост недоступен, проверить статус `Повтор через N с`, работу кнопки Retry и отсутствие зависших процессов.

- [ ] **Step 6: Проверить автозапуск.**

```bash
launchctl kickstart -k gui/$(id -u)/dev.darkspire.ssh-port-forwarder
sleep 2
curl -s http://127.0.0.1:8787/healthz
```

Expected: сервис поднимается, включённые туннели восстанавливаются.

- [ ] **Step 7: Финальный статус и коммит.**

```bash
git status --short
git add -A
git commit -m "chore: finalize macOS SSH port forwarder"
```

Expected: чистое рабочее дерево, все проверки пройдены.
