use std::sync::Arc;

use index::sessions::Indexed;
use index::{Config, Embed};
use serde_json::json;
use store::rusqlite::params;

use super::*;
use crate::remember::{self, Ask, Where};

/// Words hashed into a vector, so that texts that share words are near.
struct Words {
    query_floor: Option<f32>,
}

impl Embed for Words {
    fn embed(&self, texts: &[&str], _query: bool) -> Vec<Vec<f32>> {
        texts.iter().map(|t| {
            let mut v = vec![0f32; 64];
            for w in t.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2) {
                v[(w.bytes().fold(5381u64, |h, b| h.wrapping_mul(33) ^ b as u64) % 64) as usize] += 1.0;
            }
            v
        }).collect()
    }
    fn dim(&self) -> usize {
        64
    }
    fn memory_query_floor(&self) -> Option<f32> {
        self.query_floor
    }
}

struct Fixture {
    dir: PathBuf,
    home: PathBuf,
    db: Db,
    ix: Index,
    /// A checkout with a remote, where the agents work.
    app: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Fixture {
    fn new(name: &str, query_floor: Option<f32>) -> Fixture {
        // /tmp, so that a project folder's name decodes back to its path (no `_` in it)
        let dir = PathBuf::from("/tmp").canonicalize().unwrap().join(format!("memopool-memtool-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let app = home.join("work/app");
        std::fs::create_dir_all(app.join(".git")).unwrap();
        std::fs::write(app.join(".git/config"), "[remote \"origin\"]\n\turl = git@github.com:me/app.git\n").unwrap();
        std::fs::write(app.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(home.join(".claude/projects")).unwrap();
        let db = memstore::open(&dir.join("store.db")).unwrap();
        let cfg = Config::new(json!({"skip_temp_sessions": false}), home.clone());
        let ix = Index::memory(Arc::new(Words { query_floor }), cfg).unwrap();
        Fixture { dir, home, db, ix, app }
    }

    fn w(&self) -> Where<'_> {
        Where { db: &self.db, ix: &self.ix, data: self.dir.join("data") }
    }

    fn cwd(&self) -> String {
        self.app.to_string_lossy().into_owned()
    }

    /// A live Claude session in the app whose transcript ends with `tail`.
    fn session(&self, id: &str, tail: &str) {
        let folder = self.home.join(".claude/projects").join(family::encode(&self.cwd()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(format!("{id}.jsonl"));
        std::fs::write(&path, format!("{{\"type\":\"user\",\"cwd\":\"{}\"}}\n{tail}\n", self.cwd())).unwrap();
        self.ix.db.tx(|t| t.execute("INSERT OR REPLACE INTO sessions (id, source, project, path, mtime) VALUES (?1, 'claude', ?2, ?3, ?4)",
                                    params![format!("claude:{id}"), self.cwd(), path.to_string_lossy(), store::now()])).unwrap();
    }

    /// A thought with one part per (session, first exchange, end, started, updated).
    fn thought(&self, id: &str, name: &str, parts: &[(&str, i64, i64, &str, &str)]) {
        let started = parts.iter().map(|p| p.3).min().unwrap_or("");
        let updated = parts.iter().map(|p| p.4).max().unwrap_or("");
        self.ix.db.tx(|t| {
            t.execute("INSERT INTO thoughts (id, name, auto_name, started, updated, n_sessions, n_exchanges) VALUES (?1, ?2, ?2, ?3, ?4, 1, 1)",
                      params![id, name, started, updated])?;
            for (sid, a, z, s, u) in parts {
                t.execute("INSERT INTO thought_parts (thought_id, session_id, a, z, started, updated) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                          params![id, format!("claude:{sid}"), a, z, s, u])?;
            }
            Ok(())
        }).unwrap();
    }

    fn caller(&self, conn: &'static str) -> Caller<'_> {
        Caller { cwd: self.app.to_str().unwrap(), conn, session: None }
    }

    fn remember(&self, name: &str, desc: &str, ty: &str, body: &str, project: Option<&Path>) -> String {
        let a = Ask { name: name.into(), description: desc.into(), mtype: ty.into(), body: body.into(),
                      project: project.map(|p| p.to_string_lossy().into_owned()), scope: project.is_none().then(|| "global".into()),
                      ..Default::default() };
        remember::remember(&self.w(), &a).unwrap()["id"].as_str().unwrap().to_string()
    }
}

fn args(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap()
}

fn iso(at: f64) -> String {
    chrono::DateTime::from_timestamp(at as i64, 0).unwrap().to_rfc3339()
}

#[test]
fn record_state_appends_and_the_newest_row_of_a_thought_wins() {
    let f = Fixture::new("state", None);
    let t0 = store::now() - 3600.0;
    f.thought("th_a", "Retry logic", &[("s-1", 0, 5, &iso(t0), &iso(t0 + 60.0))]);
    let c = Caller { session: Some("s-1"), ..f.caller("c1") };
    let r = record_state_in(&f.db, &f.ix, &args(json!({"next": "write the backoff test"})), &c).unwrap();
    assert_eq!((r["thought"].as_str(), r["session"].as_str(), r["status"].as_str()), (Some("th_a"), Some("s-1"), Some("active")));
    assert_eq!(r["found_by"], "argument");
    let r2 = record_state_in(&f.db, &f.ix, &args(json!({"waiting_on": "review from Dana"})), &c).unwrap();
    assert_eq!(r2["status"], "waiting");
    let n: i64 = f.db.read(|c| c.query_row("SELECT COUNT(*) FROM work_state", [], |r| r.get(0))).unwrap();
    assert_eq!(n, 2, "rows are appended, never changed");
    let (line, v) = thought_state(&f.db, &f.ix, "th_a").unwrap();
    assert!(line.starts_with("state (agent, ") && line.contains("): waiting — waiting on: review from Dana"), "{line}");
    assert_eq!(v["waiting_on"], "review from Dana");
    assert_eq!(v["older_than_evidence"], false);
    // the card shows it after its evidence
    let mut cards = json!({"thoughts": [{"id": "th_a", "pull_requests": []}, {"id": "th_none"}]});
    add_states(&f.db, &f.ix, &mut cards);
    assert_eq!(cards["thoughts"][0]["agent_state"]["text"], line.as_str());
    assert!(cards["thoughts"][1].get("agent_state").is_none());
    let keys: Vec<&String> = cards["thoughts"][0].as_object().unwrap().keys().collect();
    assert_eq!(keys.last().map(|k| k.as_str()), Some("agent_state"));
}

#[test]
fn a_state_is_flagged_when_newer_work_or_age_makes_it_old() {
    let f = Fixture::new("stale", None);
    let now = store::now();
    let st = State { at: (now - 20.0 * 86400.0) as i64, status: "blocked".into(), blocked: Some("CI is red".into()),
                     next: Some("fix the flaky test".into()), ..Default::default() };
    let line = state_text(&st, Some(now - 86400.0));
    assert!(line.contains("blocked — next: fix the flaky test — blocked: CI is red"), "{line}");
    assert!(line.contains("(older than later work on ") && line.ends_with("(may be stale)"), "{line}");
    let fresh = State { at: now as i64, ..st.clone() };
    let fresh_line = state_text(&fresh, Some(now - 60.0));
    assert!(!fresh_line.contains("older than") && !fresh_line.contains("may be stale"), "work before the row is not newer evidence");
    // in a thought: a prompt after the row flags it
    f.thought("th_b", "Flaky CI", &[("s-2", 0, 9, &iso(now - 7200.0), &iso(now - 60.0))]);
    memstore::add_state(&f.db, &State { at: (now - 3600.0) as i64, session: Some("s-2".into()), status: "active".into(),
                                        next: Some("rerun".into()), ..Default::default() }).unwrap();
    let (line, v) = thought_state(&f.db, &f.ix, "th_b").unwrap();
    assert!(line.contains("(older than later work on"), "{line}");
    assert_eq!(v["older_than_evidence"], true);
}

#[test]
fn a_session_row_belongs_to_the_thought_of_its_part_at_that_time() {
    let f = Fixture::new("parts", None);
    let now = store::now();
    // one session that worked on two thoughts: th_old first, then th_new
    f.thought("th_old", "Old work", &[("s-3", 0, 4, &iso(now - 7200.0), &iso(now - 5400.0))]);
    f.thought("th_new", "New work", &[("s-3", 4, 9, &iso(now - 5000.0), &iso(now - 4000.0))]);
    memstore::add_state(&f.db, &State { at: (now - 6000.0) as i64, session: Some("s-3".into()), status: "active".into(),
                                        next: Some("old next".into()), ..Default::default() }).unwrap();
    memstore::add_state(&f.db, &State { at: (now - 4500.0) as i64, session: Some("s-3".into()), status: "active".into(),
                                        next: Some("new next".into()), ..Default::default() }).unwrap();
    assert!(thought_state(&f.db, &f.ix, "th_old").unwrap().0.contains("old next"));
    assert!(thought_state(&f.db, &f.ix, "th_new").unwrap().0.contains("new next"));
}

#[test]
fn a_row_recorded_for_another_thought_is_not_this_thoughts_state() {
    let f = Fixture::new("other-thought", None);
    let now = store::now();
    f.thought("th_a", "Webhooks", &[("s-a", 0, 9, &iso(now - 7200.0), &iso(now - 3600.0))]);
    f.thought("th_b", "Login form", &[("s-b", 0, 9, &iso(now - 7200.0), &iso(now - 3600.0))]);
    memstore::add_state(&f.db, &State { at: (now - 3000.0) as i64, session: Some("s-a".into()), status: "active".into(),
                                        next: Some("retry queue".into()), ..Default::default() }).unwrap();
    // from a session of th_a, the agent marks th_b done
    let c = Caller { session: Some("s-a"), ..f.caller("c-a") };
    record_state_in(&f.db, &f.ix, &args(json!({"thought": "th_b", "status": "done"})), &c).unwrap();
    assert!(thought_state(&f.db, &f.ix, "th_a").unwrap().0.contains("active — next: retry queue"));
    assert!(thought_state(&f.db, &f.ix, "th_b").unwrap().0.contains(": done"));
}

#[test]
fn open_work_drops_a_thought_whose_newer_row_is_done_under_another_key() {
    let f = Fixture::new("open-keys", None);
    let now = store::now();
    // the first row came before the session had a thought; the done row names the thought it was grouped into
    memstore::add_state(&f.db, &State { at: (now - 3000.0) as i64, session: Some("s-k".into()), cwd: Some(f.cwd()),
                                        status: "active".into(), next: Some("open the PR".into()), ..Default::default() }).unwrap();
    f.thought("th_k", "Retry PR", &[("s-k", 0, 9, &iso(now - 4000.0), &iso(now - 100.0))]);
    memstore::add_state(&f.db, &State { at: (now - 200.0) as i64, session: Some("s-k".into()), thought: Some("th_k".into()),
                                        cwd: Some(f.cwd()), status: "done".into(), ..Default::default() }).unwrap();
    // a row under a thought id that a join removed counts for the thought its session is in now
    memstore::add_state(&f.db, &State { at: (now - 3000.0) as i64, session: Some("s-k".into()), thought: Some("th_joined".into()),
                                        cwd: Some(f.cwd()), status: "waiting".into(), blocked: Some("review".into()), ..Default::default() }).unwrap();
    let out = memory_in(&f.db, &f.ix, &args(json!({})), &f.caller("c-k")).unwrap();
    assert!(!out.contains("Open work here"), "{out}");
}

#[test]
fn open_work_is_flagged_when_newer_evidence_exists() {
    let f = Fixture::new("open-stale", None);
    let now = store::now();
    f.thought("th_s", "Review wait", &[("s-s", 0, 9, &iso(now - 7200.0), &iso(now - 60.0))]);
    memstore::add_state(&f.db, &State { at: (now - 3600.0) as i64, session: Some("s-s".into()), thought: Some("th_s".into()),
                                        cwd: Some(f.cwd()), status: "waiting".into(), blocked: Some("review".into()), ..Default::default() }).unwrap();
    let out = memory_in(&f.db, &f.ix, &args(json!({})), &f.caller("c-s")).unwrap();
    assert!(out.contains("- Review wait: state (agent, ") && out.contains("waiting on: review (older than later work on "), "{out}");
}

#[test]
fn record_state_refuses_what_it_cannot_store_or_place() {
    let f = Fixture::new("refuse", None);
    let c = f.caller("c1");
    let err = |a: Value| record_state_in(&f.db, &f.ix, &args(a), &c).unwrap_err();
    assert!(err(json!({"next": "x"})).contains("cannot tell which session or thought"));
    let s = Caller { session: Some("s-9"), ..c };
    let err_s = |a: Value| record_state_in(&f.db, &f.ix, &args(a), &s).unwrap_err();
    assert!(err_s(json!({"status": "blocked"})).contains("needs blocked"));
    assert!(err_s(json!({"status": "active"})).contains("give next"));
    assert!(err_s(json!({"blocked": "a", "waiting_on": "b"})).contains("not both"));
    assert!(err_s(json!({"next": "x".repeat(301)})).contains("at most 300"));
    assert!(err_s(json!({"status": "paused", "next": "x"})).contains("status is one of"));
    assert!(err_s(json!({"next": "x", "thought": "th_missing"})).contains("no thought th_missing"));
    // done needs nothing more, and a session that is in no thought yet is enough
    let r = record_state_in(&f.db, &f.ix, &args(json!({"status": "done"})), &s).unwrap();
    assert_eq!((r["session"].as_str(), r["thought"].as_str()), (Some("s-9"), None));
}

#[test]
fn two_connections_bind_to_their_own_sessions() {
    let f = Fixture::new("bind", None);
    let cwd = f.cwd();
    // two Claude sessions in the same folder: each tool call is in its own transcript's tail
    f.session("s-a", r#"{"input":{"next":"wire the retry queue"}}"#);
    f.session("s-b", r#"{"input":{"next":"fix the login form"}}"#);
    let call = |conn: &str, needle: &str| memstore::tool_caller(&f.db, &f.ix, None, conn, &cwd, needle);
    assert_eq!(call("conn-1", "wire the retry queue"), Some(("s-a".into(), memstore::Found::Transcript)));
    assert_eq!(call("conn-2", "fix the login form"), Some(("s-b".into(), memstore::Found::Transcript)));
    // a later call whose words neither transcript holds finds each connection's own session
    assert_eq!(call("conn-1", "something else"), Some(("s-a".into(), memstore::Found::Connection)));
    assert_eq!(call("conn-2", "something else"), Some(("s-b".into(), memstore::Found::Connection)));
    // words that both transcripts hold do not decide; the binding does
    f.session("s-a", r#"{"input":{"next":"shared words"}}"#);
    f.session("s-b", r#"{"input":{"next":"shared words"}}"#);
    assert_eq!(call("conn-2", "shared words"), Some(("s-b".into(), memstore::Found::Connection)));
    assert_eq!(call("conn-3", "shared words"), None, "an unbound connection with an ambiguous call gets no session");
    // after /clear, the same process (connection) runs a new session: its transcript rebinds the connection
    f.session("s-a2", r#"{"input":{"next":"after clear"}}"#);
    assert_eq!(call("conn-1", "after clear"), Some(("s-a2".into(), memstore::Found::Transcript)));
    assert_eq!(memstore::bound_session(&f.db, "conn-1").as_deref(), Some("s-a2"));
    assert_eq!(memstore::bound_session(&f.db, "conn-2").as_deref(), Some("s-b"));
    // a session the hook saw recently binds a new connection in its folder, when it is the only one
    let other = f.home.join("work/other");
    std::fs::create_dir_all(&other).unwrap();
    let o = other.to_string_lossy().into_owned();
    memstore::bind(&f.db, "s-hook", Some(&o), Some("/x/s-hook.jsonl"), None).unwrap();
    assert_eq!(memstore::tool_caller(&f.db, &f.ix, None, "conn-4", &o, "zzz"), Some(("s-hook".into(), memstore::Found::Recent)));
    // s-hook now belongs to conn-4, so it does not count for another connection
    memstore::bind(&f.db, "s-hook2", Some(&o), None, None).unwrap();
    assert_eq!(memstore::tool_caller(&f.db, &f.ix, None, "conn-5", &o, "zzz"), Some(("s-hook2".into(), memstore::Found::Recent)));
    let third = f.home.join("work/third");
    std::fs::create_dir_all(&third).unwrap();
    let t = third.to_string_lossy().into_owned();
    memstore::bind(&f.db, "s-h3", Some(&t), None, None).unwrap();
    memstore::bind(&f.db, "s-h4", Some(&t), None, None).unwrap();
    assert_eq!(memstore::tool_caller(&f.db, &f.ix, None, "conn-6", &t, "zzz"), None, "two recent sessions: ambiguous");
    // the argument wins and binds
    assert_eq!(memstore::tool_caller(&f.db, &f.ix, Some("claude:s-x"), "conn-5", &o, "zzz"), Some(("s-x".into(), memstore::Found::Argument)));
    assert_eq!(memstore::bound_session(&f.db, "conn-5").as_deref(), Some("s-x"));
    // no connection id: nothing to bind, and no guess
    assert_eq!(memstore::tool_caller(&f.db, &f.ix, None, "", &o, "zzz"), None);
}

#[test]
fn the_evidence_pass_stores_edits_and_reads_once() {
    let f = Fixture::new("evidence", None);
    let mem = |s: &str| f.home.join(format!(".claude/projects/-w/memory/{s}.md")).to_string_lossy().into_owned();
    let d = Indexed {
        id: "claude:s-7".into(), mcp: Vec::new(), at: "2026-12-08T10:00:00Z".into(), project: f.cwd(), branch: Some("main".into()),
        memory: vec![(mem("edited"), index::parsers::EDITED, false), (mem("gone"), index::parsers::DELETED, true),
                     (mem("read"), index::parsers::READ, false), (mem("read-twice"), index::parsers::READ, false)],
        memory_reads: vec![(mem("read-twice"), "2026-12-08T09:00:00Z".into()), (mem("read-twice"), "2026-12-08T09:30:00Z".into())],
    };
    assert_eq!(memstore::evidence_in(&f.db, &f.ix, &d).unwrap(), 5);
    assert_eq!(memstore::evidence_in(&f.db, &f.ix, &d).unwrap(), 0, "indexing the session again adds nothing");
    // a read with its transcript time gets that time, not the session's last time, and each read its own row
    let times: Vec<i64> = f.db.read(|c| c.prepare("SELECT at FROM memory_use WHERE memory_id = 'claude:memory/-w/read-twice' ORDER BY at")?
        .query_map([], |r| r.get(0))?.collect()).unwrap();
    let secs = |ts: &str| memory::secs_of(ts).unwrap() as i64;
    assert_eq!(times, vec![secs("2026-12-08T09:00:00Z"), secs("2026-12-08T09:30:00Z")]);
    // a later read in the same session, seen at the next index, adds its row
    let later = Indexed { memory_reads: [d.memory_reads.clone(), vec![(mem("read-twice"), "2026-12-08T11:00:00Z".into())]].concat(), ..d.clone() };
    assert_eq!(memstore::evidence_in(&f.db, &f.ix, &later).unwrap(), 1);
    let ev: Vec<(String, String, String)> = f.db.read(|c| c.prepare("SELECT memory_id, role, source FROM memory_evidence ORDER BY memory_id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()).unwrap();
    assert_eq!(ev, vec![("claude:memory/-w/edited".into(), "editor".into(), "transcript_tool".into()),
                        ("claude:memory/-w/gone".into(), "deleter".into(), "transcript_bash".into())]);
    let reads: i64 = f.db.read(|c| c.query_row("SELECT COUNT(*) FROM memory_use WHERE kind = 'file_read' AND session_id = 's-7' \
                                                AND memory_id = 'claude:memory/-w/read'", [], |r| r.get(0))).unwrap();
    assert_eq!(reads, 1);
    // a memory file's own session and other agents are not evidence
    assert_eq!(memstore::evidence_in(&f.db, &f.ix, &Indexed { id: "claude:memory/-w/x".into(), ..d }).unwrap(), 0);
}

#[test]
fn use_counts_decay_and_count_once_per_session_and_day() {
    let f = Fixture::new("uses", None);
    let now = 1_800_000_000.0;
    let add = |id: &str, kind: &str, at: f64, s: &str| {
        f.db.tx(|t| t.execute("INSERT INTO memory_use (memory_id, at, session_id, kind, source) VALUES (?1, ?2, ?3, ?4, 'mcp')",
                              params![id, at as i64, s, kind])).unwrap();
    };
    add("m1", "opened", now - 10.0, "s1");
    add("m1", "opened", now - 20.0, "s1");
    add("m1", "file_read", now - 30.0, "s1");
    add("m1", "opened", now - 40.0, "s2");
    add("m1", "updated", now - 30.0 * 86400.0, "s3");
    for i in 0..7 {
        add("m2", "shown", now - 100.0, &format!("h{i}"));
    }
    let u = memstore::use_counts_in(&f.db, now);
    // s1's three uses on one day count once; s2 once; s3's update weighs 0.5, halved by 30 days
    assert!((u["m1"].uses - 2.25).abs() < 0.01, "{:?}", u["m1"]);
    assert_eq!(u["m1"].shown, 0.0);
    assert!((u["m2"].shown - 7.0).abs() < 0.01 && u["m2"].uses == 0.0);
    assert!(memory::use_terms(u["m2"], Some(60.0)).1, "shown often, never used: ignored");
}

#[test]
fn memory_id_shows_the_file_with_its_record_and_logs_opened() {
    let f = Fixture::new("show", None);
    let base = f.remember("retry policy", "Retry webhooks 3 times", "project", "We retry 3 times (#1234).\n\nSee [[backoff_rule]].",
                          Some(&f.app));
    let linked = f.remember("backoff rule", "Back off exponentially", "feedback", "Why: vendor limits.", Some(&f.app));
    let c = Caller { session: Some("s-show"), ..f.caller("c-show") };
    let out = memory_in(&f.db, &f.ix, &args(json!({"id": base})), &c).unwrap();
    let text = std::fs::read_to_string(f.home.join(".claude/projects").join(family::encode(&f.cwd())).join("memory/retry-policy.md")).unwrap();
    assert!(out.contains(&format!("sha: {}", memory::sha256_hex(text.as_bytes()))), "{out}");
    assert!(out.contains(text.trim_end()), "the whole file");
    assert!(out.contains("type: project") && out.contains("- PRs: #1234"), "{out}");
    assert!(out.contains(&format!("[[backoff_rule]] → {linked}")), "a link resolves across _ and -: {out}");
    assert!(out.contains("v1 ") && out.contains(" create"), "{out}");
    let opened: Option<String> = f.db.read(|c| c.query_row("SELECT session_id FROM memory_use WHERE memory_id = ? AND kind = 'opened'",
                                                          [&base], |r| r.get(0))).unwrap();
    assert_eq!(opened.as_deref(), Some("s-show"));
    // a path and a search id name the same memory; recall of it gives the same view
    let path = format!("~/.claude/projects/{}/memory/retry-policy.md", family::encode(&f.cwd()));
    let by_path = memory_in(&f.db, &f.ix, &args(json!({"id": path})), &c).unwrap();
    assert!(by_path.contains(&format!("id: {base}")));
    let recalled = recall_in(&f.db, &f.ix, &format!("session:{base}"), &c).unwrap();
    assert!(recalled.contains(&format!("id: {base}")) && recalled.contains("--- file ---"));
    // a forgotten memory shows its forget record
    remember::forget(&f.w(), &linked, "merged into retry policy", None, None, "", "").unwrap();
    let gone = memory_in(&f.db, &f.ix, &args(json!({"id": linked})), &c).unwrap();
    assert!(gone.contains("forgotten ") && gone.contains("merged into retry policy"), "{gone}");
}

#[test]
fn memory_query_ranks_and_says_when_no_floor_is_measured() {
    let f = Fixture::new("query", None);
    f.remember("zanzibar quokka rule", "Zanzibar quokka rule for imports", "feedback", "Why: the zanzibar quokka.", Some(&f.app));
    f.remember("tabs rule", "Tabs in go files", "feedback", "Why: gofmt.", Some(&f.app));
    let c = f.caller("c-q");
    let out = memory_in(&f.db, &f.ix, &args(json!({"query": "zanzibar quokka", "limit": 1})), &c).unwrap();
    assert!(out.contains(NO_FLOOR), "{out}");
    let first = out.lines().find(|l| l.starts_with("claude:memory/")).unwrap();
    assert!(first.contains("/zanzibar-quokka-rule | feedback | "), "{first}");
    assert!(out.contains("Top: zanzibar quokka rule") && out.len() <= QUERY_CHARS + 4);
    assert!(memory_in(&f.db, &f.ix, &args(json!({"query": "x", "type": ["opinion"]})), &c).unwrap_err().contains("unknown memory type"));
    // with a measured floor, a weak match is left out
    let g = Fixture::new("query-floor", Some(0.99));
    g.remember("tabs rule", "Tabs in go files", "feedback", "Why: gofmt.", Some(&g.app));
    let out = memory_in(&g.db, &g.ix, &args(json!({"query": "zanzibar quokka"})), &g.caller("c")).unwrap();
    assert!(!out.contains(NO_FLOOR) && out.contains("None above the floor"), "{out}");
}

#[test]
fn memory_with_no_arguments_lists_the_repo_and_home_and_open_work() {
    let f = Fixture::new("list", None);
    let other = f.home.join("work/other");
    std::fs::create_dir_all(other.join(".git")).unwrap();
    std::fs::write(other.join(".git/config"), "[remote \"origin\"]\n\turl = git@github.com:me/other.git\n").unwrap();
    f.remember("app fact", "The app deploys on Fridays", "project", "Since 2026-11-01.", Some(&f.app));
    f.remember("short answers", "The user wants short answers", "user", "Why: asked 2026-12-01.", None);
    f.remember("other fact", "The other repo uses Bazel", "project", "Since 2026-10-01.", Some(&other));
    memstore::add_state(&f.db, &State { at: store::now() as i64, session: Some("s-l".into()), cwd: Some(f.cwd()), status: "waiting".into(),
                                        blocked: Some("design review".into()), ..Default::default() }).unwrap();
    memstore::add_state(&f.db, &State { at: store::now() as i64, session: Some("s-d".into()), cwd: Some(f.cwd()), status: "done".into(),
                                        ..Default::default() }).unwrap();
    let out = memory_in(&f.db, &f.ix, &args(json!({})), &f.caller("c-l")).unwrap();
    assert!(out.contains("- app-fact (project, ") && out.contains("- short-answers (user, "), "{out}");
    assert!(!out.contains("other-fact"), "another repo's memories are not listed: {out}");
    assert!(out.contains("Open work here") && out.contains("waiting on: design review") && !out.contains("s-d"), "{out}");
    let only = memory_in(&f.db, &f.ix, &args(json!({"scope": "project"})), &f.caller("c-l")).unwrap();
    assert!(only.contains("app-fact") && !only.contains("short-answers"), "{only}");
}
