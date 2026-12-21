use super::*;
use crate::paths::LinuxEnv;
use crate::platform::service::CommandError;
use crate::platform::service::command::{COMMAND_TIMEOUT, OUTPUT_LIMIT};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Output};
use std::sync::Mutex;
use std::time::Duration;

#[derive(Default)]
struct FakeRunner {
    outputs: Mutex<VecDeque<Result<Output, CommandError>>>,
    calls: Mutex<Vec<(PathBuf, Vec<OsString>, Duration)>>,
}

impl CommandRunner for FakeRunner {
    fn run(
        &self,
        program: &Path,
        args: &[OsString],
        timeout: Duration,
    ) -> Result<Output, CommandError> {
        self.calls
            .lock()
            .unwrap()
            .push((program.into(), args.into(), timeout));
        self.outputs
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected command")
    }
}

fn output(code: i32, text: &str) -> Output {
    Output {
        status: ExitStatus::from_raw(code << 8),
        stdout: text.as_bytes().to_vec(),
        stderr: b"localized diagnostic is not a state".to_vec(),
    }
}

fn setup(outputs: Vec<Output>) -> (SystemdService, Arc<FakeRunner>) {
    setup_with_env(outputs, LinuxEnv::default())
}

fn setup_with_env(outputs: Vec<Output>, env: LinuxEnv) -> (SystemdService, Arc<FakeRunner>) {
    let runner = Arc::new(FakeRunner {
        outputs: Mutex::new(outputs.into_iter().map(Ok).collect()),
        ..Default::default()
    });
    (
        SystemdService::with_env(
            runner.clone(),
            "/fake/systemctl".into(),
            "/fake/busctl".into(),
            env,
        ),
        runner,
    )
}

