use clap::{Parser, Subcommand};
use std::path::PathBuf;

/// Lightweight macOS and Linux WebUI service for SSH local port forwarding.
#[derive(Debug, Parser)]
#[command(name = "ssh-port-forwarder", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the service in the foreground.
    Serve {
        /// Loopback port for the WebUI.
        #[arg(long, default_value_t = 8787, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        #[arg(long, hide = true, requires_all = ["data_dir", "state_dir"])]
        config_dir: Option<PathBuf>,
        #[arg(long, hide = true, requires_all = ["config_dir", "state_dir"])]
        data_dir: Option<PathBuf>,
        #[arg(long, hide = true, requires_all = ["config_dir", "data_dir"])]
        state_dir: Option<PathBuf>,
        #[arg(long, hide = true)]
        ssh_program: Option<PathBuf>,
    },
    /// Install the binary and a user service, then start the service.
    Install {
        /// Loopback port for the WebUI.
        #[arg(long, default_value_t = 8787, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Stop and remove the user service and installed binary.
    Uninstall {
        /// Also remove saved configuration and logs.
        #[arg(long)]
        purge: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::{Cli, Command};
    use clap::Parser;
    use clap::error::ErrorKind;

    #[test]
    fn parses_serve_port() {
        let cli = Cli::try_parse_from(["ssh-port-forwarder", "serve", "--port", "9000"]).unwrap();

        assert!(matches!(cli.command, Command::Serve { port: 9000, .. }));
    }

    #[test]
    fn parses_install_default_port() {
        let cli = Cli::try_parse_from(["ssh-port-forwarder", "install"]).unwrap();

        assert!(matches!(cli.command, Command::Install { port: 8787 }));
    }

    #[test]
    fn parses_uninstall_purge() {
        let cli = Cli::try_parse_from(["ssh-port-forwarder", "uninstall", "--purge"]).unwrap();

        assert!(matches!(cli.command, Command::Uninstall { purge: true }));
    }

    #[test]
    fn reports_version() {
        let error =
            Cli::try_parse_from(["ssh-port-forwarder", "--version"]).expect_err("version exits");

        assert_eq!(error.kind(), ErrorKind::DisplayVersion);
    }

    #[test]
    fn port_zero_rejected() {
        for command in ["install", "serve"] {
            assert!(Cli::try_parse_from(["app", command, "--port", "0"]).is_err());
        }
    }

    #[test]
    fn partial_serve_overrides_rejected() {
        for args in [
            vec!["app", "serve", "--config-dir", "/config"],
            vec![
                "app",
                "serve",
                "--data-dir",
                "/data",
                "--state-dir",
                "/state",
            ],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn complete_overrides_accepted() {
        assert!(
            Cli::try_parse_from([
                "app",
                "serve",
                "--config-dir",
                "/config",
                "--data-dir",
                "/data",
                "--state-dir",
                "/state",
                "--ssh-program",
                "/usr/bin/ssh",
            ])
            .is_ok()
        );
    }
}
