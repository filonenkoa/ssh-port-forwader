# Tunnel Reliability Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Устранить расхождения между сохранённым пробросом, процессом SSH и состоянием, которое видит пользователь, включая сбои обновления сервиса.

**Architecture:** Менеджер владеет изменениями и задачами SSH; HTTP только передаёт намерение и ожидает результат. Платформенный слой подтверждает слушатель и завершение процесса. Установщик отличает остановку своего сервиса от отсутствующего экземпляра.

**Tech Stack:** Rust 1.88, edition 2024, Tokio, Axum, Askama, nix/libc, OpenSSH, launchd, systemd user, обычный JavaScript.

**Spec:** [Согласованная спецификация](../specs/2026-12-15-tunnel-reliability-design.md), исходный текст `b980e8b`, исходный код для сравнения `8fc526a`. Читать оба документа перед выполнением.

## Global Constraints

- Текущие Rust-зависимости, JSON `version: 1`, пути и plist macOS, Linux systemd user, XDG и journald. Не менять ключи, агент, linger и пользовательский SSH-конфиг.
- Русский WebUI на `127.0.0.1`, Host guard, CSRF, CSP, системные темы, пакетный опрос, опубликованные HTTP-маршруты. Журнал до 200 строк. Импорт одного `-L` без выполнения и создания до сохранения.
- Испытания только на временных данных, с подменными процессами и отдельными портами. Никаких подключений к VNC. Не обновлять рабочий сервис, не публиковать ветку. Нативная приёмка Linux отложена.
- TERM до 5 с, затем KILL и проверка очистки до 1 с, stderr до 250 мс, HTTP drain до 1 с параллельно, общий shutdown 8 с. PID остаётся закреплён до последнего сигнала.
- Работать в существующей изолированной `feat/linux-support`. Номера строк ниже относятся к `8fc526a`. Для каждого дефекта сначала наблюдать ожидаемый RED, затем GREEN той же командой. Ошибка сборки стенда не считается воспроизведением. Перед каждым коммитом проверить `git diff --check`, индексировать только перечисленные файлы с фактическими изменениями.

## Review Focus

1. Старый `Permission denied` и новая попытка без stderr: показать актуальную причину, продолжить автоповтор (задача 2).
2. HTTP оборван после записи, другая запись просит старый порт: ровно одна замена, порт недоступен до очистки (3).
3. Другая вкладка подтверждает удаление до следующего опроса: вернуть `409`, запись цела (4).
4. Порт занят другим PID или SSH вышел во время проверки: никогда не публиковать ложный `Connected` (6).
5. Во время восстановления блокировку держит завершающийся сервис либо ручной `serve`: ограниченное ожидание только для своего сервиса, никаких записей без lock (9).

---

## Карта изменений и порядок

1–3: `platform/process` отвечает за ожидание, `manager` — за попытки и публикацию, новый `manager/mutations` — за операции. 4–5: `web/handlers`, `model`, `views`, шаблоны и `app.js` согласуют команды пользователя. 6–7: новый `platform/listener` и существующий `ssh_config` подтверждают фактический маршрут. 8–10: `store`, `install` и платформенные backend отвечают за восстановление и установку. 11: сравнение с исходной версией. Выполнять по порядку, не смешивать изменения `manager.rs` из нескольких задач.

Перед первой задачей проверить `git status --short --branch`, `cargo build --locked` и `cargo test --locked`. Ориентир macOS: 314 passed, 2 ignored. Сохранить чистую копию `8fc526a` через `git archive` во временном каталоге для задачи 11. Не переключать текущий HEAD.

### Task 1: Завершение процесса без постоянного опроса

**Files:** `src/platform/process.rs:46–110`, `src/platform/process/tests.rs`, `src/platform/service/command.rs:138–191`.

**Interfaces:** сохранить `ManagedChild::wait(&mut self) -> io::Result<ExitStatus>` и `terminate(&mut self, grace: Duration) -> io::Result<()>`.