fn paths(home: &Path) -> AppPaths {
    AppPaths::for_linux(home, &LinuxEnv::default(), None).unwrap()
}
fn version() -> Output {
    output(0, r#"{"type":"s","data":"255.4"}"#)
}
fn unit_paths(p: &AppPaths) -> Output {
    let xdg = p.xdg.as_ref().unwrap();
    unit_path_output(&search_paths(&xdg.config_home, &xdg.data_home))
}
fn search_paths(config: &Path, data: &Path) -> Vec<PathBuf> {
    // systemd v249/v255 src/basic/path-lookup.c: user_dirs().
    vec![
        config.join("systemd/user.control"),
        "/run/user/1000/systemd/user.control".into(),
        "/run/user/1000/systemd/transient".into(),
        "/run/user/1000/systemd/generator.early".into(),
        config.join("systemd/user"),
        "/etc/xdg/systemd/user".into(),
        "/etc/systemd/user".into(),
        "/run/user/1000/systemd/user".into(),
        "/run/systemd/user".into(),
        "/run/user/1000/systemd/generator".into(),
        data.join("systemd/user"),
        "/usr/local/share/systemd/user".into(),
        "/usr/share/systemd/user".into(),
        "/usr/local/lib/systemd/user".into(),
        "/usr/lib/systemd/user".into(),
        "/run/user/1000/systemd/generator.late".into(),
    ]
}
fn unit_path_output(paths: &[PathBuf]) -> Output {
    output(
        0,
        &serde_json::json!({"type":"as", "data":paths}).to_string(),
    )
}
fn absent() -> Output {
    output(
        0,
        "LoadState=not-found\nFragmentPath=\nActiveState=inactive\nMainPID=0\nUnitFileState=\n",
    )
}

fn write_unit(p: &AppPaths) {
    write_unit_bytes(
        p,
        &systemd_unit::render(p, 8787, Path::new("/usr/bin/ssh")).unwrap(),
    );
}

fn write_unit_bytes(p: &AppPaths, bytes: &[u8]) {
    std::fs::create_dir_all(p.service_file.parent().unwrap()).unwrap();
    std::fs::write(&p.service_file, bytes).unwrap();
    fs::set_permissions(&p.service_file, fs::Permissions::from_mode(0o644)).unwrap();
}

fn loaded(p: &AppPaths) -> Output {
    output(
        0,
        &format!(
            "LoadState=loaded\nFragmentPath={}\nActiveState=active\nMainPID=4321\nUnitFileState=enabled\nDropInPaths=\nType=notify\nNotifyAccess=main\nWorkingDirectory={}\nKillMode=mixed\nTimeoutStartUSec=15s\nTimeoutStopUSec=10s\nRestart=on-failure\nRestartUSec=5s\n",
            p.service_file.display(),
            p.home.display()
        ),
    )
}

fn exec(p: &AppPaths) -> Output {
    output(0, &serde_json::json!({"type":"a(sasasttttuii)","data":[[p.installed_binary, [p.installed_binary.to_str().unwrap(), "serve", "--port", "8787", "--config-dir", p.config_dir.to_str().unwrap(), "--data-dir", p.data_dir.to_str().unwrap(), "--state-dir", p.state_dir.to_str().unwrap(), "--ssh-program", "/usr/bin/ssh"], ["no-env-expand"], 0, 0, 0, 0, 0, 0, 0]]}).to_string())
}

// Model both real properties so legacy ExecStart cannot accidentally prove
// no-env-expand: its bool only exposes ignore-failure. v249 wire definitions:
// src/core/dbus-execute.h:19-23; dbus-execute.c:1267-1294;
// src/shared/exec-util.c:422-428 (systemd/systemd upstream tag v249).
struct ExecFlagsRunner {
    inner: Arc<FakeRunner>,
    flags: Vec<&'static str>,
}

impl CommandRunner for ExecFlagsRunner {
    fn run(
        &self,
        program: &Path,
        args: &[OsString],
        timeout: Duration,
    ) -> Result<Output, CommandError> {
        let mut result = self.inner.run(program, args, timeout)?;
        if args
            .last()
            .is_some_and(|p| p == "ExecStart" || p == "ExecStartEx")
        {
            let mut property: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
            if args.last().unwrap() == "ExecStartEx" {
                property["type"] = "a(sasasttttuii)".into();
                property["data"][0][2] = serde_json::json!(self.flags);
            } else {
                property["type"] = "a(sasbttttuii)".into();
                property["data"][0][2] = serde_json::json!(self.flags.contains(&"ignore-failure"));
            }
            result.stdout = serde_json::to_vec(&property).unwrap();
        }
        Ok(result)
    }
}

#[test]
fn identical_stored_argv_requires_exact_no_env_expand_flag() {
    let temp = tempfile::tempdir().unwrap();
    let mut p = paths(temp.path());
    p.state_dir = temp.path().join("state ${PROFILE}");
    write_unit(&p);
    for (flags, owned) in [
        (vec![], false),
        (vec!["privileged"], false),
        (vec!["no-env-expand", "ignore-failure"], false),
        (vec!["no-env-expand", "unknown"], false),
        (vec!["no-env-expand", "no-env-expand"], false),
        (vec!["no-env-expand"], true),
    ] {
        let (_, inner) = setup(snapshot(&p));
        let runner = Arc::new(ExecFlagsRunner {
            inner: inner.clone(),
            flags: flags.clone(),
        });
        let service = SystemdService::with_env(
            runner,
            "/fake/systemctl".into(),
            "/fake/busctl".into(),
            LinuxEnv::default(),
        );
        let state = service.inspect(&p).unwrap();
        assert_eq!(
            matches!(state, ServiceState::Owned { .. }),
            owned,
            "flags: {flags:?}; {state:?}"
        );
        if !owned {
            assert!(matches!(state, ServiceState::Conflict { .. }));
        }
        no_mutations(&inner);
    }
}

fn snapshot(p: &AppPaths) -> Vec<Output> {
    vec![
        version(),
        loaded(p),
        output(0, &format!("{}\n", p.service_file.display())),
        exec(p),
    ]
}
fn operation(p: &AppPaths) -> Vec<Output> {
    let mut outputs = vec![unit_paths(p)];
    outputs.extend(snapshot(p));
    outputs
}
fn mutated(mut o: Output, from: &str, to: &str) -> Output {
    o.stdout = String::from_utf8(o.stdout)
        .unwrap()
        .replace(from, to)
        .into_bytes();
    o
}
fn no_mutations(runner: &FakeRunner) {
    for (_, args, _) in runner.calls.lock().unwrap().iter() {
        for verb in [
            "stop",
            "enable",
            "disable",
            "start",
            "link",
            "daemon-reload",
            "set-environment",
            "import-environment",
        ] {
            assert!(!args.contains(&OsString::from(verb)), "{args:?}");
        }
    }
}

#[test]
fn parses_unitpath_with_spaces() {
    assert_eq!(
        parse_unit_paths(include_bytes!(
            "../../../tests/fixtures/systemd/unit-paths.json"
        ))
        .unwrap(),
        vec![
            PathBuf::from("/home/test/config with space/systemd/user"),
            PathBuf::from("/usr/lib/systemd/user")
        ]
    );
}

#[test]
fn rejects_wrong_busctl_type() {
    for json in [
        r#"{"type":"s","data":["/valid"]}"#,
        r#"{"type":"as","data":"/valid"}"#,
        r#"{"type":"as","data":[1]}"#,
        r#"{"type":"as","data":["relative"]}"#,
        r#"{"type":"as","data":["/bad\npath"]}"#,
    ] {
        assert!(parse_unit_paths(json.as_bytes()).is_err(), "{json}");
    }
}

#[test]
fn install_profile_mismatch_rejected_before_stop() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    let (service, runner) = setup(vec![unit_path_output(&search_paths(
        Path::new("/foreign"),
        &temp.path().join(".local/share"),
    ))]);
    let error = service.preflight(&p).unwrap_err();
    assert!(error.to_string().contains("XDG_CONFIG_HOME"));
    no_mutations(&runner);
}

