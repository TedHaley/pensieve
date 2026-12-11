//! Claude Code's memory files in RAM: `MemCache` holds each live memory's metadata, its chunk ids and their vectors,
//! so that the memory hook, the `memory` tool and the duplicate check of `remember` never read SQLite or a file on
//! their path.
//!
//! The cache is rebuilt eagerly, on the thread that changed a memory (the watch, a sweep, `remember`, `forget`),
//! before that thread returns. Readers clone an `Arc` and never wait for a rebuild. A daemon builds it once at start
//! (`memory_rebuild`); `mem_cache` builds it on first use when nobody did yet (tests, the CLI).
//!
//! A memory's metadata comes from its file (the file is the truth); its family from `family::of_folder`. Use counts
//! (`use_score`, `ignored`) come from store.db, which this crate does not see: they stay 0 here until the app sets
//! them (spec 7.4).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use regex::Regex;
use sha2::{Digest, Sha256};
use store::rusqlite;

use crate::memfile::{self, Type};
use crate::{Index, family, vectors};

/// A word is rare when at most this share of the live memories hold it (at least one memory may hold it).
/// Start value; eval B sweeps 0.05, 0.08, 0.12 (spec 7.3).
pub const RARE_MAX_DF: f32 = 0.08;
/// A memory whose status words are older than this may be stale.
pub const STALE_DAYS: f64 = 14.0;

// The ranker's constants (spec 7.3). Every one is a start value: eval B (hook) and eval D (tool) set them, and none
// of them makes a memory pass a floor; the floors themselves come from the Embed trait and are None until measured.
/// Penalty of a project memory (or one of unknown type) of another repo family. Start; sweep 0, 0.02, 0.04, 0.08.
pub const CROSS_PROJECT: f32 = 0.04;
/// A hook hit that shares no rare word with the prompt passes when its gate is this far above the floor. Start;
/// sweep 0.03 to 0.08.
pub const STRONG_MARGIN: f32 = 0.05;
/// A memory whose status words may be stale needs this much more than the floor in the hook. Start.
pub const STALE_MARGIN: f32 = 0.02;
/// Hook rows within this of the top row's order are kept. Start; sweep 0.02 to 0.06.
pub const HOOK_BAND: f32 = 0.03;
/// The floor the hook's shadow mode ranks with while `memory_prompt_floor` is None: the start of eval A's sweep
/// (0.78 to 0.92), so that shadow logs every candidate the sweep can keep. Never used to show a card.
pub const HOOK_FLOOR_START: f32 = 0.78;
/// Cards the hook shows at most (setting `memory_hook_cards`, at most HOOK_CARDS_MAX).
pub const HOOK_CARDS: usize = 2;
pub const HOOK_CARDS_MAX: usize = 3;
/// `memory` tool rows within this of the top row's order are kept. Measured with QUERY_FLOOR (eval D, same data): at
/// 0.75, a band of 0.12 (decisions' NEAR_TOP, the start value) gave precision@5 0.71 on all 30 queries; 0.06 gave
/// 0.81 on fold A and 0.83 on fold B, with recall@5 0.59 and 0.67.
pub const TOOL_BAND: f32 = 0.06;

/// The hook's floor for EmbeddingGemma: None, because no setting met the bar (measured 2026-12-08 on a copy of the
/// real index, 227 memory files; labels by agents, the hardest cases listed for the user to settle in the eval
/// write-up). Eval A/B: 120 prompts (110 real prompts of the last 31 days from 34 sessions, 7 probes, 3 written for
/// a memory folder that has no transcripts), 55 must-show labels, two folds of 60 split by session. Floor curve
/// with the start constants, fold A | fold B (cards shown, shown-precision, must-show recall):
///   0.70: 66 0.41 0.29 | 65 0.54 0.76      0.74: 29 0.48 0.18 | 24 0.79 0.67      0.76: 8 0.50 0.09 | 15 0.93 0.62
///   0.78:  3 1.00 0.09 | 10 1.00 0.48      0.80:  2 1.00 0.06 |  8 1.00 0.38      0.83: nothing shown
/// Over a grid of CROSS_PROJECT, STRONG_MARGIN, RARE_MAX_DF, HOOK_BAND, cards, lexical confirm on or off, a top-1
/// minus top-2 margin and card vectors, the best fold-A recall at shown-precision >= 0.90 was 0.18 (target 0.50).
/// Relevant and unrelated memories sit at the same raw cosines (0.70 to 0.78) for most prompts. Another model needs
/// its own measurement.
pub const HOOK_FLOOR: Option<f32> = None;

/// The `memory` tool's floor for EmbeddingGemma (2026-12-08, same index copy). Eval D: 30 topic queries, 15 with a
/// known memory (best cosine 0.761 to 0.867) and 15 with none (best cosine 0.586 to 0.724), two folds. Picked on
/// fold A as the floor and band with the best recall@5 at precision@5 >= 0.80 that still returns
/// no-hive-no-medallion for the hive/silver topic: fold A precision@5 0.81, recall@5 0.59, 8/8 queries with a hit,
/// 8/8 no-memory queries empty; fold B 0.83, 0.67, 7/7, 7/7. With TOOL_BAND 0.12, precision@5 reaches 0.80 only at
/// 0.79, where the hive topic (0.777) returns nothing. Another model needs its own measurement.
pub const QUERY_FLOOR: f32 = 0.75;

/// The duplicate check's floor for EmbeddingGemma (2026-12-08, same index copy). Eval E: 20 new memories that
/// restate a live one in other words (cosine to it 0.763 to 0.888) and 20 related but distinct facts (best cosine
/// 0.688 to 0.799). The lowest floor with false-block <= 0.05 on fold A was 0.79, which blocked 1 of 10 distinct
/// facts on fold B; 0.80 blocks none on either fold and catches 17/20 (0.85, the start of the spec's sweep, catches
/// 6/20). This choice saw both folds, so it has no held-out check; the nearest distinct fact is 0.001 below it. A
/// false block costs the agent one call with force_new. Another model needs its own measurement.
pub const DUP_FLOOR: f32 = 0.80;
/// Order bonus of a memory of the caller's family. Reorders passing rows only. Start.
pub const FAMILY_BONUS: f32 = 0.02;
/// Order weight of `use_score`. Reorders passing rows only; set after 4 weeks of field data (eval H). Start.
pub const USE_WEIGHT: f32 = 0.02;
/// Order penalty of a memory that the hook showed often and nobody used. Start, as USE_WEIGHT.
pub const IGNORE_PENALTY: f32 = 0.02;
/// Decayed 'shown' count from which a memory with no use is ignored.
pub const IGNORED_MIN_SHOWS: f32 = 6.0;
/// Half-life of a use, in days.
pub const USE_HALF_LIFE_DAYS: f64 = 30.0;
/// Decayed uses at which `use_score` is 1.
pub const USE_SAT: f32 = 3.0;
/// A memory younger than this has a `use_score` of at least 0.5.
pub const NEW_DAYS: f64 = 14.0;

