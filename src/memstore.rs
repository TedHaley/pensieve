//! The durable record of Claude Code's memory files, in store.db: every version of each file's text, who wrote it,
//! where it was used, which session a connection belongs to, and the work state agents report. index.db can be
//! rebuilt from the files; these tables cannot, so they live beside the usage log and survive an index rebuild and
//! the deletion of transcripts.
//!
//! The files stay the truth (spec I1). `observe` compares a file on disk with the last version stored and records
//! the difference: a new file, an edit, a delete, or a rename (an id that went away while a file with the same bytes
//! came in the same folder). It runs on every watch event for a memory file, in the 6 h sweep, and over every file
//! at daemon start, which is both the first import and the recovery after a crash between a write and its record.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use index::{Index, family, memfile, memory};
use store::Db;
use store::rusqlite::{self, OptionalExtension, params};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memory_files (
  id TEXT PRIMARY KEY,
  path TEXT NOT NULL, folder TEXT NOT NULL, stem TEXT NOT NULL,
  name TEXT, description TEXT, type TEXT, origin_session TEXT, modified TEXT,
  family TEXT,
  sha TEXT,
  gone_at INTEGER,
  alias_of TEXT
) STRICT;
CREATE TABLE IF NOT EXISTS memory_versions (
  id INTEGER PRIMARY KEY,
  memory_id TEXT NOT NULL, at INTEGER NOT NULL,
  op TEXT NOT NULL CHECK (op IN ('import','create','update','forget','restore','outside_edit','outside_create','outside_delete')),
  sha TEXT,
  text TEXT,
  session_id TEXT, cwd TEXT, branch TEXT,
  reason TEXT,
  index_line TEXT CHECK (index_line IS NULL OR json_valid(index_line))
) STRICT;
CREATE INDEX IF NOT EXISTS memory_versions_mem ON memory_versions(memory_id, at);
CREATE TABLE IF NOT EXISTS memory_evidence (
  memory_id TEXT NOT NULL, session_id TEXT NOT NULL,
  role TEXT NOT NULL CHECK (role IN ('origin','editor','deleter')),
  source TEXT NOT NULL CHECK (source IN ('remember','frontmatter','transcript_tool','transcript_bash','watch')),
  at INTEGER, cwd TEXT, branch TEXT,
  refs TEXT CHECK (refs IS NULL OR json_valid(refs)),
  PRIMARY KEY (memory_id, session_id, role)
) STRICT;
CREATE TABLE IF NOT EXISTS memory_use (
  memory_id TEXT NOT NULL, at INTEGER NOT NULL, session_id TEXT, conn TEXT,
  kind TEXT NOT NULL CHECK (kind IN ('shown','opened','file_read','updated')),
  source TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS memory_use_mem ON memory_use(memory_id, at);
CREATE INDEX IF NOT EXISTS memory_use_sess ON memory_use(session_id, memory_id);
CREATE TABLE IF NOT EXISTS session_bind (
  session_id TEXT PRIMARY KEY, cwd TEXT, family TEXT, transcript_path TEXT,
  conn TEXT, first_at INTEGER, last_at INTEGER
) STRICT;
CREATE INDEX IF NOT EXISTS session_bind_conn ON session_bind(conn);
CREATE TABLE IF NOT EXISTS work_state (
  id INTEGER PRIMARY KEY, at INTEGER NOT NULL,
  session_id TEXT, thought_id TEXT, cwd TEXT, branch TEXT,
  status TEXT NOT NULL CHECK (status IN ('active','waiting','blocked','done','dropped')),
  next TEXT, blocked TEXT
) STRICT;
CREATE INDEX IF NOT EXISTS work_state_sess ON work_state(session_id, at);
CREATE INDEX IF NOT EXISTS work_state_thought ON work_state(thought_id, at);";

/// A file that is gone, and a new file with the same bytes in the same folder, within this many seconds of each
/// other are one rename.
const RENAME_SECONDS: i64 = 10;
/// A write of pond.wiki's own is not stored again when the watch sees it this soon after.
const RECENT: Duration = Duration::from_secs(10);

/// True while the first import runs: the versions it stores are `import`, not `outside_create`.
static IMPORTING: AtomicBool = AtomicBool::new(false);

/// store.db in the data folder, with these tables. The schema runs at every open (it is idempotent), not through
/// `user_version`, which the usage log of the same file owns.
pub fn open(path: &Path) -> rusqlite::Result<Db> {
    let db = Db::open(path, "", 0)?;
    {
        let c = db.write();
        c.execute_batch(SCHEMA)?;
        // `index_line` came after the first stores were made
        let has: bool = c.prepare("SELECT 1 FROM pragma_table_info('memory_versions') WHERE name = 'index_line'")?.exists([])?;
        if !has {
            c.execute_batch("ALTER TABLE memory_versions ADD COLUMN index_line TEXT CHECK (index_line IS NULL OR json_valid(index_line))")?;
        }
    }
    Ok(db)
}

pub fn db() -> Option<&'static Db> {
    static DB: OnceLock<Option<Db>> = OnceLock::new();
    DB.get_or_init(|| open(&store::data_dir().join("store.db")).map_err(|e| eprintln!("memory store: {e}")).ok()).as_ref()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The lock of one project folder's memory files. Every write to a folder, and every `observe` of a file in it,
/// holds it, so that a writer's check of the disk against the store and its write are one step.
pub fn folder_lock(folder: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    lock(LOCKS.get_or_init(Default::default)).entry(folder.to_string()).or_default().clone()
}

fn recent_writes() -> &'static Mutex<HashMap<PathBuf, (String, Instant)>> {
    static R: OnceLock<Mutex<HashMap<PathBuf, (String, Instant)>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

/// Notes that this process wrote `sha` to `path` and stored its version: the watch event that follows is not a
/// new version.
pub fn note_write(path: &Path, sha: &str) {
    let mut r = lock(recent_writes());
    r.retain(|_, (_, t)| t.elapsed() < RECENT);
    r.insert(path.to_path_buf(), (sha.to_string(), Instant::now()));
}

fn just_written(path: &Path, sha: &str) -> bool {
    lock(recent_writes()).get(path).is_some_and(|(s, t)| s == sha && t.elapsed() < RECENT)
}

/// What `observe` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seen {
    /// The store already holds these bytes (or pond.wiki just wrote them).
    Same,
    /// A file the store did not know (or knew as gone); `alias_of`: the id it was renamed from.
    Created { alias_of: Option<String> },
    Edited,
    Deleted { alias_to: Option<String> },
    /// Not on disk and not known: nothing to do.
    Unknown,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Opts {
    /// Store new files as `import` (the first start).
    pub import: bool,
    /// Look for the live session that made the change (the watch); off for the start-up pass.
    pub live: bool,
}

fn now() -> i64 {
    store::now() as i64
}

struct Row {
    sha: Option<String>,
    gone_at: Option<i64>,
}

/// The working folder of a memory file's project folder, for the live session lookup.
fn cwd_of(path: &Path) -> String {
    path.parent().and_then(Path::parent).map(index::parsers::project_of).unwrap_or_default()
}

fn caller(ix: &Index, path: &Path, opts: Opts) -> Option<String> {
    if !opts.live {
        return None;
    }
    let cwd = cwd_of(path);
    (!cwd.is_empty()).then(|| ix.calling_session(&cwd, &path.to_string_lossy())).flatten().map(|s| raw_session(&s))
}

/// A Claude session id as Claude Code writes it in `originSessionId`: the uuid, without the index's `claude:`.
pub fn raw_session(s: &str) -> String {
    s.trim().strip_prefix("claude:").unwrap_or(s.trim()).to_string()
}

/// The watch's and the sweep's entry: the daemon's store, the live session lookup on. Errors are logged.
pub fn observe(ix: &Index, path: &Path) {
    let Some(db) = db() else { return };
    let opts = Opts { import: IMPORTING.load(Ordering::SeqCst), live: true };
    if let Err(e) = observe_in(db, ix, path, opts) {
        eprintln!("memory store: {}: {e}", path.display());
    }
}

/// Record what changed at `path` since the store last saw it (spec 6.4).
pub fn observe_in(db: &Db, ix: &Index, path: &Path, opts: Opts) -> Result<Seen, String> {
    let id = memory::id_of(path).ok_or("not a memory file")?;
    let (folder, _) = memory::split_id(&id).ok_or("not a memory id")?;
    let held = folder_lock(folder);
    let _g = lock(&held);
    observe_locked(db, ix, path, opts)
}

/// Record what changed at `path`. The caller must hold `folder_lock` of the file's folder.
pub fn observe_locked(db: &Db, ix: &Index, path: &Path, opts: Opts) -> Result<Seen, String> {
    let id = memory::id_of(path).ok_or("not a memory file")?;
    let (folder, stem) = memory::split_id(&id).map(|(f, s)| (f.to_string(), s.to_string())).ok_or("not a memory id")?;
    let row: Option<Row> = db.read(|c| c.query_row("SELECT sha, gone_at FROM memory_files WHERE id = ?", [&id],
        |r| Ok(Row { sha: r.get(0)?, gone_at: r.get(1)? })).optional()).map_err(|e| e.to_string())?;
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return deleted(db, ix, path, &id, &folder, row, opts),
        Err(e) => return Err(e.to_string()),
    };
    let sha = memory::sha256_hex(&bytes);
    let live_row = row.as_ref().filter(|r| r.gone_at.is_none());
    if just_written(path, &sha) || live_row.is_some_and(|r| r.sha.as_deref() == Some(sha.as_str())) {
        return Ok(Seen::Same);
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let m = memfile::parse(&text);
    let home = ix.config().home.clone();
    let fam = path.parent().and_then(Path::parent).and_then(|p| family::of_folder(p, &home));
    let edit = live_row.is_some();
    let op = if edit { "outside_edit" } else if opts.import { "import" } else { "outside_create" };
    let session = caller(ix, path, opts);
    let at = now();
    let p = path.to_string_lossy().into_owned();
    let alias = db.tx(|t| {
        t.execute("INSERT INTO memory_versions (memory_id, at, op, sha, text, session_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                  params![id, at, op, sha, text, session])?;
        t.execute("INSERT INTO memory_files (id, path, folder, stem, name, description, type, origin_session, modified, family, sha) \
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) ON CONFLICT(id) DO UPDATE SET path = excluded.path, \
                   name = excluded.name, description = excluded.description, type = excluded.type, \
                   origin_session = excluded.origin_session, modified = excluded.modified, family = excluded.family, \
                   sha = excluded.sha, gone_at = NULL, alias_of = NULL",
                  params![id, p, folder, stem, m.name.clone().unwrap_or_else(|| stem.clone()), m.description, m.mtype.map(|t| t.as_str()),
                          m.origin, m.modified, fam, sha])?;
        if let Some(origin) = &m.origin {
            t.execute("INSERT OR IGNORE INTO memory_evidence (memory_id, session_id, role, source, at) VALUES (?1, ?2, 'origin', 'frontmatter', ?3)",
                      params![id, origin, at])?;
        }
        if let Some(s) = &session {
            let role = if edit || m.origin.as_deref().is_some_and(|o| o != s) { "editor" } else { "origin" };
            t.execute("INSERT INTO memory_evidence (memory_id, session_id, role, source, at) VALUES (?1, ?2, ?3, 'watch', ?4) \
                       ON CONFLICT DO UPDATE SET at = excluded.at", params![id, s, role, at])?;
        }
        if edit {
            return Ok(None);
        }
        // a rename: an id of this folder went away moments ago with these same bytes
        let old: Option<String> = t.query_row(
            "SELECT id FROM memory_files WHERE folder = ?1 AND id <> ?2 AND sha = ?3 AND gone_at >= ?4 AND alias_of IS NULL \
             ORDER BY gone_at DESC LIMIT 1", params![folder, id, sha, at - RENAME_SECONDS], |r| r.get(0)).optional()?;
        if let Some(o) = &old {
            t.execute("UPDATE memory_files SET alias_of = ?1 WHERE id = ?2", params![id, o])?;
        }
        Ok(old)
    }).map_err(|e| e.to_string())?;
    Ok(if edit { Seen::Edited } else { Seen::Created { alias_of: alias } })
}

fn deleted(db: &Db, ix: &Index, path: &Path, id: &str, folder: &str, row: Option<Row>, opts: Opts) -> Result<Seen, String> {
    let Some(row) = row.filter(|r| r.gone_at.is_none()) else { return Ok(Seen::Unknown) };
    let session = caller(ix, path, opts);
    let at = now();
    let alias = db.tx(|t| {
        let last: Option<String> = t.query_row(
            "SELECT text FROM memory_versions WHERE memory_id = ? AND text IS NOT NULL ORDER BY at DESC, id DESC LIMIT 1",
            [id], |r| r.get(0)).optional()?;
        t.execute("INSERT INTO memory_versions (memory_id, at, op, sha, text, session_id) VALUES (?1, ?2, 'outside_delete', ?3, ?4, ?5)",
                  params![id, at, row.sha, last, session])?;
        t.execute("UPDATE memory_files SET gone_at = ?1 WHERE id = ?2", params![at, id])?;
        if let Some(s) = &session {
            t.execute("INSERT INTO memory_evidence (memory_id, session_id, role, source, at) VALUES (?1, ?2, 'deleter', 'watch', ?3) \
                       ON CONFLICT DO UPDATE SET at = excluded.at", params![id, s, at])?;
        }
        // a rename whose new file was seen first: a live id of this folder that came in moments ago with these bytes
        let new: Option<String> = t.query_row(
            "SELECT f.id FROM memory_files f WHERE f.folder = ?1 AND f.id <> ?2 AND f.sha = ?3 AND f.gone_at IS NULL \
             AND EXISTS (SELECT 1 FROM memory_versions v WHERE v.memory_id = f.id AND v.op IN ('outside_create', 'import') AND v.at >= ?4) \
             LIMIT 1", params![folder, id, row.sha, at - RENAME_SECONDS], |r| r.get(0)).optional()?;
        if let Some(n) = &new {
            t.execute("UPDATE memory_files SET alias_of = ?1 WHERE id = ?2", params![n, id])?;
        }
        Ok(new)
    }).map_err(|e| e.to_string())?;
    Ok(Seen::Deleted { alias_to: alias })
}

/// What the start-up pass found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Import {
    pub files: usize,
    pub created: usize,
    pub edited: usize,
    pub deleted: usize,
    pub renamed: usize,
    pub errors: usize,
}

/// `observe` every memory file on disk, then every file the store holds as live that is gone. On a store with no
/// memory yet, new files are stored as `import`. Reads files and writes store.db only: index.db is the sweep's.
pub fn import_in(db: &Db, ix: &Index) -> Import {
    let empty = db.read(|c| c.query_row("SELECT COUNT(*) FROM memory_files", [], |r| r.get::<_, i64>(0))).unwrap_or(0) == 0;
    let opts = Opts { import: empty, live: false };
    let mut out = Import::default();
    let count = |r: Result<Seen, String>, out: &mut Import| match r {
        Ok(Seen::Created { alias_of }) => {
            out.created += 1;
            out.renamed += alias_of.is_some() as usize;
        }
        Ok(Seen::Edited) => out.edited += 1,
        Ok(Seen::Deleted { .. }) => out.deleted += 1,
        Ok(_) => {}
        Err(_) => out.errors += 1,
    };
    for p in index::sessions::memory_files(&ix.config()) {
        out.files += 1;
        count(observe_in(db, ix, &p, opts), &mut out);
    }
    let live: Vec<String> = db.read(|c| {
        c.prepare("SELECT path FROM memory_files WHERE gone_at IS NULL")?.query_map([], |r| r.get(0))?.collect()
    }).unwrap_or_default();
    for p in live.iter().map(Path::new).filter(|p| !p.exists()) {
        count(observe_in(db, ix, p, opts), &mut out);
    }
    out
}

/// A session that the hook saw within this many seconds can bind a connection in its folder.
pub const BIND_SECONDS: i64 = 15 * 60;

/// The step of `tool_caller` that named the session. Results carry it, so that a wrong session can be traced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// The tool's `session` argument.
    Argument,
    /// Exactly one live session in the folder has the tool call in its transcript tail.
    Transcript,
    /// The connection was bound to the session before.
    Connection,
    /// Exactly one session that the hook saw in the last BIND_SECONDS works in the folder or its family.
    Recent,
}