fn assert_profile_rejected(p: &AppPaths, search: &[PathBuf]) {
    let mut outputs = operation(p);
    outputs[0] = unit_path_output(search);
    outputs.push(output(0, ""));
    let (service, runner) = setup(outputs.clone());
    let result = service.preflight(p);
    no_mutations(&runner);
    assert!(result.unwrap_err().to_string().contains("XDG_CONFIG_HOME"));
    let (service, runner) = setup(outputs);
    let result = service.stop(p);
    no_mutations(&runner);
    assert!(result.unwrap_err().to_string().contains("XDG_CONFIG_HOME"));
}

#[test]
fn runtime_pair_is_not_config_home() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    let mut search = search_paths(&temp.path().join("config"), &temp.path().join("data"));
    for path in &mut search {
        if let Ok(suffix) = path.strip_prefix("/run/user/1000") {
            *path = temp.path().join(".config").join(suffix);
        }
    }
    assert_profile_rejected(&p, &search);
}

#[test]
fn data_search_path_is_not_config_home() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    let search = search_paths(
        &temp.path().join("manager config"),
        &temp.path().join(".config"),
    );
    assert_profile_rejected(&p, &search);
}

#[test]
fn ambiguous_or_incomplete_profile_rejected_before_stop() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    let xdg = p.xdg.as_ref().unwrap();
    let search = search_paths(&xdg.config_home, &xdg.data_home);
    let mut extra = search.clone();
    extra.insert(3, xdg.data_home.join("systemd/user.control"));
    assert_profile_rejected(&p, &extra);
    let mut missing = search.clone();
    missing.remove(0);
    assert_profile_rejected(&p, &missing);
    let mut swapped = search;
    swapped.swap(4, 7);
    assert_profile_rejected(&p, &swapped);
}

#[test]
fn custom_profile_is_unambiguous() {
    let temp = tempfile::tempdir().unwrap();
    let env = LinuxEnv {
        config_home: Some(temp.path().join("custom config").into()),
        ..Default::default()
    };
    let p = AppPaths::for_linux(temp.path(), &env, None).unwrap();
    let (service, runner) = setup_with_env(vec![unit_paths(&p), version(), absent()], env);
    service.preflight(&p).unwrap();
    no_mutations(&runner);
}

#[test]
fn runtime_enablement_rejected_before_stop() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    for preflight in [true, false] {
        let mut outputs = operation(&p);
        outputs[2] = mutated(
            loaded(&p),
            "UnitFileState=enabled",
            "UnitFileState=enabled-runtime",
        );
        outputs.push(output(0, ""));
        let (service, runner) = setup(outputs);
        let result = if preflight {
            service.preflight(&p)
        } else {
            service.stop(&p).map(|_| ())
        };
        no_mutations(&runner);
        assert!(result.unwrap_err().to_string().contains("enabled-runtime"));
    }
}

