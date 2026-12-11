"""Compares the rows the Python importer and the Rust importer stored (everything except id/imported_at)."""
import sys

import duckdb

py, rs = sys.argv[1], sys.argv[2]
c = duckdb.connect()
c.execute(f"ATTACH '{py}' AS py (READ_ONLY)")
c.execute(f"ATTACH '{rs}' AS rs (READ_ONLY)")
cols = "tenant, log_type, filename, timestamp, level, logger, iflow, message, ip, node, raw_line"
one = lambda q: c.execute(q).fetchone()[0]  # noqa: E731
result = {
    "py_rows": one("select count(*) from py.logs"),
    "rs_rows": one("select count(*) from rs.logs"),
    "only_in_py": one(f"select count(*) from (select {cols} from py.logs except select {cols} from rs.logs)"),
    "only_in_rs": one(f"select count(*) from (select {cols} from rs.logs except select {cols} from py.logs)"),
    "same_id_different_row": one("select count(*) from py.logs p join rs.logs r using (id) where p.message<>r.message or p.timestamp<>r.timestamp"),
}
print(result)
sys.exit(0 if result["py_rows"] == result["rs_rows"] and not result["only_in_py"] and not result["only_in_rs"] and not result["same_id_different_row"] else 1)
