//! The Claude Code prompt hook (spec 8): `memowees hook prompt --port P` runs on each UserPromptSubmit and asks the
//! daemon's `POST /hook/prompt` for memory cards that may apply to the prompt.
//!
//! The client must never slow or break a prompt: it has a hard deadline (CLIENT_DEADLINE_MS from its start), it
//! always exits 0, and it prints nothing unless the daemon answered with a card in time. It starts no engine, reads
//! no settings and logs nothing.
//!
//! The route answers 204 whenever it shows nothing. Setting `memory_hook`: `off` (the default), `shadow` (rank and
//! log what would be shown, show nothing) or `on`. `on` shows cards only with a floor measured for the model.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use index::memory::{self, Ctx, MemHit, Mode};
use index::{Index, family};
use serde_json::{Value, json};

use crate::engine::Engine;

/// Tokens of the query, the query instruction and special tokens included, so that its padded length is 64 or
/// 128: the two GPU kernel shapes the warm-up builds.
pub const HOOK_QUERY_TOKENS: usize = 128;
/// Prompts with fewer words or characters are skipped by the client without a request.
pub const HOOK_MIN_WORDS: usize = 4;
pub const HOOK_MIN_CHARS: usize = 24;
pub const CARD_CHARS: usize = 280;
pub const HOOK_OUT_CHARS: usize = 800;
/// Measured from the kernel's start of the client process, so that loading, stdin and connect count against it.
pub const CLIENT_DEADLINE_MS: u64 = 120;
pub const CONNECT_MS: u64 = 30;
/// The route answers 204 once this much time passed since it read the request.
pub const SERVER_BUDGET_MS: u64 = 90;
/// The client sends the time it has left (`deadline_ms`); the route keeps this much of it for sending the answer and
/// for the client's read, so that it never records a card the client gave up on.
pub const SEND_MARGIN_MS: u64 = 10;
/// The route's longest wait for the model's lock, which indexing holds for one text at a time while a query waits.
pub const LOCK_WAIT_MS: u64 = 50;
const STDIN_MAX: u64 = 256 * 1024;
/// A hook runner that never closes stdin costs this much.
const STDIN_WAIT: Duration = Duration::from_millis(20);
const PROMPT_CHARS: usize = 2000;
const DESCRIPTION_CHARS: usize = 160;
const SHADOW_TOP: usize = 3;
/// Claude Code's own limit for hook output is 10,000 characters; a larger answer is dropped, not cut.
const OUT_MAX: usize = 10_000;
/// Tags that open the text of prompts Claude Code writes itself (notifications, reminders, slash command output).
const OWN_TAGS: [&str; 3] = ["task-notification", "system-reminder", "command-"];
const HEADER: &str = "memowees memories that may apply (saved notes, may be stale; Read the file before relying on details):";

/// Why the hook's query vector is missing.
#[derive(Debug, Clone, PartialEq)]
pub enum Miss {
    NotLoaded,
    /// The model's lock stayed busy for the whole wait.
    Busy,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookMode {
    Off,
    Shadow,
    On,
}

impl HookMode {
    /// Anything but "on" or "shadow" is off.
    pub fn parse(v: &Value) -> HookMode {
        match v.as_str().map(str::trim) {
            Some("on") => HookMode::On,
            Some("shadow") => HookMode::Shadow,
            _ => HookMode::Off,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            HookMode::Off => "off",
            HookMode::Shadow => "shadow",
            HookMode::On => "on",
        }
    }
}

/// The setting `memory_hook`, read from disk on each call so that a change applies to the next prompt.
pub fn mode() -> HookMode {
    HookMode::parse(&crate::settings::load()["memory_hook"])
}

fn cards_setting() -> usize {
    crate::settings::load()["memory_hook_cards"].as_u64().map_or(memory::HOOK_CARDS, |n| n as usize).clamp(1, memory::HOOK_CARDS_MAX)
}

/// Why a prompt costs nothing (spec 8.2 step 3), the same in the client and the route. None: ask.
pub fn skip_reason(v: &Value) -> Option<&'static str> {
    if !v.is_object() {
        return Some("not_json");
    }
    if v.get("agent_id").is_some_and(|a| !a.is_null()) {
        return Some("subagent");
    }
    let prompt = v["prompt"].as_str().unwrap_or("").trim_start();
    if prompt.starts_with('/') {
        return Some("slash_command");
    }
    if prompt.strip_prefix('<').is_some_and(|rest| OWN_TAGS.iter().any(|t| rest.starts_with(t))) || prompt.contains("<task-notification>") {
        return Some("own_tag");
    }
    if prompt.split_whitespace().count() < HOOK_MIN_WORDS || prompt.trim().chars().count() < HOOK_MIN_CHARS {
        return Some("short");
    }
    if v["cwd"].as_str().is_none_or(str::is_empty) {
        return Some("no_cwd");
    }
    None
}

