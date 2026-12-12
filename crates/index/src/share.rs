//! Share rules and the export of shared projects.
//!
//! The user lists projects in `<data>/share-rules.md`. Each project has a slug, `share: yes` or `share: no`, and
//! entries: git remote patterns (`host/owner/name`, `*` is permitted in a part after the host) or folder globs (they
//! start with `/` or `~`). A `tickets:` line lists the ticket key prefixes of a project. A `## blocked` section lists
//! `kind: value` subjects.
//!
//! `export` reads index.db and writes one JSON record for each exchange (a prompt and its reply) and each memory
//! chunk of a shared project. It reads only. It sends nothing on the network. A record relates to the repo of its
//! working folder and to the repos of the files it touched (exchanges), or to the repo of its memory folder
//! (memories). The rules for a record:
//! 1. It relates to a project with `share: no`: it stays local (fail closed).
//! 2. It relates to no project: it stays local.
//! 3. Else its project is the first shared project in the file that it relates to.
//! 4. One of its subjects is in `## blocked`: it stays local.
//! 5. It has no vector: it stays local, and the summary counts it.
//! 6. A ticket key is a subject only when it starts with a prefix on the `tickets:` line of its project. A project
//!    with no `tickets:` line sends no ticket subjects.
//!
//! A record never holds an absolute path, a working folder, a branch name, a raw session id or the contents of a
//! file. Ids go out only as `sha256(salt + id)`. The salt is in `<data>/cloud-salt` and never goes out.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use store::rusqlite::{self, Connection, OpenFlags};

use crate::{family, memory, thoughts, vectors};

/// The name of the rules file in the data folder.
pub const RULES_FILE: &str = "share-rules.md";
/// The name of the salt file in the data folder.
pub const SALT_FILE: &str = "cloud-salt";
/// The dimension of an exported vector (EmbeddingGemma).
pub const DIM: usize = 768;
/// The maximum length of the text of a record, in bytes.
pub const TEXT_CAP: usize = 16 * 1024;
/// The maximum number of pull requests, and of tickets, that one record names.
const REFS_MAX: usize = 20;

/// The sample rules file that `share init` writes.
pub const SAMPLE: &str = r###"# pond.wiki share rules

<!--
pond.wiki reads this file when you run `pondwiki export` or `pondwiki share status`.
Only session and memory chunks of shared projects go into an export. File contents never go.

Each project starts with "## project: <slug>". Then:
- "share: yes" or "share: no". A project with no share line does not share.
- "tickets: PW-, POND-": the prefixes of the ticket keys of the project. A record names a ticket only when its
  key starts with one of these prefixes. A project with no tickets line names no tickets.
- One entry on each line that starts with "- ". An entry is:
  - a git remote: host/owner/name, for example github.com/me/app. Use * in the owner or the name.
  - a folder glob: it starts with / or ~. * is one part of a path, ** is all the folders below.

A repo or folder that is in no project stays local.
A session or memory that relates to a "share: no" project never goes, also when it relates to a shared project.
A session or memory that relates to two shared projects goes to the first of them in this file.

The "## blocked" section lists subjects that never go, one "- kind: value" on each line.
The kinds are repo, session, pr and ticket. For example:
- repo: github.com/me/secret
- ticket: ABC-123
-->

## project: pond-wiki
share: yes
tickets: PW-
- github.com/TedHaley/pondwiki
- github.com/TedHaley/pondwiki-cloud

