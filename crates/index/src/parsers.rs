//! Agent transcripts (Claude Code, Codex, Qwen Code, Claude Code memory files) read into sessions of turns.
//!
//! Transcripts are append-only JSONL: `parse_from` reads only the lines written after an earlier parse, and a last
//! line without its newline is left for the next read.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::Value;

use crate::tokens;

#[derive(Debug, Clone, Default)]
pub struct Session {
    pub id: String,
    pub source: String,
    pub path: String,
    pub project: String,
    pub title: String,
    pub started: String,
    pub updated: String,
    /// (role, text): role is user, assistant or memory.
    pub turns: Vec<(String, String)>,
    /// Parallel to `turns`. An entry is empty when the transcript line has no timestamp.
    pub turn_ts: Vec<String>,
    /// (index in `turns`, git branch of the working folder) of each turn whose transcript line names a branch.
    pub turn_branch: Vec<(usize, String)>,
    /// (index in `turns`, absolute path) of each tool call on a file. The index is that of the last turn before
    /// the call, because a reply that holds only tool calls adds no turn.
    pub turn_files: Vec<(usize, String)>,
    /// Absolute path -> what the session's tools did to it: READ, EDITED or DELETED (the highest seen). This is
    /// `session_files.edited`.
    pub touched: BTreeMap<String, u8>,
    /// The memory files of `touched` that a Bash command, not a file tool, read or changed.
    pub bash_touched: BTreeSet<String>,
    /// (path, transcript time) of each read of a Claude memory topic file, by a file tool or a Bash command, when the
    /// transcript line has a time.
    pub memory_reads: Vec<(String, String)>,
    /// `[full MCP tool name, input, result content]` of each MCP call that did not fail.
    pub mcp: Vec<Value>,
    /// Bytes of the transcript read so far: whole lines only.
    pub offset: u64,
    pub state: ParseState,
}

/// A parser's own state between two reads of one transcript.
#[derive(Debug, Clone, Default)]
pub struct ParseState {
    titles: BTreeMap<&'static str, String>,
    pub auto_title: Option<String>,
    mcp_uses: HashMap<String, (String, Value)>,
    pub tok: tokens::Usage,
}

pub fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The tag of a reminder that opens at `rest` ("<" already passed), when its opening tag is whole.
fn reminder_tag(rest: &str) -> Option<&str> {
    for fixed in ["system-reminder", "task-notification"] {
        if rest.starts_with(fixed) && rest[fixed.len()..].starts_with('>') {
            return Some(&rest[..fixed.len()]);
        }
    }
    for prefix in ["local-command-", "command-"] {
        if let Some(after) = rest.strip_prefix(prefix) {
            let n: usize = after.chars().take_while(|c| is_word(*c)).map(char::len_utf8).sum();
            if n > 0 && after[n..].starts_with('>') {
                return Some(&rest[..prefix.len() + n]);
            }
        }
    }
    None
}

/// The text without the reminders and notices that the harness puts into turns (`<system-reminder>…</…>`).
pub fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(off) = text[i..].find('<') {
        let at = i + off;
        if let Some(tag) = reminder_tag(&text[at + 1..]) {
            let body = at + 1 + tag.len() + 1;
            if let Some(end) = text[body..].find(&format!("</{tag}>")) {
                out.push_str(&text[i..at]);
                i = body + end + tag.len() + 3;
                continue;
            }
        }
        out.push_str(&text[i..at + 1]);
        i = at + 1;
    }
    out.push_str(&text[i..]);
    out.trim().to_string()
}

/// The JSON objects of a transcript from `s.offset` on; the offset moves past each whole line.
fn lines(path: &Path, s: &mut Session) -> std::io::Result<Vec<Value>> {
    let mut f = std::fs::File::open(path)?;
    if s.offset > 0 {
        f.seek(SeekFrom::Start(s.offset))?;
    }
    let mut r = BufReader::new(f);
    let mut out = Vec::new();
    let mut raw = Vec::new();
    loop {
        raw.clear();
        if r.read_until(b'\n', &mut raw)? == 0 || raw.last() != Some(&b'\n') {
            break;
        }
        s.offset += raw.len() as u64;
        if let Ok(d @ Value::Object(_)) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&raw)) {
            out.push(d);
        }
    }
    Ok(out)
}

