//! What a result shows: a snippet with highlights, the line of a code chunk that matched and the definition it sits
//! in, numbered excerpt lines, and the MCP search tool's one line per hit (with its ordering and notes: worktree
//! copies last, the agent's own live session left out, near-copies flagged).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use serde_json::{Value, json};

use super::code::{SYMBOL, code_names, compound_of, defined_names, has_name, has_name_loose, path_parts, path_tokens, plain_words};
use crate::scopes::Scope;
use crate::text::code_words;
use crate::Index;

/// A session in the agent's folder written to this recently is the agent's own conversation.
pub const LIVE_SECONDS: f64 = 300.0;
/// Matched code this alike in two files: the query cannot tell them apart, so the agent reads both.
pub const NEAR_COPY: f64 = 0.9;
/// The most code hits that hold a proper name of the query word for word that a search moves up.
const PROPER_HITS: usize = 2;
/// How long a search may run `git grep` in a repo that the index does not hold, in milliseconds. The output comes in
/// path order, so a cut drops the files late in that order.
const GREP_MS: u64 = 3000;
/// Files of data and prose, not code.
static DATA_FILE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)\.(csv|tsv|json|jsonl|md|txt|lock|svg|html|xml|ya?ml|sql|ipynb)$").expect("regex")
});
/// The most changed files of an unindexed checkout that a search reads for the query's names.
const LIVE_FILES: usize = 200;
/// How long the git commands that list the changed files of an unindexed checkout may run, in milliseconds.
const LIVE_MS: u64 = 1500;
/// How long a list of changed files is reused while the checkout's git stamp does not change.
const CHANGED_TTL: std::time::Duration = std::time::Duration::from_secs(20);
/// How many code hits, the best first, show excerpt lines in an MCP answer.
pub const SHOWN_EXCERPTS: usize = 3;
/// The MCP search asks for this many more hits than it shows.
const FETCH_MORE: usize = 6;
/// Follows the description of an unindexed repo's scope. Sources in the settings is the only way to add a repo:
/// the CLI has no command for it.
pub const UNINDEXED_HINT: &str = "Adding it in pond.wiki's Sources indexes it. Sessions and docs are still searched \
                                  (kind:session, kind:doc).";

/// A session that an agent is writing now.
pub(crate) struct Live {
    pub sid: String,
    /// The session's project folder, without a trailing slash.
    pub project: String,
    /// Its transcript.
    pub path: String,
    /// The transcript's mtime, epoch seconds.
    pub mtime: f64,
}

static STOP: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    "the and for with from that this into when where what how all any each its are was has have not but you your can \
     will use used uses using code file files function method class which then than them they"
        .split_whitespace().collect()
});

fn stems(text: &str) -> HashSet<String> {
    code_words(text).split_whitespace().filter(|w| w.len() >= 3 && !STOP.contains(w)).map(|w| w.chars().take(6).collect()).collect()
}

/// How well each line matches: shared words (identifiers split), and much more for an exact phrase or a code
/// name from the query used on that line.
fn line_scores(lines: &[&str], query: &str, exact: &[String]) -> Vec<f64> {
    let want = stems(query);
    let phrases: Vec<String> = exact.iter().map(|p| p.to_lowercase()).collect();
    let names: Vec<String> = code_names(query).into_iter().filter(|n| n.chars().count() >= 3).collect();
    lines.iter().map(|ln| {
        if ln.trim().is_empty() {
            return 0.0;
        }
        let low = ln.to_lowercase();
        let named = names.iter().filter(|n| has_name_loose(ln, n)).count() as f64;
        // the line that defines a name of the query, over the lines that use it
        let defined = if named > 0.0 && names.iter().any(|n| {
            let d = defined_names(ln);
            d.iter().any(|x| x.trim_start_matches('_') == n.trim_start_matches('_'))
        }) { 4.0 } else { 0.0 };
        want.intersection(&stems(ln)).count() as f64
            + 3.0 * phrases.iter().filter(|p| low.contains(p.as_str())).count() as f64
            + 4.0 * named + defined
    }).collect()
}

/// A comment line (or a docstring's quotes).
fn is_comment(line: &str) -> bool {
    let t = line.trim_start();
    ["//", "#", "/*", "* ", "--", "\"\"\""].iter().any(|p| t.starts_with(p)) || t == "*"
}

/// A line that opens a function, class, type or the like: not a `let` local.
fn is_symbol(line: &str) -> bool {
    SYMBOL.captures(line).is_some_and(|m| !m[0].trim_start().starts_with("let "))
}

/// A line that defines something: a symbol, or a constant or constructed value (`defined_names`).
fn is_definition(line: &str) -> bool {
    is_symbol(line) || !defined_names(line).is_empty()
}

fn first_text(lines: &[&str]) -> usize {
    lines.iter().position(|l| !l.trim().is_empty()).unwrap_or(0)
}

/// The line of a code chunk that best matches the query, and the definition it sits in: (line offset in the
/// chunk, definition line or None, best line).
pub fn focus(text: &str, query: &str, exact: &[String]) -> (usize, Option<String>, String) {
    let lines: Vec<&str> = text.split('\n').collect();
    let sc = line_scores(&lines, query, exact);
    let mut best = 0;
    for i in 0..lines.len() {
        if sc[i] > sc[best] {
            best = i;
        }
    }
    if sc.get(best).is_none_or(|s| *s == 0.0) {
        best = first_text(&lines);
    }
    // a comment that matched documents the definition under it: that definition is what the agent opens
    if is_comment(lines[best]) {
        if let Some(j) = (best + 1..lines.len().min(best + 4)).find(|&j| !is_comment(lines[j])) {
            if is_definition(lines[j]) {
                best = j;
            }
        }
    }
    let sym = (0..=best).rev().find(|&j| is_symbol(lines[j])).map(|j| lines[j])
        .or_else(|| lines.iter().find(|l| is_symbol(l)).copied());
    let here = lines.get(best).map(|l| l.trim()).unwrap_or("");
    let def = sym.map(|s| s.trim()).filter(|s| *s != here).map(String::from);
    (best, def, here.to_string())
}

/// A few numbered lines that show why a chunk matched: its definition line and its two best-matching lines.
pub fn excerpt(text: &str, start: i64, query: &str, exact: &[String]) -> Vec<(i64, String)> {
    let lines: Vec<&str> = text.split('\n').collect();
    let sc = line_scores(&lines, query, exact);
    let mut top: Vec<usize> = (0..lines.len()).filter(|&i| sc[i] > 0.0).collect();
    top.sort_by(|&a, &b| sc[b].total_cmp(&sc[a]).then(a.cmp(&b)));
    top.truncate(2);
    if top.is_empty() {
        top.push(first_text(&lines));
    }
    let lo = top.iter().copied().min().unwrap_or(0);
    let sym = (0..=lo.min(lines.len().saturating_sub(1))).rev().find(|&j| is_symbol(lines[j]));
    let mut keep: Vec<usize> = top.into_iter().chain(sym).collect();
    keep.sort_unstable();
    keep.dedup();
    keep.into_iter().map(|j| (start + j as i64, lines.get(j).map(|l| l.chars().take(120).collect()).unwrap_or_default())).collect()
}

fn lower_char(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

fn find_from(hay: &[char], needle: &[char], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(from.min(hay.len()));
    }
    (from..=hay.len().checked_sub(needle.len())?).find(|&i| hay[i..i + needle.len()] == *needle)
}

/// A window of the text around the first term, with the spans of every term in it (character offsets).
pub fn snippet(text: &str, terms: &[String], width: usize) -> (String, Vec<[usize; 2]>) {
    let flat: Vec<char> = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().collect();
    let low: Vec<char> = flat.iter().map(|c| lower_char(*c)).collect();
    let tl: Vec<Vec<char>> = terms.iter().map(|t| t.chars().map(lower_char).collect()).collect();
    let pos = tl.iter().filter_map(|t| find_from(&low, t, 0)).min().unwrap_or(0);
    let mut start = pos.saturating_sub(60);
    if start > 0 {
        if let Some(sp) = find_from(&flat, &[' '], start) {
            if sp < pos {
                start = sp + 1;
            }
        }
    }
    let end = (start + width).min(flat.len());
    let mut snip: String = flat[start.min(flat.len())..end].iter().collect();
    if start > 0 {
        snip = format!("…{snip}");
    }
    if start + width < flat.len() {
        snip.push('…');
    }
    let sl: Vec<char> = snip.chars().map(lower_char).collect();
    let mut hl = Vec::new();
    for t in &tl {
        if t.is_empty() {
            continue;
        }
        let mut i = find_from(&sl, t, 0);
        while let Some(at) = i {
            hl.push([at, at + t.len()]);
            i = find_from(&sl, t, at + t.len());
        }
    }
    hl.sort();
    (snip, hl)
}

