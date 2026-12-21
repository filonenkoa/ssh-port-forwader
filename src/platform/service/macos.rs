use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;

use super::command::{COMMAND_TIMEOUT, OUTPUT_LIMIT, checked_output};
use super::{CommandError, CommandRunner, ServiceError, ServiceManager, ServiceState, StopOutcome};
use crate::paths::{AppPaths, LAUNCH_AGENT_LABEL, LogDestination};

pub struct MacService {
    runner: Arc<dyn CommandRunner>,
    launchctl: PathBuf,
    uid: u32,
}

enum Job {
    Absent,
    Owned { running: bool },
    Conflict { reason: String },
}

impl MacService {
    pub fn new(runner: Arc<dyn CommandRunner>, launchctl: PathBuf, uid: u32) -> Self {
        Self {
            runner,
            launchctl,
            uid,
        }
    }

    fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }
    fn target(&self) -> String {
        format!("{}/{LAUNCH_AGENT_LABEL}", self.domain())
    }

    fn run(&self, args: &[OsString]) -> Result<Output, CommandError> {
        self.runner.run(&self.launchctl, args, COMMAND_TIMEOUT)
    }

    fn checked(&self, args: &[OsString]) -> Result<(), ServiceError> {
        checked_output(&self.launchctl, args, self.run(args)?)?;
        Ok(())
    }

    fn job(&self, paths: &AppPaths) -> Result<Job, ServiceError> {
        let args = [OsString::from("print"), self.target().into()];
        let output = self.run(&args)?;
        // launchctl has no structured missing-service property. This exact
        // status + target/domain response was verified with a nonexistent label;
        // code 113 alone also covers bad domains and MUST NOT imply absence.
        let missing = format!(
            "Bad request.\nCould not find service \"{LAUNCH_AGENT_LABEL}\" in domain for user gui: {}",
            self.uid
        );
        if output.status.code() == Some(113)
            && output.stdout.is_empty()
            && output.stderr.strip_suffix(b"\n").unwrap_or(&output.stderr) == missing.as_bytes()
        {
            return Ok(Job::Absent);
        }
        let output = checked_output(&self.launchctl, &args, output)?;
        let text = String::from_utf8_lossy(&output.stdout);
        let header = format!("{} = {{", self.target());
        let own = text.lines().next() == Some(header.as_str())
            && property(&text, "path").map(Path::new) == Some(paths.service_file.as_path())
            && property(&text, "program").map(Path::new) == Some(paths.installed_binary.as_path());
        let running = match property(&text, "state") {
            Some("running") => Some(true),
            Some("not running" | "waiting" | "exited" | "spawn scheduled") => Some(false),
            _ => None,
        };
        match (own, running) {
            (true, Some(running)) => Ok(Job::Owned { running }),
            _ => Ok(Job::Conflict {
                reason: format!(
                    "{} print {} has foreign or unrecognized path/program/state properties",
                    self.launchctl.display(),
                    self.target()
                ),
            }),
        }
    }

    fn snapshot(&self, paths: &AppPaths) -> Result<(ServiceState, bool), ServiceError> {
        let enabled = match self.file_state(paths)? {
            ServiceState::Absent => false,
            ServiceState::Owned { .. } => true,
            conflict => return Ok((conflict, false)),
        };
        Ok(match self.job(paths)? {
            Job::Absent if !enabled => (ServiceState::Absent, false),
            Job::Absent => (
                ServiceState::Owned {
                    enabled,
                    running: false,
                },
                false,
            ),
            Job::Owned { running } => (ServiceState::Owned { enabled, running }, true),
            Job::Conflict { reason } => (ServiceState::Conflict { reason }, false),
        })
    }

    fn file_state(&self, paths: &AppPaths) -> Result<ServiceState, ServiceError> {
        let access_error = |source| ServiceError::Io {
            path: paths.service_file.clone(),
            source,
        };
        let metadata = match fs::symlink_metadata(&paths.service_file) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ServiceState::Absent);
            }
            Err(error) => return Err(access_error(error)),
        };
        let conflict = || ServiceState::Conflict {
            reason: format!(
                "{} is not an owned, unchanged application plist",
                paths.service_file.display()
            ),
        };
        if !metadata.is_file() || metadata.uid() != self.uid {
            return Ok(conflict());
        }
        let mut bytes = Vec::new();
        File::open(&paths.service_file)
            .map_err(access_error)?
            .take((OUTPUT_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(access_error)?;
        if bytes.len() > OUTPUT_LIMIT {
            return Ok(conflict());
        }
        // Recognize precisely the existing renderer with any valid CLI port,
        // rather than claiming arbitrary XML containing our label as owned.
        let marker = "        <string>--port</string>\n        <string>";
        let port = std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| text.split_once(marker))
            .and_then(|(_, suffix)| suffix.split_once("</string>"))
            .and_then(|(port, _)| port.parse::<u16>().ok())
            .filter(|port| *port != 0);
        if port.is_some_and(|port| crate::launchd::render_plist(paths, port).as_bytes() == bytes) {
            Ok(ServiceState::Owned {
                enabled: true,
                running: false,
            })
        } else {
            Ok(conflict())
        }
    }
}

