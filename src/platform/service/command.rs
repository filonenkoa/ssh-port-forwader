use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::{ExitStatus, Output, Stdio};
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::platform::process::ManagedChild;

pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
pub const OUTPUT_LIMIT: usize = 64 * 1024;

pub trait CommandRunner: Send + Sync {
    fn run(
        &self,
        program: &Path,
        args: &[OsString],
        timeout: Duration,
    ) -> Result<Output, CommandError>;
}

pub struct RealCommandRunner;

#[derive(Debug, Error)]
pub enum CommandError {
    #[error("cannot run {command}: {source}")]
    Io {
        command: String,
        #[source]
        source: io::Error,
    },
    #[error("{command} timed out after {timeout:?}")]
    Timeout { command: String, timeout: Duration },
    #[error("{command}: {stream} exceeded {limit} bytes")]
    OutputLimit {
        command: String,
        stream: &'static str,
        limit: usize,
    },
    #[error("{command} failed ({status}): {stderr}")]
    Failed {
        command: String,
        status: ExitStatus,
        stderr: String,
    },
    #[error("{primary}; cleanup of {command} also failed: {source}")]
    Cleanup {
        command: String,
        primary: Box<CommandError>,
        #[source]
        source: io::Error,
    },
}

impl CommandRunner for RealCommandRunner {
    fn run(
        &self,
        program: &Path,
        args: &[OsString],
        timeout: Duration,
    ) -> Result<Output, CommandError> {
        let command = describe(program, args);
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(io_error(
                &command,
                io::Error::other(
                    "CommandRunner must be called outside an async runtime or entered Tokio context; dispatch administrative commands synchronously before entering the serve runtime",
                ),
            ));
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|source| io_error(&command, source))?;
        runtime.block_on(supervise(program, args, timeout, &command))
    }
}

fn describe(program: &Path, args: &[OsString]) -> String {
    format!("{program:?} {args:?}")
}

fn io_error(command: &str, source: io::Error) -> CommandError {
    CommandError::Io {
        command: command.to_owned(),
        source,
    }
}