static GEN: AtomicU64 = AtomicU64::new(0);
static STATUS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(TODO|WIP)\b|(?i:\b(draft PR|in progress|blocked)\b)").expect("regex"));

/// The prefix of every memory session id: `claude:memory/<folder>/<stem>`.
pub const ID_PREFIX: &str = "claude:memory/";

#[derive(Debug, Clone, Default)]
pub struct Mem {
    /// `claude:memory/<folder>/<stem>`
    pub id: String,
    /// The project folder's name (`-Users-me-app`).
    pub folder: String,
    pub stem: String,
    pub path: String,
    pub name: String,
    pub description: String,
    pub mtype: Option<Type>,
    /// The frontmatter's `modified`, else the session's time.
    pub modified: Option<String>,
    pub family: Option<String>,
    /// Lowercase words of name, description and body that few memories hold (RARE_MAX_DF), minus stop words.
    pub rare: HashSet<String>,
    pub use_score: f32,
    pub ignored: bool,
    /// The body has status words (TODO, draft PR, WIP, in progress, blocked) and is older than STALE_DAYS.
    pub stale_status: bool,
}

/// The memories that index.db holds, with their chunks' vectors in one contiguous array.
#[derive(Debug, Default)]
pub struct MemCache {
    /// Goes up with each build (`gen` in the spec; a reserved word in Rust 2024).
    pub generation: u64,
    pub mems: Vec<Mem>,
    /// Ids of the memory chunks in `chunks`, the allow list of a vector search over memories.
    pub chunk_ids: Vec<i64>,
    /// `dim` floats per chunk, in the order of `chunk_ids`. A chunk without a vector is zeros.
    pub vecs: Vec<f32>,
    /// The index in `mems` of each chunk.
    pub chunk_mem: Vec<u32>,
    pub dim: usize,
    by_id: HashMap<String, usize>,
}

impl MemCache {
    pub fn chunk_ids(&self) -> &[i64] {
        &self.chunk_ids
    }

    /// The vector of chunk `i` (an index into `chunk_ids`).
    pub fn vec(&self, i: usize) -> &[f32] {
        &self.vecs[i * self.dim..(i + 1) * self.dim]
    }

    pub fn get(&self, id: &str) -> Option<&Mem> {
        self.by_id.get(id).map(|&i| &self.mems[i])
    }

    pub fn len(&self) -> usize {
        self.mems.len()
    }

    pub fn is_empty(&self) -> bool {
        self.mems.is_empty()
    }
}

/// sha256 of `bytes`, lowercase hex: the sha of a memory file's version.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// (folder, stem) of a memory session id.
pub fn split_id(id: &str) -> Option<(&str, &str)> {
    id.strip_prefix(ID_PREFIX)?.split_once('/')
}

/// The id of the memory file at `path` (`<projects>/<folder>/memory/<stem>.md`).
pub fn id_of(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_string_lossy();
    let mem = path.parent()?;
    if mem.file_name()? != "memory" {
        return None;
    }
    let folder = mem.parent()?.file_name()?.to_string_lossy();
    Some(format!("{ID_PREFIX}{folder}/{stem}"))
}

/// Whether `path` is a memory topic file that pond.wiki indexes: `<folder>/memory/<name>.md`, not MEMORY.md (the
/// index Claude Code loads) and not a dot file (a temp file of a writer).
pub fn is_topic_file(path: &Path) -> bool {
    let Some(name) = path.file_name().map(|n| n.to_string_lossy()) else { return false };
    name.ends_with(".md") && name != "MEMORY.md" && !name.starts_with('.')
        && path.parent().and_then(Path::file_name).is_some_and(|m| m == "memory")
}

/// The pull requests, ticket keys and file paths that a text names, each once, in the order of first mention.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Refs {
    /// `#1105`, or the URL of a pull request.
    pub prs: Vec<String>,
    pub tickets: Vec<String>,
    pub files: Vec<String>,
}

impl Refs {
    pub fn is_empty(&self) -> bool {
        self.prs.is_empty() && self.tickets.is_empty() && self.files.is_empty()
    }
}

static PR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bhttps?://[^\s)>\]]+/pull/\d+\b|(?:^|[^\w&#])#(\d{3,5})\b").expect("regex"));
static LINE_SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(:\d+){1,2}$").expect("regex"));

fn push_once(list: &mut Vec<String>, v: String) {
    if !list.contains(&v) {
        list.push(v);
    }
}

/// The refs of a memory's text (spec 5.1): pull requests (`#` and 3 to 5 digits, or a `/pull/<n>` URL), ticket
/// keys (`ABC-123`, not the names of standards such as UTF-8) and file paths (a word with a `/` whose last part
/// has an extension; not a URL).
pub fn refs_in(text: &str) -> Refs {
    let mut r = Refs::default();
    for c in PR.captures_iter(text) {
        let v = match c.get(1) {
            Some(n) => format!("#{}", n.as_str()),
            None => c[0].to_string(),
        };
        push_once(&mut r.prs, v);
    }
    for c in crate::thoughts::TICKET.captures_iter(text) {
        if !crate::thoughts::NOT_TICKETS.contains(&&c[1]) {
            push_once(&mut r.tickets, c[0].to_string());
        }
    }
    for word in text.split(|c: char| c.is_whitespace() || "()[]<>\"'`,;|*".contains(c)) {
        let w = word.trim_end_matches(['.', ':', '!', '?']);
        if !w.contains('/') || w.contains("://") || w.starts_with("www.") {
            continue;
        }
        let w = LINE_SUFFIX.replace(w, "");
        let last = w.rsplit('/').next().unwrap_or("");
        let ok = last.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty() && !ext.is_empty() && ext.len() <= 8
                && ext.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) && ext.chars().all(|c| c.is_ascii_alphanumeric())
        });
        if ok {
            push_once(&mut r.files, w.into_owned());
        }
    }
    r
}