impl ServiceManager for MacService {
    fn inspect(&self, paths: &AppPaths) -> Result<ServiceState, ServiceError> {
        self.snapshot(paths).map(|(state, _)| state)
    }

    fn preflight(&self, paths: &AppPaths) -> Result<(), ServiceError> {
        match self.inspect(paths)? {
            ServiceState::Conflict { reason } => Err(ServiceError::Conflict { reason }),
            _ => Ok(()),
        }
    }

    fn render(&self, paths: &AppPaths, port: u16, _ssh: &Path) -> Result<Vec<u8>, ServiceError> {
        // Publication, shared parents and binary installation belong to the
        // coordinator. Keep the legacy plist bytes, including its SSH behavior.
        Ok(crate::launchd::render_plist(paths, port).into_bytes())
    }

    fn stop(&self, paths: &AppPaths) -> Result<StopOutcome, ServiceError> {
        let (state, loaded) = self.snapshot(paths)?;
        if let ServiceState::Conflict { reason } = state {
            return Err(ServiceError::Conflict { reason });
        }
        if !loaded {
            return Ok(StopOutcome::NotRunning);
        }
        if let Err(primary) = self.checked(&[OsString::from("bootout"), self.target().into()]) {
            // Job absence cannot establish cleanup of the launchctl tool's
            // process group. Only an actual launchctl exit failure can recover
            // through confirmation; supervision failures remain terminal.
            if !matches!(&primary, ServiceError::Command(CommandError::Failed { .. })) {
                return Err(primary);
            }
            // A concurrently disappearing job is benign only when print proves
            // its absence. Keep both the exit failure and confirmation errors.
            return match self.job(paths) {
                Ok(Job::Absent) => Ok(StopOutcome::NotRunning),
                Ok(Job::Owned { .. }) => Err(primary),
                Ok(Job::Conflict { reason }) => Err(ServiceError::Secondary {
                    primary: Box::new(primary),
                    secondary: Box::new(ServiceError::Conflict { reason }),
                }),
                Err(secondary) => Err(ServiceError::Secondary {
                    primary: Box::new(primary),
                    secondary: Box::new(secondary),
                }),
            };
        }
        Ok(StopOutcome::after_stop(state))
    }

    // launchd persists RunAtLoad through the plist, published/removed by the
    // coordinator. There is no separate enable/disable or daemon-reload step.
    fn enable(&self, _paths: &AppPaths) -> Result<(), ServiceError> {
        Ok(())
    }
    fn disable(&self, _paths: &AppPaths) -> Result<(), ServiceError> {
        Ok(())
    }
    fn reload(&self) -> Result<(), ServiceError> {
        Ok(())
    }

    fn start(&self, paths: &AppPaths) -> Result<(), ServiceError> {
        let args = [
            OsString::from("bootstrap"),
            self.domain().into(),
            paths.service_file.as_os_str().to_owned(),
        ];
        // Preserve the existing 20-attempt/100ms launchd teardown retry. Each
        // invocation also has the common runner deadline and output limits.
        for attempt in 0..20 {
            match self.checked(&args) {
                Ok(()) => {
                    return self.checked(&[
                        OsString::from("kickstart"),
                        OsString::from("-k"),
                        self.target().into(),
                    ]);
                }
                Err(ServiceError::Command(CommandError::Failed { .. })) if attempt < 19 => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                // Only an actual launchctl exit failure is retryable. Never
                // hide an unclean process group, timeout, limit or spawn error
                // behind a later successful bootstrap.
                Err(error) => return Err(error),
            }
        }
        unreachable!("last attempt always returns")
    }

