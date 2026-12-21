# Поддержка Linux и платформенный слой — дизайн

**Дата:** 2026-11-09. **Ревизия:** 2026-11-10, после повторного технического review.

Связанные документы:
- [Исходный дизайн](2026-11-04-ssh-port-forwarder-design.md)
- [WebUI и импорт SSH-команд](2026-11-05-ui-redesign-design.md)

## 1. Цель и границы

Сделать Linux поддерживаемой платформой: тот же WebUI и SSH-пробросы, пользовательская установка без root, systemd user, XDG-каталоги и journald. Сохранить существующие macOS-пути, формат JSON `version: 1`, plist, команды launchd и VNC-сценарий.

Целевое Linux-окружение первой версии: systemd >= 249, пользовательская сессия с user manager, `systemctl` и `busctl` из systemd, системный OpenSSH. Приёмочная платформа — Ubuntu 24.04; другие дистрибутивы с этими условиями не объявляются отдельно проверенными без smoke-теста. Rust 1.88, edition 2024. Новые Rust-зависимости не нужны; существующий `nix` становится Unix-only и получает feature `fs`.

Входит: платформенные пути/файлы/процессы, небольшой `ServiceManager`, install/uninstall, постоянная блокировка экземпляра, безопасный purge, ограниченный shutdown, GitLab CI, Linux smoke-тест.

Не входит: Windows, Linux без systemd, пакеты `.deb`/`.rpm`, управление агентом и ключами, SSH-пароли, новые виды пробросов, изменение WebUI/парсера/схемы JSON, запуск с привилегиями, self-update. Не проектируем заранее Windows Service/Task Scheduler API: при будущем переносе понадобятся также файловый и процессный адаптеры, а не только новый `ServiceManager`.

Приложение не включает и не выключает linger. Unit привязан к `default.target` user manager: обычно он стартует при первом входе и завершается после последней сессии. Уже включённый администратором linger может запускать manager при загрузке; приложение не обещает запретить это и не меняет чужую настройку. Готовность графического окружения или ssh-agent к этому моменту не гарантируется.

Критерии приёмки:
1. Linux `install` создаёт unit, включает автозапуск и сообщает успех только после READY от установленного процесса.
2. Сохранённый включённый туннель реально передаёт данные после перезапуска и нового входа пользователя.
3. Один пользователь не может запустить два экземпляра, даже с разными HTTP-портами, XDG-каталогами и `XDG_RUNTIME_DIR`.
4. Uninstall не удаляет данные работающего ручного экземпляра; purge удаляет только явно перечисленные ресурсы приложения.
5. Общие HTTP/manager-тесты выполняются на обеих ОС; launchd-тесты — на macOS, systemd-тесты — на Linux. Количество тестов не обязано совпадать.
6. На macOS обычный uninstall сохраняет конфиг и лог, plist и рабочий VNC не меняются.

## 2. Архитектура и файлы

Бизнес-логика остаётся общей; выбор service backend — compile-time, без runtime выбора ОС.

```text
src/
  paths.rs                  # общий AppPaths; сохраняет публичную точку импорта
  install.rs                # общий install/uninstall, снимки и recovery
  platform/
    mod.rs                  # cfg платформ и типы ошибок
    paths.rs                # расчёт путей с внедрённым окружением
    fs.rs                   # private/shared dirs, атомарная запись, purge roots
    instance.rs             # instance.lock и maintenance.lock
    user.rs                 # effective UID и home из учётной записи
    ssh.rs                  # разрешение OpenSSH и конфигов
    process.rs              # собственная группа SSH-процессов, stop/reap
    notify.rs               # Linux READY=1; macOS no-op
    service/
      mod.rs                # ServiceManager и типизированные состояния
      command.rs            # CommandRunner с exit status и timeout
      macos.rs              # launchd adapter
      linux.rs              # systemd user adapter и проверка UnitPath
      systemd_unit.rs       # генерация и контекстное экранирование
  web/runtime.rs            # startup/shutdown coordinator, не маршруты UI
```

`src/launchd.rs` остаётся macOS-only реализацией генерации plist/launchctl; существующие тесты переносятся или сохраняются рядом. Общие слои не импортируют launchd напрямую. Небольшие value-типы допустимы рядом с их владельцем; не создавать универсальную библиотеку сервис-менеджеров.