/// `memowees hook <event> …`, dispatched by `main` before anything else. Never returns; exits 0.
pub fn client() -> ! {
    let start = Instant::now();
    let debug = std::env::var("MEMOWEES_HOOK_DEBUG").is_ok_and(|v| v == "1");
    if !debug {
        std::panic::set_hook(Box::new(|_| {}));
    }
    let args: Vec<String> = std::env::args_os().skip(2).map(|a| a.to_string_lossy().into_owned()).collect();
    let out = std::panic::catch_unwind(|| prompt_client(&args, start)).unwrap_or_else(|_| Err("panic".into()));
    match out {
        Ok(body) => {
            let mut so = std::io::stdout().lock();
            let _ = so.write_all(body.as_bytes()).and_then(|_| so.flush());
        }
        Err(why) if debug => eprintln!("memowees hook: {why} ({} ms)", start.elapsed().as_millis()),
        Err(_) => {}
    }
    std::process::exit(0)
}

/// Time since the kernel started this process. The binary links Metal, so the loader spends about 10 ms before
/// `main` runs; counting from `main` alone would let the hook's wall time pass CLIENT_DEADLINE_MS by that much.
fn since_spawn(start: Instant) -> Duration {
    // SAFETY: proc_pidinfo writes at most `size` bytes into the struct it is given
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let n = unsafe { libc::proc_pidinfo(std::process::id() as libc::c_int, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    let at_start = start.elapsed();
    if n != size {
        return at_start;
    }
    let spawned = std::time::UNIX_EPOCH + Duration::new(info.pbi_start_tvsec, 0) + Duration::from_micros(info.pbi_start_tvusec);
    // a clock change can make this nonsense: keep it between the time since main and one second
    std::time::SystemTime::now().duration_since(spawned).map_or(at_start, |d| d.clamp(at_start, Duration::from_secs(1)))
}

/// The hook's answer to print, or why there is none.
fn prompt_client(args: &[String], start: Instant) -> Result<String, String> {
    if args.first().map(String::as_str) != Some("prompt") {
        return Err("not the prompt event".into());
    }
    if std::env::var("MEMOWEES_HOOK").is_ok_and(|v| v == "0") {
        return Err("MEMOWEES_HOOK=0".into());
    }
    let port: u16 = args.iter().position(|a| a == "--port").and_then(|i| args.get(i + 1)).cloned()
        .or_else(|| std::env::var("MEMOWEES_PORT").ok()).and_then(|p| p.parse().ok()).unwrap_or(8790);
    let input = read_stdin()?;
    let v: Value = serde_json::from_slice(&input).map_err(|e| format!("stdin: {e}"))?;
    if let Some(why) = skip_reason(&v) {
        return Err(format!("skip: {why}"));
    }
    let prompt: String = v["prompt"].as_str().unwrap_or("").chars().take(PROMPT_CHARS).collect();
    let total = Duration::from_millis(CLIENT_DEADLINE_MS).saturating_sub(since_spawn(start));
    let body = json!({"session_id": v["session_id"], "cwd": v["cwd"], "transcript_path": v["transcript_path"], "prompt": prompt,
                      "deadline_ms": total.as_millis() as u64});
    let r = crate::http::local_deadline(port, "POST", "/hook/prompt", Some(&body.to_string()), Duration::from_millis(CONNECT_MS), total)?;
    if r.status != 200 {
        return Err(format!("status {}", r.status));
    }
    if r.body.len() >= OUT_MAX {
        return Err("answer too large".into());
    }
    let a: Value = serde_json::from_str(&r.body).map_err(|e| format!("answer: {e}"))?;
    match a["hookSpecificOutput"]["additionalContext"].as_str() {
        Some(t) if !t.trim().is_empty() => Ok(r.body),
        _ => Err("no additionalContext".into()),
    }
}

/// Stdin, at most STDIN_MAX bytes, read on a thread so that a writer that never closes it costs STDIN_WAIT.
fn read_stdin() -> Result<Vec<u8>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let r = std::io::stdin().lock().take(STDIN_MAX).read_to_end(&mut buf);
        let _ = tx.send(r.map(|_| buf));
    });
    match rx.recv_timeout(STDIN_WAIT) {
        Ok(Ok(b)) if !b.is_empty() => Ok(b),
        Ok(Ok(_)) => Err("empty stdin".into()),
        Ok(Err(e)) => Err(format!("stdin: {e}")),
        Err(_) => Err("stdin timeout".into()),
    }
}

