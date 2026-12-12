//! CPI Log Lens as a desktop app: a window around the server that runs inside the same process.
// No console window for a release build on Windows.
#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod shell;

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn main() {
    shell::run();
}

/// The window needs the system web view of macOS or Windows; on other systems the crate only builds its logic.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn main() -> std::process::ExitCode {
    eprintln!(
        "The CPI Log Lens desktop app exists for macOS and Windows. For Linux use `cpi-log-lens serve` (Docker)."
    );
    std::process::ExitCode::FAILURE
}