## 3. Пути и приоритеты

`AppPaths` содержит `home`, `config_dir`, `config_file`, `data_dir`, `bin_dir`, `installed_binary`, `state_dir`, `ssh_config_file`, `service_file`, `log: LogDestination`, а для Linux — `xdg: Option<ResolvedXdg>` с тремя разрешёнными base-каталогами. `LogDestination` — `File(PathBuf)` либо `Journald { unit: String }`.

| Ресурс | macOS | Linux по умолчанию |
|---|---|---|
| config_dir | `~/Library/Application Support/ssh-port-forwarder` | `~/.config/ssh-port-forwarder` |
| config_file | `config_dir/config.json` | `config_dir/config.json` |
| data_dir | совпадает с config_dir | `~/.local/share/ssh-port-forwarder` |
| bin_dir | `data_dir/bin` | `data_dir/bin` |
| installed_binary | `bin_dir/ssh-port-forwarder` | `bin_dir/ssh-port-forwarder` |
| state_dir | совпадает с data_dir | `~/.local/state/ssh-port-forwarder` |
| ssh_config_file | `data_dir/ssh_config.sanitized` | `state_dir/ssh_config.sanitized` |
| service_file | `~/Library/LaunchAgents/dev.darkspire.ssh-port-forwarder.plist` | `$XDG_CONFIG_HOME/systemd/user/ssh-port-forwarder.service` |
| log | `~/Library/Logs/ssh-port-forwarder.log` | journald |

Linux учитывает `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`: отсутствующее, пустое или относительное значение заменяется стандартным. Runtime-каталог не нужен: `XDG_RUNTIME_DIR` не участвует в выборе блокировок/конфига и используется systemd для соединения с user manager.

Для unit команда `serve` получает внутренние абсолютные аргументы `--config-dir`, `--data-dir`, `--state-dir`, `--ssh-program`; три каталога задаются только вместе. Они важнее окружения. На macOS plist не получает новых аргументов; обычный `serve --port` остаётся совместимым. Эти параметры скрыты из краткого help, но проверяются как обычный CLI-ввод; они не обходят проверку UID или lock.

На Linux unit всегда фиксирует все три разрешённых значения `XDG_*_HOME` через `Environment=`, включая значения по умолчанию. Аргументы каталогов остаются источником истины даже при переопределении переменных пользовательским EnvironmentFile. При последующем install/uninstall с другим XDG-профилем конфликт существующей установки выявляется до замены файлов: чужой `FragmentPath`/другой installed path не перезаписываются; ошибка указывает нужный профиль.

Расчёт путей — чистая функция, принимающая home/окружение/overrides. Тесты не вызывают глобальные `set_var`. Пути для unit должны быть абсолютными UTF-8 без NUL, CR/LF и других управляющих символов; неподдерживаемый путь отклоняется до изменения установки.

## 4. Блокировки и координация команд

### 4.1. Постоянный control_dir

Для одного effective UID разрешён **один** экземпляр приложения, независимо от конфигурационного профиля. Это намеренно строже блокировки отдельного config.json: приложение устанавливает один user unit/LaunchAgent.

`ControlPaths` вычисляется из home учётной записи effective UID (`nix::unistd::User::from_uid`), а не `HOME`/XDG из shell:
- macOS: `<account-home>/Library/Application Support/ssh-port-forwarder-control`;
- Linux: `<account-home>/.local/state/ssh-port-forwarder-control`.

В нём два постоянных файла `instance.lock` и `maintenance.lock`, режим `0600`, сам каталог `0700`. Нужен локальный filesystem с рабочим flock; при невозможности захвата/создания — ошибка, **без fallback** в другой каталог. Control-файлы и каталог никогда не удаляются приложением, в том числе при purge. Небольшие пустые lock-файлы — документированное исключение из очистки пользовательских данных; конфиг/ключи в них не хранятся.

`flock` через владеющий RAII `nix::fcntl::Flock<File>`, nonblocking exclusive; fd с CLOEXEC. Файл открывается без truncate и без следования symlink; проверяются тип, владелец и отсутствие чужого доступа. Устаревший файл не означает занятую блокировку. Не использовать deprecated `nix::fcntl::flock` при `clippy -D warnings`.