impl Found {
    pub fn as_str(self) -> &'static str {
        match self {
            Found::Argument => "argument",
            Found::Transcript => "transcript",
            Found::Connection => "connection",
            Found::Recent => "recent",
        }
    }
}

/// Upsert a session's binding row: where it works, its transcript, and the connection it calls from. A connection
/// belongs to one session at a time, so binding it here unbinds it from any other session.
pub fn bind(db: &Db, session: &str, cwd: Option<&str>, transcript: Option<&str>, conn: Option<&str>) -> rusqlite::Result<()> {
    let session = raw_session(session);
    let cwd = cwd.filter(|c| !c.is_empty());
    let fam = cwd.and_then(|c| family::key(Path::new(c)));
    let conn = conn.filter(|c| !c.is_empty());
    let at = now();
    db.tx(|t| {
        if let Some(c) = conn {
            t.execute("UPDATE session_bind SET conn = NULL WHERE conn = ?1 AND session_id <> ?2", params![c, session])?;
        }
        t.execute("INSERT INTO session_bind (session_id, cwd, family, transcript_path, conn, first_at, last_at) \
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6) ON CONFLICT(session_id) DO UPDATE SET \
                   cwd = COALESCE(excluded.cwd, cwd), family = COALESCE(excluded.family, family), \
                   transcript_path = COALESCE(excluded.transcript_path, transcript_path), \
                   conn = COALESCE(excluded.conn, conn), last_at = excluded.last_at",
                  params![session, cwd, fam, transcript, conn, at])?;
        Ok(())
    })
}

