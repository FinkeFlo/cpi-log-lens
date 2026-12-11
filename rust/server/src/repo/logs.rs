//! Log entries: the list with its cursors, the entry detail, the IFlow list and the statistics
//! (`backend/app/repositories/logs.py`). Writing entries (import, cleanup, clear) follows with their endpoints.

use crate::db::{Database, DbError};
use crate::moment::{self, Stamp};
use duckdb::types::{TimeUnit, Value as Sql};
use duckdb::{Connection, OptionalExt, Row, params_from_iter};
use regex::Regex;
use serde_json::{Map, Number, Value, json};
use std::fmt;
use std::sync::LazyLock;

/// Columns of the log list. `raw_line` (the full original line, often as large as the message again) is left out:
/// it is only shown in the detail view.
const LIST_COLUMNS: &str =
    "id, tenant, log_type, filename, timestamp, level, logger, iflow, message, ip, node, imported_at";
/// CPI timestamps have whole seconds, so many entries share one. The id breaks the tie: without it a page boundary
/// between them could show an entry twice or skip it.
const NEWEST_FIRST: &str = "ORDER BY timestamp DESC, id DESC";
const OLDEST_FIRST: &str = "ORDER BY timestamp ASC, id ASC";
/// The largest BIGINT: a cursor with it stands for the end of its timestamp.
pub const MAX_ENTRY_ID: i64 = i64::MAX;

type Params = Vec<Sql>;

fn text(value: &str) -> Sql {
    Sql::Text(value.to_owned())
}

// ── values as JSON ───────────────────────────────────────────────────────────

/// A DuckDB value the way the API writes it: timestamps like Python's `datetime.isoformat()`, wide integers as
/// numbers.
pub fn value_to_json(value: Sql) -> Value {
    match value {
        Sql::Null => Value::Null,
        Sql::Boolean(b) => Value::Bool(b),
        Sql::TinyInt(n) => json!(n),
        Sql::SmallInt(n) => json!(n),
        Sql::Int(n) => json!(n),
        Sql::BigInt(n) => json!(n),
        Sql::UTinyInt(n) => json!(n),
        Sql::USmallInt(n) => json!(n),
        Sql::UInt(n) => json!(n),
        Sql::UBigInt(n) => json!(n),
        Sql::HugeInt(n) => i64::try_from(n).map_or_else(|_| Value::String(n.to_string()), |n| json!(n)),
        Sql::Float(n) => Number::from_f64(f64::from(n)).map_or(Value::Null, Value::Number),
        Sql::Double(n) => Number::from_f64(n).map_or(Value::Null, Value::Number),
        Sql::Text(s) => Value::String(s),
        Sql::Timestamp(unit, n) => {
            let micros = match unit {
                TimeUnit::Second => n.saturating_mul(1_000_000),
                TimeUnit::Millisecond => n.saturating_mul(1000),
                TimeUnit::Microsecond => n,
                TimeUnit::Nanosecond => n / 1000,
            };
            moment::from_micros(micros).map_or(Value::Null, |stamp| Value::String(moment::iso_t(stamp)))
        }
        other => Value::String(format!("{other:?}")),
    }
}

/// A row as a JSON object with the names of its columns.
fn object(row: &Row<'_>) -> duckdb::Result<Value> {
    let statement = row.as_ref();
    let mut fields = Map::new();
    for index in 0..statement.column_count() {
        fields.insert(statement.column_name(index)?.clone(), value_to_json(row.get::<_, Sql>(index)?));
    }
    Ok(Value::Object(fields))
}

fn objects(conn: &Connection, sql: &str, params: Params) -> duckdb::Result<Vec<Value>> {
    conn.prepare(sql)?.query_map(params_from_iter(params), object)?.collect()
}

fn scalar_i64(conn: &Connection, sql: &str, params: Params) -> duckdb::Result<i64> {
    Ok(conn.query_row(sql, params_from_iter(params), |row| row.get::<_, Option<i64>>(0))?.unwrap_or(0))
}

// ── the filters ──────────────────────────────────────────────────────────────

/// "Contains this text" as an ILIKE pattern: `%`, `_` and `\` in the term are literal characters.
fn contains(term: &str) -> String {
    format!("%{}%", term.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"))
}

/// The filters of the log list. Empty text means no filter, like `None`.
#[derive(Debug, Clone, Default)]
pub struct Filters {
    pub tenant: Option<String>,
    pub level: Option<String>,
    pub iflow: Option<String>,
    pub grep: Option<String>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
}

fn set(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| !v.is_empty())
}

impl Filters {
    /// WHERE conditions (joined with AND) and their parameters.
    fn conditions(&self) -> (Vec<String>, Params) {
        let (mut conditions, mut params) = (Vec::new(), Vec::new());
        if let Some(tenant) = set(&self.tenant).filter(|t| *t != "all") {
            conditions.push("tenant = ?".to_owned());
            params.push(text(tenant));
        }
        if let Some(level) = set(&self.level).filter(|l| *l != "ALL") {
            conditions.push("upper(level) = ?".to_owned());
            params.push(Sql::Text(level.to_uppercase()));
        }
        if let Some(iflow) = set(&self.iflow) {
            conditions.push("iflow ILIKE ? ESCAPE '\\'".to_owned());
            params.push(Sql::Text(contains(iflow)));
        }
        if let Some(grep) = set(&self.grep) {
            conditions.push("(message ILIKE ? ESCAPE '\\' OR logger ILIKE ? ESCAPE '\\')".to_owned());
            params.extend([Sql::Text(contains(grep)), Sql::Text(contains(grep))]);
        }
        if let Some(from) = set(&self.date_from) {
            conditions.push("timestamp >= CAST(? AS TIMESTAMP)".to_owned());
            params.push(text(from));
        }
        if let Some(to) = set(&self.date_to) {
            conditions.push("timestamp <= CAST(? AS TIMESTAMP)".to_owned());
            // A bare date is the end of that day; a full datetime is used as it is.
            params.push(Sql::Text(if to.len() > 10 { to.to_owned() } else { format!("{to} 23:59:59") }));
        }
        (conditions, params)
    }
}

/// `WHERE a AND b ...`, or nothing.
fn where_clause(conditions: &[String], extra: &[&str]) -> String {
    let all: Vec<&str> = conditions.iter().map(String::as_str).chain(extra.iter().copied()).collect();
    if all.is_empty() { String::new() } else { format!("WHERE {}", all.join(" AND ")) }
}

// ── positions in the list ────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The entries older than the entry.
    Older,
    /// The entries newer than the entry.
    Newer,
    /// The entry and the older ones.
    At,
}

/// A position in the newest-first list, relative to the entry (timestamp, id). As text: the kind, the compact ISO
/// timestamp and the id, e.g. `o20260930T115958_12345`. Shared Browse links contain cursors, so the format stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub kind: Kind,
    pub timestamp: Stamp,
    pub id: i64,
}

#[allow(clippy::expect_used)] // a literal
static CURSOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([ona])([0-9]{4})([0-9]{2})([0-9]{2})T([0-9]{2})([0-9]{2})([0-9]{2})(?:\.([0-9]{1,6}))?_([0-9]{1,19})$",
    )
    .expect("a valid pattern")
});

