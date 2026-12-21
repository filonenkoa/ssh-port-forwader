use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::paths::{APP_NAME, AppPaths, LAUNCH_AGENT_LABEL, LogDestination, PathError};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinuxEnv {
    pub config_home: Option<OsString>,
    pub data_home: Option<OsString>,
    pub state_home: Option<OsString>,
}

impl LinuxEnv {
    pub fn from_env() -> Self {
        Self {
            config_home: std::env::var_os("XDG_CONFIG_HOME"),
            data_home: std::env::var_os("XDG_DATA_HOME"),
            state_home: std::env::var_os("XDG_STATE_HOME"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedXdg {
    pub config_home: PathBuf,
    pub data_home: PathBuf,
    pub state_home: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServePaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
}

pub(crate) fn for_macos(home: &Path) -> AppPaths {
    let data_dir = home.join("Library/Application Support").join(APP_NAME);
    let bin_dir = data_dir.join("bin");

    AppPaths {
        home: home.to_path_buf(),
        config_dir: data_dir.clone(),
        config_file: data_dir.join("config.json"),
        installed_binary: bin_dir.join(APP_NAME),
        bin_dir,
        state_dir: data_dir.clone(),
        ssh_config_file: data_dir.join("ssh_config.sanitized"),
        data_dir,
        service_file: home
            .join("Library/LaunchAgents")
            .join(format!("{LAUNCH_AGENT_LABEL}.plist")),
        log: LogDestination::File(home.join("Library/Logs").join(format!("{APP_NAME}.log"))),
        xdg: None,
    }
}

pub(crate) fn for_linux(
    home: &Path,
    env: &LinuxEnv,
    overrides: Option<&ServePaths>,
) -> Result<AppPaths, PathError> {
    let home = normalized_path(home)?;
    let xdg = ResolvedXdg {
        config_home: resolve_xdg(&env.config_home, home.join(".config"))?,
        data_home: resolve_xdg(&env.data_home, home.join(".local/share"))?,
        state_home: resolve_xdg(&env.state_home, home.join(".local/state"))?,
    };
    linux_from_resolved(home, xdg, overrides)
}

pub(crate) fn linux_from_resolved(
    home: PathBuf,
    xdg: ResolvedXdg,
    overrides: Option<&ServePaths>,
) -> Result<AppPaths, PathError> {
    let roots = match overrides {
        Some(roots) => ServePaths {
            config_dir: normalized_path(&roots.config_dir)?,
            data_dir: normalized_path(&roots.data_dir)?,
            state_dir: normalized_path(&roots.state_dir)?,
        },
        None => ServePaths {
            config_dir: xdg.config_home.join(APP_NAME),
            data_dir: xdg.data_home.join(APP_NAME),
            state_dir: xdg.state_home.join(APP_NAME),
        },
    };
    let bin_dir = roots.data_dir.join("bin");
    let unit = format!("{APP_NAME}.service");

    Ok(AppPaths {
        home,
        config_file: roots.config_dir.join("config.json"),
        config_dir: roots.config_dir,
        installed_binary: bin_dir.join(APP_NAME),
        bin_dir,
        data_dir: roots.data_dir,
        ssh_config_file: roots.state_dir.join("ssh_config.sanitized"),
        state_dir: roots.state_dir,
        service_file: xdg.config_home.join("systemd/user").join(&unit),
        log: LogDestination::Journald { unit },
        xdg: Some(xdg),
    })
}

fn resolve_xdg(value: &Option<OsString>, default: PathBuf) -> Result<PathBuf, PathError> {
    let path = value
        .as_deref()
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .unwrap_or(&default);
    normalized_path(path)
}

fn normalized_path(path: &Path) -> Result<PathBuf, PathError> {
    if path.is_absolute()
        && path
            .to_str()
            .is_some_and(|value| !value.chars().any(char::is_control))
    {
        // Like Path equality, remove redundant separators and `.` but retain
        // `..`: its predecessor may be a symlink.
        Ok(path.components().collect())
    } else {
        Err(PathError::InvalidPath {
            path: path.to_path_buf(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use super::{LinuxEnv, ResolvedXdg, ServePaths};
    use crate::paths::{AppPaths, LogDestination};

    #[test]
    fn macos_paths_unchanged() {
        let home = Path::new("/Users/test");
        let p = AppPaths::for_home(home);

        assert_eq!(p.home, home);
        assert_eq!(
            p.config_file,
            home.join("Library/Application Support/ssh-port-forwarder/config.json")
        );
        assert_eq!(
            p.service_file,
            home.join("Library/LaunchAgents/dev.darkspire.ssh-port-forwarder.plist")
        );
        assert_eq!(p.config_dir, p.data_dir);
        assert_eq!(p.state_dir, p.data_dir);
        assert_eq!(
            p.installed_binary,
            home.join("Library/Application Support/ssh-port-forwarder/bin/ssh-port-forwarder")
        );
        assert_eq!(
            p.log,
            LogDestination::File(home.join("Library/Logs/ssh-port-forwarder.log"))
        );
        assert_eq!(p.xdg, None);
    }

    #[test]
    fn linux_xdg_defaults_and_invalid_fallback() {
        let home = Path::new("/home/test");
        for value in [
            None,
            Some(OsString::from("")),
            Some(OsString::from("relative")),
        ] {
            let env = LinuxEnv {
                config_home: value.clone(),
                data_home: value.clone(),
                state_home: value,
            };
            let p = AppPaths::for_linux(home, &env, None).expect("paths");

            assert_eq!(p.home, home);
            assert_eq!(
                p.config_file,
                home.join(".config/ssh-port-forwarder/config.json")
            );
            assert_eq!(p.data_dir, home.join(".local/share/ssh-port-forwarder"));
            assert_eq!(p.state_dir, home.join(".local/state/ssh-port-forwarder"));
            assert_eq!(p.bin_dir, home.join(".local/share/ssh-port-forwarder/bin"));
            assert_eq!(
                p.installed_binary,
                home.join(".local/share/ssh-port-forwarder/bin/ssh-port-forwarder")
            );
            assert_eq!(
                p.service_file,
                home.join(".config/systemd/user/ssh-port-forwarder.service")
            );
            assert_eq!(
                p.log,
                LogDestination::Journald {
                    unit: "ssh-port-forwarder.service".into()
                }
            );
            assert_eq!(
                p.xdg,
                Some(ResolvedXdg {
                    config_home: home.join(".config"),
                    data_home: home.join(".local/share"),
                    state_home: home.join(".local/state"),
                })
            );
        }
    }

    #[test]
    fn linux_custom_xdg_roots() {
        let env = LinuxEnv {
            config_home: Some("/custom/config".into()),
            data_home: Some("/custom/data".into()),
            state_home: Some("/custom/state".into()),
        };
        let p = AppPaths::for_linux(Path::new("/home/test"), &env, None).expect("paths");

        assert_eq!(p.config_dir, Path::new("/custom/config/ssh-port-forwarder"));
        assert_eq!(p.data_dir, Path::new("/custom/data/ssh-port-forwarder"));
        assert_eq!(p.state_dir, Path::new("/custom/state/ssh-port-forwarder"));
        assert_eq!(
            p.service_file,
            Path::new("/custom/config/systemd/user/ssh-port-forwarder.service")
        );
        assert_eq!(
            p.xdg,
            Some(ResolvedXdg {
                config_home: "/custom/config".into(),
                data_home: "/custom/data".into(),
                state_home: "/custom/state".into(),
            })
        );
    }

    #[test]
    fn linux_explicit_roots_preserve_parent_components() {
        let roots = ServePaths {
            config_dir: "/fixed//./config/".into(),
            data_dir: "/fixed//link/../data".into(),
            state_dir: "/fixed/./state".into(),
        };
        let p = AppPaths::for_linux(
            Path::new("/home//./test"),
            &LinuxEnv::default(),
            Some(&roots),
        )
        .unwrap();
        assert_eq!(p.home.as_os_str(), "/home/test");
        assert_eq!(p.config_dir.as_os_str(), "/fixed/config");
        assert_eq!(p.data_dir.as_os_str(), "/fixed/link/../data");
        assert_eq!(p.state_dir.as_os_str(), "/fixed/state");
    }

    #[test]
    fn explicit_roots_override_all_xdg() {
        let env = LinuxEnv {
            config_home: Some("/xdg/config".into()),
            data_home: Some("/xdg/data".into()),
            state_home: Some("/xdg/state".into()),
        };
        let overrides = ServePaths {
            config_dir: "/fixed/config".into(),
            data_dir: "/fixed/data".into(),
            state_dir: "/fixed/state".into(),
        };
        let p =
            AppPaths::for_linux(Path::new("/home/test"), &env, Some(&overrides)).expect("paths");

        assert_eq!(p.config_dir, overrides.config_dir);
        assert_eq!(p.data_dir, overrides.data_dir);
        assert_eq!(p.state_dir, overrides.state_dir);
        assert_eq!(p.config_file, Path::new("/fixed/config/config.json"));
        assert_eq!(
            p.installed_binary,
            Path::new("/fixed/data/bin/ssh-port-forwarder")
        );
        assert_eq!(
            p.ssh_config_file,
            Path::new("/fixed/state/ssh_config.sanitized")
        );
        assert_eq!(
            p.service_file,
            Path::new("/xdg/config/systemd/user/ssh-port-forwarder.service")
        );
        assert_eq!(
            p.xdg.expect("resolved XDG").config_home,
            Path::new("/xdg/config")
        );
    }

    #[test]
    fn sanitized_output_keeps_macos_filename() {
        let home = Path::new("/home/test");
        let mac = AppPaths::for_home(home);
        let linux = AppPaths::for_linux(home, &LinuxEnv::default(), None).expect("paths");

        assert_eq!(
            mac.ssh_config_file,
            home.join("Library/Application Support/ssh-port-forwarder/ssh_config.sanitized")
        );
        assert_eq!(
            linux.ssh_config_file,
            home.join(".local/state/ssh-port-forwarder/ssh_config.sanitized")
        );
    }

    #[test]
    fn nonabsolute_overrides_rejected() {
        for invalid in ["", "relative"] {
            for index in 0..3 {
                let mut roots = [
                    PathBuf::from("/config"),
                    PathBuf::from("/data"),
                    PathBuf::from("/state"),
                ];
                roots[index] = invalid.into();
                let [config_dir, data_dir, state_dir] = roots;
                let overrides = ServePaths {
                    config_dir,
                    data_dir,
                    state_dir,
                };
                assert!(
                    AppPaths::for_linux(
                        Path::new("/home/test"),
                        &LinuxEnv::default(),
                        Some(&overrides)
                    )
                    .is_err()
                );
            }
        }
    }

    #[test]
    fn unsupported_unit_paths_rejected() {
        use std::os::unix::ffi::OsStringExt;

        for invalid in [
            OsString::from("/bad\0path"),
            OsString::from("/bad\npath"),
            OsString::from("/bad\rpath"),
            OsString::from("/bad\tpath"),
            OsString::from_vec(b"/bad\xffpath".to_vec()),
        ] {
            let home = Path::new("/home/test");
            for index in 0..3 {
                let mut values = [None, None, None];
                values[index] = Some(invalid.clone());
                let [config_home, data_home, state_home] = values;
                let env = LinuxEnv {
                    config_home,
                    data_home,
                    state_home,
                };
                assert!(AppPaths::for_linux(home, &env, None).is_err());

                let mut roots = [
                    PathBuf::from("/config"),
                    PathBuf::from("/data"),
                    PathBuf::from("/state"),
                ];
                roots[index] = invalid.clone().into();
                let [config_dir, data_dir, state_dir] = roots;
                let overrides = ServePaths {
                    config_dir,
                    data_dir,
                    state_dir,
                };
                assert!(AppPaths::for_linux(home, &LinuxEnv::default(), Some(&overrides)).is_err());
            }
        }
    }

    #[test]
    fn linux_home_must_be_absolute_and_unit_safe() {
        for home in ["", "relative", "/bad\nhome"] {
            assert!(AppPaths::for_linux(Path::new(home), &LinuxEnv::default(), None).is_err());
        }
    }
}