/// difflib's SequenceMatcher(None, a, b).ratio(), with its automatic junk rule.
pub fn ratio(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
    for (j, c) in b.iter().enumerate() {
        b2j.entry(*c).or_default().push(j);
    }
    if b.len() >= 200 {
        let ntest = b.len() / 100 + 1;
        b2j.retain(|_, v| v.len() <= ntest);
    }
    let longest = |alo: usize, ahi: usize, blo: usize, bhi: usize| -> (usize, usize, usize) {
        let (mut bi, mut bj, mut bs) = (alo, blo, 0usize);
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for i in alo..ahi {
            let mut next: HashMap<usize, usize> = HashMap::new();
            if let Some(js) = b2j.get(&a[i]) {
                for &j in js {
                    if j < blo {
                        continue;
                    }
                    if j >= bhi {
                        break;
                    }
                    let k = j.checked_sub(1).and_then(|p| j2len.get(&p)).copied().unwrap_or(0) + 1;
                    next.insert(j, k);
                    if k > bs {
                        bi = i + 1 - k;
                        bj = j + 1 - k;
                        bs = k;
                    }
                }
            }
            j2len = next;
        }
        while bi > alo && bj > blo && a[bi - 1] == b[bj - 1] {
            bi -= 1;
            bj -= 1;
            bs += 1;
        }
        while bi + bs < ahi && bj + bs < bhi && a[bi + bs] == b[bj + bs] {
            bs += 1;
        }
        (bi, bj, bs)
    };
    let mut queue = vec![(0, a.len(), 0, b.len())];
    let mut matched = 0;
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = longest(alo, ahi, blo, bhi);
        if k > 0 {
            matched += k;
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    2.0 * matched as f64 / (a.len() + b.len()) as f64
}

fn strip_ellipsis(s: &str) -> &str {
    s.trim_matches(|c| c == ' ' || c == '…')
}

fn cut(s: &str, n: usize) -> String {
    if s.chars().count() > n { format!("{}…", s.chars().take(n).collect::<String>()) } else { s.to_string() }
}

/// Where a near-copy `b` of `a` is, told by the first folder (or the file) where their paths part:
/// `prod/x.tf`, `qa-us/x.tf` gives `qa-us/`.
fn copy_label(a: &str, b: &str) -> String {
    let (pa, pb): (Vec<&str>, Vec<&str>) = (a.split('/').collect(), b.split('/').collect());
    let at = pa.iter().zip(&pb).take_while(|(x, y)| x == y).count();
    match pb.get(at) {
        Some(seg) if at + 1 < pb.len() => format!("{seg}/"),
        Some(seg) => (*seg).to_string(),
        None => b.to_string(),
    }
}

/// A main-checkout code hit in another copy of its file (`text`): the line of its matched line, found by its text
/// after its definition line when it has one, and its excerpt lines that are still there, renumbered. Of several
/// such lines (`return self` in each class), the one nearest the hit's old line. None when the matched line is not
/// in the copy.
fn relocate(text: &str, x: &Value) -> Option<(i64, Vec<(i64, String)>)> {
    let lines: Vec<&str> = text.split('\n').collect();
    let old = x["focus_line"].as_i64().unwrap_or(1).max(1) as usize - 1;
    let all = |want: &str, from: usize| -> Vec<usize> {
        let w = want.trim();
        if w.is_empty() { Vec::new() } else { (from..lines.len()).filter(|&i| lines[i].trim() == w).collect() }
    };
    let nearest = |v: Vec<usize>| v.into_iter().min_by_key(|&i| i.abs_diff(old));
    let focus = x["focus"].as_str().unwrap_or("");
    let def = x["definition"].as_str().unwrap_or("");
    // the focus line after the definition line nearest the old line, else the focus line nearest it
    let at = nearest(all(def, 0))
        .and_then(|d| all(focus, d).into_iter().next())
        .or_else(|| nearest(all(focus, 0)))?;
    let shift = at as i64 - old as i64;
    let excerpt = x["excerpt"].as_array().map(|a| a.iter().filter_map(|e| {
        let (n, t) = (e.get(0)?.as_i64()?, e.get(1)?.as_str()?);
        let i = (n + shift - 1) as usize;
        (lines.get(i).is_some_and(|l| l.trim_end() == t.trim_end())).then(|| (n + shift, t.to_string()))
            .or_else(|| nearest(all(t, 0)).map(|i| (i as i64 + 1, t.to_string())))
    }).collect()).unwrap_or_default();
    Some((at as i64 + 1, excerpt))
}

/// The name of the definition that line `at` of `lines` sits in: the nearest line above it at a smaller indent that
/// opens a class, impl, function or the like. None at the top level.
pub(crate) fn parent_name(lines: &[&str], at: usize) -> Option<String> {
    let mut need = indent(lines.get(at)?);
    for l in lines[..at].iter().rev() {
        let t = l.trim();
        if need == 0 {
            return None;
        }
        if t.is_empty() || t.starts_with([')', ']', '}']) || is_comment(l) || t.starts_with('@') {
            continue;
        }
        let i = indent(l);
        if i >= need {
            continue;
        }
        if let Some(m) = CLASS.captures(l) {
            return Some(m[1].to_string());
        }
        if let Some(n) = defined_names(l).into_iter().next().filter(|_| is_symbol(l)) {
            return Some(n);
        }
        need = i;
    }
    None
}

/// The line (0-based) of `lines` that defines `name`. Of several (`__init__` in each class, `fn new` in each impl):
/// those in the definition `parent` when it is given and one is, then the one nearest line `near`.
pub(crate) fn def_line(lines: &[&str], name: &str, near: usize, parent: Option<&Option<String>>) -> Option<usize> {
    let all: Vec<usize> = (0..lines.len()).filter(|&i| defined_names(lines[i]).iter().any(|d| d == name)).collect();
    let inside: Vec<usize> = match parent {
        Some(p) => all.iter().copied().filter(|&i| parent_name(lines, i) == *p).collect(),
        None => Vec::new(),
    };
    (if inside.is_empty() { all } else { inside }).into_iter().min_by_key(|&i| i.abs_diff(near))
}

/// `relocate` by the name that the hit defines (on its matched line, else its definition line): the line of the
/// copy that defines that name, when the matched line itself changed. `orig`: the file that the hit's line numbers
/// are of, when it can be read. Of several lines that define the name, the one in the same class as in `orig`, then
/// the one nearest the hit's old line.
fn relocate_by_name(text: &str, x: &Value, orig: Option<&str>) -> Option<(i64, Vec<(i64, String)>)> {
    let names: Vec<String> = [x["focus"].as_str().unwrap_or(""), x["definition"].as_str().unwrap_or("")].iter()
        .flat_map(|l| defined_names(l)).collect();
    let old = x["focus_line"].as_i64().unwrap_or(1).max(1) as usize - 1;
    let lines: Vec<&str> = text.split('\n').collect();
    let orig: Vec<&str> = orig.map(|o| o.split('\n').collect()).unwrap_or_default();
    names.iter().find_map(|n| {
        let parent = def_line(&orig, n, old, None).map(|i| parent_name(&orig, i));
        def_line(&lines, n, old, parent.as_ref())
            .map(|i| (i as i64 + 1, vec![(i as i64 + 1, lines[i].chars().take(120).collect())]))
    })
}

/// Words of a query that say it is about code or infrastructure: with one of these in a repo, the code hits are
/// interleaved with the session hits rather than ranked below them.
static CODE_NOUNS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    "terraform workspace workspaces grant grants permission permissions config configs yaml yml function functions \
     class method module script endpoint bucket catalog warehouse standardizer rubric hotkey panel struct enum \
     constant constants test fixture"
        .split_whitespace().collect()
});

/// Whether a code hit names a code name of the query on its matched line or its definition, or is a file whose
/// name (with its extension) the query holds.
fn names_of_query(x: &Value, query: &str) -> bool {
    if !x["id"].as_str().is_some_and(|i| i.starts_with("code:")) {
        return false;
    }
    let f = format!("{} {}", x["definition"].as_str().unwrap_or(""), x["focus"].as_str().unwrap_or(""));
    let file = x["path"].as_str().unwrap_or("").rsplit('/').next().unwrap_or("").to_lowercase();
    long_names(query).iter().any(|n| has_name_loose(&f, n))
        || (file.contains('.') && file.len() >= 5 && query.to_lowercase().contains(&file))
}

/// The code names of a query of 4 characters or more (`PRs` is a word, not a name to move hits for).
fn long_names(query: &str) -> Vec<String> {
    code_names(query).into_iter().filter(|n| n.trim_start_matches('_').chars().count() >= 4).collect()
}

/// Whether a code hit's definition (or its matched line, when that is the definition) defines a code name of the
/// query, case and underscores aside, or (in a short query) a name made of neighbouring query words.
fn defines_query_name(x: &Value, query: &str) -> bool {
    if !x["id"].as_str().is_some_and(|i| i.starts_with("code:")) {
        return false;
    }
    let d = [x["definition"].as_str().unwrap_or(""), x["focus"].as_str().unwrap_or("")].iter()
        .flat_map(|l| defined_names(l)).collect::<Vec<_>>();
    let qwords = plain_words(query);
    let norm = |s: &str| s.chars().filter(|c| *c != '_').flat_map(char::to_lowercase).collect::<String>();
    long_names(query).iter().any(|n| d.iter().any(|x| norm(x) == norm(n)))
        || (qwords.len() <= SHORT_QUERY && d.iter().any(|n| compound_of(n, &qwords)))
}

/// A query of at most this many words can name a definition by its words (`wall top`: WALL_TOP). In a longer
/// question, neighbouring words name one by chance (`journal table`, `entity override`).
const SHORT_QUERY: usize = 4;

static CLASS: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^\s*(?:export\s+)?(?:pub(?:\([^)]*\))?\s+)?(?:abstract\s+)?(?:class|struct|interface|impl|trait|module)\s+([A-Za-z_]\w*)")
        .expect("regex")
});

/// The class that a code hit's matched line or definition opens, when the query names it.
fn query_class(x: &Value, query: &str) -> Option<String> {
    let names = long_names(query);
    [x["focus"].as_str().unwrap_or(""), x["definition"].as_str().unwrap_or("")].iter()
        .filter_map(|l| CLASS.captures(l).map(|m| m[1].to_string()))
        .find(|c| names.iter().any(|n| n == c))
}

