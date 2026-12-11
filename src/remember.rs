//! The write path of Claude Code's memory files: `remember` makes or updates a file, `forget` moves one to the
//! trash, `restore` writes a stored version back. Every write goes through the daemon and holds the folder's lock,
//! so two writers of one folder never interleave, and MEMORY.md's pointer lines change under the same lock.
//!
//! Before a write, the file on disk is compared with the last version in store.db: an edit that the store has not
//! seen yet is stored first, so no text is ever lost (spec I2). A write goes to a dot-named temp file in the same
//! folder, is synced, then renamed over the target (a new file is linked, so it never replaces a file that appeared
//! meanwhile). A crash at any point leaves the old or the new bytes; the start-up pass of memstore stores what the
//! crash did not.
//!
//! Before the first write ever, every memory folder is copied into one tar file under the data folder.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use index::memfile::{self, Fields, Type};
use index::{Index, family, memory};
use regex::Regex;
use serde_json::{Map, Value, json};
use store::Db;
use store::rusqlite::{self, OptionalExtension, params};

use crate::memstore;

/// The longest body `remember` takes. The corpus p90 was 6,070 bytes on 2026-12-08.
pub const BODY_MAX: usize = 12000;
const NAME_MAX: usize = 64;
const DESC_MAX: usize = 200;
/// MEMORY.md lines and hook cards show this much of a description.
const DESC_SHOWN: usize = 150;
const STEM_MAX: usize = 60;
const LOCK_WAIT: Duration = Duration::from_secs(2);
/// A temp file of a write older than this is left from a crash.
pub const ORPHAN_AGE: Duration = Duration::from_secs(3600);
/// Claude Code loads this many lines of MEMORY.md when auto memory is on (from its docs; not measured).
const INDEX_LINES: usize = 200;
/// A session's edits this recent show which repo it works in.
const WORK_SECONDS: f64 = 2.0 * 3600.0;

static RELATIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(today|yesterday|tomorrow|this week|last week|currently)\b").expect("regex"));
static DATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b\d{4}-\d{2}-\d{2}\b").expect("regex"));
static WHY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^\W*why\b").expect("regex"));

/// The stores a write uses: store.db, the index, and the data folder (trash and backup).
pub struct Where<'a> {
    pub db: &'a Db,
    pub ix: &'a Index,
    pub data: PathBuf,
}

/// The arguments of `remember` (spec 5.1), and the connection's working folder.
#[derive(Debug, Clone, Default)]
pub struct Ask {
    pub name: String,
    pub description: String,
    pub mtype: String,
    pub body: String,
    pub id: Option<String>,
    pub expect_sha: Option<String>,
    pub force_new: bool,
    pub scope: Option<String>,
    pub project: Option<String>,
    pub section: Option<String>,
    pub session: Option<String>,
    pub cwd: String,
    pub conn: String,
}

fn opt(a: &Map<String, Value>, k: &str) -> Option<String> {
    a.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(String::from)
}

