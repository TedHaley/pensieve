//! Decisions: what the user already decided about a topic in their other agent sessions and in Claude Code's memory
//! files, so that an agent can check before it picks an approach, a library or a rule.
//!
//! It only reads what indexing already holds: the vectors of the exchanges (built for thoughts), the word index of
//! the session chunks, and the vectors of the memory files. No model other than the embedding model runs.
//!
//! Each candidate gets a score: its cosine to the topic, plus small boosts for the topic's words in it, for a prompt
//! in which the user decides ("let's go with", "never", "use X instead"), and for a memory file, which holds a
//! decision by construction. A row below FLOOR is not about the topic. The rows near the best score are kept: a
//! few from each session and each thought, and a few memory files in all, so that no one source fills the answer.
//!
//! The scope of the connection is not applied when it is 'auto', as for `thoughts` and `recall`: 'auto' would hide
//! the user-wide memory files and the sessions of other repos, which are what this tool is for. A scope that the
//! connection names (`--scope pay`) limits the sessions, so that a scope kept for privacy stays private.
//!
//! The calling session: an MCP request does not say which session calls. `calling_session` finds it from the
//! folder of the connection and the topic in the transcript (see there), and the answer names the session that it
//! left out.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::sync::LazyLock;

use regex::Regex;
use store::rusqlite::{self, OptionalExtension, params};

use crate::search::lines::Live;
use crate::search::words::phrase;
use crate::thoughts::{Link, SESSION_LINK, link, seconds};
use crate::{Index, segment, vectors};

/// Rows in an answer when the caller does not say.
pub const ROWS: usize = 8;
/// The most rows that a caller can ask for.
pub const MAX_ROWS: usize = 20;
/// A long session gives at most this many rows, so that one session does not fill the answer.
const PER_SESSION: usize = 2;
/// A thought gives at most this many rows, over all its sessions.
const PER_THOUGHT: usize = 3;
/// Memory files give at most this many rows in all. A memory file is long, so by chance it holds more of a long
/// topic's words than one exchange does, and without a cap a few unrelated ones can fill the answer.
const MEMORY_ROWS: usize = 2;
/// The group of the memory files.
const MEMORY: &str = "memory";
/// Exchanges kept from the scan of all exchange vectors, best first.
const SEM_SHORTLIST: usize = 200;
/// Memory files kept from the vector search of the memory chunks.
const MEMORY_HITS: usize = 20;
/// The word index pass reads this many chunks, best first (bm25)...
const FTS_CHUNKS: usize = 400;
/// ...and takes the exchanges of the first this many sessions of them.
const FTS_SESSIONS: usize = 30;
/// Rows within this of the best score are kept. The same margin as thoughts_list: raw EmbeddingGemma cosines are
/// 0.67 to 0.79 for any two exchanges, so the band, not a threshold, sorts related rows from each other.
const NEAR_TOP: f32 = 0.12;
/// For EmbeddingGemma (the app's model returns it as its `decision_floor`): a row whose score (cosine plus the word
/// and cue boosts, without the memory boost) is below this is not about the topic; when no row is above it, the
/// answer is "No earlier decisions". A query sits further from an exchange than two exchanges sit from each other,
/// so this works where a threshold on NEAR_TOP's cosines does not. On a copy of the real index (2,878 exchanges,
/// 224 memory files, 2026-12-08), the best row of 13 topics never discussed scored 0.64 to 0.76, and of 31
/// discussed topics 0.83 to 0.99: 0.79 is about the middle of the gap. Another model needs it measured again.
pub const FLOOR: f32 = 0.79;
/// Times the share of the topic's words that the prompt and reply hold. thoughts_list uses 0.08 for the same.
const WORD_WEIGHT: f32 = 0.10;
/// Added when the user's prompt has a decision cue (CUE).
const CUE_WEIGHT: f32 = 0.04;
/// Added for a memory file: the user or an agent saved it because it should outlive its session.
const MEMORY_WEIGHT: f32 = 0.06;
/// Without vectors (the model did not load, or the exchange is not embedded yet), a row needs at least this share
/// of the topic's words.
const WORDS_ONLY: f32 = 0.5;
/// The longest answer, in characters: about 500 tokens.
pub const OUT_CHARS: usize = 2000;
/// The user's prompt as a row shows it.
const PROMPT_CHARS: usize = 160;
/// The reply's paragraph (or the memory text) as a row shows it.
const TAIL_CHARS: usize = 220;
/// Letters that a row's word may have after a topic word of 4 letters or more and still count as it: "tests" for
/// "test", "ingested" for "ingest". A shorter topic word counts only whole: "pre" is not in "prefer".
const SUFFIX: usize = 3;
/// The end of a live transcript that `calling_session` reads for the topic: the tool call is among the last lines.
const TAIL_BYTES: u64 = 64 * 1024;

/// Words with which the user decides something. Matched on the prompt only, because the user makes the decisions.
static CUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(let'?s (go with|use|keep|stick with|do)|go with|use \S+ instead|instead of|switch to|stop using|never|always|don'?t|do not|from now on|approve[ds]?|decided?|decision|we should|we'll use|ship it|prefer|rule)\b")
        .expect("regex")
});

/// What the caller asks.
#[derive(Debug, Clone, Default)]
pub struct Ask {
    pub topic: String,
    /// Rows at most, 1 to MAX_ROWS.
    pub limit: usize,
    /// Only exchanges at or after this time (epoch seconds).
    pub since: Option<f64>,
    /// Only sessions whose project has this in its name or folder.
    pub project: Option<String>,
    /// Sessions that the caller named to leave out.
    pub exclude: Vec<String>,
    /// The calling session as `calling_session` guessed it. It is left out too.
    pub live: Option<String>,
    /// Only these sessions (a scope that the connection names). None: all sessions.
    pub sessions: Option<HashSet<String>>,
}