/// The session a connection is bound to.
pub fn bound_session(db: &Db, conn: &str) -> Option<String> {
    if conn.is_empty() {
        return None;
    }
    db.read(|c| c.query_row("SELECT session_id FROM session_bind WHERE conn = ? ORDER BY last_at DESC LIMIT 1", [conn],
                            |r| r.get(0)).optional()).ok().flatten()
}

/// The Claude session that makes a tool call (spec 9), as Claude Code writes it in `originSessionId`, and how it
/// was found. In order:
/// 1. the `session` argument;
/// 2. exactly one live session in `cwd` whose transcript tail holds `needle` (the call's own words);
/// 3. the session the connection was bound to;
/// 4. exactly one session that the hook saw in the last BIND_SECONDS, in `cwd` or its family, not bound to another
///    connection.
///
/// Steps 1, 2 and 4 bind the connection, so later calls find it at step 3. The transcript comes before the
/// connection because one Claude Code process (one connection) runs a new session after /clear or /resume.
/// None: nothing matched, or more than one did. Then the write goes on without a session.
pub fn tool_caller(db: &Db, ix: &Index, explicit: Option<&str>, conn: &str, cwd: &str, needle: &str) -> Option<(String, Found)> {
    let bind_here = |s: &str| {
        let _ = bind(db, s, Some(cwd), None, Some(conn));
    };
    if let Some(s) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        let s = raw_session(s);
        bind_here(&s);
        return Some((s, Found::Argument));
    }
    if !cwd.is_empty() && !needle.trim().is_empty() {
        let found = ix.calling_sessions(cwd, needle);
        if let [one] = found.as_slice() {
            let s = raw_session(one);
            bind_here(&s);
            return Some((s, Found::Transcript));
        }
    }
    // a call without a connection id (the CLI, plain HTTP) has nothing to bind
    if conn.is_empty() || cwd.is_empty() {
        return None;
    }
    if let Some(s) = bound_session(db, conn) {
        return Some((s, Found::Connection));
    }
    let fam = family::key(Path::new(cwd));
    let rows: Vec<(String, Option<String>, Option<String>)> = db.read(|c| {
        c.prepare("SELECT session_id, cwd, family FROM session_bind WHERE last_at >= ?1 AND (conn IS NULL OR conn = ?2)")?
            .query_map(params![now() - BIND_SECONDS, conn], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()
    }).unwrap_or_default();
    let here = cwd.trim_end_matches('/');
    let near: Vec<&String> = rows.iter()
        .filter(|(_, c, f)| c.as_deref().map(|c| c.trim_end_matches('/')) == Some(here) || (fam.is_some() && f.as_deref() == fam.as_deref()))
        .map(|r| &r.0).collect();
    if let [one] = near.as_slice() {
        let s = (*one).clone();
        bind_here(&s);
        return Some((s, Found::Recent));
    }
    None
}

