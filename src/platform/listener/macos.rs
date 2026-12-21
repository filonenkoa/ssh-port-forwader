use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::task::{JoinError, JoinSet};

#[derive(Default)]
pub(crate) struct Observer {
    reapers: Mutex<JoinSet<io::Result<()>>>,
    failure: OnceLock<String>,
}

impl Observer {
    pub(crate) async fn owns(&self, pid: u32, bind: &str, port: u16) -> io::Result<bool> {
        let child = Command::new("/usr/sbin/lsof")
            .args([
                "-nP",
                "-a",
                "-p",
                &pid.to_string(),
                &format!("-iTCP:{port}"),
                "-sTCP:LISTEN",
                "-Fpftn",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let output = self.output(child).await?;
        Ok(matches_output(&output, pid, bind, port))
    }

    async fn output(&self, mut child: Child) -> io::Result<String> {
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let mut helper = Helper {
            child: Some(child),
            owner: self,
        };
        let (status, output, errors) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::try_join!(
                helper.child.as_mut().unwrap().wait(),
                read_limited(stdout),
                read_limited(stderr),
            )
        })
        .await??;
        helper.child = None;
        if status.code() == Some(1) && output.is_empty() && errors.is_empty() {
            return Ok(String::new()); // no matching descriptors
        }
        if !status.success() || !errors.is_empty() {
            return Err(io::Error::other(format!(
                "lsof: {status}, {}",
                errors.trim()
            )));
        }
        Ok(output)
    }

    fn record(&self, result: Result<io::Result<()>, JoinError>) {
        if let Err(error) = result.map_err(io::Error::other).and_then(|result| result) {
            tracing::error!(%error, "failed to reap lsof");
            let _ = self.failure.set(format!("failed to reap lsof: {error}"));
        }
    }

    // Called after the actors stop registering cancelled probes. Poll in place:
    // if graceful shutdown is cancelled, forced shutdown still owns every wait.
    pub(crate) async fn drain(&self) -> io::Result<()> {
        while let Some(result) =
            std::future::poll_fn(|cx| self.reapers.lock().unwrap().poll_join_next(cx)).await
        {
            self.record(result);
        }
        match self.failure.get() {
            Some(message) => Err(io::Error::other(message.clone())),
            None => Ok(()),
        }
    }

    #[cfg(test)]
    pub(crate) async fn cancel_fixture(&self) -> nix::unistd::Pid {
        let child = Command::new("/bin/sleep")
            .arg("30")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = nix::unistd::Pid::from_raw(child.id().unwrap() as i32);
        // Poll the real helper future until it blocks; then cancel without
        // first yielding to a potential background reaper.
        tokio::select! {
            biased;
            result = self.output(child) => panic!("expected pending helper: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        pid
    }
}

struct Helper<'a> {
    child: Option<Child>,
    owner: &'a Observer,
}

impl Drop for Helper<'_> {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // Do not delay SSH exit classification or group signals. Bound
            // the wait from cancellation and retain it until manager shutdown.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            let _ = child.start_kill();
            let mut reapers = self.owner.reapers.lock().unwrap();
            while let Some(result) = reapers.try_join_next() {
                self.owner.record(result);
            }
            reapers.spawn(async move {
                tokio::time::timeout_at(deadline, child.wait()).await??;
                Ok(())
            });
        }
    }
}

async fn read_limited(stream: impl AsyncRead + Unpin) -> io::Result<String> {
    const LIMIT: usize = 8192;
    let mut output = String::new();
    stream
        .take(LIMIT as u64 + 1)
        .read_to_string(&mut output)
        .await?;
    if output.len() > LIMIT {
        return Err(io::Error::other("слишком большой ответ lsof"));
    }
    Ok(output)
}