impl Cursor {
    pub fn parse(text: &str) -> Option<Self> {
        let c = CURSOR.captures(text)?;
        let at = |i: usize| c.get(i).map_or("", |m| m.as_str());
        let kind = match at(1) {
            "o" => Kind::Older,
            "n" => Kind::Newer,
            _ => Kind::At,
        };
        // Entry ids start at 1, so an "o" cursor (always made from an entry) has one of at least 1; "n" cursors may
        // have 0 (see `boundary`).
        let id: i64 = at(9).parse().ok()?;
        if kind == Kind::Older && id < 1 {
            return None;
        }
        let micros: u32 = format!("{:0<6}", at(8)).parse().ok()?;
        let month = time::Month::try_from(at(3).parse::<u8>().ok()?).ok()?;
        let day = time::Date::from_calendar_date(at(2).parse().ok()?, month, at(4).parse().ok()?).ok()?;
        let clock =
            time::Time::from_hms_micro(at(5).parse().ok()?, at(6).parse().ok()?, at(7).parse().ok()?, micros).ok()?;
        Some(Self { kind, timestamp: Stamp::new(day, clock), id })
    }

    /// The newest entry at or before `timestamp` and the older ones.
    pub fn at(timestamp: Stamp) -> Self {
        Self { kind: Kind::At, timestamp, id: MAX_ENTRY_ID }
    }

    fn of(kind: Kind, entry: &Entry) -> Self {
        Self { kind, timestamp: entry.timestamp, id: entry.id }
    }

    /// The entries newer than the cursor's position: for "o" its entry and the newer ones, for "a" and "n" the
    /// entries newer than its entry. For an "o" or "a" page, these are exactly the entries newer than the page.
    fn boundary(self) -> Self {
        Self {
            kind: Kind::Newer,
            timestamp: self.timestamp,
            id: if self.kind == Kind::Older { self.id - 1 } else { self.id },
        }
    }

    fn timestamp_param(&self) -> Sql {
        Sql::Text(moment::iso_space(self.timestamp))
    }

    /// The condition in two parts without an OR: the entries of the cursor's timestamp on its side of the id, and the
    /// entries of the timestamps on its side.
    fn halves(&self) -> ((String, Params), (String, Params)) {
        let stamp = || self.timestamp_param();
        if self.kind == Kind::Newer {
            return (
                ("timestamp = CAST(? AS TIMESTAMP) AND id > ?".into(), vec![stamp(), Sql::BigInt(self.id)]),
                ("timestamp > CAST(? AS TIMESTAMP)".into(), vec![stamp()]),
            );
        }
        let op = if self.kind == Kind::Older { "<" } else { "<=" };
        (
            (format!("timestamp = CAST(? AS TIMESTAMP) AND id {op} ?"), vec![stamp(), Sql::BigInt(self.id)]),
            ("timestamp < CAST(? AS TIMESTAMP)".into(), vec![stamp()]),
        )
    }

    /// SQL condition for the entries on this cursor's side. The plain timestamp bound is redundant, but lets DuckDB
    /// skip whole row groups by their min/max timestamp, which it cannot do for the OR.
    fn condition(&self) -> (String, Params) {
        let stamp = || self.timestamp_param();
        if self.kind == Kind::Newer {
            return (
                "timestamp >= CAST(? AS TIMESTAMP) AND (timestamp > CAST(? AS TIMESTAMP) OR id > ?)".into(),
                vec![stamp(), stamp(), Sql::BigInt(self.id)],
            );
        }
        let op = if self.kind == Kind::Older { "<" } else { "<=" };
        (
            format!("timestamp <= CAST(? AS TIMESTAMP) AND (timestamp < CAST(? AS TIMESTAMP) OR id {op} ?)"),
            vec![stamp(), stamp(), Sql::BigInt(self.id)],
        )
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            Kind::Older => 'o',
            Kind::Newer => 'n',
            Kind::At => 'a',
        };
        let (d, t) = (self.timestamp.date(), self.timestamp.time());
        write!(
            f,
            "{kind}{:04}{:02}{:02}T{:02}{:02}{:02}",
            d.year(),
            u8::from(d.month()),
            d.day(),
            t.hour(),
            t.minute(),
            t.second()
        )?;
        if t.microsecond() != 0 {
            write!(f, ".{:06}", t.microsecond())?;
        }
        write!(f, "_{}", self.id)
    }
}

// ── the list ─────────────────────────────────────────────────────────────────

/// One listed entry: what the cursors need, and the JSON of the row.
#[derive(Debug)]
struct Entry {
    id: i64,
    timestamp: Stamp,
    json: Value,
}

fn list_entry(row: &Row<'_>) -> duckdb::Result<Entry> {
    let id: i64 = row.get(0)?;
    let timestamp = match row.get::<_, Sql>(4)? {
        Sql::Timestamp(TimeUnit::Microsecond, micros) => moment::from_micros(micros),
        _ => None,
    }
    .ok_or(duckdb::Error::InvalidColumnType(4, "timestamp".into(), duckdb::types::Type::Any))?;
    Ok(Entry { id, timestamp, json: object(row)? })
}

/// What the list shows: which page, by number or by cursor.
#[derive(Debug, Clone)]
pub struct ListQuery {
    pub filters: Filters,
    pub page: Option<i64>,
    pub cursor: Option<Cursor>,
    pub page_size: i64,
    pub count: bool,
}

#[derive(Debug)]
struct Page {
    items: Vec<Entry>,
    /// The page number, in page-number mode.
    number: Option<i64>,
    /// Entries newer than the page, if known without counting.
    offset: Option<i64>,
    /// `None`: not known without counting.
    has_newer: Option<bool>,
    has_older: bool,
}

/// What a page read needs, shared by its queries.
struct Reader<'a> {
    conn: &'a Connection,
    conditions: &'a [String],
    params: &'a Params,
    page_size: i64,
}