### 4.2. Протокол

- `serve` захватывает только `instance.lock` **до** чтения/восстановления конфига, генерации SSH-конфига, bind и запуска туннелей; держит до полной очистки процессов.
- `install`/`uninstall` сначала захватывают `maintenance.lock`, чтобы исключить конкуренцию административных команд; занятость возвращает понятную ошибку, а не бесконечное ожидание.
- После остановки своего managed-сервиса административная команда захватывает `instance.lock` перед заменой/удалением файлов. Если lock занят ручным экземпляром — отказ, данные и бинарник не удалять/не заменять. Уже выполненная остановка managed-сервиса явно отражается в ошибке.
- Install освобождает instance-lock перед запуском нового managed-процесса, но сохраняет maintenance-lock до исхода операции. `serve` не берёт maintenance-lock: иначе запуск из install взаимно заблокировался бы.
- Ручной `serve` может выиграть гонку между освобождением instance-lock и запуском unit. Тогда новый managed-процесс не получает lock/READY, установка завершается ошибкой. Не убивать ручной экземпляр и не пытаться делать rollback/cleanup без повторного exclusive instance-lock.
- Purge держит instance-lock на всём удалении, не удаляет control_dir и освобождает lock только после завершения. Новый явный запуск после окончания purge вправе создать пустую конфигурацию заново.

## 5. Файлы и точная семантика очистки

`ensure_private_dir` применяется только к собственным каталогам приложения. Shared parents (`Library/Logs`, `Library/LaunchAgents`, XDG-корни, `systemd/user`) создаются при необходимости, **существующие права не меняются**. Проверять владение и тип собственных директорий; небезопасные symlink в собственных корнях отклонять до операции. Symlink в общих родителях допустим при безопасно разрешённом пути.

При startup runtime под instance-lock сначала проверяет все собственные config/data/state roots, до чтения JSON/восстановления и записи sanitized config. Отсутствующие app roots допустимы; private-directory preparation выполняется только после общей проверки, не для shared ancestors.

`atomic_write(path, bytes, mode)` и `install_binary` используют случайный `NamedTempFile` рядом с целью, выставляют режим до публикации, записывают/синхронизируют файл, атомарно заменяют цель, синхронизируют parent directory там, где это поддерживается. Существующая гарантия ConfigStore не ослабляется. Ошибки до публикации не трогают старый файл и не оставляют временные файлы. Нельзя копировать через предсказуемый temp, способный оказаться symlink.

Режимы: собственные каталоги `0700`, JSON/backup/sanitized config/locks `0600`, бинарник `0755`, plist/unit `0644`. Не менять содержимое пользовательского `~/.ssh/config`.

Обычный uninstall после остановки и захвата instance-lock удаляет только свой service file, установленный бинарник и пустой bin_dir. Конфиг, corrupt-backups, sanitized config, пользовательский environment, state и macOS-лог остаются.

`uninstall --purge` дополнительно удаляет:
- `config_dir` приложения целиком: JSON, `config.json.corrupt-*`, environment;
- собственные `data_dir` и `state_dir`;
- **только при purge** файл macOS-лога.

Linux journald не очищается. ControlPaths не очищается ни на одной ОС. Никакие runtime-файлы в XDG_RUNTIME_DIR приложение не создаёт. Сначала строится проверенный `CleanupPlan`: абсолютные собственные roots, проверка типов/границ, устранение дублей и вложенных roots. Никогда не удалять home, XDG base dir, Library, общие systemd-каталоги, control_dir/его предка или произвольный root, полученный простым `parent()` config_file. Проверка пересечений применяется и к install-путям: custom XDG не может поместить бинарник/unit/recovery внутрь control_dir. При неоднозначном владении — отказ до удаления. Удаление service file идемпотентно, но отсутствие user bus/ошибка остановки не маскируются под «уже удалён».

## 6. ServiceManager, установка и ошибки обновления

