//! Native Linux backend. The synchronous command runner must be called outside
//! an entered Tokio context (`spawn_blocking` also enters the runtime).
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use super::command::{COMMAND_TIMEOUT, OUTPUT_LIMIT, checked_output};
use super::systemd_unit::{Settings, conflict, path_text};
use super::{CommandRunner, ServiceError, ServiceManager, ServiceState, StopOutcome, systemd_unit};
use crate::paths::{APP_NAME, AppPaths, LinuxEnv, ResolvedXdg};

const UNIT: &str = "ssh-port-forwarder.service";
const MANAGER: &str = "/org/freedesktop/systemd1";
const UNIT_OBJECT: &str = "/org/freedesktop/systemd1/unit/ssh_2dport_2dforwarder_2eservice";
const SHOW_PROPERTIES: &str = "--property=LoadState,FragmentPath,ActiveState,MainPID,UnitFileState,DropInPaths,Type,NotifyAccess,WorkingDirectory,KillMode,TimeoutStartUSec,TimeoutStopUSec,Restart,RestartUSec";

pub struct SystemdService {
    runner: Arc<dyn CommandRunner>,
    systemctl: PathBuf,
    busctl: PathBuf,
    env: LinuxEnv,
}

struct UnitSnapshot {
    state: ServiceState,
    loaded: bool,
    has_main_pid: bool,
}

impl UnitSnapshot {
    fn unloaded(state: ServiceState) -> Self {
        Self {
            state,
            loaded: false,
            has_main_pid: false,
        }
    }
}

#[derive(Deserialize)]
struct Property<T> {
    #[serde(rename = "type")]
    kind: String,
    data: T,
}

fn property<T: serde::de::DeserializeOwned>(bytes: &[u8], kind: &str) -> Result<T, ServiceError> {
    let value: Property<T> = serde_json::from_slice(bytes)
        .map_err(|error| conflict(format!("invalid busctl {kind} JSON: {error}")))?;
    if value.kind != kind {
        return Err(conflict(format!(
            "expected busctl type {kind}, got {}",
            value.kind
        )));
    }
    Ok(value.data)
}

pub fn parse_unit_paths(bytes: &[u8]) -> Result<Vec<PathBuf>, ServiceError> {
    let paths: Vec<PathBuf> = property(bytes, "as")?;
    for path in &paths {
        path_text(path)?;
    }
    Ok(paths)
}

fn manager_config_home(unit_paths: &[PathBuf]) -> Result<PathBuf, ServiceError> {
    let ambiguous = || conflict("missing or ambiguous XDG_CONFIG_HOME in Manager.UnitPath");
    // systemd's user_dirs() lists persistent then runtime controls. Identify
    // runtime by its transient directory, not by guessing XDG_RUNTIME_DIR.
    let [persistent, runtime, transient, rest @ ..] = unit_paths else {
        return Err(ambiguous());
    };
    if !persistent.ends_with("systemd/user.control")
        || !runtime.ends_with("systemd/user.control")
        || persistent == runtime
        || transient != &runtime.with_file_name("transient")
        || rest
            .iter()
            .any(|path| path.ends_with("systemd/user.control"))
    {
        return Err(ambiguous());
    }

    // The first user unit directory must match the persistent control root.
    // Later entries include global configuration, runtime and data units.
    let config_home = persistent.ancestors().nth(2).ok_or_else(ambiguous)?;
    let config_dir = config_home.join("systemd/user");
    let mut users = rest.iter().filter(|path| path.ends_with("systemd/user"));
    if users.next() != Some(&config_dir)
        || !rest.contains(&runtime.with_file_name("user"))
        || users.any(|path| path == &config_dir)
    {
        return Err(ambiguous());
    }
    Ok(config_home.components().collect())
}

fn exec_word_matches(actual: &Value, expected: &str) -> bool {
    // Only path arguments use component equality. Flags, verbs and the port
    // must match byte for byte.
    let path = Path::new(expected);
    if path.is_absolute() {
        actual.as_str().map(Path::new) == Some(path)
    } else {
        actual == expected
    }
}

impl SystemdService {
    pub fn new(runner: Arc<dyn CommandRunner>, systemctl: PathBuf, busctl: PathBuf) -> Self {
        Self::with_env(runner, systemctl, busctl, LinuxEnv::from_env())
    }

    fn with_env(
        runner: Arc<dyn CommandRunner>,
        systemctl: PathBuf,
        busctl: PathBuf,
        env: LinuxEnv,
    ) -> Self {
        Self {
            runner,
            systemctl,
            busctl,
            env,
        }
    }

    fn checked(&self, program: &Path, args: &[OsString]) -> Result<Output, ServiceError> {
        Ok(checked_output(
            program,
            args,
            self.runner.run(program, args, COMMAND_TIMEOUT)?,
        )?)
    }