#[test]
fn normalized_manager_paths_match_owned_unit() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    let home = p.home.to_str().unwrap();
    let outputs = operation(&p)
        .into_iter()
        .map(|o| mutated(o, home, &format!("{home}//.")))
        .collect();
    let (service, runner) = setup(outputs);
    service.preflight(&p).unwrap();
    no_mutations(&runner);
}

// Start with the pre-normalization golden file, independent of today's renderer.
fn legacy_unit(p: &AppPaths, ssh: &str, legacy_xdg: bool) -> String {
    let mut unit = include_str!("../../../tests/fixtures/systemd/default.service")
        .replace("/usr/bin/ssh", ssh);
    if legacy_xdg {
        unit = unit
            .replace("/home/test/.config", "/home/test//./.config")
            .replace("/home/test/.local/share", "/home/test/.local//share")
            .replace("/home/test/.local/state", "/home/test/.local/./state");
    }
    unit.replace("/home/test", &p.home.to_str().unwrap().replace('%', "%%"))
}

#[test]
fn legacy_ssh_spelling_remains_owned() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit_bytes(&p, legacy_unit(&p, "/usr//bin/ssh", false).as_bytes());
    let mut outputs = operation(&p);
    outputs.push(output(0, ""));
    let (service, _) = setup(outputs);
    assert_eq!(service.stop(&p).unwrap(), StopOutcome::StoppedOwned);
}

#[test]
fn legacy_xdg_spellings_remain_owned_with_normalized_client() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    for ssh in ["/usr/bin/ssh", "/usr//bin/./ssh"] {
        write_unit_bytes(&p, legacy_unit(&p, ssh, true).as_bytes());
        let (service, runner) = setup(operation(&p));
        service.preflight(&p).unwrap();
        no_mutations(&runner);
    }
}

#[test]
fn legacy_escaped_xdg_spelling_still_requires_effective_argv() {
    let temp = tempfile::tempdir().unwrap();
    let env = LinuxEnv {
        state_home: Some(temp.path().join(r#".local/state % "dev" \logs"#).into()),
        ..Default::default()
    };
    let p = AppPaths::for_linux(temp.path(), &env, None).unwrap();
    let unit = legacy_unit(&p, "/usr//bin/ssh", true)
        .replace("/.local/./state", r#"/.local/./state %% \"dev\" \\logs"#);
    write_unit_bytes(&p, unit.as_bytes());
    let (service, runner) = setup_with_env(operation(&p), env.clone());
    service.preflight(&p).unwrap();
    no_mutations(&runner);

    let mut outputs = operation(&p);
    outputs[4] = mutated(exec(&p), "/usr/bin/ssh", "/foreign/ssh");
    let (service, runner) = setup_with_env(outputs, env);
    let error = service.stop(&p).unwrap_err();
    assert!(error.to_string().contains("ExecStartEx"));
    no_mutations(&runner);
}

#[test]
fn legacy_unit_requires_exact_bytes_and_matching_roots() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    let unit = legacy_unit(&p, "/usr//bin/ssh", true);
    for edited in [
        unit.replacen("/usr//bin/ssh", "/usr/bin/ssh", 1),
        unit.replacen("/.local//share", "/.local/share", 1),
        unit.replace("/.local//share", "/.local/link/../share"),
        unit.replace("/.local/./state", "/other/state"),
        unit.replace("RestartSec=5", "RestartSec=6"),
        format!("{unit}# edited\n"),
    ] {
        write_unit_bytes(&p, edited.as_bytes());
        let (service, runner) = setup(vec![]);
        assert!(matches!(
            service.inspect(&p).unwrap(),
            ServiceState::Conflict { .. }
        ));
        no_mutations(&runner);
    }
}

#[test]
fn client_profile_must_match_even_when_manager_loads_requested_directory() {
    let temp = tempfile::tempdir().unwrap();
    let mut p = paths(temp.path());
    p.xdg.as_mut().unwrap().config_home = temp.path().join("foreign");
    p.service_file = temp
        .path()
        .join("foreign/systemd/user/ssh-port-forwarder.service");
    let (service, runner) = setup(vec![unit_paths(&p)]);
    assert!(
        service
            .preflight(&p)
            .unwrap_err()
            .to_string()
            .contains("XDG_CONFIG_HOME")
    );
    no_mutations(&runner);
}

#[test]
fn inspect_owned_uses_structured_state() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    let (service, runner) = setup(snapshot(&p));
    assert_eq!(
        service.inspect(&p).unwrap(),
        ServiceState::Owned {
            enabled: true,
            running: true
        }
    );
    assert!(
        runner
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|(_, _, timeout)| *timeout == COMMAND_TIMEOUT)
    );
    no_mutations(&runner);
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].0, Path::new("/fake/busctl"));
    assert_eq!(calls[3].0, Path::new("/fake/busctl"));
    assert_eq!(
        calls[3].1,
        [
            "--user",
            "--json=short",
            "get-property",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1/unit/ssh_2dport_2dforwarder_2eservice",
            "org.freedesktop.systemd1.Service",
            "ExecStartEx"
        ]
        .map(OsString::from)
    );
    assert_eq!(calls[2].0, Path::new("/fake/systemctl"));
    assert_eq!(
        calls[2].1,
        [
            "--user",
            "show",
            "--property=FragmentPath",
            "--value",
            "ssh-port-forwarder.service"
        ]
        .map(OsString::from)
    );
}

