//! Socket activation: under a systemd `.socket` unit, `davy serve` serves
//! on the listening socket systemd passed instead of binding `--listen`.
//! systemd then holds the socket across a restart, and connections wait in
//! its backlog instead of being refused. See "Socket activation" in
//! docs/design.md.

/// What the environment says about sockets passed to this process.
#[derive(Debug, PartialEq, Eq)]
enum Passed {
    /// None, or ones meant for another process.
    None,
    /// One, at descriptor 3.
    One,
    /// Something Davy will not serve on, and why.
    Refused(String),
}

/// Reads `LISTEN_FDS` and `LISTEN_PID` as systemd sets them for process
/// `me`. A missing `LISTEN_PID`, or another process's, means the variables
/// were inherited from a parent and meant for it.
fn passed(fds: Option<&str>, pid: Option<&str>, me: u32) -> Passed {
    let Some(fds) = fds else {
        return Passed::None;
    };
    if pid.and_then(|p| p.parse::<u32>().ok()) != Some(me) {
        return Passed::None;
    }
    match fds.parse::<u32>() {
        Ok(0) => Passed::None,
        Ok(1) => Passed::One,
        Ok(n) => Passed::Refused(format!(
            "systemd passed {n} sockets and Davy serves on one: give its .socket unit one ListenStream="
        )),
        Err(_) => Passed::Refused(format!("LISTEN_FDS is {fds:?}, not a number of sockets")),
    }
}

/// The listening TCP socket systemd passed to `davy serve`, if it passed
/// one, marked close-on-exec and non-blocking. Anything else it passed
/// stops the server: serving on a socket it did not expect would be worse
/// than not starting.
///
/// Call it before any other thread starts. `listenfd` removes
/// `LISTEN_FDS` and `LISTEN_PID` with `remove_var`, which is not safe while
/// another thread may read the environment, and removing them keeps
/// anything Davy might start from taking the socket for its own.
/// `LISTEN_FDNAMES` stays: removing it is `unsafe` in Rust 2024, which
/// Davy forbids, and without the other two no program reads it.
pub fn take() -> anyhow::Result<Option<std::net::TcpListener>> {
    let var = |key: &str| std::env::var(key).ok();
    let fds = var("LISTEN_FDS");
    let pid = var("LISTEN_PID");
    match passed(fds.as_deref(), pid.as_deref(), std::process::id()) {
        Passed::None => Ok(None),
        Passed::Refused(why) => anyhow::bail!(why),
        Passed::One => {
            let listener = listenfd::ListenFd::from_env()
                .take_tcp_listener(0)
                .map_err(|e| {
                    anyhow::anyhow!(
                        "the socket systemd passed is not a TCP socket ({e}): give the .socket unit a ListenStream= with an address and port"
                    )
                })?
                .ok_or_else(|| anyhow::anyhow!("systemd passed no socket at descriptor 3"))?;
            prepared(listener).map(Some)
        }
    }
}

/// `listener`, refused unless it listens, then marked close-on-exec,
/// whether or not systemd or `listenfd` marked it, so no program Davy
/// might run inherits it, and non-blocking, as tokio needs.
fn prepared(listener: std::net::TcpListener) -> anyhow::Result<std::net::TcpListener> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    listening(&listener)?;
    let flags = FdFlag::from_bits_retain(fcntl(&listener, FcntlArg::F_GETFD)?);
    fcntl(&listener, FcntlArg::F_SETFD(flags | FdFlag::FD_CLOEXEC))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Refuses a connected socket, which systemd passes with `Accept=yes`: one
/// connection per process is not how Davy serves. A connection has a peer
/// and a listening socket none. `SO_ACCEPTCONN` would say so too, but
/// macOS does not answer it, and this runs the same on both.
fn listening(socket: &std::net::TcpListener) -> anyhow::Result<()> {
    // A duplicate descriptor, read as a stream to ask for its peer, and
    // closed when it drops.
    let probe = std::net::TcpStream::from(std::os::fd::OwnedFd::from(socket.try_clone()?));
    anyhow::ensure!(
        probe.peer_addr().is_err(),
        "the socket systemd passed is a connection, not a listening socket: remove Accept=yes from the .socket unit"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_socket_meant_for_this_process_is_taken() {
        let me = 4242;
        assert_eq!(passed(None, None, me), Passed::None);
        assert_eq!(passed(None, Some("4242"), me), Passed::None);
        assert_eq!(passed(Some("1"), Some("4242"), me), Passed::One);
        // A parent's sockets, or ones from a protocol that sets no pid.
        assert_eq!(passed(Some("1"), Some("4243"), me), Passed::None);
        assert_eq!(passed(Some("1"), None, me), Passed::None);
        assert_eq!(passed(Some("1"), Some(""), me), Passed::None);
        assert_eq!(passed(Some("1"), Some(" 4242"), me), Passed::None);
        assert_eq!(passed(Some("0"), Some("4242"), me), Passed::None);
        assert!(matches!(
            passed(Some("2"), Some("4242"), me),
            Passed::Refused(_)
        ));
        assert!(matches!(
            passed(Some("x"), Some("4242"), me),
            Passed::Refused(_)
        ));
        assert!(matches!(
            passed(Some("-1"), Some("4242"), me),
            Passed::Refused(_)
        ));
    }

    #[test]
    fn a_connected_socket_is_refused_and_a_listening_one_taken() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listening(&listener).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::net::TcpStream::connect(addr).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let accepted = std::net::TcpListener::from(std::os::fd::OwnedFd::from(accepted));
        let refused = listening(&accepted).unwrap_err().to_string();
        assert!(refused.contains("Accept=yes"), "{refused}");
        drop(client);
    }

    #[test]
    fn a_passed_socket_is_marked_close_on_exec_and_non_blocking() {
        use nix::fcntl::{FcntlArg, FdFlag, fcntl};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        // As a launcher that is not systemd may pass it.
        fcntl(&listener, FcntlArg::F_SETFD(FdFlag::empty())).unwrap();
        let listener = prepared(listener).unwrap();
        let flags = FdFlag::from_bits_retain(fcntl(&listener, FcntlArg::F_GETFD).unwrap());
        assert!(flags.contains(FdFlag::FD_CLOEXEC));
        let would_block = listener.accept().unwrap_err().kind();
        assert_eq!(would_block, std::io::ErrorKind::WouldBlock);
    }
}