/// The session id in a session id, a search hit id (`session:<id>`) or a pondwiki://session/ link.
pub fn session_id(text: &str) -> String {
    let t = text.trim();
    match link(t) {
        Some(Link::Session(sid)) => sid,
        _ => t.strip_prefix("session:").unwrap_or(t).to_string(),
    }
}

/// One candidate: an exchange (`k` set) or a memory file.
struct Row {
    session: String,
    k: Option<i64>,
    ts: String,
    prompt: String,
    /// The reply, or the text of the memory file.
    text: String,
    cos: Option<f32>,
    /// The share of the topic's words in the prompt and reply, or in the memory file's best chunk.
    share: f32,
    title: String,
    score: f32,
}

fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// A text on one line, cut to `n` characters with "…".
fn flat(s: &str, n: usize) -> String {
    let one = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let one = one.trim_start_matches(['❯', '>', ' ']);
    if one.chars().count() > n { format!("{}…", cut(one, n - 1).trim_end()) } else { one.to_string() }
}

/// The paragraphs of a reply with at least 4 words.
fn paragraphs(reply: &str) -> Vec<&str> {
    reply.trim().split("\n\n").filter(|p| p.split_whitespace().count() >= 4).collect()
}

/// The last paragraph of a reply: where the agent says what it did (as `ended_with` of a thought card).
fn ended(reply: &str) -> Option<&str> {
    paragraphs(reply).pop()
}

/// The paragraph of a reply that holds the most of the topic's words, the later one on a tie: what the agent said
/// about the topic, which the last paragraph often is not ("I push them when the rerun is clean"). Without any
/// topic word, the last paragraph.
fn on_topic<'a>(reply: &'a str, words: &[String]) -> Option<&'a str> {
    let ps = paragraphs(reply);
    let best = ps.iter().enumerate().map(|(i, p)| (share(&tokens(p), words), i)).max_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    match best {
        Some((s, i)) if s > 0.0 => Some(ps[i]),
        _ => ps.last().copied(),
    }
}

/// The words of a text, lowercased.
pub(crate) fn tokens(text: &str) -> HashSet<String> {
    text.to_lowercase().split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| !w.is_empty()).map(String::from).collect()
}

/// Whether the topic word `w` is among `tokens`, whole or with an ending (SUFFIX).
fn holds(tokens: &HashSet<String>, w: &str) -> bool {
    tokens.contains(w) || (w.len() >= 4 && tokens.iter().any(|t| t.len() <= w.len() + SUFFIX && t.starts_with(w)))
}

/// The share of the topic's words among `tokens`, 0 to 1.
fn share(tokens: &HashSet<String>, words: &[String]) -> f32 {
    if words.is_empty() { 0.0 } else { words.iter().filter(|w| holds(tokens, w)).count() as f32 / words.len() as f32 }
}

/// The topic's content words, sorted. A topic of stop words only keeps its words of 2 letters or more.
fn topic_words(topic: &str) -> Vec<String> {
    let mut w: Vec<String> = segment::words(topic).into_keys().collect();
    if w.is_empty() {
        w = topic.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|x| x.chars().count() >= 2).map(String::from).collect();
    }
    w.sort_unstable();
    w.dedup();
    w
}

/// Epoch seconds of a stored time: RFC 3339, or a date at its start.
fn secs(ts: &str) -> Option<f64> {
    seconds(ts).or_else(|| {
        let d = chrono::NaiveDate::parse_from_str(ts.get(..10)?, "%Y-%m-%d").ok()?;
        Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp() as f64)
    })
}