impl Reader<'_> {
    fn exists(&self, side: &Cursor) -> duckdb::Result<bool> {
        let (condition, extra) = side.condition();
        let sql = format!("SELECT 1 FROM logs {} LIMIT 1", where_clause(self.conditions, &[&condition]));
        let params = self.params.iter().cloned().chain(extra).collect::<Vec<_>>();
        Ok(self.conn.query_row(&sql, params_from_iter(params), |_| Ok(())).optional()?.is_some())
    }

    /// Whether the cursor's own entry is still there and matches (an index lookup).
    fn entry_matches(&self, cursor: &Cursor) -> duckdb::Result<bool> {
        let sql = format!(
            "SELECT 1 FROM logs {}",
            where_clause(self.conditions, &["id = ?", "timestamp = CAST(? AS TIMESTAMP)"])
        );
        let params =
            self.params.iter().cloned().chain([Sql::BigInt(cursor.id), cursor.timestamp_param()]).collect::<Vec<_>>();
        Ok(self.conn.query_row(&sql, params_from_iter(params), |_| Ok(())).optional()?.is_some())
    }

    /// One entry more than a page tells whether there are more beyond it.
    fn select(&self, side: Option<&Cursor>, order: &str, offset: i64) -> duckdb::Result<Vec<Entry>> {
        let limit = self.page_size + 1;
        let (sql, params) = match side {
            None => (
                format!(
                    "SELECT {LIST_COLUMNS} FROM logs {} {order} LIMIT ? OFFSET ?",
                    where_clause(self.conditions, &[])
                ),
                self.params.iter().cloned().chain([Sql::BigInt(limit), Sql::BigInt(offset)]).collect::<Vec<_>>(),
            ),
            Some(side) => {
                // A query per half of the cursor's condition, merged. With the OR of both halves in one query, DuckDB
                // applied it only after reading every column of every entry that passed the other filters.
                let ((same_second, same_params), (other_seconds, other_params)) = side.halves();
                let sql = format!(
                    "SELECT * FROM ((SELECT {LIST_COLUMNS} FROM logs {} {order} LIMIT ?) UNION ALL \
                     (SELECT {LIST_COLUMNS} FROM logs {} {order} LIMIT ?)) {order} LIMIT ?",
                    where_clause(self.conditions, &[&same_second]),
                    where_clause(self.conditions, &[&other_seconds]),
                );
                let limit = Sql::BigInt(limit);
                let params = [self.params.clone(), same_params, vec![limit.clone()], self.params.clone(), other_params]
                    .concat()
                    .into_iter()
                    .chain([limit.clone(), limit])
                    .collect();
                (sql, params)
            }
        };
        self.conn.prepare(&sql)?.query_map(params_from_iter(params), list_entry)?.collect()
    }

    fn read(&self, cursor: Option<&Cursor>, number: Option<i64>, count: bool) -> duckdb::Result<Page> {
        let size = usize::try_from(self.page_size).unwrap_or(usize::MAX);
        if let Some(cursor) = cursor.filter(|c| c.kind == Kind::Newer) {
            let mut rows = self.select(Some(cursor), OLDEST_FIRST, 0)?;
            if rows.len() <= size {
                // Less than a page of newer entries: show the newest page.
                let mut rows = self.select(None, NEWEST_FIRST, 0)?;
                let has_older = rows.len() > size;
                rows.truncate(size);
                return Ok(Page { items: rows, number: None, offset: Some(0), has_newer: Some(false), has_older });
            }
            rows.truncate(size);
            rows.reverse();
            // The cursor's entry is older than the page, unless it is gone (or the cursor came from an empty page and
            // has no entry).
            let has_older = match rows.last() {
                _ if self.entry_matches(cursor)? => true,
                Some(oldest) => self.exists(&Cursor::of(Kind::Older, oldest))?,
                None => false,
            };
            return Ok(Page { items: rows, number: None, offset: None, has_newer: Some(true), has_older });
        }
        let Some(cursor) = cursor else {
            let number = number.unwrap_or(1);
            let offset = (number - 1) * self.page_size;
            let mut rows = self.select(None, NEWEST_FIRST, offset)?;
            let has_older = rows.len() > size;
            rows.truncate(size);
            let has_newer = number > 1 && !rows.is_empty();
            return Ok(Page {
                items: rows,
                number: Some(number),
                offset: Some(offset),
                has_newer: Some(has_newer),
                has_older,
            });
        };
        let mut rows = self.select(Some(cursor), NEWEST_FIRST, 0)?;
        let has_older = rows.len() > size;
        rows.truncate(size);
        let has_newer = if count {
            None // the count tells
        } else {
            Some((cursor.kind == Kind::Older && self.entry_matches(cursor)?) || self.exists(&cursor.boundary())?)
        };
        Ok(Page { items: rows, number: None, offset: None, has_newer, has_older })
    }

    /// Matching entries, and how many of them are newer than the cursor's page.
    fn count(&self, boundary: Option<&Cursor>) -> duckdb::Result<(i64, Option<i64>)> {
        let Some(boundary) = boundary else {
            let sql = format!("SELECT count(*) FROM logs {}", where_clause(self.conditions, &[]));
            return Ok((scalar_i64(self.conn, &sql, self.params.clone())?, None));
        };
        let (condition, extra) = boundary.condition();
        let sql = format!(
            "SELECT count(*), count(*) FILTER (WHERE {condition}) FROM logs {}",
            where_clause(self.conditions, &[])
        );
        let params = extra.into_iter().chain(self.params.iter().cloned()).collect::<Vec<_>>();
        let (total, newer) = self
            .conn
            .query_row(&sql, params_from_iter(params), |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
        Ok((total, Some(newer)))
    }
}

/// One page of the log list, newest first (by timestamp, then id).
///
/// The page is chosen by number (`page`: LIMIT/OFFSET from the newest entry, the deeper the slower) or by a `cursor`
/// (keyset: equally fast at any depth); without either it is the newest page. Every answer has `newer_cursor` and
/// `older_cursor` for the neighbouring pages (null at the ends). `count` adds `total`, the number of matching entries,
/// and `offset`, the number of matching entries newer than the page. Counting scans all matching entries, so it runs
/// next to the page query on a second read connection, and stepping to the next page can leave it out.
pub async fn query_logs(db: &Database, query: ListQuery, now: Stamp) -> Result<Value, DbError> {
    let ListQuery { mut filters, page, cursor, page_size, count } = query;
    let (from, to) =
        moment::effective_date_bounds(set(&filters.grep), set(&filters.date_from), set(&filters.date_to), now);
    (filters.date_from, filters.date_to) = (from, to);
    let (conditions, params) = filters.conditions();
    let number = if cursor.is_none() { Some(page.unwrap_or(1)) } else { None }; // page-number mode
    let boundary = cursor.map(Cursor::boundary);

    let (conditions, params) = (std::sync::Arc::new(conditions), std::sync::Arc::new(params));
    let page_read = {
        let (conditions, params) = (conditions.clone(), params.clone());
        db.read(move |conn| {
            Reader { conn, conditions: &conditions, params: &params, page_size }.read(cursor.as_ref(), number, count)
        })
    };
    let (result, counted) = if count {
        let count_read = db.read(move |conn| {
            Reader { conn, conditions: &conditions, params: &params, page_size }.count(boundary.as_ref())
        });
        let (result, counted) = tokio::try_join!(page_read, count_read)?;
        (result, Some(counted))
    } else {
        (page_read.await?, None)
    };
    let (total, newer) = counted.map_or((None, None), |(total, newer)| (Some(total), newer));

    let items = &result.items;
    let mut offset = if items.is_empty() { None } else { result.offset };
    if let (None, false, Some(newer)) = (offset, items.is_empty(), newer) {
        let len = i64::try_from(items.len()).unwrap_or(i64::MAX);
        offset = Some(if cursor.is_some_and(|c| c.kind == Kind::Newer) { (newer - len).max(0) } else { newer });
    }
    let has_newer = result.has_newer.unwrap_or_else(|| newer.is_some_and(|n| n != 0));
    let newer_cursor = if !has_newer {
        None
    } else if let Some(first) = items.first() {
        Some(Cursor::of(Kind::Newer, first).to_string())
    } else {
        boundary.map(|b| b.to_string())
    };
    let older_cursor =
        result.has_older.then(|| items.last().map(|last| Cursor::of(Kind::Older, last).to_string())).flatten();
    let pages = match (result.number, total) {
        (Some(_), Some(total)) => Some(((total + page_size - 1) / page_size).max(1)),
        _ => None,
    };
    Ok(json!({
        "total": total,
        "page": result.number,
        "page_size": page_size,
        "pages": pages,
        "offset": offset,
        "newer_cursor": newer_cursor,
        "older_cursor": older_cursor,
        "items": items.iter().map(|e| e.json.clone()).collect::<Vec<_>>(),
    }))
}

