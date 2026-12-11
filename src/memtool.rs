//! The read side of Claude Code's memory files and the agents' work state: the `memory` tool (one memory with its
//! evidence and history, a ranked search, or the memories of the caller's repo), `record_state`, and the agent
//! state line that `thoughts` and `recall` show after a thought's own evidence.
//!
//! State comes from evidence first (the thought's prompts, replies, pull requests and tickets). `record_state`
//! adds only what evidence cannot show: the next step, a blocker, or what the work waits on. Its line carries its
//! date, and is flagged when the thought has newer work than the row or the row is older than STALE_DAYS.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use index::memfile::{self, Type};
use index::memory::{self, Ctx, Mem, Mode};
use index::thoughts::Link;
use index::{Index, family};
use regex::Regex;
use serde_json::{Map, Value, json};
use store::Db;
use store::rusqlite::OptionalExtension;

use crate::memstore::{self, State};

/// The memory list (no query, no id) stops at this many characters: Claude Code loads 200 lines of MEMORY.md.
const LIST_CHARS: usize = 12000;
const QUERY_CHARS: usize = 2000;
/// The top hit of a query shows this much of its body.
const TOP_BODY: usize = 600;
const HISTORY_CHARS: usize = 4000;
/// `next`, `blocked` and `waiting_on` of record_state.
const STATE_TEXT: usize = 300;
const STATUSES: [&str; 5] = ["active", "waiting", "blocked", "done", "dropped"];
pub const NO_FLOOR: &str = "no measured floor for this model: weak matches included";

static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[\[([^\]\n]{1,120})\]\]").expect("regex"));

/// Who calls: the connection's folder and id, and the `session` argument.
#[derive(Debug, Clone, Copy, Default)]
pub struct Caller<'a> {
    pub cwd: &'a str,
    pub conn: &'a str,
    pub session: Option<&'a str>,
}

fn s(a: &Map<String, Value>, k: &str) -> String {
    a.get(k).and_then(Value::as_str).map(str::trim).unwrap_or("").to_string()
}

fn cut(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn day(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default()
}

fn date_of(modified: Option<&str>) -> String {
    modified.and_then(|m| m.get(..10)).unwrap_or("no date").to_string()
}

pub(crate) fn tilde(p: &Path, home: &Path) -> String {
    match p.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.to_string_lossy()),
        Err(_) => p.to_string_lossy().into_owned(),
    }
}

fn projects(home: &Path) -> PathBuf {
    home.join(".claude/projects")
}

/// The family of a working folder: HOME for the home folder itself, else its repo's key.
pub fn caller_family(p: &Path, home: &Path) -> Option<String> {
    if p == home {
        return Some(family::HOME.into());
    }
    family::key(p)
}

/// The memory id that `what` names, when it names one: an id, a search id (`session:claude:memory/…`), a
/// session link (`pondwiki://session/…`) to one, or a memory file's path.
pub fn memory_id_of(what: &str, home: &Path) -> Option<String> {
    let w = what.trim();
    let w = match index::thoughts::link(w) {
        Some(Link::Session(sid)) => sid,
        _ => w.to_string(),
    };
    let w = w.strip_prefix("session:").unwrap_or(&w);
    if w.starts_with(memory::ID_PREFIX) {
        return Some(w.to_string());
    }
    let p = crate::remember::expand(w, home);
    (p.starts_with(projects(home)) && memory::is_topic_file(&p)).then(|| memory::id_of(&p)).flatten()
}

/// The types of the `type` argument: a string or a list. Err names an unknown one.
fn types_arg(a: &Map<String, Value>) -> Result<Vec<Type>, String> {
    let list: Vec<String> = match a.get("type") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(t)) if t.trim().is_empty() => Vec::new(),
        Some(Value::String(t)) => t.split(',').map(|x| x.trim().to_string()).collect(),
        Some(Value::Array(v)) => v.iter().filter_map(Value::as_str).map(String::from).collect(),
        Some(v) => return Err(format!("type must be a list of user, feedback, project, reference; not {v}")),
    };
    list.iter().map(|t| Type::parse(t).ok_or_else(|| format!("unknown memory type {t:?}: user, feedback, project or reference"))).collect()
}