/// The model as the route needs it, so that tests can stand in for EmbeddingGemma.
pub trait QueryModel: Send + Sync {
    fn loaded(&self) -> bool;
    /// Start a background load, once. True when this call started it.
    fn start_load(&self) -> bool;
    fn embed_capped(&self, text: &str, max_tokens: usize, wait: Duration) -> Result<Vec<f32>, Miss>;
}

impl QueryModel for Arc<crate::engine::Gemma> {
    fn loaded(&self) -> bool {
        crate::engine::Gemma::loaded(self).is_some()
    }
    fn start_load(&self) -> bool {
        crate::engine::Gemma::start_load(self)
    }
    fn embed_capped(&self, text: &str, max_tokens: usize, wait: Duration) -> Result<Vec<f32>, Miss> {
        self.embed_query_capped(text, max_tokens, wait)
    }
}

/// Memory ids shown to each session, with when (seconds since 1970), updated before the answer is sent (spec 7.1).
/// `shadow` is shadow mode's own record of what it would have shown, so that its log has the same dedupe and
/// turning the hook on starts from what was really shown.
#[derive(Default)]
struct Shown {
    on: HashMap<String, HashMap<String, f64>>,
    shadow: HashMap<String, HashMap<String, f64>>,
}

static SHOWN: LazyLock<Mutex<Shown>> = LazyLock::new(Default::default);
/// Past this many sessions, the record drops those with no show in the last SHOWN_KEEP_SECS.
const SHOWN_SESSIONS: usize = 500;
const SHOWN_KEEP_SECS: f64 = 3.0 * 86400.0;

/// Load the shown record from store.db's 'shown' rows of the last SHOWN_KEEP_SECS, on a thread of its own. The
/// engine calls it at start.
pub fn preload() {
    std::thread::spawn(|| {
        let Some(db) = crate::memstore::db() else { return };
        let since = (store::now() - SHOWN_KEEP_SECS) as i64;
        let rows: Vec<(String, String, i64)> = db.read(|c| {
            c.prepare("SELECT session_id, memory_id, MAX(at) FROM memory_use WHERE kind = 'shown' AND source = 'hook' \
                       AND session_id IS NOT NULL AND at >= ?1 GROUP BY session_id, memory_id")?
                .query_map([since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()
        }).unwrap_or_default();
        let mut s = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
        for (session, id, at) in rows {
            let e = s.on.entry(session).or_default().entry(id).or_insert(0.0);
            *e = e.max(at as f64);
        }
    });
}

fn prune(m: &mut HashMap<String, HashMap<String, f64>>, now: f64) {
    if m.len() > SHOWN_SESSIONS {
        m.retain(|_, ids| ids.values().any(|&at| at >= now - SHOWN_KEEP_SECS));
    }
}

/// What the route needs from the daemon.
pub struct Env<'a> {
    pub ix: &'a Index,
    pub model: &'a dyn QueryModel,
    pub mode: HookMode,
    pub cards: usize,
    pub home: &'a Path,
}

/// The route's answer, and what it logs after answering.
pub struct Outcome {
    pub code: u16,
    pub body: Option<Value>,
    pub log: Log,
}

#[derive(Default)]
pub struct Log {
    pub session: Option<String>,
    pub cwd: String,
    pub transcript: Option<String>,
    pub mode: Option<HookMode>,
    /// Why nothing was shown: a skip reason, `no_hits`, or `shadow` for a shadow ranking that had hits.
    pub reason: Option<String>,
    pub chars: usize,
    /// (id, path, gate) of each card shown, or that shadow mode would show.
    pub hits: Vec<(String, String, f32)>,
    /// Shadow mode: (id, raw cosine) of the SHADOW_TOP nearest memories, shown or not.
    pub top: Vec<(String, f32)>,
    pub laps: serde_json::Map<String, Value>,
    pub ms: f64,
    /// The body was a JSON object, so its session can be bound and the call logged.
    pub parsed: bool,
}

/// Spec 8.3 step 7: the prompt without fenced code blocks and without lines that are more than 40% non-letters
/// (white space aside), its white space collapsed.
pub fn query_text(prompt: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut fenced = false;
    for line in prompt.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let chars: Vec<char> = line.chars().filter(|c| !c.is_whitespace()).collect();
        if chars.is_empty() {
            continue;
        }
        let letters = chars.iter().filter(|c| c.is_alphabetic()).count();
        if (chars.len() - letters) as f32 > 0.4 * chars.len() as f32 {
            continue;
        }
        out.push(line);
    }
    out.join(" ").split_whitespace().collect::<Vec<_>>().join(" ")
}

