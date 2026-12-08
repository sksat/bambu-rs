//! Listening for printer announcements (see [`crate::core::ssdp`]).

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};

use crate::core::ssdp::{Announcement, parse_notify};

/// The port the A1 mini's announcements arrive on.
pub const SSDP_PORT: u16 = 2021;

#[derive(Debug, thiserror::Error)]
pub enum DiscoverError {
    #[error("cannot listen on UDP {port}: {source}")]
    Bind { port: u16, source: std::io::Error },
    #[error("receiving announcements failed: {0}")]
    Recv(std::io::Error),
    #[error("a listening window of {0:?} is too long")]
    Window(Duration),
}

/// Collect announcements for `window`, one per serial (the latest wins).
/// Returns early once `stop_at_serial` has been heard.
pub fn listen(
    port: u16,
    window: Duration,
    stop_at_serial: Option<&str>,
) -> Result<Vec<Announcement>, DiscoverError> {
    let deadline = Instant::now()
        .checked_add(window)
        .ok_or(DiscoverError::Window(window))?;
    let socket = bind(port).map_err(|source| DiscoverError::Bind { port, source })?;
    let mut seen: BTreeMap<String, Announcement> = BTreeMap::new();
    let mut buf = [0u8; 2048];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        socket
            .set_read_timeout(Some(left))
            .map_err(DiscoverError::Recv)?;
        match socket.recv_from(&mut buf) {
            Ok((n, _)) => {
                if let Some(a) = parse_notify(&buf[..n]) {
                    let done = stop_at_serial == Some(a.serial.as_str());
                    seen.insert(a.serial.clone(), a);
                    if done {
                        break;
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(DiscoverError::Recv(e)),
        }
    }
    Ok(seen.into_values().collect())
}

fn bind(port: u16) -> std::io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Sharing the port with Bambu Studio: the printer's announcements are
    // broadcasts, which Linux copies to every socket bound here, reuse-port
    // group or not (checked on the A1 mini: two `bambu discover` and a socat
    // listening at once all heard it). Only unicast is load-balanced across a
    // SO_REUSEPORT group, which is why the CLI tests send each test datagram
    // from a fresh source socket.
    socket.set_reuse_address(true)?;
    #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos"))))]
    socket.set_reuse_port(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
    Ok(socket.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/ssdp-notify-n1.txt");

    fn free_port() -> u16 {
        UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[test]
    fn an_announcement_on_the_port_is_heard() {
        let port = free_port();
        let sender = std::thread::spawn(move || {
            let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
            for _ in 0..50 {
                tx.send_to(b"not ssdp", ("127.0.0.1", port)).unwrap();
                tx.send_to(FIXTURE, ("127.0.0.1", port)).unwrap();
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let found = listen(port, Duration::from_secs(5), Some("030ABC000000000")).unwrap();
        sender.join().unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].ip, "192.0.2.10");
    }

    #[test]
    fn a_window_past_the_clock_is_refused_not_a_panic() {
        assert!(matches!(
            listen(free_port(), Duration::MAX, None),
            Err(DiscoverError::Window(_))
        ));
    }

    #[test]
    fn silence_is_an_empty_result() {
        let found = listen(free_port(), Duration::from_millis(100), None).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn the_port_can_be_shared_with_another_listener() {
        let port = free_port();
        let other = bind(port).unwrap();
        assert!(listen(port, Duration::from_millis(50), None).is_ok());
        drop(other);
    }
}
