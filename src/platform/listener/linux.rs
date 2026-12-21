use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;

use tokio::fs;
use tokio::io::{AsyncBufReadExt, BufReader};

pub(super) async fn owns(process: &Path, bind: &str, port: u16) -> io::Result<bool> {
    // net/tcp* covers a whole network namespace. Only sockets held by this
    // process qualify, even if a different process listens on the exact address.
    let mut sockets = HashSet::new();
    let mut fds = fs::read_dir(process.join("fd")).await?;
    while let Some(fd) = fds.next_entry().await? {
        let target = match fs::read_link(fd.path()).await {
            Ok(target) => target,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if let Some(inode) = target
            .to_str()
            .and_then(|s| s.strip_prefix("socket:["))
            .and_then(|s| s.strip_suffix(']'))
            .and_then(|s| s.parse::<u64>().ok())
        {
            sockets.insert(inode);
        }
    }
    if sockets.is_empty() {
        return Ok(false);
    }
    for table in ["net/tcp", "net/tcp6"] {
        let file = fs::File::open(process.join(table)).await?;
        let mut lines = BufReader::new(file).lines();
        while let Some(line) = lines.next_line().await? {
            if let Some((address, inode)) = listener(&line, port)
                && sockets.contains(&inode)
                && super::matches_bind(bind, address)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn listener(line: &str, port: u16) -> Option<(IpAddr, u64)> {
    let mut columns = line.split_ascii_whitespace();
    let (address, number) = columns.nth(1)?.split_once(':')?;
    if columns.nth(1)? != "0A" || u16::from_str_radix(number, 16).ok()? != port {
        return None;
    }
    let inode = columns.nth(5)?.parse().ok()?;
    // procfs prints each 32-bit word in host byte order, including for IPv6.
    let word = |s| u32::from_str_radix(s, 16).ok().map(u32::to_ne_bytes);
    let address = match address.len() {
        8 => IpAddr::V4(Ipv4Addr::from(word(address)?)),
        32 if address.is_ascii() => {
            let mut bytes = [0; 16];
            for (index, chunk) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *chunk = word(&address[index * 8..index * 8 + 8])?;
            }
            IpAddr::V6(Ipv6Addr::from(bytes))
        }
        _ => return None,
    };
    Some((address, inode))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    async fn procfs_requires_owned_listening_inode_and_exact_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(owns(root, "127.0.0.1", 50000).await.is_err());
        std::fs::create_dir(root.join("fd")).unwrap();
        symlink("socket:[123]", root.join("fd/4")).unwrap();
        assert!(owns(root, "127.0.0.1", 50000).await.is_err());
        std::fs::create_dir(root.join("net")).unwrap();
        let row = |address: &str, state: &str, inode: u64| {
            format!("  0: {address}:C350 00000000:0000 {state} 0:0 00:0 0 501 0 {inode} 1\n")
        };
        std::fs::write(
            root.join("net/tcp"),
            row("0100007F", "01", 123) + &row("0100007F", "0A", 1234) + &row("00000000", "0A", 123),
        )
        .unwrap();
        std::fs::write(
            root.join("net/tcp6"),
            row("00000000000000000000000001000000", "0A", 123),
        )
        .unwrap();
        for bind in ["0.0.0.0", "*", "::1", "[::1]", "localhost"] {
            assert!(owns(root, bind, 50000).await.unwrap(), "{bind}");
            assert!(!owns(root, bind, 50001).await.unwrap());
        }
        for bind in ["127.0.0.1", "::", "::10", "localhost.example"] {
            assert!(!owns(root, bind, 50000).await.unwrap(), "{bind}");
        }
        // Only IPv6 belongs to this process; another owns the IPv4 loopback.
        std::fs::write(root.join("net/tcp"), row("0100007F", "0A", 1234)).unwrap();
        std::fs::write(
            root.join("net/tcp6"),
            row("00000000000000000000000000000000", "0A", 123)
                + &row("00000000000000000000000001000000", "0A", 123),
        )
        .unwrap();
        for bind in ["*", "localhost"] {
            assert!(owns(root, bind, 50000).await.unwrap());
        }
        assert!(!owns(root, "127.0.0.1", 50000).await.unwrap());
        symlink("socket:[1234]", root.join("fd/5")).unwrap();
        assert!(owns(root, "127.0.0.1", 50000).await.unwrap());
    }
}