/// A live memory near a query vector: its best chunk's score.
#[derive(Debug, Clone, PartialEq)]
pub struct Near {
    pub id: String,
    pub score: f32,
    pub description: String,
    pub modified: Option<String>,
}

fn days_since(ts: &str) -> Option<f64> {
    let t = secs_of(ts)?;
    Some((store::now() - t) / 86400.0)
}

/// The cache from index.db's memory chunks and the files.
fn build(ix: &Index) -> MemCache {
    let dim = ix.embedder.dim();
    let home = ix.config().home.clone();
    type Row = (i64, String, Option<Vec<u8>>, Option<String>, Option<String>, Option<String>);
    let rows: Vec<Row> = ix.db.read(|c| {
        c.prepare("SELECT c.id, c.session_id, c.vec, c.text, s.path, COALESCE(s.updated, s.started) FROM chunks c \
                   LEFT JOIN sessions s ON s.id = c.session_id WHERE c.session_id LIKE 'claude:memory/%' \
                   ORDER BY c.session_id, c.idx, c.id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()
    }).unwrap_or_default();
    let mut cache = MemCache { generation: GEN.fetch_add(1, Ordering::Relaxed) + 1, dim, ..Default::default() };
    let mut texts: Vec<String> = Vec::new();
    let mut families: HashMap<String, Option<String>> = HashMap::new();
    for (cid, sid, vec, text, path, updated) in rows {
        let i = match cache.by_id.get(&sid) {
            Some(&i) => i,
            None => {
                let (folder, stem) = split_id(&sid).map(|(f, s)| (f.to_string(), s.to_string())).unwrap_or_default();
                let path = path.unwrap_or_default();
                let file = (!path.is_empty()).then(|| std::fs::read(&path).ok()).flatten()
                    .map(|b| String::from_utf8_lossy(&b).into_owned());
                let m = file.as_deref().map(memfile::parse).unwrap_or_default();
                let family = match families.get(&folder) {
                    Some(f) => f.clone(),
                    None => {
                        let f = Path::new(&path).parent().and_then(Path::parent)
                            .filter(|_| !path.is_empty()).and_then(|p| family::of_folder(p, &home));
                        families.insert(folder.clone(), f.clone());
                        f
                    }
                };
                cache.mems.push(Mem {
                    id: sid.clone(), folder, name: m.name.clone().unwrap_or_else(|| stem.clone()), stem, path,
                    description: m.description.clone().unwrap_or_default(), mtype: m.mtype,
                    modified: m.modified.clone().or(updated), family, ..Default::default()
                });
                texts.push(String::new());
                cache.by_id.insert(sid.clone(), cache.mems.len() - 1);
                cache.mems.len() - 1
            }
        };
        texts[i].push_str(&text.unwrap_or_default());
        texts[i].push('\n');
        cache.chunk_ids.push(cid);
        cache.chunk_mem.push(i as u32);
        let v = vec.map(|b| vectors::from_blob(&b)).filter(|v| v.len() == dim).unwrap_or_else(|| vec![0.0; dim]);
        cache.vecs.extend_from_slice(&v);
    }
    // the chunk text is "name: description\n\nbody", so it holds every word of the three
    let words: Vec<HashSet<String>> = texts.iter().map(|t| content_words(t)).collect();
    let mut df: HashMap<&str, usize> = HashMap::new();
    for ws in &words {
        for w in ws {
            *df.entry(w.as_str()).or_default() += 1;
        }
    }
    let cap = ((RARE_MAX_DF * cache.mems.len() as f32).floor() as usize).max(1);
    let uses = ix.mem_use.read().unwrap_or_else(|e| e.into_inner()).clone().map(|f| f()).unwrap_or_default();
    for (i, ws) in words.iter().enumerate() {
        cache.mems[i].rare = ws.iter().filter(|w| df.get(w.as_str()).copied().unwrap_or(0) <= cap).cloned().collect();
        let age = cache.mems[i].modified.as_deref().and_then(days_since);
        let old = age.is_some_and(|d| d > STALE_DAYS);
        cache.mems[i].stale_status = old && STATUS.is_match(&texts[i]);
        let u = uses.get(&cache.mems[i].id).copied().unwrap_or_default();
        let (score, ignored) = use_terms(u, age);
        cache.mems[i].use_score = score;
        cache.mems[i].ignored = ignored;
    }
    cache
}

/// The decayed counts of a memory's uses and of the hook's shows of it (spec 7.4), from store.db, which the app
/// reads (`Index::on_memory_use`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Use {
    /// opened and file_read count 1, updated 0.5, each times 0.5^(age days / USE_HALF_LIFE_DAYS), once per session
    /// (or connection) and day.
    pub uses: f32,
    /// The hook's shows, decayed the same way. A show is never a use.
    pub shown: f32,
}

/// Reads the use counts of every memory. Called at each cache build.
pub type UseSource = Arc<dyn Fn() -> HashMap<String, Use> + Send + Sync>;

/// (use_score, ignored) of a memory with these counts, `age_days` after its `modified`.
pub fn use_terms(u: Use, age_days: Option<f64>) -> (f32, bool) {
    let mut score = (u.uses / USE_SAT).min(1.0);
    if age_days.is_some_and(|d| d < NEW_DAYS) {
        score = score.max(0.5);
    }
    (score, u.uses == 0.0 && u.shown >= IGNORED_MIN_SHOWS)
}

/// The words of a text that can tell memories apart: lowercase tokens of 3 characters or more, not all digits, not
/// English stop words.
pub fn content_words(text: &str) -> HashSet<String> {
    static STOP: LazyLock<HashSet<&'static str>> = LazyLock::new(|| crate::sessions::ENGLISH_STOP.split_whitespace().collect());
    crate::decisions::tokens(text).into_iter()
        .filter(|w| w.chars().count() >= 3 && !w.chars().all(|c| c.is_ascii_digit()) && !STOP.contains(w.as_str()))
        .collect()
}

