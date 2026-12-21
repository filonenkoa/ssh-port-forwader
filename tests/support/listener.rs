//! A fake ssh that execs this test binary (same PID) and listens only on loopback.
use std::fs;
use std::net::TcpListener;

pub fn port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub fn script(before: &str) -> String {
    let exe = std::env::current_exe().unwrap();
    format!(
        r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
echo $$ > pid
{before}
while [ "$#" -gt 1 ] && [ "$1" != -L ]; do shift; done
export FIXTURE_FORWARD="$2"
exec '{}' --ignored --exact listener::child --nocapture
"#,
        exe.display().to_string().replace('\'', "'\\''")
    )
}

#[test]
#[ignore = "invoked by the managed fixture script"]
fn child() {
    let forward = std::env::var("FIXTURE_FORWARD").unwrap();
    let (host, rest) = if let Some(rest) = forward.strip_prefix("[::1]:") {
        ("::1", rest)
    } else {
        let (bind, rest) = forward.split_once(':').unwrap();
        assert!(matches!(bind, "localhost" | "127.0.0.1"));
        ("127.0.0.1", rest)
    };
    let port: u16 = rest.split_once(':').unwrap().0.parse().unwrap();
    let listener = TcpListener::bind((host, port)).unwrap();
    fs::write("listening", std::process::id().to_string()).unwrap();
    listener.accept().unwrap();
    fs::write("unexpected-connection", "").unwrap();
    panic!("readiness must not connect to the forward");
}
