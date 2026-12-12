//! The window: wires the logic of the library (folders, settings, port, quitting) to Tauri. Nothing here decides
//! anything that can be tested without a window; it is checked by hand, see the release checklist in the README.

use cpi_log_lens_desktop::folders::{APP_NAME, Folders, Os};
use cpi_log_lens_desktop::lifecycle::{QUIT_BUTTON, QUIT_MESSAGE, QUIT_TITLE, Quit, STAY_BUTTON, STOP_LIMIT, Stopped};
use cpi_log_lens_desktop::{lifecycle, logfile, port, settings, shell_support};
use cpi_log_lens_server::{AppState, serve_state};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use tauri::menu::{Menu, MenuBuilder, MenuItemBuilder, SubmenuBuilder};
use tauri::{AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent, Wry};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tokio::sync::oneshot;

const WINDOW: &str = "main";
const OPEN_DATA_FOLDER: &str = "open_data_folder";
const QUIT: &str = "quit";

/// What the window shares with the server it started.
struct Shell {
    /// The server's state: the quit question asks it whether a fetch is running.
    state: AppState,
    quit: Quit,
    data_dir: PathBuf,
    /// Tells the server to stop (once).
    stop: Mutex<Option<oneshot::Sender<()>>>,
    /// The server's result when it has ended (once).
    done: Mutex<Option<oneshot::Receiver<Result<(), String>>>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn run() {
    let built = tauri::Builder::default()
        // First: a second start must be recognised before anything else (the port, the database) is touched.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| focus_window(app)))
        .plugin(tauri_plugin_dialog::init())
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                request_quit(window.app_handle(), true);
            }
        })
        .setup(|app| {
            if let Err(message) = start(app) {
                report_failed_start(app.handle(), message);
            }
            Ok(())
        })
        .build(tauri::generate_context!());
    match built {
        Ok(app) => app.run(|app, event| match event {
            // The last window went away: ask like for a close. Our own exit (after the server stopped) carries a code.
            RunEvent::ExitRequested { api, code: None, .. } if app.try_state::<Shell>().is_some() => {
                api.prevent_exit();
                request_quit(app, true);
            }
            RunEvent::Exit => stop_on_exit(app),
            _ => {}
        }),
        Err(error) => {
            eprintln!("cannot start the window: {error}");
            std::process::exit(1);
        }
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Folders, log, server and window. An error is shown to the user in a dialog and ends the app.
fn start(app: &mut tauri::App) -> Result<(), String> {
    let paths = app.path();
    let (data, local, home) = (
        paths.data_dir().map_err(|e| e.to_string())?,
        paths.local_data_dir().map_err(|e| e.to_string())?,
        paths.home_dir().map_err(|e| e.to_string())?,
    );
    let folders = Folders::resolve(Os::current(), &data, &local, &home);
    folders.create().map_err(|e| format!("Cannot create the folders of the app: {e}"))?;

    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).map(|root| root.join("frontend"));
    let frontend = match env("FRONTEND_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => settings::resolve_frontend(
            paths.resource_dir().ok().as_deref(),
            &checkout.unwrap_or_default(),
            cfg!(debug_assertions),
        )?,
    };
    let settings = settings::settings(env, &folders, &frontend).map_err(|e| e.to_string())?;
    let preferred = port::preferred_port(env)?;

    let (log, log_path) =
        logfile::open(folders.log(), logfile::MAX_BYTES).map_err(|e| format!("Cannot open the log file: {e}"))?;
    logfile::install(log, settings.log_level, settings.log_format);
    tracing::info!(target: "cpi", "CPI Log Lens starting: data in {}, log in {}", folders.data().display(), log_path.display());
    tracing::info!(target: "cpi", "UI files from {}", settings.frontend_dir.display());
    if settings::stylesheet_missing(&settings.frontend_dir) {
        tracing::warn!(target: "cpi", "{} has no tailwind.css: run scripts/build-css.sh, the UI is unstyled without it", settings.frontend_dir.display());
    }

    // The server starts here and not before the plugins above ran: a second start has left by now.
    let (bound, state) = tauri::async_runtime::block_on(async {
        let bound = port::bind(preferred).await.map_err(|e| format!("Cannot listen on 127.0.0.1: {e}"))?;
        let state = AppState::start(settings).await.map_err(|e| e.to_string())?;
        Ok::<_, String>((bound, state))
    })?;
    let own_port = bound.port;

    let (stop, stopped) = oneshot::channel::<()>();
    let (finished, done) = oneshot::channel();
    app.manage(Shell {
        state: state.clone(),
        quit: Quit::default(),
        data_dir: folders.data().to_path_buf(),
        stop: Mutex::new(Some(stop)),
        done: Mutex::new(Some(done)),
    });
    let handle = app.handle().clone();
    tauri::async_runtime::spawn(async move {
        let result = serve_state(bound.listener, state, async {
            let _ = stopped.await;
        })
        .await
        .map_err(|e| e.to_string());
        let ended_by_itself = !handle.state::<Shell>().quit.is_stopping();
        if let Err(message) = &result {
            tracing::error!(target: "cpi", "the server ended with an error: {message}");
        }
        let _ = finished.send(result.clone());
        if ended_by_itself {
            let reason = result.err().unwrap_or_else(|| "it ended without being asked to".to_owned());
            report_failed_start(&handle, format!("The server of CPI Log Lens stopped: {reason}"));
        }
    });

    let url = format!("http://127.0.0.1:{own_port}/").parse::<tauri::Url>().map_err(|e| e.to_string())?;
    let mut window = WebviewWindowBuilder::new(app, WINDOW, WebviewUrl::External(url))
        .title(APP_NAME)
        .inner_size(1360.0, 900.0)
        .min_inner_size(900.0, 600.0)
        .on_navigation(move |url| shell_support::allows_navigation(url.scheme(), url.host_str(), url.port(), own_port));
    if cfg!(windows) {
        // WebView2 takes a folder for its profile. WKWebView does not: it keeps its storage under
        // ~/Library/WebKit/<bundle identifier>, which is as stable as the identifier.
        window = window.data_directory(folders.webview().to_path_buf());
    }
    window.build().map_err(|e| format!("Cannot open the window: {e}"))?;

    let menu = build_menu(app.handle()).map_err(|e| e.to_string())?;
    app.set_menu(menu).map_err(|e| e.to_string())?;
    app.on_menu_event(|app, event| match event.id().as_ref() {
        OPEN_DATA_FOLDER => open_data_folder(app),
        QUIT => request_quit(app, true),
        _ => {}
    });

    let handle = app.handle().clone();
    tauri::async_runtime::spawn(async move {
        stop_signal().await;
        request_quit(&handle, false);
    });
    Ok(())
}

