use std::path::PathBuf;

#[tokio::main]
async fn main() {
    let a: Vec<String> = std::env::args().collect();
    let port: u16 = a.get(3).and_then(|p| p.parse().ok()).unwrap_or(0);
    let (addr, _pool) = spike::server::serve(&a[1], PathBuf::from(&a[2]), None, port).await.unwrap();
    println!("listening on http://{addr}");
    tokio::signal::ctrl_c().await.unwrap();
}
