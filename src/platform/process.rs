//! Ownership of a direct child and the Unix process group created for it.
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::time::Duration;

use nix::errno::Errno;
use nix::libc;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::{Instant, sleep, timeout_at};

pub const FORCE_REAP_LIMIT: Duration = Duration::from_secs(1);

pub struct ManagedChild {
    child: Child,
    // Signalling authority exists ONLY while the direct child is unreaped.
    // Its reserved PID anchors the PGID against reuse, even after exit.
    group: Option<Pid>,
    // After the last KILL, only non-signalling disappearance/reap checks remain.
    // Kept across cancellation so a retried terminate cannot claim early success.
    cleanup_group: Option<Pid>,
    #[cfg(test)]
    exit_checks: tokio::sync::watch::Sender<usize>,
}

impl ManagedChild {
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        command.process_group(0).kill_on_drop(true);
        let child = command.spawn()?;
        let pid = child.id().expect("newly spawned child has a PID");
        Ok(Self {
            child,
            group: Some(Pid::from_raw(pid as i32)),
            cleanup_group: None,
            #[cfg(test)]
            exit_checks: tokio::sync::watch::channel(0).0,
        })
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Close the gap between a readiness result and delivery of SIGCHLD.
    /// Like wait(), this must not release the group leader.
    pub(crate) fn has_exited(&self) -> io::Result<bool> {
        match self.group {
            Some(pid) => Ok(observe_exit(pid)?.is_some()),
            None => Ok(true),
        }
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Observe the real exit status without releasing the PID/PGID anchor.
    /// Call terminate for bounded group cleanup/reaping; Drop is the KILL fallback.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        let Some(group) = self.group else {
            return self.child.wait().await;
        };
        // Subscribe before checking, including on retry after cancellation.
        // SIGCHLD may be coalesced or for another child: always check our PID.
        let mut exits = match signal(SignalKind::child()) {
            Ok(exits) => Some(exits),
            Err(error) => {
                tracing::warn!(%error, "Cannot subscribe to SIGCHLD; checking child exit every second");
                None
            }
        };
        // Do not poll Tokio Child::wait/try_wait while armed: both reap. Tokio
        // only reaps an owned Child when polled (or dropped); WNOWAIT preserves
        // the kernel identity until our last group signal has been sent.
        loop {
            #[cfg(test)]
            {
                self.exit_checks.send_modify(|count| *count += 1);
            }
            if let Some(status) = observe_exit(group)? {
                return Ok(status);
            }
            if let Some(events) = &mut exits {
                if events.recv().await.is_none() {
                    tracing::warn!("SIGCHLD stream closed; checking child exit every second");
                    exits = None;
                }
            } else {
                sleep(Duration::from_secs(1)).await;
            }
        }
    }

    /// TERM the entire owned group, then KILL and reap within one force budget.
    /// Cancellation retains either anchored signalling authority or the pending
    /// post-KILL verification. Drop kills while anchored; Tokio reaps the child.
    pub async fn terminate(&mut self, grace: Duration) -> io::Result<()> {
        self.terminate_or_force(grace, std::future::pending()).await
    }

    pub(crate) async fn terminate_or_force(
        &mut self,
        grace: Duration,
        force: impl Future<Output = ()>,
    ) -> io::Result<()> {
        if let Some(group) = self.group {
            request_group_exit(group, Signal::SIGTERM)?;
            // The exited leader must stay unreaped as the identity anchor.
            // Its zombie can itself keep killpg(0) positive, so do not use that
            // probe to shorten grace or reap in order to inspect descendants.
            tokio::select! {
                _ = sleep(grace) => {}
                _ = force => {}
            }
            request_group_exit(group, Signal::SIGKILL)?;
            self.group = None; // Disarm BEFORE any operation capable of reaping.
            self.cleanup_group = Some(group);
        }
        let Some(group) = self.cleanup_group else {
            return Ok(());
        };
        timeout_at(Instant::now() + FORCE_REAP_LIMIT, self.reap_group(group))
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "owned process group did not exit/reap",
                )
            })??;
        self.cleanup_group = None;
        Ok(())
    }

    async fn reap_group(&mut self, group: Pid) -> io::Result<()> {
        debug_assert!(
            self.group.is_none(),
            "reaping must not retain signalling authority"
        );
        loop {
            let reaped = self.child.try_wait()?.is_some();
            match signal_group(group, None) {
                Ok(false) if reaped => return Ok(()),
                Ok(_) => {}
                // Zombie descendants can temporarily keep the group visible
                // but unsignalable on macOS. Inaccessibility is NOT absence;
                // keep waiting, then return a bounded timeout if it persists.
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
                Err(error) => return Err(error),
            }
            sleep(Duration::from_millis(10)).await;
        }
    }
}

// libc is used through nix because nix::waitid is not exposed on macOS.
// WNOWAIT/WEXITED are supported on both supported platforms (macOS and Linux).
fn observe_exit(pid: Pid) -> io::Result<Option<ExitStatus>> {
    // SAFETY: zero is a valid siginfo_t representation. Initializing si_pid to
    // zero also handles kernels that leave it unchanged when WNOHANG finds none.
    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
    loop {
        // SAFETY: valid writable siginfo_t; P_PID selects only our unreaped child.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid.as_raw() as _,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    // SAFETY: waitid(WEXITED) initializes the child PID/status fields.
    if unsafe { info.si_pid() } == 0 {
        return Ok(None);
    }
    let status = unsafe { info.si_status() };
    let raw = match info.si_code {
        libc::CLD_EXITED => status << 8,
        libc::CLD_KILLED => status,
        libc::CLD_DUMPED => status | 0x80,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected waitid exit status",
            ));
        }
    };
    Ok(Some(ExitStatus::from_raw(raw)))
}

// false means the group no longer exists; permission and other errors must not
// be mistaken for successful cleanup.
fn signal_group(group: Pid, signal: Option<Signal>) -> io::Result<bool> {
    match killpg(group, signal) {
        Ok(()) => Ok(true),
        Err(Errno::ESRCH) => Ok(false),
        Err(error) => Err(io::Error::new(
            io::Error::from_raw_os_error(error as i32).kind(),
            format!("killpg({}, {signal:?}) failed: {error}", group.as_raw()),
        )),
    }
}

fn request_group_exit(group: Pid, signal: Signal) -> io::Result<()> {
    match signal_group(group, Some(signal)) {
        Ok(_) => Ok(()),
        // macOS returns EPERM for a group containing only our zombie anchor.
        // This is NOT success: after disarming/reaping, terminate must still
        // confirm group disappearance. A live inaccessible group fails that
        // check (including EPERM), and cleanup is reported as an error.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(()),
        Err(error) => Err(error),
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if let Some(group) = self.group.take() {
            let _ = signal_group(group, Some(Signal::SIGKILL));
        }
    }
}

#[cfg(test)]
mod tests;
