use spike::*;
use duckdb::{Connection, params};
use std::path::PathBuf;
use std::time::Instant;

fn timed<T>(name: &str, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let r = f();
    println!("{}", serde_json::json!({"rs_query": name, "ms": (t.elapsed().as_secs_f64() * 1000.0).round()}));
    r
}

fn main() -> duckdb::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("");
    match cmd {
        // dbspike open <db>: open a database made by the Python app and read it
        "open" => {
            let conn = Connection::open_with_flags(&args[2], config("256MB", "64MB")?)?;
            let version: String = conn.query_row("SELECT version()", [], |r| r.get(0))?;
            let storage: String = conn.query_row(
                "SELECT tags['storage_version'] FROM duckdb_databases() WHERE database_name = current_database()", [], |r| r.get(0))?;
            let n: i64 = conn.query_row("SELECT count(*) FROM logs", [], |r| r.get(0))?;
            let schema: i64 = conn.query_row("SELECT max(version) FROM schema_version", [], |r| r.get(0))?;
            println!("{}", serde_json::json!({"duckdb": version, "storage": storage, "logs": n, "schema_version": schema}));
        }
        // dbspike import <empty-db> <db-out> <log file>
        "import" => {
            let (src, dst, file) = (&args[2], &args[3], PathBuf::from(&args[4]));
            std::fs::copy(src, dst).unwrap();
            let conn = Connection::open_with_flags(dst, config("256MB", "64MB")?)?;
            let parser = Parser::new();
            let before = peak_rss_mb();
            let t = Instant::now();
            let n = import_file(&conn, &parser, "scale", "trace", &file)?;
            println!("{}", serde_json::json!({
                "rs_import_rows": n, "rs_import_s": (t.elapsed().as_secs_f64() * 100.0).round() / 100.0,
                "rs_rss_growth_mb": (peak_rss_mb() - before).round()}));
        }
        // dbspike bench <db>: the queries of the scale test
        "bench" => {
            let conn = Connection::open_with_flags(&args[2], config("256MB", "64MB")?)?;
            let cols = "id, tenant, log_type, filename, timestamp, level, logger, iflow, message, ip, node, imported_at";
            let span = "timestamp >= '2026-01-15' AND timestamp < '2026-02-16'";
            let page = |extra: &str, p: &[&dyn duckdb::ToSql]| -> duckdb::Result<usize> {
                let sql = format!("SELECT {cols} FROM logs WHERE {span} {extra} ORDER BY timestamp DESC, id DESC LIMIT 101");
                let mut st = conn.prepare(&sql)?;
                let mut rows = st.query(p)?;
                let mut n = 0;
                while let Some(r) = rows.next()? { let _: i64 = r.get(0)?; let _: String = r.get(8)?; n += 1; }
                Ok(n)
            };
            timed("first page", || page("AND tenant = ?", &[&"scale"])).unwrap();
            timed("level ERROR", || page("AND upper(level) = ?", &[&"ERROR"])).unwrap();
            timed("iflow", || page("AND iflow = ?", &[&"Scale_Flow_7"])).unwrap();
            timed("grep needle", || page("AND message ILIKE ? ESCAPE '\\'", &[&"%needle%"])).unwrap();
            timed("count", || conn.query_row(&format!("SELECT count(*) FROM logs WHERE {span}"), [], |r| r.get::<_, i64>(0))).unwrap();
            timed("stats levels", || {
                let mut st = conn.prepare("SELECT upper(level), count(*) FROM logs GROUP BY 1 ORDER BY 2 DESC").unwrap();
                st.query_map(params![], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).unwrap().count()
            });
            timed("stats hourly", || {
                let mut st = conn.prepare("SELECT strftime(timestamp, '%Y-%m-%d %H') h, count(*) FROM logs GROUP BY h").unwrap();
                st.query_map(params![], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).unwrap().count()
            });
            println!("{}", serde_json::json!({"rs_peak_rss_mb": peak_rss_mb().round()}));
        }
        _ => eprintln!("usage: dbspike open|import|bench"),
    }
    Ok(())
}
