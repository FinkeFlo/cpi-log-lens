use std::path::PathBuf;
use tauri::{WebviewUrl, WebviewWindowBuilder};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (db, frontend, extra, port) = (a[1].clone(), PathBuf::from(&a[2]), PathBuf::from(&a[3]), a[4].parse::<u16>().unwrap());
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (addr, _pool) = rt.block_on(spike::server::serve(&db, frontend, Some(extra), port)).unwrap();
    let url = format!("http://127.0.0.1:{}/{}", addr.port(), a.get(5).map(String::as_str).unwrap_or(""));
    tauri::Builder::default()
        .setup(move |app| {
            WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url.parse().unwrap()))
                .title("CPI Log Lens (spike)")
                .inner_size(1280.0, 860.0)
                .build()?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