impl Ask {
    pub fn from_args(a: &Map<String, Value>, cwd: &str, conn: &str) -> Ask {
        let s = |k: &str| a.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        Ask {
            name: s("name"), description: s("description"), mtype: s("type"), body: s("body"),
            id: opt(a, "id"), expect_sha: opt(a, "expect_sha"), force_new: a.get("force_new").and_then(Value::as_bool).unwrap_or(false),
            scope: opt(a, "scope"), project: opt(a, "project"), section: opt(a, "section"), session: opt(a, "session"),
            cwd: cwd.to_string(), conn: conn.to_string(),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The lock, or "busy" after `wait`. A lock that a panicking writer left poisoned is taken: the files are the
/// truth, and the next writer checks them against the store.
fn lock_for(m: &Mutex<()>, wait: Duration) -> Result<MutexGuard<'_, ()>, String> {
    let end = Instant::now() + wait;
    loop {
        match m.try_lock() {
            Ok(g) => return Ok(g),
            Err(TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() >= end => {
                return Err("busy: another write to this memory folder runs; retry".into());
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

#[cfg(test)]
thread_local! {
    static FAULT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// Crash tests panic at the named point.
#[cfg(test)]
fn fault(at: &str) {
    if FAULT.with(|f| f.get()) == Some(at) {
        panic!("fault injected at {at}");
    }
}

#[cfg(not(test))]
#[inline]
fn fault(_at: &str) {}

#[cfg(test)]
type Writer = Box<dyn Fn(&Path)>;

#[cfg(test)]
thread_local! {
    static BEFORE_CHECK: std::cell::RefCell<Option<Writer>> = const { std::cell::RefCell::new(None) };
}

/// Race tests write the file here, as an outside writer between pond.wiki's read and its check before the rename.
#[cfg(test)]
fn before_check(p: &Path) {
    BEFORE_CHECK.with(|b| {
        if let Some(f) = b.borrow().as_ref() {
            f(p)
        }
    });
}

#[cfg(not(test))]
#[inline]
fn before_check(_p: &Path) {}

fn now() -> i64 {
    store::now() as i64
}

fn projects(home: &Path) -> PathBuf {
    home.join(".claude/projects")
}

fn file_path(home: &Path, folder: &str, stem: &str) -> PathBuf {
    projects(home).join(folder).join("memory").join(format!("{stem}.md"))
}

/// A folder or stem name that cannot leave its parent.
fn plain_name(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\', '\0']) && !s.starts_with('.')
}

/// The stem of a new file: `name` in `[a-z0-9-]`, at most STEM_MAX chars.
pub fn stem_of(name: &str) -> Result<String, String> {
    let mut s = String::new();
    for c in name.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c);
        } else if !s.ends_with('-') {
            s.push('-');
        }
    }
    let s: String = s.trim_matches('-').chars().take(STEM_MAX).collect();
    let s = s.trim_end_matches('-').to_string();
    if s.is_empty() { Err("the name needs at least one ASCII letter or digit".into()) } else { Ok(s) }
}

/// Fsync a folder, so that a rename in it is on disk. Some file systems refuse; the rename stands anyway.
fn sync_dir(dir: &Path) {
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
}

/// Write `bytes` to `target` through a synced dot-named temp file in `dir`. `create`: link it into place, which
/// fails when `target` exists; else rename over `target`, keeping its permissions. A `target` that is a symlink
/// (into a dotfiles repo, say) is written where it points, through a temp file in that folder, and stays a link.
/// On an error the temp file is removed and the target is as it was.
fn write_atomic(dir: &Path, target: &Path, bytes: &[u8], create: bool) -> std::io::Result<()> {
    static N: AtomicU64 = AtomicU64::new(0);
    let link = !create && std::fs::symlink_metadata(target).is_ok_and(|m| m.file_type().is_symlink());
    let (dir, target) = if link {
        let real = std::fs::canonicalize(target)?;
        (real.parent().map_or_else(|| dir.to_path_buf(), Path::to_path_buf), real)
    } else {
        (dir.to_path_buf(), target.to_path_buf())
    };
    let (dir, target) = (dir.as_path(), target.as_path());
    let perms = (!create).then(|| std::fs::metadata(target).ok().map(|m| m.permissions())).flatten();
    let base = target.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dir.join(format!(".{base}.pondwiki-{}-{}.tmp", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let r = (|| {
        let mut f = std::fs::File::create_new(&tmp)?;
        f.write_all(bytes)?;
        if let Some(p) = &perms {
            f.set_permissions(p.clone())?;
        }
        f.sync_all()?;
        fault("after_tmp");
        if create {
            std::fs::hard_link(&tmp, target)?;
            std::fs::remove_file(&tmp)
        } else {
            std::fs::rename(&tmp, target)
        }
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r?;
    sync_dir(dir);
    Ok(())
}

fn is_our_tmp(name: &str) -> bool {
    // `.pensieve-`: temp files written before the rename to pond.wiki
    name.starts_with('.') && (name.contains(".pondwiki-") || name.contains(".pensieve-")) && name.ends_with(".tmp")
}

/// Remove the temp files of writes in `dir` that are older than `age`. Returns how many it removed.
pub fn clean_tmp(dir: &Path, age: Duration) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let old = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).is_some_and(|d| d >= age);
        if is_our_tmp(&name) && old && std::fs::remove_file(e.path()).is_ok() {
            n += 1;
        }
    }
    n
}

/// `clean_tmp` over every memory folder of `home`.
pub fn clean_all_tmp(home: &Path, age: Duration) -> usize {
    let Ok(rd) = std::fs::read_dir(projects(home)) else { return 0 };
    rd.flatten().map(|e| clean_tmp(&e.path().join("memory"), age)).sum()
}

// ---------------------------------------------------------------------------------------------------------------
// MEMORY.md

fn strip_eol(l: &str) -> &str {
    l.strip_suffix('\n').map(|x| x.strip_suffix('\r').unwrap_or(x)).unwrap_or(l)
}

fn one_line(s: &str) -> String {
    s.split(['\n', '\r']).map(str::trim).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ")
}

fn cut(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n - 1).collect();
    out = out.trim_end().to_string();
    out.push('…');
    out
}

fn title_of(name: &str) -> String {
    one_line(&name.replace(['-', '_'], " ")).replace("](", "").replace(']', "")
}

/// A pointer line of MEMORY.md, without its line ending.
pub fn pointer_line(title: &str, stem: &str, description: &str) -> String {
    format!("- [{}]({stem}.md) — {}", title_of(title), cut(&one_line(description), DESC_SHOWN))
}

/// The link must be the line's first: `[^\]]*` cannot run past the first `](`, so a line that links to `<stem>.md`
/// later on (`- [X](x.md) — see also [Y](y.md)`) is X's line, not Y's.
fn pointer_re(stem: &str) -> Regex {
    Regex::new(&format!(r"^\s*[-*] \[[^\]]*\]\({}\.md\)", regex::escape(stem))).expect("regex")
}

/// The index of the one line of MEMORY.md that points to `<stem>.md`. None: no line, or more than one.
fn pointer_at(lines: &[&str], stem: &str) -> Option<usize> {
    let re = pointer_re(stem);
    let mut hits = lines.iter().enumerate().filter(|(_, l)| re.is_match(strip_eol(l))).map(|(i, _)| i);
    match (hits.next(), hits.next()) {
        (Some(i), None) => Some(i),
        _ => None,
    }
}

/// The pointer line of `stem` that an edit of MEMORY.md removes or rewrites, as JSON for `memory_versions.index_line`:
/// its text, its index, and the lines around it, so that `restore` can put it back where it was.
fn index_record(text: &str, stem: &str) -> Option<String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let i = pointer_at(&lines, stem)?;
    let around = |j: Option<usize>| j.and_then(|j| lines.get(j)).map(|l| strip_eol(l).to_string());
    Some(json!({"line": strip_eol(lines[i]), "at": i, "before": around(i.checked_sub(1)), "after": around(Some(i + 1))}).to_string())
}

/// MEMORY.md with a pointer line that `index_record` kept put back: after the line that was before it (the one
/// nearest its old index), else before the line that was after it, else at its old index or the end. None: the file
/// has a line for `stem` already, or the record does not read.
pub fn pointer_put_back(text: Option<&str>, stem: &str, record: &str) -> Option<String> {
    let r: Value = serde_json::from_str(record).ok()?;
    let line = r["line"].as_str()?;
    let Some(text) = text else { return Some(format!("{line}\n")) };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.iter().any(|l| pointer_re(stem).is_match(strip_eol(l))) {
        return None;
    }
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let at = (r["at"].as_u64().unwrap_or(u64::MAX) as usize).min(lines.len());
    let nearest = |want: &str, shift: usize| lines.iter().enumerate().filter(|(_, l)| strip_eol(l) == want)
        .map(|(j, _)| j + shift).min_by_key(|j| j.abs_diff(at));
    let pos = r["before"].as_str().and_then(|b| nearest(b, 1))
        .or_else(|| r["after"].as_str().and_then(|a| nearest(a, 0)))
        .unwrap_or(at);
    let mut out = String::with_capacity(text.len() + line.len() + 2);
    for (j, l) in lines.iter().enumerate() {
        if j == pos {
            out.push_str(line);
            out.push_str(eol);
        }
        out.push_str(l);
    }
    if pos >= lines.len() {
        if !text.is_empty() && !text.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(line);
        out.push_str(eol);
    }
    Some(out)
}

fn too_long(text: &str, warnings: &mut Vec<String>) {
    let n = text.lines().count();
    if n > INDEX_LINES {
        warnings.push(format!("MEMORY.md has {n} lines; Claude Code loads the first {INDEX_LINES} when auto memory is on"));
    }
}

/// MEMORY.md with the pointer line of `stem` (spec 5.3): the one line that points to `<stem>.md` gets the new
/// description and keeps its title; else a new line goes after the last line of the `## section` block, or at the
/// end. None: nothing to change. Every other byte stays.
pub fn pointer_upsert(text: Option<&str>, stem: &str, title: &str, description: &str, section: Option<&str>)
    -> (Option<String>, Vec<String>) {
    let mut warnings = Vec::new();
    let line = pointer_line(title, stem, description);
    let Some(text) = text else { return (Some(format!("{line}\n")), warnings) };
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let re = pointer_re(stem);
    let hits: Vec<usize> = lines.iter().enumerate().filter(|(_, l)| re.is_match(strip_eol(l))).map(|(i, _)| i).collect();
    let out = match hits.as_slice() {
        [i] => {
            let old = lines[*i];
            let body = strip_eol(old);
            let end = re.find(body).map_or(body.len(), |m| m.end());
            let new = format!("{} — {}{}", &body[..end], cut(&one_line(description), DESC_SHOWN), &old[body.len()..]);
            if new == old {
                return (None, warnings);
            }
            let mut out = String::with_capacity(text.len() + 64);
            for (j, l) in lines.iter().enumerate() {
                out.push_str(if j == *i { &new } else { l });
            }
            out
        }
        [] => {
            let want = section.map(|s| s.trim().trim_start_matches('#').trim()).filter(|s| !s.is_empty());
            let header = want.and_then(|w| lines.iter().position(|l| {
                strip_eol(l).trim_end().strip_prefix("## ").is_some_and(|h| h.trim() == w)
            }));
            if let (Some(w), None) = (want, header) {
                warnings.push(format!("MEMORY.md has no header \"## {w}\"; the line went to the end"));
            }
            let mut out = String::with_capacity(text.len() + line.len() + 2);
            match header {
                Some(h) => {
                    let block_end = lines[h + 1..].iter().position(|l| l.starts_with('#')).map_or(lines.len(), |p| h + 1 + p);
                    let last = (h..block_end).rev().find(|&j| !strip_eol(lines[j]).trim().is_empty()).unwrap_or(h);
                    for (j, l) in lines.iter().enumerate() {
                        out.push_str(l);
                        if j == last {
                            if !l.ends_with('\n') {
                                out.push_str(eol);
                            }
                            out.push_str(&line);
                            out.push_str(eol);
                        }
                    }
                }
                None => {
                    out.push_str(text);
                    if !text.is_empty() && !text.ends_with('\n') {
                        out.push_str(eol);
                    }
                    out.push_str(&line);
                    out.push_str(eol);
                }
            }
            out
        }
        many => {
            warnings.push(format!("MEMORY.md has {} lines for {stem}.md; none was changed", many.len()));
            return (None, warnings);
        }
    };
    too_long(&out, &mut warnings);
    (Some(out), warnings)
}

/// MEMORY.md without the pointer line of `stem`. None: nothing to change (no line, or more than one).
pub fn pointer_remove(text: &str, stem: &str) -> (Option<String>, Vec<String>) {
    let re = pointer_re(stem);
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let hits: Vec<usize> = lines.iter().enumerate().filter(|(_, l)| re.is_match(strip_eol(l))).map(|(i, _)| i).collect();
    match hits.as_slice() {
        [i] => (Some(lines.iter().enumerate().filter(|(j, _)| j != i).map(|(_, l)| *l).collect()), Vec::new()),
        [] => (None, Vec::new()),
        many => (None, vec![format!("MEMORY.md has {} lines for {stem}.md; none was removed", many.len())]),
    }
}

/// Reads of MEMORY.md that `edit_index` makes before it gives up on a file that changes under it.
const INDEX_TRIES: usize = 3;

/// Apply `edit` to the MEMORY.md of `mem_dir` and write the result. A failure is a warning: the topic file is
/// already written. Returns `index_record` of the pointer line of `stem` that the edit removed or rewrote, for the
/// version row (spec I2: MEMORY.md has no versions of its own).
///
/// Claude Code's auto memory writes MEMORY.md without pond.wiki's folder lock, so the file is read again just before
/// the rename, and the edit starts over when it changed. This narrows the window to the time between that read and
/// the rename; it cannot close it.
fn edit_index(mem_dir: &Path, stem: &str, warnings: &mut Vec<String>, edit: impl Fn(Option<&str>) -> (Option<String>, Vec<String>))
    -> Option<String> {
    let path = mem_dir.join("MEMORY.md");
    for _ in 0..INDEX_TRIES {
        let bytes = match std::fs::read(&path) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                warnings.push(format!("MEMORY.md not read: {e}"));
                return None;
            }
        };
        let old = match bytes.as_deref().map(std::str::from_utf8) {
            None => None,
            Some(Ok(t)) => Some(t),
            Some(Err(_)) => {
                warnings.push("MEMORY.md is not valid UTF-8; pond.wiki did not change it (fix it by hand)".into());
                return None;
            }
        };
        let (new, w) = edit(old);
        let Some(new) = new else {
            warnings.extend(w);
            return None;
        };
        before_check(&path);
        if std::fs::read(&path).ok() != bytes {
            continue;
        }
        warnings.extend(w);
        if let Err(e) = write_atomic(mem_dir, &path, new.as_bytes(), false) {
            warnings.push(format!("MEMORY.md not written: {e}"));
            return None;
        }
        return old.and_then(|t| index_record(t, stem));
    }
    warnings.push("MEMORY.md changed while pond.wiki edited it, three times; pond.wiki did not change it".into());
    None
}

// ---------------------------------------------------------------------------------------------------------------
// Backup

fn octal(field: &mut [u8], v: u64) {
    let s = format!("{:0w$o}\0", v, w = field.len() - 1);
    field.copy_from_slice(&s.as_bytes()[s.len() - field.len()..]);
}

fn tar_header(name: &[u8], size: u64, mtime: u64, kind: u8) -> [u8; 512] {
    let mut h = [0u8; 512];
    let (prefix, rest) = match name.len() {
        0..=100 => (&b""[..], name),
        _ => match (0..name.len()).rev().filter(|&i| name[i] == b'/').find(|&i| i <= 155 && name.len() - i - 1 <= 100) {
            Some(i) => (&name[..i], &name[i + 1..]),
            None => (&b""[..], &name[..100]),
        },
    };
    h[..rest.len()].copy_from_slice(rest);
    octal(&mut h[100..108], 0o644);
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    octal(&mut h[124..136], size);
    octal(&mut h[136..148], mtime);
    h[148..156].copy_from_slice(b"        ");
    h[156] = kind;
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[345..345 + prefix.len()].copy_from_slice(prefix);
    let sum: u64 = h.iter().map(|&b| b as u64).sum();
    let s = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(s.as_bytes());
    h
}

fn pad(out: &mut impl Write, len: u64) -> std::io::Result<()> {
    let r = (512 - len % 512) % 512;
    out.write_all(&vec![0u8; r as usize])
}

/// A tar file (ustar; a GNU long-name entry for a path that ustar cannot hold) of every file under every
/// `<projects>/*/memory` folder, named `<folder>/memory/<file>`.
fn write_tar(out: &mut impl Write, projects: &Path) -> std::io::Result<usize> {
    let mut folders: Vec<PathBuf> = std::fs::read_dir(projects)?.flatten().map(|e| e.path())
        .filter(|p| p.join("memory").is_dir()).collect();
    folders.sort();
    let mut n = 0;
    for f in folders {
        let mut stack = vec![f.join("memory")];
        let mut files = Vec::new();
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d)?.flatten() {
                let ft = e.file_type()?;
                if ft.is_dir() {
                    stack.push(e.path());
                } else if ft.is_file() {
                    files.push(e.path());
                }
            }
        }
        files.sort();
        for p in files {
            let bytes = std::fs::read(&p)?;
            let mtime = std::fs::metadata(&p)?.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            let name = p.strip_prefix(projects).unwrap_or(&p).to_string_lossy().into_owned();
            let nb = name.as_bytes();
            let fits = nb.len() <= 100 || (0..nb.len()).any(|i| nb[i] == b'/' && i <= 155 && nb.len() - i - 1 <= 100);
            if !fits {
                let mut long = nb.to_vec();
                long.push(0);
                out.write_all(&tar_header(b"././@LongLink", long.len() as u64, 0, b'L'))?;
                out.write_all(&long)?;
                pad(out, long.len() as u64)?;
            }
            out.write_all(&tar_header(nb, bytes.len() as u64, mtime, b'0'))?;
            out.write_all(&bytes)?;
            pad(out, bytes.len() as u64)?;
            n += 1;
        }
    }
    out.write_all(&[0u8; 1024])?;
    Ok(n)
}

