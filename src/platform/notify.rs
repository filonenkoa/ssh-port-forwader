use std::{ffi::OsStr, io};

/// Notify only from the main application, never from SSH children. macOS has
/// no systemd notification protocol, including when this variable is inherited.
pub fn ready(socket: Option<&OsStr>) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::net::{SocketAddr, UnixDatagram};
        let Some(socket) = socket else {
            return Ok(());
        };
        let bytes = socket.as_bytes();
        let address = if let Some(name) = bytes.strip_prefix(b"@") {
            if name.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "empty abstract NOTIFY_SOCKET",
                ));
            }
            SocketAddr::from_abstract_name(name)?
        } else {
            let path = std::path::Path::new(socket);
            if !path.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "NOTIFY_SOCKET must be absolute or abstract",
                ));
            }
            SocketAddr::from_pathname(path)?
        };
        let datagram = UnixDatagram::unbound()?;
        datagram.set_write_timeout(Some(std::time::Duration::from_secs(1)))?;
        // send_to_addr avoids an unbudgeted connect to a full datagram queue.
        let sent = datagram.send_to_addr(b"READY=1", &address)?;
        if sent != b"READY=1".len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "incomplete readiness datagram",
            ));
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = socket;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_run_without_notify() {
        ready(None).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_notify_is_noop() {
        ready(Some(std::ffi::OsStr::new("/missing"))).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn notify_pathname_and_invalid_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let socket = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        ready(Some(path.as_os_str())).unwrap();
        let mut data = [0; 32];
        let n = socket.recv(&mut data).unwrap();
        assert_eq!(&data[..n], b"READY=1");
        assert!(ready(Some(dir.path().join("missing").as_os_str())).is_err());
        assert!(ready(Some(std::ffi::OsStr::new(""))).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn notify_abstract_socket() {
        use std::os::linux::net::SocketAddrExt;
        let name = format!("spf-notify-{}", uuid::Uuid::new_v4());
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let socket = std::os::unix::net::UnixDatagram::bind_addr(&addr).unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        ready(Some(std::ffi::OsStr::new(&format!("@{name}")))).unwrap();
        let mut data = [0; 32];
        let n = socket.recv(&mut data).unwrap();
        assert_eq!(&data[..n], b"READY=1");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn full_notify_queue_has_bounded_send() {
        use std::{
            os::unix::net::UnixDatagram,
            time::{Duration, Instant},
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let _receiver = UnixDatagram::bind(&path).unwrap();
        let sender = UnixDatagram::unbound().unwrap();
        sender.set_nonblocking(true).unwrap();
        loop {
            match sender.send_to(b"fill", &path) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("cannot fill notification queue: {error}"),
            }
        }
        let start = Instant::now();
        assert!(ready(Some(path.as_os_str())).is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
