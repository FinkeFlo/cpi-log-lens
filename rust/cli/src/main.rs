//! `cpi-log-lens serve`: the headless server (Docker, scripts). Configuration is read from environment variables.

use clap::{Parser, Subcommand};
use cpi_log_lens_server::config::Settings;
use cpi_log_lens_server::logging;
use std::net::SocketAddr;
use std::process::ExitCode;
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
    cpi_log_lens_server::serve(listener, settings, stop_signal()).await.map_err(|e| format!("server error: {e}"))
}

#[tokio::main]
async fn main() -> ExitCode {
    let Command::Serve { host, port } = Cli::parse().command;
    match serve(&host, port).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}