    fn bus_property(
        &self,
        object: &str,
        interface: &str,
        name: &str,
    ) -> Result<Vec<u8>, ServiceError> {
        let args = [
            "--user",
            "--json=short",
            "get-property",
            "org.freedesktop.systemd1",
            object,
            interface,
            name,
        ]
        .map(OsString::from);
        Ok(self.checked(&self.busctl, &args)?.stdout)
    }

    fn manager(&self) -> Result<(), ServiceError> {
        let version: String = property(
            &self.bus_property(MANAGER, "org.freedesktop.systemd1.Manager", "Version")?,
            "s",
        )?;
        let major = version
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|n| n.parse::<u32>().ok());
        if major.is_none_or(|n| n < 249) {
            return Err(conflict(format!(
                "systemd >= 249 required, manager version {version:?}"
            )));
        }
        Ok(())
    }

    fn profile(&self, paths: &AppPaths) -> Result<(), ServiceError> {
        let mismatch = || {
            conflict(format!(
                "XDG_CONFIG_HOME profile mismatch for {}; use the installed user manager/client profile",
                paths.service_file.display()
            ))
        };
        let xdg = paths.xdg.as_ref().ok_or_else(mismatch)?;
        let client = AppPaths::for_linux(&paths.home, &self.env, None).map_err(|_| mismatch())?;
        let directory = xdg.config_home.join("systemd/user");
        if paths.service_file != directory.join(format!("{APP_NAME}.service"))
            || client.service_file != paths.service_file
        {
            return Err(mismatch());
        }
        path_text(&paths.service_file)?;
        let load_paths = parse_unit_paths(&self.bus_property(
            MANAGER,
            "org.freedesktop.systemd1.Manager",
            "UnitPath",
        )?)?;
        if manager_config_home(&load_paths)? != xdg.config_home {
            return Err(mismatch());
        }
        Ok(())
    }

    fn snapshot(&self, paths: &AppPaths) -> Result<UnitSnapshot, ServiceError> {
        // Recognize the entire local file, not an impersonatable marker alone.
        let settings = match owned_settings(paths) {
            Ok(settings) => settings,
            Err(ServiceError::Conflict { reason }) => {
                return Ok(UnitSnapshot::unloaded(ServiceState::Conflict { reason }));
            }
            Err(error) => return Err(error),
        };
        self.manager()?;
        let args = ["--user", "show", SHOW_PROPERTIES, UNIT].map(OsString::from);
        let output = self.runner.run(&self.systemctl, &args, COMMAND_TIMEOUT)?;
        let props = parse_show(&output.stdout);
        let missing = props.as_ref().is_some_and(|p| {
            p.get("LoadState") == Some(&"not-found")
                && p.get("FragmentPath") == Some(&"")
                && p.get("ActiveState") == Some(&"inactive")
                && p.get("UnitFileState") == Some(&"")
        });
        if !output.status.success() {
            if missing && output.status.code() == Some(1) {
                // A structured missing-unit reply must not conceal a failed bus.
                self.manager()?;
            } else {
                checked_output(&self.systemctl, &args, output)?;
                unreachable!();
            }
        }
        if missing {
            return Ok(UnitSnapshot::unloaded(if settings.is_some() {
                ServiceState::Owned {
                    enabled: false,
                    running: false,
                }
            } else {
                ServiceState::Absent
            }));
        }
        let result = (|| {
            let props =
                props.ok_or_else(|| conflict("malformed or duplicate systemctl properties"))?;
            let settings = settings.ok_or_else(|| conflict("loaded unit has no owned local file; select the correct XDG_CONFIG_HOME profile"))?;
            if props.get("LoadState") != Some(&"loaded")
                || props.get("FragmentPath").map(Path::new) != Some(paths.service_file.as_path())
            {
                return Err(conflict(
                    "masked, foreign or unloaded unit; check XDG_CONFIG_HOME and FragmentPath",
                ));
            }
            let enabled = match props.get("UnitFileState").copied() {
                Some("enabled") => true,
                Some("enabled-runtime") => {
                    return Err(conflict(
                        "enabled-runtime is unsupported: refusing to make temporary autostart permanent",
                    ));
                }
                Some("disabled") => false,
                _ => return Err(conflict("unrecognized or foreign UnitFileState")),
            };
            let running = match props.get("ActiveState").copied() {
                Some("active" | "activating" | "reloading" | "deactivating") => true,
                Some("inactive" | "failed") => false,
                _ => return Err(conflict("unrecognized ActiveState")),
            };
            for (name, expected) in [
                ("DropInPaths", ""),
                ("Type", "notify"),
                ("NotifyAccess", "main"),
                ("KillMode", "mixed"),
                ("TimeoutStartUSec", "15s"),
                ("TimeoutStopUSec", "10s"),
                ("Restart", "on-failure"),
                ("RestartUSec", "5s"),
            ] {
                if props.get(name).copied() != Some(expected) {
                    return Err(conflict(format!(
                        "effective {name} differs from managed unit (drop-ins are unsupported)"
                    )));
                }
            }
            if props.get("WorkingDirectory").map(Path::new) != Some(paths.home.as_path()) {
                return Err(conflict(
                    "effective WorkingDirectory differs from managed unit",
                ));
            }
            // The single-value query must be precisely one path, no extra lines.
            let fragment_args =
                ["--user", "show", "--property=FragmentPath", "--value", UNIT].map(OsString::from);
            let fragment = self.checked(&self.systemctl, &fragment_args)?;
            let fragment = std::str::from_utf8(&fragment.stdout)
                .ok()
                .and_then(|text| text.strip_suffix('\n'));
            if fragment.map(Path::new) != Some(paths.service_file.as_path()) {
                return Err(conflict("effective FragmentPath is not the owned unit"));
            }
            self.verify_exec(paths, &settings)?;
            // `activating` includes the auto-restart delay. Preserve that state
            // for rollback and cancel pending restarts, but require a current
            // main process before waiting for a lock handoff.
            let has_main_pid = props
                .get("MainPID")
                .and_then(|value| value.parse::<i32>().ok())
                .is_some_and(|pid| pid > 0);
            Ok(UnitSnapshot {
                state: ServiceState::Owned { enabled, running },
                loaded: true,
                has_main_pid,
            })
        })();
        match result {
            Ok(snapshot) => Ok(snapshot),
            Err(ServiceError::Conflict { reason }) => {
                Ok(UnitSnapshot::unloaded(ServiceState::Conflict { reason }))
            }
            Err(error) => Err(error),
        }
    }

    fn verify_exec(&self, paths: &AppPaths, settings: &Settings) -> Result<(), ServiceError> {
        // v249 dbus-service.c exposes ExecStartEx via the extended-command
        // vtable in dbus-execute.h: a(sasasttttuii). dbus-execute.c serializes
        // path, argv, flags string array, then timestamps/pid/code/status.
        // Unlike legacy ExecStart's ignore-failure bool, these flags prove ':'
        // is effective; stored argv alone does not prevent later $ expansion.
        let commands: Vec<Vec<Value>> = property(
            &self.bus_property(
                UNIT_OBJECT,
                "org.freedesktop.systemd1.Service",
                "ExecStartEx",
            )?,
            "a(sasasttttuii)",
        )?;
        let port = settings.port.to_string();
        let expected = [
            path_text(&paths.installed_binary)?,
            "serve",
            "--port",
            &port,
            "--config-dir",
            path_text(&paths.config_dir)?,
            "--data-dir",
            path_text(&paths.data_dir)?,
            "--state-dir",
            path_text(&paths.state_dir)?,
            "--ssh-program",
            path_text(&settings.ssh)?,
        ];
        if commands.len() != 1
            || commands[0].len() != 10
            || !exec_word_matches(&commands[0][0], expected[0])
            || !commands[0][1].as_array().is_some_and(|argv| {
                argv.len() == expected.len()
                    && argv
                        .iter()
                        .zip(expected)
                        .all(|(arg, word)| exec_word_matches(arg, word))
            })
            || commands[0][2] != serde_json::json!(["no-env-expand"])
        {
            return Err(conflict(
                "effective ExecStartEx program/argv/flags differs from managed unit",
            ));
        }
        Ok(())
    }

    fn action(
        &self,
        paths: &AppPaths,
        verb: &str,
        require_loaded: bool,
    ) -> Result<UnitSnapshot, ServiceError> {
        self.profile(paths)?;
        let snapshot = self.snapshot(paths)?;
        match snapshot.state {
            ServiceState::Conflict { reason } => return Err(ServiceError::Conflict { reason }),
            ServiceState::Absent if !require_loaded => return Ok(snapshot),
            ServiceState::Absent => return Err(conflict("managed unit is absent after reload")),
            _ => {}
        }
        if require_loaded && !snapshot.loaded {
            return Err(conflict("managed unit is not loaded after reload"));
        }
        if verb == "stop" && !snapshot.loaded {
            return Ok(snapshot);
        }
        let args = ["--user", verb, UNIT].map(OsString::from);
        // No --no-block: Type=notify's start job completes only after READY=1.
        self.checked(&self.systemctl, &args)?;
        Ok(snapshot)
    }
}