/// Store that `ids` were used: kind is shown, opened, file_read or updated; source is hook, mcp, transcript or
/// remember.
pub fn log_use(db: &Db, ids: &[String], kind: &str, source: &str, session: Option<&str>, conn: Option<&str>) -> rusqlite::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let at = now();
    let conn = conn.filter(|c| !c.is_empty());
    db.tx(|t| {
        for id in ids {
            t.execute("INSERT INTO memory_use (memory_id, at, session_id, conn, kind, source) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                      params![id, at, session, conn, kind, source])?;
        }
        Ok(())
    })
}

/// The decayed use and show counts of every memory at `now` (spec 7.4). A kind counts once per memory, session
/// (or connection) and day; opened and file_read weigh 1, updated 0.5, and each halves every USE_HALF_LIFE_DAYS.
pub fn use_counts_in(db: &Db, now: f64) -> HashMap<String, memory::Use> {
    type R = (String, String, i64, String);
    let rows: Vec<R> = db.read(|c| {
        c.prepare("SELECT memory_id, kind, at, COALESCE(session_id, conn, '') FROM memory_use")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect()
    }).unwrap_or_default();
    let mut once: HashMap<(String, String, i64, bool), f32> = HashMap::new();
    for (id, kind, at, who) in rows {
        let w = match kind.as_str() {
            "opened" | "file_read" | "shown" => 1.0,
            "updated" => 0.5,
            _ => continue,
        };
        let age = ((now - at as f64) / 86400.0).max(0.0);
        let decayed = w * 0.5f64.powf(age / memory::USE_HALF_LIFE_DAYS) as f32;
        let e = once.entry((id, who, at.div_euclid(86400), kind == "shown")).or_default();
        *e = e.max(decayed);
    }
    let mut out: HashMap<String, memory::Use> = HashMap::new();
    for ((id, _, _, shown), w) in once {
        let u = out.entry(id).or_default();
        if shown {
            u.shown += w;
        } else {
            u.uses += w;
        }
    }
    out
}

