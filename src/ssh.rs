use std::path::{Path, PathBuf};

use crate::model::{Tunnel, format_forward_spec};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Transient,
    Fatal,
}

pub fn build_ssh_spec(tunnel: &Tunnel, program: &Path, ssh_config: Option<&Path>) -> SshSpec {
    let mut args = vec!["-N".to_string()];

    if let Some(ssh_config) = ssh_config {
        args.push("-F".to_string());
        args.push(ssh_config.to_string_lossy().into_owned());
    }

    args.extend([
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "ExitOnForwardFailure=yes".to_string(),
        "-o".to_string(),
        "ConnectTimeout=10".to_string(),
        "-o".to_string(),
        "ServerAliveInterval=15".to_string(),
        "-o".to_string(),
        "ServerAliveCountMax=3".to_string(),
        "-o".to_string(),
        "TCPKeepAlive=yes".to_string(),
        "-o".to_string(),
        "ForkAfterAuthentication=no".to_string(),
        "-o".to_string(),
        "ControlMaster=no".to_string(),
        "-o".to_string(),
        "ControlPath=none".to_string(),
        "-o".to_string(),
        "ControlPersist=no".to_string(),
    ]);

    if let Some(port) = tunnel.ssh_port {
        args.push("-p".to_string());
        args.push(port.to_string());
    }
    if let Some(user) = &tunnel.ssh_user {
        args.push("-l".to_string());
        args.push(user.clone());
    }
    if let Some(identity_file) = &tunnel.identity_file {
        args.push("-i".to_string());
        args.push(identity_file.clone());
    }

    args.push("-L".to_string());
    args.push(format_forward_spec(
        &tunnel.local_bind,
        tunnel.local_port,
        &tunnel.remote_host,
        tunnel.remote_port,
    ));
    args.push(tunnel.ssh_host.clone());

    SshSpec {
        program: program.to_path_buf(),
        args,
    }
}

pub fn classify_ssh_error(lines: &[String]) -> ErrorKind {
    if lines.iter().any(|line| is_fatal_line(line)) {
        ErrorKind::Fatal
    } else {
        ErrorKind::Transient
    }
}

pub(crate) fn is_fatal_line(line: &str) -> bool {
    const FATAL_PATTERNS: &[&str] = &[
        "address already in use",
        "cannot listen to port",
        "permission denied",
        "host key verification failed",
        "remote host identification has changed",
        "bad configuration option",
        "unknown option",
        "load key",
        "invalid format",
        "no supported authentication methods",
        "too many authentication failures",
        "invalid user",
        "no matching host key type found",
    ];

    let text = line.to_ascii_lowercase();
    FATAL_PATTERNS.iter().any(|pattern| text.contains(pattern))
}

#[cfg(test)]
mod tests {
    use super::{ErrorKind, build_ssh_spec, classify_ssh_error};
    use crate::model::Tunnel;
    use std::path::Path;
    use uuid::Uuid;

    fn tunnel() -> Tunnel {
        Tunnel {
            id: Uuid::new_v4(),
            name: "test".to_string(),
            enabled: true,
            ssh_host: "demo".to_string(),
            ssh_user: None,
            ssh_port: None,
            identity_file: None,
            local_bind: "127.0.0.1".to_string(),
            local_port: 5901,
            remote_host: "localhost".to_string(),
            remote_port: 5901,
        }
    }

    #[test]
    fn ssh_stays_in_foreground() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        std::fs::write(&config, "ForkAfterAuthentication yes\nControlMaster auto\nControlPath /dev/null\nControlPersist yes\n").unwrap();
        let spec = build_ssh_spec(&tunnel(), Path::new("ssh"), Some(&config));
        let result = std::process::Command::new(spec.program)
            .arg("-G")
            .args(spec.args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let effective = String::from_utf8(result.stdout).unwrap();
        for expected in ["forkafterauthentication no", "controlpersist no"] {
            assert!(
                effective.lines().any(|line| line == expected),
                "missing {expected}"
            );
        }
        assert!(
            effective
                .lines()
                .any(|line| matches!(line, "controlmaster false" | "controlmaster no"))
        );
        assert!(
            !effective
                .lines()
                .any(|line| line.starts_with("controlpath ") && line != "controlpath none")
        );
    }