fn parse_show(bytes: &[u8]) -> Option<HashMap<&str, &str>> {
    let mut properties = HashMap::new();
    for line in std::str::from_utf8(bytes).ok()?.lines() {
        let (key, value) = line.split_once('=')?;
        if properties.insert(key, value).is_some() {
            return None;
        }
    }
    Some(properties)
}

// Older units retained redundant separators and `.` in their XDG bases.
// Recover only the spelling: never use paths from the file for filesystem I/O.
fn legacy_paths(paths: &AppPaths, text: &str) -> Option<AppPaths> {
    let mut assignments = text
        .lines()
        .filter_map(|line| line.strip_prefix("Environment="));
    let mut base = |prefix: &str| {
        // The renderer quotes backslashes and double quotes as in JSON, and
        // doubles literal percent signs. The full byte comparison below is final.
        let value: String = serde_json::from_str(assignments.next()?).ok()?;
        Some(PathBuf::from(
            value.strip_prefix(prefix)?.replace("%%", "%"),
        ))
    };
    let xdg = ResolvedXdg {
        config_home: base("XDG_CONFIG_HOME=")?,
        data_home: base("XDG_DATA_HOME=")?,
        state_home: base("XDG_STATE_HOME=")?,
    };
    if Some(&xdg) != paths.xdg.as_ref() {
        return None;
    }
    let legacy = crate::platform::paths::linux_from_resolved(paths.home.clone(), xdg, None).ok()?;
    (legacy == *paths).then_some(legacy)
}

