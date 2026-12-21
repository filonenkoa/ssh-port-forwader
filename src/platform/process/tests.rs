use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::time::Duration;

use super::ManagedChild;
use nix::sys::signal::kill;
use nix::unistd::{Pid, getpgid, getpgrp};
use tokio::io::AsyncReadExt;
use tokio::process::{ChildStdin, Command};
use tokio::time::{sleep, timeout};

fn assert_unreaped_exit(pid: i32) {
    // WNOWAIT is a kernel-level ownership check, not a PID-reuse lottery:
    // an unreaped child reserves this PID even after all group members exit.
    let mut info = unsafe { std::mem::zeroed::<nix::libc::siginfo_t>() };
    let result = unsafe {
        nix::libc::waitid(
            nix::libc::P_PID,
            pid as _,
            &mut info,
            nix::libc::WEXITED | nix::libc::WNOHANG | nix::libc::WNOWAIT,
        )
    };
    assert_eq!(
        result,
        0,
        "group signalling lost its unreaped identity anchor: {}",
        std::io::Error::last_os_error()
    );
    assert_eq!(unsafe { info.si_pid() }, pid);
}

fn gated_child(code: i32) -> (ManagedChild, ChildStdin) {
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(format!("read line; exit {code}"))
        .stdin(Stdio::piped());
    let mut child = ManagedChild::spawn(&mut command).unwrap();
    let gate = child.child.stdin.take().unwrap();
    (child, gate)
}

async fn await_unreaped_exit(pid: Pid) {
    timeout(Duration::from_secs(2), async {
        while super::observe_exit(pid).unwrap().is_none() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn idle_wait_does_not_poll_every_tick() {
    // SIGCHLD is process-wide. Other parallel tests must not wake this waiter.
    const ISOLATED: &str = "SSH_PORT_FORWARDER_TEST_IDLE_WAIT_CHILD";
    if std::env::var_os(ISOLATED).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "platform::process::tests::idle_wait_does_not_poll_every_tick",
            ])
            .env(ISOLATED, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let (mut child, _gate) = gated_child(0);
    let pid = child.group.unwrap();
    assert!(
        timeout(Duration::from_millis(250), child.wait())
            .await
            .is_err()
    );
    let checks = *child.exit_checks.borrow();
    assert_eq!(super::observe_exit(pid).unwrap(), None);
    child.terminate(Duration::ZERO).await.unwrap();
    assert!((1..=2).contains(&checks), "{checks} idle checks in 250 ms");
}

#[tokio::test]
async fn wait_after_cancellation_observes_exit() {
    let (mut child, gate) = gated_child(23);
    let pid = child.group.unwrap();
    let mut checks = child.exit_checks.subscribe();
    tokio::select! {
        biased;
        status = child.wait() => panic!("unrelated exit completed wait: {status:?}"),
        () = async {
            let status = Command::new("/bin/sh").args(["-c", "exit 0"]).status().await.unwrap();
            assert!(status.success());
            timeout(Duration::from_secs(2), checks.wait_for(|count| *count >= 2))
                .await.expect("foreign SIGCHLD did not trigger a check").unwrap();
        } => {}
    }
    // Exit while no wait is subscribed. The retry must check immediately.
    drop(gate);
    await_unreaped_exit(pid).await;
    let status = timeout(Duration::from_millis(250), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.code(), Some(23));
    assert_unreaped_exit(pid.as_raw());
    child.terminate(Duration::ZERO).await.unwrap();
}

#[tokio::test]
async fn coalesced_exits_keep_anchors() {
    let (mut first, first_gate) = gated_child(17);
    let (mut second, second_gate) = gated_child(42);
    let (a, b) = (first.group.unwrap(), second.group.unwrap());
    let statuses = {
        let waits = async { tokio::try_join!(first.wait(), second.wait()) };
        tokio::pin!(waits);
        // Subscribe both, then withhold polling until both exits are pending.
        tokio::select! {
            biased;
            result = &mut waits => panic!("unexpected early exit: {result:?}"),
            () = async {} => {}
        }
        drop((first_gate, second_gate));
        tokio::join!(await_unreaped_exit(a), await_unreaped_exit(b));
        timeout(Duration::from_millis(500), waits)
            .await
            .unwrap()
            .unwrap()
    };
    assert_eq!(statuses.0.code(), Some(17));
    assert_eq!(statuses.1.code(), Some(42));
    assert_unreaped_exit(a.as_raw());
    assert_unreaped_exit(b.as_raw());
    tokio::try_join!(
        first.terminate(Duration::ZERO),
        second.terminate(Duration::ZERO)
    )
    .unwrap();
}

#[tokio::test]
async fn wait_retains_non_reusable_identity_until_group_cleanup() {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "echo $$; exit 23"])
        .stdout(Stdio::piped());
    let mut child = ManagedChild::spawn(&mut command).unwrap();
    let pid = read_pid(&mut child).await;
    assert_eq!(child.wait().await.unwrap().code(), Some(23));
    assert_unreaped_exit(pid);
    child.terminate(Duration::ZERO).await.unwrap();
    assert!(child.group.is_none());
    assert!(kill(Pid::from_raw(pid), None).is_err());
}

