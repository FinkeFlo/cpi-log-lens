//! The port of the window's server. It has to stay the same from one start to the next: the web view keeps
//! `localStorage` (theme, fetch selection, page size) per origin, and the port is part of the origin.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use tokio::net::TcpListener;

/// The port the app prefers. Not in the range the system hands out to outgoing connections.
pub const PREFERRED_PORT: u16 = 47831;
/// Changes the preferred port (for a second copy of the app, or to avoid a clash).
pub const PORT_VARIABLE: &str = "CPI_LOG_LENS_PORT";

/// The preferred port: `CPI_LOG_LENS_PORT` or the default. Empty counts as unset; `0` means any free port.
pub fn preferred_port(lookup: impl Fn(&str) -> Option<String>) -> Result<u16, String> {
    match lookup(PORT_VARIABLE).filter(|value| !value.is_empty()) {
        None => Ok(PREFERRED_PORT),
        Some(value) => {
            value.trim().parse().map_err(|_| format!("{PORT_VARIABLE}: {value:?} is not a port number (0 to 65535)"))
        }
    }
}

#[derive(Debug)]
pub struct Bound {
    pub listener: TcpListener,
    pub port: u16,
    /// The preferred port was taken and another one was chosen.
    pub fell_back: bool,
}

/// Listens on `127.0.0.1` (never on other interfaces) on `preferred`, or on a free port if that is taken.
pub async fn bind(preferred: u16) -> io::Result<Bound> {
    match TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, preferred))).await {
        Ok(listener) => {
            let port = listener.local_addr()?.port();
            Ok(Bound { listener, port, fell_back: false })
        }
        Err(taken) => {
            let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
            let port = listener.local_addr()?.port();
            tracing::warn!(
                target: "cpi",
                "port {preferred} is not available ({taken}): listening on {port} instead; the window starts with empty \
                 browser storage (theme, fetch selection) because the address changed"
            );
            Ok(Bound { listener, port, fell_back: true })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(value: Option<&'static str>) -> impl Fn(&str) -> Option<String> {
        move |name| (name == PORT_VARIABLE).then(|| value.map(str::to_owned)).flatten()
    }

    #[test]
    fn the_default_port_is_the_fixed_one() {
        assert_eq!(preferred_port(env(None)), Ok(47831));
        assert_eq!(preferred_port(env(Some(""))), Ok(47831));
    }

    #[test]
    fn the_variable_changes_the_preferred_port() {
        assert_eq!(preferred_port(env(Some("5000"))), Ok(5000));
        assert_eq!(preferred_port(env(Some(" 5001 "))), Ok(5001));
        assert_eq!(preferred_port(env(Some("0"))), Ok(0));
    }

    #[test]
    fn a_value_that_is_no_port_is_refused_naming_the_variable() {
        for bad in ["http", "70000", "-1", "80.5"] {
            let message = preferred_port(env(Some(bad))).unwrap_err();
            assert!(message.starts_with("CPI_LOG_LENS_PORT:"), "{message}");
        }
    }

    #[tokio::test]
    async fn a_free_preferred_port_is_used() {
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let free = probe.local_addr().unwrap().port();
        drop(probe);
        let bound = bind(free).await.unwrap();
        assert_eq!((bound.port, bound.fell_back), (free, false));
        assert_eq!(bound.listener.local_addr().unwrap().ip(), Ipv4Addr::LOCALHOST);
    }

    #[tokio::test]
    async fn a_taken_port_falls_back_to_a_free_one_on_the_loopback() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let taken = occupied.local_addr().unwrap().port();
        let bound = bind(taken).await.unwrap();
        assert!(bound.fell_back);
        assert_ne!(bound.port, taken);
        assert_eq!(bound.listener.local_addr().unwrap(), SocketAddr::from((Ipv4Addr::LOCALHOST, bound.port)));
    }

    #[tokio::test]
    async fn port_zero_means_any_free_port_and_is_not_a_fallback() {
        let bound = bind(0).await.unwrap();
        assert!(!bound.fell_back);
        assert_ne!(bound.port, 0);
    }
}
