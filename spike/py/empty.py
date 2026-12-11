import os, sys
from pathlib import Path
d = Path(sys.argv[1]); d.mkdir(parents=True, exist_ok=True)
os.environ.update(DB_PATH=str(d / "empty.duckdb"), LOGS_DIR=str(d / "logs"), DUCKDB_MEMORY_LIMIT="256MB", TENANTS_CONFIG="/nonexistent")
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "backend"))
from app.repositories.database import Database
db = Database.open(d / "empty.duckdb")
c = db._conn
for r in c.execute("select table_name, sql from duckdb_tables()").fetchall(): print(r[0]); 
print(c.execute("select sql from duckdb_tables() where table_name in ('logs','file_imports')").fetchall())
print(c.execute("select tags from duckdb_databases() where database_name=current_database()").fetchall(), c.execute("select version from schema_version order by 1 desc limit 1").fetchall())
c.close()
