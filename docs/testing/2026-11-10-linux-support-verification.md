# Linux support verification — 2026-11-10

## Outcome and scope

**Implementation/CI/operator documentation added; Linux native acceptance is NOT obtained. Do not declare verified Linux support or merge on the strength of this record alone.** No GitLab request, push, merge, deployment, live LaunchAgent reinstall, VNC probe, account/SSH/linger change, tool installation, Docker startup or image pull was performed.

Original Task 9 scope: `.gitlab-ci.yml`, `README.md`, [native operator procedure](linux-smoke.md), this record, checked against the task brief/global constraints and [design §§1, 7, 9–12](../superpowers/specs/2026-11-09-linux-support-design.md). Task base: `5d361ff`, branch `feat/linux-support`. The original Task 9 evidence below is historical. The **final source-fix verification** section supersedes its test counts and CLI-boundary description; Cargo.lock is unchanged.

## Local environment (observed)

| Probe | Exit | Observed output |
| --- | --- | --- |
| `sw_vers` | 0 | macOS 26.6.1, build 25G76 |
| `rustc --version --verbose` | 0 | `rustc 1.99.1 (58cf8f9c3 2026-10-13) (Homebrew)`, host `aarch64-apple-darwin`, LLVM 23.1.3 |
| `cargo --version` | 0 | `cargo 1.99.1 (5f94df478 2026-08-27) (Homebrew)` |
| Python `shutil.which` for tools | 0 | `rustup`, `systemd-analyze`, `systemctl`, `busctl`: absent; cargo/rustc under `/opt/homebrew/bin`; Docker `/usr/local/bin/docker` |
| `docker version` | 1 | Client 29.4.1, context `desktop-linux`, darwin/arm64; daemon connection failed |
| `docker info` | 1 | Same unavailable Desktop socket; no usable Server information |

Both Docker probes reported (home path abbreviated): `failed to connect to the docker API at unix://$HOME/.docker/run/docker.sock` with `connect: no such file or directory`. Docker client availability is **not** a Linux execution environment. No rustup is installed, so Rust 1.88 was not locally tested. Native Linux OS/systemd versions: **NOT OBSERVED**. No Linux host credentials, GitLab API access or runner access were provided; private GitLab was not contacted.

## Original Task 9 local gates (historical)

All four host gates were executed in this task, not inferred from an earlier report. Each returned exit **0**:

```text
$ cargo fmt --check
(no output)
$ cargo clippy --locked --all-targets -- -D warnings
Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.19s
$ cargo test --locked
304 passed; 0 failed; 2 top-level ignored (details below)
$ cargo build --locked --release
Finished `release` profile [optimized] target(s) in 11.01s
```

The test total is the sum of top-level suite summaries, **not** a claim of Linux execution:

| Host suite | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: |
| Library (including platform pure/fake backend tests) | 198 | 0 | 0 |
| HTTP | 27 | 0 | 0 |
| Install/recovery | 36 | 0 | 0 |
| Instance | 12 | 0 | 1 |
| Manager | 20 | 0 | 0 |
| Runtime | 5 | 0 | 0 |
| Systemd renderer | 6 | 0 | 1 |
| Main/doc-tests | 0 | 0 | 0 |

`lock_child` is an ignored helper invoked by synthetic-account-home subprocess tests. `verify_rendered_units` is ignored by ordinary `cargo test`; the native `systemd-analyze` check **did not run** here. Runtime emits a nested subprocess summary (1 passed, 4 filtered); it is already covered by the parent runtime suite and is not counted twice.

Local CI/doc checks also returned exit **0**:

- `git diff --check`: no output.
- `python3` with **PyYAML 6.0.3**, `yaml.safe_load` of `.gitlab-ci.yml`: syntax and local structure assertions passed. Exact workflow rules, `rust:1.88`, before_script systemd installation, four required script commands, and absence of `allow_failure` checked. **This is not GitLab CI Lint or runner acceptance.**
- Python compared the entire original VNC workaround line with `git show 5d361ff:README.md`: byte-for-byte match. Existing macOS launchctl restart/print and log commands remain present. No source/plist changes in Task 9.
- Local Markdown checks: 8 file links resolve; 31 shell blocks passed `sh -n`/`bash -n`; 3 embedded Python snippets passed compile-only checks. No operator commands were executed. Original macOS path-table lines also match exactly (see handoff report for command/output).

Full local gate stdout/stderr is retained in the task's ignored workspace `task-9-logs/{fmt,clippy,test,release}.log`; the summary above is committed so acceptance does not depend on that workspace surviving.

## Final source-fix verification — 2026-11-10

Base: `5a6e732`; fixes address whole-branch findings C1/I1. Fresh environment probes: macOS **26.6.1 (25G76)**, `aarch64-apple-darwin`; `rustc 1.99.1 (58cf8f9c3 2026-10-13) (Homebrew)`, LLVM 23.1.3; `cargo 1.99.1 (5f94df478 2026-08-27) (Homebrew)`. No Docker, service tools, private CI or external acceptance probes were run in this fix wave.

