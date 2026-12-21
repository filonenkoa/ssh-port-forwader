# UI Redesign and SSH Command Import Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the current WebUI with a compact status-first dashboard, live SSH logs, and a strict SSH-command importer that fills the create form.

**Architecture:** Keep the existing Axum/Askama/HTMX stack. Add a pure `ssh_command` parser, extend the manager's stderr buffer, expose small HTMX fragments for status/summary/log, and rewrite the templates, CSS, and vanilla JS around a dense table plus a terminal-style log panel.

**Tech Stack:** Rust 1.88, Axum 0.8, Askama 0.16, HTMX (embedded), vanilla JS, system `/usr/bin/ssh`.

**Spec:** `docs/superpowers/specs/2026-11-05-ui-redesign-design.md`

## Global Constraints

- No new dependencies; no external fonts, CDNs, CSS frameworks, or inline scripts.
- UI language is Russian.
- WebUI remains loopback-only; Host guard, CSRF, and CSP stay unchanged.
- SSH passwords and private keys are never stored.
- Log buffer: exactly 200 stderr lines maximum; history survives automatic reconnects.
- Import: exactly one TCP `-L`; max command length 4096; command is never executed or logged.
- Supported import flags: `-L`, `-p`, `-l`, `-i`, `--`, `-N`, `-f`, `-T`, `-n`, `-v`, `-vv`, `-vvv`.
- Unsupported flags (`-o`, `-J`, `-D`, `-R`, `-W`, `-w`, `-F`, `-4`, `-6`, `-C`, `-A`, `-X`, `-Y`, `-t`, unknown) are errors.
- Light/dark themes follow `prefers-color-scheme`; no manual theme switch.
- `cargo fmt --check` and `cargo test` must pass at every commit.

## Review Focus

- Pasted commands with unsupported flags or multiple `-L` must produce a clear error, never silently drop configuration.
- Quoted paths, IPv6 brackets, 3-part `-L`, and Unix-socket forms must parse or fail predictably.
- Status polling must not close an open log panel, move focus, or reset scroll.
- Stderr must be HTML-escaped and bounded; huge or empty logs must render safely.
- Import must never create a tunnel or execute anything before the user saves the prefilled form.

---

### Task 1: SSH command parser

**Files:**
- Create: `src/ssh_command.rs`
- Modify: `src/lib.rs`
- Test: inline `#[cfg(test)] mod tests` in `src/ssh_command.rs`

**Interfaces:**
- Produces:
  - `pub struct ImportedTunnel { pub name: String, pub ssh_host: String, pub ssh_user: Option<String>, pub ssh_port: Option<u16>, pub identity_file: Option<String>, pub local_bind: String, pub local_port: u16, pub remote_host: String, pub remote_port: u16 }`
  - `pub struct ImportError { message: String }` with `Display` and `std::error::Error`
  - `pub fn parse_ssh_command(input: &str) -> Result<ImportedTunnel, ImportError>`

- [ ] **Step 1: Write failing tests**

Add tests covering:

```rust
#[test]
fn parses_the_reference_command() {
    let parsed = parse_ssh_command(
        "ssh -L 18080:127.0.0.1:18080 demo.user@demo-2",
    ).unwrap();
    assert_eq!(parsed.name, "demo-2:18080");
    assert_eq!(parsed.ssh_host, "demo-2");
    assert_eq!(parsed.ssh_user.as_deref(), Some("demo.user"));
    assert_eq!(parsed.ssh_port, None);
    assert_eq!(parsed.local_bind, "127.0.0.1");
    assert_eq!(parsed.local_port, 18080);
    assert_eq!(parsed.remote_host, "127.0.0.1");
    assert_eq!(parsed.remote_port, 18080);
}
```

Also test: no `ssh` prefix, `-L 8080:localhost:80`, `-L 0.0.0.0:8080:host:80`, IPv6 `-L [::1]:8080:[::1]:80`, attached flags `-L8080:host:80 -p2222 -luser -i~/.ssh/key`, `-- host`, `-N -f -T -n -v`, quotes/backslash, and name `[::1]:8080`.