- [ ] Добавить `idle_wait_does_not_poll_every_tick` со счётчиком проверок конкретного ребёнка в тестовом коде, `wait_after_cancellation_observes_exit` и `coalesced_exits_keep_anchors`. Проверить быстрый выход до ожидания, отмену, несколько детей и чужой SIGCHLD. Без внешних событий за 250 мс не более двух проверок, лидер ещё не собран.
- [ ] RED: `cargo test --locked --lib platform::process::tests` — старый цикл делает десятки проверок.
- [ ] Подписаться на `tokio::signal::unix::SignalKind::child()` перед первым `observe_exit`, перепроверять свой PID через `waitid` с `WNOWAIT` при каждом событии. При недоступной подписке — предупреждение и резервный интервал 1 с. Оставить ограниченную проверку исчезновения группы после KILL и обработку реального кода выхода.
- [ ] GREEN: повторить тесты процесса; `cargo test --locked --lib platform::service::command` — успех, нет зависаний и потерь статуса инструмента.
- [ ] `git commit -m "fix: observe child exits without polling idle SSH processes"`

### Task 2: Попытки, журнал и таймер

**Files:** `src/manager.rs:103–108,238–270,580–890`, `src/ssh.rs:68–91`, `src/views.rs:139–172,340–365,519–530`, `src/web/handlers.rs:140–160`, `tests/manager.rs`, `tests/http.rs`.

**Interfaces:** `RuntimeSnapshot` хранит `VecDeque<String>` и число строк текущей попытки; наружу `TunnelView.stderr_tail: Vec<String>` в хронологическом порядке. `inspect_log` передаёт `&VecDeque<String>`; хешировать логический порядок, копировать только для изменившегося ответа.

- [ ] Добавить `old_fatal_does_not_poison_retry`, `silent_exit_has_own_reason`, `retry_deadline_overlaps_cleanup`, `dashboard_and_log_agree_after_rollover`. Проверить 201 строку, сохранение истории, сброс ручного повтора, 80 символов с многоточием, `304` и сдвиг полного буфера.
- [ ] RED: `cargo test --locked --test manager --test http` — старая fatal блокирует повтор, сроки складываются, панель показывает первую строку вместо актуальной.
- [ ] В начале попытки сбросить только её счётчик и причину. При выходе сразу снять `Connected`, запомнить `Instant`, дочитать stderr, классифицировать только новые строки, использовать последнюю непустую строку либо «SSH-процесс завершился». Оба представления получают одну причину.
- [ ] Считать дедлайн от выхода по `RetryPolicy` (5/10/20/40/60 с). Ждать только остаток после очистки. Ручной retry во время очистки не теряется и не порождает двойной запуск. Сброс после подтверждения слушателя добавить в задаче 6.
- [ ] GREEN: повторить тесты интеграции и `cargo test --locked --lib views::` — вся история доступна, отложенная попытка не обходит очистку.
- [ ] `git commit -m "fix: scope SSH diagnostics and backoff to the current attempt"`

### Task 3: Сохранение, независимое от HTTP

**Files:** создать `src/manager/mutations.rs`; изменить `src/manager.rs:134–194,293–529`, `src/model.rs:8–24`, `src/views.rs:175–179,217,248`, `src/store.rs:94–106`, `src/platform/fs.rs:46–64`, `src/web/runtime.rs:113–158`, `src/web/handlers.rs:243–418`, `tests/manager.rs`, `tests/runtime.rs`.

**Interfaces:** сохранить публичные вызовы через `Arc<TunnelManager>`. Внутри `async fn change(self: &Arc<Self>, id: Uuid, expected: Option<String>, action: Change) -> Result<(), ManagerError>`; `Change::{Create(TunnelInput), Update(TunnelInput), SetEnabled(bool), Retry, Delete}`. `ManagerError::{Stale, Apply(String)}`; `None` только для создания и внутренних вызовов. `Tunnel::config_tag(&self) -> String` в `src/model.rs` использует тот же хеш, что `src/views.rs:175–179,217,248`.