- **C1:** `main` and administrative dispatch are synchronous. Only the serve branch constructs the CLI Tokio runtime; each real tool command still uses its own bounded supervision runtime outside any entered Tokio context. The runner still rejects direct async misuse and no longer recommends `spawn_blocking` (which retains the entered handle). Production dispatch is exercised with a temporary executable and **RealCommandRunner**, replacing only the administrative body, not its scheduling. Both install and uninstall/purge dispatch preserve stdout, exit 0, real exit 23 and SIGTERM status. No launchctl/systemctl invocation.
- **I1:** Under the instance guard, runtime validates ownership/type of all own config/data/state roots and safely resolves ancestry before any JSON read/recovery or sanitized write. Shared-parent aliases and absent app roots remain valid; only the sanitized application's private parent is prepared. Linux-layout regressions exercise distinct config/state roots, valid enabled JSON behind a symlinked config app root, and symlink/non-directory config/data/state roots. Rejections assert error/path, zero SSH, no READY datagram, no sanitized write, unchanged JSON and lock release. The positive shared-alias case preserves parent mode 0750, state mode 0700, enabled JSON and local fixture process cleanup.

RED was observed before fixes: all **3** production-dispatch tests failed with `CommandRunner must be called outside an async runtime (use spawn_blocking)`; the direct-async hint assertion also failed. Initial Linux-layout tests reported **2 failed / 2 passed**: the symlink config root was accepted, and the non-directory config root allowed sanitized state to be written before failure. The initial foreign-owner fixture returned early on this non-root host; the allowed shared-alias case passed. Ownership coverage was then strengthened with a read-only foreign data-root case: temporarily removing only the new root validation produced **1 failed**, `unsafe root / accepted`; restoring validation made it pass. That case reads only `/` metadata, never its contents or permissions for writing; all config/state/control/SSH fixture paths remain temporary. Focused GREEN: dispatch **3 passed**, direct-async rejection **1 passed**, Linux-layout **4 passed** (root-only chowned config/state cases still unexecuted).

Fresh full host gates on the final Rust sources, all exit **0**:

```text
$ cargo fmt --check
(no output)
$ cargo clippy --locked --all-targets -- -D warnings
Finished `dev` profile [unoptimized + debuginfo] target(s) in 3.35s
$ cargo test --locked
311 passed; 0 failed; 2 top-level ignored
$ cargo build --locked --release
Finished `release` profile [optimized] target(s) in 3.50s
$ git diff --check
(no output)
```

| Host suite | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: |
| Library | 198 | 0 | 0 |
| Main / production dispatch | 3 | 0 | 0 |
| HTTP | 27 | 0 | 0 |
| Install/recovery | 36 | 0 | 0 |
| Instance | 12 | 0 | 1 |
| Manager | 20 | 0 | 0 |
| Runtime | 9 | 0 | 0 |
| Systemd renderer | 6 | 0 | 1 |
| Doc-tests | 0 | 0 | 0 |

Counts are Cargo's top-level summaries, not 311 independently executed platform acceptance cases. Runtime's nested subprocess summary (1 passed, 8 filtered) is not counted twice. The new `linux_layout_foreign_app_roots_rejected_before_state_write` exercises actual runtime rejection of a foreign data root on this non-root host using read-only `/` metadata and asserts unchanged owner/mode. It reports a conditional **SKIP** only for the chowned temporary config/state cases, which require root; on a root test host it covers all three temporary foreign-owned roots. The existing root-only actual CLI refusal subprocess also remains unexecuted here. `lock_child` and native `verify_rendered_units` remain the two top-level ignored tests.

macOS notification is a no-op: host negative socket assertions do **not** establish Linux READY behavior. Linux-only cfg paths, native process/orphan behavior, Rust 1.88/MSRV, real systemd properties/READY, live forwarding/logout/login/macOS smoke and GitLab acceptance below remain **UNVERIFIED**. The spec and original plan's CLI instruction now record the controller's synchronous-boundary ruling. No native or CI gate is waived by these source fixes.

## External/platform gates — explicitly unverified