pub fn use_counts() -> HashMap<String, memory::Use> {
    db().map(|db| use_counts_in(db, store::now())).unwrap_or_default()
}

/// Uses of one memory by kind, all time: (kind, rows, sessions or connections).
pub fn use_summary(db: &Db, id: &str) -> Vec<(String, i64, i64)> {
    db.read(|c| {
        c.prepare("SELECT kind, COUNT(*), COUNT(DISTINCT COALESCE(session_id, conn)) FROM memory_use WHERE memory_id = ? \
                   GROUP BY kind ORDER BY kind")?
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()
    }).unwrap_or_default()
}

/// Store what a transcript shows a session did to memory files (spec 6.5): an edit or a delete is evidence (editor
/// or deleter, through a file tool or a Bash command), a read is a `file_read` use. The rows are keyed, so indexing
/// the session again adds nothing. The refs of new evidence are the PRs and tickets of the session's thought.
pub fn evidence_in(db: &Db, ix: &Index, d: &index::sessions::Indexed) -> rusqlite::Result<usize> {
    if d.memory.is_empty() || !d.id.starts_with("claude:") || d.id.contains(":memory/") {
        return Ok(0);
    }
    let sid = raw_session(&d.id);
    let at = memory::secs_of(&d.at).map(|t| t as i64).unwrap_or_else(now);
    let cwd = (!d.project.is_empty()).then_some(d.project.as_str());
    let mut refs: Option<Option<String>> = None;
    let mut thought_refs = || -> Option<String> {
        refs.get_or_insert_with(|| {
            let card = ix.session_card(&d.id)?;
            let prs: Vec<&str> = card["pull_requests"].as_array()?.iter().filter_map(|p| p["url"].as_str()).collect();
            let tickets: Vec<&str> = card["tickets"].as_array()?.iter().filter_map(|t| t["key"].as_str()).collect();
            (!prs.is_empty() || !tickets.is_empty())
                .then(|| serde_json::json!({"prs": prs, "tickets": tickets, "files": []}).to_string())
        }).clone()
    };
    let mut n = 0;
    for (path, what, bash) in &d.memory {
        let Some(id) = memory::id_of(Path::new(path)) else { continue };
        if *what == index::parsers::READ {
            // one row per read at the time of its transcript line, keyed by that time; a read with no time falls
            // back to one row per session at the session's last time
            let times: Vec<i64> = d.memory_reads.iter().filter(|(p, _)| p == path)
                .filter_map(|(_, ts)| memory::secs_of(ts)).map(|t| t as i64).collect();
            if times.is_empty() {
                n += db.tx(|t| t.execute(
                    "INSERT INTO memory_use (memory_id, at, session_id, kind, source) SELECT ?1, ?2, ?3, 'file_read', 'transcript' \
                     WHERE NOT EXISTS (SELECT 1 FROM memory_use WHERE memory_id = ?1 AND session_id = ?3 AND kind = 'file_read')",
                    params![id, at, sid]))?;
            }
            for read_at in times {
                n += db.tx(|t| t.execute(
                    "INSERT INTO memory_use (memory_id, at, session_id, kind, source) SELECT ?1, ?2, ?3, 'file_read', 'transcript' \
                     WHERE NOT EXISTS (SELECT 1 FROM memory_use WHERE memory_id = ?1 AND session_id = ?3 AND kind = 'file_read' AND at = ?2)",
                    params![id, read_at, sid]))?;
            }
            continue;
        }
        let role = if *what == index::parsers::DELETED { "deleter" } else { "editor" };
        let has = db.read(|c| c.query_row(
            "SELECT 1 FROM memory_evidence WHERE memory_id = ? AND session_id = ? AND role = ?", params![id, sid, role],
            |_| Ok(())).optional()).map(|r| r.is_some()).unwrap_or(false);
        if has {
            continue;
        }
        let source = if *bash { "transcript_bash" } else { "transcript_tool" };
        let r = thought_refs();
        n += db.tx(|t| t.execute(
            "INSERT OR IGNORE INTO memory_evidence (memory_id, session_id, role, source, at, cwd, branch, refs) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)", params![id, sid, role, source, at, cwd, d.branch, r]))?;
    }
    Ok(n)
}

