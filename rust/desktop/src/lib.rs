//! The logic of the desktop app, without any window: where the files live, the settings, the port, how the app
//! quits. The window itself (Tauri, `shell.rs` of the binary) only wires these together and exists on macOS and
//! Windows; everything here is built and tested everywhere.

pub mod folders;
pub mod lifecycle;
pub mod logfile;
pub mod port;
pub mod settings;
pub mod shell_support;