- [ ] Добавить `disconnect_after_commit_finishes_update` через настоящий локальный HTTP: дождаться нового JSON, разорвать TCP, проверить единственный новый PID. `slow_stop_does_not_block_other_rows`, `old_port_reserved_until_reaped`, `concurrent_edits_keep_both_rows`, `rename_keeps_pid_and_history`, `no_op_keeps_config_inode`, `failed_publish_preserves_actor` проверяют операции и диск.
- [ ] RED: `cargo test --locked --test manager --test runtime` — разрыв оставляет `enabled=true` без процесса, чтение соседней строки ждёт остановку, переименование меняет PID.
- [ ] Регистрировать принятую работу до первого отменяемого ожидания, возвращать результат через `oneshot`. Сериализовать операции одного UUID. Отдельная очередь записи конфигурации: проверить версию и резервы, сформировать снимок, выполнить синхронное сохранение вне общей блокировки, опубликовать результат в памяти до следующей записи. `create` возвращает заранее выделенный UUID.
- [ ] Различить отказ до `persist` и ошибку синхронизации каталога после него. В первом случае снять новые резервы; во втором сверить опубликованные байты, отразить реальное состояние и сообщить об ошибке надёжности записи. Не утверждать, что опубликованные настройки не сохранены.
- [ ] Для идентичного ввода пропустить запись, для переименования сохранить задачу. Для замены отделить активную задачу от нового снимка, удерживать старый порт до подтверждения очистки, ожидать вне общей блокировки. Сбой применения виден в строке или логе после удаления. Не разрешать retry запустить дубликат.
- [ ] Включить операции и выведенные из списка задачи в общий shutdown, сигнализировать closing прежде очередей, исключить поздний spawn. Дополнить тестами `shutdown_during_commit_never_respawns` и `uncertain_cleanup_keeps_port_reserved`; проверить также отмену delete/disable.
- [ ] GREEN: повторить интеграционные тесты, `cargo test --locked --lib web::runtime` — нет потерянных обновлений, утечек и превышения общего бюджета.
- [ ] `git commit -m "fix: let the manager finish accepted mutations outside the dashboard lock"`

### Task 4: Версионные формы и явное переключение

**Files:** `src/model.rs:26–75`, `src/web/handlers.rs:37–49,227–418`, `src/views.rs:98–117`, `templates/form.html:33–38`, `templates/_tunnel_rows.html:44–65`, `tests/http.rs`; обновить HTTP-запрос задачи 3 в `tests/runtime.rs`.

**Interfaces:** `version` из `Tunnel::config_tag()`, при переключении `enabled=0|1`. Обработчики передают `Some(version)` в `change` из задачи 3. Не добавлять поля в `Tunnel` или JSON.

- [ ] Добавить `stale_edit_keeps_draft`, `stale_delete_and_retry_rejected`, `two_disable_requests_never_enable`, `missing_mutation_intent_is_rejected`. Получать версии из HTML. Проверить повтор старой формы до обновления панели, изменение журнала без изменения версии, отсутствующее поле и неверный CSRF.
- [ ] RED: `cargo test --locked --test http` — устаревшие запросы изменяют состояние.
- [ ] Передавать скрытые поля, проверять CSRF и closing до бизнес-валидации. Не инвертировать состояние на сервере. Отсутствие намерения — `422`, устаревшая запись — `409` со ссылкой и черновиком со старой версией, удалённая запись — явное сообщение. Различать конфликт порта и ошибку применения.
- [ ] GREEN: `cargo test --locked --test http --test runtime` — переходы, `403`, `409`, `422`, `503` и прежние правила Host/CSP проходят.
- [ ] `git commit -m "fix: reject stale tunnel forms and require explicit switch intent"`

### Task 5: Черновик импорта и доступность журнала

**Files:** `src/ssh_command.rs:124–151,278–330,433–439`, `src/web/handlers.rs:43–49,173–225`, `templates/_import.html`, `templates/form.html`, `templates/dashboard.html:40–47`, `assets/app.js:173–217,336–344,463–525`, `assets/app.css`, `tests/http.rs`. Создать `tests/browser/reliability.cjs` для стенда Chromium, без зависимости runtime от Node.js.

**Interfaces:** отдельная отправка импорта с полями черновика `draft_*`, `command`, `csrf`. Сообщение `[data-log-warning]` вне заменяемого `[data-log-body]`. Браузерный сценарий экспортирует `async ({page, url}) => …` для изолированного стенда.

- [ ] Добавить `import_error_preserves_draft`, `explicit_empty_bind_rejected`, `long_import_name_can_be_saved`, `import_ipv6_round_trip`. Проверить 4096/4097 символов, отсутствие записи до сохранения, длинное имя с портом. В браузере проверить две вкладки, отмену удаления, ошибочный импорт и последовательность журнала `200 → 503 → 304`.
- [ ] RED: `cargo test --locked --test http` и сценарий Chromium на исходной версии — теряются поля и не видно ошибки уже открытого журнала.
- [ ] Передать текущие поля при нажатии «Разобрать», вернуть их при ошибке, не сохранять команду на диске. Явно пустой bind отклонять; пропущенный — `127.0.0.1`. Ограничить предложенное имя 80 символами, сохранив порт. В подсказках `-J`/`-o` указать перезапуск сервиса.
- [ ] Показывать устаревание открытого журнала без потери текста и прокрутки. Снимать предупреждение после `200`/`304`, игнорировать отменённый ответ. Сохранить паузу, ETag и отмену при скрытии.
- [ ] GREEN: повторить HTTP и Chromium, `cargo test --locked --lib ssh_command::` — нет побочных сохранений, JS-ошибок и повторного запуска после конфликта.
- [ ] `git commit -m "fix: preserve import drafts and signal stale SSH logs"`