fn cut(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    format!("{}…", s.chars().take(n.saturating_sub(1)).collect::<String>().trim_end())
}

/// The last part of a family key, which is a remote URL without its scheme or a root path.
fn repo_name(key: &str) -> &str {
    key.trim_end_matches('/').rsplit('/').next().unwrap_or(key)
}

/// One card (spec 8.3), at most CARD_CHARS: the description is cut to fit, the path never.
pub fn card(h: &MemHit, caller: Option<&str>, home: &Path) -> String {
    let m = &h.mem;
    let mut tags: Vec<String> = Vec::new();
    if let Some(t) = m.mtype {
        tags.push(t.as_str().to_string());
    }
    tags.push(m.modified.as_deref().and_then(|d| d.get(..10)).unwrap_or("no date").to_string());
    let mut tag = tags.join(", ");
    if let Some(f) = m.family.as_deref().filter(|f| *f != family::HOME && Some(*f) != caller) {
        tag.push_str(&format!(" · {}", repo_name(f)));
    }
    let stale = if h.stale { " (status may be stale)" } else { "" };
    let path = crate::memtool::tilde(Path::new(&m.path), home);
    let fixed = format!("- {} ({tag}): ", m.name).chars().count() + stale.len() + 1 + path.chars().count();
    let room = CARD_CHARS.saturating_sub(fixed).min(DESCRIPTION_CHARS);
    let desc = cut(m.description.trim(), room);
    format!("- {} ({tag}): {desc}{stale} {path}", m.name)
}

/// The block of cards, at most HOOK_OUT_CHARS: a card that does not fit is left out. Returns the hits whose cards
/// fit, in order, which are the only ones recorded as shown, and the block (None: no card fits).
pub fn fit_cards(hits: &[MemHit], caller: Option<&str>, home: &Path) -> (Vec<MemHit>, Option<String>) {
    let mut text = HEADER.to_string();
    let mut kept = Vec::new();
    for h in hits {
        let c = card(h, caller, home);
        if text.chars().count() + 1 + c.chars().count() <= HOOK_OUT_CHARS {
            text.push('\n');
            text.push_str(&c);
            kept.push(h.clone());
        }
    }
    let text = (!kept.is_empty()).then_some(text);
    (kept, text)
}

/// The route's time budget: SERVER_BUDGET_MS, or less when the client sent `deadline_ms` (the time it has left)
/// and that minus SEND_MARGIN_MS is shorter.
fn budget_of(v: &Value) -> Duration {
    let ms = v["deadline_ms"].as_u64().map_or(SERVER_BUDGET_MS, |c| c.saturating_sub(SEND_MARGIN_MS).min(SERVER_BUDGET_MS));
    Duration::from_millis(ms)
}