/// One entry with all its columns (the raw line included), or `None`.
pub async fn get_log_entry(db: &Database, id: i64) -> Result<Option<Value>, DbError> {
    db.read(move |conn| {
        let mut rows = objects(conn, "SELECT * FROM logs WHERE id = ?", vec![Sql::BigInt(id)])?;
        Ok(rows.pop())
    })
    .await
}

/// The distinct IFlow names, sorted ignoring case.
pub async fn list_iflows(db: &Database, tenant: Option<String>) -> Result<Vec<String>, DbError> {
    db.read(move |conn| {
        let mut sql = "SELECT DISTINCT iflow FROM logs WHERE iflow IS NOT NULL AND iflow <> ''".to_owned();
        let mut params = Vec::new();
        if let Some(tenant) = tenant.as_deref().filter(|t| !t.is_empty() && *t != "all") {
            sql.push_str(" AND tenant = ?");
            params.push(text(tenant));
        }
        sql.push_str(" ORDER BY lower(iflow), iflow");
        conn.prepare(&sql)?.query_map(params_from_iter(params), |row| row.get::<_, String>(0))?.collect()
    })
    .await
}

// ── statistics ───────────────────────────────────────────────────────────────

/// Aggregations over the log table for the Stats page. `now` bounds the timeline (the errors of the last 48 hours).
pub async fn compute_stats(db: &Database, tenant: Option<String>, now: Stamp) -> Result<Value, DbError> {
    let tenant = tenant.filter(|t| !t.is_empty() && t != "all");
    let since = moment::iso_space(now - moment::hours(48));
    db.read(move |conn| {
        let (where_, and_, params) = match &tenant {
            Some(tenant) => ("WHERE tenant = ?", "AND tenant = ?", vec![text(tenant)]),
            None => ("", "", Vec::new()),
        };
        let add = |extra: Params| params.iter().cloned().chain(extra).collect::<Params>();
        let and_where = if where_.is_empty() { "WHERE" } else { "AND" };
        let levels = objects(
            conn,
            &format!(
                "SELECT upper(level) AS lvl, COUNT(*) AS cnt FROM logs {where_} GROUP BY lvl ORDER BY cnt DESC, lvl ASC"
            ),
            params.clone(),
        )?;
        let top_errors = objects(
            conn,
            &format!(
                "SELECT iflow, COUNT(*) AS cnt FROM logs WHERE upper(level) = 'ERROR' {and_} \
                 GROUP BY iflow ORDER BY cnt DESC, iflow ASC LIMIT 15"
            ),
            params.clone(),
        )?;
        let iflow_stats = objects(
            conn,
            &format!(
                "SELECT iflow, SUM(CASE WHEN upper(level) = 'ERROR' THEN 1 ELSE 0 END) AS error, \
                 SUM(CASE WHEN upper(level) = 'WARN' THEN 1 ELSE 0 END) AS warn, \
                 SUM(CASE WHEN upper(level) = 'INFO' THEN 1 ELSE 0 END) AS info, COUNT(*) AS total \
                 FROM logs {where_} {and_where} iflow IS NOT NULL GROUP BY iflow \
                 HAVING SUM(CASE WHEN upper(level) = 'ERROR' THEN 1 ELSE 0 END) > 0 ORDER BY error DESC, iflow ASC"
            ),
            params.clone(),
        )?;
        let timeline = objects(
            conn,
            &format!(
                "SELECT strftime(timestamp, '%Y-%m-%d %H') AS hour, COUNT(*) AS cnt FROM logs {where_} {and_where} \
                 upper(level) = 'ERROR' AND timestamp >= CAST(? AS TIMESTAMP) GROUP BY hour ORDER BY hour"
            ),
            add(vec![text(&since)]),
        )?;
        let total = scalar_i64(conn, &format!("SELECT COUNT(*) FROM logs {where_}"), params.clone())?;
        let iflow_error_count = scalar_i64(
            conn,
            &format!(
                "SELECT COUNT(DISTINCT iflow) FROM logs WHERE upper(level) = 'ERROR' {and_} AND iflow IS NOT NULL"
            ),
            params.clone(),
        )?;
        let tenant_count =
            scalar_i64(conn, &format!("SELECT COUNT(DISTINCT tenant) FROM logs {where_}"), params.clone())?;
        let per_tenant = objects(
            conn,
            &format!(
                "SELECT tenant, log_type, COUNT(*) AS cnt, MAX(timestamp) AS last_ts FROM logs {where_} \
                 GROUP BY tenant, log_type ORDER BY tenant"
            ),
            params.clone(),
        )?;
        Ok(json!({
            "total": total,
            "levels": levels,
            "top_errors": top_errors,
            "iflow_stats": iflow_stats,
            "iflow_error_count": iflow_error_count,
            "tenant_count": tenant_count,
            "timeline": timeline,
            "per_tenant": per_tenant,
        }))
    })
    .await
}

// ── administration ───────────────────────────────────────────────────────────

/// Size of the database file and what is in it.
pub async fn get_db_info(db: &Database, db_path: std::path::PathBuf) -> Result<Value, DbError> {
    db.read(move |conn| {
        let size_bytes = std::fs::metadata(&db_path).map_or(0, |m| m.len());
        let entries = scalar_i64(conn, "SELECT COUNT(*) FROM logs", Vec::new())?;
        let tenants = scalar_i64(conn, "SELECT COUNT(*) FROM tenants", Vec::new())?;
        let schema_version: Option<i64> =
            conn.query_row("SELECT max(version) FROM schema_version", [], |r| r.get(0))?;
        Ok(json!({
            "path": db_path.display().to_string(),
            "size_bytes": size_bytes,
            "size_mb": (size_bytes as f64 / 1024.0 / 1024.0 * 10.0).round() / 10.0,
            "entries": entries,
            "tenants": tenants,
            "schema_version": schema_version,
        }))
    })
    .await
}

/// Deletes all entries and the history of fetches and imports; tenants and schedules stay.
pub async fn clear_db(db: &Database) -> Result<(), DbError> {
    db.write(|conn| {
        // CHECKPOINT frees the blocks of the deleted rows for reuse; the file itself does not shrink.
        conn.execute_batch(
            "DELETE FROM logs; DELETE FROM fetch_runs; DELETE FROM file_imports; DELETE FROM unparsed_lines; CHECKPOINT",
        )
    })
    .await
}