/// In `lines` (numbered from `first`), which start at the line of class `class`: the line of the method that a query
/// word names, the word nearest the class name in the query first. The class ends at the next line at the left
/// margin that opens a symbol.
pub fn method_line(lines: &[&str], first: i64, class: &str, query: &str) -> Option<(i64, String)> {
    let words = plain_words(query);
    let at = words.iter().position(|w| *w == class.to_lowercase()).unwrap_or(0);
    let mut want: Vec<(usize, &String)> = words.iter().enumerate()
        .filter(|(_, w)| w.len() >= 3 && !STOP.contains(w.as_str()) && **w != class.to_lowercase())
        .map(|(i, w)| (i.abs_diff(at), w)).collect();
    want.sort();
    let mut found: HashMap<String, (i64, String)> = HashMap::new();
    for (i, l) in lines.iter().enumerate() {
        if i > 0 && !l.starts_with(char::is_whitespace) && is_symbol(l) {
            break;
        }
        if let Some(m) = SYMBOL.captures(l).filter(|_| i > 0 && is_symbol(l)) {
            let name = m[1].rsplit('.').next().unwrap_or("").trim_start_matches('_').to_lowercase();
            found.entry(name).or_insert((first + i as i64, l.trim().to_string()));
        }
    }
    want.into_iter().find_map(|(_, w)| found.get(w.as_str()).cloned())
}

/// The top folder of the git checkout that holds `cwd`: the nearest folder with a `.git` folder or file, below
/// `home`.
pub fn checkout_of(cwd: &str, home: &str) -> Option<String> {
    let mut q = Some(Path::new(cwd));
    while let Some(dir) = q {
        if dir.join(".git").exists() {
            return Some(dir.to_string_lossy().into_owned());
        }
        if dir == Path::new(home) {
            return None;
        }
        q = dir.parent();
    }
    None
}

/// Removes the excerpt lines of every code hit after the first `n` code hits.
pub fn keep_excerpts(results: &mut [Value], n: usize) {
    for x in results.iter_mut().filter(|x| x["id"].as_str().is_some_and(|i| i.starts_with("code:"))).skip(n) {
        if let Some(o) = x.as_object_mut() {
            o.remove("excerpt");
        }
    }
}

/// Runs `cmd` with its stdout captured (at most 4 MiB) and kills it at `deadline`. Returns whether it exited with
/// success, and what it wrote before it exited or was killed. None when it cannot start.
fn run_until(mut cmd: std::process::Command, deadline: std::time::Instant) -> Option<(bool, Vec<u8>)> {
    use std::io::Read;
    let mut child = cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn().ok()?;
    // the reader keeps what it has read in `buf`: a child of a killed process can hold the pipe open, so the
    // reader may never reach the end
    let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let done = child.stdout.take().map(|mut o| {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let b = buf.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 64 * 1024];
            while let Ok(n) = o.read(&mut chunk) {
                let mut g = b.lock().unwrap_or_else(|e| e.into_inner());
                if n == 0 || g.len() + n > 4 << 20 {
                    break;
                }
                g.extend_from_slice(&chunk[..n]);
            }
            let _ = tx.send(());
        });
        rx
    });
    let mut status = None;
    while std::time::Instant::now() < deadline {
        match child.try_wait() {
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(2)),
            Ok(Some(s)) => {
                status = Some(s);
                break;
            }
            Err(_) => break,
        }
    }
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    if let Some(rx) = done {
        let _ = rx.recv_timeout(std::time::Duration::from_millis(200));
    }
    let text = std::mem::take(&mut *buf.lock().unwrap_or_else(|e| e.into_inner()));
    Some((status.is_some_and(|s| s.success()), text))
}

/// The time stamp of a checkout's git state: the mtimes of its HEAD and its index file. A commit, a checkout, or
/// `git add` changes it. An edit of a tracked file does not.
fn git_stamp(checkout: &str) -> Option<(std::time::SystemTime, std::time::SystemTime)> {
    let dot = Path::new(checkout).join(".git");
    let dir = if dot.is_file() {
        let t = std::fs::read_to_string(&dot).ok()?;
        let gd = std::path::PathBuf::from(t.split_once("gitdir:")?.1.trim());
        if gd.is_absolute() { gd } else { Path::new(checkout).join(gd) }
    } else {
        dot
    };
    let m = |f: &str| std::fs::metadata(dir.join(f)).and_then(|m| m.modified()).ok();
    Some((m("HEAD")?, m("index").unwrap_or(std::time::UNIX_EPOCH)))
}

/// Files that differ in a checkout that the index does not hold: what differs from the indexed commit `head` (or,
/// when the checkout lacks that commit, from its own HEAD), and untracked files. Returns relative paths, the most
/// recently changed first, at most `cap`.
///
/// The git commands share a deadline of LIVE_MS. When they run out of time, the files found so far are used. The
/// list is cached for each checkout and `head` while the checkout's git stamp holds, for at most CHANGED_TTL. So a
/// tracked file that is edited for the first time can take up to CHANGED_TTL to appear.
fn changed_files(checkout: &str, head: &str, cap: usize) -> Vec<String> {
    type Cached = (std::time::Instant, Option<(std::time::SystemTime, std::time::SystemTime)>, Vec<String>);
    static CACHE: LazyLock<std::sync::Mutex<HashMap<(String, String), Cached>>> = LazyLock::new(Default::default);
    let key = (checkout.to_string(), head.to_string());
    let stamp = git_stamp(checkout);
    if let Some((at, s, files)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(&key)
        && at.elapsed() < CHANGED_TTL && *s == stamp && stamp.is_some() {
        return files.iter().take(cap).cloned().collect();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(LIVE_MS);
    let git = |args: &[&str]| -> Option<Vec<String>> {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(checkout).args(args);
        let (_, out) = run_until(cmd, deadline).filter(|x| x.0)?;
        Some(String::from_utf8_lossy(&out).lines().filter(|l| !l.is_empty()).map(String::from).collect())
    };
    let mut out = (!head.is_empty()).then(|| git(&["diff", "--name-only", "--no-renames", head])).flatten()
        .or_else(|| git(&["diff", "--name-only", "--no-renames", "HEAD"])).unwrap_or_default();
    out.extend(git(&["ls-files", "--others", "--exclude-standard"]).unwrap_or_default());
    out.sort();
    out.dedup();
    let mtime = |rel: &str| std::fs::metadata(Path::new(checkout).join(rel)).and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
    let mut dated: Vec<(std::time::SystemTime, String)> = out.into_iter().map(|r| (mtime(&r), r)).collect();
    dated.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let files: Vec<String> = dated.into_iter().map(|x| x.1).take(LIVE_FILES).collect();
    let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if g.len() > 32 {
        g.clear();
    }
    g.insert(key, (std::time::Instant::now(), stamp, files.clone()));
    files.into_iter().take(cap).collect()
}

/// Lines of `files` (relative to `checkout`) that define a name of `names` or use it, as hits marked `live`: the
/// definitions first, at most `max`.
pub fn scan_names(checkout: &str, files: &[String], names: &[String], max: usize) -> Vec<Value> {
    let (mut defs, mut uses) = (Vec::new(), Vec::new());
    for rel in files {
        let abs = Path::new(checkout).join(rel);
        if std::fs::metadata(&abs).map(|m| !m.is_file() || m.len() > 512 * 1024).unwrap_or(true) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&abs) else { continue };
        for (i, l) in text.split('\n').enumerate() {
            if !names.iter().any(|n| has_name_loose(l, n)) {
                continue;
            }
            let defines = defined_names(l).iter().any(|d| names.iter().any(|n| d.trim_start_matches('_') == n.trim_start_matches('_')));
            let abs = abs.to_string_lossy().into_owned();
            let hit = json!({"id": format!("file:{abs}"), "kind": "file", "path": abs, "focus_line": i + 1, "line": i + 1,
                             "focus": l.trim().chars().take(160).collect::<String>(), "live": true});
            if defines { defs.push(hit) } else if uses.len() < max { uses.push(hit) }
        }
    }
    defs.into_iter().chain(uses).take(max).collect()
}

/// Query tokens that `git grep` looks for in a repo that the index does not hold: its code names and its numbers of
/// 3 digits or more (`1301`).
pub fn grep_tokens(query: &str) -> Vec<String> {
    let mut out = long_names(query);
    out.extend(query.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| w.len() >= 3 && w.chars().all(|c| c.is_ascii_digit()))
        .map(String::from));
    out.dedup();
    out.truncate(6);
    out
}

/// `git grep` in `root` for whole-word `tokens`, at most 3 lines a file, stopped after GREP_MS. The best `max`
/// lines as hits: lines with more of the tokens first, then a line that defines one, then files outside tests.
pub fn git_grep(root: &str, tokens: &[String], max: usize) -> Vec<Value> {
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut cmd = std::process::Command::new("git");
    cmd.args(["-C", root, "grep", "-n", "-I", "-w", "-F", "--max-count=3"]);
    for t in tokens {
        cmd.arg("-e").arg(t);
    }
    // git grep exits with 1 when nothing matches, and a killed grep's lines are still worth showing
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(GREP_MS);
    let Some((_, text)) = run_until(cmd, deadline) else { return Vec::new() };
    let mut rows: Vec<(bool, bool, usize, bool, String, usize, String)> = String::from_utf8_lossy(&text).lines().filter_map(|l| {
        let mut p = l.splitn(3, ':');
        let (path, n, line) = (p.next()?, p.next()?.parse::<usize>().ok()?, p.next()?);
        let hits = tokens.iter().filter(|t| has_name(line, t)).count();
        // a name defined, or a number given to a name (`CURRENT_JOB_TITLE = 1301`)
        let defines = defined_names(line).iter().any(|d| tokens.iter().any(|t| t == d))
            || tokens.iter().any(|t| t.starts_with(|c: char| c.is_ascii_digit())
                && [format!("= {t}"), format!("=> {t}"), format!("={t}")].iter().any(|a| line.contains(a.as_str())));
        let data = DATA_FILE.is_match(path);
        Some((defines, data, hits, super::code::TESTY.is_match(path), path.to_string(), n, line.trim().chars().take(160).collect()))
    }).collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(b.2.cmp(&a.2)).then(a.3.cmp(&b.3)));
    rows.into_iter().take(max).map(|(_, _, _, _, path, n, line)| {
        let abs = Path::new(root).join(&path).to_string_lossy().into_owned();
        json!({"id": format!("file:{abs}"), "kind": "file", "path": abs, "focus_line": n, "line": n, "focus": line})
    }).collect()
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Of numbered lines in order, the definition around line `focus` when it opens before `chunk` (the first line of
/// the hit's chunk) and no symbol opens between: the nearest line above that opens a symbol at a smaller indent.
pub fn enclosing(lines: &[(i64, String)], focus: i64, chunk: i64) -> Option<(i64, String)> {
    let at = lines.iter().position(|x| x.0 == focus)?;
    let mut need = indent(&lines[at].1);
    if need == 0 {
        return None;
    }
    for (n, l) in lines[..at].iter().rev() {
        let t = l.trim();
        if t.is_empty() || t.starts_with([')', ']', '}']) || is_comment(l) {
            continue;
        }
        let i = indent(l);
        if i < need && is_symbol(l) {
            return (*n < chunk).then(|| (*n, l.clone()));
        }
        if i < need {
            // a statement at a smaller indent (`if x:`): the definition opens above it, at a smaller indent still
            need = i;
            if need == 0 {
                return None;
            }
        }
    }
    None
}

static PROPER: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#""([^"]{4,80})"|\b([A-Z][a-z]+(?:[ ]+[A-Z][a-z]+){1,4})\b"#).expect("regex")
});