/// The daemon's evidence pass, after each index of a session. Errors are logged.
pub fn evidence(ix: &Index, d: &index::sessions::Indexed) {
    if let Some(db) = db()
        && let Err(e) = evidence_in(db, ix, d) {
        eprintln!("memory evidence of {}: {e}", d.id);
    }
}

/// One `record_state` row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    pub at: i64,
    pub session: Option<String>,
    pub thought: Option<String>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub status: String,
    pub next: Option<String>,
    /// The blocker, or what the work waits on.
    pub blocked: Option<String>,
}

fn state_row(r: &rusqlite::Row) -> rusqlite::Result<State> {
    Ok(State { at: r.get(0)?, session: r.get(1)?, thought: r.get(2)?, cwd: r.get(3)?, branch: r.get(4)?, status: r.get(5)?,
               next: r.get(6)?, blocked: r.get(7)? })
}

const STATE_COLS: &str = "at, session_id, thought_id, cwd, branch, status, next, blocked";

/// Append a work state row; rows are never changed. Returns its id.
pub fn add_state(db: &Db, s: &State) -> rusqlite::Result<i64> {
    db.tx(|t| {
        t.execute(&format!("INSERT INTO work_state ({STATE_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"),
                  params![s.at, s.session, s.thought, s.cwd, s.branch, s.status, s.next, s.blocked])?;
        Ok(t.last_insert_rowid())
    })
}

/// The state rows recorded for a thought or for one of its sessions, the newest first. Thought ids change when
/// thoughts join, so a session's rows are found by the session.
pub fn states_of(db: &Db, thought: &str, sessions: &[String], limit: usize) -> Vec<State> {
    let mut ids: Vec<String> = sessions.iter().map(|s| raw_session(s)).collect();
    ids.sort();
    ids.dedup();
    let of_sessions = if ids.is_empty() { String::new() } else { format!("OR session_id IN ({})", vec!["?"; ids.len()].join(", ")) };
    let sql = format!("SELECT {STATE_COLS} FROM work_state WHERE thought_id = ? {of_sessions} ORDER BY at DESC, id DESC LIMIT {limit}");
    let args: Vec<&str> = std::iter::once(thought).chain(ids.iter().map(String::as_str)).collect();
    db.read(|c| c.prepare(&sql)?.query_map(rusqlite::params_from_iter(args), state_row)?.collect()).unwrap_or_default()
}

