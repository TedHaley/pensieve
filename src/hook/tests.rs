//! Spec test 13: the hook route with a stand-in model and a temp HOME.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use index::{Config, Embed};

use super::*;

/// Words hashed into a unit vector, so that texts that share words are near; `floor` is its prompt floor.
struct Words {
    floor: Option<f32>,
}

fn words_vec(t: &str) -> Vec<f32> {
    let mut v = vec![0f32; 64];
    for w in t.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2) {
        v[(w.bytes().fold(5381u64, |h, b| h.wrapping_mul(33) ^ b as u64) % 64) as usize] += 1.0;
    }
    index::vectors::unit(&v)
}

impl Embed for Words {
    fn embed(&self, texts: &[&str], _query: bool) -> Vec<Vec<f32>> {
        texts.iter().map(|t| words_vec(t)).collect()
    }
    fn dim(&self) -> usize {
        64
    }
    fn memory_prompt_floor(&self) -> Option<f32> {
        self.floor
    }
}

/// The model of the route: loaded or not, its lock, and how often a load was started (once at most, as Gemma's).
struct Model {
    loaded: bool,
    lock: Mutex<()>,
    load_calls: AtomicUsize,
    started: AtomicBool,
}

impl Model {
    fn new(loaded: bool) -> Model {
        Model { loaded, lock: Mutex::new(()), load_calls: AtomicUsize::new(0), started: AtomicBool::new(false) }
    }
}

impl QueryModel for Model {
    fn loaded(&self) -> bool {
        self.loaded
    }
    fn start_load(&self) -> bool {
        self.load_calls.fetch_add(1, Ordering::SeqCst);
        !self.started.swap(true, Ordering::SeqCst)
    }
    fn embed_capped(&self, text: &str, _max_tokens: usize, wait: Duration) -> Result<Vec<f32>, Miss> {
        let _g = embed::try_lock_for(&self.lock, wait).ok_or(Miss::Busy)?;
        Ok(words_vec(text))
    }
}