## project: side
share: no
- github.com/TedHaley/cheep
- ~/Desktop/scratch/**

## blocked
"###;

/// One entry of a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A normalized remote pattern: `host/owner/name`, lowercase, `*` permitted after the host.
    Remote(String),
    /// A folder glob with `~` expanded.
    Folder(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub slug: String,
    pub share: bool,
    pub entries: Vec<Entry>,
    /// The ticket key prefixes, uppercase, each with its `-`.
    pub tickets: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rules {
    /// In file order.
    pub projects: Vec<Project>,
    /// (kind, value) of each blocked subject, lowercase.
    pub blocked: Vec<(String, String)>,
    /// Lines that pond.wiki did not use, and projects with no share line.
    pub warnings: Vec<String>,
}

/// The text without its HTML comments (`<!-- ... -->`, also on more than one line).
fn strip_comments(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find("<!--") {
        out.push_str(&rest[..i]);
        match rest[i..].find("-->") {
            Some(j) => rest = &rest[i + j + 3..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Parse one entry. `home` replaces a leading `~`.
pub fn parse_entry(s: &str, home: &Path) -> Result<Entry, String> {
    let s = s.trim().trim_matches('`');
    if s.is_empty() {
        return Err("an empty entry".into());
    }
    if let Some(rest) = s.strip_prefix('~') {
        return Ok(Entry::Folder(format!("{}{rest}", home.to_string_lossy().trim_end_matches('/'))));
    }
    if s.starts_with('/') {
        return Ok(Entry::Folder(s.to_string()));
    }
    let n = family::normalize_url(s);
    let parts: Vec<&str> = n.split('/').collect();
    if parts.len() < 3 || parts.iter().any(|p| p.is_empty()) {
        return Err(format!("\"{s}\" is not host/owner/name or a folder (a folder starts with / or ~)"));
    }
    if parts[0].contains('*') {
        return Err(format!("\"{s}\": * is not permitted in the host"));
    }
    Ok(Entry::Remote(n))
}

#[derive(PartialEq)]
enum Section {
    None,
    Project,
    Blocked,
}

/// Parse a rules file. An error is a line that makes the rules unclear: a project with no slug, the same slug two
/// times, a share value that is not yes or no, or a bad entry.
pub fn parse(text: &str, home: &Path) -> Result<Rules, String> {
    let mut r = Rules::default();
    let mut section = Section::None;
    let mut share_seen: Vec<bool> = Vec::new();
    for (n, line) in strip_comments(text).lines().enumerate() {
        let l = line.trim();
        if l.is_empty() || (l.starts_with("# ") && !l.starts_with("##")) {
            continue;
        }
        let at = n + 1;
        if let Some(h) = l.strip_prefix("##").filter(|h| !h.starts_with('#')) {
            let h = h.trim();
            let lower = h.to_lowercase();
            if let Some(slug) = lower.strip_prefix("project:").map(|_| h["project:".len()..].trim()) {
                if slug.is_empty() || !slug.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
                    return Err(format!("line {at}: a project slug has only letters, digits, - _ and ."));
                }
                if r.projects.iter().any(|p| p.slug == slug) {
                    return Err(format!("line {at}: the project \"{slug}\" is in the file two times"));
                }
                r.projects.push(Project { slug: slug.to_string(), share: false, entries: Vec::new(), tickets: Vec::new() });
                share_seen.push(false);
                section = Section::Project;
            } else if lower == "blocked" {
                section = Section::Blocked;
            } else {
                r.warnings.push(format!("line {at}: pond.wiki does not know the section \"{h}\"; it does not use its lines"));
                section = Section::None;
            }
            continue;
        }
        let item = l.strip_prefix("- ").or_else(|| l.strip_prefix("* ")).map(str::trim);
        match section {
            Section::Project => {
                let (Some(p), Some(seen)) = (r.projects.last_mut(), share_seen.last_mut()) else { continue };
                if item.is_none() && let Some(v) = l.to_lowercase().strip_prefix("share:").map(|v| v.trim().to_string()) {
                    p.share = match v.as_str() {
                        "yes" | "true" => true,
                        "no" | "false" => false,
                        _ => return Err(format!("line {at}: share is yes or no, not \"{v}\"")),
                    };
                    *seen = true;
                } else if item.is_none() && l.to_lowercase().starts_with("tickets:") {
                    for t in l["tickets:".len()..].split([',', ' ']).map(str::trim).filter(|t| !t.is_empty()) {
                        let t = t.trim_matches('`').trim_end_matches('-').to_uppercase();
                        if t.is_empty() || !t.chars().all(|c| c.is_ascii_alphanumeric()) {
                            return Err(format!("line {at}: a ticket prefix has only letters and digits, not \"{t}\""));
                        }
                        p.tickets.push(format!("{t}-"));
                    }
                } else if let Some(e) = item {
                    p.entries.push(parse_entry(e, home).map_err(|e| format!("line {at}: {e}"))?);
                } else {
                    r.warnings.push(format!("line {at}: not an entry or a share line; pond.wiki does not use it"));
                }
            }
            Section::Blocked => match item.unwrap_or(l).split_once(':') {
                Some((k, v)) if !k.trim().is_empty() && !v.trim().is_empty() => {
                    r.blocked.push((k.trim().to_lowercase(), v.trim().trim_matches('`').to_lowercase()));
                }
                _ => r.warnings.push(format!("line {at}: a blocked line is \"kind: value\"")),
            },
            Section::None => r.warnings.push(format!("line {at}: not in a section; pond.wiki does not use it")),
        }
    }
    for (p, seen) in r.projects.iter().zip(&share_seen) {
        if !*seen {
            r.warnings.push(format!("project \"{}\" has no share line, so it does not share", p.slug));
        }
    }
    Ok(r)
}

/// Whether `text` matches the glob `pat`: `**` is any text, `*` is any text without `/`, `?` is one character that
/// is not `/`.
fn glob(pat: &[char], text: &[char]) -> bool {
    match pat.first() {
        None => text.is_empty(),
        Some('*') if pat.get(1) == Some(&'*') => {
            let rest = &pat[2..];
            (0..=text.len()).any(|i| glob(rest, &text[i..]))
        }
        Some('*') => {
            let rest = &pat[1..];
            for i in 0..=text.len() {
                if glob(rest, &text[i..]) {
                    return true;
                }
                if text.get(i) == Some(&'/') {
                    return false;
                }
            }
            false
        }
        Some('?') => text.first().is_some_and(|c| *c != '/') && glob(&pat[1..], &text[1..]),
        Some(c) => text.first() == Some(c) && glob(&pat[1..], &text[1..]),
    }
}

/// Whether the path `path` matches the folder glob `pat`. A glob that ends in `/**` also matches its base folder.
pub fn folder_matches(pat: &str, path: &str) -> bool {
    let path = path.trim_end_matches('/');
    if let Some(base) = pat.strip_suffix("/**") && path == base.trim_end_matches('/') {
        return true;
    }
    let p: Vec<char> = pat.trim_end_matches('/').chars().collect();
    let t: Vec<char> = path.chars().collect();
    glob(&p, &t)
}

/// Whether the normalized remote `repo` matches the remote pattern `pat`. Each part matches one part.
pub fn remote_matches(pat: &str, repo: &str) -> bool {
    let (p, r): (Vec<&str>, Vec<&str>) = (pat.split('/').collect(), repo.split('/').collect());
    p.len() == r.len() && p[0] == r[0] && p.iter().zip(&r).skip(1).all(|(a, b)| {
        let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
        glob(&a, &b)
    })
}

/// A thing that a record relates to: a repo (its normalized remote, if it has one) and a path (a folder or a file),
/// which only the folder globs read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rel {
    pub repo: Option<String>,
    pub path: String,
}

impl Project {
    fn matches(&self, rel: &Rel) -> bool {
        self.entries.iter().any(|e| match e {
            Entry::Remote(p) => rel.repo.as_deref().is_some_and(|r| remote_matches(p, r)),
            Entry::Folder(g) => !rel.path.is_empty() && folder_matches(g, &rel.path),
        })
    }

    /// Whether the ticket key `key` starts with one of the prefixes of the project.
    pub fn has_ticket(&self, key: &str) -> bool {
        let key = key.to_uppercase();
        self.tickets.iter().any(|t| key.starts_with(t.as_str()))
    }
}

/// What the rules say about a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The index of its project in `Rules::projects`.
    Share(usize),
    /// It relates to this project, which does not share.
    Side(usize),
    /// It relates to a repo, but to no project.
    Unlisted,
    /// It relates to no repo and to no project.
    NoRepo,
}

impl Rules {
    /// The projects that `rel` matches, in file order.
    fn projects_of(&self, rel: &Rel) -> Vec<usize> {
        (0..self.projects.len()).filter(|&i| self.projects[i].matches(rel)).collect()
    }

    pub fn verdict(&self, rels: &[Rel]) -> Verdict {
        let mut hit: Vec<usize> = rels.iter().flat_map(|r| self.projects_of(r)).collect();
        hit.sort_unstable();
        hit.dedup();
        if let Some(&i) = hit.iter().find(|&&i| !self.projects[i].share) {
            return Verdict::Side(i);
        }
        // a repo in no project also keeps the record local: its text can name that repo's work
        if rels.iter().any(|r| r.repo.is_some() && self.projects_of(r).is_empty()) {
            return Verdict::Unlisted;
        }
        match hit.first() {
            Some(&i) => Verdict::Share(i),
            None if rels.iter().any(|r| r.repo.is_some()) => Verdict::Unlisted,
            None => Verdict::NoRepo,
        }
    }

    /// Whether one of `subjects` is in the blocked section.
    pub fn blocked(&self, subjects: &[(String, String)]) -> bool {
        subjects.iter().any(|(k, v)| {
            let (k, v) = (k.to_lowercase(), v.to_lowercase());
            self.blocked.iter().any(|(bk, bv)| *bk == k && *bv == v)
        })
    }

    /// (project slug, share) for one repo, by the same rules as a record: "no" wins, then the first project.
    pub fn of_repo(&self, repo: &str) -> Option<(&str, bool)> {
        match self.verdict(&[Rel { repo: Some(repo.to_string()), path: String::new() }]) {
            Verdict::Share(i) | Verdict::Side(i) => Some((&self.projects[i].slug, self.projects[i].share)),
            _ => None,
        }
    }
}

/// sha256 of `salt` and then `id`, lowercase hex.
pub fn hashed(salt: &str, id: &str) -> String {
    let mut h = Sha256::new();
    h.update(salt.as_bytes());
    h.update(id.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// `text` cut to at most `cap` bytes, at a character boundary.
pub fn cap_text(text: &str, cap: usize) -> &str {
    if text.len() <= cap {
        return text;
    }
    let mut i = cap;
    while !text.is_char_boundary(i) {
        i -= 1;
    }
    &text[..i]
}

/// `text` with the home folder written as `~`, so that the user's home path does not go out.
fn without_home(text: &str, home: &str) -> String {
    let home = home.trim_end_matches('/');
    if home.len() < 2 { text.to_string() } else { text.replace(home, "~") }
}

/// The salt in `<data>/cloud-salt`. When the file does not exist, make it: 32 random bytes as hex, mode 0600.
pub fn salt(data: &Path) -> Result<String, String> {
    let p = data.join(SALT_FILE);
    let ok = |s: &str| s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit());
    if let Ok(s) = std::fs::read_to_string(&p) {
        let s = s.trim().to_string();
        return if ok(&s) { Ok(s) } else { Err(format!("{} is not 64 hex characters; remove it to make a new salt", p.display())) };
    }
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    let s: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut f = private_file(&p, true).map_err(|e| format!("write {}: {e}", p.display()))?;
    f.write_all(s.as_bytes()).map_err(|e| format!("write {}: {e}", p.display()))?;
    Ok(s)
}

/// A new file that only the user can read (mode 0600). `new_only`: fail when it exists.
fn private_file(p: &Path, new_only: bool) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).mode(0o600);
    if new_only { o.create_new(true) } else { o.create(true).truncate(true) };
    o.open(p)
}

/// The time `ts` as RFC 3339 in UTC, to the millisecond. None when it is not a time.
pub fn rfc3339(ts: &str) -> Option<String> {
    let t = ts.trim();
    let utc = chrono::DateTime::parse_from_rfc3339(t).map(|d| d.with_timezone(&chrono::Utc)).ok().or_else(|| {
        chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S%.f").or_else(|_| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S%.f"))
            .ok().map(|n| n.and_utc())
    })?;
    Some(utc.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// The vector of a blob (f16, little-endian, as `vectors::to_blob` writes it) as DIM f32 values. None when the
/// blob has another length or is all zeros.
pub fn vector(blob: Option<&[u8]>) -> Option<Vec<f32>> {
    let v = vectors::from_blob(blob?);
    (v.len() == DIM && v.iter().any(|x| *x != 0.0)).then_some(v)
}

/// The pull requests (`github.com/owner/name/pull/N`) and the ticket keys that a text names. A ticket key counts
/// when `user` wrote the text, or when the text has a link to the ticket.
pub fn refs(text: &str, user: bool, prs: &mut Vec<String>, tickets: &mut Vec<String>) {
    for c in thoughts::PULL.captures_iter(text) {
        let pr = format!("github.com/{}/pull/{}", c[1].to_lowercase(), &c[2]);
        if prs.len() < REFS_MAX && !prs.contains(&pr) {
            prs.push(pr);
        }
    }
    let mut add = |key: &str| {
        if tickets.len() < REFS_MAX && !tickets.iter().any(|t| t == key) {
            tickets.push(key.to_string());
        }
    };
    for c in thoughts::TICKET_URL.captures_iter(text) {
        add(&c[1]);
    }
    if user {
        for c in thoughts::TICKET.captures_iter(text) {
            if !thoughts::NOT_TICKETS.contains(&&c[1]) {
                add(&c[0]);
            }
        }
    }
}

/// One exported record, before it is JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub kind: &'static str,
    pub project: String,
    pub source_ref: String,
    pub text: String,
    pub embedding: Vec<f32>,
    pub subjects: Vec<(String, String)>,
    pub created_at: String,
}

impl Record {
    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "project": self.project,
            "source_ref": self.source_ref,
            "text": self.text,
            "embedding": self.embedding,
            "subjects": self.subjects.iter().map(|(k, v)| json!({"kind": k, "value": v})).collect::<Vec<_>>(),
            "created_at": self.created_at,
        })
    }
}

/// What happened to the records of one group (a project, or a reason to stay local).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    pub exchanges: usize,
    pub memories: usize,
    pub no_vector: usize,
    pub blocked: usize,
    pub no_time: usize,
}

/// The counts of one repo for `share status`: (exchanges, memories) that would export and that stay local.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoCounts {
    pub ex_out: usize,
    pub ex_local: usize,
    pub mem_out: usize,
    pub mem_local: usize,
}

/// The result of a run over the index.
#[derive(Debug, Default)]
pub struct Tally {
    /// Records that export, by project slug.
    pub shared: BTreeMap<String, Counts>,
    /// Records of a project that does not share, by project slug.
    pub side: BTreeMap<String, Counts>,
    pub unlisted: Counts,
    pub no_repo: Counts,
    /// By repo; NO_REMOTE for records that relate to no repo.
    pub repos: BTreeMap<String, RepoCounts>,
}

/// The repo row for records that relate to no repo.
pub const NO_REMOTE: &str = "(no git remote)";

/// The options of a run.
#[derive(Debug, Clone, Default)]
pub struct Opts {
    pub project: Option<String>,
    pub since: Option<chrono::DateTime<chrono::Utc>>,
}

type FindRepo<'a> = Box<dyn FnMut(&Path) -> Option<String> + 'a>;

/// The repo of a folder, cached per folder.
pub struct Repos<'a> {
    find: FindRepo<'a>,
    cache: HashMap<PathBuf, Option<String>>,
}

impl<'a> Repos<'a> {
    pub fn new(find: impl FnMut(&Path) -> Option<String> + 'a) -> Self {
        Repos { find: Box::new(find), cache: HashMap::new() }
    }

    /// The repos of the git checkouts on disk: their normalized `origin` URL.
    pub fn from_disk() -> Repos<'static> {
        Repos::new(family::remote_key)
    }

    pub fn of(&mut self, folder: &Path) -> Option<String> {
        if let Some(r) = self.cache.get(folder) {
            return r.clone();
        }
        let r = (self.find)(folder);
        self.cache.insert(folder.to_path_buf(), r.clone());
        r
    }
}

/// One record as it is read from the index, before the rules apply.
struct Item {
    kind: &'static str,
    local_id: String,
    text: String,
    vec: Option<Vec<u8>>,
    time: Option<String>,
    rels: Vec<Rel>,
    /// The subjects other than repos: session, pr, ticket.
    extra: Vec<(String, String)>,
}

struct Run<'r> {
    rules: &'r Rules,
    salt: &'r str,
    home: String,
    opts: &'r Opts,
    out: &'r mut dyn FnMut(Record) -> Result<(), String>,
    tally: Tally,
}

impl Run<'_> {
    fn take(&mut self, it: Item) -> Result<(), String> {
        let rules = self.rules;
        let time = it.time.as_deref().and_then(rfc3339);
        if let (Some(since), Some(t)) = (self.opts.since, time.as_deref())
            && chrono::DateTime::parse_from_rfc3339(t).is_ok_and(|d| d < since) {
            return Ok(());
        }
        let verdict = rules.verdict(&it.rels);
        if let Some(only) = &self.opts.project {
            match verdict {
                Verdict::Share(i) | Verdict::Side(i) if rules.projects[i].slug == *only => {}
                _ => return Ok(()),
            }
        }
        let mem = it.kind == "memory";
        let mut repos: Vec<String> = Vec::new();
        for r in it.rels.iter().filter_map(|r| r.repo.clone()) {
            if !repos.contains(&r) {
                repos.push(r);
            }
        }
        let mut all: Vec<(String, String)> = repos.iter().map(|r| ("repo".to_string(), r.clone())).collect();
        all.extend(it.extra.iter().cloned());
        let bump = |c: &mut Counts| if mem { c.memories += 1 } else { c.exchanges += 1 };
        let mut sent = false;
        match verdict {
            Verdict::Side(i) => bump(self.tally.side.entry(rules.projects[i].slug.clone()).or_default()),
            Verdict::Unlisted => bump(&mut self.tally.unlisted),
            Verdict::NoRepo => bump(&mut self.tally.no_repo),
            Verdict::Share(i) => {
                let slug = rules.projects[i].slug.clone();
                let c = self.tally.shared.entry(slug.clone()).or_default();
                let embedding = vector(it.vec.as_deref());
                if rules.blocked(&all) {
                    c.blocked += 1;
                } else if embedding.is_none() {
                    c.no_vector += 1;
                } else if time.is_none() {
                    c.no_time += 1;
                } else {
                    bump(c);
                    sent = true;
                    // the cloud gets the names of the repos of shared projects only: a repo, or the repo of a pull
                    // request, that is in no shared project is not a subject (the block check above saw them all)
                    let shared = |r: &str| rules.of_repo(r).is_some_and(|(_, share)| share);
                    let mut subjects: Vec<(String, String)> = repos.iter().filter(|r| shared(r))
                        .map(|r| ("repo".to_string(), r.clone())).collect();
                    // a ticket key is a subject only when it has a prefix of the project: a prompt can name the
                    // tickets of other work
                    subjects.extend(it.extra.iter().filter(|(k, v)| match k.as_str() {
                        "pr" => v.split_once("/pull/").is_some_and(|(r, _)| shared(r)),
                        "ticket" => rules.projects[i].has_ticket(v),
                        _ => true,
                    }).cloned());
                    let text = without_home(&it.text, &self.home);
                    (self.out)(Record {
                        kind: it.kind,
                        project: slug,
                        source_ref: hashed(self.salt, &it.local_id),
                        text: cap_text(&text, TEXT_CAP).to_string(),
                        embedding: embedding.unwrap_or_default(),
                        subjects,
                        created_at: time.unwrap_or_default(),
                    })?;
                }
            }
        }
        let keys = if repos.is_empty() { vec![NO_REMOTE.to_string()] } else { repos };
        for r in keys {
            let rc = self.tally.repos.entry(r).or_default();
            match (mem, sent) {
                (false, true) => rc.ex_out += 1,
                (false, false) => rc.ex_local += 1,
                (true, true) => rc.mem_out += 1,
                (true, false) => rc.mem_local += 1,
            }
        }
        Ok(())
    }
}

/// The working folder of a memory: its session's project, else the path its folder name decodes to.
fn memory_folder(id: &str, project: Option<String>) -> String {
    project.filter(|p| !p.is_empty())
        .or_else(|| memory::split_id(id).map(|(f, _)| crate::parsers::decode(f)))
        .unwrap_or_default()
}

/// The relations of a folder and of a list of files.
fn rels_of(repos: &mut Repos, folder: &str, files: &[String]) -> Vec<Rel> {
    let mut out: Vec<Rel> = Vec::new();
    if !folder.is_empty() {
        out.push(Rel { repo: repos.of(Path::new(folder)), path: folder.to_string() });
    }
    for f in files.iter().filter(|f| f.starts_with('/')) {
        let dir = Path::new(f).parent().unwrap_or(Path::new("/"));
        out.push(Rel { repo: repos.of(dir), path: f.clone() });
    }
    out
}

type ExRow = (String, i64, Option<String>, Option<String>, Option<String>, Option<String>, Option<Vec<u8>>, Option<String>, Option<String>);

/// Apply the rules to every exchange and memory chunk of the index on `c`. `out` gets each record that exports.
pub fn run(c: &Connection, rules: &Rules, salt: &str, home: &Path, opts: &Opts, repos: &mut Repos,
           out: &mut dyn FnMut(Record) -> Result<(), String>) -> Result<Tally, String> {
    let mut run = Run { rules, salt, home: home.to_string_lossy().into_owned(), opts, out, tally: Tally::default() };
    let err = |e: rusqlite::Error| format!("index.db: {e}");

    // exchanges: the pull requests and tickets of each exchange are the ones that it names itself, so that a long
    // session does not put the refs of all its work on each record
    let mut st = c.prepare(
        "SELECT e.session_id, e.k, e.ts, e.prompt, e.reply, e.files, e.vec, s.project, COALESCE(s.updated, s.started) \
         FROM exchanges e LEFT JOIN sessions s ON s.id = e.session_id \
         WHERE e.session_id NOT LIKE 'claude:memory/%' ORDER BY e.session_id, e.k").map_err(err)?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)))
        .map_err(err)?;
    for row in rows {
        let (sid, k, ts, prompt, reply, files, vec, project, updated): ExRow = row.map_err(err)?;
        let (prompt, reply) = (prompt.unwrap_or_default(), reply.unwrap_or_default());
        let (mut prs, mut tickets) = (Vec::new(), Vec::new());
        refs(&prompt, true, &mut prs, &mut tickets);
        refs(&reply, false, &mut prs, &mut tickets);
        let mut extra = vec![("session".to_string(), hashed(salt, &sid))];
        extra.extend(prs.into_iter().map(|p| ("pr".to_string(), p)));
        extra.extend(tickets.into_iter().map(|t| ("ticket".to_string(), t)));
        let files: Vec<String> = serde_json::from_str(files.as_deref().unwrap_or("[]")).unwrap_or_default();
        let rels = rels_of(repos, project.as_deref().unwrap_or(""), &files);
        run.take(Item {
            kind: "session",
            local_id: format!("{sid}#{k}"),
            text: format!("{prompt}\n\n{reply}"),
            vec,
            time: ts.filter(|t| !t.is_empty()).or(updated),
            rels,
            extra,
        })?;
    }

    // memory chunks, one memory at a time
    type MemRow = (String, i64, Option<String>, Option<Vec<u8>>, Option<String>, Option<String>);
    let mut st = c.prepare(
        "SELECT c.session_id, c.idx, c.text, c.vec, s.project, COALESCE(s.updated, s.started) \
         FROM chunks c LEFT JOIN sessions s ON s.id = c.session_id \
         WHERE c.session_id LIKE 'claude:memory/%' ORDER BY c.session_id, c.idx, c.id").map_err(err)?;
    let mem_rows: Vec<MemRow> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
        .map_err(err)?.collect::<rusqlite::Result<_>>().map_err(err)?;
    let mut i = 0;
    while i < mem_rows.len() {
        let id = mem_rows[i].0.clone();
        let j = mem_rows[i..].iter().position(|r| r.0 != id).map_or(mem_rows.len(), |n| i + n);
        let (mut prs, mut tickets) = (Vec::new(), Vec::new());
        for r in &mem_rows[i..j] {
            // the user's memory: a ticket key in it counts
            refs(r.2.as_deref().unwrap_or(""), true, &mut prs, &mut tickets);
        }
        let mut extra: Vec<(String, String)> = prs.into_iter().map(|p| ("pr".to_string(), p)).collect();
        extra.extend(tickets.into_iter().map(|t| ("ticket".to_string(), t)));
        let folder = memory_folder(&id, mem_rows[i].4.clone());
        let rels = rels_of(repos, &folder, &[]);
        for (_, idx, text, vec, _, updated) in &mem_rows[i..j] {
            run.take(Item {
                kind: "memory",
                local_id: format!("{id}#{idx}"),
                text: text.clone().unwrap_or_default(),
                vec: vec.clone(),
                time: updated.clone(),
                rels: rels.clone(),
                extra: extra.clone(),
            })?;
        }
        i = j;
    }
    Ok(run.tally)
}

/// The summary of an export, for stderr.
pub fn summary(t: &Tally) -> String {
    let mut lines = Vec::new();
    let skipped = |c: &Counts| {
        let mut s = Vec::new();
        for (n, what) in [(c.no_vector, "no vector"), (c.blocked, "blocked"), (c.no_time, "no time")] {
            if n > 0 {
                s.push(format!("{n} {what}"));
            }
        }
        if s.is_empty() { String::new() } else { format!("; skipped {}", s.join(", ")) }
    };
    for (slug, c) in &t.shared {
        lines.push(format!("{slug}: exported {} exchanges, {} memories{}", c.exchanges, c.memories, skipped(c)));
    }
    for (slug, c) in &t.side {
        lines.push(format!("{slug} (share: no): skipped {} exchanges, {} memories (side project)", c.exchanges, c.memories));
    }
    lines.push(format!("unlisted: skipped {} exchanges, {} memories (repo in no project)", t.unlisted.exchanges, t.unlisted.memories));
    lines.push(format!("no repo: skipped {} exchanges, {} memories (no git remote and no folder rule)", t.no_repo.exchanges,
                       t.no_repo.memories));
    lines.join("\n")
}

/// The `share status` table.
pub fn status_table(rules: &Rules, t: &Tally) -> String {
    let mut rows: Vec<(&String, &RepoCounts)> = t.repos.iter().collect();
    rows.sort_by_key(|(r, c)| (std::cmp::Reverse(c.ex_out + c.ex_local + c.mem_out + c.mem_local), (*r).clone()));
    let mut out = vec![format!("{:<48} {:<14} {:<9} {:>8} {:>8} {:>8} {:>8}", "repo", "project", "share", "ex out", "ex local",
                               "mem out", "mem loc")];
    for (repo, c) in rows {
        let (project, share) = match rules.of_repo(repo) {
            Some((slug, s)) => (slug.to_string(), if s { "yes" } else { "no" }),
            None => ("-".to_string(), "unlisted"),
        };
        out.push(format!("{repo:<48} {project:<14} {share:<9} {:>8} {:>8} {:>8} {:>8}", c.ex_out, c.ex_local, c.mem_out, c.mem_local));
    }
    out.push(String::new());
    out.push("A record that relates to two repos counts in both rows. \"out\" is what `pondwiki export` writes now.".into());
    out.join("\n")
}

/// Read the rules file of the data folder `data`.
pub fn load_rules(data: &Path, home: &Path) -> Result<Rules, String> {
    let p = data.join(RULES_FILE);
    let text = std::fs::read_to_string(&p)
        .map_err(|_| format!("{} does not exist. Run `pondwiki share init` to write a sample.", p.display()))?;
    parse(&text, home).map_err(|e| format!("{}: {e}", p.display()))
}

/// Open index.db of the data folder `data` to read only.
pub fn open_index(data: &Path) -> Result<Connection, String> {
    let p = data.join("index.db");
    if !p.is_file() {
        return Err(format!("{} does not exist", p.display()));
    }
    let c = Connection::open_with_flags(&p, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    c.busy_timeout(std::time::Duration::from_secs(10)).map_err(|e| e.to_string())?;
    Ok(c)
}

/// `pondwiki share init`: write the sample rules file when there is none. Ok is the message for the user.
pub fn init(data: &Path) -> Result<String, String> {
    let p = data.join(RULES_FILE);
    if p.exists() {
        return Ok(format!("{} exists; pond.wiki did not change it", p.display()));
    }
    std::fs::write(&p, SAMPLE).map_err(|e| format!("write {}: {e}", p.display()))?;
    Ok(format!("wrote {}. Change the projects to yours.", p.display()))
}

fn warn(rules: &Rules) {
    for w in &rules.warnings {
        eprintln!("share rules: {w}");
    }
}

/// `pondwiki share status`.
pub fn status(data: &Path, home: &Path) -> Result<String, String> {
    let rules = load_rules(data, home)?;
    warn(&rules);
    let salt = salt(data)?;
    let c = open_index(data)?;
    let t = run(&c, &rules, &salt, home, &Opts::default(), &mut Repos::from_disk(), &mut |_| Ok(()))?;
    Ok(format!("{}\n\n{}", status_table(&rules, &t), summary(&t)))
}

/// `pondwiki export`: JSONL to `out` (a file, mode 0600) or to stdout. Ok is the summary for stderr.
pub fn export(data: &Path, home: &Path, opts: &Opts, out: Option<&Path>) -> Result<String, String> {
    let rules = load_rules(data, home)?;
    warn(&rules);
    if let Some(p) = &opts.project && !rules.projects.iter().any(|x| x.slug == *p) {
        return Err(format!("the rules have no project \"{p}\""));
    }
    let salt = salt(data)?;
    let c = open_index(data)?;
    let sink: Box<dyn Write> = match out {
        Some(p) => Box::new(private_file(p, false).map_err(|e| format!("write {}: {e}", p.display()))?),
        None => Box::new(std::io::stdout().lock()),
    };
    let mut w = std::io::BufWriter::new(sink);
    let t = run(&c, &rules, &salt, home, opts, &mut Repos::from_disk(), &mut |r| {
        serde_json::to_writer(&mut w, &r.to_json()).map_err(|e| e.to_string())?;
        w.write_all(b"\n").map_err(|e| e.to_string())
    })?;
    w.flush().map_err(|e| e.to_string())?;
    Ok(summary(&t))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        PathBuf::from("/Users/me")
    }

    #[test]
    fn the_sample_parses() {
        let r = parse(SAMPLE, &home()).unwrap();
        assert_eq!(r.projects.len(), 2);
        assert_eq!(r.projects[0].slug, "pond-wiki");
        assert!(r.projects[0].share);
        assert_eq!(r.projects[0].entries, vec![Entry::Remote("github.com/tedhaley/pondwiki".into()),
                                               Entry::Remote("github.com/tedhaley/pondwiki-cloud".into())]);
        assert!(!r.projects[1].share);
        assert_eq!(r.projects[1].entries[1], Entry::Folder("/Users/me/Desktop/scratch/**".into()));
        // the bullets in the comment are not entries or blocked lines
        assert!(r.blocked.is_empty());
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    }

    #[test]
    fn rules_parse_blocked_and_warn() {
        let text = "## project: a\n- git@github.com:Me/App.git\n\n## blocked\n- repo: github.com/me/secret\nticket: ABC-12\nbad line\n\n## Notes\nfree text\n";
        let r = parse(text, &home()).unwrap();
        assert_eq!(r.projects[0].entries, vec![Entry::Remote("github.com/me/app".into())]);
        assert!(!r.projects[0].share, "no share line: it does not share");
        assert_eq!(r.blocked, vec![("repo".into(), "github.com/me/secret".into()), ("ticket".into(), "abc-12".into())]);
        assert_eq!(r.warnings.len(), 4, "{:?}", r.warnings);
    }

    #[test]
    fn rules_errors() {
        assert!(parse("## project: a\nshare: maybe\n", &home()).is_err());
        assert!(parse("## project: a\n## project: a\n", &home()).is_err());
        assert!(parse("## project:\n", &home()).is_err());
        assert!(parse("## project: a\n- github.com/me\n", &home()).is_err());
        assert!(parse("## project: a\n- *.com/me/x\n", &home()).is_err());
    }

    #[test]
    fn remotes_normalize() {
        for u in ["git@github.com:TedHaley/pondwiki.git", "https://github.com/TedHaley/pondwiki", "https://user@github.com/TedHaley/pondwiki.git",
                  "ssh://git@github.com:22/TedHaley/pondwiki.git", "github.com/TedHaley/pondwiki/"] {
            assert_eq!(family::normalize_url(u), "github.com/tedhaley/pondwiki", "{u}");
        }
    }

    #[test]
    fn patterns_match() {
        assert!(remote_matches("github.com/me/*", "github.com/me/app"));
        assert!(remote_matches("github.com/*/app", "github.com/you/app"));
        assert!(remote_matches("github.com/me/pond*", "github.com/me/pondwiki"));
        assert!(!remote_matches("github.com/me/*", "gitlab.com/me/app"));
        assert!(!remote_matches("github.com/me/*", "github.com/me/a/b"));
        assert!(folder_matches("/Users/me/scratch/**", "/Users/me/scratch"));
        assert!(folder_matches("/Users/me/scratch/**", "/Users/me/scratch/a/b.rs"));
        assert!(!folder_matches("/Users/me/scratch/**", "/Users/me/scratchpad"));
        assert!(folder_matches("/Users/me/*/notes", "/Users/me/x/notes"));
        assert!(!folder_matches("/Users/me/*/notes", "/Users/me/x/y/notes"));
    }

    fn rules() -> Rules {
        parse("## project: work\nshare: yes\ntickets: app, `OPS-`\n- github.com/me/app\n- github.com/org/*\n\n## project: two\nshare: yes\n- github.com/me/lib\n\n\
               ## project: side\nshare: no\n- github.com/me/toy\n- ~/scratch/**\n\n## blocked\n- ticket: SEC-1\n", &home()).unwrap()
    }

    fn rel(repo: Option<&str>, path: &str) -> Rel {
        Rel { repo: repo.map(String::from), path: path.into() }
    }

    #[test]
    fn verdicts_fail_closed() {
        let r = rules();
        assert_eq!(r.verdict(&[rel(Some("github.com/me/app"), "/w/app")]), Verdict::Share(0));
        assert_eq!(r.verdict(&[rel(Some("github.com/me/lib"), "/w/lib"), rel(Some("github.com/org/x"), "/w/x/a.rs")]), Verdict::Share(0),
                   "two shared projects: the first in the file");
        assert_eq!(r.verdict(&[rel(Some("github.com/me/app"), "/w/app"), rel(Some("github.com/me/toy"), "/w/toy/a.rs")]), Verdict::Side(2),
                   "a side project in the mix: it stays local");
        assert_eq!(r.verdict(&[rel(Some("github.com/me/app"), "/w/app"), rel(None, "/Users/me/scratch/n.md")]), Verdict::Side(2));
        assert_eq!(r.verdict(&[rel(Some("github.com/you/other"), "/w/o")]), Verdict::Unlisted);
        assert_eq!(r.verdict(&[rel(Some("github.com/me/app"), "/w/app"), rel(Some("github.com/work/x"), "/w/x/a.rs")]), Verdict::Unlisted,
                   "a repo in no project in the mix: it stays local");
        assert_eq!(r.verdict(&[rel(Some("github.com/me/app"), "/w/app"), rel(None, "/tmp/n.md")]), Verdict::Share(0));
        assert_eq!(r.verdict(&[rel(None, "/Users/me")]), Verdict::NoRepo);
        assert_eq!(r.verdict(&[]), Verdict::NoRepo);
        assert!(r.blocked(&[("ticket".into(), "SEC-1".into())]));
        assert!(!r.blocked(&[("ticket".into(), "SEC-2".into())]));
        assert_eq!(r.projects[0].tickets, ["APP-", "OPS-"]);
        assert!(r.projects[0].has_ticket("app-7") && r.projects[0].has_ticket("OPS-1"));
        assert!(!r.projects[0].has_ticket("APPX-1") && !r.projects[1].has_ticket("APP-7"));
        assert!(parse("## project: a\ntickets: A/B\n", &home()).is_err());
        assert_eq!(r.of_repo("github.com/me/toy"), Some(("side", false)));
        assert_eq!(r.of_repo("github.com/x/y"), None);
    }

    #[test]
    fn text_is_capped_at_a_char_boundary() {
        assert_eq!(cap_text("abc", 10), "abc");
        let s = "aé".repeat(10);
        let c = cap_text(&s, 4);
        assert_eq!(c, "aéa");
        assert!(cap_text(&"é".repeat(TEXT_CAP), TEXT_CAP).len() <= TEXT_CAP);
    }

    #[test]
    fn source_refs_are_stable() {
        let salt = "00".repeat(32);
        let a = hashed(&salt, "claude:abc#3");
        assert_eq!(a, hashed(&salt, "claude:abc#3"));
        assert_eq!(a.len(), 64);
        assert_ne!(a, hashed(&salt, "claude:abc#4"));
        assert_ne!(a, hashed(&"11".repeat(32), "claude:abc#3"));
        let mut h = Sha256::new();
        h.update(format!("{salt}claude:abc#3").as_bytes());
        assert_eq!(a, h.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>());
    }

    #[test]
    fn times_are_rfc3339() {
        assert_eq!(rfc3339("2026-10-18T23:20:56.201Z").as_deref(), Some("2026-10-18T23:20:56.201Z"));
        assert_eq!(rfc3339("2026-07-04T21:40:45.939741+00:00").as_deref(), Some("2026-07-04T21:40:45.939Z"));
        assert_eq!(rfc3339("nope"), None);
    }

    fn vec_blob(x: f32) -> Vec<u8> {
        vectors::to_blob(&vec![x; DIM])
    }

    /// An index with one shared session (two exchanges), one session that also touched a side project, one session
    /// with a blocked ticket, an unlisted session, and two memories.
    fn index() -> store::Db {
        let db = store::Db::memory(crate::db::SCHEMA).unwrap();
        db.tx(|t| {
            for (id, project) in [("claude:s1", "/w/app"), ("claude:s2", "/w/app"), ("claude:s3", "/w/app"), ("claude:s4", "/w/other"),
                                  ("claude:memory/-w-app/rule", "/w/app"), ("claude:memory/-Users-me/home", "/Users/me")] {
                t.execute("INSERT INTO sessions(id, project, started, updated) VALUES(?, ?, '2026-12-01T10:00:00Z', '2026-12-02T10:00:00Z')",
                          [id, project])?;
            }
            let ex = |sid: &str, k: i64, prompt: &str, reply: &str, files: &str, vec: Option<Vec<u8>>| {
                t.execute("INSERT INTO exchanges(session_id, k, ts, hash, prompt, reply, files, vec, branch) VALUES(?,?,?,?,?,?,?,?,?)",
                          rusqlite::params![sid, k, "2026-12-01T10:00:00.000Z", "h", prompt, reply, files, vec, "feature/secret"])
            };
            ex("claude:s1", 0, "fix login for APP-7 and ABC-9 in /Users/me/w/app/a.rs", "see https://github.com/Me/App/pull/12 and https://github.com/you/other/pull/3","[\"/w/app/a.rs\"]", Some(vec_blob(0.5)))?;
            ex("claude:s1", 1, "and the tests", &"é".repeat(TEXT_CAP), "[]", None)?;
            ex("claude:s2", 0, "copy the toy", "done", "[\"/w/toy/b.rs\"]", Some(vec_blob(0.5)))?;
            ex("claude:s3", 0, "SEC-1 work", "ok", "[]", Some(vec_blob(0.5)))?;
            ex("claude:s4", 0, "other", "ok", "[]", Some(vec_blob(0.5)))?;
            t.execute("INSERT INTO chunks(session_id, idx, text, vec) VALUES('claude:memory/-w-app/rule', 0, 'rule: use x', ?)",
                      [vec_blob(0.25)])?;
            t.execute("INSERT INTO chunks(session_id, idx, text, vec) VALUES('claude:memory/-Users-me/home', 0, 'home: y', ?)",
                      [vec_blob(0.25)])?;
            Ok(())
        }).unwrap();
        db
    }

    fn fake_repos() -> Repos<'static> {
        Repos::new(|p: &Path| {
            let s = p.to_string_lossy();
            if s.starts_with("/w/app") { Some("github.com/me/app".into()) }
            else if s.starts_with("/w/toy") { Some("github.com/me/toy".into()) }
            else if s.starts_with("/w/other") { Some("github.com/you/other".into()) }
            else { None }
        })
    }

    #[test]
    fn a_run_exports_the_right_records_in_the_right_shape() {
        let db = index();
        let salt = "ab".repeat(32);
        let mut got: Vec<Record> = Vec::new();
        let t = db.read(|c| Ok(run(c, &rules(), &salt, &home(), &Opts::default(), &mut fake_repos(), &mut |r| {
            got.push(r);
            Ok(())
        }))).unwrap().unwrap();
        // s1#0 and the app memory export; s1#1 has no vector; s2 touched the side project; s3 is blocked; s4 is
        // unlisted; the home memory has no repo
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(t.shared["work"], Counts { exchanges: 1, memories: 1, no_vector: 1, blocked: 1, no_time: 0 });
        assert_eq!(t.side["side"].exchanges, 1);
        assert_eq!(t.unlisted.exchanges, 1);
        assert_eq!(t.no_repo.memories, 1);
        assert_eq!(t.repos["github.com/me/toy"], RepoCounts { ex_local: 1, ..Default::default() });
        assert_eq!(t.repos[NO_REMOTE].mem_local, 1);

        let v = got[0].to_json();
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["kind", "project", "source_ref", "text", "embedding", "subjects", "created_at"]);
        assert_eq!(v["kind"], "session");
        assert_eq!(v["project"], "work");
        assert_eq!(v["source_ref"], hashed(&salt, "claude:s1#0"));
        assert_eq!(v["embedding"].as_array().unwrap().len(), DIM);
        assert_eq!(v["embedding"][0], 0.5);
        assert_eq!(v["created_at"], "2026-12-01T10:00:00.000Z");
        assert_eq!(v["subjects"], json!([
            {"kind": "repo", "value": "github.com/me/app"},
            {"kind": "session", "value": hashed(&salt, "claude:s1")},
            {"kind": "pr", "value": "github.com/me/app/pull/12"},
            {"kind": "ticket", "value": "APP-7"},
        ]));
        let line = v.to_string();
        for secret in ["/Users/me", "claude:s1", "feature/secret"] {
            assert!(!line.contains(secret), "{secret} is in {line}");
        }
        assert!(v["text"].as_str().unwrap().starts_with("fix login for APP-7 and ABC-9 in ~/w/app/a.rs\n\nsee "));

        let m = got[1].to_json();
        assert_eq!(m["kind"], "memory");
        assert_eq!(m["source_ref"], hashed(&salt, "claude:memory/-w-app/rule#0"));
        assert_eq!(m["text"], "rule: use x");
        assert_eq!(m["subjects"], json!([{"kind": "repo", "value": "github.com/me/app"}]));
        assert_eq!(m["created_at"], "2026-12-02T10:00:00.000Z");
    }

    #[test]
    fn a_run_filters_by_project_and_time() {
        let db = index();
        let salt = "ab".repeat(32);
        let count = |opts: Opts| {
            let mut n = 0;
            db.read(|c| Ok(run(c, &rules(), &salt, &home(), &opts, &mut fake_repos(), &mut |_| {
                n += 1;
                Ok(())
            }).unwrap())).unwrap();
            n
        };
        assert_eq!(count(Opts { project: Some("two".into()), since: None }), 0);
        assert_eq!(count(Opts { project: Some("work".into()), since: None }), 2);
        let since = chrono::DateTime::parse_from_rfc3339("2026-12-01T12:00:00Z").unwrap().with_timezone(&chrono::Utc);
        assert_eq!(count(Opts { project: None, since: Some(since) }), 1, "only the memory is newer");
    }

    #[test]
    fn the_salt_is_made_once_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("share-salt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = salt(&dir).unwrap();
        assert_eq!(a.len(), 64);
        assert_eq!(salt(&dir).unwrap(), a);
        assert_eq!(std::fs::metadata(dir.join(SALT_FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