Error tests: empty command, missing `-L`, two `-L`, missing host, two hosts, unknown flag, `-o`, `-R`, `-D`, Unix socket, port 0/65536, `-l` conflicting with `user@host`, command >4096.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test ssh_command`
Expected: compile failure because `ssh_command` does not exist.

- [ ] **Step 3: Implement tokenizer and parser**

Create `src/ssh_command.rs`; add `pub mod ssh_command;` to `src/lib.rs`.

Implementation requirements:

- tokenizer states: normal, single quote, double quote, escape; unterminated quote is an error; empty quoted token is preserved;
- optional first token `ssh` or a path whose file name is `ssh`;
- exact no-op flags only; unknown flags error;
- `-L/-p/-l/-i` accept both separate and attached values; duplicate use is an error;
- `-L` splitter ignores colons inside `[...]`; 3 parts use `127.0.0.1` as bind; 4 parts use the first part as bind;
- reject empty parts, Unix-socket forms, invalid ports, hosts/users with whitespace/control chars or leading `-`;
- strip surrounding IPv6 brackets before storing;
- error text is Russian and names the offending flag for `-o`, `-R`, `-D`, etc.;
- `-o` error says to move the option to `~/.ssh/config`;
- no `Command`, no shell, no logging.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test ssh_command`
Expected: all parser tests pass.

- [ ] **Step 5: Commit**

```bash
git add src/lib.rs src/ssh_command.rs
git commit -m "feat: parse SSH commands for tunnel import"
```

---

### Task 2: Manager stderr history and single-view lookup

**Files:**
- Modify: `src/manager.rs`
- Test: inline unit test in `src/manager.rs`; integration test in `tests/manager.rs`

**Interfaces:**
- Produces:
  - `pub async fn view(&self, id: Uuid) -> Option<TunnelView>`
  - `fn push_log_line(snapshot: &mut RuntimeSnapshot, line: String)` (private)
- Consumes: existing `TunnelView`, `RuntimeSnapshot`.

- [ ] **Step 1: Write failing tests**

Unit test:

```rust
#[test]
fn keeps_only_the_last_200_log_lines() {
    let mut snapshot = RuntimeSnapshot::default();
    for index in 0..205 {
        push_log_line(&mut snapshot, format!("line {index}"));
    }
    assert_eq!(snapshot.stderr_tail.len(), 200);
    assert_eq!(snapshot.stderr_tail.first().unwrap(), "line 5");
    assert_eq!(snapshot.stderr_tail.last().unwrap(), "line 204");
}
```

Integration test: fake SSH script that writes `attempt N` to stderr, exits 255 on attempts 1 and 2, then sleeps on attempt 3. Wait for `Connected`, then assert `stderr_tail` contains both `attempt 1` and `attempt 2`.