/// Every JSON object of a file, also a last line without its newline.
fn all_lines(path: &Path) -> Vec<Value> {
    let mut buf = Vec::new();
    if std::fs::File::open(path).and_then(|mut f| f.read_to_end(&mut buf)).is_err() {
        return Vec::new();
    }
    String::from_utf8_lossy(&buf).lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok().filter(Value::is_object))
        .collect()
}

fn add(s: &mut Session, role: &str, text: &str, ts: &str) {
    let text = clean(text);
    if text.is_empty() {
        return;
    }
    s.turns.push((role.to_string(), text));
    s.turn_ts.push(ts.to_string());
    if s.started.is_empty() {
        s.started = ts.to_string();
    }
    if !ts.is_empty() {
        s.updated = ts.to_string();
    }
}

const EDIT_TOOLS: [&str; 7] = ["edit", "write", "multiedit", "notebookedit", "write_file", "replace", "apply_patch"];
const PATH_KEYS: [&str; 4] = ["file_path", "absolute_path", "notebook_path", "path"];

/// Values of `session_files.edited`. Readers that test `edited = 1` or `edited != 0` keep their meaning: a delete
/// (2) is a change too.
pub const READ: u8 = 0;
pub const EDITED: u8 = 1;
pub const DELETED: u8 = 2;

/// A Claude memory file named in a shell command: `~`, `$HOME`, `${HOME}` or `/Users/<name>`, then
/// `/.claude/projects/<folder>/memory/<file>.md`.
static MEMORY_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(~|\$HOME|\$\{HOME\}|/Users/[^/\s'"]+)(/\.claude/projects/[^/\s'"]+/memory/[^/\s'"*?\[]+\.md)"#).expect("regex")
});

/// The home folder of a transcript at `<home>/.claude/projects/<folder>/<file>`, else the user's.
fn home_of(transcript: &str) -> PathBuf {
    Path::new(transcript).ancestors().find(|a| a.file_name().is_some_and(|n| n == ".claude"))
        .and_then(Path::parent).map(Path::to_path_buf).unwrap_or_else(store::home)
}

/// The memory files a shell command reads or changes, with READ, EDITED or DELETED (spec 6.5). Each part of the
/// command between `&&`, `||`, `;`, `|` and line ends counts alone: a path right after `>` or `>>` is written;
/// else the part's command says: `rm` deletes; `tee` and `sed -i` write; `mv` writes its last path and deletes
/// the others; `cp` writes its last path and reads the others; `cat`, `head`, `tail`, `less`, `more`, `grep`, `rg`
/// and `sed` read. A path that another command names is not counted.
pub fn bash_memory_paths(command: &str, home: &Path) -> Vec<(String, u8)> {
    let mut out: Vec<(String, u8)> = Vec::new();
    for part in command.split(['\n', ';', '|', '&']) {
        let words: Vec<&str> = part.split_whitespace().skip_while(|w| w.contains('=') || *w == "sudo" || *w == "command").collect();
        let cmd = words.first().map(|w| w.rsplit('/').next().unwrap_or(w)).unwrap_or("");
        for m in MEMORY_PATH.captures_iter(part) {
            let whole = m.get(0).expect("match");
            let before = part[..whole.start()].trim_end().trim_end_matches(['"', '\'']).trim_end();
            let last = part[whole.end()..].trim_start_matches(['"', '\'']).trim().is_empty();
            let what = if before.ends_with('>') {
                Some(EDITED)
            } else {
                match cmd {
                    "rm" | "unlink" => Some(DELETED),
                    "tee" => Some(EDITED),
                    "sed" if words.iter().any(|w| w.starts_with("-i") || *w == "--in-place") => Some(EDITED),
                    "mv" => Some(if last { EDITED } else { DELETED }),
                    "cp" => Some(if last { EDITED } else { READ }),
                    "cat" | "head" | "tail" | "less" | "more" | "grep" | "rg" | "sed" => Some(READ),
                    _ => None,
                }
            };
            let Some(what) = what else { continue };
            let root = match &m[1] {
                r if r.starts_with("/Users/") => PathBuf::from(r),
                _ => home.to_path_buf(),
            };
            let path = format!("{}{}", root.to_string_lossy().trim_end_matches('/'), &m[2]);
            match out.iter_mut().find(|(p, _)| *p == path) {
                Some(e) => e.1 = e.1.max(what),
                None => out.push((path, what)),
            }
        }
    }
    out
}