/// A proper name in a query: a quoted phrase of 2 words or more, or 2 to 5 capitalized words in a row (3 or more
/// when they start the query, where the first word may be capitalized only because it starts the sentence).
pub fn proper_name(query: &str) -> Option<String> {
    PROPER.captures_iter(query).find_map(|m| {
        if let Some(q) = m.get(1) {
            return q.as_str().trim().contains(' ').then(|| q.as_str().trim().to_string());
        }
        let n = m.get(2)?;
        let words = n.as_str().split_whitespace().count();
        (words >= if n.start() == 0 { 3 } else { 2 }).then(|| n.as_str().to_string())
    })
}

/// Languages that a query can name, and the file extensions of each.
const LANGUAGES: [(&str, &[&str]); 12] = [
    ("ruby", &["rb", "rake", "erb"]), ("rails", &["rb", "erb"]), ("python", &["py"]), ("rust", &["rs"]),
    ("swift", &["swift"]), ("typescript", &["ts", "tsx"]), ("javascript", &["js", "jsx", "mjs"]), ("golang", &["go"]),
    ("kotlin", &["kt"]), ("java", &["java"]), ("terraform", &["tf"]), ("scala", &["scala"]),
];

/// The first language of LANGUAGES that is a word of the query.
pub fn query_language(query: &str) -> Option<(&'static str, &'static [&'static str])> {
    let words = plain_words(query);
    LANGUAGES.iter().find(|(l, _)| words.iter().any(|w| w == l)).copied()
}

/// A query that is one code name and nothing else: an exact-name lookup.
fn one_name(query: &str) -> bool {
    let q = query.trim();
    !q.contains(char::is_whitespace) && code_names(q).len() == 1
}

/// For a search of every kind and of code: the code hits that define a code name of the query come first (for a
/// one-name query, one per file and up to 4; else up to 2), then those that name one (on their matched line or
/// definition) or whose file the query names, at most two moved hits in all unless more define the name. With
/// none, a query with a code noun in an indexed repo gets code and other hits in turn, code first. `in_repo`: the
/// scope is an indexed repo.
pub fn code_first(results: Vec<Value>, query: &str, in_repo: bool) -> Vec<Value> {
    let is_code = |x: &Value| x["id"].as_str().is_some_and(|i| i.starts_with("code:"));
    let single = one_name(query);
    let mut files: HashSet<String> = HashSet::new();
    let defining: Vec<usize> = (0..results.len())
        .filter(|&i| defines_query_name(&results[i], query))
        .filter(|&i| !single || files.insert(results[i]["path"].as_str().unwrap_or("").to_string()))
        .take(if single { 4 } else { 2 }).collect();
    let naming = (0..results.len()).filter(|&i| !defining.contains(&i) && names_of_query(&results[i], query))
        .take(2usize.saturating_sub(defining.len()));
    let top: Vec<usize> = defining.iter().copied().chain(naming).collect();
    if !top.is_empty() {
        let mut out: Vec<Value> = top.iter().map(|&i| results[i].clone()).collect();
        out.extend(results.into_iter().enumerate().filter(|(i, _)| !top.contains(i)).map(|x| x.1));
        return out;
    }
    let low = query.to_lowercase();
    let nouns = low.split(|c: char| !c.is_alphanumeric()).any(|w| CODE_NOUNS.contains(w));
    if !(in_repo && nouns) {
        return results;
    }
    let (code, other): (Vec<Value>, Vec<Value>) = results.into_iter().partition(|x| is_code(x));
    let (mut a, mut b) = (code.into_iter(), other.into_iter());
    let mut out = Vec::new();
    loop {
        match (a.next(), b.next()) {
            (None, None) => break,
            (x, y) => out.extend(x.into_iter().chain(y)),
        }
    }
    out
}

/// Grep-sized result lines: what an agent re-reads on every later turn, so only what it needs to act on.
pub fn result_lines(results: &[Value], cwd: Option<&str>, home: &str) -> String {
    let cwd = cwd.map(|c| c.trim_end_matches('/')).filter(|c| !c.is_empty());
    let s = |x: &Value, k: &str| x.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let mut out = Vec::new();
    for x in results {
        let mut path = s(x, "path");
        if let Some(c) = cwd.filter(|c| path.starts_with(&format!("{c}/"))) {
            path = path[c.len() + 1..].to_string();
        } else if path.starts_with(&format!("{home}/")) {
            path = format!("~{}", &path[home.len()..]);
        }
        let flat = s(x, "snippet").split_whitespace().collect::<Vec<_>>().join(" ");
        let mut snip = cut(strip_ellipsis(&flat), 140);
        let id = x.get("id").map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).unwrap_or_default();
        let kind = Some(s(x, "kind")).filter(|k| !k.is_empty()).unwrap_or_else(|| id.split(':').next().unwrap_or("").to_string());
        let where_ = if kind == "session" {
            let sub = Some(s(x, "subtitle")).filter(|v| !v.is_empty()).unwrap_or_else(|| s(x, "updated"));
            format!("session \"{}\" ({sub})", s(x, "title"))
        } else if kind == "doc" {
            let url = s(x, "url");
            format!("\"{}\" ({}){}", s(x, "title"), s(x, "subtitle"), if url.is_empty() { String::new() } else { format!(" {url}") })
        } else {
            let line = x.get("focus_line").filter(|v| !v.is_null() && v.as_i64() != Some(0))
                .or_else(|| x.get("line").filter(|v| !v.is_null() && v.as_i64() != Some(0)));
            let mut w = if path.is_empty() {
                s(x, "title")
            } else {
                format!("{path}{}", line.map(|l| format!(":{l}")).unwrap_or_default())
            };
            if x.get("stale").and_then(Value::as_bool) == Some(true) {
                w += " (edited since indexed)";
            }
            if x.get("own_differs").and_then(Value::as_bool) == Some(true) {
                w += " (main checkout; differs in your worktree)";
            }
            if x.get("not_in_checkout").and_then(Value::as_bool) == Some(true) {
                w += " (main checkout; not in yours)";
            }
            if x.get("live").and_then(Value::as_bool) == Some(true) {
                w += " (your checkout, not indexed yet)";
            }
            if let Some(b) = x.get("branch").and_then(Value::as_str).filter(|b| !b.is_empty()) {
                w += &format!(" (branch {b})");
            }
            let also: Vec<&str> = x.get("also_in").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if !also.is_empty() {
                w += &format!(" (near-copies also in {})", also.join(", "));
            }
            let focus = s(x, "focus");
            if !focus.is_empty() {
                let def = Some(s(x, "enclosing")).filter(|e| !e.is_empty()).unwrap_or_else(|| s(x, "definition"));
                snip = format!("{}{}", if def.is_empty() { String::new() } else { format!("{}  ▸ ", cut(&def, 90)) }, cut(&focus, 140));
            }
            w
        };
        out.push(format!("{where_}  {snip}  [{id}]").replace("    ", "  "));
        if let Some(ex) = x.get("excerpt").and_then(Value::as_array) {
            for e in ex {
                let n = e.get(0).map(|v| v.to_string()).unwrap_or_default();
                let t = e.get(1).and_then(Value::as_str).unwrap_or("");
                out.push(format!("    {n}│ {}", t.trim_end()));
            }
        }
    }
    out.join("\n")
}

impl Index {
    fn worktree_paths(&self) -> Vec<(String, String)> {
        self.db.read(|c| c.prepare("SELECT path, coalesce(repo, '') FROM worktrees")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).unwrap_or_default()
    }

    /// Sessions still being written in the agent's folder are left out: the calling agent's own conversation
    /// matches its own question best, but holds nothing it does not already know.
    fn without_live_sessions(&self, results: Vec<Value>, cwd: &str) -> Vec<Value> {
        if cwd.is_empty() || !results.iter().any(|x| x["id"].as_str().is_some_and(|i| i.starts_with("session:"))) {
            return results;
        }
        let live: HashSet<String> = self.live_sessions(cwd).into_iter().map(|x| x.sid).collect();
        results.into_iter().filter(|x| !x["id"].as_str().and_then(|i| i.strip_prefix("session:")).is_some_and(|s| live.contains(s))).collect()
    }

