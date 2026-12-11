//! A local log of every MCP tool call and hook decision, as in 0.21: which agent made it, from where, with what
//! arguments, how long it took, and what it returned. It lives in the `usage_calls` table of store.db. Logging never
//! fails a call: an error to log is dropped.

use std::sync::OnceLock;

use serde_json::Value;
use store::Db;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS usage_calls (
  id         INTEGER PRIMARY KEY,
  at         INTEGER NOT NULL,
  source     TEXT,
  tool       TEXT NOT NULL,
  client     TEXT,
  conn       TEXT,
  cwd        TEXT,
  scope      TEXT,
  args       TEXT CHECK (args IS NULL OR json_valid(args)),
  ms         REAL,
  ok         INTEGER CHECK (ok IN (0, 1)),
  error      TEXT,
  n_results  INTEGER,
  results    TEXT CHECK (results IS NULL OR json_valid(results)),
  laps       TEXT CHECK (laps IS NULL OR json_valid(laps)),
  out_chars  INTEGER
) STRICT;
CREATE INDEX IF NOT EXISTS usage_calls_at ON usage_calls (at);
CREATE INDEX IF NOT EXISTS usage_calls_tool ON usage_calls (tool, at);";

fn db() -> Option<&'static Db> {
    static DB: OnceLock<Option<Db>> = OnceLock::new();
    DB.get_or_init(|| open(&store::data_dir().join("store.db")).map_err(|e| eprintln!("usage log: {e}")).ok()).as_ref()
}

/// The log's table, with the columns added after version 1: `session_id` (the Claude session of a hook row or of
/// a bound connection).
pub(crate) fn open(path: &std::path::Path) -> store::rusqlite::Result<Db> {
    let db = Db::open(path, SCHEMA, 1)?;
    {
        let c = db.write();
        let has: bool = c.prepare("SELECT 1 FROM pragma_table_info('usage_calls') WHERE name = 'session_id'")?.exists([])?;
        if !has {
            c.execute_batch("ALTER TABLE usage_calls ADD COLUMN session_id TEXT")?;
        }
        c.execute_batch("CREATE INDEX IF NOT EXISTS usage_calls_session ON usage_calls (session_id, at)")?;
    }
    Ok(db)
}

#[derive(Default)]
pub struct Call {
    pub source: &'static str,
    pub tool: String,
    pub client: String,
    pub conn: String,
    pub cwd: String,
    pub scope: String,
    pub args: Value,
    pub ms: f64,
    pub ok: bool,
    pub error: Option<String>,
    pub n_results: Option<i64>,
    pub results: Option<Value>,
    pub out_chars: usize,
    pub session_id: Option<String>,
    /// Times of the call's steps in ms (the hook: embed, rank).
    pub laps: Option<Value>,
}

thread_local! {
    static NOTE: std::cell::RefCell<Option<(i64, Value)>> = const { std::cell::RefCell::new(None) };
}

/// What a tool found, for its log row (0.21's `usage.note`): the count and [[id, path], …]. A tool call runs on one
/// thread, so the row that the call logs next takes it.
pub fn note(n_results: i64, results: Value) {
    NOTE.with(|n| *n.borrow_mut() = Some((n_results, results)));
}

pub fn take_note() -> Option<(i64, Value)> {
    NOTE.with(|n| n.borrow_mut().take())
}