fn note_memory_read(s: &mut Session, path: &str, ts: &str) {
    let at = (path.to_string(), ts.to_string());
    if !ts.is_empty() && path.contains("/.claude/projects/") && crate::memory::is_topic_file(Path::new(path))
        && !s.memory_reads.contains(&at) {
        s.memory_reads.push(at);
    }
}

fn note_tool(s: &mut Session, name: &str, args: Option<&Value>, ts: &str) {
    let Some(args) = args.filter(|a| a.is_object()) else { return };
    let lower = name.to_lowercase();
    if lower == "bash" {
        let cmd = args.get("command").and_then(Value::as_str).unwrap_or("");
        if cmd.contains("/.claude/projects/") {
            for (p, what) in bash_memory_paths(cmd, &home_of(&s.path)) {
                if what == READ {
                    note_memory_read(s, &p, ts);
                }
                let e = s.touched.entry(p.clone()).or_insert(READ);
                *e = (*e).max(what);
                s.bash_touched.insert(p);
            }
        }
        return;
    }
    let edited = if EDIT_TOOLS.contains(&lower.as_str()) { EDITED } else { READ };
    for k in PATH_KEYS {
        if let Some(v) = args.get(k).and_then(Value::as_str).filter(|v| v.starts_with('/')) {
            if edited == READ {
                note_memory_read(s, v, ts);
            }
            let e = s.touched.entry(v.to_string()).or_insert(READ);
            *e = (*e).max(edited);
            let at = (s.turns.len().saturating_sub(1), v.to_string());
            if s.turn_files.last() != Some(&at) {
                s.turn_files.push(at);
            }
        }
    }
}

/// The names Claude Code gives a session, first wins: an agent's name, the name from /rename, the ai-title.
const TITLE_KEYS: [(&str, &str); 3] = [("agent-name", "agentName"), ("custom-title", "customTitle"), ("ai-title", "aiTitle")];

/// The title after transcript line `d`. The last line of each kind wins, and an empty one clears that name. With
/// no name left, the title from the first prompt comes back.
fn title_line(d: &Value, state: &mut ParseState, title: &str) -> String {
    let t = str_of(d, "type");
    let Some((_, key)) = TITLE_KEYS.iter().find(|(k, _)| *k == t) else { return title.to_string() };
    let name = [d.get(*key), d.get("title")].into_iter().flatten().find(|v| truthy(Some(v)))
        .and_then(Value::as_str).unwrap_or("");
    state.titles.insert(key, name.to_string());
    TITLE_KEYS.iter().filter_map(|(_, k)| state.titles.get(k).filter(|v| !v.is_empty()).cloned()).next()
        .unwrap_or_else(|| state.auto_title.clone().unwrap_or_default())
}

fn new_session(source: &str, path: &Path) -> Session {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    Session { id: format!("{source}:{stem}"), source: source.into(), path: path.to_string_lossy().into(), ..Default::default() }
}

fn parse_claude(path: &Path, mut s: Session) -> std::io::Result<Session> {
    for d in lines(path, &mut s)? {
        tokens::claude_line(&d, &mut s.state.tok);
        s.title = title_line(&d, &mut s.state, &s.title);
        let t = str_of(&d, "type");
        if !(t == "user" || t == "assistant") || truthy(d.get("isMeta")) || truthy(d.get("isSidechain")) {
            continue;
        }
        if s.project.is_empty() {
            s.project = str_of(&d, "cwd").to_string();
        }
        let content = d.get("message").and_then(|m| m.get("content"));
        let text = match content {
            Some(Value::Array(blocks)) => {
                for b in blocks {
                    match str_of(b, "type") {
                        "tool_use" => {
                            let name = str_of(b, "name").to_string();
                            note_tool(&mut s, &name, b.get("input"), str_of(&d, "timestamp"));
                            if name.starts_with("mcp__") {
                                let input = b.get("input").filter(|v| truthy(Some(v))).cloned()
                                    .unwrap_or_else(|| Value::Object(Default::default()));
                                s.state.mcp_uses.insert(str_of(b, "id").to_string(), (name, input));
                            }
                        }
                        "tool_result" if !truthy(b.get("is_error")) => {
                            if let Some((name, input)) = s.state.mcp_uses.get(str_of(b, "tool_use_id")) {
                                let c = b.get("content").cloned().unwrap_or(Value::Null);
                                s.mcp.push(Value::Array(vec![Value::String(name.clone()), input.clone(), c]));
                            }
                        }
                        _ => {}
                    }
                }
                Some(blocks.iter().filter(|b| str_of(b, "type") == "text").map(|b| str_of(b, "text")).collect::<Vec<_>>().join("\n"))
            }
            Some(Value::String(c)) => Some(c.clone()),
            _ => None,
        };
        if let Some(text) = text {
            let ts = str_of(&d, "timestamp").to_string();
            let before = s.turns.len();
            add(&mut s, t, &text, &ts);
            let branch = str_of(&d, "gitBranch");
            if s.turns.len() > before && !branch.is_empty() {
                s.turn_branch.push((before, branch.to_string()));
            }
        }
    }
    tokens::subagents(path, &mut s.state.tok);
    Ok(s)
}