    /// The sessions in `cwd`, or in a folder inside it or around it, whose transcript changed in the last
    /// LIVE_SECONDS: the conversations that agents are having there now. A memory file is not a conversation: one
    /// saved a minute ago must still be found.
    pub(crate) fn live_sessions(&self, cwd: &str) -> Vec<Live> {
        let cwd = cwd.trim_end_matches('/');
        if cwd.is_empty() {
            return Vec::new();
        }
        let rows: Vec<(String, String, String)> = self.db.read(|c| {
            c.prepare("SELECT id, coalesce(project, ''), coalesce(path, '') FROM sessions WHERE project IS NOT NULL AND path IS NOT NULL \
                       AND id NOT LIKE 'claude:memory/%'")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()
        }).unwrap_or_default();
        let now = store::now();
        rows.into_iter().filter_map(|(sid, project, path)| {
            let p = project.trim_end_matches('/');
            let near = !p.is_empty() && (cwd == p || cwd.starts_with(&format!("{p}/")) || p.starts_with(&format!("{cwd}/")));
            let t = near.then(|| std::fs::metadata(&path).ok().map(|m| crate::files::mtime_of(&m))).flatten()?;
            (now - t < LIVE_SECONDS).then(|| Live { sid, project: p.to_string(), path, mtime: t })
        }).collect()
    }

    /// An agent working in a linked worktree sees a main-checkout hit at its own copy of the file, when that copy is
    /// the same (the index holds a worktree's files only where they differ). In a changed copy the hit is found
    /// again by its line, else by the name that it defines. `live`: the agent's checkout and the indexed root, for
    /// a checkout that the index does not hold (a new worktree, or another clone): each of its files may differ.
    fn to_own_checkout(&self, results: &mut [Value], cwd: &str, live: Option<(&str, &str)>) {
        if cwd.is_empty() {
            return;
        }
        let (wt, root, changed) = match live {
            Some((wt, root)) => (wt.to_string(), root.to_string(), None),
            None => {
                let Some((wt, root)) = self.worktree_paths().into_iter().find(|(w, _)| cwd == w || cwd.starts_with(&format!("{w}/")))
                    else { return };
                let changed: HashSet<String> = self.db.read(|c| {
                    c.prepare("SELECT path FROM checkout_files WHERE repo=? AND wt=?")?
                        .query_map([&root, &wt], |r| r.get(0))?.collect()
                }).unwrap_or_default();
                (wt, root, Some(changed))
            }
        };
        for x in results.iter_mut() {
            let path = x["path"].as_str().unwrap_or("").to_string();
            if !x["id"].as_str().unwrap_or("").starts_with("code:") {
                continue;
            }
            let Some(rel) = path.strip_prefix(&format!("{root}/")) else { continue };
            let mine = Path::new(&wt).join(rel);
            if changed.as_ref().is_none_or(|c| c.contains(rel)) {
                if live.is_some() && !mine.is_file() {
                    x["not_in_checkout"] = json!(true);
                    continue;
                }
                let orig = std::fs::read_to_string(&path).ok();
                match std::fs::read_to_string(&mine).ok().and_then(|t| relocate(&t, x).or_else(|| relocate_by_name(&t, x, orig.as_deref()))) {
                    Some((line, excerpt)) => {
                        x["path"] = json!(mine.to_string_lossy());
                        x["focus_line"] = json!(line);
                        x["line"] = json!(line);
                        x["excerpt"] = json!(excerpt);
                        if let Some(o) = x.as_object_mut() {
                            o.remove("enclosing");
                        }
                    }
                    None => x["own_differs"] = json!(true),
                }
            } else if mine.is_file() {
                x["path"] = json!(mine.to_string_lossy());
            }
        }
    }