/// The one-time backup of every memory folder, made before pond.wiki's first write: `<data>/memory/backup-<date>.tar`.
/// Ok(None) when a backup exists.
pub fn ensure_backup(data: &Path, home: &Path) -> Result<Option<PathBuf>, String> {
    static ONE: Mutex<()> = Mutex::new(());
    let _g = lock(&ONE);
    let dir = data.join("memory");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    if existing_backup(data).is_some() {
        return Ok(None);
    }
    let path = dir.join(format!("backup-{}.tar", chrono::Utc::now().format("%Y-%m-%d")));
    let tmp = dir.join(format!(".backup.pondwiki-{}.tmp", std::process::id()));
    let r = (|| -> std::io::Result<()> {
        let mut f = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
        if projects(home).is_dir() {
            write_tar(&mut f, &projects(home))?;
        } else {
            f.write_all(&[0u8; 1024])?;
        }
        f.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        std::fs::rename(&tmp, &path)
    })();
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("the backup of the memory folders failed ({e}); nothing was written"));
    }
    sync_dir(&dir);
    Ok(Some(path))
}

/// The backup tar of the memory folders, when one was made.
pub fn existing_backup(data: &Path) -> Option<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(data.join("memory")).ok()?.flatten().map(|e| e.path())
        .filter(|p| p.file_name().map(|n| n.to_string_lossy()).is_some_and(|n| n.starts_with("backup-") && n.ends_with(".tar")))
        .collect();
    found.sort();
    found.into_iter().next()
}