### Task 6: Проверяемая готовность слушателя

**Files:** создать `src/platform/listener.rs`, `src/platform/listener/linux.rs`, `src/platform/listener/macos.rs`, `tests/support/listener.rs`; изменить `src/platform/mod.rs`, `src/platform/process.rs:26–45`, `src/manager.rs:22–84,645–660,836–862`, `src/manager/mutations.rs`, `src/web/handlers.rs:373–395`, `src/views.rs`, `templates/_tunnel_rows.html`, `assets/app.js:317–334`, `assets/app.css`, `tests/manager.rs`, `tests/http.rs`.

**Interfaces:** `ManagedChild::pid(&self) -> Option<u32>`, в `platform::listener` — `pub(crate) async fn owns(pid: u32, bind: &str, port: u16) -> io::Result<bool>`, `TunnelState::Unconfirmed`, `ActorCommand::Recheck`. Для явной повторной проверки использовать версионный retry с `recheck=1` и `Change::Recheck` через `src/manager/mutations.rs` и `src/web/handlers.rs`; обычный retry остаётся перезапуском.

- [ ] Заменить `sleep` в положительных проверках на настоящий дочерний слушатель временного порта. `sleep_never_connects`, `other_pid_is_not_ready`, `exit_during_probe_wins`, `recheck_keeps_pid`, `confirmed_connection_resets_backoff` проверяют результат и ноль входящих подключений. Покрыть IPv4/IPv6, wildcard, `localhost`, неверный порт и отказ чтения метаданных.
- [ ] RED: `cargo test --locked --test manager --test http` — живой `sleep` получает `Connected`.
- [ ] Linux: сопоставить inode `/proc/<pid>/fd` с LISTEN в `net/tcp{,6}` того же процесса, отдельно тестировать парсер на macOS. macOS: использовать штатный `/usr/sbin/lsof` с аргументами `-nP -a -p <pid> -iTCP:<port> -sTCP:LISTEN -Fpn` через ограниченный асинхронный запуск без shell. Проверять PID и адрес целиком; ограничить длительность и объём вывода, прервать и собрать помощника при отмене. Ошибка наблюдения не означает успех.
- [ ] В фазе запуска проверять с нарастающим интервалом до 1 с и общим пределом 30 с. Приоритет у выхода, closing и смены процесса. Проверять принадлежность результату текущей попытки; не опрашивать после подтверждения или истечения срока. Сбрасывать backoff только после подтверждения.
- [ ] Отобразить «Готовность не подтверждена» с причиной в группе «В процессе», убрать ссылку HTTP, добавить «Проверить снова» без смены PID. Согласовать SSR, JSON, фильтры, счётчики и JS. Не задерживать `READY=1` панели.
- [ ] GREEN: повторить интеграционные тесты, `cargo test --locked --lib` и `cargo test --locked --test runtime`. Проверить реальный локальный слушатель на macOS без передачи данных.
- [ ] `git commit -m "fix: confirm listener ownership before reporting a connected tunnel"`

### Task 7: Область действия OpenSSH Include

**Files:** `src/ssh_config.rs:27–201,312–620`, `src/ssh.rs:17–66`, `src/model.rs:91–108,317–345`, `src/web/runtime.rs:73–92`, `src/web/mod.rs:26–32`, `src/web/handlers.rs`, `tests/http.rs`, `tests/runtime.rs`, `.gitlab-ci.yml`.

**Interfaces:** сохранить `prepare_config(&AppPaths, &Path, &Path) -> Result<PathBuf, SshConfigError>`; `TunnelInput::from_form_at(form: &TunnelForm, home: &Path) -> Result<Self, ValidationErrors>` получает `AppState.home` из `RuntimeOptions.paths.home`.