struct Fixture {
    dir: PathBuf,
    home: PathBuf,
    app: PathBuf,
    ix: Index,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Fixture {
    fn new(name: &str, floor: Option<f32>) -> Fixture {
        // /tmp, so that a project folder's name decodes back to its path
        let dir = PathBuf::from("/tmp").canonicalize().unwrap().join(format!("memopool-hook-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let app = home.join("work/app");
        std::fs::create_dir_all(app.join(".git")).unwrap();
        std::fs::write(app.join(".git/config"), "[remote \"origin\"]\n\turl = git@github.com:me/app.git\n").unwrap();
        std::fs::write(app.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let mem = home.join(".claude/projects").join(family::encode(&app.to_string_lossy())).join("memory");
        std::fs::create_dir_all(&mem).unwrap();
        let file = |name: &str, desc: &str, body: &str| format!(
            "---\nname: {name}\ndescription: \"{desc}\"\nmetadata:\n  node_type: memory\n  type: feedback\n  modified: 2026-11-20T10:00:00.000Z\n---\n\n{body}\n");
        std::fs::write(mem.join("no-hive-no-medallion.md"), file("no-hive-no-medallion",
            "New code: no hive_metastore reads or writes, no bronze silver gold names; blocking in reviews",
            "Never read hive_metastore tables in new code. No bronze, silver or gold names.")).unwrap();
        std::fs::write(mem.join("tabs.md"), file("tabs", "Use tabs in the makefile", "Makefiles need tabs.")).unwrap();
        let cfg = Config::new(serde_json::json!({"skip_temp_sessions": false}), home.clone());
        let ix = Index::memory(Arc::new(Words { floor }), cfg).unwrap();
        ix.sync_sessions(None, None, &|_| {});
        assert_eq!(ix.mem_cache().len(), 2);
        Fixture { dir, home, app, ix }
    }

    fn body(&self, session: &str, prompt: &str) -> Vec<u8> {
        json!({"session_id": session, "cwd": self.app, "transcript_path": "/x/t.jsonl", "prompt": prompt}).to_string().into_bytes()
    }

    fn run(&self, model: &Model, mode: HookMode, body: &[u8]) -> Outcome {
        let env = Env { ix: &self.ix, model, mode, cards: 2, home: &self.home };
        handle(body, Some(&env), Instant::now())
    }
}

const HIVE: &str = "should the new table read hive_metastore and use silver gold bronze names";

#[test]
fn no_engine_gives_204() {
    let o = handle(br#"{"session_id":"s","cwd":"/tmp","prompt":"a prompt with enough words in it"}"#, None, Instant::now());
    assert_eq!((o.code, o.body.is_none(), o.log.reason.as_deref()), (204, true, Some("opening")));
    assert!(o.log.parsed);
    let o = handle(b"not json", None, Instant::now());
    assert_eq!(o.code, 204);
    assert!(!o.log.parsed, "garbage is neither bound nor logged");
}

#[test]
fn an_unloaded_model_gives_204_and_starts_one_load() {
    let f = Fixture::new("unloaded", Some(0.3));
    let m = Model::new(false);
    for s in ["unloaded-1", "unloaded-2"] {
        let o = f.run(&m, HookMode::On, &f.body(s, HIVE));
        assert_eq!((o.code, o.log.reason.as_deref()), (204, Some("model_loading")));
    }
    assert_eq!(m.load_calls.load(Ordering::SeqCst), 2, "each prompt asks for the load");
    assert!(m.started.load(Ordering::SeqCst));
}

#[test]
fn a_held_model_lock_gives_204_within_the_wait() {
    let f = Fixture::new("busy", Some(0.3));
    let m = Model::new(true);
    let _held = m.lock.lock().unwrap();
    let t = Instant::now();
    let o = f.run(&m, HookMode::On, &f.body("busy-1", HIVE));
    let took = t.elapsed();
    assert_eq!((o.code, o.log.reason.as_deref()), (204, Some("busy")));
    assert!(took < Duration::from_millis(LOCK_WAIT_MS + 10), "{took:?}");
    assert!(took >= Duration::from_millis(LOCK_WAIT_MS - 5), "it waited for the lock: {took:?}");
    assert!(!usage_row(&o.log).ok);
}

#[test]
fn on_shows_a_card_once_per_session() {
    let f = Fixture::new("on", Some(0.3));
    let m = Model::new(true);
    let o = f.run(&m, HookMode::On, &f.body("on-1", HIVE));
    assert_eq!(o.code, 200, "{:?}", o.log.reason);
    let text = o.body.as_ref().unwrap()["hookSpecificOutput"]["additionalContext"].as_str().unwrap().to_string();
    assert_eq!(o.body.as_ref().unwrap()["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
    assert!(text.starts_with(HEADER), "{text}");
    let line = text.lines().nth(1).unwrap();
    assert!(line.starts_with("- no-hive-no-medallion (feedback, 2026-11-20): New code: no hive_metastore"), "{line}");
    assert!(line.ends_with("/memory/no-hive-no-medallion.md") && line.contains(" ~/.claude/projects/"), "{line}");
    assert!(text.chars().count() <= HOOK_OUT_CHARS && text.lines().skip(1).all(|l| l.chars().count() <= CARD_CHARS));
    assert!(!text.contains("tabs"), "a memory below the floor is not shown: {text}");
    assert_eq!(o.log.hits.len(), 1);
    // the same session: already shown, nothing now; another session sees it
    let again = f.run(&m, HookMode::On, &f.body("on-1", HIVE));
    assert_eq!((again.code, again.log.reason.as_deref()), (204, Some("no_hits")));
    assert_eq!(f.run(&m, HookMode::On, &f.body("on-2", HIVE)).code, 200);
    // nothing near: 204
    let none = f.run(&m, HookMode::On, &f.body("on-3", "please rename this variable to something clearer now"));
    assert_eq!((none.code, none.log.reason.as_deref()), (204, Some("no_hits")));
}

#[test]
fn shadow_never_answers_with_a_body_and_logs_what_it_would_show() {
    let f = Fixture::new("shadow", Some(0.3));
    let m = Model::new(true);
    let o = f.run(&m, HookMode::Shadow, &f.body("shadow-1", HIVE));
    assert_eq!((o.code, o.body.is_none(), o.log.reason.as_deref()), (204, true, Some("shadow")));
    assert_eq!(o.log.hits.len(), 1);
    // shadow keeps its own record: a later "on" prompt of the session still shows the card
    assert_eq!(f.run(&m, HookMode::On, &f.body("shadow-1", HIVE)).code, 200);
    // without a measured floor, shadow ranks with the sweep's start value and still shows nothing
    let g = Fixture::new("shadow-nofloor", None);
    let o = g.run(&m, HookMode::Shadow, &g.body("shadow-2", HIVE));
    assert_eq!((o.code, o.body.is_none()), (204, true));
    assert!(matches!(o.log.reason.as_deref(), Some("shadow" | "no_hits")));
    // usage row: source hook, would_show, no prompt text
    let row = usage_row(&f.run(&m, HookMode::Shadow, &f.body("shadow-3", HIVE)).log);
    assert_eq!((row.source, row.tool.as_str()), ("hook", "hook_prompt"));
    assert_eq!(row.session_id.as_deref(), Some("shadow-3"));
    let results = row.results.clone().unwrap();
    assert!(results["would_show"][0][0].as_str().unwrap().ends_with("/no-hive-no-medallion"));
    assert_eq!(row.args["mode"], "shadow");
    assert_eq!(row.args["chars"], HIVE.chars().count());
    assert!(!row.args.to_string().contains("hive_metastore"));
    assert!(row.laps.as_ref().unwrap()["embed"].is_number() && row.laps.as_ref().unwrap()["rank"].is_number());
    // written to a usage log and read back by the stats
    let db = crate::usage::open(&f.dir.join("store.db")).unwrap();
    crate::usage::record_in(&db, row);
    let rows = crate::usage::hook_rows_in(&db, store::now() - 60.0);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].mode.as_deref(), Some("shadow"));
    let s = crate::stats::hook_summary(&rows, &[("shadow-3".into(), rows[0].ids[0].clone(), store::now())], store::now() + 1.0);
    assert_eq!(s["day"]["shadow_would_show"], 1);
    assert_eq!(s["day"]["shown"], 0);
    assert_eq!(s["day"]["opened_after_would_show"], json!({"opened": 1, "of": 1}));
}

#[test]
fn off_uncalibrated_and_skips_give_204() {
    let f = Fixture::new("modes", None);
    let m = Model::new(true);
    let reason = |mode, body: &[u8]| f.run(&m, mode, body).log.reason;
    assert_eq!(reason(HookMode::Off, &f.body("m-1", HIVE)).as_deref(), Some("off"));
    assert_eq!(reason(HookMode::On, &f.body("m-1", HIVE)).as_deref(), Some("uncalibrated"));
    assert_eq!(reason(HookMode::On, &f.body("m-1", "yes")).as_deref(), Some("short"));
    assert_eq!(reason(HookMode::On, &f.body("m-1", "/review this pull request please now")).as_deref(), Some("slash_command"));
    let code = "fix this:\n```\nlet x = 1;\nlet y = 2;\nlet z = x + y;\n```\n{}[]();;;===";
    let g = Fixture::new("modes-on", Some(0.3));
    assert_eq!(g.run(&m, HookMode::On, &g.body("m-2", code)).log.reason.as_deref(), Some("short_query"));
}

#[test]
fn off_writes_no_usage_row_for_skipped_prompts_or_while_opening() {
    let f = Fixture::new("off-rows", None);
    let m = Model::new(true);
    let o = f.run(&m, HookMode::Off, &f.body("off-1", "yes"));
    assert_eq!(o.log.reason.as_deref(), Some("off"), "off comes before the skip rules");
    let body = br#"{"session_id":"s","cwd":"/tmp","prompt":"a prompt with enough words in it"}"#;
    let o = handle_opening(body, HookMode::Off, Instant::now());
    assert_eq!((o.code, o.log.reason.as_deref(), o.log.mode), (204, Some("off"), Some(HookMode::Off)));
    assert!(o.log.parsed, "the session is still bound");
    assert_eq!(handle_opening(body, HookMode::Shadow, Instant::now()).log.reason.as_deref(), Some("opening"));
}

#[test]
fn a_card_left_out_for_room_is_not_recorded_as_shown() {
    let f = Fixture::new("room", Some(0.3));
    let mem = f.home.join(".claude/projects").join(family::encode(&f.app.to_string_lossy())).join("memory");
    let words = "zebra quokka narwhal pangolin axolotl capybara";
    for i in 0..3 {
        let name = format!("animal-rule-number-{i}-with-a-long-name-here");
        let desc = format!("{words} {}", "rule detail ".repeat(14));
        std::fs::write(mem.join(format!("{name}.md")), format!(
            "---\nname: {name}\ndescription: \"{desc}\"\nmetadata:\n  node_type: memory\n  type: feedback\n  modified: 2026-11-2{i}T10:00:00.000Z\n---\n\n{words}\n")).unwrap();
    }
    f.ix.sync_sessions(None, None, &|_| {});
    assert_eq!(f.ix.mem_cache().len(), 5);
    let m = Model::new(true);
    let env = Env { ix: &f.ix, model: &m, mode: HookMode::On, cards: 3, home: &f.home };
    let prompt = format!("which rule covers {words} today");
    let o = handle(&f.body("room-1", &prompt), Some(&env), Instant::now());
    assert_eq!(o.code, 200, "{:?}", o.log.reason);
    let text = o.body.as_ref().unwrap()["hookSpecificOutput"]["additionalContext"].as_str().unwrap().to_string();
    let shown = text.lines().skip(1).count();
    assert!(text.chars().count() <= HOOK_OUT_CHARS && shown == 2, "{text}");
    assert_eq!(o.log.hits.len(), 2, "only the cards sent are logged as shown");
    // the third, left out for room, comes on the next prompt of the session
    let again = handle(&f.body("room-1", &prompt), Some(&env), Instant::now());
    assert_eq!(again.code, 200, "{:?}", again.log.reason);
    assert_eq!(again.log.hits.len(), 1);
    assert!(o.log.hits.iter().all(|h| h.0 != again.log.hits[0].0));
}

#[test]
fn a_client_with_no_time_left_gets_nothing_and_nothing_is_recorded() {
    let f = Fixture::new("deadline", Some(0.3));
    let m = Model::new(true);
    let mut late: Value = serde_json::from_slice(&f.body("late-1", HIVE)).unwrap();
    late["deadline_ms"] = json!(SEND_MARGIN_MS);
    let o = f.run(&m, HookMode::On, late.to_string().as_bytes());
    assert_eq!((o.code, o.log.reason.as_deref()), (204, Some("budget")));
    assert!(o.log.hits.is_empty());
    // the session was not marked: with time left, it gets the card
    let mut ok = late.clone();
    ok["deadline_ms"] = json!(100);
    assert_eq!(budget_of(&ok), Duration::from_millis(SERVER_BUDGET_MS));
    assert_eq!(budget_of(&json!({"deadline_ms": 40})), Duration::from_millis(40 - SEND_MARGIN_MS));
    assert_eq!(f.run(&m, HookMode::On, ok.to_string().as_bytes()).code, 200);
}

#[test]
fn skip_rules() {
    let v = |p: &str| json!({"prompt": p, "cwd": "/w", "session_id": "s"});
    assert_eq!(skip_reason(&v("fix the failing test in parsers.rs")), None);
    assert_eq!(skip_reason(&v("yes")), Some("short"));
    assert_eq!(skip_reason(&v("ok do it now")), Some("short"), "4 words but under 24 characters");
    assert_eq!(skip_reason(&v("/cmd with some arguments here")), Some("slash_command"));
    assert_eq!(skip_reason(&v("<task-notification>done</task-notification> and more words")), Some("own_tag"));
    assert_eq!(skip_reason(&v("<system-reminder>x</system-reminder> and more words here")), Some("own_tag"));
    assert_eq!(skip_reason(&v("<command-name>x</command-name> and more words here")), Some("own_tag"));
    assert_eq!(skip_reason(&v("see <b>this</b> tag and some more words")), None);
    assert_eq!(skip_reason(&v("results: <task-notification> came in with more words")), Some("own_tag"));
    assert_eq!(skip_reason(&json!({"prompt": "fix the failing test in parsers.rs", "agent_id": "a1", "cwd": "/w"})), Some("subagent"));
    assert_eq!(skip_reason(&json!({"prompt": "fix the failing test in parsers.rs"})), Some("no_cwd"));
    assert_eq!(skip_reason(&json!("x")), Some("not_json"));
}

#[test]
fn query_text_drops_code_and_symbol_lines() {
    assert_eq!(query_text("fix  the\n```rust\nfn x() {}\n```\nparser   bug\n{}[]();;\n12345 678"), "fix the parser bug");
    assert_eq!(query_text("a/b/c.rs:12 crashes on start"), "a/b/c.rs:12 crashes on start");
}

/// A measure on the real model, not a check: the hook's query wait while indexing runs in the Darwin background
/// band, as the daemon runs it. `cargo test --release --bin memopool query_wait -- --ignored --nocapture`.
#[test]
#[ignore]
fn query_wait_under_background_indexing() {
    let Some(folder) = embed::files::model_folder(embed::MODEL) else { return };
    let e = Arc::new(embed::Embedder::load(&folder, &[]).unwrap());
    for (cap, bg) in [(0usize, false), (0, true), (embed::MAX_TOKENS, false), (embed::MAX_TOKENS, true)] {
        e.set_bulk_call_tokens(cap);
        let stop = Arc::new(AtomicBool::new(false));
        let (bulk, s) = (e.clone(), stop.clone());
        let worker = std::thread::spawn(move || {
            if bg {
                // SAFETY: changes only the priority of the calling thread
                unsafe { libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, libc::PRIO_DARWIN_BG) };
            }
            let texts: Vec<String> = (0..8).map(|i| format!("{i} {}", "fn index_code_chunk(text: &str) -> Vec<f32> { body } ".repeat(60))).collect();
            let mut calls = 0;
            while !s.load(Ordering::SeqCst) {
                bulk.embed_model_texts(&texts).unwrap();
                calls += 1;
            }
            calls
        });
        std::thread::sleep(Duration::from_millis(300));
        let mut waits = Vec::new();
        let mut busy = 0;
        for i in 0..40 {
            let t = Instant::now();
            match e.embed_query_capped(&format!("query number {i} about the hook and memory files"), HOOK_QUERY_TOKENS, Duration::from_millis(LOCK_WAIT_MS)).unwrap() {
                Some(_) => waits.push(t.elapsed().as_secs_f64() * 1000.0),
                None => busy += 1,
            }
            std::thread::sleep(Duration::from_millis(53));
        }
        stop.store(true, Ordering::SeqCst);
        let calls = worker.join().unwrap();
        waits.sort_by(f64::total_cmp);
        let q = |p: f64| waits.get(((p * waits.len() as f64).ceil() as usize).saturating_sub(1)).copied().unwrap_or(0.0);
        eprintln!("cap {cap} background {bg}: busy {busy}/40, query ms p50 {:.1} p95 {:.1} max {:.1}, bulk slices {calls}",
                  q(0.5), q(0.95), q(1.0));
    }
}

#[test]
fn a_long_description_is_cut_to_the_card_size() {
    let mem = memory::Mem {
        id: "claude:memory/-x/m".into(), name: "m".into(), description: "word ".repeat(100), path: "/h/.claude/projects/-x/memory/m.md".into(),
        modified: Some("2026-12-01T00:00:00Z".into()), family: Some("github.com/me/other".into()), ..Default::default()
    };
    let h = MemHit { mem, sem: 0.9, gate: 0.9, order: 0.9, same_family: false, stale: true };
    let c = card(&h, Some("github.com/me/app"), Path::new("/h"));
    assert!(c.chars().count() <= CARD_CHARS, "{}", c.chars().count());
    assert!(c.starts_with("- m (2026-12-01 · other): word word"), "{c}");
    assert!(c.ends_with("… (status may be stale) ~/.claude/projects/-x/memory/m.md"), "{c}");
}