// ---------------------------------------------------------------------------------------------------------------
// Ids, folders, sessions

/// The live id that `id` (or a memory file's path) names now: an id renamed outside pond.wiki leads to its new id.
pub(crate) fn resolve_id(db: &Db, home: &Path, arg: &str) -> Result<String, String> {
    let arg = arg.trim();
    let mut id = if arg.starts_with(memory::ID_PREFIX) {
        arg.to_string()
    } else {
        let p = expand(arg, home);
        if !p.starts_with(projects(home)) {
            return Err(format!("not a memory id or memory file: {arg}"));
        }
        memory::id_of(&p).ok_or_else(|| format!("not a memory id or memory file: {arg}"))?
    };
    for _ in 0..16 {
        let next: Option<String> = db.read(|c| c.query_row("SELECT alias_of FROM memory_files WHERE id = ?", [&id], |r| r.get(0))
            .optional()).map_err(|e| e.to_string())?.flatten();
        match next {
            Some(n) if n != id => id = n,
            _ => break,
        }
    }
    let (folder, stem) = memory::split_id(&id).ok_or_else(|| format!("not a memory id: {id}"))?;
    if !plain_name(folder) || !plain_name(stem) {
        return Err(format!("not a memory id: {id}"));
    }
    Ok(id)
}

pub(crate) fn expand(p: &str, home: &Path) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if p == "~" => home.to_path_buf(),
        None => PathBuf::from(p),
    }
}

