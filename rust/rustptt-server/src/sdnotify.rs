//! The systemd notify protocol (`READY=1`, `WATCHDOG=1`, `STOPPING=1`), without libsystemd.
//! Everything is a no-op when `NOTIFY_SOCKET` is unset (Docker, a shell, Windows).

use std::ffi::OsString;
use std::io;
use std::time::Duration;

/// Longest gap between watchdog pings, whatever `WatchdogSec` says.
const MAX_PING_EVERY: Duration = Duration::from_secs(10);

/// Sends `state` to systemd. `Ok(false)` when not run by systemd (or not on Unix).
pub fn notify(state: &str) -> io::Result<bool> {
    notify_with(std::env::var_os("NOTIFY_SOCKET"), state)
}

pub(crate) fn notify_with(socket: Option<OsString>, state: &str) -> io::Result<bool> {
    let Some(socket) = socket.filter(|s| !s.is_empty()) else {
        return Ok(false);
    };
    #[cfg(unix)]
    {
        let socket = socket
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "NOTIFY_SOCKET is not UTF-8"))?;
        notify_to(socket, state)?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        let _ = (socket, state);
        Ok(false)
    }
}

/// Sends one datagram to `socket`: a path, or `@name` for an abstract socket (Linux). The socket
/// is non-blocking, so a full systemd queue is an error, never a stalled async worker.
#[cfg(unix)]
pub fn notify_to(socket: &str, state: &str) -> io::Result<()> {
    use std::os::unix::net::UnixDatagram;
    let sock = UnixDatagram::unbound()?;
    sock.set_nonblocking(true)?;
    if let Some(name) = socket.strip_prefix('@') {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
            sock.send_to_addr(state.as_bytes(), &addr)?;
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = name;
            return Err(io::Error::new(io::ErrorKind::Unsupported, "abstract socket names need Linux"));
        }
    } else {
        sock.send_to(state.as_bytes(), socket)?;
    }
    Ok(())
}

/// How often to ping the systemd watchdog, or `None` when it is off (or not meant for us).
pub fn watchdog_interval() -> Option<Duration> {
    if !cfg!(unix) {
        return None;
    }
    let usec = std::env::var("WATCHDOG_USEC").ok();
    let pid = std::env::var("WATCHDOG_PID").ok();
    interval_from(usec.as_deref(), pid.as_deref(), std::process::id())
}

/// A third of `WATCHDOG_USEC`, at most 10 s. `None` when unset, unparsable or zero, or when
/// `WATCHDOG_PID` names another process.
pub(crate) fn interval_from(usec: Option<&str>, pid: Option<&str>, my_pid: u32) -> Option<Duration> {
    if let Some(pid) = pid {
        if pid.trim().parse::<u32>().ok() != Some(my_pid) {
            return None;
        }
    }
    let usec: u64 = usec?.trim().parse().ok()?;
    if usec == 0 {
        return None;
    }
    // Floor at 1 ms: a zero period would make tokio's interval panic.
    Some(Duration::from_micros(usec / 3).clamp(Duration::from_millis(1), MAX_PING_EVERY))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_is_a_third_capped_at_ten_seconds() {
        assert_eq!(interval_from(Some("30000000"), None, 1), Some(Duration::from_secs(10)));
        assert_eq!(interval_from(Some("15000000"), None, 1), Some(Duration::from_secs(5)));
        assert_eq!(interval_from(Some("30000000"), Some("2"), 1), None);
        assert_eq!(interval_from(Some("30000000"), Some("1"), 1), Some(Duration::from_secs(10)));
        assert_eq!(interval_from(None, None, 1), None);
        assert_eq!(interval_from(Some("soon"), None, 1), None);
        assert_eq!(interval_from(Some("0"), None, 1), None);
        assert_eq!(interval_from(Some("30000000"), Some("x"), 1), None);
    }

    #[test]
    fn notify_without_socket_is_a_noop() {
        assert!(!notify_with(None, "READY=1").unwrap());
        assert!(!notify_with(Some("".into()), "READY=1").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn notify_to_delivers_to_a_path_socket() {
        use std::os::unix::net::UnixDatagram;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let rx = UnixDatagram::bind(&path).unwrap();
        notify_to(path.to_str().unwrap(), "READY=1").unwrap();
        let mut buf = [0u8; 64];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");
        // Through the env-style entry point too.
        assert!(notify_with(Some(path.clone().into_os_string()), "WATCHDOG=1").unwrap());
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"WATCHDOG=1");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn notify_to_handles_abstract_names() {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixDatagram};
        let name = format!("rustptt-test-{}", std::process::id());
        let rx = UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).unwrap()).unwrap();
        notify_to(&format!("@{name}"), "WATCHDOG=1").unwrap();
        let mut buf = [0u8; 64];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"WATCHDOG=1");
    }
}