fn owned_settings(paths: &AppPaths) -> Result<Option<Settings>, ServiceError> {
    let io_error = |source| ServiceError::Io {
        path: paths.service_file.clone(),
        source,
    };
    let metadata = match fs::symlink_metadata(&paths.service_file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error)),
    };
    let foreign = || {
        conflict(format!(
            "{} is not an owned, unchanged managed unit; check XDG_CONFIG_HOME",
            paths.service_file.display()
        ))
    };
    if !metadata.is_file()
        || metadata.uid() != crate::platform::user::effective_uid()
        || metadata.mode() & 0o022 != 0
    {
        return Err(foreign());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(&paths.service_file)
        .map_err(io_error)?;
    let opened = file.metadata().map_err(io_error)?;
    if opened.dev() != metadata.dev() || opened.ino() != metadata.ino() {
        return Err(foreign());
    }
    let mut bytes = Vec::new();
    file.take((OUTPUT_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() > OUTPUT_LIMIT {
        return Err(foreign());
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| foreign())?;
    let settings: Settings = serde_json::from_str(
        text.lines()
            .nth(1)
            .and_then(|line| line.strip_prefix("# Settings: "))
            .ok_or_else(foreign)?,
    )
    .map_err(|_| foreign())?;
    if systemd_unit::render_settings(paths, &settings)? != bytes {
        let legacy = legacy_paths(paths, text).ok_or_else(foreign)?;
        if systemd_unit::render_settings(&legacy, &settings)? != bytes {
            return Err(foreign());
        }
    }
    Ok(Some(settings))
}

impl ServiceManager for SystemdService {
    fn inspect(&self, paths: &AppPaths) -> Result<ServiceState, ServiceError> {
        self.snapshot(paths).map(|snapshot| snapshot.state)
    }
    fn preflight(&self, paths: &AppPaths) -> Result<(), ServiceError> {
        systemd_unit::render(paths, 8787, Path::new("/usr/bin/ssh"))?;
        self.profile(paths)?;
        match self.inspect(paths)? {
            ServiceState::Conflict { reason } => Err(ServiceError::Conflict { reason }),
            _ => Ok(()),
        }
    }
    fn render(&self, paths: &AppPaths, port: u16, ssh: &Path) -> Result<Vec<u8>, ServiceError> {
        systemd_unit::render(paths, port, ssh)
    }
    fn stop(&self, paths: &AppPaths) -> Result<StopOutcome, ServiceError> {
        let snapshot = self.action(paths, "stop", false)?;
        if !snapshot.has_main_pid {
            return Ok(StopOutcome::NotRunning);
        }
        Ok(StopOutcome::after_stop(snapshot.state))
    }
    fn enable(&self, paths: &AppPaths) -> Result<(), ServiceError> {
        self.action(paths, "enable", true).map(|_| ())
    }
    fn start(&self, paths: &AppPaths) -> Result<(), ServiceError> {
        self.action(paths, "start", true).map(|_| ())
    }
    fn disable(&self, paths: &AppPaths) -> Result<(), ServiceError> {
        self.action(paths, "disable", false).map(|_| ())
    }
    fn reload(&self) -> Result<(), ServiceError> {
        self.checked(&self.systemctl, &["--user".into(), "daemon-reload".into()])?;
        Ok(())
    }
    fn log_hint(&self, _paths: &AppPaths) -> String {
        format!("journalctl --user -u {UNIT} -f")
    }
}

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;