/// Why `id` has no file: its forget record, or that it is unknown.
pub(crate) fn gone_message(db: &Db, id: &str) -> String {
    let rec: Option<(i64, String, Option<String>)> = db.read(|c| c.query_row(
        "SELECT at, op, reason FROM memory_versions WHERE memory_id = ? ORDER BY at DESC, id DESC LIMIT 1", [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()).ok().flatten();
    match rec {
        Some((at, op, reason)) if op == "forget" || op == "outside_delete" => {
            let day = chrono::DateTime::from_timestamp(at, 0).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
            let why = reason.filter(|r| !r.is_empty()).unwrap_or_else(|| "deleted outside pond.wiki".into());
            format!("forgotten {day}: {why}. Restore: `pondwiki memory restore {id}`")
        }
        _ => format!("no memory file for {id}"),
    }
}

/// Every memory folder of `home` with its family and live memories.
fn folder_infos(home: &Path) -> Vec<family::FolderInfo> {
    let Ok(rd) = std::fs::read_dir(projects(home)) else { return Vec::new() };
    let mut out: Vec<family::FolderInfo> = rd.flatten().filter(|e| e.path().join("memory").is_dir()).map(|e| {
        let live = std::fs::read_dir(e.path().join("memory")).map(|r| r.flatten().filter(|f| memory::is_topic_file(&f.path())).count())
            .unwrap_or(0);
        family::FolderInfo { name: e.file_name().to_string_lossy().into_owned(), family: family::of_folder(&e.path(), home), live }
    }).collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The repo a session edited files in during the last WORK_SECONDS, when it is exactly one: (a path in it, its key).
fn work_repo(ix: &Index, session: &str, home: &Path) -> Option<(PathBuf, String)> {
    let sid = format!("claude:{session}");
    let paths: Vec<String> = ix.db.read(|c| {
        c.prepare("SELECT f.path FROM session_files f JOIN sessions s ON s.id = f.session_id \
                   WHERE f.session_id = ?1 AND f.edited = 1 AND s.mtime >= ?2")?
            .query_map(params![sid, store::now() - WORK_SECONDS], |r| r.get(0))?.collect()
    }).unwrap_or_default();
    let claude = home.join(".claude");
    let mut found: Option<(PathBuf, String)> = None;
    for p in paths.iter().map(Path::new).filter(|p| !p.starts_with(&claude)) {
        let Some(dir) = p.parent() else { continue };
        let Some(k) = family::key(dir) else { continue };
        match &found {
            Some((_, f)) if *f == k => {}
            Some(_) => return None,
            None => found = Some((dir.to_path_buf(), k)),
        }
    }
    found
}

/// The caller's Claude session (spec 9, `memstore::tool_caller`), the uuid only, as `originSessionId` has it.
/// `needle` is a distinctive argument of the call, which its transcript holds.
fn resolve_session(w: &Where, explicit: Option<&str>, conn: &str, cwd: &str, needle: &str) -> Option<String> {
    memstore::tool_caller(w.db, w.ix, explicit, conn, cwd, needle).map(|(s, _)| s)
}

/// The refs of a body, plus the pull requests and tickets of the session's thought when it is indexed.
fn refs_of(ix: &Index, body: &str, session: Option<&str>) -> memory::Refs {
    let mut r = memory::refs_in(body);
    if let Some(card) = session.and_then(|s| ix.session_card(&format!("claude:{s}"))) {
        for u in card["pull_requests"].as_array().into_iter().flatten().filter_map(|p| p["url"].as_str()) {
            if !r.prs.iter().any(|x| x == u) {
                r.prs.push(u.to_string());
            }
        }
        for k in card["tickets"].as_array().into_iter().flatten().filter_map(|t| t["key"].as_str()) {
            if !r.tickets.iter().any(|x| x == k) {
                r.tickets.push(k.to_string());
            }
        }
    }
    r
}

// ---------------------------------------------------------------------------------------------------------------
// Store

struct Change<'a> {
    id: &'a str,
    path: &'a Path,
    folder: &'a str,
    stem: &'a str,
    op: &'a str,
    text: &'a str,
    sha: &'a str,
    session: Option<&'a str>,
    cwd: Option<&'a str>,
    branch: Option<&'a str>,
    reason: Option<&'a str>,
    /// The MEMORY.md line the change removed or rewrote, with its place (JSON).
    index_line: Option<&'a str>,
}

/// The version row of a change, and the file's row as the text reads. Returns the version's number (1 = the
/// first version the store holds of this id).
fn store_version(t: &rusqlite::Transaction, c: &Change, family: Option<&str>) -> rusqlite::Result<i64> {
    let at = now();
    t.execute("INSERT INTO memory_versions (memory_id, at, op, sha, text, session_id, cwd, branch, reason, index_line) \
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
              params![c.id, at, c.op, c.sha, c.text, c.session, c.cwd, c.branch, c.reason, c.index_line])?;
    let gone = matches!(c.op, "forget" | "outside_delete");
    if gone {
        let n = t.execute("UPDATE memory_files SET gone_at = ?1 WHERE id = ?2", params![at, c.id])?;
        if n == 0 {
            t.execute("INSERT INTO memory_files (id, path, folder, stem, sha, gone_at, family) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                      params![c.id, c.path.to_string_lossy(), c.folder, c.stem, c.sha, at, family])?;
        }
    } else {
        let m = memfile::parse(c.text);
        t.execute("INSERT INTO memory_files (id, path, folder, stem, name, description, type, origin_session, modified, family, sha) \
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) ON CONFLICT(id) DO UPDATE SET path = excluded.path, \
                   name = excluded.name, description = excluded.description, type = excluded.type, \
                   origin_session = excluded.origin_session, modified = excluded.modified, family = excluded.family, \
                   sha = excluded.sha, gone_at = NULL, alias_of = NULL",
                  params![c.id, c.path.to_string_lossy(), c.folder, c.stem, m.name.unwrap_or_else(|| c.stem.to_string()),
                          m.description, m.mtype.map(|t| t.as_str()), m.origin, m.modified, family, c.sha])?;
    }
    t.query_row("SELECT COUNT(*) FROM memory_versions WHERE memory_id = ?", [c.id], |r| r.get(0))
}

fn store_evidence(t: &rusqlite::Transaction, id: &str, session: &str, role: &str, c: &Change, refs: Option<&memory::Refs>)
    -> rusqlite::Result<()> {
    let refs = refs.filter(|r| !r.is_empty()).map(|r| serde_json::to_string(r).unwrap_or_default());
    t.execute("INSERT INTO memory_evidence (memory_id, session_id, role, source, at, cwd, branch, refs) \
               VALUES (?1, ?2, ?3, 'remember', ?4, ?5, ?6, ?7) ON CONFLICT(memory_id, session_id, role) DO UPDATE SET \
               source = excluded.source, at = excluded.at, cwd = excluded.cwd, branch = excluded.branch, refs = excluded.refs",
              params![id, session, role, now(), c.cwd, c.branch, refs])?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// remember

struct Valid {
    name: String,
    description: String,
    mtype: Type,
    body: String,
}

fn validate(a: &Ask, warnings: &mut Vec<String>) -> Result<Valid, String> {
    let name = a.name.trim().to_string();
    let description = a.description.trim().to_string();
    let body = a.body.trim().to_string();
    for (k, v) in [("name", &name), ("description", &description), ("body", &body), ("type", &a.mtype)] {
        if v.trim().is_empty() {
            return Err(format!("{k} is empty"));
        }
    }
    if name.contains(['\n', '\r']) || name.chars().count() > NAME_MAX {
        return Err(format!("name must be one line of at most {NAME_MAX} characters"));
    }
    if description.contains(['\n', '\r']) {
        return Err("description must be one line: it is what the hook shows".into());
    }
    if description.chars().count() > DESC_MAX {
        return Err(format!("description has {} characters; at most {DESC_MAX}", description.chars().count()));
    }
    let mtype = Type::parse(&a.mtype).ok_or_else(|| format!("type must be user, feedback, project or reference, not {:?}", a.mtype))?;
    if body.chars().count() > BODY_MAX {
        return Err(format!("body has {} characters; at most {BODY_MAX}", body.chars().count()));
    }
    if description.chars().count() > DESC_SHOWN {
        warnings.push(format!("the description is cut at {DESC_SHOWN} characters in MEMORY.md and in cards"));
    }
    if RELATIVE.is_match(&body) && !DATE.is_match(&body) {
        warnings.push("the body has a relative date (today, currently, ...) and no YYYY-MM-DD date".into());
    }
    if mtype == Type::Feedback && !WHY.is_match(&body) {
        warnings.push("a feedback memory should have a **Why:** line".into());
    }
    Ok(Valid { name, description, mtype, body })
}

/// The folder a new memory goes to (spec 4.1), with the path it came from and a note when the session's work
/// chose it.
fn choose_folder(ix: &Index, a: &Ask, global: bool, session: Option<&str>, home: &Path)
    -> Result<(String, Option<PathBuf>, Option<String>), String> {
    let project = a.project.as_deref().map(|p| expand(p, home));
    if let Some(p) = &project && !p.exists() {
        return Err(format!("project {} does not exist", p.display()));
    }
    let p = project.clone().or_else(|| (!a.cwd.is_empty()).then(|| PathBuf::from(&a.cwd)));
    let folders = folder_infos(home);
    if !global && project.is_none() && p.as_deref().is_none_or(|p| family::key(p).is_none())
        && let Some((repo, key)) = session.and_then(|s| work_repo(ix, s, home)) {
        let f = family::write_folder(false, Some(&repo), &folders, home).ok_or("no folder")?;
        let note = format!("saved to {f} (work in {key}); pass scope=global to keep it in home");
        return Ok((f, Some(repo), Some(note)));
    }
    let f = family::write_folder(global, p.as_deref(), &folders, home)
        .ok_or("no folder for this memory: pass project=<repo path>, or scope=global")?;
    Ok((f, p, None))
}

/// `remember` (spec 5.1). Ok is the result object; Err is a refusal with nothing written.
pub fn remember(w: &Where, a: &Ask) -> Result<Value, String> {
    let mut warnings = Vec::new();
    let v = validate(a, &mut warnings)?;
    let home = w.ix.config().home.clone();
    let session = resolve_session(w, a.session.as_deref(), &a.conn, &a.cwd, &a.description);
    let (id, folder, stem, at_path) = match a.id.as_deref() {
        Some(arg) => {
            let id = resolve_id(w.db, &home, arg)?;
            let (f, s) = memory::split_id(&id).map(|(f, s)| (f.to_string(), s.to_string())).ok_or("not a memory id")?;
            if !file_path(&home, &f, &s).is_file() {
                return Err(gone_message(w.db, &id));
            }
            let at = a.project.as_deref().map(|p| expand(p, &home)).or_else(|| (!a.cwd.is_empty()).then(|| PathBuf::from(&a.cwd)));
            (id, f, s, at)
        }
        None => {
            let stem = stem_of(&v.name)?;
            let global = a.scope.as_deref() == Some("global") || v.mtype == Type::User;
            let (folder, at, note) = choose_folder(w.ix, a, global, session.as_deref(), &home)?;
            warnings.extend(note);
            (format!("{}{folder}/{stem}", memory::ID_PREFIX), folder, stem, at)
        }
    };
    if !plain_name(&folder) || !plain_name(&stem) {
        return Err(format!("not a memory folder or name: {folder}/{stem}"));
    }
    let create = a.id.is_none();
    let path = file_path(&home, &folder, &stem);
    let mem_dir = projects(&home).join(&folder).join("memory");
    let fam = family::of_folder(&projects(&home).join(&folder), &home);

    let mut similar = Vec::new();
    if create {
        if path.exists() {
            return Err(format!("exists: {id}; pass id to update"));
        }
        match w.ix.embedder.memory_dup_floor() {
            None => warnings.push("duplicate check skipped: no measured floor for this model".into()),
            Some(_) => {
                let text = format!("{}: {}", v.name, v.description);
                let q = w.ix.embed_query(&text);
                if q.iter().all(|x| *x == 0.0) {
                    warnings.push("duplicate check skipped: the model is not loaded".into());
                } else {
                    let words: Vec<String> = memory::content_words(&text).into_iter().collect();
                    let ctx = memory::Ctx::new(memory::Mode::Dup, fam.as_deref(), 3);
                    similar = w.ix.memory_rank(&q, &words, &ctx).hits;
                }
            }
        }
        if let Some(top) = similar.first() && !a.force_new {
            let m = &top.mem;
            return Err(format!("A similar memory exists: {} ({}, {}). Call remember with id={} to update it, or force_new=true if \
                                it is a different fact.", m.id, m.description, m.modified.as_deref().unwrap_or("no date"), m.id));
        }
    }

    let backup = ensure_backup(&w.data, &home)?;
    let cwd = at_path.as_ref().map(|p| p.to_string_lossy().into_owned());
    let branch = at_path.as_deref().and_then(family::branch);
    let held = memstore::folder_lock(&folder);
    let guard = lock_for(&held, LOCK_WAIT)?;
    std::fs::create_dir_all(&mem_dir).map_err(|e| format!("cannot make {}: {e}", mem_dir.display()))?;
    clean_tmp(&mem_dir, ORPHAN_AGE);
    let modified = memfile::now_modified();
    let mut read_bytes: Option<Vec<u8>> = None;
    let text = if create {
        if path.exists() {
            return Err(format!("exists: {id}; pass id to update"));
        }
        memfile::new_file(&Fields { name: v.name.clone(), description: v.description.clone(), mtype: v.mtype, modified,
                                    body: v.body.clone() }, session.as_deref())?
    } else {
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(gone_message(w.db, &id)),
            Err(e) => return Err(e.to_string()),
        };
        let cur = memory::sha256_hex(&bytes);
        let old = String::from_utf8(bytes.clone())
            .map_err(|_| format!("{} is not valid UTF-8; pond.wiki does not rewrite it (fix it by hand)", path.display()))?;
        read_bytes = Some(bytes);
        if let Some(want) = &a.expect_sha && *want != cur {
            return Err(format!("conflict: the file changed since you read it (sha now {cur}, you sent {want}). Read it again, \
                                merge, and call remember with expect_sha={cur}. Current text:\n{old}"));
        }
        if let Err(e) = memstore::observe_locked(w.db, w.ix, &path, memstore::Opts { import: false, live: true }) {
            warnings.push(format!("the edit made outside pond.wiki was not stored: {e}"));
        }
        let m = memfile::parse(&old);
        let name = match (&m.name, m.has_frontmatter) {
            (Some(n), _) => n.clone(),
            (None, false) => v.name.clone(),
            (None, true) => return Err(format!("{} has frontmatter without a name: line; fix it by hand", path.display())),
        };
        if name != v.name {
            warnings.push(format!("the name of a memory does not change; it stays {name:?}"));
        }
        memfile::update(&old, &Fields { name, description: v.description.clone(), mtype: v.mtype, modified, body: v.body.clone() })?
    };
    // Claude Code's auto memory writes without the folder lock; the rename would drop what it wrote after the read
    if read_bytes.is_some() {
        before_check(&path);
    }
    if let Some(b) = &read_bytes && std::fs::read(&path).ok().as_ref() != Some(b) {
        return Err(format!("conflict: {} changed while pond.wiki wrote it (a write outside pond.wiki); nothing was written. \
                            Read it again and retry", path.display()));
    }
    write_atomic(&mem_dir, &path, text.as_bytes(), create).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => format!("exists: {id}; pass id to update"),
        _ => format!("cannot write {}: {e}", path.display()),
    })?;
    fault("after_rename");
    let m = memfile::parse(&text);
    let title = m.name.clone().unwrap_or_else(|| stem.clone());
    let replaced = edit_index(&mem_dir, &stem, &mut warnings, |old| pointer_upsert(old, &stem, &title, &v.description,
                                                                                   a.section.as_deref().filter(|_| create)));
    let sha = memory::sha256_hex(text.as_bytes());
    let refs = refs_of(w.ix, &v.body, session.as_deref());
    let change = Change { id: &id, path: &path, folder: &folder, stem: &stem, op: if create { "create" } else { "update" },
                          text: &text, sha: &sha, session: session.as_deref(), cwd: cwd.as_deref(), branch: branch.as_deref(),
                          reason: None, index_line: replaced.as_deref() };
    let stored = w.db.tx(|t| {
        let n = store_version(t, &change, fam.as_deref())?;
        if let Some(s) = &session {
            store_evidence(t, &id, s, if create { "origin" } else { "editor" }, &change, Some(&refs))?;
        }
        t.execute("INSERT INTO memory_use (memory_id, at, session_id, conn, kind, source) VALUES (?1, ?2, ?3, ?4, 'updated', 'remember')",
                  params![id, now(), session, (!a.conn.is_empty()).then_some(&a.conn)])?;
        Ok(n)
    });
    fault("after_commit");
    let version = match stored {
        Ok(n) => {
            memstore::note_write(&path, &sha);
            Some(n)
        }
        Err(e) => {
            warnings.push(format!("the file is written, but its version was not stored ({e}); pond.wiki stores it at its next check"));
            None
        }
    };
    drop(guard);
    let indexed = match w.ix.index_memory(&path) {
        Ok(b) => b,
        Err(e) => {
            warnings.push(format!("not indexed yet ({e}); the watch indexes it"));
            false
        }
    };
    if let Some(b) = backup {
        warnings.push(format!("first write: the memory folders were backed up to {}", b.display()));
    }
    usage_note(&id, &path, session);
    Ok(json!({
        "id": id, "path": path, "folder": folder, "op": if create { "create" } else { "update" }, "sha": sha,
        "version": version, "indexed": indexed, "warnings": warnings,
        "similar": similar.iter().map(|h| json!({"id": h.mem.id, "score": (h.sem * 1000.0).round() / 1000.0, "description": h.mem.description}))
            .collect::<Vec<_>>(),
    }))
}

fn usage_note(id: &str, path: &Path, session: Option<String>) {
    crate::usage::note(1, json!([[id, path]]));
    crate::usage::note_session(session);
}

// ---------------------------------------------------------------------------------------------------------------
// forget and restore

/// `forget` (spec 5.2): the file moves to `<data>/memory/trash/<folder>/<stem>.<UTC time>.md`, its pointer line
/// goes, and the store keeps its last text with the reason.
pub fn forget(w: &Where, id: &str, reason: &str, expect_sha: Option<&str>, session: Option<&str>, cwd: &str, conn: &str)
    -> Result<Value, String> {
    let reason = one_line(reason);
    if reason.is_empty() {
        return Err("reason is empty: say why the memory is wrong or no longer needed".into());
    }
    let home = w.ix.config().home.clone();
    let id = resolve_id(w.db, &home, id)?;
    let (folder, stem) = memory::split_id(&id).map(|(f, s)| (f.to_string(), s.to_string())).ok_or("not a memory id")?;
    let path = file_path(&home, &folder, &stem);
    if !path.is_file() {
        return Err(gone_message(w.db, &id));
    }
    let session = resolve_session(w, session, conn, cwd, &reason);
    let backup = ensure_backup(&w.data, &home)?;
    let mem_dir = projects(&home).join(&folder).join("memory");
    let fam = family::of_folder(&projects(&home).join(&folder), &home);
    let mut warnings = Vec::new();
    let held = memstore::folder_lock(&folder);
    let guard = lock_for(&held, LOCK_WAIT)?;
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(gone_message(w.db, &id)),
        Err(e) => return Err(e.to_string()),
    };
    let sha = memory::sha256_hex(&bytes);
    if let Some(want) = expect_sha.filter(|s| !s.trim().is_empty()) && want != sha {
        return Err(format!("conflict: the file changed since you read it (sha now {sha}, you sent {want}); read it again"));
    }
    if let Err(e) = memstore::observe_locked(w.db, w.ix, &path, memstore::Opts { import: false, live: true }) {
        warnings.push(format!("the edit made outside pond.wiki was not stored: {e}"));
    }
    let trash_dir = w.data.join("memory/trash").join(&folder);
    std::fs::create_dir_all(&trash_dir).map_err(|e| format!("cannot make the trash folder: {e}"))?;
    let ts = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let mut trash = trash_dir.join(format!("{stem}.{ts}.md"));
    let mut k = 2;
    while trash.exists() {
        trash = trash_dir.join(format!("{stem}.{ts}-{k}.md"));
        k += 1;
    }
    let copied = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create_new(&trash)?;
        f.write_all(&bytes)?;
        f.sync_all()
    })();
    if let Err(e) = copied {
        let _ = std::fs::remove_file(&trash);
        return Err(format!("cannot copy to the trash ({e}); nothing was deleted"));
    }
    // for a symlink, the copy written above stays as the trash file; only the link is removed, and the file it
    // points to (outside pond.wiki's folders) is left as it is
    let link = std::fs::read_link(&path).ok();
    let moved = match &link {
        Some(_) => std::fs::remove_file(&path),
        None => std::fs::rename(&path, &trash),
    };
    if let Err(e) = moved {
        let _ = std::fs::remove_file(&trash);
        return Err(format!("cannot move the file to the trash ({e}); nothing was deleted"));
    }
    if let Some(to) = &link {
        warnings.push(format!("{} was a link to {}; the link was removed and that file was left in place", path.display(), to.display()));
    }
    sync_dir(&mem_dir);
    sync_dir(&trash_dir);
    let removed = edit_index(&mem_dir, &stem, &mut warnings, |old| old.map_or((None, Vec::new()), |t| pointer_remove(t, &stem)));
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let change = Change { id: &id, path: &path, folder: &folder, stem: &stem, op: "forget", text: &text, sha: &sha,
                          session: session.as_deref(), cwd: (!cwd.is_empty()).then_some(cwd), branch: None, reason: Some(&reason),
                          index_line: removed.as_deref() };
    let version = match w.db.tx(|t| {
        let n = store_version(t, &change, fam.as_deref())?;
        if let Some(s) = &session {
            store_evidence(t, &id, s, "deleter", &change, None)?;
        }
        Ok(n)
    }) {
        Ok(n) => Some(n),
        Err(e) => {
            warnings.push(format!("the file is in the trash, but the store did not record it ({e})"));
            None
        }
    };
    drop(guard);
    if let Err(e) = w.ix.index_memory(&path) {
        warnings.push(format!("the index still holds it ({e}); the watch removes it"));
    }
    if let Some(b) = backup {
        warnings.push(format!("first write: the memory folders were backed up to {}", b.display()));
    }
    usage_note(&id, &trash, session);
    Ok(json!({"id": id, "trashed_to": trash, "version": version, "warnings": warnings}))
}