#[test]
fn rejects_wrong_fragment() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    let (service, runner) = setup(vec![
        version(),
        mutated(
            loaded(&p),
            p.service_file.to_str().unwrap(),
            "/foreign/unit.service",
        ),
    ]);
    assert!(matches!(
        service.inspect(&p).unwrap(),
        ServiceState::Conflict { .. }
    ));
    no_mutations(&runner);
}

#[test]
fn rejects_mask_or_foreign_unit() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    let (service, _) = setup(vec![
        version(),
        output(
            0,
            "LoadState=masked\nFragmentPath=/dev/null\nActiveState=inactive\nMainPID=0\nUnitFileState=masked\n",
        ),
    ]);
    assert!(matches!(
        service.inspect(&p).unwrap(),
        ServiceState::Conflict { .. }
    ));
    std::fs::write(&p.service_file, b"# Managed by ssh-port-forwarder\nforeign").unwrap();
    let (service, runner) = setup(vec![]);
    assert!(matches!(
        service.inspect(&p).unwrap(),
        ServiceState::Conflict { .. }
    ));
    no_mutations(&runner);
}

#[test]
fn rejects_critical_dropin() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    for (from, to) in [
        ("DropInPaths=", "DropInPaths=/foreign/override.conf"),
        ("Type=notify", "Type=simple"),
        ("NotifyAccess=main", "NotifyAccess=all"),
        ("KillMode=mixed", "KillMode=process"),
        ("TimeoutStartUSec=15s", "TimeoutStartUSec=infinity"),
        ("Restart=on-failure", "Restart=no"),
    ] {
        let (service, runner) = setup(vec![
            unit_paths(&p),
            version(),
            mutated(loaded(&p), from, to),
        ]);
        assert!(service.enable(&p).is_err(), "{to}");
        no_mutations(&runner);
    }
}

#[test]
fn rejects_effective_execstart_path_or_argv_change() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    for bad in [
        mutated(exec(&p), "/usr/bin/ssh", "/foreign/ssh"),
        mutated(exec(&p), "/usr/bin/ssh", "/usr/link/../bin/ssh"),
        mutated(exec(&p), "--config-dir", "--other-dir"),
        mutated(exec(&p), "8787", "42"),
    ] {
        let mut outputs = snapshot(&p);
        outputs[3] = bad;
        let (service, runner) = setup(outputs);
        assert!(matches!(
            service.inspect(&p).unwrap(),
            ServiceState::Conflict { .. }
        ));
        no_mutations(&runner);
    }
}

#[test]
fn not_found_does_not_hide_bus_failure() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    let (service, _) = setup(vec![output(1, "not found")]);
    assert!(matches!(
        service.inspect(&p),
        Err(ServiceError::Command(CommandError::Failed { .. }))
    ));
    let (service, _) = setup(vec![version(), output(1, "")]);
    assert!(matches!(
        service.inspect(&p),
        Err(ServiceError::Command(CommandError::Failed { .. }))
    ));
    let mut missing = absent();
    missing.status = ExitStatus::from_raw(1 << 8);
    let (service, _) = setup(vec![version(), missing, output(1, "bus failed")]);
    assert!(service.inspect(&p).is_err());
}