Интерфейс небольшой и синхронный. CLI выполняет install/uninstall вне Tokio runtime; runtime создаётся только для serve. `RealCommandRunner` создаёт собственный ограниченный runtime для supervision команды и отклоняет вызовы из уже entered Tokio context (включая `spawn_blocking`, который не снимает текущий runtime handle):

```rust
pub trait ServiceManager: Send + Sync {
    fn inspect(&self, paths: &AppPaths) -> Result<ServiceState, ServiceError>;
    fn preflight(&self, paths: &AppPaths) -> Result<(), ServiceError>;
    fn render(&self, paths: &AppPaths, port: u16, ssh: &Path)
        -> Result<Vec<u8>, ServiceError>;
    fn stop(&self, paths: &AppPaths) -> Result<(), ServiceError>;
    fn enable(&self, paths: &AppPaths) -> Result<(), ServiceError>;
    fn start(&self, paths: &AppPaths) -> Result<(), ServiceError>;
    fn disable(&self, paths: &AppPaths) -> Result<(), ServiceError>;
    fn reload(&self) -> Result<(), ServiceError>;
    fn log_hint(&self, paths: &AppPaths) -> String;
}
```

`ServiceState` различает `Absent`, `Owned { enabled, running }` и `Conflict { reason }`. Состояние получают структурированными свойствами, не поиском английского «not found» в stderr. Linux возвращает успех из start после READY; macOS сохраняет существующие bootstrap/kickstart-семантику и текст сообщений, не получает новую ложную гарантию readiness.

`CommandRunner` принимает `&Path`, `&[OsString]`, deadline `Duration`; возвращает `std::process::Output` с настоящим ExitStatus. Продакшен-реализация ограничивает время и объём выводов (64 KiB stdout, 64 KiB stderr; переполнение — ошибка), параллельно читает обе трубы, при timeout убивает и reap дочерний процесс. Команды без shell, `stdin=null`, `LC_ALL=C`; обычный deadline 30 s. Fake runner фиксирует аргументы/статусы/таймауты. macOS использует этот же runner, но сохраняет существующий ограниченный retry bootstrap.

### 6.1. Install

1. Проверить UID != 0, порт 1..65535, допустимость путей, наличие SSH и service tools; взять maintenance-lock. Сделать inspect/preflight, отказать при конфликте чужого unit/профиля/маски. До этого не менять бинарник/unit и не останавливать рабочий сервис.
2. Сохранить снимок собственных бинарника и service file (bytes/режим/наличие) и предыдущего enabled/running состояния в приватный temp-каталог recovery; конфиг не изменять.
3. Остановить managed-сервис, получить instance-lock. Если он занят — закончить с явной ошибкой, не заменять файлы.
4. Создать собственные каталоги/shared parents с разными правилами прав; атомарно установить бинарник и service file, reload, проверить фактически загруженный service file/критичные свойства, enable.
5. Освободить instance-lock, start. Linux ждёт READY, а не просто появления процесса или ответа постороннего `/healthz`.
6. При успехе удалить recovery-снимок, освободить maintenance-lock; вывести URL и подсказку по логам.

### 6.2. Ошибки и recovery

Атомарная замена отдельных файлов **не** называется атомарной установкой всего сервиса. Ошибки до stop/publish (включая preflight и capture снимка) не вызывают остановку здорового сервиса или restore; удаляется только неполный снимок этой попытки. После ошибки уже начатой замены:
- остановить только свой managed-сервис; снова получить instance-lock;
- при безопасном захвате восстановить прежние файлы/режимы (или удалить только созданные этой попыткой), reload и прежний enabled-флаг; освободить instance-lock перед возобновлением ранее работавшего managed-сервиса;
- не восстанавливать/не удалять файлы при занятом lock, неизвестном ownership или ошибке остановки;
- никогда не откатывать пользовательский JSON/ключи и не применять purge при неудачной установке;
- если recovery не завершился, сохранить приватный recovery-каталог, вывести первоначальную и recovery-ошибки, пути и команды ручного восстановления; вернуть ненулевой код. Не сообщать «старый сервис восстановлен», пока start не подтвердился в рамках backend-контракта.

При нормальном завершении снимки удаляются. После аварийного завершения установщика оставшийся снимок не применяется автоматически; следующая команда сообщает о нём. Нужна ручная диагностика, не скрытая перезапись новой установки.