    fn log_hint(&self, paths: &AppPaths) -> String {
        match &paths.log {
            LogDestination::File(log) => {
                format!("tail -f '{}'", log.to_string_lossy().replace('\'', "'\\''"))
            }
            LogDestination::Journald { .. } => "launchd requires a file log destination".into(),
        }
    }
}

// Only unique, top-level structured properties count. Nested environment or
// argument text must never impersonate the job's executable or source plist.
fn property<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("\t{key} = ");
    let mut values = text.lines().filter_map(|line| line.strip_prefix(&prefix));
    let value = values.next()?;
    if values.next().is_some() {
        None
    } else {
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::service::{ServiceManager, ServiceState};
    use std::collections::VecDeque;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{ExitStatus, Output};
    use std::sync::Mutex;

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
                .push((program.to_owned(), args.to_vec(), timeout));
            self.outputs
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected command")
        }
    }

    fn output(code: i32, stdout: &str, stderr: &str) -> Output {
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    fn absent() -> Output {
        absent_for_uid(501)
    }

    fn absent_for_uid(uid: u32) -> Output {
        output(
            113,
            "",
            &format!(
                "Bad request.\nCould not find service \"dev.darkspire.ssh-port-forwarder\" in domain for user gui: {uid}\n"
            ),
        )
    }

    fn setup(outputs: Vec<Output>) -> (MacService, Arc<FakeRunner>) {
        let runner = Arc::new(FakeRunner {
            outputs: Mutex::new(outputs.into_iter().map(Ok).collect()),
            ..Default::default()
        });
        (
            MacService::new(runner.clone(), "/synthetic/launchctl".into(), 501),
            runner,
        )
    }

    fn paths() -> AppPaths {
        AppPaths::for_home(Path::new("/Users/task6-synthetic-nonexistent"))
    }

    fn assert_calls(runner: &FakeRunner, args: &[Vec<OsString>]) {
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls.len(), args.len());
        for (call, expected) in calls.iter().zip(args) {
            assert_eq!(call.0, Path::new("/synthetic/launchctl"));
            assert_eq!(&call.1, expected);
            assert_eq!(call.2, Duration::from_secs(30));
        }
    }

    fn argv(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn launchd_absent_is_not_bus_error() {
        let (service, runner) = setup(vec![
            absent(),
            output(113, "", "Could not find specified domain"),
            output(1, "", "not found"),
        ]);
        assert_eq!(service.inspect(&paths()).unwrap(), ServiceState::Absent);
        assert!(service.inspect(&paths()).is_err());
        assert!(service.inspect(&paths()).is_err());
        assert_calls(
            &runner,
            &vec![argv(&["print", "gui/501/dev.darkspire.ssh-port-forwarder"]); 3],
        );
    }

    #[test]
    fn macos_plist_bytes_unchanged() {
        let (service, runner) = setup(vec![]);
        assert_eq!(
            service
                .render(
                    &AppPaths::for_home(Path::new("/Users/test")),
                    8787,
                    Path::new("/synthetic/ssh")
                )
                .unwrap(),
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/launchd/default.plist"
            ))
        );
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn launchd_bootstrap_retries_are_bounded() {
        let (service, runner) = setup(
            (0..20)
                .map(|_| output(5, "", "Input/output error"))
                .collect(),
        );
        let error = service.start(&paths()).unwrap_err();
        assert!(error.to_string().contains("bootstrap"));
        assert!(error.to_string().contains("Input/output error"));
        let expected = vec![
            OsString::from("bootstrap"),
            OsString::from("gui/501"),
            paths().service_file.into_os_string(),
        ];
        assert_calls(&runner, &vec![expected; 20]);
    }

    #[test]
    fn bootstrap_retries_then_kickstarts_exact_target() {
        let (service, runner) = setup(vec![
            output(5, "", "Input/output error"),
            output(0, "", ""),
            output(0, "", ""),
        ]);
        service.start(&paths()).unwrap();
        let bootstrap = vec![
            OsString::from("bootstrap"),
            OsString::from("gui/501"),
            paths().service_file.into_os_string(),
        ];
        assert_calls(
            &runner,
            &[
                bootstrap.clone(),
                bootstrap,
                argv(&[
                    "kickstart",
                    "-k",
                    "gui/501/dev.darkspire.ssh-port-forwarder",
                ]),
            ],
        );
    }

    #[test]
    fn bootstrap_does_not_hide_runner_supervision_failures_by_retrying() {
        for failure in [
            CommandError::Io {
                command: "bootstrap".into(),
                source: io::Error::other("spawn failed"),
            },
            CommandError::Timeout {
                command: "bootstrap".into(),
                timeout: COMMAND_TIMEOUT,
            },
            CommandError::OutputLimit {
                command: "bootstrap".into(),
                stream: "stderr",
                limit: OUTPUT_LIMIT,
            },
            CommandError::Cleanup {
                command: "bootstrap".into(),
                primary: Box::new(CommandError::Timeout {
                    command: "bootstrap".into(),
                    timeout: COMMAND_TIMEOUT,
                }),
                source: io::Error::other("group cleanup failed"),
            },
        ] {
            let expected_error = failure.to_string();
            let (service, runner) = setup(vec![output(0, "", ""), output(0, "", "")]);
            runner.outputs.lock().unwrap().push_front(Err(failure));
            assert_eq!(
                service.start(&paths()).unwrap_err().to_string(),
                expected_error
            );
            assert_calls(
                &runner,
                &[vec![
                    "bootstrap".into(),
                    "gui/501".into(),
                    paths().service_file.into_os_string(),
                ]],
            );
        }
    }

    #[test]
    fn stop_absent_is_checked_without_bootout() {
        let (service, runner) = setup(vec![absent()]);
        assert_eq!(service.stop(&paths()).unwrap(), StopOutcome::NotRunning);
        assert_calls(
            &runner,
            &[argv(&["print", "gui/501/dev.darkspire.ssh-port-forwarder"])],
        );
    }

    #[test]
    fn preflight_checks_manager_and_rejects_conflict_without_mutation() {
        let mut foreign = paths();
        foreign.service_file = "/foreign/agent.plist".into();
        let (service, runner) = setup(vec![
            absent(),
            loaded(&foreign, "running"),
            output(1, "", "manager unavailable"),
        ]);
        service.preflight(&paths()).unwrap();
        assert!(matches!(
            service.preflight(&paths()),
            Err(ServiceError::Conflict { .. })
        ));
        assert!(
            service
                .preflight(&paths())
                .unwrap_err()
                .to_string()
                .contains("manager unavailable")
        );
        assert_calls(
            &runner,
            &vec![argv(&["print", "gui/501/dev.darkspire.ssh-port-forwarder"]); 3],
        );
    }

    fn loaded(paths: &AppPaths, state: &str) -> Output {
        loaded_for_uid(paths, state, 501)
    }

    fn loaded_for_uid(paths: &AppPaths, state: &str, uid: u32) -> Output {
        output(
            0,
            &format!(
                "gui/{uid}/dev.darkspire.ssh-port-forwarder = {{\n\tactive count = 0\n\tpath = {}\n\ttype = LaunchAgent\n\tstate = {state}\n\n\tprogram = {}\n\targuments = {{\n\t\t{}\n\t\tserve\n\t\t--port\n\t\t8787\n\t}}\n}}\n",
                paths.service_file.display(),
                paths.installed_binary.display(),
                paths.installed_binary.display()
            ),
            "",
        )
    }

    #[test]
    fn inspect_owned_uses_loaded_paths_and_state() {
        let home = tempfile::tempdir().unwrap();
        let paths = AppPaths::for_home(home.path());
        std::fs::create_dir_all(paths.service_file.parent().unwrap()).unwrap();
        std::fs::write(
            &paths.service_file,
            crate::launchd::render_plist(&paths, 8787),
        )
        .unwrap();
        let uid = crate::platform::user::effective_uid();
        let (_, runner) = setup(vec![
            loaded_for_uid(&paths, "running", uid),
            loaded_for_uid(&paths, "not running", uid),
            absent_for_uid(uid),
            absent_for_uid(uid),
        ]);
        let service = MacService::new(runner, "/synthetic/launchctl".into(), uid);
        assert_eq!(
            service.inspect(&paths).unwrap(),
            ServiceState::Owned {
                enabled: true,
                running: true
            }
        );
        assert_eq!(
            service.inspect(&paths).unwrap(),
            ServiceState::Owned {
                enabled: true,
                running: false
            }
        );
        assert_eq!(service.stop(&paths).unwrap(), StopOutcome::NotRunning);
        assert_eq!(
            service.inspect(&paths).unwrap(),
            ServiceState::Owned {
                enabled: true,
                running: false
            }
        );
    }

    #[test]
    fn foreign_job_or_plist_is_a_conflict_and_cannot_be_stopped() {
        let mut foreign = paths();
        foreign.installed_binary = "/foreign/program".into();
        let (service, runner) = setup(vec![
            loaded(&foreign, "running"),
            loaded(&foreign, "running"),
        ]);
        assert!(matches!(
            service.inspect(&paths()).unwrap(),
            ServiceState::Conflict { .. }
        ));
        assert!(service.stop(&paths()).is_err());
        assert_eq!(runner.calls.lock().unwrap().len(), 2);
        let home = tempfile::tempdir().unwrap();
        let paths = AppPaths::for_home(home.path());
        std::fs::create_dir_all(paths.service_file.parent().unwrap()).unwrap();
        std::fs::write(&paths.service_file, b"foreign plist").unwrap();
        let (service, _) = setup(vec![absent()]);
        assert!(matches!(
            service.inspect(&paths).unwrap(),
            ServiceState::Conflict { .. }
        ));
    }

    #[test]
    fn failed_bootout_requires_absence_confirmation() {
        let (service, runner) = setup(vec![
            loaded(&paths(), "running"),
            output(5, "", "bootout failure"),
            absent(),
        ]);
        assert_eq!(service.stop(&paths()).unwrap(), StopOutcome::NotRunning);
        assert_calls(
            &runner,
            &[
                argv(&["print", "gui/501/dev.darkspire.ssh-port-forwarder"]),
                argv(&["bootout", "gui/501/dev.darkspire.ssh-port-forwarder"]),
                argv(&["print", "gui/501/dev.darkspire.ssh-port-forwarder"]),
            ],
        );
        let (service, _) = setup(vec![
            loaded(&paths(), "running"),
            output(5, "", "bootout failure"),
            output(1, "", "confirmation failure"),
        ]);
        let message = service.stop(&paths()).unwrap_err().to_string();
        assert!(message.contains("bootout failure"), "{message}");
        assert!(message.contains("confirmation failure"), "{message}");
    }

    #[test]
    fn bootout_cleanup_failure_is_not_hidden_by_subsequent_absence() {
        let failure = CommandError::Cleanup {
            command: "launchctl bootout gui/501/dev.darkspire.ssh-port-forwarder".into(),
            primary: Box::new(CommandError::Failed {
                command: "launchctl bootout gui/501/dev.darkspire.ssh-port-forwarder".into(),
                status: ExitStatus::from_raw(5 << 8),
                stderr: "primary bootout failure".into(),
            }),
            source: io::Error::other("tool process-group cleanup failed"),
        };
        let expected_error = failure.to_string();
        let (service, runner) = setup(vec![loaded(&paths(), "running"), absent()]);
        runner.outputs.lock().unwrap().insert(1, Err(failure));

        let error = service.stop(&paths()).unwrap_err();
        assert_eq!(error.to_string(), expected_error);
        assert!(matches!(
            &error,
            ServiceError::Command(CommandError::Cleanup { primary, .. })
                if matches!(primary.as_ref(), CommandError::Failed { status, stderr, .. }
                    if status.code() == Some(5) && stderr == "primary bootout failure")
        ));
        assert_calls(
            &runner,
            &[
                argv(&["print", "gui/501/dev.darkspire.ssh-port-forwarder"]),
                argv(&["bootout", "gui/501/dev.darkspire.ssh-port-forwarder"]),
            ],
        );
        assert_eq!(runner.outputs.lock().unwrap().len(), 1);
    }

    #[test]
    fn bootout_other_supervision_failures_are_not_hidden_by_subsequent_absence() {
        for failure in [
            CommandError::Io {
                command: "launchctl bootout".into(),
                source: io::Error::other("spawn failed"),
            },
            CommandError::Timeout {
                command: "launchctl bootout".into(),
                timeout: COMMAND_TIMEOUT,
            },
            CommandError::OutputLimit {
                command: "launchctl bootout".into(),
                stream: "stderr",
                limit: OUTPUT_LIMIT,
            },
        ] {
            let expected_error = failure.to_string();
            let (service, runner) = setup(vec![loaded(&paths(), "running"), absent()]);
            runner.outputs.lock().unwrap().insert(1, Err(failure));

            assert_eq!(
                service.stop(&paths()).unwrap_err().to_string(),
                expected_error
            );
            assert_calls(
                &runner,
                &[
                    argv(&["print", "gui/501/dev.darkspire.ssh-port-forwarder"]),
                    argv(&["bootout", "gui/501/dev.darkspire.ssh-port-forwarder"]),
                ],
            );
            assert_eq!(runner.outputs.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn bootout_success_or_still_loaded_failure_is_not_ignored() {
        let (service, _) = setup(vec![loaded(&paths(), "running"), output(0, "", "")]);
        assert_eq!(service.stop(&paths()).unwrap(), StopOutcome::StoppedOwned);
        let (service, runner) = setup(vec![loaded(&paths(), "not running"), output(0, "", "")]);
        assert_eq!(service.stop(&paths()).unwrap(), StopOutcome::NotRunning);
        assert_calls(
            &runner,
            &[
                argv(&["print", "gui/501/dev.darkspire.ssh-port-forwarder"]),
                argv(&["bootout", "gui/501/dev.darkspire.ssh-port-forwarder"]),
            ],
        );
        let (service, _) = setup(vec![
            loaded(&paths(), "running"),
            output(5, "", "still loaded"),
            loaded(&paths(), "running"),
        ]);
        let error = service.stop(&paths()).unwrap_err();
        assert!(
            matches!(error, ServiceError::Command(CommandError::Failed { status, .. }) if status.code() == Some(5))
        );
        assert!(error.to_string().contains("still loaded"));
    }

    #[test]
    fn malformed_or_nested_launchctl_properties_do_not_prove_ownership() {
        let p = paths();
        for stdout in [
            String::new(),
            format!(
                "gui/501/dev.darkspire.ssh-port-forwarder = {{\n\tstate = running\n\t\tpath = {}\n\t\tprogram = {}\n}}\n",
                p.service_file.display(),
                p.installed_binary.display()
            ),
            String::from_utf8(loaded(&p, "unknown state").stdout).unwrap(),
            format!(
                "{}\tprogram = /foreign/program\n",
                String::from_utf8(loaded(&p, "running").stdout).unwrap()
            ),
        ] {
            let (service, runner) = setup(vec![output(0, &stdout, "")]);
            assert!(matches!(
                service.inspect(&p).unwrap(),
                ServiceState::Conflict { .. }
            ));
            assert_eq!(runner.calls.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn symlink_and_oversized_plists_are_conflicts_without_launchctl() {
        let home = tempfile::tempdir().unwrap();
        let paths = AppPaths::for_home(home.path());
        std::fs::create_dir_all(paths.service_file.parent().unwrap()).unwrap();
        let target = home.path().join("foreign");
        std::fs::write(&target, crate::launchd::render_plist(&paths, 8787)).unwrap();
        std::os::unix::fs::symlink(&target, &paths.service_file).unwrap();
        let (service, runner) = setup(vec![]);
        assert!(matches!(
            service.inspect(&paths).unwrap(),
            ServiceState::Conflict { .. }
        ));
        std::fs::remove_file(&paths.service_file).unwrap();
        std::fs::write(&paths.service_file, vec![b'x'; 65537]).unwrap();
        assert!(matches!(
            service.inspect(&paths).unwrap(),
            ServiceState::Conflict { .. }
        ));
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn enable_disable_reload_are_explicit_noops_and_log_hint_is_legacy() {
        let (service, runner) = setup(vec![]);
        service.enable(&paths()).unwrap();
        service.disable(&paths()).unwrap();
        service.reload().unwrap();
        assert_eq!(
            service.log_hint(&AppPaths::for_home(Path::new("/Users/test"))),
            "tail -f '/Users/test/Library/Logs/ssh-port-forwarder.log'"
        );
        assert!(runner.calls.lock().unwrap().is_empty());
    }
}