/// `memory` (spec 10): with `id`, one memory in full; with `query`, the memories that rank for it; with neither,
/// the memories of the caller's repo and home, and the repo's open work.
pub fn memory_in(db: &Db, ix: &Index, a: &Map<String, Value>, c: &Caller) -> Result<String, String> {
    let home = ix.config().home.clone();
    let (id, query) = (s(a, "id"), s(a, "query"));
    let needle = if id.is_empty() { query.clone() } else { id.clone() };
    let session = memstore::tool_caller(db, ix, c.session, c.conn, c.cwd, &needle).map(|x| x.0);
    crate::usage::note_session(session.clone());
    if !id.is_empty() {
        return show(db, ix, &id, a.get("history").and_then(Value::as_bool).unwrap_or(false), session.as_deref(), c.conn);
    }
    let project = s(a, "project");
    let at = if project.is_empty() { PathBuf::from(c.cwd) } else { crate::remember::expand(&project, &home) };
    let fam = (!at.as_os_str().is_empty()).then(|| caller_family(&at, &home)).flatten();
    let here = family::encode(&at.to_string_lossy());
    let types = types_arg(a)?;
    let scope = Some(s(a, "scope")).filter(|x| !x.is_empty()).unwrap_or_else(|| "all".into());
    if scope != "all" && scope != "project" {
        return Err(format!("scope is project or all, not {scope:?}"));
    }
    let in_repo = |m: &Mem| m.folder == here || (fam.is_some() && m.family == fam);
    let keep = |m: &Mem| (types.is_empty() || m.mtype.is_some_and(|t| types.contains(&t))) && (scope == "all" || in_repo(m));
    let limit = a.get("limit").and_then(Value::as_i64).unwrap_or(5).clamp(1, 10) as usize;
    if !query.is_empty() {
        return search(db, ix, &query, fam.as_deref(), limit, &keep, &home);
    }
    Ok(list(db, ix, fam.as_deref(), &at, &|m| keep(m) && (in_repo(m) || m.family.as_deref() == Some(family::HOME))))
}

fn uses_of(db: &Db, id: &str) -> i64 {
    memstore::use_summary(db, id).iter().filter(|(k, _, _)| k != "shown").map(|(_, _, n)| n).sum()
}

fn body_of(path: &str) -> String {
    let text = std::fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    memfile::parse(&text).body(&text).trim().to_string()
}

fn search(db: &Db, ix: &Index, query: &str, fam: Option<&str>, limit: usize, keep: &dyn Fn(&Mem) -> bool, home: &Path)
    -> Result<String, String> {
    let q = ix.embed_query(query);
    if q.iter().all(|x| *x == 0.0) {
        return Err("the embedding model is not loaded yet; try again in a moment, or call memory with no query for the list".into());
    }
    let words: Vec<String> = memory::content_words(query).into_iter().collect();
    let ctx = Ctx { keep: Some(keep), ..Ctx::new(Mode::Tool, fam, limit) };
    let r = ix.memory_rank(&q, &words, &ctx);
    let found: Vec<Value> = r.hits.iter().map(|h| json!([h.mem.id, h.mem.path])).collect();
    crate::usage::note(found.len() as i64, Value::Array(found));
    let mut out = format!("Memories about \"{query}\" ({}):\n", r.hits.len());
    if r.floor.is_none() {
        out.push_str(&format!("({NO_FLOOR})\n"));
    }
    if r.hits.is_empty() {
        out.push_str("None above the floor. Call memory with no query for the list of this repo's memories.\n");
        return Ok(out);
    }
    for h in &r.hits {
        let m = &h.mem;
        let ty = m.mtype.map_or("unknown", Type::as_str);
        let stale = if h.stale { " | status may be stale" } else { "" };
        out.push_str(&format!("{} | {ty} | {} | {} | {} | uses {}{stale}\n", m.id, m.folder, date_of(m.modified.as_deref()),
                              cut(&m.description, 160), uses_of(db, &m.id)));
    }
    let top = &r.hits[0].mem;
    out.push_str(&format!("\nTop: {} ({})\n{}\n", top.name, tilde(Path::new(&top.path), home), cut(&body_of(&top.path), TOP_BODY)));
    out.push_str("\nCall memory with id=<id> for the full text, evidence and history.");
    Ok(cut(&out, QUERY_CHARS))
}