/// `restore` (spec 5.2): version `version` (1 = the first the store holds; default the newest with text) of a
/// memory whose file is gone, written back at its path.
pub fn restore(w: &Where, id: &str, version: Option<usize>) -> Result<Value, String> {
    let home = w.ix.config().home.clone();
    let id = id.trim();
    let (folder, stem) = memory::split_id(id).map(|(f, s)| (f.to_string(), s.to_string()))
        .filter(|(f, s)| plain_name(f) && plain_name(s)).ok_or_else(|| format!("not a memory id: {id}"))?;
    // an id renamed outside pond.wiki whose new file is live: writing the old file back would make two copies
    let live = resolve_id(w.db, &home, id)?;
    if live != id && let Some((f, s)) = memory::split_id(&live) && file_path(&home, f, s).is_file() {
        return Err(format!("{id} was renamed to {live}, which is live; restore would make a second copy. Change it with \
                            remember id={live}, or restore a version of {live}"));
    }
    let versions: Vec<(String, Option<String>)> = w.db.read(|c| {
        c.prepare("SELECT op, text FROM memory_versions WHERE memory_id = ? ORDER BY at, id")?
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    }).map_err(|e| e.to_string())?;
    if versions.is_empty() {
        return Err(format!("the store holds no version of {id}"));
    }
    let (n, text) = match version {
        Some(n) => {
            let v = versions.get(n.wrapping_sub(1)).ok_or_else(|| format!("{id} has versions 1 to {}", versions.len()))?;
            (n, v.1.clone().ok_or_else(|| format!("version {n} of {id} holds no text"))?)
        }
        None => versions.iter().enumerate().rev().find_map(|(i, v)| v.1.clone().map(|t| (i + 1, t)))
            .ok_or_else(|| format!("no version of {id} holds text"))?,
    };
    let path = file_path(&home, &folder, &stem);
    let mem_dir = projects(&home).join(&folder).join("memory");
    let fam = family::of_folder(&projects(&home).join(&folder), &home);
    let backup = ensure_backup(&w.data, &home)?;
    let mut warnings = Vec::new();
    let held = memstore::folder_lock(&folder);
    let guard = lock_for(&held, LOCK_WAIT)?;
    if path.exists() {
        return Err(format!("{} exists; restore does not replace a file", path.display()));
    }
    std::fs::create_dir_all(&mem_dir).map_err(|e| e.to_string())?;
    write_atomic(&mem_dir, &path, text.as_bytes(), true).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    let m = memfile::parse(&text);
    let title = m.name.clone().unwrap_or_else(|| stem.clone());
    let desc = m.description.clone().unwrap_or_default();
    // the line that forget removed goes back as the user had it, in its place; without one, a line from the
    // frontmatter goes at the end
    let removed: Option<String> = w.db.read(|c| c.query_row(
        "SELECT index_line FROM memory_versions WHERE memory_id = ? AND op = 'forget' ORDER BY at DESC, id DESC LIMIT 1",
        [id], |r| r.get(0)).optional()).map_err(|e| e.to_string())?.flatten();
    let replaced = edit_index(&mem_dir, &stem, &mut warnings, |old| {
        match removed.as_deref().map(|r| pointer_put_back(old, &stem, r)) {
            Some(Some(new)) => (Some(new), Vec::new()),
            Some(None) if old.is_some_and(|t| t.split_inclusive('\n').any(|l| pointer_re(&stem).is_match(strip_eol(l)))) => (None, Vec::new()),
            _ => pointer_upsert(old, &stem, &title, &desc, None),
        }
    });
    let sha = memory::sha256_hex(text.as_bytes());
    let change = Change { id, path: &path, folder: &folder, stem: &stem, op: "restore", text: &text, sha: &sha, session: None,
                          cwd: None, branch: None, reason: Some(&format!("version {n}")), index_line: replaced.as_deref() };
    let stored = w.db.tx(|t| store_version(t, &change, fam.as_deref()));
    let version = match stored {
        Ok(v) => {
            memstore::note_write(&path, &sha);
            Some(v)
        }
        Err(e) => {
            warnings.push(format!("the file is back, but its version was not stored ({e})"));
            None
        }
    };
    drop(guard);
    let indexed = w.ix.index_memory(&path).unwrap_or_else(|e| {
        warnings.push(format!("not indexed yet ({e})"));
        false
    });
    if let Some(b) = backup {
        warnings.push(format!("first write: the memory folders were backed up to {}", b.display()));
    }
    Ok(json!({"id": id, "path": path, "restored_version": n, "version": version, "sha": sha, "indexed": indexed,
              "warnings": warnings}))
}