- [ ] Добавить `include_restores_parent_scope` с `ssh -G -F` на синтетических файлах (`Port 2222` до и после фильтрации для другого алиаса), `failed_include_publish_keeps_previous_tree`, `ssh_stays_in_foreground`, `identity_uses_account_home`. В CI обеспечить `openssh-client`. Никаких подключений или чтения пользовательского профиля.
- [ ] RED: `cargo test --locked --lib ssh_config::` — порт становится 22. Проверить расхождение параметров SSH и home отдельными тестами.
- [ ] Создать приватное поколение очищенных файлов рядом с основным, заменить Include на упорядоченные ссылки на копии. Экранировать пути для OpenSSH, сохранить относительную базу, glob, циклы, лимит 16, фильтрацию всех четырёх директив. Публиковать основной файл последним; после успеха под instance-lock удалять только подтверждённые устаревшие поколения. Обновить прежние тесты плоского текста на проверку эффективных значений и режимов `0700/0600`.
- [ ] Для дочернего SSH задать `ForkAfterAuthentication=no`, `ControlMaster=no`, `ControlPath=none`, `ControlPersist=no` отдельными аргументами. Передавать account home при разборе формы, обновить все конструкторы `AppState` и стенд. Не менять пользовательские файлы.
- [ ] GREEN: `cargo test --locked --lib --test http --test runtime` — `ssh -G` сохраняет область, порядок и значения без посторонних forwarding, перезапуск читает обновлённый конфиг.
- [ ] `git commit -m "fix: preserve OpenSSH include scopes and direct process ownership"`

### Task 8: Точное сообщение о восстановлении JSON

**Files:** `src/store.rs:73–89,108–145,295–338`, `README.md:169`.

**Interfaces:** сохранить `ConfigStore::load() -> Result<LoadedConfig, StoreError>` и rename-only recovery.

- [ ] В `recovers_from_corrupt_json_and_preserves_backup` и `recovers_from_unsupported_version` проверить текст предупреждения, исходные байты, отсутствие `config.json` и его появление только после `save`.
- [ ] RED: `cargo test --locked --lib store::` — предупреждение обещает новый файл.
- [ ] Сообщать «Загружена пустая конфигурация. Новый файл появится после сохранения», путь резервной копии и реальную причину. Согласовать README.
- [ ] GREEN: повторить тесты хранилища; резервная копия цела.
- [ ] `git commit -m "fix: describe deferred config creation after recovery"`

### Task 9: Завершение сервиса перед получением lock

**Files:** `src/install.rs:217–225,303–326,391–406`, `src/platform/instance.rs:64–69`, `src/platform/service/mod.rs:66–76`, `src/platform/service/macos.rs:178–209`, `src/platform/service/linux.rs:279–304,384–386`, `src/platform/service/linux_tests.rs`, `tests/install.rs`.

**Interfaces:** `ServiceManager::stop(&self, paths: &AppPaths) -> Result<StopOutcome, ServiceError>`, `StopOutcome::{NotRunning, StoppedOwned}`. Одна функция `acquire_after_stop(control: &ControlPaths, outcome: StopOutcome, deadline: Instant) -> Result<InstanceLock, LockError>`; обычный `InstanceLock::acquire` остаётся неблокирующим.

- [ ] Добавить `delayed_release_after_owned_stop` для install, uninstall и recovery с задержкой 150 мс; `busy_foreground_does_not_wait`, `expired_stop_budget_never_publishes` и проверку постоянства inode. Использовать внедряемый короткий бюджет для постоянной занятости.
- [ ] RED: `cargo test --locked --test install` — однократное получение lock завершается ошибкой.
- [ ] Брать результат фактической проверки backend перед stop, не из старого снимка. Отсчитать 8 с до вызова stop; первую попытку делать всегда, повторять только `Busy` после `StoppedOwned`, с интервалом до 50 мс и в пределах остатка. Не ждать при отказе backend, неизвестном владельце и прочих ошибках.
- [ ] Использовать протокол на всех трёх путях под maintenance-lock. Повторно проверить пути, сохранить прежние гарантии отказа и recovery-снимок при неудаче восстановления. Обновить `FakeService` и в `commands_are_argv_only_and_start_waits_for_notify_job` проверять `StopOutcome` отдельно от результата остальных команд `()`.
- [ ] GREEN: `cargo test --locked --test install --test instance` и `cargo test --locked --lib platform::service` — при краткой задержке успех, при постоянной нет замены или удаления.
- [ ] `git commit -m "fix: bound instance lock handoff after managed service stop"`

### Task 10: Linux-профили и воспроизводимые тесты

**Files:** `src/platform/paths.rs:58–119`, `src/platform/service/linux.rs:1–2,25–29,111–137,191–195,249–275`, `src/platform/service/linux_tests.rs`, `src/platform/service/systemd_unit.rs`, `tests/systemd.rs`, `docs/testing/linux-smoke.md:245–275`, `README.md:75–81`.

