//! Small decisions of the window glue that can be tested without a window: which addresses the window may show and
//! how "Open data folder" asks the system to show a folder.

use crate::folders::Os;
use std::ffi::OsString;
use std::path::Path;

/// The window shows the app's own server and nothing else: a link to another site is refused, not followed (the
/// page of a foreign site would run inside the app's window).
pub fn allows_navigation(scheme: &str, host: Option<&str>, port: Option<u16>, own_port: u16) -> bool {
    (scheme == "http" && host == Some("127.0.0.1") && port == Some(own_port)) || scheme == "about"
}

/// The program and arguments that show `folder` in the system's file manager.
pub fn open_folder_command(os: Os, folder: &Path) -> (&'static str, Vec<OsString>) {
    let program = match os {
        Os::MacOs => "open",
        Os::Windows => "explorer",
        Os::Other => "xdg-open",
    };
    (program, vec![folder.as_os_str().to_owned()])
}

/// Shows `folder` in the file manager. The file manager's exit code is not a measure of success (Explorer answers 1
/// even when it opened the folder): only a program that cannot be started is an error.
pub fn open_folder(folder: &Path) -> std::io::Result<()> {
    let (program, args) = open_folder_command(Os::current(), folder);
    std::process::Command::new(program).args(args).spawn().map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_apps_own_server_may_be_shown() {
        assert!(allows_navigation("http", Some("127.0.0.1"), Some(47831), 47831));
        assert!(allows_navigation("about", None, None, 47831), "about:blank");
        for (scheme, host, port) in [
            ("http", Some("127.0.0.1"), Some(8080)),
            ("http", Some("127.0.0.1"), None),
            ("http", Some("localhost"), Some(47831)),
            ("http", Some("evil.example"), Some(47831)),
            ("https", Some("127.0.0.1"), Some(47831)),
            ("file", None, None),
            ("javascript", None, None),
        ] {
            assert!(!allows_navigation(scheme, host, port, 47831), "{scheme} {host:?} {port:?}");
        }
    }

    #[test]
    fn each_system_opens_the_folder_with_its_own_program() {
        let folder = Path::new("/some/where");
        for (os, program) in [(Os::MacOs, "open"), (Os::Windows, "explorer"), (Os::Other, "xdg-open")] {
            let (found, args) = open_folder_command(os, folder);
            assert_eq!((found, args), (program, vec![OsString::from("/some/where")]));
        }
    }
}
