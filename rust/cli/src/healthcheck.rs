//! `cpi-log-lens healthcheck`: asks a running server whether it is alive (`GET /healthz`) and exits 0 or 1.
//!
//! It is the `HEALTHCHECK` of the Docker image, whose runtime has no shell, no curl and no Python. Plain `std::net`, no
//! HTTP client: it opens one connection to the local port, sends one request and reads the status line.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

/// What the status line of a healthy answer starts with.
const OK_STATUS: &[u8] = b"HTTP/1.1 200";

/// Asks `GET /healthz` of the server at `addr`; `Ok` only for a `200`. The whole check, connecting and waiting for the
/// answer together, takes at most `timeout`.
pub fn check(addr: SocketAddr, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let mut stream =
        TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("cannot connect to {addr}: {e}"))?;
    stream.set_write_timeout(Some(remaining(deadline)?)).map_err(|e| e.to_string())?;
    let request =
        format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAccept: application/json\r\n\r\n");
    stream.write_all(request.as_bytes()).map_err(|e| format!("cannot send the request to {addr}: {e}"))?;

    let mut status = [0u8; OK_STATUS.len()];
    let mut read = 0;
    while read < status.len() {
        stream.set_read_timeout(Some(remaining(deadline)?)).map_err(|e| e.to_string())?;
        match stream.read(&mut status[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(format!("no answer from {addr} within {} s", timeout.as_secs_f64()));
            }
            Err(e) => return Err(format!("cannot read the answer of {addr}: {e}")),
        }
    }
    if status[..read] == *OK_STATUS {
        Ok(())
    } else {
        Err(format!("{addr} did not answer 200: {:?}", String::from_utf8_lossy(&status[..read])))
    }
}

/// The time left until `deadline`; an error once it has passed (a zero timeout would mean "wait forever").
fn remaining(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| "the check took too long".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::thread::{self, JoinHandle};

    const SECOND: Duration = Duration::from_secs(1);

    /// How long a test server waits for the client: a broken `check` must fail a test, not hang it.
    const PATIENCE: Duration = Duration::from_secs(5);

    /// Accepts one connection; `None` if nobody connects within `PATIENCE`.
    fn accept_one(listener: &TcpListener) -> Option<TcpStream> {
        listener.set_nonblocking(true).expect("non-blocking");
        let give_up = Instant::now() + PATIENCE;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).expect("blocking");
                    stream.set_read_timeout(Some(PATIENCE)).expect("read timeout");
                    return Some(stream);
                }
                Err(_) if Instant::now() < give_up => thread::sleep(Duration::from_millis(10)),
                Err(_) => return None,
            }
        }
    }

    /// A server that answers one connection with `reply` (after reading the request head) and hands the head back
    /// (empty if nobody connected).
    fn serve_once(reply: &'static [u8]) -> (SocketAddr, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("address");
        let handle = thread::spawn(move || {
            let Some(stream) = accept_one(&listener) else {
                return String::new();
            };
            let mut head = String::new();
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let mut stream = stream;
            let _ = stream.write_all(reply);
            head
        });
        (addr, handle)
    }

    #[test]
    fn a_200_answer_is_healthy_and_the_request_is_get_healthz() {
        let (addr, server) = serve_once(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}");
        assert_eq!(check(addr, SECOND), Ok(()));
        let head = server.join().expect("server thread");
        assert!(head.starts_with("GET /healthz HTTP/1.1\r\n"), "request head: {head:?}");
        assert!(head.contains(&format!("Host: {addr}\r\n")), "request head: {head:?}");
    }

    #[test]
    fn any_other_status_is_unhealthy() {
        for reply in [
            &b"HTTP/1.1 503 Service Unavailable\r\n\r\n"[..],
            b"HTTP/1.1 400 Bad Request\r\n\r\n",
            b"HTTP/1.1 301 Moved\r\n\r\n",
        ] {
            let (addr, server) = serve_once(reply);
            let error = check(addr, SECOND).expect_err("not healthy");
            assert!(error.contains("did not answer 200"), "{error}");
            server.join().expect("server thread");
        }
    }

    #[test]
    fn something_that_does_not_speak_http_is_unhealthy() {
        let (addr, server) = serve_once(b"SSH-2.0-OpenSSH_9.2\r\n");
        assert!(check(addr, SECOND).is_err());
        server.join().expect("server thread");
    }

    #[test]
    fn a_connection_closed_without_an_answer_is_unhealthy() {
        let (addr, server) = serve_once(b"");
        let error = check(addr, SECOND).expect_err("not healthy");
        assert!(error.contains("did not answer 200"), "{error}");
        server.join().expect("server thread");
    }

    #[test]
    fn nothing_listening_is_unhealthy() {
        let addr = {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            listener.local_addr().expect("address")
        }; // the listener is closed: the port refuses connections
        let error = check(addr, SECOND).expect_err("not healthy");
        assert!(error.contains("cannot connect"), "{error}");
    }

    #[test]
    fn a_server_that_never_answers_is_given_up_on_at_the_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("address");
        let started = Instant::now();
        let error = check(addr, Duration::from_millis(300)).expect_err("not healthy"); // accepted by the kernel, never read
        let took = started.elapsed();
        assert!(error.contains("no answer"), "{error}");
        assert!(took >= Duration::from_millis(250) && took < Duration::from_secs(5), "took {took:?}");
        drop(listener);
    }

    #[test]
    fn a_server_that_answers_in_small_pieces_is_still_understood() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("address");
        let server = thread::spawn(move || {
            let Some(mut stream) = accept_one(&listener) else {
                return;
            };
            let mut request = [0u8; 512];
            let _ = stream.read(&mut request);
            for piece in [&b"HTT"[..], b"P/1.1", b" 200 OK\r\n\r\n"] {
                let _ = stream.write_all(piece);
                let _ = stream.flush();
                thread::sleep(Duration::from_millis(30));
            }
        });
        assert_eq!(check(addr, SECOND), Ok(()));
        server.join().expect("server thread");
    }
}