Also assert `manager.view(id)` returns `Some`, and `manager.view(Uuid::new_v4())` returns `None`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test keeps_only_the_last_200_log_lines manager_view`
Expected: compile failure or missing function.

- [ ] **Step 3: Implement**

- change `STDERR_TAIL_LINES` from 20 to 200;
- extract `push_log_line` and use it from `read_stderr`;
- remove `snapshot.stderr_tail.clear()` from the start of `run_tunnel`, but keep clearing `last_error`;
- add `TunnelManager::view`; refactor `list` and `view` through one helper that builds `TunnelView`;
- keep lock scopes small.

- [ ] **Step 4: Run tests**

Run: `cargo test`
Expected: all tests pass.

- [ ] **Step 5: Commit**

```bash
git add src/manager.rs tests/manager.rs
git commit -m "feat: retain SSH log history for diagnostics"
```

---

### Task 3: Status, summary, filter, and log fragments

**Files:**
- Modify: `src/views.rs`
- Modify: `src/web/handlers.rs`
- Modify: `src/web/mod.rs`
- Modify: `templates/dashboard.html`
- Modify: `templates/_tunnel_rows.html`
- Create: `templates/_summary.html`
- Create: `templates/_status.html`
- Create: `templates/_log.html`
- Test: `src/views.rs` unit tests; `tests/http.rs`

**Interfaces:**
- Produces:
  - `pub enum Filter { All, Active, Progress, Error, Disabled }`
  - `impl Filter { pub fn parse(raw: Option<&str>) -> Self; pub fn as_str(&self) -> &'static str; pub fn matches(&self, state: &TunnelState) -> bool; }`
  - `SummaryTemplate { total, connected, progress, errors_count, disabled, filter: String }`
  - `StatusTemplate { row: TunnelRow }`
  - `LogTemplate { name: String, last_error: String, lines: Vec<String>, line_count: usize }`
  - `TunnelRow` gains `local_url`, `ssh_label`, `short_error`, `is_active`, `is_problem`, `log_line_count`, `stderr_lines`.
  - `DashboardTemplate::new(csrf, all_views, filter, filtered_views, startup_warning, notice, error)`
- Consumes: `TunnelManager::list`, `TunnelManager::view`.

- [ ] **Step 1: Write failing view tests**

Tests:

```rust
#[test]
fn unknown_filter_falls_back_to_all() {
    assert_eq!(Filter::parse(Some("bogus")), Filter::All);
    assert_eq!(Filter::parse(None), Filter::All);
}

#[test]
fn filters_match_expected_states() {
    assert!(Filter::Active.matches(&TunnelState::Connected));
    assert!(Filter::Progress.matches(&TunnelState::Starting));
    assert!(Filter::Progress.matches(&TunnelState::Retrying { attempt: 2, retry_at: Instant::now() }));
    assert!(Filter::Error.matches(&TunnelState::Error));
    assert!(Filter::Disabled.matches(&TunnelState::Disabled));
}

#[test]
fn builds_local_url_for_loopback_and_wildcard_binds() {
    assert_eq!(local_url("127.0.0.1", 5901), "http://127.0.0.1:5901");
    assert_eq!(local_url("::1", 5901), "http://[::1]:5901");
    assert_eq!(local_url("0.0.0.0", 5901), "http://127.0.0.1:5901");
}
```

Also test first-line `short_error` truncation and `ssh_label` formatting.

- [ ] **Step 2: Write failing HTTP tests**

- `GET /?filter=disabled` hides a connected tunnel and shows a disabled one.
- `GET /?filter=bogus` returns `200` and both tunnels.
- `GET /partials/summary` returns counts that sum to total.
- `GET /partials/tunnels/{id}/status` returns `Подключён` after connection and `404` for unknown id.
- `GET /partials/tunnels/{id}/log` returns empty-state text before stderr; a chattier fake SSH script test asserts the emitted line appears.
- Dashboard response contains `filter=active`, `status-{id}`, and `log-{id}` hooks.

- [ ] **Step 3: Run tests to verify failure**

Run: `cargo test`
Expected: new tests fail; old `/partials/tunnels` test fails.

- [ ] **Step 4: Implement views and templates**

- Add `Filter`, counts, `SummaryTemplate`, `StatusTemplate`, `LogTemplate`.
- `DashboardTemplate` takes all views for counts and filtered views for rows.
- `TunnelRow` computes display fields; escape handled by Askama.
- `_summary.html`: five links with counts and active class; `progress` count = starting + retrying.
- `_status.html`: status dot/label/detail plus short error; no CSRF.
- `_log.html`: last-error alert and `<pre>` lines, or empty-state text.
- `_tunnel_rows.html`: dense table, status cell with `hx-get="/partials/tunnels/{{ row.id }}/status"` and `hx-trigger="every 2s"`, details row with `id="log-{{ row.id }}"` and `data-log-url`.
- Keep existing action forms and CSRF.

- [ ] **Step 5: Implement handlers and routes**

- `dashboard`: parse `filter`, fetch all views, filter rows, render.
- `summary`: render counts with active filter.
- `status` and `log`: `manager.view(id)` or `404`.
- Remove `tunnel_rows` handler and `/partials/tunnels` route.
- Add `/partials/summary`, `/partials/tunnels/{id}/status`, `/partials/tunnels/{id}/log`.

- [ ] **Step 6: Run tests**

Run: `cargo test`
Expected: all tests pass.

- [ ] **Step 7: Commit**

```bash
git add src/views.rs src/web/handlers.rs src/web/mod.rs templates tests/http.rs
git commit -m "feat: add focused status, summary, filter, and log fragments"
```

---

### Task 4: SSH command import handler and form panel

**Files:**
- Modify: `src/views.rs`
- Modify: `src/web/handlers.rs`
- Modify: `src/web/mod.rs`
- Modify: `templates/form.html`
- Create: `templates/_import.html`
- Test: `tests/http.rs`

**Interfaces:**
- Consumes: `parse_ssh_command`, `ImportedTunnel`, `FormTemplate`.
- Produces:
  - `FormTemplate` fields `import_error`, `import_notice`, `import_command`, `show_import`
  - `ImportForm { csrf: String, command: String }`
  - `POST /tunnels/import`

- [ ] **Step 1: Write failing HTTP tests**

```rust
#[tokio::test]
async fn imports_ssh_command_into_create_form() {
    let (_dir, store, manager, router) = setup().await;
    let response = send(
        &router,
        "POST",
        "/tunnels/import",
        "127.0.0.1:8787",
        Some(body(&[
            ("csrf", CSRF),
            ("command", "ssh -L 18080:127.0.0.1:18080 demo.user@demo-2"),
        ])),
    ).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = text(response).await;
    for expected in ["demo-2", "demo.user", "18080", "Команда разобрана"] {
        assert!(html.contains(expected));
    }
    assert!(store.load().unwrap().config.tunnels.is_empty());
    manager.shutdown().await;
}
```

Also test:

- invalid command with two `-L` returns `422`, preserves the command, shows an error, creates nothing;
- missing CSRF returns `403`;
- command >4096 returns `422`;
- import route is not reachable with GET (405).

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test imports_ssh_command`
Expected: `404` or compile failure.

- [ ] **Step 3: Implement FormTemplate import fields**

- Add `show_import`, `import_error`, `import_notice`, `import_command`.
- `FormTemplate::new` keeps working for edit/create/error paths with defaults.
- Add `FormTemplate::with_import(...)` or a builder used by the import handler.
- `_import.html`: separate POST form to `/tunnels/import`, CSRF hidden field, textarea `name="command"` with `maxlength="4096"`, example placeholder, error/notice banners, button «Разобрать».
- Include `_import.html` in `form.html` only when `show_import`.

- [ ] **Step 4: Implement handler**

- `ImportForm` via `Form`.
- CSRF check first.
- reject `command.chars().count() > 4096` with `422`;
- call `parse_ssh_command`;
- on success build `TunnelForm` with parsed fields, `enabled = Some("1")`, csrf; render form with notice;
- on error render blank form with `import_error` and `import_command`, `422`;
- never call `manager.create` or log the command.
- add `POST /tunnels/import` route before `POST /tunnels/{id}`.

- [ ] **Step 5: Run tests**

Run: `cargo test`
Expected: all tests pass.

- [ ] **Step 6: Commit**

```bash
git add src/views.rs src/web/handlers.rs src/web/mod.rs templates tests/http.rs
git commit -m "feat: import tunnel settings from SSH commands"
```

---

### Task 5: Visual redesign, form preview, and client behavior

**Files:**
- Rewrite: `templates/base.html`, `templates/dashboard.html`, `templates/_tunnel_rows.html`, `templates/form.html`
- Update: `templates/_summary.html`, `templates/_status.html`, `templates/_log.html`, `templates/_import.html`
- Rewrite: `assets/app.css`, `assets/app.js`
- Test: `tests/http.rs`

**Interfaces:**
- Consumes: Task 3/4 template fields.
- Produces: DOM hooks used by JS — `data-copy`, `data-confirm`, `data-log-url`, `data-pause-log`, `data-preview-*`, `data-submit-label`.

- [ ] **Step 1: Add failing HTML regression tests**

Assert dashboard HTML contains:

- `class="topbar"`, `class="summary"`, `class="filters"`, `class="tunnel-table"`;
- buttons «Новый проброс», «Из команды»;
- five filter labels;
- `aria-label="Скопировать локальный адрес"`;
- «Журнал SSH»;
- skip link «К содержимому»;
- dialog element.

Assert form HTML contains:

- `class="form-layout"`, `class="form-preview"`, `data-preview-local`, `data-preview-ssh`, `data-preview-remote`;
- «Вставить SSH-команду»;
- `maxlength="4096"`;
- two fieldsets with legends «SSH-подключение» и «Локальный проброс».

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test dashboard_html_has_redesign_hooks form_html_has_preview_hooks`
Expected: fail on missing hooks.

- [ ] **Step 3: Rewrite base and dashboard templates**

- skip link, sticky topbar, global status, primary/secondary actions;
- flash banners with dismiss buttons;
- summary include;
- panel with table and empty state;
- confirm dialog at end of `body`;
- footer service note.

- [ ] **Step 4: Rewrite row and log templates**

- dense table with `caption`;
- five columns and `scope="col"`;
- copy/open buttons;
- toggle switch and action menu;
- status cell with HTMX polling;
- `<details>` log with summary, live indicator, count, pause/copy buttons, log body;
- `data-confirm` on delete form.

- [ ] **Step 5: Rewrite form and import templates**

- import panel at top for create only;
- two fieldsets;
- preview aside with data hooks;
- inline errors with `aria-invalid`/`aria-describedby`;
- switch for enabled;
- submit/cancel actions.

- [ ] **Step 6: Rewrite CSS**

Implement the spec's visual system:

- CSS variables for light/dark;
- 14 px base, mono for addresses, tabular numbers;
- compact 44 px rows, 8–10 px radii, subtle borders;
- sticky topbar; filter chips; status dots; problem row via `:has(.status.error)` / `:has(.status.retrying)`;
- terminal log panel dark in both themes;
- responsive table-to-card layout under 860 px;
- visible focus, reduced motion, dialog styling.

- [ ] **Step 7: Rewrite JS**

Vanilla JS only:

- copy via `navigator.clipboard` with fallback and «Скопировано» feedback;
- one `<dialog>` confirmation for `data-confirm` forms, with cancel/confirm;
- dismiss banners; auto-hide success after 6s;
- start/stop log polling on `<details>` toggle using `htmx.ajax` + 2s interval;
- pause/resume log polling; autoscroll only when near bottom;
- form preview updates local URL, SSH target, remote target;
- focus import panel on `#import`;
- disable submit button with «Сохраняем…»;
- focus first `[aria-invalid="true"]`;
- update «обновлено N с назад».

- [ ] **Step 8: Run tests and manual smoke**

Run: `cargo test`, `cargo fmt --check`.
Expected: all tests pass.

Manual: run `cargo run -- serve --port 8788`, open `http://127.0.0.1:8788`, check:
- desktop and 390 px width;
- light and dark theme;
- filters;
- log open/close, pause, copy, autoscroll;
- import example and errors;
- form preview;
- delete dialog.

- [ ] **Step 9: Commit**

```bash
git add templates assets tests/http.rs
git commit -m "feat: redesign WebUI as a compact engineering console"
```

---

### Task 6: Full verification and install

**Files:**
- Modify only if verification finds issues.

- [ ] **Step 1: Run full checks**

Run:

```bash
cargo fmt --check
cargo test
cargo clippy -- -D warnings
```

Expected: clean.

- [ ] **Step 2: Build release and reinstall LaunchAgent**

Run:

```bash
cargo build --release
./target/release/ssh-port-forwarder install
```

Expected: service installed and restarted on `127.0.0.1:8787`.

- [ ] **Step 3: Verify live service**

Run:

```bash
curl -s http://127.0.0.1:8787/healthz
curl -s http://127.0.0.1:8787/ | head
```

Expected: `ok`; HTML contains new dashboard hooks and existing tunnel names.

- [ ] **Step 4: Verify import in the live UI**

Open `http://127.0.0.1:8787/tunnels/new#import`, paste the reference command, click «Разобрать», verify all fields, then cancel without saving unless the user wants a new tunnel.

- [ ] **Step 5: Final commit if any verification fixes were needed**

```bash
git add -A
git commit -m "fix: polish UI after end-to-end verification"
```

---

## Self-Review

- Spec coverage: parser, log buffer, fragments, filters, import, form preview, CSS/JS, accessibility, tests, and install are mapped to Tasks 1–6.
- Type consistency: `TunnelRow`, `Filter`, `SummaryTemplate`, `StatusTemplate`, `LogTemplate`, `FormTemplate` fields are defined before use; `manager.view` is defined in Task 2 and consumed in Task 3.
- Review Focus: unsupported flags, IPv6/quotes/sockets, polling stability, escaped bounded logs, and no-create/no-execute import each have explicit tests.
- No new dependencies; no inline scripts; loopback/CSRF/CSP constraints preserved.