fn parse_qwen(path: &Path, mut s: Session) -> std::io::Result<Session> {
    for d in lines(path, &mut s)? {
        tokens::qwen_line(&d, &mut s.state.tok);
        let t = str_of(&d, "type");
        let sub = str_of(&d, "subtype");
        if !(t == "user" || t == "assistant") || sub == "notification" || sub == "cron" {
            continue;
        }
        if s.project.is_empty() {
            s.project = str_of(&d, "cwd").to_string();
        }
        let empty = Vec::new();
        let parts = d.get("message").and_then(|m| m.get("parts")).and_then(Value::as_array).unwrap_or(&empty);
        for p in parts {
            if let Some(fc) = p.get("functionCall").filter(|v| truthy(Some(v))) {
                note_tool(&mut s, str_of(fc, "name"), fc.get("args"), str_of(&d, "timestamp"));
            }
        }
        let text = parts.iter().filter(|p| p.is_object() && !truthy(p.get("thought")))
            .map(|p| str_of(p, "text")).collect::<Vec<_>>().join("\n");
        let ts = str_of(&d, "timestamp").to_string();
        add(&mut s, t, &text, &ts);
    }
    Ok(s)
}

fn parse_codex(path: &Path, mut s: Session) -> std::io::Result<Session> {
    for d in lines(path, &mut s)? {
        tokens::codex_line(&d, &mut s.state.tok);
        let null = Value::Null;
        let p = d.get("payload").filter(|v| truthy(Some(v))).unwrap_or(&null);
        if str_of(&d, "type") == "session_meta" {
            if let Some(cwd) = p.get("cwd") {
                s.project = cwd.as_str().unwrap_or("").to_string();
            }
        }
        let role = str_of(p, "role");
        if str_of(p, "type") != "message" || !(role == "user" || role == "assistant") {
            continue;
        }
        let empty = Vec::new();
        let text = p.get("content").and_then(Value::as_array).unwrap_or(&empty).iter()
            .filter(|b| b.is_object()).map(|b| str_of(b, "text")).collect::<Vec<_>>().join("\n");
        let (role, ts) = (role.to_string(), str_of(&d, "timestamp").to_string());
        add(&mut s, &role, &text, &ts);
    }
    Ok(s)
}

static PROJECTS: Mutex<Option<HashMap<PathBuf, String>>> = Mutex::new(None);

/// The working folder of a Claude Code project folder, from the cwd in its newest transcripts, else from its name.
pub fn project_of(folder: &Path) -> String {
    if let Some(p) = PROJECTS.lock().ok().and_then(|g| g.as_ref().and_then(|m| m.get(folder).cloned())) {
        return p;
    }
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(folder).into_iter().flatten().flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let mut cwd = String::new();
    'files: for (_, f) in files.iter().take(3) {
        for d in all_lines(f) {
            cwd = str_of(&d, "cwd").to_string();
            if !cwd.is_empty() {
                break 'files;
            }
        }
    }
    if cwd.is_empty() {
        cwd = decode(&folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    }
    if let Ok(mut g) = PROJECTS.lock() {
        g.get_or_insert_with(HashMap::new).insert(folder.to_path_buf(), cwd.clone());
    }
    cwd
}