fn build_menu(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
    let macos = Os::current() == Os::MacOs;
    let open = MenuItemBuilder::with_id(OPEN_DATA_FOLDER, "Open Data Folder").build(app)?;
    let quit = MenuItemBuilder::with_id(QUIT, if macos { format!("Quit {APP_NAME}") } else { "Quit".to_owned() })
        .accelerator("CmdOrCtrl+Q")
        .build(app)?;
    let mut first = SubmenuBuilder::new(app, if macos { APP_NAME } else { "File" });
    if macos {
        first = first.about(None).separator();
    }
    first = first.item(&open).separator();
    if macos {
        first = first.services().separator().hide().hide_others().show_all().separator();
    }
    let first = first.item(&quit).build()?;
    // Without an Edit menu Cmd+C and Cmd+V do nothing in a macOS web view.
    let edit = SubmenuBuilder::new(app, "Edit").undo().redo().separator().cut().copy().paste().select_all().build()?;
    let window = SubmenuBuilder::new(app, "Window").minimize().maximize().separator().close_window().build()?;
    MenuBuilder::new(app).items(&[&first, &edit, &window]).build()
}

fn open_data_folder(app: &AppHandle) {
    let Some(shell) = app.try_state::<Shell>() else { return };
    if let Err(error) = shell_support::open_folder(&shell.data_dir) {
        tracing::error!(target: "cpi", "cannot open {}: {error}", shell.data_dir.display());
    }
}