**Interfaces:** `SystemdService` получает снимок `LinuxEnv` при создании; тестовый конструктор принимает явное окружение. `fn manager_config_home(unit_paths: &[PathBuf]) -> Result<PathBuf, ServiceError>` проверяет структурные признаки конфигурационного каталога systemd.

- [ ] Добавить `data_search_path_is_not_config_home`, `custom_profile_is_unambiguous`, `runtime_enablement_rejected_before_stop`, `normalize_separators_without_collapsing_parent`. Использовать реалистичный полный порядок `UnitPath`, включая пользовательские `systemd/user.control` и `systemd/user`, runtime и data. При несовпадении не должно быть команд изменения.
- [ ] RED: `XDG_CONFIG_HOME="$FIXTURE_DIR/config" cargo test --locked --lib platform::service::linux::tests` с `FIXTURE_DIR` равным абсолютному пути выделенного временного каталога и `(umask 0002; cargo test --locked --lib platform::service::linux::tests)` — воспроизвести ошибки профиля и прав.
- [ ] Сравнивать профиль клиента и фактическую пару путей менеджера, отличая временные каталоги и data. Не полагаться на одно `contains`. Для неоднозначного профиля и `enabled-runtime` — диагностируемый отказ до stop. Нормализовать `//` и `.` одинаково для argv и сравнений; `..` не сворачивать.
- [ ] Задавать тестовым unit `0644` явно, не читать глобальное окружение из фикстур. Исправить комментарий `spawn_blocking`. В smoke после purge сравнивать отсутствие JSON до первого сохранения; указать ограничения профиля и статус нативной проверки.
- [ ] GREEN: повторить обе команды и `cargo test --locked --test systemd` без ignored. Оставить настоящий renderer verify отдельной проверкой Linux.
- [ ] `git commit -m "fix: validate systemd configuration profiles and isolate backend tests"`

### Task 11: Итоговая проверка и нагрузка

**Files:** `README.md:7–20,83–106,146–169,216–258`, `tests/browser/reliability.cjs`, создать `docs/testing/2026-12-16-tunnel-reliability.md`. Стенд и измерительные бинарники вне репозитория.

**Interfaces:** две release-сборки (`8fc526a`, итоговая), один набор временных пробросов и одинаковые подменные слушатели. Для тестов браузера использовать временный `ssh-ux-bench/{fixture.rs,run.cjs,meter.c}` из аудита, адаптировав только инициализацию под отличающиеся типы API.

- [ ] Проверить, что обе версии получили одинаковые 10 маршрутов, состояния и объём журналов. Использовать один Chromium, одинаковый размер окна и прогрев. Проверить production-таймер: мгновенный сетевой сбой даёт следующую попытку примерно через 5 с вместо 10.
- [ ] Запустить `tests/browser/reliability.cjs` на временном стенде; проверить отсутствие ошибок, два окна, импорт, статус, паузу, открытый журнал и возврат из скрытой вкладки. Для непустой/пустой панели интервалы 2/5 с, без открытых журналов один общий запрос, в скрытой вкладке ноль.
- [ ] Чередовать пары AB/BA/AB по 30 с. Записать сырые значения, медианы и диапазоны CPU в мс, RSS в МиБ сервиса и вкладки, число запросов. Повторить сравнение сервиса с закрытой панелью. Исследовать устойчивый рост до заявления об успехе. В отчёте описать воспроизведение без привязки к локальному пути.
- [ ] Обновить пользовательскую документацию о состояниях, смене параметров, конфликтах, повторных попытках, `Include`, импорте и диагностике. Оставить проверяемые HTTP-маршруты совместимыми. Отметить реально выполненные проверки и отдельно недоступные Rust 1.88/Linux, GitLab, `systemd-analyze` и Ubuntu logout/login с данными.
- [ ] `cargo fmt --check` и `cargo clippy --locked --all-targets -- -D warnings` — код 0.
- [ ] `cargo test --locked` — 0 failures, учесть ignored и не считать вложенные процессы дважды. Повторить обе проверки окружения задачи 10 на итоговой версии.
- [ ] `cargo build --locked --release` и `git diff --check` — код 0. Сверить изменения с `8fc526a`, отсутствие пользовательских данных и новых Rust-зависимостей.
- [ ] `git commit -m "docs: record tunnel reliability checks and resource comparison"`; проверить `git status --short --branch` и провести итоговое ревью ветки.