/// A project folder name back to a path that exists, each "-" read as "/", "-" or "." (longest folder first);
/// "" when no folder on disk fits.
pub fn decode(name: &str) -> String {
    let parts: Vec<&str> = name.trim_start_matches('-').split('-').collect();
    let mut cur = PathBuf::from("/");
    let mut i = 0;
    while i < parts.len() {
        let mut found = None;
        for j in (i + 1..=parts.len()).rev() {
            let dash = parts[i..j].join("-");
            let dot = parts[i..j].join(".");
            let mut hit = [dash.clone(), dot].into_iter().map(|n| cur.join(n)).find(|p| p.is_dir());
            if hit.is_none() && parts[i].is_empty() && j > i + 1 {
                let h = cur.join(format!(".{}", parts[i + 1..j].join("-")));
                hit = h.is_dir().then_some(h);
            }
            if let Some(h) = hit {
                found = Some((h, j));
                break;
            }
        }
        match found {
            Some((h, j)) => {
                cur = h;
                i = j;
            }
            None => return String::new(),
        }
    }
    cur.to_string_lossy().into_owned()
}

/// Python's `datetime.isoformat()` of a UTC time.
pub fn iso_utc(secs: f64) -> String {
    let whole = secs.floor() as i64;
    let micros = ((secs - whole as f64) * 1e6).round() as u32;
    let (whole, micros) = if micros >= 1_000_000 { (whole + 1, 0) } else { (whole, micros) };
    let t = chrono::DateTime::from_timestamp(whole, 0).unwrap_or_default();
    let base = t.format("%Y-%m-%dT%H:%M:%S").to_string();
    if micros > 0 { format!("{base}.{micros:06}+00:00") } else { format!("{base}+00:00") }
}