thread_local! {
    static SESSION: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The Claude session that a tool call came from, when the tool found it, for its log row.
pub fn note_session(sid: Option<String>) {
    SESSION.with(|s| *s.borrow_mut() = sid);
}

pub fn take_session() -> Option<String> {
    SESSION.with(|s| s.borrow_mut().take())
}

fn text(s: &str) -> Option<&str> {
    (!s.is_empty()).then_some(s)
}

/// The MCP tool calls logged since `since` (seconds since 1970), for the query stats. An unreadable log gives none.
pub fn rows_since(since: f64) -> Vec<crate::stats::Row> {
    db().map(|db| rows_in(db, since)).unwrap_or_default()
}

fn rows_in(db: &Db, since: f64) -> Vec<crate::stats::Row> {
    db.read(|c| {
        let mut st = c.prepare("SELECT at, tool, ok, n_results, coalesce(out_chars, 0), coalesce(ms, 0), json_extract(args, '$.kind') \
                                FROM usage_calls WHERE at >= ?1 AND source = 'mcp'")?;
        let rows = st.query_map([since as i64], |r| Ok(crate::stats::Row {
            at: r.get::<_, i64>(0)? as f64, tool: r.get(1)?, ok: r.get::<_, Option<i64>>(2)?.unwrap_or(0) == 1,
            n_results: r.get(3)?, out_chars: r.get(4)?, ms: r.get(5)?,
            kind: r.get::<_, Option<String>>(6).ok().flatten().filter(|k| !k.is_empty()),
        }))?;
        rows.collect()
    }).unwrap_or_default()
}

/// In shadow mode the hook shows nothing and logs `{"would_show": [...]}`: those ids count as its cards here.
pub fn hook_rows_since(since: f64) -> Vec<crate::stats::HookRow> {
    db().map(|db| hook_rows_in(db, since)).unwrap_or_default()
}

pub(crate) fn hook_rows_in(db: &Db, since: f64) -> Vec<crate::stats::HookRow> {
    db.read(|c| {
        let mut st = c.prepare("SELECT at, coalesce(ms, 0), error, json_extract(args, '$.mode'), session_id, results \
                                FROM usage_calls WHERE at >= ?1 AND source = 'hook'")?;
        let rows = st.query_map([since as i64], |r| {
            let results: Option<String> = r.get(5)?;
            let v: Value = results.as_deref().and_then(|t| serde_json::from_str(t).ok()).unwrap_or(Value::Null);
            let list = v.get("would_show").unwrap_or(&v);
            let ids = list.as_array().into_iter().flatten().filter_map(|h| h[0].as_str().map(String::from)).collect();
            Ok(crate::stats::HookRow {
                at: r.get::<_, i64>(0)? as f64, ms: r.get(1)?, reason: r.get(2)?, mode: r.get::<_, Option<String>>(3).ok().flatten(),
                session: r.get(4)?, ids,
            })
        })?;
        rows.collect()
    }).unwrap_or_default()
}

pub fn record(c: Call) {
    if let Some(db) = db() {
        record_in(db, c);
    }
}

pub(crate) fn record_in(db: &Db, c: Call) {
    let _ = db.tx(|t| t.execute(
        "INSERT INTO usage_calls (at, source, tool, client, conn, cwd, scope, args, ms, ok, error, n_results, results, out_chars, session_id, laps) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        store::rusqlite::params![store::now() as i64, c.source, c.tool, text(&c.client), text(&c.conn), text(&c.cwd), text(&c.scope),
            (!c.args.is_null()).then(|| c.args.to_string()), c.ms, c.ok as i64, c.error, c.n_results,
            c.results.map(|r| r.to_string()), c.out_chars as i64, c.session_id.filter(|s| !s.is_empty()),
            c.laps.map(|l| l.to_string())]));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn logged_calls_feed_the_query_stats() {
        let dir = std::env::temp_dir().join(format!("memowees-usage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = open(&dir.join("store.db")).expect("db");
        let call =|tool: &str, args: Value, n: Option<i64>, chars: usize| Call {
            source: "mcp", tool: tool.into(), args, ok: true, n_results: n, out_chars: chars, ms: 80.0, ..Default::default()
        };
        record_in(&db, call("search", json!({"query": "x", "kind": "session"}), Some(2), 400));
        record_in(&db, call("search", json!({"query": "y"}), Some(0), 40));
        record_in(&db, call("read", json!({"id": "code:1"}), None, 4000));
        record_in(&db, Call { source: "hook", tool: "search".into(), ok: true, n_results: Some(3), ..Default::default() });
        let rows = rows_in(&db, store::now() - 60.0);
        assert_eq!(rows.len(), 3);
        let kinds: Vec<Option<&str>> = rows.iter().map(|r| r.kind.as_deref()).collect();
        assert_eq!(kinds, vec![Some("session"), None, None]);
        let s = crate::stats::summarize(&rows, store::now() + 1.0);
        assert_eq!(s["day"]["calls"], 3);
        assert_eq!(s["day"]["lookups"], 2);
        assert_eq!(s["day"]["answered"], 1);
        let want = crate::stats::HUNT_SHARE * crate::stats::SESSION_HUNT.tokens;
        assert_eq!(s["day"]["tokens_saved"], want.round() as i64);
        assert_eq!(s["day"]["tokens_spent"], 110);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_log_gets_the_session_column() {
        let dir = std::env::temp_dir().join(format!("memowees-usage-old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("store.db");
        drop(Db::open(&p, SCHEMA, 1).expect("a version 1 log"));
        let db = open(&p).expect("db");
        drop(open(&p).expect("opens twice"));
        record_in(&db, Call { source: "hook", tool: "hook_prompt".into(), session_id: Some("s1".into()), ..Default::default() });
        record_in(&db, Call { source: "mcp", tool: "search".into(), ..Default::default() });
        let rows: Vec<(String, Option<String>)> = db.read(|c| c.prepare("SELECT source, session_id FROM usage_calls ORDER BY id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).unwrap();
        assert_eq!(rows, vec![("hook".into(), Some("s1".into())), ("mcp".into(), None)]);
        // hook rows stay out of the query stats
        assert_eq!(rows_in(&db, store::now() - 60.0).len(), 1);
        let ix: i64 = db.read(|c| c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = 'usage_calls_session'", [], |r| r.get(0))).unwrap();
        assert_eq!(ix, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
