use clap::Parser;
use ssh_port_forwarder::cli::{Cli, Command};
use ssh_port_forwarder::paths::{AppPaths, ServePaths};
use ssh_port_forwarder::platform::{instance::ControlPaths, service, ssh, user};
use ssh_port_forwarder::{install, web};

type CliError = Box<dyn std::error::Error + Send + Sync>;

fn main() {
    let cli = Cli::parse();
    let context = match &cli.command {
        Command::Install { .. } => "не удалось установить сервис: ",
        Command::Uninstall { .. } => "не удалось удалить сервис: ",
        Command::Serve { .. } => "",
    };
    if let Err(error) = run(cli) {
        eprintln!("ssh-port-forwarder: {context}{error}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<(), CliError> {
    // Actual effective UID, before discovery, tools, or any production operation.
    user::validate_uid(user::effective_uid())?;
    dispatch(cli, administer)
}

// Keep the production scheduling boundary testable without native service tools.
fn dispatch(
    cli: Cli,
    administrative: impl FnOnce(Command) -> Result<(), CliError>,
) -> Result<(), CliError> {
    match cli.command {
        Command::Serve {
            port,
            config_dir,
            data_dir,
            state_dir,
            ssh_program,
        } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "ssh_port_forwarder=info".into()),
                )
                .init();
            let overrides = match (config_dir, data_dir, state_dir) {
                (Some(config_dir), Some(data_dir), Some(state_dir)) => Some(ServePaths {
                    config_dir,
                    data_dir,
                    state_dir,
                }),
                (None, None, None) => None,
                _ => return Err("all three serve directory overrides are required".into()),
            };
            // Administrative commands never enter a Tokio runtime. Serve owns
            // the only CLI runtime and tears it down with pending HTTP tasks.
            web::runtime::run_owned(web::serve_with_paths(port, overrides, ssh_program))?;
        }
        command => administrative(command)?,
    }
    Ok(())
}

fn administer(command: Command) -> Result<(), CliError> {
    let paths = AppPaths::discover()?;
    let control = ControlPaths::discover()?;
    let backend = service::current(user::effective_uid())?;
    match command {
        Command::Install { port } => {
            let source = std::env::current_exe()?;
            let ssh = ssh::resolve_program(
                None,
                std::env::var_os("SSH_PORT_FORWARDER_SSH").as_deref(),
                std::env::var_os("PATH").as_deref(),
            )?;
            let report = install::install(&paths, &control, backend.as_ref(), &source, &ssh, port)?;
            println!(
                "Сервис установлен и запущен: {}\nАвтозапуск включён после входа пользователя в систему.\nЛог: {}",
                report.url, report.log_hint
            );
        }
        Command::Uninstall { purge } => {
            let report = install::uninstall(&paths, &control, backend.as_ref(), purge)?;
            if report.purged {
                #[cfg(target_os = "macos")]
                println!("Сервис удалён вместе с конфигурацией и логами.");
                #[cfg(target_os = "linux")]
                println!("Сервис удалён вместе с конфигурацией; journald-логи сохранены.");
            } else {
                println!(
                    "Сервис удалён. Конфигурация сохранена: {}",
                    report.config_file.display()
                );
            }
            println!(
                "Лог: {}\nПостоянные control-lock файлы сохранены.",
                report.log_hint
            );
        }
        Command::Serve { .. } => unreachable!("serve is handled by dispatch"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssh_port_forwarder::platform::service::command::{CommandRunner, RealCommandRunner};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;
    use std::time::Duration;

    fn administrative_dispatch(script: &str, code: Option<i32>, signal: Option<i32>) {
        for args in [vec!["app", "install"], vec!["app", "uninstall", "--purge"]] {
            let dir = tempfile::tempdir().unwrap();
            let executable = dir.path().join("local-command");
            std::fs::write(
                &executable,
                format!("#!/bin/sh\nprintf 'dispatch-output'\n{script}\n"),
            )
            .unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
            // Same dispatch used by run(); replace only the administrative body,
            // never scheduling or RealCommandRunner, and never call service tools.
            dispatch(Cli::parse_from(args), move |_| {
                let output = RealCommandRunner.run(&executable, &[], Duration::from_secs(2))?;
                assert_eq!(output.stdout, b"dispatch-output");
                assert_eq!(output.status.code(), code);
                assert_eq!(output.status.signal(), signal);
                Ok(())
            })
            .unwrap();
        }
    }

    #[test]
    fn administrative_dispatch_runs_real_command_successfully() {
        administrative_dispatch("exit 0", Some(0), None);
    }

    #[test]
    fn administrative_dispatch_preserves_nonzero_exit_status() {
        administrative_dispatch("exit 23", Some(23), None);
    }

    #[test]
    fn administrative_dispatch_preserves_signal_exit_status() {
        administrative_dispatch("kill -TERM $$", None, Some(15));
    }
}