| Required gate | Status | Missing evidence / next owner action |
| --- | --- | --- |
| Target-instance GitLab CI Lint | **BLOCKED / NOT RUN** | Authorized maintainer must lint the committed YAML on the target GitLab; local PyYAML is not equivalent. |
| Real MR pipeline on Docker runner | **BLOCKED / NOT RUN** | No GitLab/runner access; obtain pipeline URL/SHA, actual job output, MR source and no duplicate source-branch pipeline. |
| Real default-branch pipeline | **BLOCKED / NOT RUN** | No push/merge authorized; maintainer must record actual pipeline URL/SHA and required job success. |
| Pipelines must succeed + protected main/default branch | **BLOCKED / NOT VERIFIED** | Server settings cannot be expressed by this YAML; authorized maintainer must enable/confirm and record them. No settings were changed. |
| Rust 1.88 Linux fmt/clippy/test/release | **BLOCKED / NOT RUN** | No usable Linux execution environment or 1.88 toolchain. Host Rust 1.99.1 does not establish MSRV compatibility. |
| `cargo test --locked --test systemd verify_rendered_units -- --ignored --exact` | **BLOCKED / NOT RUN** | Native systemd-analyze absent, Docker daemon unavailable; run on CI/native Linux with real toolset. Absence is not a successful verify. |
| Ubuntu 24.04 live systemd install/READY, UnitPath/ExecStartEx checks | **BLOCKED / NOT RUN** | No approved Linux host/session. Need real manager version, program/argv and `no-env-expand` evidence, not fake runner output. |
| Loopback sshd + saved enabled `-L` marker | **BLOCKED / NOT RUN** | No disposable user or authorized fixtures. **No real marker received.** Expected marker in procedure is fixture specification only. |
| Reinstall/new UI port/foreign healthy listener | **BLOCKED / NOT RUN** | Need real PIDs, marker, nonzero failure without false success, safe recovery and no surviving old SSH children. |
| Full no-linger logout/login | **BLOCKED / NOT RUN** | Need proof of all sessions ending and manager stopping, new MainPID after login, marker through saved tunnel without manual start. |
| Plain uninstall/foreground purge refusal/final exact purge | **BLOCKED / NOT RUN** | No native file-preservation evidence; need hashes/modes, intact siblings, unchanged lock device/inodes, no owned SSH/listeners, retained journald. Host synthetic tests are separate. |
| Compatible custom XDG + mismatch refusal | **BLOCKED / NOT RUN** | Need independently provisioned compatible manager/client profile and mismatch-before-mutation evidence; shell-only export does not establish compatibility. |
| Live macOS LaunchAgent update/restart/VNC + disposable uninstall/purge | **NOT RUN — separate authorization required** | Live configuration/service/VNC deliberately untouched. Golden/fake tests and unchanged README do not prove live smoke. |
| Whole-branch pre-merge review and native-evidence closure | **Review found C1/I1; source regressions fixed; native closure OPEN** | Whole-branch review covered `232b732..5a6e732`; this fix wave adds the C1/I1 regressions and fresh host evidence above. No new reviewer was spawned. Maintainer/controller must still close pre-merge review and obtain real Linux/CI evidence; host GREEN is not native acceptance. |

## Documentation/CI audit (local inspection, not native acceptance)

| Requirement | Result and location |
| --- | --- |
| §1 platform limits, no premature Linux acceptance | README states implemented-but-unaccepted Linux, systemd >=249/Ubuntu 24.04 target, Windows/non-systemd out of scope; no packages/agent/key management promised. |
| §7.1 macOS preservation | Existing macOS path table, label, launchctl/log instructions and exact VNC workaround retained. No production/plist change. Live smoke excluded without approval. |
| §7.2 actual unit/backend contract | README and smoke cover JSON UnitPath + client match, FragmentPath, unsupported masks/foreign units/all drop-ins, `ExecStart=:` and **ExecStartEx `no-env-expand`**, explicit roots, Type=notify/main READY, 15s start/10s stop. |
| §7.3 SSH/agent | Resolver precedence matches CLI/backend; absolute literal SSH_AUTH_SOCK example, no `$HOME` shell expansion, private optional EnvironmentFile, restart/retry, no agent guarantee/global import. |
| §9 security/errors | Non-root requirement, loopback WebUI, unchanged Host/CSRF/shell-free contracts, real bus/stop errors, permanent control paths, lock refusal and snapshot-specific recovery. |
| §10 native smoke | Explicit disposable keys/loopback sshd/marker, persisted enabled tunnel, reinstall/port change/foreign healthy listener, **all-sessions** logout/login without linger, plain uninstall, foreground purge refusal, final purge/siblings/inodes, compatible custom XDG and mismatch. No VNC probing. |
| §11 CI | Exact MR/default-branch/final-never workflow, Docker `rust:1.88`, fmt/clippy/locked tests, actual ignored renderer verify; apt systemd toolset, no live manager, no `allow_failure`. Manual merge gate/default-branch protection documented separately. |
| §12 operations | XDG fallbacks/pinned roots, journald, exact purge exceptions, permanent locks, orphan metadata/RECOVERY.txt, guarded manual recovery sequence; blocked checks are visible. |

## Closure requirements

An authorized operator must execute [linux-smoke.md](linux-smoke.md), attach actual version/command/exit/marker/PID/file-preservation evidence, and update each external gate honestly. A maintainer must supply target CI Lint, actual MR/default-branch pipeline and server merge-gate evidence. Do not change BLOCKED to PASS based on this procedure existing, local YAML parsing, macOS tests, or a successful build alone. No push/merge/deploy is authorized by this record.