#[tokio::test]
async fn terminate_retains_identity_through_descendant_term_grace() {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "trap 'exit 0' TERM; /bin/sh -c 'trap \"\" TERM; echo ready >&2; exec sleep 30' & echo $$; wait"])
        .stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = ManagedChild::spawn(&mut command).unwrap();
    let pid = read_pid(&mut child).await;
    let mut stderr = child.take_stderr().unwrap();
    assert_eq!(stderr.read_u8().await.unwrap(), b'r');
    let mut cleanup = Box::pin(child.terminate(Duration::from_millis(300)));
    tokio::select! {
        result = &mut cleanup => panic!("descendant should resist TERM: {result:?}"),
        _ = tokio::time::sleep(Duration::from_millis(100)) => {}
    }
    assert_unreaped_exit(pid);
    cleanup.await.unwrap();
    assert!(kill(Pid::from_raw(pid), None).is_err());
}

async fn read_pid(child: &mut ManagedChild) -> i32 {
    let mut stdout = child.take_stdout().unwrap();
    let mut bytes = Vec::new();
    loop {
        let byte = stdout.read_u8().await.unwrap();
        if byte == b'\n' {
            break;
        }
        bytes.push(byte);
    }
    String::from_utf8(bytes).unwrap().parse().unwrap()
}

#[tokio::test]
async fn terminate_kills_owned_group_without_signalling_parent_group() {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "trap '' TERM; echo $$; exec sleep 30"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let parent_group = getpgrp();
    let mut child = ManagedChild::spawn(&mut command).unwrap();
    let pid = read_pid(&mut child).await;
    assert_eq!(getpgid(Some(Pid::from_raw(pid))).unwrap().as_raw(), pid);
    assert_ne!(parent_group.as_raw(), pid);
    assert!(child.take_stderr().is_some());
    assert!(child.take_stderr().is_none());
    child.terminate(Duration::from_millis(30)).await.unwrap();
    assert!(!child.wait().await.unwrap().success());
    child.terminate(Duration::ZERO).await.unwrap();
    assert!(kill(Pid::from_raw(pid), None).is_err());
    assert_eq!(getpgrp(), parent_group);
}

#[tokio::test]
async fn dropping_child_kills_group_and_tokio_reaps_direct_child() {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "trap '' TERM; echo $$; exec sleep 30"])
        .stdout(Stdio::piped());
    let mut child = ManagedChild::spawn(&mut command).unwrap();
    let pid = read_pid(&mut child).await;
    drop(child);
    tokio::time::timeout(Duration::from_secs(2), async {
        while kill(Pid::from_raw(pid), None).is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn wait_preserves_real_exit_status_and_missing_program_errors() {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "exit 23"]);
    let mut child = ManagedChild::spawn(&mut command).unwrap();
    assert_eq!(child.wait().await.unwrap().code(), Some(23));
    child.terminate(Duration::ZERO).await.unwrap();
    assert!(ManagedChild::spawn(&mut Command::new("/no/such/task4-program")).is_err());
}

#[tokio::test]
async fn non_reaping_wait_preserves_signal_exit_status() {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "kill -TERM $$"]);
    let mut child = ManagedChild::spawn(&mut command).unwrap();
    let status = child.wait().await.unwrap();
    assert_eq!(status.signal(), Some(15));
    assert!(!status.core_dumped());
    child.terminate(Duration::ZERO).await.unwrap();
    assert_eq!(child.wait().await.unwrap(), status);
}

#[tokio::test]
async fn drop_after_observing_leader_exit_still_cleans_anchored_group() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            "/bin/sh -c 'trap \"\" TERM; exec sleep 30' & echo $$; echo $!; exit 23",
        ])
        .stdout(Stdio::piped());
    let mut child = ManagedChild::spawn(&mut command).unwrap();
    let mut lines = BufReader::new(child.take_stdout().unwrap()).lines();
    let leader: i32 = lines.next_line().await.unwrap().unwrap().parse().unwrap();
    let descendant: i32 = lines.next_line().await.unwrap().unwrap().parse().unwrap();
    assert_eq!(child.wait().await.unwrap().code(), Some(23));
    assert_unreaped_exit(leader);
    assert!(kill(Pid::from_raw(descendant), None).is_ok());
    drop(child);
    tokio::time::timeout(Duration::from_secs(2), async {
        while [leader, descendant]
            .iter()
            .any(|pid| kill(Pid::from_raw(*pid), None).is_ok())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