/// The on-demand MEMORY.md of the caller: its repo's memories and home's, newest first, one line each, then the
/// repo's open work.
fn list(db: &Db, ix: &Index, fam: Option<&str>, at: &Path, keep: &dyn Fn(&Mem) -> bool) -> String {
    let cache = ix.mem_cache();
    let mut mems: Vec<&Mem> = cache.mems.iter().filter(|m| keep(m)).collect();
    let when = |m: &Mem| m.modified.as_deref().and_then(memory::secs_of).unwrap_or(0.0);
    mems.sort_by(|a, b| when(b).total_cmp(&when(a)).then_with(|| a.id.cmp(&b.id)));
    let found: Vec<Value> = mems.iter().map(|m| json!([m.id, m.path])).collect();
    crate::usage::note(found.len() as i64, Value::Array(found));
    let repo = fam.filter(|f| *f != family::HOME).map(String::from).unwrap_or_else(|| at.to_string_lossy().into_owned());
    let mut out = format!("Memories of {repo} and of home ({}), newest first. Id: claude:memory/<folder>/<name>; call memory with \
                           id=<id> for the full text, or with a query to rank them.\n", mems.len());
    let mut folder = "";
    let mut shown = 0;
    for m in &mems {
        let mut line = String::new();
        if m.folder != folder {
            folder = &m.folder;
            line.push_str(&format!("\n## {folder}\n"));
        }
        let ty = m.mtype.map_or("unknown", Type::as_str);
        let stale = if m.stale_status { " (status may be stale)" } else { "" };
        line.push_str(&format!("- {} ({ty}, {}): {}{stale}\n", m.stem, date_of(m.modified.as_deref()), cut(&m.description, 150)));
        if out.len() + line.len() > LIST_CHARS {
            break;
        }
        out.push_str(&line);
        shown += 1;
    }
    if shown < mems.len() {
        out.push_str(&format!("\n… {} more, older; call memory with a topic to find them.\n", mems.len() - shown));
    }
    let open = memstore::open_states(db, fam, &at.to_string_lossy(), 2, &|st| work_key(ix, st));
    if !open.is_empty() {
        out.push_str("\nOpen work here (agent state; check the evidence with thoughts or recall):\n");
        for st in &open {
            let t = row_thought(ix, st);
            let card = t.as_deref().and_then(|t| ix.thought(t));
            let name = card.as_ref().and_then(|c| c["name"].as_str()).map(|n| format!("{n}: ")).unwrap_or_default();
            let newer = match &card {
                Some(c) => c["updated"].as_str().and_then(memory::secs_of),
                None => st.session.as_deref().and_then(|s| session_newest(ix, &format!("claude:{s}"))),
            };
            out.push_str(&format!("- {name}{}\n", state_text(st, newer)));
        }
    }
    out
}

/// The thought a state row belongs to as the index has it now: the thought it was recorded for while that thought
/// exists, else the thought its session was in at the row's time (thought ids change when thoughts join).
fn row_thought(ix: &Index, st: &State) -> Option<String> {
    if let Some(t) = st.thought.as_deref().filter(|t| ix.thought(t).is_some()) {
        return Some(t.to_string());
    }
    st.session.as_deref().and_then(|s| thought_at(ix, &format!("claude:{s}"), st.at))
}