/// Who asks `memory_rank`, which sets its floor, band and filters (spec 7.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The prompt hook: the floor `memory_prompt_floor`, the lexical confirm, the stale margin, HOOK_BAND, and no
    /// memory shown to the session before.
    Hook,
    /// The `memory` tool: the floor `memory_query_floor`, TOOL_BAND; without a floor, plain top-k.
    Tool,
    /// The duplicate check of `remember`: the floor `memory_dup_floor`; memories of other families are left out.
    Dup,
}

/// The context of one ranking.
#[derive(Clone, Copy)]
pub struct Ctx<'a> {
    /// The caller's repo family (`family::key` of its folder); HOME for the home folder; None outside a repo.
    pub family: Option<&'a str>,
    pub mode: Mode,
    pub limit: usize,
    /// The floor to use in place of the embedder's (the hook's shadow mode, which ranks with the sweep's start
    /// value; evals). None: the embedder's floor for the mode.
    pub floor: Option<f32>,
    /// Hook: ids shown to this session, with when (seconds since 1970). Shown again only when the memory's
    /// `modified` is newer than that.
    pub shown: Option<&'a HashMap<String, f64>>,
    /// Only memories that this allows (the tool's type and scope filters).
    pub keep: Option<&'a dyn Fn(&Mem) -> bool>,
}

impl<'a> Ctx<'a> {
    pub fn new(mode: Mode, family: Option<&'a str>, limit: usize) -> Ctx<'a> {
        Ctx { family, mode, limit, floor: None, shown: None, keep: None }
    }
}

/// One memory that `memory_rank` kept.
#[derive(Debug, Clone)]
pub struct MemHit {
    pub mem: Mem,
    /// The raw cosine of the memory's best chunk.
    pub sem: f32,
    /// sem plus the scope term: what the floor tests.
    pub gate: f32,
    /// gate plus the order terms (family bonus, use, ignore): what sorts and bands the rows.
    pub order: f32,
    /// The memory's family is the caller's.
    pub same_family: bool,
    /// Hook: the memory has status words older than STALE_DAYS; its card says the status may be stale.
    pub stale: bool,
}

/// What `memory_rank` gives back.
#[derive(Debug, Clone, Default)]
pub struct Ranked {
    pub hits: Vec<MemHit>,
    /// The floor that was used. None: no measured floor for this model (the hook returns nothing, the tool returns
    /// plain top-k, the duplicate check is skipped).
    pub floor: Option<f32>,
}

/// Whether two family keys are one family. HOME is a family only of itself.
fn same(a: Option<&str>, b: Option<&str>) -> bool {
    matches!((a, b), (Some(x), Some(y)) if x == y)
}

/// The scope term of a memory for a caller in `family` (spec 7.1): 0, or −CROSS_PROJECT for a project memory (or
/// one of unknown type) of another known family. HOME and None, on either side, are neutral.
pub fn scope_term(m: &Mem, family: Option<&str>) -> f32 {
    let neutral = |f: Option<&str>| f.is_none_or(|f| f == family::HOME);
    if same(m.family.as_deref(), family) || neutral(m.family.as_deref()) || neutral(family) {
        return 0.0;
    }
    match m.mtype {
        Some(Type::Feedback | Type::User | Type::Reference) => 0.0,
        _ => -CROSS_PROJECT,
    }
}

/// Seconds since 1970 of a stored time: RFC 3339, or a date (YYYY-MM-DD) at its start, UTC.
pub fn secs_of(ts: &str) -> Option<f64> {
    crate::thoughts::seconds(ts.trim()).or_else(|| {
        let d = chrono::NaiveDate::parse_from_str(ts.trim().get(..10)?, "%Y-%m-%d").ok()?;
        Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp() as f64)
    })
}

impl Index {
    /// Build the memory cache again now, on this thread. Call after a memory was indexed, deleted or changed.
    pub fn memory_rebuild(&self) {
        // one build at a time, read and store: a build that read the chunks before a change cannot finish after a
        // build that read them after it and put the older cache back
        static BUILD: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = BUILD.lock().unwrap_or_else(|e| e.into_inner());
        let c = Arc::new(build(self));
        *self.mem.write().unwrap_or_else(|e| e.into_inner()) = Some(c);
    }

    /// The memory cache, built on first use when no one built it yet.
    pub fn mem_cache(&self) -> Arc<MemCache> {
        if let Some(c) = self.mem_cache_built() {
            return c;
        }
        self.memory_rebuild();
        self.mem_cache_built().unwrap_or_default()
    }