### 6.3. Uninstall

Maintenance-lock → inspect/preflight и построение безопасного CleanupPlan (если purge) → stop → instance-lock → disable → удалить только свой service file → reload → удалить бинарник → исполнить ранее проверенный CleanupPlan. `Absent` допустим, но захват instance-lock нужен и при отсутствующем unit. При ошибке stop/disable/reload удаление данных не продолжается. Обычный uninstall сохраняет macOS-лог и конфиг; Linux purge явно сообщает об оставшихся journald-логах и постоянных lock-файлах.

## 7. macOS и Linux backends

### 7.1. macOS

Label `dev.darkspire.ssh-port-forwarder`, plist path/bytes (для тех же home/port), RunAtLoad, KeepAlive, ProcessType, ThrottleInterval, stdout/stderr log сохраняются. Порядок launchctl: bootout перед обновлением, bootstrap с существующим bounded retry, kickstart. bootout отсутствующего job допустим только после проверки отсутствия, не игнорировать любые ошибки.

Осознанные общие изменения: запрет root; per-user instance-lock; bind до старта туннелей; ограниченное завершение и безопасная очистка. Установка не chmod-ит общие каталоги. Не переустанавливать живой LaunchAgent и не трогать VNC при выполнении плана без отдельного разрешения пользователя.

### 7.2. Linux preflight и unit

Сначала проверить соединение с user manager и ownership установки. Фактический `Manager.UnitPath` получать через JSON:

```text
busctl --user --json=short get-property org.freedesktop.systemd1 \
  /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager UnitPath
```

Разбирать `type=as`, массив data, не split по пробелам. Родитель service_file должен входить в фактический load path manager **и** быть конфигурационным каталогом текущего systemctl-клиента. Иначе до изменения установки отказать с диагностикой несовпадающего XDG_CONFIG_HOME. Не менять глобальное окружение manager, не включать linger, не создавать неожиданные ссылки в чужом профиле. Принимать custom XDG только когда manager его действительно использует; это явная граница поддержки, а не замалчиваемый риск.

После reload проверять `FragmentPath` через `systemctl --user show --property=FragmentPath --value` (ровно одно строковое значение); он должен указывать на собственный unit. Маски, чужой unit и drop-ins, меняющие Type/NotifyAccess/ExecStart/служебные каталоги, — конфликт, не перезаписывать и не обходить автоматически. Окружение для запуска systemctl сохраняет контекст user bus, поэтому root/sudo не поддерживается.

Схема генерируемого unit (значения в угловых скобках — данные renderer, не literal):

```ini
# Managed by ssh-port-forwarder
[Unit]
Description=SSH Port Forwarder

[Service]
Type=notify
NotifyAccess=main
WorkingDirectory=%h
ExecStart="<installed_binary>" serve --port <port> --config-dir "<config_dir>" --data-dir "<data_dir>" --state-dir "<state_dir>" --ssh-program "<ssh>"
Environment="XDG_CONFIG_HOME=<resolved>"
Environment="XDG_DATA_HOME=<resolved>"
Environment="XDG_STATE_HOME=<resolved>"
EnvironmentFile=-<config_dir>/environment
Restart=on-failure
RestartSec=5
TimeoutStartSec=15
TimeoutStopSec=10
KillMode=mixed
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=default.target
```

Для ExecStart, Environment и EnvironmentFile — отдельное экранирование по правилам systemd, не shell-escaping и не `systemd-escape` для unit names. Покрыть пробелы, `%`, `$`, кавычки, backslash и glob-символы в имени EnvironmentFile; если конкретное значение невозможно безопасно выразить, отказ до публикации. Проверять renderer через настоящий `systemd-analyze verify` на Linux, не только сравнение строк.

Enable: `systemctl --user enable ssh-port-forwarder.service`. Start после stop: `systemctl --user start ssh-port-forwarder.service`; Type=notify ждёт инициализации. Disable и stop разделены, чтобы проверка/блокировка предшествовали удалению. Reload — `systemctl --user daemon-reload`. Идемпотентность определяется LoadState/собственным файлом, а не подавлением ExitStatus.

