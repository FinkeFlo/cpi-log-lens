//! `cpi-log-lens serve`: the headless server (Docker, scripts). Configuration is read from environment variables.
//! `cpi-log-lens healthcheck` asks a running one whether it is alive (the `HEALTHCHECK` of the Docker image).

mod healthcheck;

use clap::{Parser, Subcommand};
use cpi_log_lens_server::config::Settings;
use cpi_log_lens_server::logging;
use std::net::{IpAddr, SocketAddr};
use std::process::ExitCode;
use std::time::Duration;
use tokio::net::TcpListener;

#[derive(Parser)]
#[command(name = "cpi-log-lens", version, about = "Browse and search SAP Cloud Integration logs")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start the web server (settings come from environment variables, see the README)
    Serve {
        /// Address to listen on; use 0.0.0.0 inside a container
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Port to listen on
        #[arg(long, default_value_t = 8080)]
        port: u16,
    },
    /// Ask a running server whether it is alive (GET /healthz): exit code 0 if it answers 200, 1 if not
    Healthcheck {
        /// Address of the server (an IP address)
        #[arg(long, default_value = "127.0.0.1")]
        host: IpAddr,
        /// Port of the server
        #[arg(long, default_value_t = 8080)]
        port: u16,
        /// Seconds to wait for the answer, connecting included
        #[arg(long, default_value_t = 4.0)]
        timeout: f64,
    },
}

/// Resolves when the process is asked to stop (Ctrl-C, or SIGTERM from Docker).
async fn stop_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!(target: "cpi", "shutting down");
}

async fn serve(host: &str, port: u16) -> Result<(), String> {
    let settings = Settings::from_env().map_err(|e| e.to_string())?;
    logging::init(settings.log_level, settings.log_format);
    let addr: SocketAddr = format!("{}:{port}", if host.contains(':') { format!("[{host}]") } else { host.to_owned() })
        .parse()
        .map_err(|e| format!("invalid address {host}:{port}: {e}"))?;
    let listener = TcpListener::bind(addr).await.map_err(|e| format!("cannot listen on {addr}: {e}"))?;
    cpi_log_lens_server::serve(listener, settings, stop_signal()).await.map_err(|e| e.to_string())
}

/// The `--timeout` of the healthcheck: seconds, positive and finite.
fn timeout_from_secs(seconds: f64) -> Result<Duration, String> {
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|timeout| !timeout.is_zero())
        .ok_or_else(|| format!("invalid timeout: {seconds} (seconds, greater than 0)"))
}

#[tokio::main]
async fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::Serve { host, port } => serve(&host, port).await,
        // A short blocking call: nothing else runs in this process.
        Command::Healthcheck { host, port, timeout } => {
            timeout_from_secs(timeout).and_then(|timeout| healthcheck::check(SocketAddr::new(host, port), timeout))
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Command {
        Cli::try_parse_from(std::iter::once("cpi-log-lens").chain(args.iter().copied()))
            .expect("valid arguments")
            .command
    }

    #[test]
    fn the_arguments_of_the_docker_image_parse() {
        // What the Dockerfile runs (CMD and HEALTHCHECK).
        assert!(matches!(
            parse(&["serve", "--host", "0.0.0.0", "--port", "8080"]),
            Command::Serve { host, port: 8080 } if host == "0.0.0.0"
        ));
        assert!(matches!(
            parse(&["healthcheck", "--port", "8080"]),
            Command::Healthcheck { host, port: 8080, timeout } if host.is_loopback() && timeout > 0.0
        ));
    }

    #[test]
    fn the_healthcheck_host_must_be_an_ip_address() {
        assert!(Cli::try_parse_from(["cpi-log-lens", "healthcheck", "--host", "not-an-ip"]).is_err());
    }

    #[test]
    fn the_healthcheck_timeout_must_be_positive_and_finite() {
        assert_eq!(timeout_from_secs(4.0), Ok(Duration::from_secs(4)));
        assert_eq!(timeout_from_secs(0.5), Ok(Duration::from_millis(500)));
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(timeout_from_secs(bad).is_err(), "{bad} must be refused");
        }
    }
}