fn matches_output(output: &str, pid: u32, bind: &str, port: u16) -> bool {
    let expected = pid.to_string();
    let mut owned = false;
    let mut descriptor = false;
    let mut family = None;
    for line in output.lines() {
        if let Some(process) = line.strip_prefix('p') {
            owned = process == expected;
            descriptor = false;
            family = None;
        } else if let Some(fd) = line.strip_prefix('f') {
            descriptor = owned && fd.parse::<u32>().is_ok();
            family = None;
        } else if descriptor && let Some(kind) = line.strip_prefix('t') {
            family = match kind {
                "IPv4" => Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
                "IPv6" => Some(IpAddr::V6(Ipv6Addr::UNSPECIFIED)),
                _ => None,
            };
        } else if let (Some(wildcard), Some(name)) = (family, line.strip_prefix('n')) {
            // lsof renders both unspecified addresses as "*"; the type is
            // meaningful only within this descriptor's record.
            let address = if name == format!("*:{port}") {
                wildcard
            } else if let Ok(endpoint) = name.parse::<SocketAddr>()
                && endpoint.port() == port
                && endpoint.is_ipv4() == wildcard.is_ipv4()
            {
                endpoint.ip()
            } else {
                continue;
            };
            if super::matches_bind(bind, address) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_match_whole_pid_address_and_port() {
        let output = "p42\nf3\ntIPv4\nn127.0.0.1:50000\nf4\ntIPv6\nn[::1]:50001\nf5\ntIPv4\nn*:50002\np420\nf3\ntIPv4\nn127.0.0.1:50003\n";
        assert!(matches_output(output, 42, "127.0.0.1", 50000));
        assert!(matches_output(output, 42, "localhost", 50001));
        assert!(matches_output(output, 42, "::1", 50001));
        for bind in ["*", "0.0.0.0"] {
            assert!(matches_output(output, 42, bind, 50002));
        }
        assert!(!matches_output(output, 42, "localhost", 50002));
        assert!(!matches_output(output, 42, "127.0.0.1", 50003));
        assert!(!matches_output(output, 4, "127.0.0.1", 50000));
        assert!(!matches_output(output, 42, "127.0.0.1", 5000));
        assert!(!matches_output(output, 42, "127.0.0.10", 50000));
    }

    #[test]
    fn wildcard_requires_matching_socket_family() {
        let v4 = "p42\nf3\ntIPv4\nn*:50000\n";
        let v6 = "p42\nf3\ntIPv6\nn*:50000\n";
        for output in [v4, v6] {
            assert!(matches_output(output, 42, "*", 50000));
        }
        assert!(matches_output(v4, 42, "0.0.0.0", 50000));
        assert!(matches_output(v6, 42, "::", 50000));
        assert!(!matches_output(v4, 42, "::", 50000));
        assert!(!matches_output(v6, 42, "0.0.0.0", 50000));
    }

    #[test]
    fn socket_type_cannot_leak_across_descriptors_or_processes() {
        for output in [
            "p42\nf3\ntIPv6\nf4\nn*:50000\n",
            "p99\nf3\ntIPv6\np42\nn*:50000\n",
            "p42\nf3\ntunknown\nn*:50000\n",
            "p42\nf3\ntIPv4\nn[::1]:50000\n",
        ] {
            assert!(!matches_output(output, 42, "::", 50000));
            assert!(!matches_output(output, 42, "::1", 50000));
        }
    }

    #[tokio::test]
    async fn rejects_oversized_output() {
        assert!(read_limited(&[b'x'; 8193][..]).await.is_err());
    }

    #[tokio::test]
    async fn cancellation_kills_and_reaps_helper() {
        use nix::errno::Errno;
        use nix::sys::signal::kill;
        let observer = Observer::default();
        let pid = observer.cancel_fixture().await;
        observer.drain().await.unwrap();
        assert_eq!(kill(pid, None), Err(Errno::ESRCH));
    }

    #[tokio::test]
    async fn interrupted_drain_retains_wait_and_reports_failure() {
        let observer = Observer::default();
        let (release, blocked) = tokio::sync::oneshot::channel();
        observer.reapers.lock().unwrap().spawn(async move {
            blocked.await.unwrap();
            Err(io::Error::other("fixture wait failure"))
        });
        tokio::select! {
            biased;
            result = observer.drain() => panic!("expected pending drain: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        release.send(()).unwrap();
        let error = observer.drain().await.unwrap_err();
        assert!(error.to_string().contains("fixture wait failure"));
    }
}