`notify_ready()` вызывается только после instance-lock, bind и запуска actor-задач; отсутствие подключения отдельных туннелей не блокирует WebUI readiness. При bind/startup/notify-ошибке READY не отправляется и выполняется cleanup. Linux `NOTIFY_SOCKET` поддерживает pathname и abstract UNIX datagram; из окружения дочерних SSH удаляются NOTIFY_SOCKET/WATCHDOG_* во избежание случайной отправки уведомлений чужим процессом. Ручной запуск без NOTIFY_SOCKET — no-op.

### 7.3. SSH и агент

macOS по умолчанию продолжает использовать `/usr/bin/ssh`. Linux: явный CLI override → `SSH_PORT_FORWARDER_SSH` → `/usr/bin/ssh` → `/usr/local/bin/ssh` → поиск в PATH. Явный неработающий override — ошибка, не молчаливый fallback. Проверить regular executable, вернуть абсолютный путь; install сохраняет разрешённый SSH-путь в ExecStart. Не искать относительно текущего каталога через пустые PATH-компоненты.

Системный SSH-конфиг `/etc/ssh/ssh_config`, пользовательский `~/.ssh/config`; sanitized output задаёт AppPaths. Сохраняются Include/glob, фильтрация forwarding-директив, BatchMode, known_hosts и ProxyJump/доверенный ProxyCommand. Не расширять парсер команд и не менять SSH-флаги.

User manager передаёт своё окружение автоматически: **PassEnvironment не используется**. Это не копирует окружение терминала и не гарантирует наличие агента. Необязательный `<config_dir>/environment` — стандартный systemd EnvironmentFile, не shell-скрипт; приложение его не создаёт. README даёт пример абсолютного `SSH_AUTH_SOCK`, объясняет, что `$HOME` внутри значения не раскрывается как в shell, и требует перезапуска сервиса после изменения переменной. Установка не импортирует случайный shell-agent глобально во все user services.

Проверка переменной/существования сокета — только диагностическая, не доказательство работоспособности/разблокировки агента. Отсутствующий/неработающий агент не мешает WebUI; SSH покажет обычную ошибку аутентификации, после настройки пользователь нажимает «Повторить» либо перезапускает сервис. Позднее появление агента само по себе не меняет прежнюю fatal-retry политику.

## 8. Startup, процессы и ограниченный shutdown

Порядок startup: разрешить пути/UID → instance-lock → SSH/sanitized config → загрузить ConfigStore → bind `127.0.0.1` → зарегистрировать обработчики stop-сигналов → start_enabled → READY → HTTP serve. При bind failure счётчик SSH-starts равен нулю. Держать lock до завершения cleanup на любом выходе.

Каждый SSH запускается в собственной Unix process group. Владение группой оформлено RAII: TERM группе, grace 5 s, затем KILL группе при необходимости, bounded reap. `kill_on_drop` прямого Child сохраняется; Drop обёртки при abort также убирает оставшуюся группу. Не посылать сигналы process group приложения/чужим группам. Произвольно daemonizing ProxyCommand, ушедший из группы, не считается управляемым потомком; systemd дополнительно ограничивает процессы cgroup. Тестовый is_alive остаётся в test support.

Один общий budget завершения приложения — 8 s, меньше systemd TimeoutStopSec=10 s. Для тестов budget и grace внедряются. Shutdown — общий путь для SIGTERM, Ctrl-C, ошибки serving и ошибки после старта actors:
1. Синхронно отметить manager closing и разослать stop всем actors через watch-сигнал, **не дожидаясь** HTTP-drain или manager mutex.
2. Новые create/update/toggle/retry/delete отклоняются `503`; уже начатая операция не может породить новый SSH после closing. Actors смотрят stop при старте, ожидании, retry и обработке stderr.
3. Все actors останавливаются одновременно; channel-send, stderr-reader и child-reap не имеют неограниченного await. На stderr cleanup отводится максимум 250 ms, затем abort/reap задачи. Килл/reap после grace укладывается в ещё 1 s.
4. HTTP-drain идёт параллельно, максимум 1 s. После дедлайна прекращается ожидание drain; CLI завершает принадлежащий ему Tokio runtime, который отменяет оставшиеся connection/handler-задачи. Простой drop Axum serve-future сам по себе не считается очисткой его detached connection tasks. Production `serve` — процессный entrypoint, не API для переиспользуемого фонового HTTP-сервера; тест зависших соединений проверяет полное завершение отдельного процесса/владеющего runtime и освобождение listener, а не только возврат library future.
5. К дедлайну 8 s принудительно завершить оставшиеся управляемые tasks/process groups, вернуть ошибку при неполном cleanup. Нельзя возвращаться успешно с живыми SSH. Гарантия — ограниченный программный budget и проверенная очистка обычных/TERM-resistant процессов; не обещаем real-time завершение при зависшем kernel/filesystem.