/// A second start of the app brings the first one's window to the front.
fn focus_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(WINDOW) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// The one way out: window closed, Quit item, Cmd+Q (`ask`), or a signal (no question). Asks first if a fetch is
/// running, hides the window, stops the server (the database is checkpointed and closed), then leaves.
fn request_quit(app: &AppHandle, ask: bool) {
    let Some(shell) = app.try_state::<Shell>() else {
        app.exit(0);
        return;
    };
    if !shell.quit.begin() {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let shell = app.state::<Shell>();
        if ask && shell.state.fetch.is_running() {
            let dialog_app = app.clone();
            let confirmed = tauri::async_runtime::spawn_blocking(move || {
                dialog_app
                    .dialog()
                    .message(QUIT_MESSAGE)
                    .title(QUIT_TITLE)
                    .kind(MessageDialogKind::Warning)
                    .buttons(MessageDialogButtons::OkCancelCustom(QUIT_BUTTON.to_owned(), STAY_BUTTON.to_owned()))
                    .blocking_show()
            })
            .await
            .unwrap_or(false);
            if !confirmed {
                shell.quit.cancel();
                return;
            }
        }
        shell.quit.stopping();
        if let Some(window) = app.get_webview_window(WINDOW) {
            let _ = window.hide();
        }
        app.exit(stop_and_log(&shell).await);
    });
}

/// Stops the server (once: the second caller finds nothing to do) and says how it went. The exit code to leave with.
async fn stop_and_log(shell: &Shell) -> i32 {
    let (stop, done) = (locked(&shell.stop).take(), locked(&shell.done).take());
    let (Some(stop), Some(done)) = (stop, done) else { return 0 };
    let server = async move {
        match done.await {
            Ok(result) => result,
            Err(e) => Err(e.to_string()),
        }
    };
    match lifecycle::stop_server(stop, server, STOP_LIMIT).await {
        Stopped::Clean => {
            tracing::info!(target: "cpi", "stopped");
            0
        }
        Stopped::Failed(message) => {
            tracing::error!(target: "cpi", "the server stopped with an error: {message}");
            1
        }
        Stopped::TimedOut => {
            tracing::error!(target: "cpi", "the server did not stop within {} s: leaving anyway", STOP_LIMIT.as_secs());
            1
        }
    }
}

/// The system ends the app without asking us (Dock > Quit, an Apple event, logging out): macOS calls `terminate:`,
/// which goes straight to `RunEvent::Exit`. No question is possible any more, but the server still stops properly:
/// a fetch is cancelled, the database checkpointed and closed. A quit that went through `request_quit` has done
/// this already.
fn stop_on_exit(app: &AppHandle) {
    let Some(shell) = app.try_state::<Shell>() else { return };
    shell.quit.stopping();
    if let Some(window) = app.get_webview_window(WINDOW) {
        let _ = window.hide();
    }
    tauri::async_runtime::block_on(stop_and_log(&shell));
}

/// A failure the user has to see (there is no console): a dialog, then the app ends.
fn report_failed_start(app: &AppHandle, message: String) {
    eprintln!("{message}");
    tracing::error!(target: "cpi", "{message}");
    let app = app.clone();
    // The dialog must not run on the thread of the event loop.
    std::thread::spawn(move || {
        app.dialog().message(message).title("CPI Log Lens").kind(MessageDialogKind::Error).blocking_show();
        app.exit(1);
    });
}

/// Resolves when the process is asked to stop (Ctrl-C, or SIGTERM from the system).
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
    tracing::info!(target: "cpi", "asked to stop by a signal");
}