/// Deletes the entries older than `older_than_days` days (of one tenant, if given): how many went, how many remain.
pub async fn cleanup_old_logs(
    db: &Database,
    older_than_days: i64,
    tenant: Option<String>,
    now: Stamp,
) -> Result<Value, DbError> {
    let cutoff = moment::iso_space(now - time::Duration::days(older_than_days));
    db.write(move |conn| {
        let mut condition = "timestamp < CAST(? AS TIMESTAMP)".to_owned();
        let mut params = vec![text(&cutoff)];
        if let Some(tenant) = tenant.as_deref().filter(|t| !t.is_empty() && *t != "all") {
            condition.push_str(" AND tenant = ?");
            params.push(text(tenant));
        }
        let deleted = scalar_i64(conn, &format!("SELECT COUNT(*) FROM logs WHERE {condition}"), params.clone())?;
        conn.execute(&format!("DELETE FROM logs WHERE {condition}"), params_from_iter(params))?;
        let remaining = scalar_i64(conn, "SELECT COUNT(*) FROM logs", Vec::new())?;
        conn.execute_batch("CHECKPOINT")?; // reclaim disk space freed by the delete
        Ok(json!({ "deleted": deleted, "remaining": remaining }))
    })
    .await
}

/// Writes parsed rows of one file (`insert_rows` of `logs.py`). The rows go through a temporary table of text
/// columns, so DuckDB itself reads the timestamps, exactly as it did for the Python importer (one that is no
/// timestamp fails the batch).
pub fn insert_rows(
    conn: &Connection,
    tenant: &str,
    log_type: &str,
    filename: &str,
    rows: &[crate::parsing::Row],
) -> duckdb::Result<()> {
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _import_batch (
            tenant VARCHAR, log_type VARCHAR, filename VARCHAR, timestamp VARCHAR, level VARCHAR, logger VARCHAR,
            iflow VARCHAR, message VARCHAR, ip VARCHAR, node VARCHAR, raw_line VARCHAR);
         DELETE FROM _import_batch",
    )?;
    {
        let mut appender = conn.appender("_import_batch")?;
        for row in rows {
            appender.append_row(duckdb::params![
                tenant,
                log_type,
                filename,
                row.timestamp,
                row.level,
                row.logger,
                row.iflow,
                row.message,
                row.ip,
                row.node,
                row.raw_line
            ])?;
        }
        appender.flush()?;
    }
    conn.execute_batch(
        "INSERT INTO logs (tenant, log_type, filename, timestamp, level, logger, iflow, message, ip, node, raw_line)
         SELECT tenant, log_type, filename, CAST(timestamp AS TIMESTAMP), level, logger, iflow, message, ip, node,
                raw_line
         FROM _import_batch;
         DELETE FROM _import_batch",
    )
}