/// Open work in a family, the newest first: the newest row of each thought (or session) whose status is not done
/// or dropped, recorded in a folder of `family`; for no family or HOME, recorded in `cwd` itself. `work` is the key
/// of a row's piece of work as the index sees it now: rows under a joined thought id, or from before the session
/// had a thought, share the key of the newer rows.
pub fn open_states(db: &Db, family: Option<&str>, cwd: &str, limit: usize, work: &dyn Fn(&State) -> String) -> Vec<State> {
    let rows: Vec<State> = db.read(|c| {
        c.prepare(&format!("SELECT {STATE_COLS} FROM work_state ORDER BY at DESC, id DESC LIMIT 500"))?
            .query_map([], state_row)?.collect()
    }).unwrap_or_default();
    let mut seen: std::collections::HashSet<String> = Default::default();
    let mut keys: HashMap<String, Option<String>> = HashMap::new();
    let mut out = Vec::new();
    for s in rows {
        if !seen.insert(work(&s)) {
            continue;
        }
        let here = s.cwd.as_deref().is_some_and(|c| match family {
            Some(f) if f != family::HOME => keys.entry(c.to_string()).or_insert_with(|| family::key(Path::new(c))).as_deref() == Some(f),
            _ => c.trim_end_matches('/') == cwd.trim_end_matches('/'),
        });
        if here && !matches!(s.status.as_str(), "done" | "dropped") {
            out.push(s);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// The daemon's start-up pass (crash recovery and first import), then the first build of the memory cache.
pub fn import(ix: &Index, log: &dyn Fn(&str)) {
    let Some(db) = db() else { return };
    let t0 = Instant::now();
    IMPORTING.store(db.read(|c| c.query_row("SELECT COUNT(*) FROM memory_files", [], |r| r.get::<_, i64>(0))).unwrap_or(0) == 0,
                    Ordering::SeqCst);
    let r = import_in(db, ix);
    IMPORTING.store(false, Ordering::SeqCst);
    let removed = crate::remember::clean_all_tmp(&ix.config().home, crate::remember::ORPHAN_AGE);
    if removed > 0 {
        log(&format!("memory files: removed {removed} temp files of writes that did not finish"));
    }
    log(&format!("memory files: {} on disk, {} new, {} changed, {} gone ({} renamed), {} errors, in {} ms",
                 r.files, r.created, r.edited, r.deleted, r.renamed, r.errors, t0.elapsed().as_millis()));
    ix.memory_rebuild();
}

#[cfg(test)]
mod tests {
    use super::*;
    use index::{Config, Embed};
    use serde_json::json;

    /// Words hashed into a vector, so that texts that share words are near.
    struct Words;

    impl Embed for Words {
        fn embed(&self, texts: &[&str], _query: bool) -> Vec<Vec<f32>> {
            texts.iter().map(|t| {
                let mut v = vec![0f32; 32];
                for w in t.split_whitespace() {
                    v[w.bytes().fold(7usize, |h, b| h.wrapping_mul(31) ^ b as usize) % 32] += 1.0;
                }
                v
            }).collect()
        }
        fn dim(&self) -> usize {
            32
        }
    }

    struct Fixture {
        dir: PathBuf,
        db: Db,
        ix: Arc<Index>,
        mem: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn fixture(name: &str) -> Fixture {
        let dir = std::env::temp_dir().join(format!("pondwiki-memstore-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let mem = home.join(".claude/projects/-work-app/memory");
        std::fs::create_dir_all(&mem).unwrap();
        let db = open(&dir.join("store.db")).unwrap();
        let ix = Arc::new(Index::memory(Arc::new(Words), Config::new(json!({}), home)).unwrap());
        Fixture { dir, db, ix, mem }
    }

    fn file(desc: &str, origin: Option<&str>) -> String {
        let o = origin.map(|o| format!("  originSessionId: {o}\n")).unwrap_or_default();
        format!("---\nname: style\ndescription: \"{desc}\"\nmetadata:\n  node_type: memory\n  type: feedback\n{o}---\n\nKeep answers short.\n")
    }

    fn versions(db: &Db, id: &str) -> Vec<(String, Option<String>)> {
        db.read(|c| c.prepare("SELECT op, text FROM memory_versions WHERE memory_id = ? ORDER BY id")?
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).unwrap()
    }

    const ID: &str = "claude:memory/-work-app/style";

    #[test]
    fn schema_is_strict_and_opens_twice() {
        let f = fixture("schema");
        drop(open(&f.dir.join("store.db")).unwrap());
        let bad = f.db.tx(|t| t.execute("INSERT INTO memory_versions (memory_id, at, op) VALUES ('x', 1, 'rewrite')", []));
        assert!(bad.is_err(), "op is checked");
        let bad = f.db.tx(|t| t.execute("INSERT INTO memory_use (memory_id, at, kind, source) VALUES ('x', 'soon', 'shown', 'hook')", []));
        assert!(bad.is_err(), "STRICT types");
        // the usage log shares the file and keeps its own user_version
        assert_eq!(f.db.read(|c| c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))).unwrap(), 0);
    }

    #[test]
    fn a_store_made_before_index_line_gets_the_column() {
        let f = fixture("migrate");
        let path = f.dir.join("old.db");
        let old = SCHEMA.replace(",\n  index_line TEXT CHECK (index_line IS NULL OR json_valid(index_line))", "");
        assert_ne!(old, SCHEMA);
        Db::open(&path, "", 0).unwrap().write().execute_batch(&old).unwrap();
        let db = open(&path).unwrap();
        db.tx(|t| t.execute("INSERT INTO memory_versions (memory_id, at, op, index_line) VALUES ('x', 1, 'forget', '{\"line\":\"- [x](x.md)\"}')", []))
            .unwrap();
        assert!(db.tx(|t| t.execute("INSERT INTO memory_versions (memory_id, at, op, index_line) VALUES ('x', 1, 'forget', 'not json')", [])).is_err());
        drop(open(&path).unwrap());
    }

    #[test]
    fn import_then_outside_edit_delete_and_restore() {
        let f = fixture("flow");
        let p = f.mem.join("style.md");
        std::fs::write(&p, file("short answers", Some("s-origin"))).unwrap();
        std::fs::write(f.mem.join("MEMORY.md"), "- [style](style.md) — short\n").unwrap();
        let r = import_in(&f.db, &f.ix);
        assert_eq!((r.files, r.created, r.edited, r.deleted), (1, 1, 0, 0));
        assert_eq!(versions(&f.db, ID), vec![("import".into(), Some(file("short answers", Some("s-origin"))))]);
        let (ty, origin, fam): (String, String, Option<String>) = f.db.read(|c| c.query_row(
            "SELECT type, origin_session, family FROM memory_files WHERE id = ?", [ID], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))).unwrap();
        assert_eq!((ty.as_str(), origin.as_str(), fam), ("feedback", "s-origin", None));
        let ev: i64 = f.db.read(|c| c.query_row(
            "SELECT COUNT(*) FROM memory_evidence WHERE memory_id = ? AND role = 'origin' AND source = 'frontmatter'", [ID], |r| r.get(0))).unwrap();
        assert_eq!(ev, 1);

        // a second pass with nothing changed stores nothing
        assert_eq!(import_in(&f.db, &f.ix), Import { files: 1, ..Default::default() });

        let opts = Opts { import: false, live: true };
        std::fs::write(&p, file("very short answers", Some("s-origin"))).unwrap();
        assert_eq!(observe_in(&f.db, &f.ix, &p, opts), Ok(Seen::Edited));
        assert_eq!(observe_in(&f.db, &f.ix, &p, opts), Ok(Seen::Same));

        // a write of pond.wiki's own that it noted is not stored again
        let mine = file("the shortest answers", Some("s-origin"));
        std::fs::write(&p, &mine).unwrap();
        note_write(&p, &memory::sha256_hex(mine.as_bytes()));
        assert_eq!(observe_in(&f.db, &f.ix, &p, opts), Ok(Seen::Same));

        std::fs::remove_file(&p).unwrap();
        assert_eq!(observe_in(&f.db, &f.ix, &p, opts), Ok(Seen::Deleted { alias_to: None }));
        assert_eq!(observe_in(&f.db, &f.ix, &p, opts), Ok(Seen::Unknown));
        let v = versions(&f.db, ID);
        assert_eq!(v.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), vec!["import", "outside_edit", "outside_delete"]);
        // the delete keeps the last text the store had
        assert_eq!(v[2].1.as_deref(), Some(file("very short answers", Some("s-origin")).as_str()));
        let gone: Option<i64> = f.db.read(|c| c.query_row("SELECT gone_at FROM memory_files WHERE id = ?", [ID], |r| r.get(0))).unwrap();
        assert!(gone.is_some());

        // the file comes back by hand: a new version, the row is live again
        std::fs::write(&p, file("short answers", None)).unwrap();
        assert_eq!(observe_in(&f.db, &f.ix, &p, opts), Ok(Seen::Created { alias_of: None }));
        let gone: Option<i64> = f.db.read(|c| c.query_row("SELECT gone_at FROM memory_files WHERE id = ?", [ID], |r| r.get(0))).unwrap();
        assert!(gone.is_none());
        assert_eq!(versions(&f.db, ID).last().unwrap().0, "outside_create");
    }

    #[test]
    fn a_rename_in_one_folder_sets_the_alias_either_order() {
        let f = fixture("rename");
        let opts = Opts { import: false, live: false };
        for (old, new, delete_first) in [("a", "b", true), ("c", "d", false)] {
            let (po, pn) = (f.mem.join(format!("{old}.md")), f.mem.join(format!("{new}.md")));
            let text = file(&format!("fact {old}"), None);
            std::fs::write(&po, &text).unwrap();
            assert!(matches!(observe_in(&f.db, &f.ix, &po, opts), Ok(Seen::Created { .. })));
            std::fs::rename(&po, &pn).unwrap();
            let (want_old, want_new) = (format!("claude:memory/-work-app/{old}"), format!("claude:memory/-work-app/{new}"));
            if delete_first {
                assert_eq!(observe_in(&f.db, &f.ix, &po, opts), Ok(Seen::Deleted { alias_to: None }));
                assert_eq!(observe_in(&f.db, &f.ix, &pn, opts), Ok(Seen::Created { alias_of: Some(want_old.clone()) }));
            } else {
                assert_eq!(observe_in(&f.db, &f.ix, &pn, opts), Ok(Seen::Created { alias_of: None }));
                assert_eq!(observe_in(&f.db, &f.ix, &po, opts), Ok(Seen::Deleted { alias_to: Some(want_new.clone()) }));
            }
            let alias: Option<String> = f.db.read(|c| c.query_row("SELECT alias_of FROM memory_files WHERE id = ?", [&want_old], |r| r.get(0))).unwrap();
            assert_eq!(alias, Some(want_new));
        }
    }

    #[test]
    fn the_watch_stores_versions_through_the_index_hook() {
        let f = fixture("watch");
        let db = Arc::new(open(&f.dir.join("store.db")).unwrap());
        let d2 = db.clone();
        f.ix.on_memory_change(move |ix, p| {
            observe_in(&d2, ix, p, Opts { import: false, live: true }).unwrap();
        });
        let p = f.mem.join("style.md");
        std::fs::write(&p, file("short answers", None)).unwrap();
        let s = p.to_string_lossy().into_owned();
        assert_eq!(f.ix.sync_session_paths(std::slice::from_ref(&s), &|_| {}), 1);
        assert!(f.ix.mem_cache_built().unwrap().get(ID).is_some());
        std::fs::remove_file(&p).unwrap();
        assert_eq!(f.ix.sync_session_paths(std::slice::from_ref(&s), &|_| {}), 1);
        assert!(f.ix.mem_cache_built().unwrap().get(ID).is_none());
        let ops: Vec<String> = versions(&db, ID).into_iter().map(|v| v.0).collect();
        assert_eq!(ops, vec!["outside_create", "outside_delete"]);
    }
}
