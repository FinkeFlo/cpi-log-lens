// The host decides here (a build script is compiled for the machine that builds): the same two systems as the
// dependencies in Cargo.toml.
fn main() {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    tauri_build::build();
}