Watch-stop решает и существующее ожидание mutex: mutation, ожидающая остановки старого actor, получает уже разосланный stop; shutdown не ждёт последовательные grace каждого туннеля. Не расширять JSON-схему для флага closing.

## 9. Безопасность и диагностика

- WebUI только `127.0.0.1`; Host guard, CSRF, CSP, security headers неизменны. Это не новый запрет допустимых адресов `local_bind` туннеля.
- SSH и service tools вызываются через аргументы Command, без shell. Импорт не выполняется/не логируется.
- `serve`, `install`, `uninstall` от root запрещены; проверка effective UID внедряема в тестах, без публичного production bypass.
- Ошибки tools содержат имя/аргументы, ExitStatus, bounded stderr, различают timeout, absent и недоступный bus. Пароли/приватные ключи не логируются.
- Ошибка lock указывает permanent control path и действие пользователя; root/path/conflict ошибки возникают до разрушительных действий.
- Linux install выводит `journalctl --user -u ssh-port-forwarder.service -f`; purge объясняет исключения очистки.
- При error recovery перечисляет выполненные/невыполненные шаги; не скрывает вторичную ошибку за исходной.

## 10. Тестирование и приёмка

Unit/integration проверки, обязательные до merge:
- macOS golden plist/пути; обычный uninstall сохраняет конфиг и лог; shared-parent modes остаются прежними.
- Linux pure paths: unset/empty/relative XDG, explicit directories против EnvironmentFile override; reject CR/LF/non-UTF8 unit paths.
- Atomic IO: приватность до публикации, ошибка записи сохраняет старые bytes, parent sync, безопасные temp; cleanup roots с совпадениями/вложенностью и сохранением чужих siblings.
- Межпроцессные locks: разные XDG/runtime/HOME при одном injected account-home; другой порт не помогает; stale-файл, освобождение после аварии, CLOEXEC, maintenance contention.
- Foreground vs uninstall/purge: отказ до удаления, config не воссоздаётся из живого экземпляра; гонка старта во время purge; control inode не заменяется.
- Fake service runner: статусы и командный порядок; preflight конфликт не меняет bytes/не останавливает сервис; каждый fault-point установки/recovery; занятый foreground запрещает небезопасный rollback; stop/bus failure запрещает purge.
- systemd: настоящий UnitPath JSON, mismatch до изменений, FragmentPath/маска/drop-in конфликт; renderer и verify; notify pathname/abstract, без READY при bind failure/lock failure; чужой здоровый HTTP listener не означает успешную установку.
- Manager/runtime: zero SSH starts при занятом bind; closing запрещает все mutations; несколько TERM-resistant детей, удерживаемый потомком stderr, stalled HTTP request, forced serving error — всё под одним budget, без живых групп после выхода.
- Общие HTTP/manager/parser/retry/store тесты сохраняют смысл на macOS/Linux. Launchd-тесты не запускают launchctl; systemd unit-тесты не требуют live user manager.