/// The route (spec 8.3) up to its answer. `env` is None while the index opens. The caller sends the answer, then
/// writes `log` on another thread.
pub fn handle(body: &[u8], env: Option<&Env>, t0: Instant) -> Outcome {
    let mut log = Log::default();
    macro_rules! skip {
        ($why:expr) => {{
            log.reason = Some(String::from($why));
            log.ms = t0.elapsed().as_secs_f64() * 1000.0;
            return Outcome { code: 204, body: None, log };
        }};
    }
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let budget = budget_of(&v);
    if v.is_object() {
        log.parsed = true;
        log.session = v["session_id"].as_str().filter(|s| !s.is_empty()).map(crate::memstore::raw_session);
        log.cwd = v["cwd"].as_str().unwrap_or("").to_string();
        log.transcript = v["transcript_path"].as_str().filter(|s| !s.is_empty()).map(String::from);
        log.chars = v["prompt"].as_str().map_or(0, |p| p.chars().count());
    }
    let Some(env) = env else { skip!("opening") };
    log.mode = Some(env.mode);
    if env.mode == HookMode::Off {
        skip!("off");
    }
    if let Some(why) = skip_reason(&v) {
        skip!(why);
    }
    let floor = env.ix.embedder.memory_prompt_floor();
    if floor.is_none() && env.mode == HookMode::On {
        skip!("uncalibrated");
    }
    // shadow without a measured floor ranks with the sweep's start value; it never answers with a body
    let floor_used = floor.or(Some(memory::HOOK_FLOOR_START));
    if !env.model.loaded() {
        env.model.start_load();
        skip!("model_loading");
    }
    let prompt: String = v["prompt"].as_str().unwrap_or("").chars().take(PROMPT_CHARS).collect();
    let text = query_text(&prompt);
    if text.split_whitespace().count() < HOOK_MIN_WORDS {
        skip!("short_query");
    }
    if t0.elapsed() > budget {
        skip!("budget");
    }
    let wait = Duration::from_millis(LOCK_WAIT_MS).min(budget.saturating_sub(t0.elapsed()));
    let t_embed = Instant::now();
    let q = env.model.embed_capped(&text, HOOK_QUERY_TOKENS, wait);
    log.laps.insert("embed".into(), json!(ms(t_embed)));
    let q = match q {
        Ok(q) => q,
        Err(Miss::Busy) => skip!("busy"),
        Err(Miss::NotLoaded) => skip!("model_loading"),
        Err(Miss::Failed(e)) => skip!(format!("embed_error: {e}")),
    };
    if t0.elapsed() > budget {
        skip!("budget");
    }
    let caller = crate::memtool::caller_family(Path::new(&log.cwd), env.home);
    let words: Vec<String> = memory::content_words(&text).into_iter().collect();
    let t_rank = Instant::now();
    let shadow = env.mode == HookMode::Shadow;
    let session = log.session.clone().unwrap_or_default();
    let (ranked, kept, text) = {
        // ranked and recorded under one lock: a prompt that fires twice at once cannot show a card twice. Only the
        // cards that fit in HOOK_OUT_CHARS are recorded, and only when the answer still goes out within the budget.
        let mut s = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
        let book = if shadow { &mut s.shadow } else { &mut s.on };
        let seen = book.get(&session).cloned().unwrap_or_default();
        let ctx = Ctx { floor: floor_used, shown: Some(&seen), ..Ctx::new(Mode::Hook, caller.as_deref(), env.cards) };
        let hits = env.ix.memory_rank(&q, &words, &ctx).hits;
        let (kept, text) = fit_cards(&hits, caller.as_deref(), env.home);
        if !kept.is_empty() && t0.elapsed() > budget {
            drop(s);
            log.laps.insert("rank".into(), json!(ms(t_rank)));
            skip!("budget");
        }
        if !kept.is_empty() && !session.is_empty() {
            let now = store::now();
            prune(book, now);
            let mine = book.entry(session.clone()).or_default();
            for h in &kept {
                mine.insert(h.mem.id.clone(), now);
            }
        }
        (hits.len(), kept, text)
    };
    log.laps.insert("rank".into(), json!(ms(t_rank)));
    log.hits = kept.iter().map(|h| (h.mem.id.clone(), h.mem.path.clone(), h.gate)).collect();
    // memory_near builds the cache when there is none: only on a built one, as the ranking above
    if shadow && env.ix.mem_cache_built().is_some() {
        log.top = env.ix.memory_near(&q, &|_| true).into_iter().take(SHADOW_TOP).map(|n| (n.id, n.score)).collect();
    }
    log.ms = t0.elapsed().as_secs_f64() * 1000.0;
    if ranked == 0 {
        log.reason = Some("no_hits".into());
        return Outcome { code: 204, body: None, log };
    }
    let Some(text) = text else {
        log.reason = Some("too_long".into());
        return Outcome { code: 204, body: None, log };
    };
    if shadow {
        log.reason = Some("shadow".into());
        return Outcome { code: 204, body: None, log };
    }
    Outcome {
        code: 200,
        body: Some(json!({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "additionalContext": text}})),
        log,
    }
}

