//! Whose connection is this?
//!
//! Every user of a machine can connect to its loopback ports, and Chromium offers no safe
//! way to log in to a proxy. Linux does tell which user a local connection belongs to.

use std::net::SocketAddrV4;

/// Whether the client end of a loopback connection belongs to the user we run as.
/// `client` and `server` are the two ends. Only Linux can tell; elsewhere always true.
#[cfg(not(target_os = "linux"))]
pub(crate) fn is_ours(_client: SocketAddrV4, _server: SocketAddrV4) -> bool {
    true
}

#[cfg(target_os = "linux")]
pub(crate) fn is_ours(client: SocketAddrV4, server: SocketAddrV4) -> bool {
    // SAFETY: always succeeds and touches no memory.
    let me = unsafe { libc::geteuid() };
    let owner = linux::ask_kernel(client, server).or_else(|| linux::read_table(client, server));
    if owner.is_none() {
        tracing::warn!("cannot tell who connected to the egress proxy, refusing");
    }
    owner == Some(me)
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        net::SocketAddrV4,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
    };

    const SOCK_DIAG_BY_FAMILY: u16 = 20;
    const HEADER: usize = 16;
    const REQUEST: usize = HEADER + 56;
    /// `idiag_uid` and `idiag_inode` in the answer.
    const UID: usize = HEADER + 64;
    const INODE: usize = UID + 4;

    /// `sock_diag(7)`: one lookup, however many connections the machine has.
    pub(super) fn ask_kernel(client: SocketAddrV4, server: SocketAddrV4) -> Option<u32> {
        let mut ask = Vec::with_capacity(REQUEST);
        // struct nlmsghdr
        ask.extend(u32::try_from(REQUEST).ok()?.to_ne_bytes());
        ask.extend(SOCK_DIAG_BY_FAMILY.to_ne_bytes());
        ask.extend(u16::try_from(libc::NLM_F_REQUEST).ok()?.to_ne_bytes());
        ask.extend([0; 8]);
        // struct inet_diag_req_v2, about the client's own socket
        ask.extend([libc::AF_INET as u8, libc::IPPROTO_TCP as u8, 0, 0]);
        ask.extend(u32::MAX.to_ne_bytes());
        ask.extend(client.port().to_be_bytes());
        ask.extend(server.port().to_be_bytes());
        for end in [client, server] {
            ask.extend(end.ip().octets());
            ask.extend([0; 12]);
        }
        ask.extend([0; 4]);
        ask.extend([0xff; 8]);
        debug_assert_eq!(ask.len(), REQUEST);

        // SAFETY: plain syscall; the result is checked before use.
        let socket = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
                libc::NETLINK_SOCK_DIAG,
            )
        };
        if socket < 0 {
            return None;
        }
        // SAFETY: just opened, and owned by nobody else.
        let socket = unsafe { OwnedFd::from_raw_fd(socket) };
        // SAFETY: `ask` is valid for its length.
        let sent = unsafe { libc::send(socket.as_raw_fd(), ask.as_ptr().cast(), ask.len(), 0) };
        if usize::try_from(sent).ok()? != ask.len() {
            return None;
        }
        let mut answer = [0u8; 1024];
        // The kernel answers within `send`, so there is nothing to wait for.
        // SAFETY: `answer` is valid for its length.
        let got = unsafe {
            libc::recv(
                socket.as_raw_fd(),
                answer.as_mut_ptr().cast(),
                answer.len(),
                libc::MSG_DONTWAIT,
            )
        };
        let answer = answer.get(..usize::try_from(got).ok()?)?;
        if answer.get(4..6)? != SOCK_DIAG_BY_FAMILY.to_ne_bytes() {
            return None;
        }
        let number = |at: usize| Some(u32::from_ne_bytes(answer.get(at..at + 4)?.try_into().ok()?));
        // A socket its process has closed has no owner any more and reports user 0.
        (number(INODE)? != 0).then(|| number(UID))?
    }

    /// The same from `/proc`, for sandboxes without netlink. Slow on busy machines.
    pub(super) fn read_table(client: SocketAddrV4, server: SocketAddrV4) -> Option<u32> {
        owner_in(
            &std::fs::read_to_string("/proc/net/tcp").ok()?,
            client,
            server,
        )
    }

    pub(super) fn owner_in(table: &str, client: SocketAddrV4, server: SocketAddrV4) -> Option<u32> {
        let hex = |end: SocketAddrV4| {
            let ip = u32::from_ne_bytes(end.ip().octets());
            format!("{ip:08X}:{:04X}", end.port())
        };
        let (client, server) = (hex(client), hex(server));
        table.lines().find_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let found = fields.get(1) == Some(&&*client) && fields.get(2) == Some(&&*server);
            let open = fields.get(9).is_some_and(|inode| *inode != "0");
            (found && open).then(|| fields.get(7)?.parse().ok())?
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{is_ours, linux};
    use proptest::prelude::*;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream};

    fn v4(addr: SocketAddr) -> SocketAddrV4 {
        match addr {
            SocketAddr::V4(addr) => addr,
            SocketAddr::V6(_) => unreachable!(),
        }
    }

    #[test]
    fn the_owner_of_a_connection_is_found_both_ways() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let server = v4(listener.local_addr().unwrap());
        let stream = TcpStream::connect(server).unwrap();
        let client = v4(stream.local_addr().unwrap());
        // SAFETY: always succeeds and touches no memory.
        let me = unsafe { libc::geteuid() };
        assert_eq!(linux::ask_kernel(client, server), Some(me));
        assert_eq!(linux::read_table(client, server), Some(me));
        assert!(is_ours(client, server));

        let nobody = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1);
        assert_eq!(linux::ask_kernel(nobody, server), None);
        assert_eq!(linux::read_table(nobody, server), None);
        assert!(!is_ours(nobody, server));
    }

    proptest! {
        #[test]
        fn any_table_is_read_without_panicking(table in "[ 0-9A-F:\n]{0,200}") {
            let end = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 80);
            let _ = linux::owner_in(&table, end, end);
        }
    }
}