Реальный Linux smoke-test обязателен до объявления Linux поддерживаемым, на отдельной user-сессии Ubuntu 24.04, без пользовательских ключей/данных:
1. Использовать disposable пользователя, loopback-only test sshd с временными host/client keys, known_hosts и непривилегированным портом; второй loopback HTTP endpoint возвращает фиксированный marker. Настройка внешнего sshd — явная операция оператора, не install приложения.
2. Собрать release, install; проверить enabled/active unit и /healthz. Создать и сохранить включённый `-L` к marker endpoint; получить marker через туннель.
3. Повторить install, сменить порт WebUI; проверить marker и отсутствие старых SSH-процессов. Проверить fail-to-start при чужом listener, нет ложного успеха.
4. Полностью завершить все сессии disposable пользователя (без linger), войти снова; проверить новый MainPID, /healthz и **marker через сохранённый туннель**, а не только процесс ssh.
5. Обычный uninstall: нет SSH и listener, конфиг/backup/environment сохраняются. Ручной serve + purge: отказ и файлы на месте. Остановить serve, purge: только app-roots удалены, control locks/journald остаются, чужие siblings целы.
6. В отдельном совместимом XDG-профиле повторить install/uninstall; mismatched manager-профиль должен отказать до изменения установки.

macOS smoke — отдельно, после разрешения на переустановку живого сервиса: старый конфиг и VNC без изменений, launchd update/restart, UI и обычный uninstall/purge проверяются на disposable профиле, не на рабочей конфигурации.

## 11. GitLab CI

`.gitlab-ci.yml` содержит workflow rules для MR и default branch, без дублирующих branch pipelines:

```yaml
workflow:
  rules:
    - if: '$CI_PIPELINE_SOURCE == "merge_request_event"'
    - if: '$CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH'
    - when: never
stages: [test]
linux:
  stage: test
  image: rust:1.88
  before_script:
    - rustup component add clippy rustfmt
  script:
    - cargo fmt --check
    - cargo clippy --locked --all-targets -- -D warnings
    - cargo test --locked
```

Docker runner нужен для Rust-job. К обычному job добавить необходимый `systemd-analyze verify` renderer-fixtures через установленный в image systemd toolset, без запуска PID 1/user manager; отсутствие инструмента не считается успешной проверкой. Сеть/openssh не нужны unit-тестам. Проверки публичного CLI с root-refusal выполняются в root-контейнере; успешный serve испытывает library runtime с внедрёнными путями/UID, а реальный non-root systemd smoke остаётся внешним.

Maintainer отдельно включает **Settings → Merge requests → Pipelines must succeed** и защиту main от обходного push. Это не настройка YAML; агент не меняет серверные настройки без разрешения. CI-платформа проверяется GitLab CI Lint; факт Linux-job/systemd smoke фиксируется в verification report, не подменяется зелёными macOS-тестами. macOS fmt/clippy/test — локально до появления macOS runner.

## 12. Документация, этапы и закрытие review

README: требования обеих ОС, XDG/служебные аргументы, совместимость manager UnitPath, after-login/linger-оговорка, agent окружение и restart, journald, точная purge-семантика, persistent locks, recovery и диагностика. CLI/Cargo description больше не macOS-only. macOS-пути/команды и VNC workaround сохраняются. Русский язык UI/ошибок сохраняется.

Порядок: безопасные paths/IO → locks → процессный/shutdown слой → runtime readiness → backend adapters → общий install/purge/recovery → GitLab/docs/smoke. Каждый коммит проверяется доступными локальными tests/fmt/clippy; cross-platform приёмка не заменяется компиляцией под host.

| Найденная ошибка review | Решение |
|---|---|
| Разные runtime locks | §4: один permanent per-user control namespace |
| Purge живого foreground / unlink lock | §4–5: exclusive instance, control не удаляется |
| Удаление macOS-лога | §5: только --purge |
| chmod shared parents | §5: separate shared/private IO |
| XDG и load path manager | §3, §7.2: pinned args и явный preflight |
| PassEnvironment/agent guarantee | §7.3: реальная семантика без no-op directive |
| Ложный успех start | §7.2, §8: Type=notify, NotifyAccess=main |
| Неограниченный shutdown | §8: broadcast stop, concurrent cleanup, 8 s |
| Неопределённый purge | §5: CleanupPlan, backups/environment/siblings |
| Неполные CI/smoke | §10–11: real forwarding, MR rules, external merge gate |

Процессный и filesystem Windows-adapter, поддержка network-home flock, daemonized сторонние ProxyCommand, проверка всех Linux-дистрибутивов остаются за границами. Политика ошибок явно fail-closed, а не обещание поддержать любое окружение.
