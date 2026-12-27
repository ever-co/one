//! systemd readiness and the watchdog (IA §10.1): `READY=1` once running, `WATCHDOG=1` every 20 s but
//! only while the supervisor loop is turning, `STOPPING=1` on the way out. Without `NOTIFY_SOCKET`
//! (pods, containers, tests) nothing is sent.

/// Sends one state line to `$NOTIFY_SOCKET`; `false` when there is none or it failed.
#[must_use]
pub fn sd_notify(state: &str) -> bool {
    std::env::var_os("NOTIFY_SOCKET").is_some_and(|socket| notify_to(&socket, state))
}

/// Sends one state line to `socket` (a path, or `@name` in the abstract namespace).
#[must_use]
pub fn notify_to(socket: &std::ffi::OsStr, state: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::linux::net::SocketAddrExt as _;
        use std::os::unix::net::{SocketAddr, UnixDatagram};
        let Ok(datagram) = UnixDatagram::unbound() else {
            return false;
        };
        if let Some(name) = socket.as_encoded_bytes().strip_prefix(b"@") {
            SocketAddr::from_abstract_name(name)
                .and_then(|addr| datagram.send_to_addr(state.as_bytes(), &addr))
                .is_ok()
        } else {
            datagram.send_to(state.as_bytes(), socket).is_ok()
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (socket, state);
        false
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn a_datagram_reaches_the_socket() {
        let dir = std::env::temp_dir().join(format!("ia-notify-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notify.sock");
        let server = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        assert!(super::notify_to(path.as_os_str(), "WATCHDOG=1"));
        let mut buf = [0u8; 32];
        let n = server.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"WATCHDOG=1");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_socket_is_not_an_error() {
        assert!(!super::notify_to(
            std::ffi::OsStr::new("/nonexistent/notify.sock"),
            "READY=1"
        ));
    }
}