#[test]
fn stop_absent_is_read_only_but_manager_required() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    for installed in [false, true] {
        if installed {
            write_unit(&p);
        }
        let (service, runner) = setup(vec![unit_paths(&p), version(), absent()]);
        assert_eq!(service.stop(&p).unwrap(), StopOutcome::NotRunning);
        assert!(!runner.calls.lock().unwrap().is_empty());
        no_mutations(&runner);
    }
}

#[test]
fn stop_pending_auto_restart_without_main_pid_does_not_authorize_lock_wait() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    let mut outputs = operation(&p);
    outputs[2] = mutated(
        loaded(&p),
        "ActiveState=active\nMainPID=4321",
        "ActiveState=activating\nSubState=auto-restart\nMainPID=0",
    );
    outputs.push(output(0, ""));
    let (service, runner) = setup(outputs);
    let outcome = service.stop(&p).unwrap();
    let calls = runner.calls.lock().unwrap();
    assert_eq!(
        calls.last().unwrap().1,
        ["--user", "stop", "ssh-port-forwarder.service"].map(OsString::from)
    );
    assert_eq!(outcome, StopOutcome::NotRunning);
}

#[test]
fn stop_requires_a_valid_main_pid_for_lock_wait() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    for (property, expected) in [
        ("", StopOutcome::NotRunning),
        ("MainPID=invalid\n", StopOutcome::NotRunning),
        ("MainPID=4321\n", StopOutcome::StoppedOwned),
    ] {
        let mut outputs = operation(&p);
        outputs[2] = mutated(
            loaded(&p),
            "ActiveState=active\nMainPID=4321\n",
            &format!("ActiveState=activating\n{property}"),
        );
        outputs.push(output(0, ""));
        let (service, runner) = setup(outputs);
        assert_eq!(service.stop(&p).unwrap(), expected, "{property:?}");
        let calls = runner.calls.lock().unwrap();
        assert!(calls[2].1.iter().any(|arg| {
            arg.to_string_lossy()
                .split(',')
                .any(|name| name == "MainPID")
        }));
    }
}

#[test]
fn inactive_owned_unit_does_not_authorize_lock_wait() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    let mut outputs = operation(&p);
    outputs[2] = mutated(loaded(&p), "ActiveState=active", "ActiveState=inactive");
    outputs.push(output(0, ""));
    let (service, _) = setup(outputs);
    assert_eq!(service.stop(&p).unwrap(), StopOutcome::NotRunning);
}

#[test]
fn commands_are_argv_only_and_start_waits_for_notify_job() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    for verb in ["stop", "enable", "start", "disable"] {
        let mut outputs = operation(&p);
        outputs.push(output(0, ""));
        let (service, runner) = setup(outputs);
        match verb {
            "stop" => assert_eq!(service.stop(&p).unwrap(), StopOutcome::StoppedOwned),
            "enable" => service.enable(&p).unwrap(),
            "start" => service.start(&p).unwrap(),
            _ => service.disable(&p).unwrap(),
        }
        let calls = runner.calls.lock().unwrap();
        let (program, args, timeout) = calls.last().unwrap();
        assert_eq!(program, Path::new("/fake/systemctl"));
        assert_eq!(
            args,
            &vec![
                OsString::from("--user"),
                verb.into(),
                "ssh-port-forwarder.service".into()
            ]
        );
        assert_eq!(*timeout, COMMAND_TIMEOUT);
        assert!(!args.contains(&OsString::from("--no-block")));
    }
    let (service, runner) = setup(vec![output(0, "")]);
    service.reload().unwrap();
    assert_eq!(
        runner.calls.lock().unwrap()[0].1,
        vec![OsString::from("--user"), "daemon-reload".into()]
    );
    assert_eq!(
        service.log_hint(&p),
        "journalctl --user -u ssh-port-forwarder.service -f"
    );
}