    #[test]
    fn builds_minimal_ssh_arguments() {
        let spec = build_ssh_spec(&tunnel(), Path::new("/usr/bin/ssh"), None);

        assert_eq!(spec.program, Path::new("/usr/bin/ssh"));
        assert_eq!(
            spec.args,
            vec![
                "-N",
                "-o",
                "BatchMode=yes",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                "TCPKeepAlive=yes",
                "-o",
                "ForkAfterAuthentication=no",
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=none",
                "-o",
                "ControlPersist=no",
                "-L",
                "127.0.0.1:5901:localhost:5901",
                "demo",
            ]
        );
        assert!(
            !spec
                .args
                .iter()
                .any(|arg| arg.contains("ClearAllForwardings"))
        );
    }

    #[test]
    fn passes_generated_config_before_other_options() {
        let config =
            Path::new("/Users/test/Library/Application Support/ssh-port-forwarder/ssh_config");

        let spec = build_ssh_spec(&tunnel(), Path::new("/usr/bin/ssh"), Some(config));

        assert_eq!(
            spec.args[..4],
            [
                "-N".to_string(),
                "-F".to_string(),
                config.to_string_lossy().into_owned(),
                "-o".to_string(),
            ]
        );
        assert_eq!(spec.args.last().map(String::as_str), Some("demo"));
    }

    #[test]
    fn includes_optional_ssh_parameters_in_order() {
        let mut tunnel = tunnel();
        tunnel.ssh_user = Some("demo.user".to_string());
        tunnel.ssh_port = Some(2222);
        tunnel.identity_file = Some("/Users/test/.ssh/id_ed25519".to_string());

        let spec = build_ssh_spec(&tunnel, Path::new("/usr/bin/ssh"), None);

        assert_eq!(
            spec.args,
            vec![
                "-N",
                "-o",
                "BatchMode=yes",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                "TCPKeepAlive=yes",
                "-o",
                "ForkAfterAuthentication=no",
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=none",
                "-o",
                "ControlPersist=no",
                "-p",
                "2222",
                "-l",
                "demo.user",
                "-i",
                "/Users/test/.ssh/id_ed25519",
                "-L",
                "127.0.0.1:5901:localhost:5901",
                "demo",
            ]
        );
        assert_eq!(spec.args.last().map(String::as_str), Some("demo"));
    }

    #[test]
    fn classifies_transient_errors() {
        for line in [
            "ssh: connect to host example.com port 22: Connection refused",
            "ssh: Could not resolve hostname example.com",
            "ssh: connect to host example.com port 22: Connection timed out",
        ] {
            assert_eq!(
                classify_ssh_error(&[line.to_string()]),
                ErrorKind::Transient,
                "{line}"
            );
        }
        assert_eq!(classify_ssh_error(&[]), ErrorKind::Transient);
    }

    #[test]
    fn classifies_fatal_errors() {
        for line in [
            "bind [127.0.0.1]:5901: Address already in use",
            "Permission denied (publickey).",
            "Host key verification failed.",
            "Bad configuration option: invalid-option",
            "Load key \"/tmp/key\": invalid format",
        ] {
            assert_eq!(
                classify_ssh_error(&[line.to_string()]),
                ErrorKind::Fatal,
                "{line}"
            );
        }
    }

    #[test]
    fn fatal_pattern_wins_over_transient() {
        let lines = vec![
            "Connection refused".to_string(),
            "bind [127.0.0.1]:5901: Address already in use".to_string(),
        ];

        assert_eq!(classify_ssh_error(&lines), ErrorKind::Fatal);
    }
}
