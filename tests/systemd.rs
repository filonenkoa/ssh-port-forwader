use std::path::Path;

use ssh_port_forwarder::paths::{AppPaths, LinuxEnv};
use ssh_port_forwarder::platform::service::systemd_unit;

fn paths(home: &str) -> AppPaths {
    AppPaths::for_linux(Path::new(home), &LinuxEnv::default(), None).unwrap()
}

#[test]
fn renders_default_notify_unit() {
    let unit = systemd_unit::render(&paths("/home/test"), 8787, Path::new("/usr/bin/ssh")).unwrap();
    assert_eq!(unit, include_bytes!("fixtures/systemd/default.service"));
    let unit = String::from_utf8(unit).unwrap();
    assert!(unit.contains("Type=notify\nNotifyAccess=main\n"));
    assert!(unit.contains("TimeoutStartSec=15\nTimeoutStopSec=10\nKillMode=mixed\n"));
    assert!(unit.contains("WantedBy=default.target"));
    assert!(!unit.contains("PassEnvironment="));
}

#[test]
fn normalize_separators_without_collapsing_parent() {
    let env = LinuxEnv {
        config_home: Some("/custom//./config/".into()),
        data_home: Some("/custom//link/.././data".into()),
        state_home: None,
    };
    let p = AppPaths::for_linux(Path::new("/home//./test"), &env, None).unwrap();
    let unit = String::from_utf8(
        systemd_unit::render(&p, 8787, Path::new("/tools//./link/../ssh")).unwrap(),
    )
    .unwrap();
    assert!(!unit.contains("//") && !unit.contains("/./"), "{unit}");
    for expected in [
        "ExecStart=:\"/custom/link/../data/ssh-port-forwarder/bin/ssh-port-forwarder\"",
        "--config-dir \"/custom/config/ssh-port-forwarder\"",
        "--data-dir \"/custom/link/../data/ssh-port-forwarder\"",
        "--state-dir \"/home/test/.local/state/ssh-port-forwarder\"",
        "--ssh-program \"/tools/link/../ssh\"",
        "Environment=\"XDG_CONFIG_HOME=/custom/config\"",
    ] {
        assert!(unit.contains(expected), "{unit}");
    }
}

#[test]
fn all_default_xdg_values_are_written() {
    let unit = String::from_utf8(
        systemd_unit::render(&paths("/home/test"), 8787, Path::new("/usr/bin/ssh")).unwrap(),
    )
    .unwrap();
    for assignment in [
        "Environment=\"XDG_CONFIG_HOME=/home/test/.config\"",
        "Environment=\"XDG_DATA_HOME=/home/test/.local/share\"",
        "Environment=\"XDG_STATE_HOME=/home/test/.local/state\"",
    ] {
        assert!(unit.contains(assignment), "{unit}");
    }
}

#[test]
fn environment_file_cannot_change_pinned_paths() {
    let unit = String::from_utf8(
        systemd_unit::render(&paths("/home/test"), 8787, Path::new("/usr/bin/ssh")).unwrap(),
    )
    .unwrap();
    assert!(unit.contains("--config-dir \"/home/test/.config/ssh-port-forwarder\" --data-dir \"/home/test/.local/share/ssh-port-forwarder\" --state-dir \"/home/test/.local/state/ssh-port-forwarder\" --ssh-program \"/usr/bin/ssh\""));
    assert!(unit.contains("EnvironmentFile=-/home/test/.config/ssh-port-forwarder/environment\n"));
}

#[test]
fn serializes_paths_as_data_not_shell() {
    let mut p = paths("/home/space % $");
    p.data_dir = Path::new("/data/space % $ \"quote\" \\back").to_owned();
    let unit =
        String::from_utf8(systemd_unit::render(&p, 42, Path::new("/tools/$ssh% \"\\")).unwrap())
            .unwrap();
    assert!(unit.contains("\"/tools/$ssh%% \\\"\\\\\""), "{unit}");
    assert!(unit.contains("ExecStart=:"), "{unit}");
    assert!(
        unit.contains("--data-dir \"/data/space %% $ \\\"quote\\\" \\\\back\""),
        "{unit}"
    );
    assert!(
        unit.contains("Environment=\"XDG_CONFIG_HOME=/home/space %% $/.config\""),
        "{unit}"
    );
    assert!(
        unit.contains("EnvironmentFile=-/home/space %% $/.config/ssh-port-forwarder/environment\n"),
        "{unit}"
    );
}

#[test]
fn rejects_unsupported_executable_characters_before_publication() {
    for executable in [
        "/bin/double\"quote",
        "/bin/single'quote",
        "/bin/back\\slash",
    ] {
        let mut p = paths("/home/test");
        p.installed_binary = executable.into();
        assert!(
            systemd_unit::render(&p, 8787, Path::new("/usr/bin/ssh")).is_err(),
            "{executable}"
        );
    }
}

#[test]
fn rejects_environment_file_globs_and_invalid_paths_before_publish() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    for home in [
        "/home/*",
        "/home/?",
        "/home/[abc]",
        "/home/quote\"",
        "/home/back\\slash",
    ] {
        assert!(systemd_unit::render(&paths(home), 8787, Path::new("/usr/bin/ssh")).is_err());
    }
    for bad in [
        OsString::from("/bad\nssh"),
        OsString::from("/bad\rssh"),
        OsString::from_vec(b"/bad\xffssh".to_vec()),
        OsString::from("relative"),
    ] {
        assert!(systemd_unit::render(&paths("/home/test"), 8787, Path::new(&bad)).is_err());
    }
    assert!(systemd_unit::render(&paths("/home/test"), 0, Path::new("/usr/bin/ssh")).is_err());
}

#[test]
#[ignore = "requires native systemd-analyze; absence is a failure, not a skip"]
fn verify_rendered_units() {
    use ssh_port_forwarder::platform::service::command::COMMAND_TIMEOUT;
    use ssh_port_forwarder::platform::service::{CommandRunner, RealCommandRunner};
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    for (index, suffix) in ["normal", "space % $"].into_iter().enumerate() {
        let home = temp.path().join(suffix);
        let env = if index == 0 {
            LinuxEnv::default()
        } else {
            LinuxEnv {
                // Ordinary --state-dir/XDG_STATE_HOME may contain characters
                // that systemd forbids in its executable path.
                state_home: Some(home.join("state \"quote\" \\back").into_os_string()),
                ..Default::default()
            }
        };
        let p = AppPaths::for_linux(&home, &env, None).unwrap();
        std::fs::create_dir_all(p.installed_binary.parent().unwrap()).unwrap();
        std::fs::write(&p.installed_binary, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&p.installed_binary, std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let unit_file = temp.path().join(format!("fixture{index}.service"));
        std::fs::write(
            &unit_file,
            systemd_unit::render(&p, 8787, Path::new("/usr/bin/ssh")).unwrap(),
        )
        .unwrap();
        std::fs::set_permissions(&unit_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        // Offline parser only: no user manager or user bus is needed. Reuse
        // bounded supervision (30 seconds, 64 KiB per stream, LC_ALL=C).
        let output = RealCommandRunner
            .run(
                Path::new("systemd-analyze"),
                &["verify".into(), unit_file.into_os_string()],
                COMMAND_TIMEOUT,
            )
            .expect("systemd-analyze must be installed");
        assert!(
            output.status.success(),
            "{:?}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