#[test]
fn start_preserves_exit_status_and_supervision_errors_without_retry() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    let mut outputs = operation(&p);
    outputs.push(output(23, ""));
    let (service, runner) = setup(outputs);
    assert!(
        matches!(service.start(&p), Err(ServiceError::Command(CommandError::Failed { status, .. })) if status.code() == Some(23))
    );
    assert_eq!(runner.calls.lock().unwrap().len(), 6);
    for failure in [
        CommandError::Timeout {
            command: "start".into(),
            timeout: COMMAND_TIMEOUT,
        },
        CommandError::OutputLimit {
            command: "start".into(),
            stream: "stderr",
            limit: OUTPUT_LIMIT,
        },
    ] {
        let expected = failure.to_string();
        let (service, runner) = setup(operation(&p));
        runner.outputs.lock().unwrap().push_back(Err(failure));
        assert_eq!(service.start(&p).unwrap_err().to_string(), expected);
        assert_eq!(runner.calls.lock().unwrap().len(), 6);
    }
}

#[test]
fn requires_supported_manager_version_and_typed_json() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    for value in [
        r#"{"type":"s","data":"248"}"#,
        r#"{"type":"as","data":["255"]}"#,
        "{}",
    ] {
        let (service, _) = setup(vec![output(0, value)]);
        assert!(service.inspect(&p).is_err());
    }
}

#[test]
fn preflight_rejects_invalid_renderer_paths_before_any_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let mut p = paths(temp.path());
    p.data_dir = "/bad\npath".into();
    let (service, runner) = setup(vec![unit_paths(&p), version(), absent()]);
    assert!(service.preflight(&p).is_err());
    no_mutations(&runner);
}

#[test]
fn preflight_accepts_absent_unit_only_in_matching_profile() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    let (service, runner) = setup(vec![unit_paths(&p), version(), absent()]);
    service.preflight(&p).unwrap();
    no_mutations(&runner);
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].0, Path::new("/fake/busctl"));
    assert_eq!(
        calls[0].1,
        [
            "--user",
            "--json=short",
            "get-property",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "UnitPath"
        ]
        .map(OsString::from)
    );
    assert!(calls[1].1.contains(&OsString::from("Version")));
    assert!(calls[2].1.contains(&OsString::from("show")));
}

#[test]
fn enable_and_start_require_loaded_unit_after_reload() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    for verb in ["enable", "start"] {
        let (service, runner) = setup(vec![unit_paths(&p), version(), absent()]);
        let result = if verb == "enable" {
            service.enable(&p)
        } else {
            service.start(&p)
        };
        assert!(result.is_err());
        no_mutations(&runner);
    }
}

#[test]
fn rejects_duplicate_state_properties_and_multiline_fragment() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    let (service, runner) = setup(vec![
        version(),
        mutated(loaded(&p), "Type=notify", "Type=notify\nType=simple"),
    ]);
    assert!(matches!(
        service.inspect(&p).unwrap(),
        ServiceState::Conflict { .. }
    ));
    no_mutations(&runner);
    let (service, runner) = setup(vec![
        version(),
        loaded(&p),
        output(0, &format!("{}\n/foreign\n", p.service_file.display())),
    ]);
    assert!(matches!(
        service.inspect(&p).unwrap(),
        ServiceState::Conflict { .. }
    ));
    no_mutations(&runner);
}

#[test]
fn symlink_oversized_or_modified_unit_is_never_owned() {
    let temp = tempfile::tempdir().unwrap();
    let p = paths(temp.path());
    write_unit(&p);
    let valid = std::fs::read(&p.service_file).unwrap();
    let mut modified = valid.clone();
    modified.extend_from_slice(b"Type=simple\n");
    for bytes in [modified, vec![b'x'; OUTPUT_LIMIT + 1]] {
        std::fs::write(&p.service_file, bytes).unwrap();
        let (service, runner) = setup(vec![]);
        assert!(matches!(
            service.inspect(&p).unwrap(),
            ServiceState::Conflict { .. }
        ));
        no_mutations(&runner);
    }
    let foreign = temp.path().join("foreign");
    std::fs::write(&foreign, valid).unwrap();
    std::fs::remove_file(&p.service_file).unwrap();
    std::os::unix::fs::symlink(&foreign, &p.service_file).unwrap();
    let (service, runner) = setup(vec![]);
    assert!(matches!(
        service.inspect(&p).unwrap(),
        ServiceState::Conflict { .. }
    ));
    no_mutations(&runner);
}