fn mtime(path: &Path) -> f64 {
    path.metadata().and_then(|m| m.modified()).ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// One Claude Code memory file (a fact, decision or preference that outlives its session) as a one-turn session.
pub fn parse_memory(path: &Path) -> std::io::Result<Session> {
    let text = String::from_utf8_lossy(&std::fs::read(path)?).into_owned();
    let m = crate::memfile::parse(&text);
    let body = m.body(&text);
    let ts = m.modified.clone().unwrap_or_else(|| iso_utc(mtime(path)));
    let folder = path.parent().and_then(Path::parent).unwrap_or(Path::new("/"));
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let fname = folder.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let label = m.description.clone().or(m.name.clone()).unwrap_or_else(|| stem.clone());
    let title: String = format!("Memory: {label}").chars().take(120).collect();
    let name = m.name.clone().unwrap_or_else(|| stem.clone());
    let desc = m.description.clone().unwrap_or_default();
    Ok(Session {
        id: format!("claude:memory/{fname}/{stem}"),
        source: "claude".into(),
        path: path.to_string_lossy().into(),
        project: project_of(folder),
        title,
        started: ts.clone(),
        updated: ts,
        turns: vec![("memory".into(), format!("{name}: {desc}\n\n{}", body.trim()))],
        turn_ts: vec![String::new()],
        ..Default::default()
    })
}

/// A transcript as a Session.
pub fn parse(source: &str, path: &Path) -> std::io::Result<Session> {
    parse_from(source, path, None)
}

/// A transcript as a Session. With `resume` (this path's Session from an earlier parse), only the lines written
/// after it are read. A transcript shorter than what `resume` read was written again, and is read whole.
pub fn parse_from(source: &str, path: &Path, resume: Option<Session>) -> std::io::Result<Session> {
    let mut s = if path.extension().is_some_and(|x| x == "md") {
        parse_memory(path)?
    } else {
        let size = path.metadata()?.len();
        let base = resume.filter(|r| r.path == path.to_string_lossy() && size >= r.offset)
            .unwrap_or_else(|| new_session(source, path));
        match source {
            "claude" => parse_claude(path, base)?,
            "qwen" => parse_qwen(path, base)?,
            "codex" => parse_codex(path, base)?,
            _ => return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("unknown agent {source}"))),
        }
    };
    if s.title.is_empty() || s.state.auto_title.as_deref() == Some(s.title.as_str()) {
        let first = s.turns.iter().find(|(r, _)| r == "user").map(|(_, t)| t.as_str()).unwrap_or("");
        let joined = first.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut title: String = joined.chars().take(80).collect();
        if title.is_empty() {
            title = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        }
        s.state.auto_title = Some(title.clone());
        s.title = title;
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_reminders() {
        assert_eq!(clean("a <system-reminder>x\ny</system-reminder> b"), "a  b");
        assert_eq!(clean("<command-name>/x</command-name>hi"), "hi");
        assert_eq!(clean("<command-name>open"), "<command-name>open");
    }

    #[test]
    fn reads_a_claude_transcript_and_resumes() {
        let dir = std::env::temp_dir().join(format!("parsers-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("abc.jsonl");
        let l1 = r#"{"type":"user","cwd":"/work/app","timestamp":"2026-01-01T00:00:00Z","message":{"content":"Fix the   login bug"}}"#;
        let l2 = r#"{"type":"assistant","timestamp":"2026-01-01T00:01:00Z","message":{"id":"m1","model":"claude-opus-5","usage":{"input_tokens":10,"output_tokens":5},"content":[{"type":"text","text":"Done"},{"type":"tool_use","name":"Edit","input":{"file_path":"/work/app/a.py"}}]}}"#;
        std::fs::write(&p, format!("{l1}\n{l2}\n{{\"type\":\"ai-title\"")).unwrap();
        let s = parse("claude", &p).unwrap();
        assert_eq!(s.id, "claude:abc");
        assert_eq!(s.title, "Fix the login bug");
        assert_eq!(s.project, "/work/app");
        assert_eq!(s.turns.len(), 2);
        assert_eq!(s.touched.get("/work/app/a.py"), Some(&EDITED));
        assert_eq!(tokens::rows(&s.state.tok).len(), 1);
        std::fs::write(&p, format!("{l1}\n{l2}\n{{\"type\":\"ai-title\",\"aiTitle\":\"Login fix\"}}\n")).unwrap();
        let s = parse_from("claude", &p, Some(s)).unwrap();
        assert_eq!(s.title, "Login fix");
        assert_eq!(s.turns.len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bash_commands_on_memory_files() {
        let home = Path::new("/Users/me");
        let p = |f: &str| format!("/Users/me/.claude/projects/-Users-me-app/memory/{f}.md");
        let other = "/Users/other/.claude/projects/-x/memory/y.md";
        let table: Vec<(&str, Vec<(String, u8)>)> = vec![
            ("echo '- more' >> ~/.claude/projects/-Users-me-app/memory/a.md", vec![(p("a"), EDITED)]),
            ("printf x > \"$HOME/.claude/projects/-Users-me-app/memory/a.md\"", vec![(p("a"), EDITED)]),
            ("echo x | tee -a ${HOME}/.claude/projects/-Users-me-app/memory/a.md >/dev/null", vec![(p("a"), EDITED)]),
            ("sed -i '' 's/old/new/' ~/.claude/projects/-Users-me-app/memory/a.md", vec![(p("a"), EDITED)]),
            ("sed -n '1,20p' ~/.claude/projects/-Users-me-app/memory/a.md", vec![(p("a"), READ)]),
            ("mv ~/.claude/projects/-Users-me-app/memory/a.md ~/.claude/projects/-Users-me-app/memory/b.md",
             vec![(p("a"), DELETED), (p("b"), EDITED)]),
            ("cp /tmp/draft.md ~/.claude/projects/-Users-me-app/memory/b.md", vec![(p("b"), EDITED)]),
            ("cp ~/.claude/projects/-Users-me-app/memory/a.md /tmp/x.md", vec![(p("a"), READ)]),
            ("rm -f ~/.claude/projects/-Users-me-app/memory/a.md", vec![(p("a"), DELETED)]),
            ("cat ~/.claude/projects/-Users-me-app/memory/a.md && head -5 $HOME/.claude/projects/-Users-me-app/memory/b.md",
             vec![(p("a"), READ), (p("b"), READ)]),
            ("grep -n hive /Users/other/.claude/projects/-x/memory/y.md", vec![(other.to_string(), READ)]),
            ("cat ~/.claude/projects/-Users-me-app/memory/a.md; rm ~/.claude/projects/-Users-me-app/memory/a.md", vec![(p("a"), DELETED)]),
            ("cat > ~/.claude/projects/-Users-me-app/memory/c.md <<'EOF'\nbody\nEOF", vec![(p("c"), EDITED)]),
            // memory/ folders outside ~/.claude/projects are not Claude memory
            ("cat ~/notes/memory/a.md /work/app/memory/b.md", vec![]),
            // ls neither reads nor changes the text
            ("ls ~/.claude/projects/-Users-me-app/memory/a.md", vec![]),
            // a glob names no one file
            ("cat ~/.claude/projects/-Users-me-app/memory/*.md", vec![]),
        ];
        for (cmd, want) in table {
            assert_eq!(bash_memory_paths(cmd, home), want, "{cmd}");
        }
    }

    #[test]
    fn a_transcript_records_bash_reads_and_deletes_of_memory_files() {
        let home = std::env::temp_dir().join(format!("parsers-bash-{}", std::process::id()));
        let dir = home.join(".claude/projects/-w-app");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("s1.jsonl");
        let mem = |f: &str| home.join(format!(".claude/projects/-w-app/memory/{f}.md")).to_string_lossy().into_owned();
        let tool = |name: &str, input: Value| serde_json::json!({"type": "assistant", "timestamp": "2026-12-08T00:01:00Z",
            "message": {"content": [{"type": "tool_use", "name": name, "input": input}]}}).to_string();
        let lines = [
            r#"{"type":"user","cwd":"/w/app","timestamp":"2026-12-08T00:00:00Z","message":{"content":"tidy the memories"}}"#.to_string(),
            tool("Bash", serde_json::json!({"command": "cat ~/.claude/projects/-w-app/memory/keep.md"})),
            tool("Bash", serde_json::json!({"command": "rm ~/.claude/projects/-w-app/memory/old.md"})),
            tool("Read", serde_json::json!({"file_path": mem("read")})),
            tool("Edit", serde_json::json!({"file_path": mem("keep")})),
        ];
        std::fs::write(&p, lines.join("\n") + "\n").unwrap();
        let s = parse("claude", &p).unwrap();
        assert_eq!(s.touched.get(&mem("keep")), Some(&EDITED), "the Edit raises the Bash read");
        assert_eq!(s.touched.get(&mem("old")), Some(&DELETED));
        assert_eq!(s.touched.get(&mem("read")), Some(&READ));
        assert!(s.bash_touched.contains(&mem("old")) && !s.bash_touched.contains(&mem("read")));
        // each read with its own line's time; edits and deletes are not reads
        let at = "2026-12-08T00:01:00Z".to_string();
        assert_eq!(s.memory_reads, vec![(mem("keep"), at.clone()), (mem("read"), at)]);
        let _ = std::fs::remove_dir_all(home);
    }

    /// The memory reader before memfile.rs (2026-12-08), kept to show that the new reader gives the same chunk
    /// text, title and time, so that no memory is embedded again. Returns (chunk text, title, modified or "").
    fn old_memory_text(path: &Path) -> (String, String, String) {
        let text = String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned();
        let mut meta: HashMap<&str, String> = HashMap::new();
        let mut body = text.as_str();
        if let Some(rest) = text.strip_prefix("---\n")
            && let Some((head, after)) = rest.split_once("\n---\n") {
            body = after;
            for ln in head.lines() {
                let ln = ln.trim();
                let (k, v) = ln.split_once(':').unwrap_or((ln, ""));
                let v = v.trim();
                if ["name", "description", "modified"].contains(&k) && !v.is_empty() {
                    let v = v.trim_matches(|c| c == '"' || c == '\'');
                    meta.insert(if k == "name" { "name" } else if k == "description" { "description" } else { "modified" }, v.to_string());
                }
            }
        }
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let label = meta.get("description").or(meta.get("name")).cloned().unwrap_or_else(|| stem.clone());
        let title: String = format!("Memory: {label}").chars().take(120).collect();
        let name = meta.get("name").cloned().unwrap_or_else(|| stem.clone());
        let desc = meta.get("description").cloned().unwrap_or_default();
        let ts = meta.get("modified").cloned().unwrap_or_default();
        (format!("{name}: {desc}\n\n{}", body.trim()), title, ts)
    }

    #[test]
    fn memory_chunk_text_is_unchanged() {
        let dir = std::env::temp_dir().join(format!("memowees-memtext-{}", std::process::id()));
        let mem = dir.join("-work-app/memory");
        std::fs::create_dir_all(&mem).unwrap();
        let files = [
            ("a", "---\nname: a\ndescription: \"plain\"\nmetadata:\n  type: user\n  modified: 2026-01-01T00:00:00.000Z\n---\n\nBody.\n"),
            ("b", "---\nname: b\ndescription: bare words\ntype: feedback\n---\nBody\n"),
            ("c", "no frontmatter\n"),
            ("d", "---\nname: d\n---\n"),
        ];
        for (stem, text) in files {
            let p = mem.join(format!("{stem}.md"));
            std::fs::write(&p, text).unwrap();
            let s = parse_memory(&p).unwrap();
            let (chunk, title, ts) = old_memory_text(&p);
            assert_eq!((&s.turns[0].1, &s.title), (&chunk, &title), "{stem}");
            if !ts.is_empty() {
                assert_eq!(s.updated, ts);
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Golden run on a copy of real memory files (local only, skipped without the variable):
    /// MEMOWEES_MEMORY_GOLDEN=<home> reads <home>/.claude/projects/*/memory/*.md. Every file must parse with a
    /// name, a description and a type, and give the chunk text, title and time of the old reader. A file that the
    /// old reader read wrongly (a JSON escape in a double-quoted description, kept raw) must differ only there; it is
    /// listed.
    #[test]
    fn memory_golden_corpus() {
        let Ok(home) = std::env::var("MEMOWEES_MEMORY_GOLDEN") else { return };
        let mut paths: Vec<PathBuf> = Vec::new();
        for f in std::fs::read_dir(Path::new(&home).join(".claude/projects")).unwrap().flatten() {
            for e in std::fs::read_dir(f.path().join("memory")).into_iter().flatten().flatten() {
                let p = e.path();
                let n = p.file_name().unwrap().to_string_lossy().into_owned();
                if n.ends_with(".md") && n != "MEMORY.md" && !n.starts_with('.') {
                    paths.push(p);
                }
            }
        }
        paths.sort();
        let (mut same, mut fixed, mut bad) = (0, Vec::new(), Vec::new());
        let mut shapes: BTreeMap<String, usize> = BTreeMap::new();
        for p in &paths {
            let text = std::fs::read_to_string(p).unwrap();
            let m = crate::memfile::parse(&text);
            *shapes.entry(format!("{:?}", m.layout)).or_default() += 1;
            if m.name.as_deref().unwrap_or("").is_empty() || m.description.as_deref().unwrap_or("").is_empty() || m.mtype.is_none() {
                bad.push(format!("missing field: {}", p.display()));
            }
            let s = parse_memory(p).unwrap();
            let (chunk, title, ts) = old_memory_text(p);
            if (s.turns[0].1.as_str(), s.title.as_str()) == (chunk.as_str(), title.as_str()) && (ts.is_empty() || s.updated == ts) {
                same += 1;
                continue;
            }
            // the old reader kept JSON escapes raw and cut quote marks off both ends of a value: such a file may
            // differ, but only in its description, and the title must follow the new description
            let name = m.name.clone().unwrap();
            let desc = m.description.clone().unwrap_or_default();
            let old_desc = chunk.strip_prefix(&format!("{name}: ")).and_then(|r| r.split_once("\n\n")).map(|(d, _)| d);
            let body_same = chunk.split_once("\n\n").map(|(_, b)| b) == s.turns[0].1.split_once("\n\n").map(|(_, b)| b);
            let title_ok = s.title == format!("Memory: {desc}").chars().take(120).collect::<String>();
            match old_desc {
                Some(od) if body_same && title_ok && (ts.is_empty() || s.updated == ts) => fixed.push(format!("{}\n    old {od:?}\n    new {desc:?}", p.display())),
                _ => bad.push(format!("differs: {}\n  old {chunk:?}\n  new {:?}\n  old title {title:?}\n  new title {:?}", p.display(), s.turns[0].1, s.title)),
            }
        }
        eprintln!("golden: {} files, {same} identical, {} differ only in the description, layouts {shapes:?}", paths.len(), fixed.len());
        for f in &fixed {
            eprintln!("  {f}");
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }
}