/// Stores the unparsable lines at the start of a file, replacing earlier ones of the same file.
pub fn replace_unparsed(
    conn: &Connection,
    tenant: &str,
    log_type: &str,
    filename: &str,
    lines: &[crate::parsing::UnparsedLine],
) -> duckdb::Result<()> {
    conn.execute(
        "DELETE FROM unparsed_lines WHERE tenant = ? AND log_type = ? AND filename = ?",
        [tenant, log_type, filename],
    )?;
    let mut insert = conn.prepare_cached(
        "INSERT INTO unparsed_lines (tenant, log_type, filename, line_no, raw_text) VALUES (?, ?, ?, ?, ?)",
    )?;
    for line in lines {
        insert.execute(duckdb::params![tenant, log_type, filename, line.line_no, line.text])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{frontend, owned, seed_logs};
    use std::time::Duration;

    fn at(text: &str) -> Stamp {
        moment::to_datetime(text, false).unwrap()
    }

    fn query(page_size: i64) -> ListQuery {
        ListQuery { filters: Filters::default(), page: None, cursor: None, page_size, count: true }
    }

    async fn database() -> (crate::test_support::Env, crate::AppState) {
        let env = frontend();
        let state = env.state(&[]).await;
        (env, state)
    }

    /// 40 entries, one per minute from 08:00, in file order (so ids rise with the time).
    async fn forty(db: &Database) {
        let rows: Vec<_> = (0..40)
            .map(|m| {
                (
                    "mock",
                    format!("2026-01-15 08:{m:02}:00"),
                    "INFO",
                    Some("Flow_A"),
                    "com.example.Logger",
                    format!("m{m}"),
                )
            })
            .collect();
        seed_logs(
            db,
            rows.iter()
                .map(|(t, ts, l, i, lg, m)| {
                    ((*t).into(), ts.clone(), (*l).into(), i.map(Into::into), (*lg).into(), m.clone())
                })
                .collect(),
        )
        .await;
    }

    async fn list(db: &Database, q: ListQuery) -> Value {
        query_logs(db, q, at("2026-01-20")).await.unwrap()
    }

    fn messages(page: &Value) -> Vec<String> {
        page["items"].as_array().unwrap().iter().map(|e| e["message"].as_str().unwrap().to_owned()).collect()
    }

    fn ids(page: &Value) -> Vec<i64> {
        page["items"].as_array().unwrap().iter().map(|e| e["id"].as_i64().unwrap()).collect()
    }

    fn by_cursor(cursor: &str, page_size: i64, count: bool) -> ListQuery {
        ListQuery { cursor: Cursor::parse(cursor), count, ..query(page_size) }
    }

    #[test]
    fn a_cursor_is_written_and_read_in_one_format() {
        for text in ["o20260930T115958_12345", "n20260115T080000.5_0", "a20260115T080000.123456_9223372036854775807"] {
            let cursor = Cursor::parse(text).unwrap();
            let again = if text.contains(".5_") { text.replace(".5_", ".500000_") } else { text.to_owned() };
            assert_eq!(cursor.to_string(), again, "{text}");
        }
        assert_eq!(Cursor::parse("o20260115T080000_7").unwrap().id, 7);
        for text in [
            "",
            "zzz",
            "o2026",
            "x20260115T080000_1",
            "o20260115T080000_0",
            "o20260115T080000_",
            "o20261301T080000_1",
            "o20260230T080000_1",
            "o20260115T250000_1",
            "o20260115T080000_9223372036854775808",
            "o20260115T080000.1234567_1",
            "o20260115T080000_١٢",
        ] {
            assert!(Cursor::parse(text).is_none(), "{text:?}");
        }
        assert!(Cursor::parse("n20260115T080000_0").is_some(), "a newer-than cursor may name id 0");
        assert_eq!(Cursor::at(at("2026-01-15 08:00:00")).to_string(), "a20260115T080000_9223372036854775807");
    }

    #[test]
    fn values_are_written_like_the_api_writes_them() {
        use duckdb::types::Value as V;
        assert_eq!(value_to_json(V::Null), Value::Null);
        assert_eq!(value_to_json(V::Boolean(true)), json!(true));
        for (value, expected) in [
            (V::TinyInt(-1), json!(-1)),
            (V::SmallInt(2), json!(2)),
            (V::Int(3), json!(3)),
            (V::BigInt(4), json!(4)),
            (V::UTinyInt(5), json!(5)),
            (V::USmallInt(6), json!(6)),
            (V::UInt(7), json!(7)),
            (V::UBigInt(8), json!(8)),
            (V::HugeInt(9), json!(9)),
            (V::Float(1.5), json!(1.5)),
            (V::Double(2.5), json!(2.5)),
            (V::Text("x".into()), json!("x")),
        ] {
            assert_eq!(value_to_json(value), expected);
        }
        assert_eq!(value_to_json(V::HugeInt(i128::MAX)), json!(i128::MAX.to_string()));
        assert_eq!(value_to_json(V::Double(f64::NAN)), Value::Null);
        let stamp = |unit, n| value_to_json(V::Timestamp(unit, n));
        assert_eq!(stamp(TimeUnit::Microsecond, 1_768_464_000_500_000), json!("2026-01-15T08:00:00.500000"));
        assert_eq!(stamp(TimeUnit::Second, 1_768_464_000), json!("2026-01-15T08:00:00"));
        assert_eq!(stamp(TimeUnit::Millisecond, 1_768_464_000_000), json!("2026-01-15T08:00:00"));
        assert_eq!(stamp(TimeUnit::Nanosecond, 1_768_464_000_000_000_000), json!("2026-01-15T08:00:00"));
        assert!(value_to_json(V::Blob(vec![1])).is_string(), "what the API has no type for is shown as text");
    }

    #[tokio::test]
    async fn entries_come_newest_first_with_a_fixed_shape_and_ties_go_by_id() {
        let (_env, state) = database().await;
        let empty = list(&state.db, query(10)).await;
        assert_eq!(
            (&empty["total"], &empty["items"], &empty["newer_cursor"], &empty["older_cursor"]),
            (&json!(0), &json!([]), &Value::Null, &Value::Null)
        );
        assert_eq!((&empty["page"], &empty["pages"]), (&json!(1), &json!(1)));
        forty(&state.db).await;
        let rows = owned(&[
            ("mock", "2026-01-15 08:39:00", "INFO", None, "l", "tie a"),
            ("mock", "2026-01-15 08:39:00", "INFO", None, "l", "tie b"),
        ]);
        seed_logs(&state.db, rows).await;
        let page = list(&state.db, query(10)).await;
        assert_eq!(&messages(&page)[..3], ["tie b", "tie a", "m39"]);
        let keys = page["items"][0].as_object().unwrap().keys().cloned().collect::<std::collections::BTreeSet<_>>();
        let expected =
            "id tenant log_type filename timestamp level logger iflow message ip node imported_at".split(' ');
        assert_eq!(keys, expected.map(str::to_owned).collect());
        assert_eq!(page["older_cursor"].as_str().map(|c| &c[..1]), Some("o"));
        assert_eq!(
            (page["total"].clone(), page["pages"].clone(), page["offset"].clone()),
            (json!(42), json!(5), json!(0))
        );
        assert_eq!(page["newer_cursor"], Value::Null);
        assert_eq!(page["items"][0]["timestamp"], "2026-01-15T08:39:00");
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn pages_by_number_cover_every_entry_once() {
        let (_env, state) = database().await;
        forty(&state.db).await;
        let mut seen = Vec::new();
        for number in 1..=4 {
            let page = list(&state.db, ListQuery { page: Some(number), ..query(10) }).await;
            assert_eq!(
                (page["page"].clone(), page["offset"].clone(), page["total"].clone()),
                (json!(number), json!((number - 1) * 10), json!(40))
            );
            seen.extend(ids(&page));
        }
        assert_eq!(seen.len(), 40);
        assert!(seen.windows(2).all(|w| w[0] > w[1]));
        let last = list(&state.db, ListQuery { page: Some(3), ..query(15) }).await;
        assert_eq!((last["items"].as_array().unwrap().len(), last["older_cursor"].clone()), (10, Value::Null));
        assert!(last["newer_cursor"].as_str().unwrap().starts_with('n'));
        let beyond = list(&state.db, ListQuery { page: Some(9), ..query(10) }).await;
        assert_eq!(
            (beyond["items"].clone(), beyond["total"].clone(), beyond["pages"].clone(), beyond["offset"].clone()),
            (json!([]), json!(40), json!(4), Value::Null)
        );
        assert_eq!(beyond["older_cursor"], Value::Null);
        let uncounted = list(&state.db, ListQuery { count: false, ..query(10) }).await;
        assert_eq!((uncounted["total"].clone(), uncounted["pages"].clone()), (Value::Null, Value::Null));
        assert!(uncounted["older_cursor"].is_string());
        let second = list(&state.db, ListQuery { page: Some(2), count: false, ..query(10) }).await;
        assert_eq!(second["offset"], 10);
        assert!(second["newer_cursor"].is_string());
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn the_older_cursor_walks_the_list_and_the_newer_cursor_walks_back() {
        let (_env, state) = database().await;
        forty(&state.db).await;
        let all = ids(&list(&state.db, query(500)).await);
        for count in [true, false] {
            let (mut seen, mut steps, mut cursor) = (Vec::new(), 0, None::<String>);
            loop {
                let q = ListQuery { cursor: cursor.as_deref().and_then(Cursor::parse), count, ..query(7) };
                let page = list(&state.db, q).await;
                seen.extend(ids(&page));
                steps += 1;
                cursor = page["older_cursor"].as_str().map(str::to_owned);
                if cursor.is_none() {
                    break;
                }
            }
            assert_eq!((seen, steps), (all.clone(), 6), "count={count}");
            let oldest = list(&state.db, ListQuery { page: Some(4), count, ..query(10) }).await;
            let mut back: Vec<_> = ids(&oldest).into_iter().rev().collect();
            let mut cursor = oldest["newer_cursor"].as_str().map(str::to_owned);
            while let Some(c) = cursor {
                let page = list(&state.db, by_cursor(&c, 10, count)).await;
                back.extend(ids(&page).into_iter().rev());
                cursor = page["newer_cursor"].as_str().map(str::to_owned);
            }
            assert_eq!(back, all.iter().rev().copied().collect::<Vec<_>>(), "count={count}");
        }
        let first = list(&state.db, query(10)).await;
        let middle = list(&state.db, by_cursor(first["older_cursor"].as_str().unwrap(), 10, true)).await;
        assert!(
            middle["newer_cursor"].as_str().unwrap().starts_with('n')
                && middle["older_cursor"].as_str().unwrap().starts_with('o')
        );
        assert_eq!(ids(&middle)[0], all[10]);
        assert_eq!(
            (middle["total"].clone(), middle["page"].clone(), middle["pages"].clone(), middle["offset"].clone()),
            (json!(40), Value::Null, Value::Null, json!(10))
        );
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn entries_that_share_a_second_are_neither_skipped_nor_repeated_and_cursor_kinds_differ() {
        let (_env, state) = database().await;
        let rows: Vec<_> =
            (0..7).map(|i| ("mock", "2026-01-15 08:00:00", "INFO", None, "l", format!("same{i}"))).collect();
        seed_logs(
            &state.db,
            rows.iter()
                .map(|(t, ts, l, i, lg, m)| ((*t).into(), (*ts).into(), (*l).into(), *i, (*lg).into(), m.clone()))
                .map(|(a, b, c, d, e, f): (String, String, String, Option<&str>, String, String)| {
                    (a, b, c, d.map(Into::into), e, f)
                })
                .collect(),
        )
        .await;
        let all = ids(&list(&state.db, query(500)).await);
        let (mut seen, mut cursor) = (Vec::new(), None::<String>);
        loop {
            let page =
                list(&state.db, ListQuery { cursor: cursor.as_deref().and_then(Cursor::parse), ..query(2) }).await;
            seen.extend(ids(&page));
            cursor = page["older_cursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(seen, all);
        let third = all[2];
        let walk = |kind: &str, size: i64| {
            let cursor = format!("{kind}20260115T080000_{third}");
            let state = state.clone();
            async move { ids(&list(&state.db, by_cursor(&cursor, size, true)).await) }
        };
        assert_eq!(walk("o", 100).await, all[3..]);
        assert_eq!(walk("a", 100).await, all[2..]);
        assert_eq!(walk("n", 2).await, all[..2]);
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn a_newer_cursor_with_less_than_a_page_beyond_it_shows_the_newest_page() {
        let (_env, state) = database().await;
        forty(&state.db).await;
        let all = ids(&list(&state.db, query(500)).await);
        // newer than the second entry: only one entry is newer, so the newest page is shown, from the top
        let cursor = format!("n20260115T083800_{}", all[1]);
        let page = list(&state.db, by_cursor(&cursor, 10, true)).await;
        assert_eq!(ids(&page), all[..10]);
        assert_eq!((page["offset"].clone(), page["newer_cursor"].clone()), (json!(0), Value::Null));
        assert!(page["older_cursor"].is_string());
        // a cursor of an entry that is gone (no entry has this id) still says where to go on
        let gone = list(&state.db, by_cursor("n20260115T082000_9999", 5, true)).await;
        assert_eq!(gone["items"].as_array().unwrap().len(), 5);
        let beyond_the_end = list(&state.db, by_cursor("o20250101T000000_1", 5, true)).await;
        assert_eq!((beyond_the_end["items"].clone(), beyond_the_end["older_cursor"].clone()), (json!([]), Value::Null));
        assert!(beyond_the_end["newer_cursor"].is_string(), "an empty page below the data still points up");
        let beyond_uncounted = list(&state.db, by_cursor("o20250101T000000_1", 5, false)).await;
        assert!(beyond_uncounted["newer_cursor"].is_string());
        let above = list(&state.db, by_cursor("n20991231T000000_0", 5, true)).await;
        assert_eq!(ids(&above), all[..5]);
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn the_list_can_start_at_a_time() {
        let (_env, state) = database().await;
        forty(&state.db).await;
        let page = list(&state.db, ListQuery { cursor: Some(Cursor::at(at("2026-01-15 08:10:00"))), ..query(5) }).await;
        assert_eq!(messages(&page), ["m10", "m9", "m8", "m7", "m6"]);
        assert!(page["newer_cursor"].is_string());
        let end_of_day = Cursor::at(moment::to_datetime("2026-01-15", true).unwrap());
        assert_eq!(messages(&list(&state.db, ListQuery { cursor: Some(end_of_day), ..query(1) }).await), ["m39"]);
        let before = Cursor::at(moment::to_datetime("2026-01-14", true).unwrap());
        assert_eq!(list(&state.db, ListQuery { cursor: Some(before), ..query(1) }).await["items"], json!([]));
        state.db.close(Duration::from_secs(1)).await;
    }

    async fn mixed(db: &Database) {
        seed_logs(
            db,
            owned(&[
                ("mock", "2026-01-15 08:00:00", "INFO", Some("Order_Sync"), "com.sap.Alpha", "Order 100 received"),
                (
                    "mock",
                    "2026-01-15 08:00:01",
                    "ERROR",
                    Some("order_export"),
                    "com.sap.Beta",
                    "Failed: 50% done_ maybe",
                ),
                ("mock", "2026-01-15 08:00:02", "WARN", Some("Pay_Flow"), "org.other.Gamma", "Retry later"),
                ("mock", "2026-01-15 08:00:03", "error", Some("Pay_Flow"), "com.sap.Alpha", "lower case level"),
                ("mock", "2026-01-15 09:30:00", "DEBUG", Some("Pay_Flow"), "com.sap.Alpha", "debug stuff"),
                ("mock", "2026-01-16 10:00:00", "INFO", Some("Order_Sync"), "org.other.Gamma", "next day 100 done"),
                ("mock", "2026-01-17 23:59:59", "INFO", Some("Odd%Name"), "com.sap.Alpha", "last second"),
            ]),
        )
        .await;
    }

    async fn found(db: &Database, filters: Filters, now: &str) -> Vec<String> {
        let q = ListQuery { filters, ..query(500) };
        messages(&query_logs(db, q, at(now)).await.unwrap())
    }

    fn filter(set: impl FnOnce(&mut Filters)) -> Filters {
        let mut filters = Filters::default();
        set(&mut filters);
        filters
    }

    fn s(text: &str) -> Option<String> {
        Some(text.to_owned())
    }

    #[tokio::test]
    async fn the_filters_of_the_list() {
        let (_env, state) = database().await;
        mixed(&state.db).await;
        let db = &state.db;
        let now = "2026-02-01";
        let window = |f: &mut Filters| (f.date_from, f.date_to) = (s("2026-01-01"), s("2026-02-01"));
        // level
        for level in ["ERROR", "error"] {
            assert_eq!(
                found(db, filter(|f| f.level = s(level)), now).await,
                ["lower case level", "Failed: 50% done_ maybe"]
            );
        }
        assert_eq!(found(db, filter(|f| f.level = s("DEBUG")), now).await, ["debug stuff"]);
        for level in ["ALL", ""] {
            assert_eq!(found(db, filter(|f| f.level = s(level)), now).await.len(), 7, "{level:?}");
        }
        // iflow: a case-insensitive substring; %, _ and \ are ordinary characters
        let by_iflow = |text: &str| found(db, filter(|f| f.iflow = s(text)), now);
        assert_eq!(by_iflow("order").await.len(), 3);
        assert_eq!(by_iflow("PAY_F").await, ["debug stuff", "lower case level", "Retry later"]);
        assert_eq!(by_iflow("%").await, ["last second"]);
        assert_eq!(by_iflow("Odd%N").await, ["last second"]);
        assert_eq!(by_iflow("Order_S").await, ["next day 100 done", "Order 100 received"]);
        assert_eq!(
            (by_iflow("Order.S").await, by_iflow("Ord_r").await, by_iflow("\\").await, by_iflow("Order\\").await),
            (vec![], vec![], vec![], vec![])
        );
        // grep: message and logger
        let grep = |text: &str| {
            let text = text.to_owned();
            async move {
                let mut hits = found(
                    db,
                    filter(|f| {
                        f.grep = Some(text);
                        window(f)
                    }),
                    now,
                )
                .await;
                hits.sort();
                hits
            }
        };
        assert_eq!(grep("DONE").await, ["Failed: 50% done_ maybe", "next day 100 done"]);
        assert_eq!(grep("org.other").await, ["Retry later", "next day 100 done"]);
        assert_eq!(grep("no such text").await, Vec::<String>::new());
        for term in ["50%", "done_", "%", "_"] {
            assert_eq!(grep(term).await, ["Failed: 50% done_ maybe"], "{term}");
        }
        assert_eq!(grep("5_%").await, Vec::<String>::new());
        // dates: inclusive, a bare date_to is the whole day
        let range = |from: Option<&str>, to: Option<&str>| {
            found(db, filter(|f| (f.date_from, f.date_to) = (from.map(Into::into), to.map(Into::into))), now)
        };
        assert_eq!(
            range(Some("2026-01-15 08:00:01"), Some("2026-01-15 08:00:02")).await,
            ["Retry later", "Failed: 50% done_ maybe"]
        );
        assert!(range(None, Some("2026-01-17")).await.contains(&"last second".to_owned()));
        assert_eq!(range(Some("2026-01-16"), Some("2026-01-16")).await, ["next day 100 done"]);
        assert_eq!(range(Some("2026-01-17"), None).await, ["last second"]);
        // combined, and the tenant
        assert_eq!(
            found(
                db,
                filter(|f| {
                    f.level = s("INFO");
                    f.iflow = s("order_sync");
                    f.date_from = s("2026-01-16")
                }),
                now
            )
            .await,
            ["next day 100 done"]
        );
        for (tenant, count) in [("mock", 7), ("all", 7), ("", 7), ("nobody", 0)] {
            assert_eq!(found(db, filter(|f| f.tenant = s(tenant)), now).await.len(), count, "{tenant:?}");
        }
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn a_text_search_without_a_range_looks_at_the_last_24_hours() {
        let (_env, state) = database().await;
        let now = at("2026-03-10 12:00:00");
        let rows: Vec<_> = [(30, "needle old"), (1, "needle recent")]
            .into_iter()
            .map(|(hours, message)| ("mock", moment::iso_space(now - moment::hours(hours)), "INFO", None, "l", message))
            .collect();
        seed_logs(
            &state.db,
            rows.into_iter()
                .map(|(t, ts, l, i, lg, m): (&str, String, &str, Option<&str>, &str, &str)| {
                    (t.into(), ts, l.into(), i.map(Into::into), lg.into(), m.into())
                })
                .collect(),
        )
        .await;
        let q = |filters| ListQuery { filters, ..query(500) };
        let search = filter(|f| f.grep = s("needle"));
        let hits = query_logs(&state.db, q(search), now).await.unwrap();
        assert_eq!((messages(&hits), hits["total"].clone()), (vec!["needle recent".to_owned()], json!(1)));
        assert_eq!(messages(&query_logs(&state.db, q(Filters::default()), now).await.unwrap()).len(), 2);
        let both = filter(|f| {
            f.grep = s("needle");
            f.date_from = s("2026-03-07 12:00:00");
            f.date_to = s("2026-03-10 12:00:00")
        });
        assert_eq!(messages(&query_logs(&state.db, q(both), now).await.unwrap()).len(), 2);
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn entries_iflows_and_tenants() {
        let (_env, state) = database().await;
        mixed(&state.db).await;
        seed_logs(&state.db, owned(&[("two", "2026-01-15 08:00:00", "INFO", Some("Only_Two"), "l", "from two")])).await;
        let first = list(&state.db, query(500)).await["items"][0]["id"].as_i64().unwrap();
        let entry = get_log_entry(&state.db, first).await.unwrap().unwrap();
        assert_eq!(entry["raw_line"], "raw");
        assert_eq!(entry["id"], first);
        assert!(get_log_entry(&state.db, 99_999_999).await.unwrap().is_none());
        let flows = |tenant: Option<&str>| list_iflows(&state.db, tenant.map(Into::into));
        assert_eq!(flows(None).await.unwrap(), ["Odd%Name", "Only_Two", "order_export", "Order_Sync", "Pay_Flow"]);
        assert_eq!(flows(Some("two")).await.unwrap(), ["Only_Two"]);
        assert_eq!(flows(Some("all")).await.unwrap().len(), 5);
        assert_eq!(flows(Some("")).await.unwrap().len(), 5);
        assert_eq!(flows(Some("nobody")).await.unwrap(), Vec::<String>::new());
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn the_statistics() {
        let (_env, state) = database().await;
        let now = at("2026-03-10 12:30:00");
        let stats = |tenant: Option<&str>| compute_stats(&state.db, tenant.map(Into::into), now);
        assert_eq!(
            stats(None).await.unwrap(),
            json!({"total": 0, "levels": [], "top_errors": [], "iflow_stats": [], "iflow_error_count": 0, "tenant_count": 0, "timeline": [], "per_tenant": []})
        );
        let hour = |h: i64, level: &'static str, iflow: Option<&'static str>| {
            ("one", moment::iso_space(now - moment::hours(h)), level, iflow, "l", "m")
        };
        let mut rows = vec![
            ("one", "2026-01-15 08:00:00".to_owned(), "ERROR", Some("Order_Sync"), "l", "m"),
            ("one", "2026-01-15 08:00:01".to_owned(), "error", Some("Pay_Flow"), "l", "m"),
            ("one", "2026-01-15 08:00:02".to_owned(), "WARN", Some("Pay_Flow"), "l", "m"),
            ("one", "2026-01-15 08:00:03".to_owned(), "INFO", Some("Order_Sync"), "l", "m"),
            ("one", "2026-01-15 08:00:04".to_owned(), "INFO", None, "l", "m"),
            ("two", "2026-01-15 08:00:05".to_owned(), "INFO", Some("Other"), "l", "m"),
        ];
        rows.extend([hour(60, "ERROR", None), hour(2, "ERROR", None), hour(2, "ERROR", None), hour(1, "INFO", None)]);
        seed_logs(
            &state.db,
            rows.into_iter()
                .map(|(t, ts, l, i, lg, m)| (t.into(), ts, l.into(), i.map(Into::into), lg.into(), m.into()))
                .collect(),
        )
        .await;
        let all = stats(None).await.unwrap();
        assert_eq!(
            (all["total"].clone(), all["tenant_count"].clone(), all["iflow_error_count"].clone()),
            (json!(10), json!(2), json!(2))
        );
        assert_eq!(
            all["levels"],
            json!([{"lvl": "ERROR", "cnt": 5}, {"lvl": "INFO", "cnt": 4}, {"lvl": "WARN", "cnt": 1}])
        );
        assert_eq!(all["top_errors"][0], json!({"iflow": null, "cnt": 3}));
        assert_eq!(
            all["iflow_stats"],
            json!([{"iflow": "Order_Sync", "error": 1, "warn": 0, "info": 1, "total": 2}, {"iflow": "Pay_Flow", "error": 1, "warn": 1, "info": 0, "total": 2}])
        );
        assert_eq!(all["timeline"], json!([{"hour": moment::iso_space(now - moment::hours(2))[..13], "cnt": 2}]));
        assert_eq!(all["per_tenant"][0]["last_ts"], moment::iso_t(now - moment::hours(1)));
        let two = stats(Some("two")).await.unwrap();
        assert_eq!(
            (two["total"].clone(), two["tenant_count"].clone(), two["levels"].clone()),
            (json!(1), json!(1), json!([{"lvl": "INFO", "cnt": 1}]))
        );
        assert_eq!(stats(Some("all")).await.unwrap()["total"], 10);
        assert_eq!(stats(Some("nobody")).await.unwrap()["total"], 0);
        state.db.close(Duration::from_secs(1)).await;
    }
}