    /// A code hit on the line of a class that the query names, with a query word that names one of its methods
    /// (`RecordModel read`), moves to that method's line and chunk.
    fn to_named_method(&self, results: &mut [Value], query: &str) {
        for x in results.iter_mut().filter(|x| x["id"].as_str().is_some_and(|i| i.starts_with("code:"))).take(4) {
            let Some(class) = query_class(x, query) else { continue };
            let Some(cid) = x["id"].as_str().and_then(|i| i[5..].parse::<i64>().ok()) else { continue };
            let rows: Vec<(i64, i64, String)> = self.db.read(|c| {
                c.prepare("SELECT b.id, b.start, coalesce(b.text, '') FROM code_chunks a JOIN code_chunks b ON b.repo=a.repo \
                           AND b.path=a.path AND coalesce(b.wt, '')=coalesce(a.wt, '') AND b.start>=a.start WHERE a.id=? \
                           ORDER BY b.start LIMIT 60")?
                    .query_map([cid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()
            }).unwrap_or_default();
            let mut numbered: Vec<(i64, i64, String)> = Vec::new();
            for (id, start, text) in &rows {
                for (k, l) in text.split('\n').enumerate() {
                    let n = start + k as i64;
                    if numbered.last().is_none_or(|p| n > p.1) {
                        numbered.push((*id, n, l.to_string()));
                    }
                }
            }
            let Some(at) = numbered.iter().position(|(_, _, l)| CLASS.captures(l).is_some_and(|m| m[1] == class)) else { continue };
            let lines: Vec<&str> = numbered[at..].iter().map(|x| x.2.as_str()).collect();
            let Some((line, text)) = method_line(&lines, numbered[at].1, &class, query) else { continue };
            let Some(chunk) = numbered.iter().find(|x| x.1 == line).map(|x| x.0) else { continue };
            x["id"] = json!(format!("code:{chunk}"));
            x["definition"] = json!(numbered[at].2.trim());
            x["focus"] = json!(text);
            x["focus_line"] = json!(line);
            x["line"] = json!(line);
            x["chunk_line"] = json!(numbered.iter().filter(|x| x.0 == chunk).map(|x| x.1).min().unwrap_or(line));
            x["excerpt"] = json!([[line, numbered.iter().find(|x| x.1 == line).map(|x| x.2.clone()).unwrap_or_default()]]);
        }
    }

    /// Whether the index holds a file with one of `exts` in one of the repos `roots`.
    fn has_extension(&self, roots: &std::collections::BTreeSet<String>, exts: &[&str]) -> bool {
        roots.iter().any(|r| exts.iter().any(|e| self.db.read(|c| {
            c.query_row("SELECT EXISTS(SELECT 1 FROM code_chunks WHERE repo=? AND path LIKE ?)", [r.as_str(), &format!("%.{e}")], |x| x.get::<_, bool>(0))
        }).unwrap_or(true)))
    }

    /// Notes, for each code name of the query that no hit defines, where another indexed repo defines it
    /// (`_log_frequency_stats is defined in data-pipe, not in this repo:`) and the line that defines it.
    ///
    /// Runs only in a `lone` auto scope. A named scope hides the repos outside it, so it gets no note. The other
    /// repo is outside the scope, so `read` refuses its ids: the note gives the file and line, not an id.
    ///
    /// The lookup uses the code word index and the chunk text. It does not run a second search, so it embeds
    /// nothing.
    fn defined_elsewhere(&self, hits: &[Value], query: &str, scope: Option<&Scope>) -> Vec<String> {
        let Some(roots) = scope.filter(|s| s.lone).and_then(|s| s.repos.as_ref()).filter(|r| !r.is_empty()) else { return Vec::new() };
        let norm = |s: &str| s.trim_start_matches('_').to_string();
        let defined = |x: &Value, n: &str| [x["definition"].as_str().unwrap_or(""), x["focus"].as_str().unwrap_or("")].iter()
            .any(|l| defined_names(l).iter().any(|d| norm(d) == norm(n)));
        // `prod_us` that names the folder prod-us/ of a hit is a path, not a name to look up
        let folder = |n: &str| hits.iter().any(|x| path_parts(x["path"].as_str().unwrap_or("")).contains(&n.to_lowercase().replace('_', "-")));
        let missing: Vec<String> = long_names(query).into_iter().filter(|n| !hits.iter().any(|x| defined(x, n)) && !folder(n))
            .take(3).collect();
        let home = self.config().home.to_string_lossy().into_owned();
        let mut out = Vec::new();
        for n in &missing {
            let want = norm(n);
            type Row = (String, String, i64, String, String);
            let rows: Vec<Row> = self.db.read(|c| {
                let ids: Vec<i64> = super::words::contains(c, "code", std::slice::from_ref(&want), 300, None, false)?
                    .into_iter().map(|x| x.0).collect();
                if ids.is_empty() {
                    return Ok(Vec::new());
                }
                c.prepare(&format!("SELECT repo, path, start, coalesce(text, ''), coalesce(wt, '') FROM code_chunks WHERE id IN ({})",
                                   crate::db::marks(ids.len())))?
                    .query_map(store::rusqlite::params_from_iter(ids.iter()), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
                    .collect()
            }).unwrap_or_default();
            // (in a worktree, repo, absolute path, line, text) of each line that defines the name
            let defs: Vec<(bool, String, String, i64, String)> = rows.iter().flat_map(|(repo, path, start, text, wt)| {
                let base = if wt.is_empty() { repo.clone() } else { wt.clone() };
                text.split('\n').enumerate().filter(|(_, l)| defined_names(l).iter().any(|d| norm(d) == want))
                    .map(move |(k, l)| (!wt.is_empty(), repo.clone(), format!("{base}/{path}"), start + k as i64, l.trim().to_string()))
                    .collect::<Vec<_>>()
            }).collect();
            if defs.is_empty() || defs.iter().any(|d| roots.contains(&d.1)) {
                continue;
            }
            // the main checkout before a worktree's copy, code before tests
            let pick = defs.iter().min_by_key(|d| (d.0, super::code::TESTY.is_match(&d.2), d.2.clone(), d.3));
            if let Some((_, repo, path, line, text)) = pick {
                let name = repo.rsplit('/').next().unwrap_or(repo);
                let shown = path.strip_prefix(&format!("{home}/")).map(|p| format!("~/{p}")).unwrap_or_else(|| path.clone());
                out.push(format!("{n} is defined in {name}, not in this repo (outside this connection's scope: open the file itself):"));
                out.push(format!("  {shown}:{line}  {}", cut(text, 140)));
            }
        }
        out
    }

    /// The code chunks that hold proper name `name` word for word and in its case (a group, a principal, a product),
    /// at most PROPER_HITS of them, ahead of the other hits, the checked-out branch first. Their ids go in `moved`.
    fn with_named_code(&self, results: Vec<Value>, name: &str, scope: Option<&Scope>, moved: &mut HashSet<String>) -> Vec<Value> {
        let Ok(r) = self.find(&format!("\"{name}\" kind:code"), PROPER_HITS + 6, None, scope) else { return results };
        let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut named: Vec<Value> = r["results"].as_array().cloned().unwrap_or_default().into_iter()
            .filter(|x| ["snippet", "focus"].iter().any(|k| x[*k].as_str().is_some_and(|s| flat(s).contains(name))))
            .collect();
        // the checked-out branch first: a worktree's copy is another branch
        named.sort_by_key(|x| x["subtitle"].as_str().unwrap_or("").contains(" @ "));
        named.truncate(PROPER_HITS);
        if named.is_empty() {
            return results;
        }
        let ids: HashSet<String> = named.iter().filter_map(|x| x["id"].as_str().map(String::from)).collect();
        moved.extend(ids.iter().cloned());
        named.into_iter().chain(results.into_iter().filter(|x| !x["id"].as_str().is_some_and(|i| ids.contains(i)))).collect()
    }

    /// A code hit whose matched line sits in a definition that starts in an earlier chunk gets that definition and
    /// its line (`def read(  :667`), found by indent in the chunks before it.
    fn to_enclosing_definition(&self, results: &mut [Value]) {
        for x in results.iter_mut().filter(|x| x["id"].as_str().is_some_and(|i| i.starts_with("code:"))).take(4) {
            let Some(cid) = x["id"].as_str().and_then(|i| i[5..].parse::<i64>().ok()) else { continue };
            let (Some(focus_line), Some(chunk_line)) = (x["focus_line"].as_i64(), x["chunk_line"].as_i64()) else { continue };
            let rows: Vec<(i64, String)> = self.db.read(|c| {
                c.prepare("SELECT b.start, coalesce(b.text, '') FROM code_chunks a JOIN code_chunks b ON b.repo=a.repo \
                           AND b.path=a.path AND coalesce(b.wt, '')=coalesce(a.wt, '') AND b.start<=a.start WHERE a.id=? \
                           ORDER BY b.start DESC LIMIT 12")?
                    .query_map([cid], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
            }).unwrap_or_default();
            let mut numbered: Vec<(i64, String)> = rows.iter().rev()
                .flat_map(|(s, t)| t.split('\n').enumerate().map(move |(k, l)| (s + k as i64, l.to_string()))).collect();
            numbered.dedup_by_key(|x| x.0);
            if let Some((line, text)) = enclosing(&numbered, focus_line, chunk_line) {
                x["enclosing"] = json!(format!("{}  :{line}", text.trim()));
            }
        }
    }

    /// A code hit whose matched code is a near-copy of a higher hit's in another file is folded into that hit as
    /// one "also in" folder, so copies across sibling folders (prod/, prod-us/, qa-us/) take one slot. The copy in a
    /// folder that the query names (`prod_us`: prod-us/) is the one shown.
    fn fold_near_copies(&self, results: Vec<Value>, query: &str) -> Vec<Value> {
        let mut results = results;
        let code: Vec<usize> = (0..results.len())
            .filter(|&i| results[i]["id"].as_str().unwrap_or("").starts_with("code:") && results[i]["path"].as_str().is_some())
            .collect();
        if code.len() < 2 {
            return results;
        }
        let toks = path_tokens(query);
        let named = |p: &str| path_parts(p).iter().any(|s| toks.contains(s));
        let mut ids: Vec<i64> = code.iter().map(|&i| results[i]["id"].as_str().unwrap_or("")[5..].parse().unwrap_or(-1)).collect();
        let text: HashMap<i64, String> = self.db.read(|c| {
            c.prepare(&format!("SELECT id, coalesce(text, '') FROM code_chunks WHERE id IN ({})", crate::db::marks(ids.len())))?
                .query_map(store::rusqlite::params_from_iter(ids.iter()), |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
        }).unwrap_or_default();
        let mut gone: HashSet<usize> = HashSet::new();
        for j in 0..code.len() {
            let tb = text.get(&ids[j]).cloned().unwrap_or_default();
            for i in 0..j {
                if gone.contains(&code[i]) {
                    continue;
                }
                let ta = text.get(&ids[i]).cloned().unwrap_or_default();
                let (pa, pb) = (results[code[i]]["path"].as_str().unwrap_or("").to_string(),
                                results[code[j]]["path"].as_str().unwrap_or("").to_string());
                if pa != pb && !ta.is_empty() && !tb.is_empty() && ratio(&ta, &tb) >= NEAR_COPY {
                    let mut label = copy_label(&pa, &pb);
                    if named(&pb) && !named(&pa) {
                        let also = results[code[i]]["also_in"].take();
                        results.swap(code[i], code[j]);
                        ids.swap(i, j);
                        results[code[i]]["also_in"] = also;
                        label = copy_label(&pb, &pa);
                    }
                    if let Some(a) = results[code[i]]["also_in"].as_array_mut() {
                        a.push(json!(label));
                    } else {
                        results[code[i]]["also_in"] = json!([label]);
                    }
                    gone.insert(code[j]);
                    break;
                }
            }
        }
        results.into_iter().enumerate().filter(|(i, _)| !gone.contains(i)).map(|x| x.1).collect()
    }

    /// MCP search: one line per hit, best first. `cwd`: the agent's folder; `scope`: the connection's scope.
    pub fn mcp_search(&self, query: &str, limit: usize, kind: Option<&str>, scope: Option<&Scope>, cwd: Option<&str>)
                      -> Result<String, String> {
        let q = match kind.filter(|k| !k.is_empty()) {
            Some(k) => format!("{query} kind:{k}"),
            None => query.to_string(),
        };
        let cwd = cwd.unwrap_or("").trim_end_matches('/').to_string();
        let wts: Vec<String> = self.worktree_paths().into_iter().map(|x| x.0).collect();
        let own = wts.iter().filter(|w| !cwd.is_empty() && (cwd == **w || cwd.starts_with(&format!("{w}/"))))
            .max_by_key(|w| w.len()).cloned();
        let mut sc = scope.cloned();
        if let Some(s) = sc.as_mut() {
            s.worktree = own.clone();
        }
        // more than asked for: hits are moved up, and near-copies folded, before the cut
        let r = self.find(&q, limit + FETCH_MORE, None, sc.as_ref())?;
        // a hit from a worktree that is not the agent's: another branch
        let other_tree = |x: &Value| -> bool {
            if !x["subtitle"].as_str().unwrap_or("").contains(" @ ") {
                return false;
            }
            let path = x["path"].as_str().unwrap_or("");
            let wt = wts.iter().find(|w| path.starts_with(&format!("{w}/")));
            !(!cwd.is_empty() && wt.is_some_and(|w| cwd == *w || cwd.starts_with(&format!("{w}/"))))
        };
        let mut all: Vec<Value> = r["results"].as_array().cloned().unwrap_or_default();
        let kind = crate::search::query::parse(&q).ok().and_then(|p| p.get("kind").map(String::from));
        let in_repo = scope.is_some_and(|s| !s.unindexed && s.repos.as_ref().is_some_and(|r| !r.is_empty()));
        let mut named: HashSet<String> = HashSet::new();
        // outside a repo a capitalized name is as likely about earlier work as about code
        if let (Some(name), true) = (proper_name(query), in_repo && matches!(kind.as_deref(), None | Some("code"))) {
            all = self.with_named_code(all, &name, sc.as_ref(), &mut named);
        }
        let is_named = |x: &Value| x["id"].as_str().is_some_and(|i| named.contains(i));
        for x in all.iter_mut().filter(|x| other_tree(x)) {
            if let Some((_, b)) = x["subtitle"].as_str().unwrap_or("").split_once(" @ ") {
                x["branch"] = json!(b.trim());
            }
        }
        // another branch's definition stays up only when no hit from here defines a name of the query
        let defined_here = all.iter().any(|x| !other_tree(x) && defines_query_name(x, query));
        let named_here = all.iter().any(|x| !other_tree(x) && is_named(x));
        let elsewhere = |x: &Value| other_tree(x) && !(defines_query_name(x, query) && !defined_here) && !(is_named(x) && !named_here);
        let (here, there): (Vec<Value>, Vec<Value>) = all.into_iter().partition(|x| !elsewhere(x));
        let res: Vec<Value> = here.into_iter().chain(there).collect();
        let res = self.without_live_sessions(res, &cwd);
        let res = if matches!(kind.as_deref(), None | Some("code")) { code_first(res, query, in_repo) } else { res };
        let all_hits = res.clone();
        let mut res = self.fold_near_copies(res, query);
        res.truncate(limit);
        self.to_named_method(&mut res, query);
        self.to_enclosing_definition(&mut res);
        keep_excerpts(&mut res, SHOWN_EXCERPTS);
        let home = self.config().home.to_string_lossy().into_owned();
        // `wts` holds the indexed worktrees: a checkout outside them is a worktree not indexed yet, or another clone.
        // same_repo leaves out a checkout of a different repo, such as a submodule inside the repo.
        let root = scope.filter(|_| in_repo).and_then(|s| s.repos.as_ref()).filter(|r| r.len() == 1)
            .and_then(|r| r.iter().next().cloned());
        let live = root.as_ref().filter(|_| own.is_none() && !cwd.is_empty())
            .and_then(|r| checkout_of(&cwd, &home).filter(|c| c != r && !wts.contains(c) && crate::scopes::same_repo(c, r))
                .map(|c| (c, r.clone())));
        self.to_own_checkout(&mut res, &cwd, live.as_ref().map(|(c, r)| (c.as_str(), r.as_str())));
        if let (Some((ck, root)), true) = (&live, matches!(kind.as_deref(), None | Some("code"))) {
            let names = long_names(query);
            if !names.is_empty() {
                let head: String = self.db.read(|c| c.query_row("SELECT coalesce(head, '') FROM repos WHERE root=?", [root], |r| r.get(0)))
                    .unwrap_or_default();
                let mine = scan_names(ck, &changed_files(ck, &head, LIVE_FILES), &names, 3);
                res.splice(0..0, mine);
            }
        }
        let mut found = result_lines(&res, Some(&cwd), &home);
        if let (Some((lang, exts)), Some(roots), true) = (query_language(query), scope.and_then(|s| s.repos.as_ref()).filter(|_| in_repo),
                                                         matches!(kind.as_deref(), None | Some("code"))) {
            let ext_of = |p: &str| p.rsplit_once('.').map(|x| x.1.to_lowercase()).unwrap_or_default();
            let shown = res.iter().any(|x| exts.contains(&ext_of(x["path"].as_str().unwrap_or("")).as_str()));
            if !shown && !self.has_extension(roots, exts) {
                let names: Vec<String> = roots.iter().map(|r| r.rsplit('/').next().unwrap_or(r).to_string()).collect();
                found = format!("No {lang} files (.{}) in {}: these hits are in other languages, and the {lang} code may be \
                                 in a repo that pond.wiki does not index.\n{found}", exts.join(", ."), names.join(", "));
            }
        }
        if in_repo && matches!(kind.as_deref(), None | Some("code")) {
            let elsewhere = self.defined_elsewhere(&all_hits, query, scope);
            if !elsewhere.is_empty() {
                found = format!("{}{}{found}", elsewhere.join("\n"), if found.is_empty() { "" } else { "\n" });
            }
        }
        // the note is about code and files: a search of sessions, docs, people or repos is complete without it
        let code_search = matches!(kind.as_deref(), None | Some("code" | "file" | "folder"));
        if let Some(s) = scope.filter(|s| s.unindexed && code_search) {
            let root = s.repos.as_ref().and_then(|r| r.iter().next().cloned()).unwrap_or_default();
            let grep = if root.is_empty() { Vec::new() } else { git_grep(&root, &grep_tokens(query), 5) };
            let grep = if grep.is_empty() { String::new() } else {
                format!("\ngit grep in it for {}:\n{}", grep_tokens(query).join(", "), result_lines(&grep, Some(&cwd), &home))
            };
            return Ok(format!("{}. {UNINDEXED_HINT}{grep}{}", s.description,
                              if found.is_empty() { String::new() } else { format!("\n{found}") }));
        }
        Ok(if found.is_empty() { "No matches.".into() } else { found })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_finds_the_line_and_its_definition() {
        let text = "import os\n\ndef retry_webhook(event):\n    delay = 2\n    return send(event, backoff=delay)";
        let (off, def, line) = focus(text, "send backoff", &[]);
        assert_eq!(off, 4);
        assert_eq!(def.as_deref(), Some("def retry_webhook(event):"));
        assert_eq!(line, "return send(event, backoff=delay)");
        assert_eq!(excerpt(text, 10, "send backoff", &[]), vec![(12, "def retry_webhook(event):".into()),
                                                                   (14, "    return send(event, backoff=delay)".into())]);
    }

    #[test]
    fn code_that_names_the_query_identifier_outranks_a_closer_session() {
        let q = "test_a_vote_is_served_as_its_root_domain_only_when_the_gate_accepts_it bigmart";
        let hits = vec![
            json!({"id": "session:claude:1", "kind": "session", "score": 0.71}),
            json!({"id": "session:claude:2", "kind": "session", "score": 0.69}),
            json!({"id": "code:7", "kind": "code", "score": 0.52, "path": "/r/tests/test_derive.py", "definition": "class TestServedView:",
                   "focus": "def test_a_vote_is_served_as_its_root_domain_only_when_the_gate_accepts_it("}),
            json!({"id": "code:8", "kind": "code", "score": 0.50, "path": "/r/x.py", "focus": "x = 1"}),
        ];
        let ids = |v: &[Value]| v.iter().map(|x| x["id"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>();
        assert_eq!(ids(&code_first(hits.clone(), q, false)), ["code:7", "session:claude:1", "session:claude:2", "code:8"]);
        let q = "which terraform grants the warehouse";
        assert_eq!(ids(&code_first(hits.clone(), q, true)), ["code:7", "session:claude:1", "code:8", "session:claude:2"]);
        assert_eq!(ids(&code_first(hits.clone(), q, false)), ids(&hits));
        assert_eq!(ids(&code_first(hits.clone(), "what did we decide about the release", true)), ids(&hits));
    }

    #[test]
    fn a_comment_match_opens_the_definition_under_it() {
        let text = "}\n\n/// Content words of a text, lower case.\npub fn words(text: &str) -> Counter {\n    let mut out = Counter::new();";
        let (off, def, line) = focus(text, "words", &[]);
        assert_eq!((off, def, line.as_str()), (3, None, "pub fn words(text: &str) -> Counter {"));
        // a `let` local is not the definition a line sits in
        let text = "fn run() {\n    let cwd = here();\n    spawn(cwd);\n}";
        assert_eq!(focus(text, "spawn", &[]).1.as_deref(), Some("fn run() {"));
    }

    #[test]
    fn definitions_and_other_branches_come_first() {
        let ids = |v: &[Value]| v.iter().map(|x| x["id"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>();
        let hits = vec![
            json!({"id": "code:1", "path": "/r/a.py", "focus": "logger.warning(\"release_manifest: no write\")"}),
            json!({"id": "code:2", "path": "/r/cat.py", "definition": "class UCDefault:", "focus": "release_manifest = TablePath(C, \"release_manifest\")"}),
            json!({"id": "session:claude:3"}),
        ];
        assert_eq!(ids(&code_first(hits, "release_manifest table path", false)), ["code:2", "code:1", "session:claude:3"]);
        // a one-name lookup: every file that defines it, one hit each
        let hits = vec![
            json!({"id": "code:1", "path": "/r/w.rs", "focus": "pub fn words(kind: &str) {"}),
            json!({"id": "code:2", "path": "/r/x.rs", "focus": "let n = words(t);"}),
            json!({"id": "code:3", "path": "/r/w.rs", "focus": "fn words_of() {"}),
            json!({"id": "code:4", "path": "/r/seg.rs", "focus": "pub fn words(text: &str) -> Counter {"}),
        ];
        assert_eq!(ids(&code_first(hits, "words", false)), ["code:1", "code:4", "code:2", "code:3"]);
        // `wall top` names WALL_TOP
        assert!(defines_query_name(&json!({"id": "code:5", "focus": "export const WALL_TOP = { METOD: 228 };"}), "wall top constant"));
    }

    #[test]
    fn a_class_hit_moves_to_the_method_the_query_names() {
        let lines = ["class RecordModel(FieldModel):", "    \"\"\"Base.\"\"\"", "    @classmethod", "    def write(cls):",
                     "        pass", "    def read(", "        cls,", "    ):", "        pass", "def helper():"];
        assert_eq!(method_line(&lines, 596, "RecordModel", "RecordModel read validate_schema"), Some((601, "def read(".into())));
        assert_eq!(method_line(&lines, 596, "RecordModel", "RecordModel write"), Some((599, "def write(cls):".into())));
        // the class ends at the next definition at the left margin
        assert_eq!(method_line(&lines, 596, "RecordModel", "RecordModel helper"), None);
        let hit = json!({"focus": "class RecordModel(FieldModel):"});
        assert_eq!(query_class(&hit, "RecordModel read").as_deref(), Some("RecordModel"));
        assert_eq!(query_class(&hit, "how models read tables"), None);
    }

    #[test]
    fn a_line_deep_in_a_function_gets_the_function_it_sits_in() {
        let lines: Vec<(i64, String)> = ["    def read(", "        cls,", "    ) -> DataFrame:", "        df = load()",
                                         "        if validate_schema:", "            check(df)"]
            .iter().enumerate().map(|(i, l)| (667 + i as i64, l.to_string())).collect();
        assert_eq!(enclosing(&lines, 672, 671), Some((667, "    def read(".into())));
        // the definition opens inside the hit's chunk: the hit shows it already
        assert_eq!(enclosing(&lines, 672, 667), None);
        assert_eq!(enclosing(&[(1, "x = 1".into())], 1, 1), None);
    }

    #[test]
    fn proper_names_and_grep_tokens_of_a_query() {
        assert_eq!(proper_name("grant to Databricks Engineering Contractors group terraform").as_deref(),
                   Some("Databricks Engineering Contractors"));
        assert_eq!(proper_name("okta group assigned to databricks Genie Users").as_deref(), Some("Genie Users"));
        assert_eq!(proper_name("grant to \"engineering contractors\" in prod").as_deref(), Some("engineering contractors"));
        // a capitalized first word starts the sentence
        assert_eq!(proper_name("Find Okta grants"), None);
        assert_eq!(proper_name("Model read validate_schema"), None);
        assert_eq!(grep_tokens("job title constants 1301 PersonAffinityData 12"), vec!["PersonAffinityData", "1301"]);
    }

    #[test]
    fn a_new_checkout_is_found_from_a_folder_inside_it() {
        let dir = std::env::temp_dir().join(format!("pondwiki-ck-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("a/b")).expect("dir");
        std::fs::write(dir.join(".git"), "gitdir: /x/.git/worktrees/w\n").expect("git file");
        std::fs::write(dir.join("a/m.py"), "import os\n\nEMAIL_STATUS_ACTIVE = \"active\"\nx = EMAIL_STATUS_ACTIVE\n").expect("file");
        let ck = checkout_of(&dir.join("a/b").to_string_lossy(), "/").expect("checkout");
        assert_eq!(ck, dir.to_string_lossy());
        let hits = scan_names(&ck, &["a/m.py".into(), "gone.py".into()], &["EMAIL_STATUS_ACTIVE".into()], 3);
        assert_eq!(hits.iter().map(|h| h["focus_line"].as_i64().unwrap_or(0)).collect::<Vec<_>>(), vec![3, 4]);
        assert_eq!(hits[0]["live"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_changed_copy_finds_the_hit_by_the_name_it_defines() {
        let hit = json!({"focus": "def pipeline_state(", "definition": null, "focus_line": 437});
        let copy = "import x\n\n\ndef pipeline_state(\n    jobs,\n):\n    pass";
        assert!(relocate("nothing", &hit).is_none());
        assert_eq!(relocate_by_name(copy, &hit, None).map(|x| x.0), Some(4));
    }

    #[test]
    fn a_changed_copy_finds_a_repeated_method_name_in_its_own_class() {
        let orig = "class A:\n    def __init__(self, a):\n        self.a = a\n\nclass B:\n    def __init__(self, b):\n        self.b = b";
        let hit = json!({"focus": "def __init__(self, b):", "definition": null, "focus_line": 6});
        // in the copy, B's __init__ changed and moved below a new class C
        let copy = "class A:\n    def __init__(self, a):\n        self.a = a\n\nclass C:\n    def __init__(self):\n        pass\n\n\
                    class B:\n    def __init__(self, b, c):\n        self.b = b";
        assert!(relocate(copy, &hit).is_none());
        assert_eq!(relocate_by_name(copy, &hit, Some(orig)).map(|x| x.0), Some(10));
        // without the original file, the definition nearest the old line
        assert_eq!(relocate_by_name(copy, &hit, None).map(|x| x.0), Some(6));
        let lines: Vec<&str> = copy.split('\n').collect();
        assert_eq!(parent_name(&lines, 9).as_deref(), Some("B"));
        assert_eq!(parent_name(&lines, 8), None);
        let rust = ["impl Foo {", "    pub fn new() -> Self {", "        Foo", "    }", "}", "impl Bar {", "    pub fn new() -> Self {"];
        assert_eq!(def_line(&rust, "new", 0, Some(&Some("Bar".into()))), Some(6));
        assert_eq!(def_line(&rust, "new", 6, None), Some(6));
        assert_eq!(def_line(&rust, "new", 0, None), Some(1));
    }

    #[test]
    fn a_repeated_focus_line_is_found_nearest_its_old_line() {
        let hit = json!({"focus": "return self", "definition": null, "focus_line": 9});
        let copy = "class A:\n    def x(self):\n        return self\n\n\nclass B:\n    def y(self):\n\n        pass\n        return self";
        assert_eq!(relocate(copy, &hit).map(|x| x.0), Some(10));
    }

    #[test]
    fn a_name_defined_in_another_repo_is_noted_only_where_the_scope_does_not_hide_it() {
        let ix = crate::testing::index();
        let w = ix.db.write();
        for (id, repo, path, text) in [(1, "/w/a", "src/use.py", "def main(c):\n    return fetch_rows(c)"),
                                       (2, "/w/b", "lib/rows.py", "import x\n\ndef fetch_rows(conn):\n    return conn.rows"),
                                       (3, "/w/b", "tests/test_rows.py", "def fetch_rows(conn):\n    return []")] {
            w.execute("INSERT INTO code_chunks (id, repo, path, dir, start, end, text, authors, wt) VALUES (?, ?, ?, '', 1, 4, ?, '{}', '')",
                      store::rusqlite::params![id, repo, path, text]).expect("chunk");
        }
        drop(w);
        let hits = vec![json!({"id": "code:1", "path": "/w/a/src/use.py", "focus": "return fetch_rows(c)", "definition": "def main(c):"})];
        let mut lone = crate::scopes::build("a (auto)", &["repos//w/a".into()], "", Path::new("/home/test")).expect("scope");
        lone.lone = true;
        let note = ix.defined_elsewhere(&hits, "who calls fetch_rows", Some(&lone));
        assert_eq!(note.len(), 2, "{note:?}");
        assert!(note[0].starts_with("fetch_rows is defined in b, not in this repo"), "{note:?}");
        assert_eq!(note[1], "  /w/b/lib/rows.py:3  def fetch_rows(conn):");
        // a named scope hides repo b
        lone.lone = false;
        assert!(ix.defined_elsewhere(&hits, "who calls fetch_rows", Some(&lone)).is_empty());
        // a hit that defines the name needs no note
        let mut lone_b = crate::scopes::build("b (auto)", &["repos//w/b".into()], "", Path::new("/home/test")).expect("scope");
        lone_b.lone = true;
        assert!(ix.defined_elsewhere(&[], "who calls fetch_rows", Some(&lone_b)).is_empty());
    }

    #[test]
    fn excerpts_stay_on_the_first_code_hits_only() {
        let mut hits = vec![json!({"id": "session:s", "excerpt": [[1, "a"]]}), json!({"id": "code:1", "excerpt": [[1, "a"]]}),
                            json!({"id": "code:2", "excerpt": [[1, "a"]]}), json!({"id": "code:3", "excerpt": [[1, "a"]]})];
        keep_excerpts(&mut hits, 2);
        let has: Vec<bool> = hits.iter().map(|h| h.get("excerpt").is_some()).collect();
        assert_eq!(has, vec![true, true, true, false]);
    }

    fn git_repo(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pondwiki-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        for args in [&["init", "-q", "-b", "main"][..], &["config", "user.email", "t@example.com"], &["config", "user.name", "t"]] {
            git(&dir, args);
        }
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let o = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().expect("git");
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    #[test]
    fn a_slow_command_is_killed_at_its_deadline() {
        let t0 = std::time::Instant::now();
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "echo started; sleep 5"]);
        let (ok, out) = run_until(cmd, t0 + std::time::Duration::from_millis(150)).expect("ran");
        assert!(!ok);
        assert!(t0.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(String::from_utf8_lossy(&out).trim(), "started");
        let (ok, out) = run_until(std::process::Command::new("true"), std::time::Instant::now() + std::time::Duration::from_secs(5))
            .expect("ran");
        assert!(ok && out.is_empty());
    }

    #[test]
    fn git_grep_ranks_the_definition_first() {
        let dir = git_repo("grep");
        std::fs::create_dir_all(dir.join("tests")).expect("dir");
        std::fs::write(dir.join("a.py"), "from b import CURRENT_JOB_TITLE\nx = CURRENT_JOB_TITLE\n").expect("a");
        std::fs::write(dir.join("b.py"), "CURRENT_JOB_TITLE = 1301\n").expect("b");
        std::fs::write(dir.join("tests/t.py"), "assert CURRENT_JOB_TITLE\n").expect("t");
        git(&dir, &["add", "."]);
        let root = dir.to_string_lossy().into_owned();
        let hits = git_grep(&root, &["CURRENT_JOB_TITLE".into()], 3);
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0]["path"], format!("{root}/b.py"));
        assert_eq!(hits[0]["id"], format!("file:{root}/b.py"));
        // the test file's line ranks below the two lines of a.py
        assert!(hits.iter().all(|h| h["path"].as_str().is_some_and(|p| !p.contains("/tests/"))));
        assert!(git_grep(&root, &["NOT_THERE_AT_ALL".into()], 3).is_empty());
        assert!(git_grep(&root, &[], 3).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn changed_files_lists_the_latest_edits_first() {
        let dir = git_repo("changed");
        for f in ["a.py", "b.py", "z.py"] {
            std::fs::write(dir.join(f), "x = 1\n").expect("write");
        }
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "one"]);
        let head = git(&dir, &["rev-parse", "HEAD"]);
        let ck = dir.to_string_lossy().into_owned();
        assert!(changed_files(&ck, &head, 10).is_empty());
        std::fs::write(dir.join("a.py"), "x = 2\n").expect("write");
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.join("new.py"), "y = 1\n").expect("write");
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.join("z.py"), "x = 3\n").expect("write");
        // `git add` changes the git stamp, so the cached empty list is not reused
        git(&dir, &["add", "z.py"]);
        assert_eq!(changed_files(&ck, &head, 10), vec!["z.py", "new.py", "a.py"]);
        assert_eq!(changed_files(&ck, &head, 1), vec!["z.py"]);
        // a commit that this checkout lacks: the diff from its own HEAD
        assert_eq!(changed_files(&ck, "0123456789abcdef0123456789abcdef01234567", 10), vec!["z.py", "new.py", "a.py"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn near_copies_are_told_by_their_folder() {
        assert_eq!(copy_label("tf/prod/genie.tf", "tf/qa-us/genie.tf"), "qa-us/");
        assert_eq!(copy_label("tf/prod/genie.tf", "tf/prod/genie2.tf"), "genie2.tf");
    }

    #[test]
    fn a_hit_is_found_again_in_a_changed_copy() {
        let hit = json!({"focus": "return send(event, backoff=delay)", "definition": "def retry_webhook(event):",
                         "focus_line": 14, "excerpt": [[12, "def retry_webhook(event):"], [14, "    return send(event, backoff=delay)"]]});
        let copy = "import os\nimport sys\n\n# new\n\ndef retry_webhook(event):\n    delay = 3\n    return send(event, backoff=delay)";
        let (line, ex) = relocate(copy, &hit).expect("found");
        assert_eq!(line, 8);
        assert_eq!(ex, vec![(6, "def retry_webhook(event):".to_string()), (8, "    return send(event, backoff=delay)".to_string())]);
        assert!(relocate("nothing here", &hit).is_none());
    }

    #[test]
    fn snippets_and_ratios() {
        let (s, h) = snippet("a  b\nrate limit here", &["rate".into()], 220);
        assert_eq!(s, "a b rate limit here");
        assert_eq!(h, vec![[4, 8]]);
        assert!((ratio("abcd", "bcde") - 0.75).abs() < 1e-9);
        assert_eq!(ratio("", ""), 1.0);
    }
}