/// The route while the index opens (no engine yet). With the hook off it is an `off` call, which writes no usage
/// row; else `opening`.
pub fn handle_opening(body: &[u8], mode: HookMode, t0: Instant) -> Outcome {
    let mut o = handle(body, None, t0);
    if mode == HookMode::Off {
        o.log.mode = Some(HookMode::Off);
        o.log.reason = Some("off".into());
    }
    o
}

/// Milliseconds since `t`, to 0.01 ms.
fn ms(t: Instant) -> f64 {
    (t.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0
}

/// The usage row of a hook call (spec 8.3 step 11). No prompt text: only its length.
pub fn usage_row(log: &Log) -> crate::usage::Call {
    let mode = log.mode.map(HookMode::as_str);
    let round = |x: f32| (x * 1000.0).round() / 1000.0;
    let results: Vec<Value> = log.hits.iter().map(|(id, path, gate)| json!([id, path, round(*gate)])).collect();
    let top: Vec<Value> = log.top.iter().map(|(id, s)| json!([id, round(*s)])).collect();
    crate::usage::Call {
        source: "hook",
        tool: "hook_prompt".into(),
        client: "claude".into(),
        cwd: log.cwd.clone(),
        args: json!({"chars": log.chars, "mode": mode}),
        ms: log.ms,
        ok: !log.reason.as_deref().is_some_and(|r| r == "busy" || r == "budget" || r.starts_with("embed_error")),
        error: log.reason.clone(),
        n_results: Some(log.hits.len() as i64),
        results: if log.mode == Some(HookMode::Shadow) {
            (!results.is_empty() || !top.is_empty()).then(|| json!({"would_show": results, "top": top}))
        } else {
            (!results.is_empty()).then(|| json!(results))
        },
        out_chars: 0,
        session_id: log.session.clone(),
        laps: (!log.laps.is_empty()).then(|| Value::Object(log.laps.clone())),
        ..Default::default()
    }
}

/// `POST /hook/prompt` in the daemon: the answer now; the binding and the logs on a thread after it.
pub fn serve(body: &[u8], engine: Option<&Arc<Engine>>) -> (u16, Option<Value>) {
    let t0 = Instant::now();
    let home = store::home();
    let mode = mode();
    let out = match engine {
        Some(e) => {
            let model: Arc<crate::engine::Gemma> = e.gemma.clone();
            // the setting is read from disk on each prompt, so a change is first seen here
            model.apply_hook_mode(mode);
            let env = Env { ix: &e.ix, model: &model, mode, cards: cards_setting(), home: &home };
            handle(body, Some(&env), t0)
        }
        None => handle_opening(body, mode, t0),
    };
    let Outcome { code, body, log } = out;
    if log.parsed {
        std::thread::spawn(move || write_log(&log));
    }
    (code, body)
}

/// The writes after the answer: the session's binding (spec 8.3 step 3, also when the hook is off, for the caller
/// lookup of `remember`), 'shown' uses (mode on only), and the usage row (not when off).
fn write_log(log: &Log) {
    if let (Some(db), Some(s)) = (crate::memstore::db(), log.session.as_deref()) {
        let _ = crate::memstore::bind(db, s, Some(&log.cwd), log.transcript.as_deref(), None);
        if log.mode == Some(HookMode::On) && log.reason.is_none() && !log.hits.is_empty() {
            let ids: Vec<String> = log.hits.iter().map(|h| h.0.clone()).collect();
            let _ = crate::memstore::log_use(db, &ids, "shown", "hook", Some(s), None);
        }
    }
    if log.reason.as_deref() != Some("off") {
        crate::usage::record(usage_row(log));
    }
}

#[cfg(test)]
mod tests;