/// The last TAIL_BYTES of a file, as text.
fn tail(path: &str) -> String {
    let Ok(mut f) = std::fs::File::open(path) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES))).is_ok() {
        let _ = f.take(TAIL_BYTES).read_to_end(&mut buf);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

impl Index {
    /// The session that calls the tool, as far as the connection shows it: MCP gives pond.wiki the folder of the
    /// agent, not its session. It is a session in `cwd` (or a folder inside it) whose transcript changed in the last
    /// LIVE_SECONDS and ends with the topic: Claude Code writes the tool call to the transcript before it runs the
    /// tool. A session in `cwd` itself comes before one in a folder inside it, the newer before the older. A session
    /// in a folder around `cwd` (the home folder) is never the caller, and none is when no transcript holds the
    /// topic: a client without a transcript, or a session not indexed yet, must not hide another session.
    /// Unlike search, which leaves out every live session near the folder, this keeps the other sessions that run
    /// now, because "did my other tab decide this?" is a fair question.
    pub fn calling_session(&self, cwd: &str, topic: &str) -> Option<String> {
        self.calling_sessions(cwd, topic).into_iter().next()
    }

    /// Every live session whose transcript tail holds the topic, in the order of `calling_session` (its answer
    /// first). More than one means the caller is ambiguous.
    pub fn calling_sessions(&self, cwd: &str, topic: &str) -> Vec<String> {
        let cwd = cwd.trim_end_matches('/');
        // the tool call's input is JSON in the transcript, so the topic is there in its JSON form
        let json = serde_json::to_string(topic.trim()).unwrap_or_default();
        let needle = json.get(1..json.len().saturating_sub(1)).unwrap_or("");
        if needle.is_empty() {
            return Vec::new();
        }
        let inside = format!("{cwd}/");
        let mut live: Vec<Live> = self.live_sessions(cwd).into_iter().filter(|s| s.project == cwd || s.project.starts_with(&inside)).collect();
        live.sort_by(|a, b| (b.project == cwd).cmp(&(a.project == cwd)).then(b.mtime.total_cmp(&a.mtime)).then(a.sid.cmp(&b.sid)));
        live.into_iter().filter(|s| tail(&s.path).contains(needle)).map(|s| s.sid).collect()
    }

    /// Earlier decisions about `ask.topic`, as compact text: grouped by thought, the newest first, each row with
    /// its session link, the user's prompt and the reply's paragraph on the topic. Errors on an empty topic.
    pub fn decisions(&self, ask: &Ask) -> Result<String, String> {
        let topic = ask.topic.trim();
        if topic.is_empty() {
            return Err("decisions needs a topic: the choice you are about to make (\"retry policy for webhooks\")".into());
        }
        let limit = ask.limit.clamp(1, MAX_ROWS);
        let words = topic_words(topic);
        let q = self.embed_query(topic);
        // a model that did not load gives a zero vector: then only the words rank
        let semantic = q.len() == self.embedder.dim() && q.iter().any(|x| *x != 0.0);
        let mut left_out: Vec<String> = ask.exclude.iter().map(|s| session_id(s)).filter(|s| !s.is_empty()).collect();
        left_out.extend(ask.live.clone());
        let keep = |sid: &str| !left_out.iter().any(|x| x == sid) && ask.sessions.as_ref().is_none_or(|s| s.contains(sid));

        let mut exchanges: BTreeSet<(String, i64)> = BTreeSet::new();
        let mut memories: BTreeSet<String> = BTreeSet::new();
        if semantic {
            let cache = self.thought_cache();
            let mut scored: Vec<(usize, f32)> = cache.vecs.iter().enumerate().filter(|(_, v)| v.len() == q.len())
                .map(|(e, v)| (e, vectors::dot(&q, v))).collect();
            scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            exchanges.extend(scored.iter().take(SEM_SHORTLIST).map(|(e, _)| cache.at[*e].clone()));
            let mems = self.mem_cache();
            let hits: Vec<i64> = self.session_vecs.search(&q, MEMORY_HITS, Some(mems.chunk_ids())).into_iter().map(|h| h.0).collect();
            memories.extend(self.db.read(|c| {
                c.prepare(&format!("SELECT DISTINCT session_id FROM chunks WHERE id IN ({})", crate::db::marks(hits.len())))?
                    .query_map(rusqlite::params_from_iter(hits.iter()), |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()
            }).unwrap_or_default());
        }
        if !words.is_empty() {
            let query = words.iter().map(|w| phrase(std::slice::from_ref(w), false)).collect::<Vec<_>>().join(" OR ");
            let found: Vec<String> = self.db.read(|c| {
                c.prepare("SELECT c.session_id FROM fts_sessions JOIN chunks c ON c.id = fts_sessions.rowid \
                           WHERE fts_sessions MATCH ? ORDER BY bm25(fts_sessions) LIMIT ?")?
                    .query_map(params![query, FTS_CHUNKS as i64], |r| r.get::<_, Option<String>>(0))?.collect::<rusqlite::Result<Vec<_>>>()
            }).unwrap_or_default().into_iter().flatten().collect();
            let mut sessions: Vec<String> = Vec::new();
            for s in found {
                if sessions.len() < FTS_SESSIONS && !sessions.contains(&s) {
                    sessions.push(s);
                }
            }
            // of a long session, only the exchanges that hold a word of the topic
            let any = vec!["instr(lower(COALESCE(prompt, '') || ' ' || COALESCE(reply, '')), ?) > 0"; words.len()].join(" OR ");
            let sql = format!("SELECT k FROM exchanges WHERE session_id = ? AND ({any})");
            let _ = self.db.read(|c| {
                let mut st = c.prepare(&sql)?;
                for sid in sessions {
                    if sid.contains(":memory/") {
                        memories.insert(sid);
                        continue;
                    }
                    let args: Vec<&str> = std::iter::once(sid.as_str()).chain(words.iter().map(String::as_str)).collect();
                    for k in st.query_map(rusqlite::params_from_iter(args), |r| r.get::<_, i64>(0))?.flatten() {
                        exchanges.insert((sid.clone(), k));
                    }
                }
                Ok(())
            });
        }

        let project = ask.project.as_deref().map(str::to_lowercase).filter(|p| !p.is_empty());
        let in_project = |folder: &str, name: &str| project.as_deref().is_none_or(|p| name.to_lowercase().contains(p) || folder.to_lowercase().contains(p));
        let in_time = |ts: &str| ask.since.is_none_or(|s| secs(ts).is_some_and(|t| t >= s));
        let has_word = |t: &str| {
            let t = tokens(t);
            words.iter().any(|w| holds(&t, w))
        };
        let mut rows: Vec<Row> = self.db.read(|c| {
            let mut out = Vec::new();
            let mut st = c.prepare("SELECT COALESCE(e.ts, ''), COALESCE(e.prompt, ''), COALESCE(e.reply, ''), e.vec, COALESCE(s.title, ''), \
                                    COALESCE(s.project, ''), COALESCE(s.project_name, '') FROM exchanges e LEFT JOIN sessions s ON s.id = e.session_id \
                                    WHERE e.session_id = ? AND e.k = ?")?;
            for (sid, k) in &exchanges {
                if !keep(sid) {
                    continue;
                }
                let got = st.query_row(params![sid, k], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                    r.get::<_, Option<Vec<u8>>>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?))).optional()?;
                let Some((ts, prompt, reply, vec, title, folder, name)) = got else { continue };
                if !in_project(&folder, &name) || !in_time(&ts) {
                    continue;
                }
                // a slash command or a "yes go on" says nothing, unless the reply ends on the topic
                let p = prompt.trim_start();
                if (p.starts_with("<command-") || p.split_whitespace().count() < 3) && !ended(&reply).is_some_and(has_word) {
                    continue;
                }
                let cos = vec.map(|b| vectors::from_blob(&b)).filter(|v| semantic && v.len() == q.len()).map(|v| vectors::dot(&q, &v));
                let ws = share(&tokens(&format!("{prompt}\n{reply}")), &words);
                out.push(Row { session: sid.clone(), k: Some(*k), ts, prompt, text: reply, cos, share: ws, title, score: 0.0 });
            }
            let mut ms = c.prepare("SELECT COALESCE(updated, started, ''), COALESCE(title, ''), COALESCE(project, ''), COALESCE(project_name, '') \
                                    FROM sessions WHERE id = ?")?;
            let mut mc = c.prepare("SELECT id, COALESCE(text, '') FROM chunks WHERE session_id = ? ORDER BY idx")?;
            for sid in &memories {
                if !keep(sid) {
                    continue;
                }
                let got = ms.query_row([sid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                                                      r.get::<_, String>(3)?))).optional()?;
                let Some((ts, title, folder, name)) = got else { continue };
                if !in_project(&folder, &name) || !in_time(&ts) {
                    continue;
                }
                let chunks: Vec<(i64, String)> = mc.query_map([sid], |r| Ok((r.get(0)?, r.get(1)?)))?.flatten().collect();
                let text = chunks.iter().map(|x| x.1.as_str()).collect::<Vec<_>>().join("\n\n");
                let text = text.strip_prefix("Memory: ").unwrap_or(&text).to_string();
                let ids: Vec<i64> = chunks.iter().map(|x| x.0).collect();
                let cos = if semantic { self.session_vecs.scores(&ids, &q).into_iter().flatten().reduce(f32::max) } else { None };
                // the share of one chunk, as of one exchange: the whole file holds more of a long topic's words by chance
                let ws = chunks.iter().map(|x| share(&tokens(&x.1), &words)).reduce(f32::max).unwrap_or(0.0);
                out.push(Row { session: sid.clone(), k: None, ts, prompt: String::new(), text, cos, share: ws, title, score: 0.0 });
            }
            Ok(out)
        }).unwrap_or_default();

        // A row without a vector (not embedded yet, or no model) that holds most of the topic's words enters at the
        // bottom of the kept band, where its boosts decide.
        let best_cos = rows.iter().filter_map(|r| r.cos).reduce(f32::max);
        let floor = self.embedder.decision_floor();
        rows.retain_mut(|r| {
            let base = match (r.cos, best_cos) {
                (Some(c), _) => c,
                (None, Some(b)) if r.share >= WORDS_ONLY => b - NEAR_TOP,
                (None, None) if r.share >= WORDS_ONLY => 0.0,
                _ => return false,
            };
            let evidence = base + WORD_WEIGHT * r.share + if CUE.is_match(&r.prompt) { CUE_WEIGHT } else { 0.0 };
            // the memory boost ranks a file among related rows; it does not make an unrelated file related
            if semantic && floor.is_some_and(|f| evidence < f) {
                return false;
            }
            r.score = evidence + if r.k.is_none() { MEMORY_WEIGHT } else { 0.0 };
            true
        });
        let top = rows.iter().map(|r| r.score).reduce(f32::max).unwrap_or(0.0);
        rows.retain(|r| r.score >= top - NEAR_TOP);
        // on a tie the newer row wins: a later decision replaces an earlier one
        rows.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| b.ts.cmp(&a.ts)).then_with(|| a.session.cmp(&b.session)).then(a.k.cmp(&b.k)));

        // the thought of each exchange, for the groups and PER_THOUGHT
        let thoughts: Vec<Option<(String, String)>> = self.db.read(|c| {
            let mut st = c.prepare("SELECT p.thought_id, COALESCE(t.name, t.auto_name, '') FROM thought_parts p LEFT JOIN thoughts t \
                                    ON t.id = p.thought_id WHERE p.session_id = ? AND p.a <= ? AND p.z > ?")?;
            rows.iter().map(|r| match r.k {
                Some(k) => st.query_row(params![r.session, k, k], |x| Ok((x.get(0)?, x.get(1)?))).optional(),
                None => Ok(None),
            }).collect()
        }).unwrap_or_else(|_| vec![None; rows.len()]);
        let group = |i: usize| -> String {
            match (&thoughts[i], rows[i].k) {
                (Some((id, _)), _) => id.clone(),
                (None, None) => MEMORY.into(),
                (None, Some(_)) => format!("session:{}", rows[i].session),
            }
        };
        let mut picked: Vec<usize> = Vec::new();
        let (mut per_session, mut per_group): (HashMap<&str, usize>, HashMap<String, usize>) = (HashMap::new(), HashMap::new());
        for (i, r) in rows.iter().enumerate() {
            if picked.len() >= limit {
                break;
            }
            let key = group(i);
            let cap = if key == MEMORY { MEMORY_ROWS } else { PER_THOUGHT };
            let (s, g) = (per_session.entry(r.session.as_str()).or_default(), per_group.entry(key).or_default());
            if *s >= PER_SESSION || *g >= cap {
                continue;
            }
            *s += 1;
            *g += 1;
            picked.push(i);
        }
        Ok(self.decisions_text(topic, &words, &rows, &thoughts, &picked, &group, &left_out, ask.live.as_deref()))
    }

    /// The answer, at most OUT_CHARS characters. The picked rows (best first) take the space in that order, so
    /// that a larger limit never pushes a better row out; the header counts the rows that did not fit. Then the
    /// kept rows are grouped, the groups by their newest row, the rows newest first.
    #[allow(clippy::too_many_arguments)]
    fn decisions_text(&self, topic: &str, words: &[String], rows: &[Row], thoughts: &[Option<(String, String)>], picked: &[usize],
                      group: &dyn Fn(usize) -> String, left_out: &[String], live: Option<&str>) -> String {
        let shown_topic = flat(topic, 80);
        let mut footer = String::new();
        if !left_out.is_empty() {
            let named: Vec<String> = left_out.iter().map(|s| if Some(s.as_str()) == live {
                format!("{s} (taken for this session: live in this folder)")
            } else {
                s.clone()
            }).collect();
            footer.push_str(&format!("\nLeft out: {}.", named.join(", ")));
        }
        if picked.is_empty() {
            return format!("No earlier decisions about \"{shown_topic}\".{footer}");
        }
        footer.insert_str(0, "\nrecall <link> gives the full context.");
        // the date and the link are on each row, so the heading names only the group
        let head = |i: usize| match (&thoughts[i], rows[i].k) {
            (Some((id, name)), _) => format!("\n## {} · {id}\n", if name.is_empty() { "Untitled thought" } else { name }),
            (None, None) => "\n## Memory files\n".to_string(),
            (None, Some(_)) => format!("\n## {}\n", if rows[i].title.is_empty() { "Untitled session" } else { &rows[i].title }),
        };
        let line = |i: usize| {
            let r = &rows[i];
            // an exchange row links to its exchange (`#k`), so that recall gives the text that matched
            let anchor = r.k.map(|k| format!("#{k}")).unwrap_or_default();
            let mut line = format!("- {} {SESSION_LINK}{}{anchor}\n", cut(&r.ts, 10), r.session);
            if r.k.is_none() {
                line.push_str(&format!("  {}\n", flat(&r.text, TAIL_CHARS)));
            } else {
                line.push_str(&format!("  asked: {}\n", flat(&r.prompt, PROMPT_CHARS)));
                if let Some(e) = on_topic(&r.text, words) {
                    line.push_str(&format!("  reply: {}\n", flat(e, TAIL_CHARS)));
                }
            }
            line
        };
        let header = |n: usize, g: usize, more: usize| {
            let more = if more == 0 { String::new() } else { format!("; {more} more did not fit, a narrower query or since shows them") };
            format!("Earlier decisions about \"{shown_topic}\" ({n} {} in {g} {}, newest first{more}):\n",
                    if n == 1 { "row" } else { "rows" }, if g == 1 { "group" } else { "groups" })
        };
        let budget = OUT_CHARS.saturating_sub(header(MAX_ROWS, MAX_ROWS, MAX_ROWS).chars().count() + footer.chars().count());
        let (mut kept, mut started, mut used, mut more) = (Vec::new(), HashSet::new(), 0usize, 0usize);
        for &i in picked {
            let key = group(i);
            let cost = line(i).chars().count() + if started.contains(&key) { 0 } else { head(i).chars().count() };
            if used + cost > budget {
                more += 1;
                continue;
            }
            used += cost;
            started.insert(key);
            kept.push(i);
        }
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for &i in &kept {
            groups.entry(group(i)).or_default().push(i);
        }
        let mut groups: Vec<(String, Vec<usize>)> = groups.into_iter().collect();
        for (_, g) in groups.iter_mut() {
            g.sort_by(|&a, &b| rows[b].ts.cmp(&rows[a].ts).then(rows[a].k.cmp(&rows[b].k)));
        }
        groups.sort_by(|a, b| rows[b.1[0]].ts.cmp(&rows[a.1[0]].ts).then(a.0.cmp(&b.0)));
        let mut body = String::new();
        for (_, members) in &groups {
            body.push_str(&head(members[0]));
            for &i in members {
                body.push_str(&line(i));
            }
        }
        format!("{}{body}{footer}", header(kept.len(), groups.len(), more))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsers::Session;
    use crate::{Config, Embed, testing};
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::Arc;

    /// A model that did not load: every vector is zero.
    struct NoModel;

    impl Embed for NoModel {
        fn embed(&self, texts: &[&str], _query: bool) -> Vec<Vec<f32>> {
            texts.iter().map(|_| vec![0f32; 64]).collect()
        }
        fn dim(&self) -> usize {
            64
        }
    }

    /// A session with its exchanges and one chunk of its text for the word index. `day` is the day of January 2026.
    fn add(ix: &Index, id: &str, title: &str, day: u32, turns: &[(&str, &str)]) {
        let s = Session {
            id: id.into(), source: "claude".into(), title: title.into(), project: "/work/app".into(),
            turns: turns.iter().map(|(r, t)| (r.to_string(), t.to_string())).collect(),
            turn_ts: (0..turns.len()).map(|i| format!("2026-01-{day:02}T00:{i:02}:00Z")).collect(),
            ..Default::default()
        };
        let text = turns.iter().map(|(r, t)| format!("{r}: {t}")).collect::<Vec<_>>().join("\n\n");
        ix.db.tx(|t| {
            t.execute("INSERT INTO sessions(id, source, project, project_name, title, updated, n_chunks) VALUES(?,?,?,?,?,?,1)",
                      params![s.id, s.source, s.project, "app", s.title, format!("2026-01-{day:02}T01:00:00Z")])?;
            t.execute("INSERT INTO chunks(session_id, idx, hash, text) VALUES(?, 0, 'h', ?)", params![s.id, text])
        }).unwrap();
        ix.store_exchanges(&s).unwrap();
    }

    fn memory(ix: &Index, stem: &str, text: &str) {
        let sid = format!("claude:memory/-work-app/{stem}");
        let chunk = format!("Memory: {text}");
        let v = ix.embed_docs(std::slice::from_ref(&chunk), None).remove(0);
        let id = ix.db.tx(|t| {
            t.execute("INSERT INTO sessions(id, source, project, project_name, title, updated, n_chunks) \
                       VALUES(?, 'claude', '/work/app', 'app', 'Memory', '2026-01-20T00:00:00+00:00', 1)", [&sid])?;
            t.execute("INSERT INTO chunks(session_id, idx, hash, text, vec) VALUES(?, 0, 'h', ?, ?)",
                      params![sid, chunk, vectors::to_blob(&v)])?;
            Ok(t.last_insert_rowid())
        }).unwrap();
        ix.session_vecs.add(&[(id, v)]);
    }

    const DEPLOY: [(&str, &str); 4] = [
        ("user", "deploy the kubernetes cluster with the helm chart and set the ingress replicas"),
        ("assistant", "Looked at the chart.\n\nThe helm chart now deploys the kubernetes cluster with three ingress replicas."),
        ("user", "the kubernetes ingress of the helm chart fails on the cluster, read the logs"),
        ("assistant", "The logs show the error.\n\nFixed the ingress class in the helm chart; the cluster is healthy."),
    ];
    const PARSER: [(&str, &str); 4] = [
        ("user", "the parser drops tokens when the lexer grammar has nested rules, fix the parser"),
        ("assistant", "Fixed it.\n\nThe parser lexer grammar tokens are fixed for nested rules."),
        ("user", "now add a test for the parser grammar with nested lexer tokens please"),
        ("assistant", "Done.\n\nAdded the parser grammar test for nested lexer tokens."),
    ];

    fn ask(topic: &str) -> Ask {
        Ask { topic: topic.into(), limit: ROWS, ..Default::default() }
    }

    fn rows_of(out: &str, sid: &str) -> usize {
        let at = format!("{SESSION_LINK}{sid}");
        out.lines().filter(|l| l.starts_with("- ") && (l.ends_with(&at) || l.contains(&format!("{at}#")))).count()
    }

    #[test]
    fn a_topic_gives_the_matching_rows_with_the_reply_on_the_topic() {
        let ix = testing::index();
        add(&ix, "claude:deploy01", "Deploy", 5, &DEPLOY);
        add(&ix, "claude:parser01", "Parser", 6, &PARSER);
        ix.thoughts_rebuild(60.0, &|_| {});
        let out = ix.decisions(&ask("kubernetes helm ingress")).unwrap();
        assert!(out.starts_with("Earlier decisions about \"kubernetes helm ingress\""), "{out}");
        assert!(out.contains("- 2026-01-05 pondwiki://session/claude:deploy01"), "{out}");
        assert!(out.contains("asked: deploy the kubernetes cluster with the helm chart and set the ingress replicas\n"), "{out}");
        assert!(out.contains("reply: The helm chart now deploys the kubernetes cluster with three ingress replicas.\n"), "{out}");
        // the date is on the row, not on the heading
        assert!(out.lines().any(|l| l.starts_with("## Deploy · th_") && !l.contains("2026-")), "{out}");
        assert!(!out.contains("claude:parser01"), "{out}");
        assert!(out.ends_with("recall <link> gives the full context."), "{out}");
        assert!(ix.decisions(&ask("  ")).is_err());
    }

    #[test]
    fn a_long_session_gives_at_most_a_few_rows() {
        let ix = testing::index();
        let turns: Vec<(&str, &str)> = (0..10).flat_map(|_| DEPLOY[..2].to_vec()).collect();
        add(&ix, "claude:long0001", "Deploy all day", 5, &turns);
        ix.thoughts_rebuild(60.0, &|_| {});
        let out = ix.decisions(&Ask { limit: 20, ..ask("kubernetes helm ingress replicas") }).unwrap();
        assert_eq!(rows_of(&out, "claude:long0001"), PER_SESSION, "{out}");
    }

    #[test]
    fn memory_files_come_under_memory() {
        let ix = testing::index();
        add(&ix, "claude:parser01", "Parser", 6, &PARSER);
        memory(&ix, "feedback_no_llm", "no_llm: never load a text model\n\nThe embedding model is the only model that pond.wiki loads.");
        ix.thoughts_rebuild(60.0, &|_| {});
        let out = ix.decisions(&ask("load a text model")).unwrap();
        assert!(out.contains("\n## Memory files\n- 2026-01-20 pondwiki://session/claude:memory/-work-app/feedback_no_llm\n  no_llm: never load a text model The embedding"), "{out}");
    }

    #[test]
    fn memory_files_give_a_few_rows_in_all() {
        let ix = testing::index();
        for i in 0..5 {
            memory(&ix, &format!("feedback_text_model_{i}"), &format!("rule {i}: never load a text model, only the embedding model"));
        }
        let out = ix.decisions(&Ask { limit: MAX_ROWS, ..ask("load a text model") }).unwrap();
        let shown = out.lines().filter(|l| l.starts_with("- ") && l.contains(":memory/")).count();
        assert_eq!(shown, MEMORY_ROWS, "{out}");
        assert_eq!(out.matches("## Memory files").count(), 1, "{out}");
    }

    #[test]
    fn excluded_sessions_are_left_out_and_named() {
        let ix = testing::index();
        add(&ix, "claude:deploy01", "Deploy", 5, &DEPLOY);
        add(&ix, "claude:deploy02", "Deploy again", 7, &DEPLOY);
        ix.thoughts_rebuild(60.0, &|_| {});
        let out = ix.decisions(&Ask { exclude: vec!["pondwiki://session/claude:deploy02".into()], ..ask("kubernetes helm ingress") }).unwrap();
        assert!(out.contains("claude:deploy01"), "{out}");
        assert_eq!(rows_of(&out, "claude:deploy02"), 0, "{out}");
        assert!(out.ends_with("Left out: claude:deploy02."), "{out}");
        let out = ix.decisions(&Ask { live: Some("claude:deploy01".into()), exclude: vec!["session:claude:deploy02".into()],
                                      ..ask("kubernetes helm ingress") }).unwrap();
        assert!(out.starts_with("No earlier decisions"), "{out}");
        assert!(out.contains("claude:deploy01 (taken for this session"), "{out}");
    }

    #[test]
    fn without_a_model_the_words_still_find_rows() {
        let ix = Index::memory(Arc::new(NoModel), Config::new(json!({}), PathBuf::from("/home/test"))).unwrap();
        add(&ix, "claude:deploy01", "Deploy", 5, &DEPLOY);
        add(&ix, "claude:parser01", "Parser", 6, &PARSER);
        ix.thoughts_rebuild(60.0, &|_| {});
        let out = ix.decisions(&ask("helm ingress")).unwrap();
        assert!(out.contains("claude:deploy01"), "{out}");
        assert!(!out.contains("claude:parser01"), "{out}");
        assert!(ix.decisions(&ask("quantum chromodynamics")).unwrap().starts_with("No earlier decisions"));
    }

    #[test]
    fn the_answer_stays_short() {
        // no model, so no thoughts: each session is its own group, and twenty long rows do not fit
        let ix = Index::memory(Arc::new(NoModel), Config::new(json!({}), PathBuf::from("/home/test"))).unwrap();
        let long = "kubernetes helm ingress ".repeat(40);
        let reply = format!("Start.\n\n{}", "the helm chart ingress replicas are set for the kubernetes cluster ".repeat(20));
        for i in 0..20u32 {
            add(&ix, &format!("claude:big{i:05}"), &format!("Deploy {i}"), 1 + i, &[("user", &long), ("assistant", &reply)]);
        }
        let out = ix.decisions(&Ask { limit: MAX_ROWS, ..ask("kubernetes helm ingress") }).unwrap();
        assert!(out.chars().count() <= OUT_CHARS, "{} chars", out.chars().count());
        let shown = out.lines().filter(|l| l.starts_with("- ")).count();
        assert!((3..MAX_ROWS).contains(&shown), "{out}");
        let more = MAX_ROWS - shown;
        assert!(out.contains(&format!("({shown} rows in {shown} groups, newest first; {more} more did not fit")), "{out}");
    }

    #[test]
    fn the_best_rows_take_the_space_not_the_newest() {
        // the oldest row is the best (a decision cue and all the topic's words); twenty newer long rows score less
        let ix = Index::memory(Arc::new(NoModel), Config::new(json!({}), PathBuf::from("/home/test"))).unwrap();
        add(&ix, "claude:best0001", "Locks", 1, &[("user", "we should use postgres advisory locks for the job queue"),
                                                  ("assistant", "Advisory locks now serialise the job queue workers.")]);
        let long = format!("what about postgres advisory locks {}", "and the many other things we could try here ".repeat(6));
        let reply = format!("Start.\n\n{}", "postgres advisory locks could work but there is more to read first ".repeat(6));
        for i in 0..20u32 {
            add(&ix, &format!("claude:new{i:05}"), &format!("Locks {i}"), 2 + i, &[("user", &long), ("assistant", &reply)]);
        }
        let topic = "postgres advisory locks job queue";
        for limit in [1, 5, MAX_ROWS] {
            let out = ix.decisions(&Ask { limit, ..ask(topic) }).unwrap();
            assert!(out.contains("claude:best0001"), "limit {limit}: {out}");
        }
        let out = ix.decisions(&Ask { limit: MAX_ROWS, ..ask(topic) }).unwrap();
        assert!(out.contains("more did not fit"), "the rows must overflow the space for this test: {out}");
        let first = out.lines().find(|l| l.starts_with("- ")).unwrap_or("");
        assert!(!first.contains("best0001"), "the kept rows show newest first: {out}");
    }

    #[test]
    fn a_decision_cue_ranks_first() {
        let ix = Index::memory(Arc::new(NoModel), Config::new(json!({}), PathBuf::from("/home/test"))).unwrap();
        add(&ix, "claude:plain001", "Locks", 5, &[("user", "what about postgres advisory locks for the job queue"),
                                                  ("assistant", "Advisory locks would serialise the job queue workers.")]);
        add(&ix, "claude:cue00001", "Locks", 5, &[("user", "we should use postgres advisory locks for the job queue"),
                                                  ("assistant", "Advisory locks now serialise the job queue workers.")]);
        let out = ix.decisions(&Ask { limit: 1, ..ask("postgres advisory locks job queue") }).unwrap();
        assert!(out.contains("claude:cue00001"), "{out}");
        assert!(!out.contains("claude:plain001"), "{out}");
    }

    #[test]
    fn cues_are_words_of_a_decision() {
        for yes in ["let's go with sqlite", "Use tabs instead", "never push to main", "don't add hooks", "approved",
                    "we decided on MLX", "Ship it", "from now on keep answers short", "switch to bge"] {
            assert!(CUE.is_match(yes), "{yes}");
        }
        for no in ["what does this function do", "show me the logs", "rules of the parser", "neverland"] {
            assert!(!CUE.is_match(no), "{no}");
        }
    }

    #[test]
    fn the_calling_session_is_the_live_one_that_holds_the_topic() {
        let ix = testing::index();
        let dir = std::env::temp_dir().join(format!("decisions-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a.jsonl"), dir.join("b.jsonl"));
        std::fs::write(&a, r#"{"type":"assistant","message":{"content":[{"type":"tool_use","input":{"query":"retry \"policy\""}}]}}"#).unwrap();
        std::fs::write(&b, r#"{"type":"user","message":{"content":"something else"}}"#).unwrap();
        let cwd = dir.to_string_lossy().into_owned();
        ix.db.tx(|t| {
            t.execute("INSERT INTO sessions(id, project, path) VALUES('claude:a', ?, ?)", params![cwd, a.to_string_lossy()])?;
            t.execute("INSERT INTO sessions(id, project, path) VALUES('claude:old', '/elsewhere', ?)", [b.to_string_lossy()])
        }).unwrap();
        assert_eq!(ix.calling_session(&cwd, "retry \"policy\""), Some("claude:a".into()));
        // a live session without the topic is another tab, or the caller has no transcript: nothing is left out
        assert_eq!(ix.calling_session(&cwd, "anything"), None);
        ix.db.tx(|t| t.execute("INSERT INTO sessions(id, project, path) VALUES('claude:b', ?, ?)", params![format!("{cwd}/sub"), b.to_string_lossy()]))
            .unwrap();
        assert_eq!(ix.calling_session(&cwd, "retry \"policy\""), Some("claude:a".into()));
        assert_eq!(ix.calling_session(&cwd, "something else"), Some("claude:b".into()), "a folder inside cwd counts");
        assert_eq!(ix.calling_session("/nowhere", "retry"), None);
        // a session in a folder around cwd (the home folder) is live from everywhere under it, so it is never the caller
        assert_eq!(ix.calling_session(&format!("{cwd}/deeper/repo"), "retry \"policy\""), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_caller_in_cwd_comes_before_one_in_a_folder_inside() {
        let ix = testing::index();
        let dir = std::env::temp_dir().join(format!("decisions-near-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a.jsonl"), dir.join("b.jsonl"));
        std::fs::write(&a, r#"{"input":{"query":"webhook retries"}}"#).unwrap();
        // the session inside is written last, so it is the newer one
        std::fs::write(&b, r#"{"input":{"query":"webhook retries"}}"#).unwrap();
        let cwd = dir.to_string_lossy().into_owned();
        ix.db.tx(|t| {
            t.execute("INSERT INTO sessions(id, project, path) VALUES('claude:here', ?, ?)", params![cwd, a.to_string_lossy()])?;
            t.execute("INSERT INTO sessions(id, project, path) VALUES('claude:inside', ?, ?)", params![format!("{cwd}/pkg"), b.to_string_lossy()])
        }).unwrap();
        assert_eq!(ix.calling_session(&cwd, "webhook retries"), Some("claude:here".into()));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The test embedder with a measured floor, as the app's model has.
    struct Floored(testing::Words, f32);

    impl Embed for Floored {
        fn embed(&self, texts: &[&str], query: bool) -> Vec<Vec<f32>> {
            self.0.embed(texts, query)
        }
        fn dim(&self) -> usize {
            self.0.dim()
        }
        fn decision_floor(&self) -> Option<f32> {
            Some(self.1)
        }
    }

    #[test]
    fn with_a_floor_an_unrelated_topic_finds_nothing() {
        let ix = Index::memory(Arc::new(Floored(testing::Words(256), 0.3)), Config::new(json!({}), PathBuf::from("/home/test"))).unwrap();
        add(&ix, "claude:deploy01", "Deploy", 5, &DEPLOY);
        add(&ix, "claude:parser01", "Parser", 6, &PARSER);
        memory(&ix, "feedback_no_llm", "no_llm: never load a text model\n\nThe embedding model is the only model that pond.wiki loads.");
        ix.thoughts_rebuild(60.0, &|_| {});
        assert!(ix.decisions(&ask("kubernetes helm ingress")).unwrap().contains("claude:deploy01"));
        let out = ix.decisions(&ask("sourdough starter hydration ratio")).unwrap();
        assert!(out.starts_with("No earlier decisions"), "{out}");
    }

    #[test]
    fn topic_words_match_whole_or_with_an_ending() {
        let t = tokens("We prefer the previous stage; the tests passed and the data was ingested.");
        assert!(holds(&t, "test") && holds(&t, "ingest") && holds(&t, "prefer"));
        assert!(!holds(&t, "pre"), "a short word counts only whole");
        assert!(!holds(&t, "tag"), "no word inside another word");
        assert!(holds(&t, "pass"), "a word of 4 letters or more counts with an ending");
    }

    #[test]
    fn the_reply_shows_its_paragraph_on_the_topic() {
        let words = topic_words("retry policy for webhooks");
        let reply = "Read the handler.\n\nWebhooks now retry with a backoff policy of five tries.\n\nI push the branch when the tests pass.";
        assert_eq!(on_topic(reply, &words), Some("Webhooks now retry with a backoff policy of five tries."));
        assert_eq!(on_topic("Short.\n\nI push the branch when the tests pass.", &words), Some("I push the branch when the tests pass."));
    }

    #[test]
    fn session_ids_come_from_links_and_hit_ids() {
        assert_eq!(session_id("pondwiki://session/claude:ab-12"), "claude:ab-12");
        assert_eq!(session_id("pensieve://session/claude:ab-12"), "claude:ab-12");
        assert_eq!(session_id(" session:claude:memory/-w/x "), "claude:memory/-w/x");
        assert_eq!(session_id("claude:ab"), "claude:ab");
    }
}