/// The key of a row's piece of work, for `open_states`.
fn work_key(ix: &Index, st: &State) -> String {
    match (row_thought(ix, st), &st.thought, &st.session) {
        (Some(t), _, _) => format!("thought:{t}"),
        (None, Some(t), _) => format!("thought:{t}"),
        (None, None, Some(s)) => format!("session:{s}"),
        (None, None, None) => String::new(),
    }
}

/// The time of a session's newest exchange (index form of the id).
fn session_newest(ix: &Index, sid: &str) -> Option<f64> {
    ix.db.read(|c| c.query_row("SELECT MAX(ts) FROM exchanges WHERE session_id = ?", [sid], |r| r.get::<_, Option<String>>(0)))
        .ok().flatten().as_deref().and_then(memory::secs_of)
}

/// The memories that a `[[link]]` in a body names: the exact stem, then the `name:`, then the stem with `_` and
/// spaces as `-`, then the stem without a `feedback_`, `project_` or `reference_` start; in the memory's own
/// folder first.
fn resolve_link<'a>(target: &str, from_folder: &str, mems: &'a [Mem]) -> Option<&'a Mem> {
    let norm = |s: &str| s.trim().to_lowercase().replace(['_', ' '], "-");
    let bare = |s: &str| {
        let n = norm(s);
        ["feedback-", "project-", "reference-"].iter().find_map(|p| n.strip_prefix(p).map(String::from)).unwrap_or(n)
    };
    let t = target.trim().trim_end_matches(".md");
    let tests: [&dyn Fn(&Mem) -> bool; 4] = [
        &|m| m.stem == t,
        &|m| m.name == t,
        &|m| norm(&m.stem) == norm(t),
        &|m| bare(&m.stem) == bare(t),
    ];
    for test in tests {
        let mut hits: Vec<&Mem> = mems.iter().filter(|m| test(m)).collect();
        hits.sort_by_key(|m| (m.folder != from_folder, m.id.clone()));
        if let Some(m) = hits.first() {
            return Some(m);
        }
    }
    None
}

/// A session of evidence as the user knows it: its date and thought, or that its transcript is gone.
fn session_words(ix: &Index, sid: &str) -> String {
    let full = if sid.contains(':') { sid.to_string() } else { format!("claude:{sid}") };
    let indexed = ix.db.read(|c| c.query_row("SELECT 1 FROM sessions WHERE id = ?", [&full], |_| Ok(())).optional()).ok().flatten().is_some();
    if !indexed {
        return format!("{sid} (transcript gone)");
    }
    match ix.session_thought(&full).and_then(|t| ix.thought(&t).map(|v| (t, v))) {
        Some((t, v)) => format!("{sid}, thought \"{}\" ({t})", v["name"].as_str().unwrap_or("")),
        None => sid.to_string(),
    }
}

