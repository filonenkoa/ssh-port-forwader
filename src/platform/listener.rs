//! Passive startup checks only: connecting would send traffic through the SSH forward.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::Observer;

#[cfg(target_os = "linux")]
#[derive(Default)]
pub(crate) struct Observer {}

#[cfg(target_os = "linux")]
impl Observer {
    pub(crate) async fn owns(&self, pid: u32, bind: &str, port: u16) -> std::io::Result<bool> {
        linux::owns(
            &std::path::PathBuf::from(format!("/proc/{pid}")),
            bind,
            port,
        )
        .await
    }

    pub(crate) async fn drain(&self) -> std::io::Result<()> {
        Ok(()) // procfs observation has no helper processes
    }
}

fn matches_bind(bind: &str, address: IpAddr) -> bool {
    if bind == "*" {
        return address.is_unspecified();
    }
    if bind.eq_ignore_ascii_case("localhost") {
        return matches!(
            address,
            IpAddr::V4(Ipv4Addr::LOCALHOST) | IpAddr::V6(Ipv6Addr::LOCALHOST)
        );
    }
    bind_ip(bind) == Some(address)
}

pub(crate) fn bind_ip(bind: &str) -> Option<IpAddr> {
    bind.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(bind)
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn localhost_excludes_unrelated_loopback_aliases() {
        assert!(matches_bind("localhost", "127.0.0.1".parse().unwrap()));
        assert!(matches_bind("LOCALHOST", "::1".parse().unwrap()));
        let alias = "127.0.0.2".parse().unwrap();
        assert!(matches_bind("127.0.0.2", alias));
        assert!(!matches_bind("localhost", alias));
    }
}
