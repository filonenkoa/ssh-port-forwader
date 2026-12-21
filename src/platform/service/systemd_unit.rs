use std::path::Path;

use serde::{Deserialize, Serialize};

use super::ServiceError;
use crate::paths::AppPaths;

#[derive(Serialize, Deserialize)]
pub(super) struct Settings {
    pub port: u16,
    pub ssh: std::path::PathBuf,
}

pub fn render(paths: &AppPaths, port: u16, ssh: &Path) -> Result<Vec<u8>, ServiceError> {
    let settings = Settings {
        port,
        ssh: ssh.components().collect(),
    };
    render_settings(paths, &settings)
}

// For ownership, reproduce the stored spelling in both Settings and ExecStart.
// New publications always go through render() above.
pub(super) fn render_settings(
    paths: &AppPaths,
    settings: &Settings,
) -> Result<Vec<u8>, ServiceError> {
    let port = settings.port;
    if port == 0 {
        return Err(conflict("port must be 1..65535"));
    }
    let xdg = paths
        .xdg
        .as_ref()
        .ok_or_else(|| conflict("Linux XDG paths required"))?;
    // Validate even paths not interpolated below, before a coordinator publishes.
    for path in [
        &paths.home,
        &paths.config_file,
        &paths.bin_dir,
        &paths.ssh_config_file,
        &paths.service_file,
    ] {
        path_text(path)?;
    }
    let ssh = exec_word(&settings.ssh)?;
    let settings =
        serde_json::to_string(settings).map_err(|_| conflict("invalid unit settings"))?;
    let binary = executable(&paths.installed_binary)?;
    let config = exec_word(&paths.config_dir)?;
    let data = exec_word(&paths.data_dir)?;
    let state = exec_word(&paths.state_dir)?;
    let config_env = environment("XDG_CONFIG_HOME", &xdg.config_home)?;
    let data_env = environment("XDG_DATA_HOME", &xdg.data_home)?;
    let state_env = environment("XDG_STATE_HOME", &xdg.state_home)?;
    let env_file = environment_file(&paths.config_dir.join("environment"))?;
    // ':' disables systemd's $VAR/${VAR} argv expansion, including argv[0].
    // Neither a shell nor the manager environment can reinterpret these words.
    Ok(format!(
        "# Managed by ssh-port-forwarder\n# Settings: {settings}\n\
         [Unit]\nDescription=SSH Port Forwarder\n\n\
         [Service]\nType=notify\nNotifyAccess=main\nWorkingDirectory=%h\n\
         ExecStart=:{binary} serve --port {port} --config-dir {config} --data-dir {data} --state-dir {state} --ssh-program {ssh}\n\
         Environment={config_env}\nEnvironment={data_env}\nEnvironment={state_env}\n\
         EnvironmentFile=-{env_file}\nRestart=on-failure\nRestartSec=5\n\
         TimeoutStartSec=15\nTimeoutStopSec=10\nKillMode=mixed\n\
         StandardOutput=journal\nStandardError=journal\n\n[Install]\nWantedBy=default.target\n"
    ).into_bytes())
}

pub(super) fn conflict(reason: impl Into<String>) -> ServiceError {
    ServiceError::Conflict {
        reason: reason.into(),
    }
}

pub(super) fn path_text(path: &Path) -> Result<&str, ServiceError> {
    path.to_str()
        .filter(|text| path.is_absolute() && !text.chars().any(char::is_control))
        .ok_or_else(|| conflict(format!("unsupported absolute UTF-8 unit path: {path:?}")))
}

fn quoted(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
    )
}

fn exec_word(path: &Path) -> Result<String, ServiceError> {
    Ok(quoted(path_text(path)?))
}

fn executable(path: &Path) -> Result<String, ServiceError> {
    let text = path_text(path)?;
    // systemd v255 config_parse_exec() applies string_is_safe() after
    // unquoting argv[0]: quotes/backslashes cannot be made valid by escaping.
    // https://github.com/systemd/systemd/blob/v255/src/core/load-fragment.c#L949
    if text.contains(['"', '\'', '\\']) {
        return Err(conflict(
            "quotes or backslashes in systemd executable path are unsupported",
        ));
    }
    Ok(quoted(text))
}

fn environment(name: &str, path: &Path) -> Result<String, ServiceError> {
    // Environment= has specifier expansion, but no dollar expansion.
    Ok(quoted(&format!("{name}={}", path_text(path)?)))
}

fn environment_file(path: &Path) -> Result<String, ServiceError> {
    let text = path_text(path)?;
    // EnvironmentFile= expands glob patterns after unquoting. Refuse them;
    // quoting or shell-style backslash escaping cannot make them literal.
    if text.contains(['*', '?', '[', ']', '"', '\'', '\\']) {
        return Err(conflict(
            "glob, quote or backslash characters in EnvironmentFile path are unsupported",
        ));
    }
    // This directive takes a single path, not an ExecStart/Environment word
    // list. Preserve spaces and '$' literally; only specifiers are expanded.
    // Refuse ambiguous quoting/backslash syntax instead of shell-quoting it.
    Ok(text.replace('%', "%%"))
}