/// One memory in full (spec 10, `memory id=`). Logs that it was opened.
pub fn show(db: &Db, ix: &Index, arg: &str, history: bool, session: Option<&str>, conn: &str) -> Result<String, String> {
    let home = ix.config().home.clone();
    let id = memory_id_of(arg, &home).ok_or_else(|| format!("not a memory id or memory file: {arg}"))?;
    let id = crate::remember::resolve_id(db, &home, &id)?;
    let (folder, stem) = memory::split_id(&id).ok_or("not a memory id")?;
    let path = projects(&home).join(folder).join("memory").join(format!("{stem}.md"));
    let Ok(bytes) = std::fs::read(&path) else {
        return Ok(format!("{id}: {}\n{}", crate::remember::gone_message(db, &id), versions_text(db, &id, history)));
    };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let sha = memory::sha256_hex(&bytes);
    let m = memfile::parse(&text);
    let cache = ix.mem_cache();
    let mut out = format!("# {}\n\nid: {id}\npath: {}\nsha: {sha} (pass it as expect_sha to remember or forget)\n",
                          m.name.as_deref().unwrap_or(stem), tilde(&path, &home));
    out.push_str(&format!("type: {} · modified: {} · description: {}\n", m.mtype.map_or("unknown", Type::as_str),
                          m.modified.as_deref().unwrap_or("none"), m.description.as_deref().unwrap_or("")));
    if cache.get(&id).is_some_and(|x| x.stale_status) {
        out.push_str("status may be stale: the text has status words (TODO, draft PR, in progress, blocked) older than 14 days; \
                      check PRs and tickets with gh\n");
    }
    out.push_str(&format!("\n--- file ---\n{}\n--- end ---\n", text.trim_end()));

    type Ev = (String, String, String, Option<i64>, Option<String>);
    let ev: Vec<Ev> = db.read(|c| c.prepare("SELECT session_id, role, source, at, refs FROM memory_evidence WHERE memory_id = ? \
                                             ORDER BY at, role")?
        .query_map([&id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect()).unwrap_or_default();
    let mut refs = memory::refs_in(m.body(&text));
    out.push_str("\n## Evidence\n");
    if ev.is_empty() && m.origin.is_none() {
        out.push_str("- no session is known for this memory\n");
    }
    if let Some(o) = &m.origin && !ev.iter().any(|e| &e.0 == o && e.1 == "origin") {
        out.push_str(&format!("- origin: {}\n", session_words(ix, o)));
    }
    for (sid, role, source, at, r) in &ev {
        let when = at.map(day).unwrap_or_default();
        out.push_str(&format!("- {role} ({source}, {when}): {}\n", session_words(ix, sid)));
        if let Some(r) = r.as_deref().and_then(|r| serde_json::from_str::<memory::Refs>(r).ok()) {
            for (list, more) in [(&mut refs.prs, r.prs), (&mut refs.tickets, r.tickets), (&mut refs.files, r.files)] {
                for x in more {
                    if !list.contains(&x) {
                        list.push(x);
                    }
                }
            }
        }
    }
    for (what, list) in [("PRs", &refs.prs), ("tickets", &refs.tickets), ("files", &refs.files)] {
        if !list.is_empty() {
            out.push_str(&format!("- {what}: {}\n", list.join(", ")));
        }
    }
    let uses = memstore::use_summary(db, &id);
    if !uses.is_empty() {
        let u: Vec<String> = uses.iter().map(|(k, n, by)| format!("{k} {n} ({by} sessions)")).collect();
        out.push_str(&format!("\n## Uses\n{}\n", u.join(", ")));
    }
    out.push_str(&versions_text(db, &id, history));
    let links: Vec<String> = LINK.captures_iter(m.body(&text)).map(|c| c[1].to_string()).collect();
    if !links.is_empty() {
        out.push_str("\n## Links\n");
        let mut seen = HashSet::new();
        for l in links.iter().filter(|l| seen.insert(l.to_string())) {
            match resolve_link(l, folder, &cache.mems) {
                Some(t) => out.push_str(&format!("- [[{l}]] → {} ({})\n", t.id, cut(&t.description, 100))),
                None => out.push_str(&format!("- [[{l}]] → no memory\n")),
            }
        }
    }
    if let Some(o) = &m.origin
        && let Some(t) = ix.session_thought(&format!("claude:{o}"))
        && let Some((line, _)) = thought_state(db, ix, &t) {
        out.push_str(&format!("\n## Work state of the origin thought\n{line}\n"));
    }
    let _ = memstore::log_use(db, std::slice::from_ref(&id), "opened", "mcp", session, Some(conn));
    crate::usage::note(1, json!([[id, path]]));
    Ok(out)
}

fn versions_text(db: &Db, id: &str, history: bool) -> String {
    type V = (i64, String, Option<String>, Option<String>, Option<String>);
    let rows: Vec<V> = db.read(|c| c.prepare("SELECT at, op, session_id, reason, text FROM memory_versions WHERE memory_id = ? \
                                              ORDER BY at, id")?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect()).unwrap_or_default();
    if rows.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n## Versions (oldest first)\n");
    let last = rows.len();
    for (i, (at, op, sess, reason, text)) in rows.iter().enumerate() {
        let who = sess.as_deref().map(|s| format!(", session {s}")).unwrap_or_default();
        let why = reason.as_deref().filter(|r| !r.is_empty()).map(|r| format!(": {r}")).unwrap_or_default();
        out.push_str(&format!("- v{} {} {op}{who}{why}\n", i + 1, day(*at)));
        if history && i + 1 < last && let Some(t) = text {
            out.push_str(&format!("  ---\n  {}\n  ---\n", cut(t.trim(), HISTORY_CHARS).replace('\n', "\n  ")));
        }
    }
    if !history && last > 1 {
        out.push_str("(history=true shows the earlier texts)\n");
    }
    out
}

/// `record_state` (spec 10, with the user's decision of 2026-12-08): the agent adds the next step, a blocker, or
/// what the work waits on, to the state that evidence shows. Returns {thought, session, at, status}.
pub fn record_state_in(db: &Db, ix: &Index, a: &Map<String, Value>, c: &Caller) -> Result<Value, String> {
    let text = |k: &str| -> Result<Option<String>, String> {
        let v = one_line(&s(a, k));
        if v.chars().count() > STATE_TEXT {
            return Err(format!("{k} has {} characters; at most {STATE_TEXT}", v.chars().count()));
        }
        Ok((!v.is_empty()).then_some(v))
    };
    let (next, blocked, waiting) = (text("next")?, text("blocked")?, text("waiting_on")?);
    if blocked.is_some() && waiting.is_some() {
        return Err("give blocked (what stops the work) or waiting_on (who or what it waits for), not both".into());
    }
    let status = match s(a, "status") {
        x if x.is_empty() => if blocked.is_some() { "blocked" } else if waiting.is_some() { "waiting" } else { "active" }.to_string(),
        x => x.to_lowercase(),
    };
    if !STATUSES.contains(&status.as_str()) {
        return Err(format!("status is one of {}, not {status:?}", STATUSES.join(", ")));
    }
    if status == "blocked" && blocked.is_none() {
        return Err("status blocked needs blocked: what stops the work".into());
    }
    if next.is_none() && blocked.is_none() && waiting.is_none() && !matches!(status.as_str(), "done" | "dropped") {
        return Err("record_state adds what evidence cannot show: give next (the next step), blocked, or waiting_on".into());
    }
    let needle = [&next, &blocked, &waiting].into_iter().flatten().next().cloned().unwrap_or_default();
    let found = memstore::tool_caller(db, ix, c.session, c.conn, c.cwd, &needle);
    let session = found.as_ref().map(|f| f.0.clone());
    let thought_arg = s(a, "thought");
    let thought = if thought_arg.is_empty() {
        session.as_deref().and_then(|s| ix.session_thought(&format!("claude:{s}")))
    } else {
        let t = match index::thoughts::link(&thought_arg) {
            Some(Link::Thought(t)) => t,
            Some(Link::Session(sid)) => ix.session_thought(&sid).ok_or_else(|| format!("no thought holds session {sid}"))?,
            None => thought_arg.clone(),
        };
        if ix.thought(&t).is_none() {
            return Err(format!("no thought {t}: pass a thought id (th_...) from the thoughts tool"));
        }
        Some(t)
    };
    if session.is_none() && thought.is_none() {
        return Err("pond.wiki cannot tell which session or thought this state is for: pass thought (th_... from the thoughts tool) \
                    or session (your Claude session id)".into());
    }
    let cwd = (!c.cwd.is_empty()).then(|| c.cwd.to_string());
    let st = State {
        at: store::now() as i64, session: session.clone(), thought: thought.clone(), branch: cwd.as_deref().and_then(|p| family::branch(Path::new(p))),
        cwd, status: status.clone(), next, blocked: blocked.or(waiting),
    };
    memstore::add_state(db, &st).map_err(|e| format!("the state was not stored: {e}"))?;
    crate::usage::note_session(session.clone());
    Ok(json!({
        "thought": thought, "session": session, "at": chrono::DateTime::from_timestamp(st.at, 0).map(|d| d.to_rfc3339()),
        "status": status, "found_by": found.map(|f| f.1.as_str()), "shown_as": state_text(&st, None),
    }))
}

/// A state row as one line: `state (agent, 2026-12-08): waiting — next: … — waiting on: …`, with `(older than later
/// work on <date>)` when `newer` (the time of the thought's newest prompt) is after the row, and `(may be stale)`
/// when the row is older than STALE_DAYS.
pub fn state_text(st: &State, newer: Option<f64>) -> String {
    let mut line = format!("state (agent, {}): {}", day(st.at), st.status);
    if let Some(n) = &st.next {
        line.push_str(&format!(" — next: {n}"));
    }
    if let Some(b) = &st.blocked {
        line.push_str(&format!(" — {}: {b}", if st.status == "waiting" { "waiting on" } else { "blocked" }));
    }
    if let Some(t) = newer.filter(|t| *t > st.at as f64) {
        line.push_str(&format!(" (older than later work on {})", day(t as i64)));
    }
    if (store::now() - st.at as f64) / 86400.0 > memory::STALE_DAYS {
        line.push_str(" (may be stale)");
    }
    line
}

/// The thought that held session `sid` (index form) at time `at`: the thought of its part that started last at or
/// before `at`, else of its first part.
fn thought_at(ix: &Index, sid: &str, at: i64) -> Option<String> {
    let parts: Vec<(String, String)> = ix.db.read(|c| c.prepare("SELECT thought_id, COALESCE(started, '') FROM thought_parts \
                                                                 WHERE session_id = ? ORDER BY started, a")?
        .query_map([sid], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).unwrap_or_default();
    let before = parts.iter().rev().find(|(_, s)| memory::secs_of(s).is_some_and(|t| t <= at as f64 + 1.0));
    before.or(parts.first()).map(|p| p.0.clone())
}

/// The agent state of a thought: its newest row (recorded for the thought, or in one of its sessions while the
/// session was in this thought and not for another thought that exists), as a line and as JSON.
pub fn thought_state(db: &Db, ix: &Index, thought: &str) -> Option<(String, Value)> {
    let t = ix.thought(thought)?;
    let sessions: Vec<String> = t["parts"].as_array()?.iter().filter_map(|p| p["session"].as_str().map(String::from)).collect();
    let st = memstore::states_of(db, thought, &sessions, 20).into_iter().find(|st| row_thought(ix, st).as_deref() == Some(thought))?;
    let newer = t["updated"].as_str().and_then(memory::secs_of);
    Some(state_json(&st, newer))
}

fn state_json(st: &State, newer: Option<f64>) -> (String, Value) {
    let line = state_text(st, newer);
    let waiting = st.status == "waiting";
    let v = json!({
        "text": line, "status": st.status, "at": chrono::DateTime::from_timestamp(st.at, 0).map(|d| d.to_rfc3339()),
        "next": st.next, "blocked": if waiting { None } else { st.blocked.clone() }, "waiting_on": if waiting { st.blocked.clone() } else { None },
        "older_than_evidence": newer.is_some_and(|t| t > st.at as f64),
        "may_be_stale": (store::now() - st.at as f64) / 86400.0 > memory::STALE_DAYS,
    });
    (line, v)
}

/// The agent state of one session: its newest row.
fn session_state(db: &Db, ix: &Index, sid: &str) -> Option<String> {
    let st = memstore::states_of(db, "", &[sid.to_string()], 1).into_iter().next()?;
    Some(state_text(&st, session_newest(ix, sid)))
}

/// Add `agent_state` to each card of a `thoughts` answer, after the card's evidence.
pub fn add_states(db: &Db, ix: &Index, cards: &mut Value) {
    let Some(list) = cards.get_mut("thoughts").and_then(Value::as_array_mut) else { return };
    for card in list {
        if let Some(id) = card["id"].as_str().map(String::from)
            && let Some((_, v)) = thought_state(db, ix, &id) {
            card["agent_state"] = v;
        }
    }
}

/// `recall`, with memory ids shown by the `memory id=` view, and the agent state line after a thought's or a
/// session's evidence.
pub fn recall_in(db: &Db, ix: &Index, what: &str, c: &Caller) -> Result<String, String> {
    let home = ix.config().home.clone();
    if let Some(id) = memory_id_of(what, &home) {
        let session = memstore::tool_caller(db, ix, c.session, c.conn, c.cwd, what).map(|x| x.0);
        crate::usage::note_session(session.clone());
        return show(db, ix, &id, false, session.as_deref(), c.conn);
    }
    let text = ix.recall(what)?;
    let w = what.trim();
    let line = match index::thoughts::link(w) {
        Some(Link::Session(sid)) => session_state(db, ix, &sid),
        Some(Link::Thought(id)) => thought_state(db, ix, &id).map(|x| x.0),
        None if w.starts_with("th_") && !w.contains(char::is_whitespace) => thought_state(db, ix, w).map(|x| x.0),
        None if !w.contains(char::is_whitespace) && (w.starts_with("session:") || w.contains(':')) => {
            session_state(db, ix, w.strip_prefix("session:").unwrap_or(w))
        }
        None => ix.thoughts_list(w, 1)["thoughts"][0]["id"].as_str().and_then(|id| thought_state(db, ix, id)).map(|x| x.0),
    };
    Ok(match line {
        Some(l) => format!("{}\n\n## Agent state\n\n{l}\nThe agent wrote this; the parts above are the evidence. Check PRs and tickets \
                            with gh.\n", text.trim_end()),
        None => text,
    })
}

/// The memory ids among the ids of a `read` call, for its use log.
pub fn memory_ids(ids: &str, home: &Path) -> Vec<String> {
    ids.split_whitespace().filter_map(|i| memory_id_of(i, home)).collect()
}

fn daemon_db() -> Result<&'static Db, String> {
    memstore::db().ok_or_else(|| "the memory store (store.db) did not open".into())
}

fn caller_of<'a>(a: &'a Map<String, Value>, conn: &'a crate::mcp::Conn) -> Caller<'a> {
    Caller { cwd: &conn.cwd, conn: &conn.id, session: a.get("session").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) }
}

pub fn mcp_memory(e: &crate::engine::Engine, a: &Map<String, Value>, conn: &crate::mcp::Conn) -> Result<Value, String> {
    memory_in(daemon_db()?, &e.ix, a, &caller_of(a, conn)).map(Value::String)
}

pub fn mcp_record_state(e: &crate::engine::Engine, a: &Map<String, Value>, conn: &crate::mcp::Conn) -> Result<Value, String> {
    record_state_in(daemon_db()?, &e.ix, a, &caller_of(a, conn))
}

pub fn mcp_recall(e: &crate::engine::Engine, what: &str, a: &Map<String, Value>, conn: &crate::mcp::Conn) -> Result<Value, String> {
    match memstore::db() {
        Some(db) => recall_in(db, &e.ix, what, &caller_of(a, conn)).map(Value::String),
        None => e.ix.recall(what).map(Value::String),
    }
}

/// Log 'opened' for the memory ids of a `read` call, and name them in its usage row.
pub fn read_opened(e: &crate::engine::Engine, ids: &str, conn: &crate::mcp::Conn) {
    let home = e.ix.config().home.clone();
    let mem = memory_ids(ids, &home);
    if mem.is_empty() {
        return;
    }
    let Some(db) = memstore::db() else { return };
    let session = memstore::tool_caller(db, &e.ix, None, &conn.id, &conn.cwd, ids).map(|x| x.0);
    let _ = memstore::log_use(db, &mem, "opened", "mcp", session.as_deref(), Some(&conn.id));
    crate::usage::note(mem.len() as i64, Value::Array(mem.iter().map(|i| json!([i, null])).collect()));
    crate::usage::note_session(session);
}

#[cfg(test)]
mod tests;