    /// The memory cache when it is built; never builds (the hook's path).
    pub fn mem_cache_built(&self) -> Option<Arc<MemCache>> {
        self.mem.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The live memories that `keep` allows, by the raw cosine of their best chunk with `q` (a unit query
    /// vector), best first. Empty when `q` is not of the model's size.
    pub fn memory_near(&self, q: &[f32], keep: &dyn Fn(&Mem) -> bool) -> Vec<Near> {
        let c = self.mem_cache();
        if q.len() != c.dim || c.dim == 0 {
            return Vec::new();
        }
        let mut best = vec![f32::NEG_INFINITY; c.mems.len()];
        for (i, &m) in c.chunk_mem.iter().enumerate() {
            let s: f32 = c.vec(i).iter().zip(q).map(|(a, b)| a * b).sum();
            let m = m as usize;
            if s > best[m] {
                best[m] = s;
            }
        }
        let mut out: Vec<Near> = c.mems.iter().zip(best).filter(|(m, s)| s.is_finite() && keep(m))
            .map(|(m, s)| Near { id: m.id.clone(), score: s, description: m.description.clone(), modified: m.modified.clone() })
            .collect();
        out.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
        out
    }

    /// Where the cache reads the use counts of each memory (store.db, which the app owns). Takes effect at the
    /// next build.
    pub fn on_memory_use(&self, f: impl Fn() -> HashMap<String, Use> + Send + Sync + 'static) {
        *self.mem_use.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    }

    /// The one ranker of memories (spec 7.1), for the hook, the `memory` tool and the duplicate check. `q` is a
    /// unit query vector, `words` the query's `content_words`.
    ///
    /// The floor tests `gate` = raw cosine of the best chunk + the scope term, and nothing else: no word share, use
    /// or bonus helps a memory pass. In the hook, a row that passed must also share a rare word with the prompt or
    /// pass by STRONG_MARGIN, a memory with stale status words needs STALE_MARGIN more, and a memory already shown
    /// to the session is left out until its `modified` changes. Then `order` (gate + family bonus + use − ignore)
    /// sorts the rows, the band keeps those near the top, and `limit` cuts. Ties: the newer `modified` first.
    ///
    /// Without a floor (none measured for the model, none given in `ctx`), the hook and the duplicate check get no
    /// rows, and the tool gets plain top-k by order. The hook never builds the cache: before the first build it
    /// gets nothing.
    pub fn memory_rank(&self, q: &[f32], words: &[String], ctx: &Ctx) -> Ranked {
        let floor = ctx.floor.or_else(|| match ctx.mode {
            Mode::Hook => self.embedder.memory_prompt_floor(),
            Mode::Tool => self.embedder.memory_query_floor(),
            Mode::Dup => self.embedder.memory_dup_floor(),
        });
        let empty = Ranked { hits: Vec::new(), floor };
        if floor.is_none() && ctx.mode != Mode::Tool {
            return empty;
        }
        let c = match ctx.mode {
            Mode::Hook => match self.mem_cache_built() {
                Some(c) => c,
                None => return empty,
            },
            _ => self.mem_cache(),
        };
        if c.dim == 0 || q.len() != c.dim || q.iter().all(|x| *x == 0.0) {
            return empty;
        }
        let mut best = vec![f32::NEG_INFINITY; c.mems.len()];
        for (i, &m) in c.chunk_mem.iter().enumerate() {
            let s = crate::vectors::dot(c.vec(i), q);
            let m = m as usize;
            if s > best[m] {
                best[m] = s;
            }
        }
        let words: HashSet<&str> = words.iter().map(String::as_str).collect();
        let neutral = |f: Option<&str>| f.is_none_or(|f| f == family::HOME);
        let mut hits: Vec<MemHit> = Vec::new();
        for (m, sem) in c.mems.iter().zip(best) {
            if !sem.is_finite() || ctx.keep.is_some_and(|k| !k(m)) {
                continue;
            }
            let same_family = same(m.family.as_deref(), ctx.family);
            if ctx.mode == Mode::Dup && !same_family && !neutral(m.family.as_deref()) {
                continue;
            }
            let gate = sem + scope_term(m, ctx.family);
            if let Some(f) = floor {
                if gate < f {
                    continue;
                }
                if ctx.mode == Mode::Hook {
                    let lexical = m.rare.iter().any(|w| words.contains(w.as_str()));
                    if !lexical && gate < f + STRONG_MARGIN {
                        continue;
                    }
                    if m.stale_status && gate < f + STALE_MARGIN {
                        continue;
                    }
                    let shown_at = ctx.shown.and_then(|s| s.get(&m.id));
                    if let Some(&at) = shown_at && !m.modified.as_deref().and_then(secs_of).is_some_and(|t| t > at) {
                        continue;
                    }
                }
            }
            let order = gate + if same_family { FAMILY_BONUS } else { 0.0 } + USE_WEIGHT * m.use_score
                - if m.ignored { IGNORE_PENALTY } else { 0.0 };
            hits.push(MemHit { mem: m.clone(), sem, gate, order, same_family, stale: m.stale_status });
        }
        let newer = |h: &MemHit| h.mem.modified.as_deref().and_then(secs_of).unwrap_or(0.0);
        hits.sort_by(|a, b| b.order.total_cmp(&a.order).then_with(|| newer(b).total_cmp(&newer(a))).then_with(|| a.mem.id.cmp(&b.mem.id)));
        let band = match (ctx.mode, floor) {
            (Mode::Hook, _) => Some(HOOK_BAND),
            (Mode::Tool, Some(_)) => Some(TOOL_BAND),
            _ => None,
        };
        if let (Some(b), Some(top)) = (band, hits.first().map(|h| h.order)) {
            hits.retain(|h| h.order >= top - b);
        }
        hits.truncate(ctx.limit);
        Ranked { hits, floor }
    }

    /// Index one memory file now (`remember`, `restore`, the watch), then rebuild the cache. Ok(false): the file is
    /// gone, and its rows were removed; or it is not indexed (a project folder in a temp folder).
    pub fn index_memory(&self, path: &Path) -> Result<bool, String> {
        let cfg = self.config();
        let ok = match std::fs::metadata(path) {
            Ok(m) if m.is_file() => {
                let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64()).unwrap_or(0.0);
                self.index_session_now(&cfg, "claude", path, (mtime, m.len() as i64))?
            }
            _ => {
                if let Some(id) = id_of(path) {
                    self.delete_sessions(&[id]);
                }
                false
            }
        };
        self.memory_rebuild();
        Ok(ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("pondwiki-memory-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn file(name: &str, desc: &str, ty: &str, modified: &str, body: &str) -> String {
        format!("---\nname: {name}\ndescription: \"{desc}\"\nmetadata:\n  node_type: memory\n  type: {ty}\n  modified: {modified}\n---\n\n{body}\n")
    }

    #[test]
    fn ids_and_topic_files() {
        let p = Path::new("/h/.claude/projects/-h-app/memory/no-hive.md");
        assert_eq!(id_of(p).as_deref(), Some("claude:memory/-h-app/no-hive"));
        assert_eq!(split_id("claude:memory/-h-app/no-hive"), Some(("-h-app", "no-hive")));
        assert!(is_topic_file(p));
        assert!(!is_topic_file(Path::new("/h/.claude/projects/-h-app/memory/MEMORY.md")));
        assert!(!is_topic_file(Path::new("/h/.claude/projects/-h-app/memory/.no-hive.pondwiki-1-0.tmp")));
        assert!(!is_topic_file(Path::new("/h/.claude/projects/-h-app/memory/.x.md")));
        assert!(!is_topic_file(Path::new("/h/.claude/projects/-h-app/notes.md")));
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn refs_are_found_in_text() {
        let r = refs_in("Draft PR #1105 (see https://github.com/acme/pipe/pull/2211) fixes DP-4708 and ABC-12; \
                         not UTF-8 or SHA-256. Edit `core/pipelines/person.py:42` and src/a.rs, not https://x.io/a/b.html \
                         nor color #ff0000 nor &#1234; nor #12. Again #1105 and DP-4708 in ~/notes/plan.md.");
        assert_eq!(r.prs, vec!["#1105", "https://github.com/acme/pipe/pull/2211"]);
        assert_eq!(r.tickets, vec!["DP-4708", "ABC-12"]);
        assert_eq!(r.files, vec!["core/pipelines/person.py", "src/a.rs", "~/notes/plan.md"]);
        assert!(refs_in("plain words only").is_empty());
        assert_eq!(serde_json::to_value(refs_in("#123")).unwrap(), serde_json::json!({"prs": ["#123"], "tickets": [], "files": []}));
    }

    #[test]
    fn near_ranks_by_the_best_chunk() {
        let home = tmp("near");
        let mem = home.join(".claude/projects/-work-app/memory");
        std::fs::create_dir_all(&mem).unwrap();
        let t = "2026-12-01T00:00:00.000Z";
        std::fs::write(mem.join("a.md"), file("a", "zanzibar quokka rule", "feedback", t, "The zanzibar quokka rule.")).unwrap();
        std::fs::write(mem.join("b.md"), file("b", "tabs over spaces", "feedback", t, "Use tabs.")).unwrap();
        let ix = Index::memory(Arc::new(testing::Words(64)), crate::Config::new(serde_json::json!({}), home.clone())).unwrap();
        ix.sync_sessions(None, None, &|_| {});
        let q = ix.embed_query("zanzibar quokka");
        let near = ix.memory_near(&q, &|_| true);
        assert_eq!(near.len(), 2);
        assert_eq!(near[0].id, "claude:memory/-work-app/a");
        assert!(near[0].score > near[1].score);
        assert!(ix.memory_near(&q, &|m| m.stem == "b").iter().all(|n| n.id.ends_with("/b")));
        assert!(ix.memory_near(&[1.0], &|_| true).is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_cache_holds_live_memories_and_is_rebuilt_on_change() {
        let home = tmp("cache");
        let mem = home.join(".claude/projects/-work-app/memory");
        std::fs::create_dir_all(&mem).unwrap();
        let old = "2026-01-01T00:00:00.000Z";
        std::fs::write(mem.join("no-hive.md"), file("no-hive", "No hive_metastore reads; no medallion names", "feedback", old,
            "Blocking in reviews. Use unity catalog instead of hive.")).unwrap();
        std::fs::write(mem.join("pr-status.md"), file("pr-status", "Status of the dedupe work", "project", old,
            "Draft PR #1105 is in progress; dedupe still blocked on review.")).unwrap();
        std::fs::write(mem.join("MEMORY.md"), "- [no hive](no-hive.md) — rule\n").unwrap();
        let ix = Index::memory(Arc::new(testing::Words(64)), crate::Config::new(serde_json::json!({}), home.clone())).unwrap();
        ix.sync_sessions(None, None, &|_| {});
        let c = ix.mem_cache_built().expect("the sweep builds the cache");
        assert_eq!(c.len(), 2);
        assert_eq!(c.chunk_ids().len(), c.chunk_mem.len());
        assert_eq!(c.vecs.len(), c.chunk_ids().len() * 64);
        let hive = c.get("claude:memory/-work-app/no-hive").unwrap();
        assert_eq!(hive.mtype, Some(Type::Feedback));
        assert_eq!(hive.description, "No hive_metastore reads; no medallion names");
        assert_eq!(hive.modified.as_deref(), Some(old));
        assert!(hive.rare.contains("hive_metastore") && hive.rare.contains("unity"), "{:?}", hive.rare);
        assert!(!hive.rare.contains("the") && !hive.rare.contains("in"));
        assert!(!hive.stale_status);
        let pr = c.get("claude:memory/-work-app/pr-status").unwrap();
        assert!(pr.stale_status, "status words older than STALE_DAYS");
        assert!(c.vec(0).iter().any(|x| *x != 0.0));

        // a change of type alone keeps the chunk text, and still shows in the cache
        std::fs::write(mem.join("no-hive.md"), file("no-hive", "No hive_metastore reads; no medallion names", "user", old,
            "Blocking in reviews. Use unity catalog instead of hive.")).unwrap();
        assert!(ix.index_memory(&mem.join("no-hive.md")).unwrap());
        let c2 = ix.mem_cache_built().unwrap();
        assert!(c2.generation > c.generation);
        assert_eq!(c2.get("claude:memory/-work-app/no-hive").unwrap().mtype, Some(Type::User));

        // a deleted file leaves the cache with its rows
        std::fs::remove_file(mem.join("pr-status.md")).unwrap();
        assert!(!ix.index_memory(&mem.join("pr-status.md")).unwrap());
        let c3 = ix.mem_cache_built().unwrap();
        assert_eq!(c3.len(), 1);
        assert!(c3.get("claude:memory/-work-app/pr-status").is_none());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_memory_saved_just_now_is_not_a_live_session() {
        // under /tmp, so that the folder name decodes to the project path (no `_` in it)
        let home = std::path::PathBuf::from("/tmp").canonicalize().unwrap().join(format!("pondwiki-memory-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let app = home.join("work/app");
        let folder = family::encode(&app.to_string_lossy());
        let mem = home.join(".claude/projects").join(&folder).join("memory");
        std::fs::create_dir_all(&mem).unwrap();
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(mem.join("probe.md"), file("probe", "zanzibar quokka rule", "feedback", "2026-12-08T00:00:00.000Z",
            "The zanzibar quokka rule holds.")).unwrap();
        let cfg = crate::Config::new(serde_json::json!({"skip_temp_sessions": false}), home.clone());
        let ix = Index::memory(Arc::new(testing::Words(64)), cfg).unwrap();
        assert!(ix.index_memory(&mem.join("probe.md")).unwrap());
        let cwd = app.to_string_lossy().into_owned();
        let project: String = ix.db.read(|c| c.query_row("SELECT project FROM sessions WHERE id = ?",
            [format!("claude:memory/{folder}/probe")], |r| r.get(0))).unwrap();
        assert_eq!(project, cwd, "the memory's session is in the folder, and its file is new");
        assert!(ix.live_sessions(&cwd).is_empty());
        assert_eq!(ix.calling_session(&cwd, "zanzibar quokka"), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// An embedder of 4 dimensions with the given floors; the ranking tests set the cache's vectors themselves.
    struct Floors {
        prompt: Option<f32>,
        query: Option<f32>,
        dup: Option<f32>,
    }

    impl crate::Embed for Floors {
        fn embed(&self, texts: &[&str], _query: bool) -> Vec<Vec<f32>> {
            texts.iter().map(|_| vec![1.0, 0.0, 0.0, 0.0]).collect()
        }
        fn dim(&self) -> usize {
            4
        }
        fn memory_prompt_floor(&self) -> Option<f32> {
            self.prompt
        }
        fn memory_query_floor(&self) -> Option<f32> {
            self.query
        }
        fn memory_dup_floor(&self) -> Option<f32> {
            self.dup
        }
    }

    const F: f32 = 0.80;
    const Q: [f32; 4] = [1.0, 0.0, 0.0, 0.0];

    /// A memory whose one chunk has cosine `sem` with Q.
    struct M {
        stem: &'static str,
        sem: f32,
        ty: Option<Type>,
        family: Option<&'static str>,
        rare: &'static [&'static str],
    }

    fn m(stem: &'static str, sem: f32) -> M {
        M { stem, sem, ty: Some(Type::Feedback), family: Some("repo-a"), rare: &["zanzibar"] }
    }

    /// An index whose memory cache holds `ms`, built by hand so that each cosine is exact; `edit` changes a Mem
    /// before the cache is made.
    fn ranked_index(floors: Floors, ms: &[M], edit: &dyn Fn(&mut Mem)) -> Index {
        let ix = Index::memory(Arc::new(floors), crate::Config::new(serde_json::json!({}), "/home/test".into())).unwrap();
        let mut c = MemCache { generation: 1, dim: 4, ..Default::default() };
        for (i, x) in ms.iter().enumerate() {
            let mut mem = Mem {
                id: format!("{ID_PREFIX}-f/{}", x.stem), folder: "-f".into(), stem: x.stem.into(), path: format!("/m/{}.md", x.stem),
                name: x.stem.into(), description: format!("about {}", x.stem), mtype: x.ty, modified: Some("2026-12-01T00:00:00.000Z".into()),
                family: x.family.map(String::from), rare: x.rare.iter().map(|w| w.to_string()).collect(), ..Default::default()
            };
            edit(&mut mem);
            c.by_id.insert(mem.id.clone(), i);
            c.mems.push(mem);
            c.chunk_ids.push(i as i64 + 1);
            c.chunk_mem.push(i as u32);
            c.vecs.extend_from_slice(&[x.sem, (1.0 - x.sem * x.sem).max(0.0).sqrt(), 0.0, 0.0]);
        }
        *ix.mem.write().unwrap() = Some(Arc::new(c));
        ix
    }

    fn hook() -> Floors {
        Floors { prompt: Some(F), query: Some(F), dup: Some(F) }
    }

    fn stems(r: &Ranked) -> Vec<String> {
        r.hits.iter().map(|h| h.mem.stem.clone()).collect()
    }

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn the_floor_tests_sem_and_scope_only() {
        // a memory used often, just under the floor, is not shown; the order terms only reorder rows that passed
        let ms = [m("popular", F - 0.01), m("plain", F + 0.06)];
        let ix = ranked_index(hook(), &ms, &|x| if x.stem == "popular" { x.use_score = 1.0 } else { x.ignored = true });
        for mode in [Mode::Hook, Mode::Tool, Mode::Dup] {
            let r = ix.memory_rank(&Q, &words(&["zanzibar"]), &Ctx::new(mode, Some("repo-a"), 5));
            assert_eq!(stems(&r), vec!["plain"], "{mode:?}");
            assert_eq!(r.floor, Some(F));
        }
        let h = &ix.memory_rank(&Q, &words(&["zanzibar"]), &Ctx::new(Mode::Tool, Some("repo-a"), 5)).hits[0];
        assert!((h.gate - (F + 0.06)).abs() < 1e-5);
        assert!((h.order - (h.gate + FAMILY_BONUS - IGNORE_PENALTY)).abs() < 1e-5);
        assert_eq!(use_terms(Use { uses: 0.0, shown: IGNORED_MIN_SHOWS }, Some(30.0)), (0.0, true));
        assert_eq!(use_terms(Use { uses: 6.0, shown: 9.0 }, Some(30.0)), (1.0, false));
        assert_eq!(use_terms(Use::default(), Some(2.0)), (0.5, false), "a new memory");
    }

    #[test]
    fn other_families_lose_only_project_memories() {
        let s = F + 0.02;
        let ms = [
            M { ty: Some(Type::Project), family: Some("repo-b"), ..m("b-project", s) },
            M { ty: None, family: Some("repo-b"), ..m("b-untyped", s) },
            M { ty: Some(Type::Feedback), family: Some("repo-b"), ..m("b-feedback", s) },
            M { ty: Some(Type::Reference), family: Some("repo-b"), ..m("b-reference", s) },
            M { ty: Some(Type::User), family: Some("repo-b"), ..m("b-user", s) },
            M { ty: Some(Type::Project), family: Some(family::HOME), ..m("home-project", s) },
            M { ty: Some(Type::Project), family: None, ..m("loose-project", s) },
            M { ty: Some(Type::Project), family: Some("repo-a"), ..m("a-project", s) },
        ];
        let ix = ranked_index(hook(), &ms, &|_| {});
        let mut got = stems(&ix.memory_rank(&Q, &[], &Ctx::new(Mode::Tool, Some("repo-a"), 10)));
        got.sort();
        assert_eq!(got, vec!["a-project", "b-feedback", "b-reference", "b-user", "home-project", "loose-project"]);
        // a caller outside a repo, or in home, is neutral to every family
        for fam in [None, Some(family::HOME)] {
            assert_eq!(ix.memory_rank(&Q, &[], &Ctx::new(Mode::Tool, fam, 10)).hits.len(), ms.len(), "{fam:?}");
        }
        // the same family comes first by FAMILY_BONUS, at equal cosine
        assert_eq!(stems(&ix.memory_rank(&Q, &[], &Ctx::new(Mode::Tool, Some("repo-a"), 10)))[0], "a-project");
        // the duplicate check leaves other families out entirely, even their feedback
        let mut dup = stems(&ix.memory_rank(&Q, &[], &Ctx::new(Mode::Dup, Some("repo-a"), 10)));
        dup.sort();
        assert_eq!(dup, vec!["a-project", "home-project", "loose-project"]);
    }

    #[test]
    fn the_hook_needs_a_rare_word_or_a_strong_score() {
        let ms = [
            // too weak to pass without a shared rare word, and close enough to "strong" to stay in the hook's band
            M { rare: &["zanzibar"], ..m("rare-word", F + 0.03) },
            M { rare: &["quokka"], ..m("common-only", F + 0.03) },
            M { rare: &["quokka"], ..m("strong", F + STRONG_MARGIN + 0.002) },
        ];
        let ix = ranked_index(hook(), &ms, &|_| {});
        // "memory" is a word of every memory, so it is in no `rare` set; only zanzibar confirms
        let r = ix.memory_rank(&Q, &words(&["memory", "zanzibar"]), &Ctx::new(Mode::Hook, Some("repo-a"), 3));
        let mut got = stems(&r);
        got.sort();
        assert_eq!(got, vec!["rare-word", "strong"]);
        // the tool has no lexical confirm
        assert_eq!(ix.memory_rank(&Q, &words(&["memory"]), &Ctx::new(Mode::Tool, Some("repo-a"), 3)).hits.len(), 3);
    }

    #[test]
    fn stale_status_needs_the_stale_margin_in_the_hook() {
        let ms = [m("stale-low", F + STALE_MARGIN / 2.0), m("stale-high", F + STALE_MARGIN + 0.005)];
        let ix = ranked_index(hook(), &ms, &|x| x.stale_status = true);
        let r = ix.memory_rank(&Q, &words(&["zanzibar"]), &Ctx::new(Mode::Hook, Some("repo-a"), 3));
        assert_eq!(stems(&r), vec!["stale-high"]);
        assert!(r.hits[0].stale);
    }

    #[test]
    fn band_cap_and_tie_break() {
        let ms = [m("top", F + 0.10), m("near", F + 0.10 - HOOK_BAND + 0.005), m("far", F + 0.10 - HOOK_BAND - 0.005),
                  m("tie-old", F + 0.05), m("tie-new", F + 0.05)];
        let ix = ranked_index(hook(), &ms, &|x| if x.stem == "tie-new" { x.modified = Some("2026-12-05".into()) });
        let w = words(&["zanzibar"]);
        assert_eq!(stems(&ix.memory_rank(&Q, &w, &Ctx::new(Mode::Hook, Some("repo-a"), 3))), vec!["top", "near"]);
        assert_eq!(stems(&ix.memory_rank(&Q, &w, &Ctx::new(Mode::Hook, Some("repo-a"), 1))), vec!["top"]);
        // the tool's band is wider: all five, the newer first at equal order
        assert_eq!(stems(&ix.memory_rank(&Q, &w, &Ctx::new(Mode::Tool, Some("repo-a"), 10))),
                   vec!["top", "near", "far", "tie-new", "tie-old"]);
    }

    #[test]
    fn the_hook_does_not_show_a_memory_twice_until_it_changes() {
        let ix = ranked_index(hook(), &[m("shown", F + 0.05)], &|_| {});
        let w = words(&["zanzibar"]);
        let id = format!("{ID_PREFIX}-f/shown");
        let modified = secs_of("2026-12-01T00:00:00.000Z").unwrap();
        let after: HashMap<String, f64> = [(id.clone(), modified + 60.0)].into();
        let before: HashMap<String, f64> = [(id, modified - 60.0)].into();
        let ctx = |s| Ctx { shown: Some(s), ..Ctx::new(Mode::Hook, Some("repo-a"), 2) };
        assert!(ix.memory_rank(&Q, &w, &ctx(&after)).hits.is_empty(), "shown after its last change");
        assert_eq!(ix.memory_rank(&Q, &w, &ctx(&before)).hits.len(), 1, "changed since it was shown");
    }

    #[test]
    fn without_a_floor_the_hook_and_dup_get_nothing_and_the_tool_gets_top_k() {
        let ms = [m("weak", 0.30), m("mid", 0.50), m("strong", 0.90)];
        let ix = ranked_index(Floors { prompt: None, query: None, dup: None }, &ms, &|_| {});
        let w = words(&["zanzibar"]);
        for mode in [Mode::Hook, Mode::Dup] {
            let r = ix.memory_rank(&Q, &w, &Ctx::new(mode, Some("repo-a"), 5));
            assert!(r.hits.is_empty() && r.floor.is_none(), "{mode:?}");
        }
        let r = ix.memory_rank(&Q, &w, &Ctx::new(Mode::Tool, Some("repo-a"), 2));
        assert_eq!(stems(&r), vec!["strong", "mid"]);
        assert_eq!(r.floor, None);
        // the hook's shadow mode passes a floor of its own
        let r = ix.memory_rank(&Q, &w, &Ctx { floor: Some(0.45), ..Ctx::new(Mode::Hook, Some("repo-a"), 5) });
        assert_eq!(stems(&r), vec!["strong"], "mid is outside HOOK_BAND of strong");
        // a zero query vector (the model did not load) ranks nothing
        assert!(ix.memory_rank(&[0.0; 4], &w, &Ctx::new(Mode::Tool, None, 5)).hits.is_empty());
    }

    #[test]
    fn the_hook_never_builds_the_cache() {
        let ix = Index::memory(Arc::new(hook()), crate::Config::new(serde_json::json!({}), "/home/test".into())).unwrap();
        assert!(ix.memory_rank(&Q, &[], &Ctx::new(Mode::Hook, None, 2)).hits.is_empty());
        assert!(ix.mem_cache_built().is_none());
    }

    #[test]
    fn the_keep_filter_applies_first() {
        let ms = [M { ty: Some(Type::Project), ..m("p", F + 0.05) }, m("f", F + 0.05)];
        let ix = ranked_index(hook(), &ms, &|_| {});
        let only = |x: &Mem| x.mtype == Some(Type::Project);
        let r = ix.memory_rank(&Q, &[], &Ctx { keep: Some(&only), ..Ctx::new(Mode::Tool, None, 5) });
        assert_eq!(stems(&r), vec!["p"]);
    }
}