/// Nonzero statuses are returned intact by the runner; backends opt into failure.
pub fn checked_output(
    program: &Path,
    args: &[OsString],
    output: Output,
) -> Result<Output, CommandError> {
    if output.status.success() {
        Ok(output)
    } else {
        Err(CommandError::Failed {
            command: describe(program, args),
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

async fn read_bounded(
    mut pipe: impl AsyncRead + Unpin,
    stream: &'static str,
    command: &str,
) -> Result<Vec<u8>, CommandError> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        // At the boundary read one extra byte, never silently truncate output.
        let remaining = (OUTPUT_LIMIT + 1 - bytes.len()).min(buffer.len());
        let count = pipe
            .read(&mut buffer[..remaining])
            .await
            .map_err(|source| io_error(command, source))?;
        if count == 0 {
            return Ok(bytes);
        }
        if bytes.len() + count > OUTPUT_LIMIT {
            return Err(CommandError::OutputLimit {
                command: command.to_owned(),
                stream,
                limit: OUTPUT_LIMIT,
            });
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
}

async fn supervise(
    program: &Path,
    args: &[OsString],
    timeout: Duration,
    description: &str,
) -> Result<Output, CommandError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("LC_ALL", "C");
    let mut child =
        ManagedChild::spawn(&mut command).map_err(|source| io_error(description, source))?;
    let stdout = child.take_stdout().expect("piped stdout");
    let stderr = child.take_stderr().expect("piped stderr");
    let result = {
        // No spawned readers or joins: dropping the future closes both pipes on
        // failure/deadline, even if an exited leader left descendants holding them.
        let collect = async {
            let (stdout, stderr, status) = tokio::try_join!(
                read_bounded(stdout, "stdout", description),
                read_bounded(stderr, "stderr", description),
                async {
                    child
                        .wait()
                        .await
                        .map_err(|source| io_error(description, source))
                },
            )?;
            Ok(Output {
                status,
                stdout,
                stderr,
            })
        };
        tokio::time::timeout(timeout, collect)
            .await
            .unwrap_or_else(|_| {
                Err(CommandError::Timeout {
                    command: description.to_owned(),
                    timeout,
                })
            })
    };
    // wait() only observes: keep the unreaped anchor until group signalling is
    // disarmed. Completed tools need no TERM grace; failures get the shared 5s.
    let grace = if result.is_ok() {
        Duration::ZERO
    } else {
        Duration::from_secs(5)
    };
    finish_cleanup(description, result, child.terminate(grace).await)
}

fn finish_cleanup(
    description: &str,
    result: Result<Output, CommandError>,
    cleanup: io::Result<()>,
) -> Result<Output, CommandError> {
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(output), Err(source)) if !output.status.success() => Err(CommandError::Cleanup {
            command: description.to_owned(),
            primary: Box::new(CommandError::Failed {
                command: description.to_owned(),
                status: output.status,
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            }),
            source,
        }),
        (Ok(_), Err(source)) => Err(io_error(description, source)),
        (Err(primary), Err(source)) => Err(CommandError::Cleanup {
            command: description.to_owned(),
            primary: Box::new(primary),
            source,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn shell(script: &str, timeout: Duration) -> Result<std::process::Output, CommandError> {
        RealCommandRunner.run(Path::new("/bin/sh"), &["-c".into(), script.into()], timeout)
    }

    #[test]
    fn bounded_runner_retains_real_exit_status() {
        let output = shell("printf 'failure\\n' >&2; exit 23", Duration::from_secs(2)).unwrap();
        assert_eq!(output.status.code(), Some(23));
        assert_eq!(output.stderr, b"failure\n");
    }

    #[test]
    fn cleanup_error_preserves_nonzero_exit_status_and_stderr() {
        use std::os::unix::process::ExitStatusExt;
        let error = finish_cleanup(
            "test-command",
            Ok(Output {
                status: ExitStatus::from_raw(23 << 8),
                stdout: vec![],
                stderr: b"primary failure".to_vec(),
            }),
            Err(io::Error::other("secondary cleanup failure")),
        )
        .unwrap_err();
        assert!(
            matches!(&error, CommandError::Cleanup { primary, .. } if matches!(primary.as_ref(), CommandError::Failed { status, .. } if status.code() == Some(23))),
            "{error}"
        );
        let message = error.to_string();
        assert!(message.contains("test-command"));
        assert!(message.contains("primary failure"));
        assert!(message.contains("secondary cleanup failure"));
    }

    #[test]
    fn stdout_limit_rejects_65537_bytes() {
        let error = shell(
            "dd if=/dev/zero bs=65537 count=1 2>/dev/null",
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(
            matches!(
                error,
                CommandError::OutputLimit {
                    stream: "stdout",
                    ..
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn stderr_limit_rejects_65537_bytes() {
        let error = shell(
            "dd if=/dev/zero bs=65537 count=1 >&2 2>/dev/null",
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(
            matches!(
                error,
                CommandError::OutputLimit {
                    stream: "stderr",
                    ..
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn reads_both_pipes_without_deadlock() {
        let output = shell("dd if=/dev/zero bs=65536 count=1 2>/dev/null; dd if=/dev/zero bs=65536 count=1 >&2 2>/dev/null", Duration::from_secs(2)).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, vec![0; 65536]);
        assert_eq!(output.stderr, vec![0; 65536]);
    }

    #[test]
    fn command_timeout_kills_and_reaps() {
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("pids");
        let args = [
            OsString::from("-c"),
            OsString::from("trap 'wait; exit' TERM; sleep 30 & echo $$ $! > \"$1\"; wait"),
            OsString::from("test"),
            pid_file.clone().into_os_string(),
        ];
        let started = Instant::now();
        let error = RealCommandRunner
            .run(Path::new("/bin/sh"), &args, Duration::from_millis(200))
            .unwrap_err();
        assert!(matches!(error, CommandError::Timeout { .. }), "{error}");
        assert!(started.elapsed() < Duration::from_secs(7));
        for pid in std::fs::read_to_string(pid_file)
            .unwrap()
            .split_whitespace()
        {
            let pid = nix::unistd::Pid::from_raw(pid.parse().unwrap());
            assert_eq!(
                nix::sys::signal::kill(pid, None),
                Err(nix::errno::Errno::ESRCH)
            );
        }
    }

    #[test]
    fn timeout_force_kills_term_resistant_child_without_signalling_parent_group() {
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("pid");
        let parent_group = nix::unistd::getpgrp();
        let error = RealCommandRunner
            .run(
                Path::new("/bin/sh"),
                &[
                    "-c".into(),
                    "trap '' TERM; echo $$ > \"$1\"; exec sleep 30".into(),
                    "test".into(),
                    pid_file.clone().into_os_string(),
                ],
                Duration::from_millis(200),
            )
            .unwrap_err();
        assert!(matches!(error, CommandError::Timeout { .. }), "{error}");
        let pid = nix::unistd::Pid::from_raw(
            std::fs::read_to_string(pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap(),
        );
        assert_eq!(
            nix::sys::signal::kill(pid, None),
            Err(nix::errno::Errno::ESRCH)
        );
        assert_eq!(nix::unistd::getpgrp(), parent_group);
    }

    #[test]
    fn deadline_includes_pipes_held_by_descendant_after_leader_exits() {
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("leader");
        let started = Instant::now();
        let error = RealCommandRunner
            .run(
                Path::new("/bin/sh"),
                &[
                    "-c".into(),
                    "sleep 30 & echo $$ > \"$1\"; exit 23".into(),
                    "test".into(),
                    pid_file.clone().into_os_string(),
                ],
                Duration::from_millis(200),
            )
            .unwrap_err();
        // An external init can delay orphan reaping; in that case the cleanup
        // error must keep the primary timeout, not claim a successful exit 23.
        assert!(
            matches!(
                &error,
                CommandError::Timeout { .. } | CommandError::Cleanup { .. }
            ),
            "{error}"
        );
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(7));
        let pid = nix::unistd::Pid::from_raw(
            std::fs::read_to_string(pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap(),
        );
        assert_eq!(
            nix::sys::wait::waitpid(pid, Some(nix::sys::wait::WaitPidFlag::WNOHANG)),
            Err(nix::errno::Errno::ECHILD)
        );
    }

    #[test]
    fn real_signal_status_and_non_utf8_arguments_survive() {
        use std::os::unix::{ffi::OsStringExt, process::ExitStatusExt};
        let output = shell("kill -TERM $$", Duration::from_secs(2)).unwrap();
        assert_eq!(output.status.signal(), Some(15));
        let output = RealCommandRunner
            .run(
                Path::new("/bin/sh"),
                &[
                    "-c".into(),
                    "printf '%s' \"$1\"".into(),
                    "test".into(),
                    OsString::from_vec(b"space \xff *".to_vec()),
                ],
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(output.stdout, b"space \xff *");
    }

    #[test]
    fn cleanup_error_keeps_primary_timeout_and_command() {
        let error = finish_cleanup(
            "tool",
            Err(CommandError::Timeout {
                command: "tool arg".into(),
                timeout: Duration::from_secs(30),
            }),
            Err(io::Error::other("cleanup failed")),
        )
        .unwrap_err();
        assert!(
            matches!(&error, CommandError::Cleanup { primary, .. } if matches!(primary.as_ref(), CommandError::Timeout { .. }))
        );
        assert!(error.to_string().contains("tool arg timed out"));
        assert!(error.to_string().contains("cleanup failed"));
    }

    #[test]
    fn successful_commands_do_not_pay_term_grace() {
        let started = Instant::now();
        shell("exit 0", Duration::from_secs(2)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn stdin_is_null_locale_is_c_and_argv_is_not_shell_expanded() {
        let output = RealCommandRunner
            .run(
                Path::new("/bin/sh"),
                &[
                    "-c".into(),
                    "read value; printf '%s:%s' \"$LC_ALL\" \"$1\"".into(),
                    "test".into(),
                    "$(exit 42) ; *".into(),
                ],
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(output.stdout, b"C:$(exit 42) ; *");
    }

    #[test]
    fn missing_program_error_names_the_command() {
        let error = RealCommandRunner
            .run(
                Path::new("/nonexistent/task6-command"),
                &["arg with spaces".into()],
                Duration::from_secs(2),
            )
            .unwrap_err();
        assert!(matches!(error, CommandError::Io { .. }));
        assert!(error.to_string().contains("/nonexistent/task6-command"));
        assert!(error.to_string().contains("arg with spaces"));
    }

    #[test]
    fn nested_runtime_is_a_reported_error_not_a_panic() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let error = shell("exit 0", Duration::from_secs(1)).unwrap_err();
            assert!(error.to_string().contains("async runtime"));
            assert!(!error.to_string().contains("spawn_blocking"));
        });
    }
}