// ---------------------------------------------------------------------------------------------------------------
// MCP and the daemon

fn daemon_where(e: &crate::engine::Engine) -> Result<Where<'_>, String> {
    let db = memstore::db().ok_or("the memory store (store.db) did not open")?;
    Ok(Where { db, ix: &e.ix, data: store::data_dir() })
}

pub fn mcp_remember(e: &crate::engine::Engine, a: &Map<String, Value>, conn: &crate::mcp::Conn) -> Result<Value, String> {
    remember(&daemon_where(e)?, &Ask::from_args(a, &conn.cwd, &conn.id))
}

pub fn mcp_forget(e: &crate::engine::Engine, a: &Map<String, Value>, conn: &crate::mcp::Conn) -> Result<Value, String> {
    let id = opt(a, "id").ok_or("id is empty")?;
    forget(&daemon_where(e)?, &id, &opt(a, "reason").unwrap_or_default(), opt(a, "expect_sha").as_deref(),
           opt(a, "session").as_deref(), &conn.cwd, &conn.id)
}

/// POST /memory/restore {id, version?}
pub fn http_restore(e: &crate::engine::Engine, body: &Value) -> Result<Value, String> {
    let id = body["id"].as_str().unwrap_or("");
    let version = body["version"].as_u64().map(|v| v as usize);
    restore(&daemon_where(e)?, id, version)
}

#[cfg(test)]
mod tests;
