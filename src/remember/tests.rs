use std::sync::Arc;

use index::{Config, Embed};

use super::*;

/// Words hashed into a vector, so that texts that share words are near; `floor` is its duplicate floor.
struct Words {
    floor: Option<f32>,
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
    fn memory_dup_floor(&self) -> Option<f32> {
        self.floor
    }
}

struct Fixture {
    dir: PathBuf,
    home: PathBuf,
    db: Db,
    ix: Index,
    /// A checkout with a remote, where the agent works.
    app: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Fixture {
    fn new(name: &str, floor: Option<f32>) -> Fixture {
        // /tmp, so that a project folder's name decodes back to its path (no `_` in it)
        let dir = PathBuf::from("/tmp").canonicalize().unwrap().join(format!("pondwiki-remember-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let app = home.join("work/app");
        std::fs::create_dir_all(app.join(".git")).unwrap();
        std::fs::write(app.join(".git/config"), "[remote \"origin\"]\n\turl = git@github.com:me/app.git\n").unwrap();
        std::fs::write(app.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(home.join(".claude/projects")).unwrap();
        let db = memstore::open(&dir.join("store.db")).unwrap();
        let cfg = Config::new(serde_json::json!({"skip_temp_sessions": false}), home.clone());
        let ix = Index::memory(Arc::new(Words { floor }), cfg).unwrap();
        Fixture { dir, home, db, ix, app }
    }

    fn w(&self) -> Where<'_> {
        Where { db: &self.db, ix: &self.ix, data: self.dir.join("data") }
    }

    fn folder(&self) -> String {
        family::encode(&self.app.to_string_lossy())
    }

    fn mem_dir(&self) -> PathBuf {
        self.home.join(".claude/projects").join(self.folder()).join("memory")
    }

    fn ask(&self, name: &str, desc: &str, body: &str) -> Ask {
        Ask { name: name.into(), description: desc.into(), mtype: "feedback".into(), body: body.into(),
              project: Some(self.app.to_string_lossy().into_owned()), ..Default::default() }
    }

    fn ops(&self, id: &str) -> Vec<String> {
        self.db.read(|c| c.prepare("SELECT op FROM memory_versions WHERE memory_id = ? ORDER BY at, id")?
            .query_map([id], |r| r.get(0))?.collect()).unwrap()
    }

    fn index_md(&self) -> String {
        std::fs::read_to_string(self.mem_dir().join("MEMORY.md")).unwrap_or_default()
    }
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

fn sha_of(p: &Path) -> String {
    memory::sha256_hex(&std::fs::read(p).unwrap())
}

// ---------------------------------------------------------------------------------------------------------------
// test 4: MEMORY.md

const INDEX: &str = "# Memory\n\n## Rules\n- [No hive](no-hive.md) — no hive_metastore\n* [Tabs](tabs.md) — tabs in Go\n\n## Facts\n- [Owner](owner.md) — Ted owns it\n";

#[test]
fn a_new_line_goes_to_the_end_and_nothing_else_changes() {
    let (out, w) = pointer_upsert(Some(INDEX), "retry-policy", "retry-policy", "Retry webhooks 3 times", None);
    assert!(w.is_empty());
    assert_eq!(out.unwrap(), format!("{INDEX}- [retry policy](retry-policy.md) — Retry webhooks 3 times\n"));
}

#[test]
fn a_new_line_goes_after_the_last_line_of_its_section() {
    let (out, w) = pointer_upsert(Some(INDEX), "go-vet", "go_vet", "Run go vet", Some("Rules"));
    assert!(w.is_empty());
    assert_eq!(out.unwrap(), INDEX.replace("— tabs in Go\n", "— tabs in Go\n- [go vet](go-vet.md) — Run go vet\n"));
    let (out, _) = pointer_upsert(Some(INDEX), "x", "x", "y", Some("## Facts"));
    assert!(out.unwrap().ends_with("— Ted owns it\n- [x](x.md) — y\n"));
    let (out, w) = pointer_upsert(Some(INDEX), "x", "x", "y", Some("Nowhere"));
    assert!(out.unwrap().ends_with("— Ted owns it\n- [x](x.md) — y\n"));
    assert!(w[0].contains("no header"), "{w:?}");
}

#[test]
fn an_existing_line_is_rewritten_in_place_and_keeps_its_title() {
    let (out, w) = pointer_upsert(Some(INDEX), "tabs", "a new title", "Tabs in Go and Rust", None);
    assert!(w.is_empty());
    assert_eq!(out.unwrap(), INDEX.replace("* [Tabs](tabs.md) — tabs in Go", "* [Tabs](tabs.md) — Tabs in Go and Rust"));
    // the same description again changes nothing
    assert_eq!(pointer_upsert(Some(INDEX), "tabs", "Tabs", "tabs in Go", None).0, None);
}

#[test]
fn two_lines_for_one_file_change_nothing() {
    let twice = format!("{INDEX}- [Tabs again](tabs.md) — dup\n");
    let (out, w) = pointer_upsert(Some(&twice), "tabs", "Tabs", "new", None);
    assert_eq!(out, None);
    assert!(w[0].contains("2 lines"), "{w:?}");
    let (out, w) = pointer_remove(&twice, "tabs");
    assert_eq!(out, None);
    assert!(w[0].contains("none was removed"));
}

#[test]
fn a_missing_index_is_made_and_odd_endings_are_kept() {
    assert_eq!(pointer_upsert(None, "a", "a", "b", None).0.unwrap(), "- [a](a.md) — b\n");
    // no final newline: one is added before the new line
    assert_eq!(pointer_upsert(Some("# M\n- [x](x.md) — y"), "a", "a", "b", None).0.unwrap(), "# M\n- [x](x.md) — y\n- [a](a.md) — b\n");
    // CRLF stays CRLF, in a rewrite and in a new line
    let crlf = INDEX.replace('\n', "\r\n");
    assert_eq!(pointer_upsert(Some(&crlf), "tabs", "Tabs", "spaces", None).0.unwrap(),
               crlf.replace("— tabs in Go", "— spaces"));
    assert_eq!(pointer_upsert(Some(&crlf), "a", "a", "b", Some("Rules")).0.unwrap(),
               crlf.replace("— tabs in Go\r\n", "— tabs in Go\r\n- [a](a.md) — b\r\n"));
}

#[test]
fn forget_removes_exactly_its_line() {
    let (out, w) = pointer_remove(INDEX, "no-hive");
    assert!(w.is_empty());
    assert_eq!(out.unwrap(), INDEX.replace("- [No hive](no-hive.md) — no hive_metastore\n", ""));
    // a stem that is a prefix of another is not its line
    assert_eq!(pointer_remove("- [a](tabs-old.md) — x\n", "tabs").0, None);
}

#[test]
fn titles_and_descriptions_are_sanitized_and_cut() {
    let line = pointer_line("bad](title]\nx", "s", "first\nsecond");
    assert_eq!(line, "- [badtitle x](s.md) — first second");
    let long = "w ".repeat(200);
    let line = pointer_line("t", "s", &long);
    assert_eq!(line.chars().count(), "- [t](s.md) — ".chars().count() + DESC_SHOWN);
    assert!(line.ends_with('…'));
    let many: String = (0..INDEX_LINES).map(|i| format!("- [n{i}](n{i}.md) — x\n")).collect();
    let (_, w) = pointer_upsert(Some(&many), "a", "a", "b", None);
    assert!(w.iter().any(|x| x.contains("lines")), "{w:?}");
}

#[test]
fn stems_are_kebab_case() {
    assert_eq!(stem_of("No Hive / No Medallion!").unwrap(), "no-hive-no-medallion");
    assert_eq!(stem_of("feedback_style").unwrap(), "feedback-style");
    assert_eq!(stem_of(&"a".repeat(80)).unwrap().len(), STEM_MAX);
    assert!(stem_of("!!!").is_err());
}

// ---------------------------------------------------------------------------------------------------------------
// test 5: remember, forget, restore

#[test]
fn remember_update_forget_restore() {
    let f = Fixture::new("flow", None);
    let w = f.w();
    let mut a = f.ask("Tabs over spaces", "Use tabs in Go files", "Use tabs.\n\n**Why:** gofmt does.");
    a.session = Some("claude:s-1".into());
    a.section = Some("Rules".into());
    let r = remember(&w, &a).unwrap();
    let id = format!("claude:memory/{}/tabs-over-spaces", f.folder());
    assert_eq!(r["id"], id.as_str());
    assert_eq!(r["op"], "create");
    assert_eq!(r["version"], 1);
    assert_eq!(r["indexed"], true);
    let warnings = r["warnings"].to_string();
    assert!(warnings.contains("duplicate check skipped") && warnings.contains("backed up"), "{warnings}");
    let path = f.mem_dir().join("tabs-over-spaces.md");
    let text = read(&path);
    let m = memfile::parse(&text);
    assert_eq!((m.name.as_deref(), m.description.as_deref(), m.mtype, m.origin.as_deref()),
               (Some("Tabs over spaces"), Some("Use tabs in Go files"), Some(Type::Feedback), Some("s-1")));
    assert!(text.starts_with("---\nname: Tabs over spaces\ndescription: \"Use tabs in Go files\"\nmetadata:\n  node_type: memory\n  type: feedback\n  originSessionId: s-1\n  modified: "));
    assert_eq!(r["sha"], sha_of(&path).as_str());
    assert_eq!(f.index_md(), "- [Tabs over spaces](tabs-over-spaces.md) — Use tabs in Go files\n");
    assert!(f.ix.mem_cache_built().unwrap().get(&id).is_some());
    assert!(existing_backup(&w.data).is_some());
    let (role, source, branch): (String, String, Option<String>) = f.db.read(|c| c.query_row(
        "SELECT role, source, branch FROM memory_evidence WHERE memory_id = ? AND session_id = 's-1'", [&id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))).unwrap();
    assert_eq!((role.as_str(), source.as_str(), branch.as_deref()), ("origin", "remember", Some("main")));

    // the same name again is refused
    assert!(remember(&w, &a).unwrap_err().starts_with(&format!("exists: {id}")));

    // an update with the sha that was read
    let mut u = f.ask("Tabs over spaces", "Use tabs in Go and Rust files", "Tabs.\n\n**Why:** gofmt; rustfmt hard_tabs.");
    u.id = Some(id.clone());
    u.expect_sha = Some(r["sha"].as_str().unwrap().to_string());
    let r2 = remember(&w, &u).unwrap();
    assert_eq!((r2["op"].as_str(), r2["version"].as_i64()), (Some("update"), Some(2)));
    let m = memfile::parse(&read(&path));
    assert_eq!((m.description.as_deref(), m.origin.as_deref()), (Some("Use tabs in Go and Rust files"), Some("s-1")));
    assert_eq!(f.index_md(), "- [Tabs over spaces](tabs-over-spaces.md) — Use tabs in Go and Rust files\n");

    // a stale sha is a conflict, and nothing is written
    let before = read(&path);
    let err = remember(&w, &u).unwrap_err();
    assert!(err.starts_with("conflict") && err.contains(&sha_of(&path)), "{err}");
    assert_eq!(read(&path), before);

    // an edit by hand is stored before the update that follows it
    std::fs::write(&path, before.replace("rustfmt hard_tabs", "rustfmt hard_tabs = true")).unwrap();
    let mut u2 = u.clone();
    u2.expect_sha = None;
    u2.body = "Tabs everywhere.\n\n**Why:** formatters.".into();
    remember(&w, &u2).unwrap();
    assert_eq!(f.ops(&id), vec!["create", "update", "outside_edit", "update"]);
    let kept: String = f.db.read(|c| c.query_row(
        "SELECT text FROM memory_versions WHERE memory_id = ? AND op = 'outside_edit'", [&id], |r| r.get(0))).unwrap();
    assert!(kept.contains("hard_tabs = true"));

    // forget: to the trash with the same bytes, out of MEMORY.md and the index
    let last = std::fs::read(&path).unwrap();
    let r3 = forget(&w, &id, "wrong: the team uses spaces", None, None, "", "").unwrap();
    let trashed = PathBuf::from(r3["trashed_to"].as_str().unwrap());
    assert!(trashed.starts_with(w.data.join("memory/trash").join(f.folder())));
    assert_eq!(std::fs::read(&trashed).unwrap(), last);
    assert!(!path.exists());
    assert_eq!(f.index_md(), "");
    assert!(f.ix.mem_cache_built().unwrap().get(&id).is_none());
    let n: i64 = f.ix.db.read(|c| c.query_row("SELECT COUNT(*) FROM chunks WHERE session_id = ?", [&id], |r| r.get(0))).unwrap();
    assert_eq!(n, 0);
    let gone: Option<i64> = f.db.read(|c| c.query_row("SELECT gone_at FROM memory_files WHERE id = ?", [&id], |r| r.get(0))).unwrap();
    assert!(gone.is_some());
    assert!(remember(&w, &u2).unwrap_err().contains("forgotten"), "a forgotten id is not updated");
    assert!(forget(&w, &id, "again", None, None, "", "").unwrap_err().contains("restore"));
    // the watch's delete event that follows stores nothing more
    assert_eq!(memstore::observe_in(&f.db, &f.ix, &path, memstore::Opts::default()), Ok(memstore::Seen::Unknown));

    // restore: the same id, the last text, its line back
    let r4 = restore(&w, &id, None).unwrap();
    assert_eq!(r4["id"], id.as_str());
    assert_eq!(std::fs::read(&path).unwrap(), last);
    assert_eq!(f.index_md(), "- [Tabs over spaces](tabs-over-spaces.md) — Use tabs in Go and Rust files\n");
    assert!(f.ix.mem_cache_built().unwrap().get(&id).is_some());
    assert_eq!(f.ops(&id).last().map(String::as_str), Some("restore"));
    assert!(restore(&w, &id, None).unwrap_err().contains("exists"));
    // an older version comes back by number once the file is gone again
    forget(&w, &id, "try the first version", None, None, "", "").unwrap();
    restore(&w, &id, Some(1)).unwrap();
    assert_eq!(memfile::parse(&read(&path)).description.as_deref(), Some("Use tabs in Go files"));
}

#[test]
fn bad_arguments_write_nothing() {
    let f = Fixture::new("bad", None);
    let w = f.w();
    let ok = f.ask("x", "a fact", "body");
    for (field, bad) in [("name", ""), ("description", "two\nlines"), ("type", "opinion"), ("body", " ")] {
        let mut a = ok.clone();
        match field {
            "name" => a.name = bad.into(),
            "description" => a.description = bad.into(),
            "type" => a.mtype = bad.into(),
            _ => a.body = bad.into(),
        }
        assert!(remember(&w, &a).is_err(), "{field}");
    }
    let mut a = ok.clone();
    a.body = "x".repeat(BODY_MAX + 1);
    assert!(remember(&w, &a).is_err());
    a = ok.clone();
    a.project = Some(f.home.join("no/such/repo").to_string_lossy().into_owned());
    assert!(remember(&w, &a).unwrap_err().contains("does not exist"));
    assert!(!f.mem_dir().exists());
    assert!(existing_backup(&w.data).is_none(), "no backup before a write");
    // warnings only: a relative date, no Why line, a long description
    let mut a = ok.clone();
    a.body = "We decided this today.".into();
    a.description = "d".repeat(170);
    let r = remember(&w, &a).unwrap();
    let ws = r["warnings"].to_string();
    assert!(ws.contains("relative date") && ws.contains("Why") && ws.contains("cut at"), "{ws}");
}

#[test]
fn user_memories_and_global_scope_go_home() {
    let f = Fixture::new("global", None);
    let w = f.w();
    let mut a = f.ask("prefers short answers", "The user prefers short answers", "Short.");
    a.mtype = "user".into();
    let r = remember(&w, &a).unwrap();
    assert_eq!(r["folder"], family::encode(&f.home.to_string_lossy()).as_str());
    let mut b = f.ask("no hive", "No hive_metastore in new code", "Why: Unity Catalog.");
    b.scope = Some("global".into());
    assert_eq!(remember(&w, &b).unwrap()["folder"], r["folder"]);
}

#[test]
fn a_session_in_home_that_works_in_one_repo_saves_there() {
    let f = Fixture::new("work", None);
    let w = f.w();
    f.ix.db.tx(|t| {
        t.execute("INSERT INTO sessions (id, project, path, mtime) VALUES ('claude:s-9', ?1, '/x.jsonl', ?2)",
                  params![f.home.to_string_lossy(), store::now()])?;
        for p in ["src/a.rs", "src/b.rs"] {
            t.execute("INSERT INTO session_files (session_id, path, edited) VALUES ('claude:s-9', ?1, 1)",
                      [f.app.join(p).to_string_lossy()])?;
        }
        t.execute("INSERT INTO session_files (session_id, path, edited) VALUES ('claude:s-9', ?1, 0)",
                  [f.home.join("elsewhere/notes.md").to_string_lossy()])
    }).unwrap();
    let mut a = f.ask("retry policy", "Retry webhooks 3 times", "Why: the vendor's limit.");
    a.project = None;
    a.cwd = f.home.to_string_lossy().into_owned();
    a.session = Some("s-9".into());
    let r = remember(&w, &a).unwrap();
    assert_eq!(r["folder"], f.folder().as_str());
    assert!(r["warnings"].to_string().contains("(work in github.com/me/app)"));
    // without that work the home folder's own name is used
    a.session = None;
    a.name = "other".into();
    assert_eq!(remember(&w, &a).unwrap()["folder"], family::encode(&f.home.to_string_lossy()).as_str());
}

#[test]
fn a_similar_memory_is_refused_unless_forced() {
    let f = Fixture::new("dup", Some(0.5));
    let w = f.w();
    remember(&w, &f.ask("quokka rule", "zanzibar quokka rule for imports", "Why: the zanzibar quokka.")).unwrap();
    let again = f.ask("imports rule", "zanzibar quokka rule for imports", "Why: same.");
    let q = f.ix.embed_query("imports rule: zanzibar quokka rule for imports");
    let near = f.ix.memory_near(&q, &|_| true);
    assert!(near[0].score >= 0.5, "{near:?}");
    let err = remember(&w, &again).unwrap_err();
    assert!(err.starts_with("A similar memory exists: claude:memory/") && err.contains("/quokka-rule"), "{err}");
    let mut forced = again.clone();
    forced.force_new = true;
    let r = remember(&w, &forced).unwrap();
    assert_eq!(r["similar"][0]["id"].as_str().map(|s| s.ends_with("/quokka-rule")), Some(true));
    // a different fact passes
    remember(&w, &f.ask("tabs", "tabs in go files", "Why: gofmt.")).unwrap();
}

#[test]
fn sixteen_writers_in_one_folder() {
    let f = Fixture::new("threads", None);
    let w = f.w();
    let first = remember(&w, &f.ask("shared", "version 0", "Why: v0.")).unwrap();
    let shared = first["id"].as_str().unwrap().to_string();
    let results: Vec<Result<Value, String>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..16).map(|i| {
            let (w, f, shared) = (&w, &f, &shared);
            s.spawn(move || if i % 2 == 0 {
                remember(w, &f.ask(&format!("stem {i}"), &format!("fact {i}"), "Why: x."))
            } else {
                let mut a = f.ask("shared", &format!("version {i}"), "Why: v.");
                a.id = Some(shared.clone());
                remember(w, &a)
            })
        }).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for r in &results {
        assert!(r.is_ok(), "{r:?}");
    }
    let index = f.index_md();
    let mut stems: Vec<String> = (0..16).step_by(2).map(|i| format!("stem-{i}")).collect();
    stems.push("shared".into());
    for s in &stems {
        assert_eq!(index.lines().filter(|l| l.contains(&format!("]({s}.md)"))).count(), 1, "{s}: {index}");
        let text = read(&f.mem_dir().join(format!("{s}.md")));
        assert!(memfile::parse(&text).description.is_some());
    }
    assert_eq!(index.lines().count(), stems.len());
    let n: i64 = f.db.read(|c| c.query_row("SELECT COUNT(*) FROM memory_versions", [], |r| r.get(0))).unwrap();
    assert_eq!(n, 17, "one version per write");
    assert_eq!(f.ops(&shared).len(), 9);
    let left: Vec<String> = std::fs::read_dir(f.mem_dir()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp")).collect();
    assert!(left.is_empty(), "{left:?}");
}

// ---------------------------------------------------------------------------------------------------------------
// test 6: crash points

#[test]
fn a_crash_leaves_old_or_new_bytes_and_the_store_catches_up() {
    for point in ["after_tmp", "after_rename", "after_commit"] {
        let f = Fixture::new(&format!("crash-{point}"), None);
        let w = f.w();
        let first = remember(&w, &f.ask("m", "old fact", "Why: old.")).unwrap();
        let id = first["id"].as_str().unwrap().to_string();
        let path = f.mem_dir().join("m.md");
        let old = read(&path);
        let mut a = f.ask("m", "new fact", "Why: new.");
        a.id = Some(id.clone());
        FAULT.with(|x| x.set(Some(point)));
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| remember(&w, &a)));
        FAULT.with(|x| x.set(None));
        assert!(crashed.is_err(), "{point}: no panic");
        let now = read(&path);
        let desc = memfile::parse(&now).description;
        assert!(now == old || desc.as_deref() == Some("new fact"), "{point}: partial file");
        // the restart's pass
        let r = memstore::import_in(&f.db, &f.ix);
        assert_eq!(r.errors, 0);
        let newest: String = f.db.read(|c| c.query_row(
            "SELECT sha FROM memory_versions WHERE memory_id = ? ORDER BY at DESC, id DESC LIMIT 1", [&id], |r| r.get(0))).unwrap();
        assert_eq!(newest, sha_of(&path), "{point}: the store holds the bytes on disk");
        let want: &[&str] = match point {
            "after_tmp" => &["create"],
            "after_rename" => &["create", "outside_edit"],
            _ => &["create", "update"],
        };
        assert_eq!(f.ops(&id), want, "{point}");
        // a temp file older than ORPHAN_AGE goes; here every one is
        clean_tmp(&f.mem_dir(), Duration::ZERO);
        let left = std::fs::read_dir(f.mem_dir()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).count();
        assert_eq!(left, 0, "{point}");
        // the lock that the panic poisoned is taken by the next writer
        let mut b = f.ask("m", "newest fact", "Why: newest.");
        b.id = Some(id.clone());
        remember(&w, &b).unwrap();
    }
}

// ---------------------------------------------------------------------------------------------------------------
// backup

/// (name, bytes) of every file entry of a tar, reading ustar prefixes and GNU long names.
fn untar(b: &[u8]) -> Vec<(String, Vec<u8>)> {
    let field = |h: &[u8]| String::from_utf8_lossy(&h[..h.iter().position(|&c| c == 0).unwrap_or(h.len())]).into_owned();
    let mut out = Vec::new();
    let (mut i, mut long) = (0, None::<String>);
    while i + 512 <= b.len() {
        let h = &b[i..i + 512];
        if h.iter().all(|&c| c == 0) {
            break;
        }
        let sum: u64 = h.iter().enumerate().map(|(j, &c)| if (148..156).contains(&j) { 32 } else { c as u64 }).sum();
        assert_eq!(u64::from_str_radix(field(&h[148..155]).trim(), 8).unwrap(), sum, "checksum");
        let size = u64::from_str_radix(field(&h[124..136]).trim(), 8).unwrap() as usize;
        let data = b[i + 512..i + 512 + size].to_vec();
        i += 512 + size.div_ceil(512) * 512;
        match h[156] {
            b'L' => long = Some(field(&data)),
            _ => {
                let prefix = field(&h[345..500]);
                let name = long.take().unwrap_or_else(|| if prefix.is_empty() { field(&h[..100]) } else { format!("{prefix}/{}", field(&h[..100])) });
                out.push((name, data));
            }
        }
    }
    out
}

#[test]
fn the_backup_holds_every_memory_file_once() {
    let f = Fixture::new("backup", None);
    let projects = f.home.join(".claude/projects");
    let long_folder = format!("-{}", "deep-folder".repeat(12));
    let long_stem = "s".repeat(140);
    let files = [("-a/memory/x.md", "x"), ("-a/memory/MEMORY.md", "- [x](x.md) — x\n"),
                 (&*format!("{long_folder}/memory/y.md"), "y"), (&*format!("-b/memory/{long_stem}.md"), "z")];
    for (p, t) in files {
        std::fs::create_dir_all(projects.join(p).parent().unwrap()).unwrap();
        std::fs::write(projects.join(p), t).unwrap();
    }
    std::fs::write(projects.join("-a/transcript.jsonl"), "{}").unwrap();
    let data = f.dir.join("data");
    let tar = ensure_backup(&data, &f.home).unwrap().unwrap();
    assert!(ensure_backup(&data, &f.home).unwrap().is_none(), "made once");
    let mut got = untar(&std::fs::read(&tar).unwrap());
    got.sort();
    let mut want: Vec<(String, Vec<u8>)> = files.iter().map(|(p, t)| (p.to_string(), t.as_bytes().to_vec())).collect();
    want.sort();
    assert_eq!(got, want);
}

#[test]
fn a_line_that_links_to_a_stem_later_on_is_not_its_line() {
    let index = "- [X](x.md) — see also [Y](y.md) for details\n";
    assert_eq!(pointer_remove(index, "y"), (None, Vec::new()), "X's line stays");
    let (out, w) = pointer_upsert(Some(index), "y", "Y", "the y fact", None);
    assert!(w.is_empty());
    assert_eq!(out.unwrap(), format!("{index}- [Y](y.md) — the y fact\n"), "Y gets its own line; X's line is unchanged");
    // with a line of its own as well, Y's line is the one hit
    let both = format!("{index}- [Y](y.md) — y\n");
    assert_eq!(pointer_remove(&both, "y").0.unwrap(), index);
    assert_eq!(pointer_remove(&both, "x").0.unwrap(), "- [Y](y.md) — y\n");
}

/// MEMORY.md of the fixture's folder with a hand-written line under `## Rules`, and the memory it points to.
fn hand_written(f: &Fixture) -> (String, String) {
    let w = f.w();
    let a = f.ask("no hive no medallion", "New code: no hive_metastore reads", "No hive.\n\n**Why:** Unity Catalog.");
    let id = remember(&w, &a).unwrap()["id"].as_str().unwrap().to_string();
    let index = "# Memory\n\n## Rules\n- [Hive ban](no-hive-no-medallion.md) — blocking in reviews; see 2026-11 incident\n- [Tabs](tabs.md) — tabs\n\n## Facts\n- [Owner](owner.md) — Ted\n";
    std::fs::write(f.mem_dir().join("MEMORY.md"), index).unwrap();
    (id, index.to_string())
}

#[test]
fn forget_then_restore_puts_the_users_line_back_in_its_place() {
    let f = Fixture::new("putback", None);
    let w = f.w();
    let (id, index) = hand_written(&f);
    forget(&w, &id, "testing the round trip", None, None, "", "").unwrap();
    assert!(!f.index_md().contains("Hive ban"));
    let kept: String = f.db.read(|c| c.query_row("SELECT index_line FROM memory_versions WHERE memory_id = ? AND op = 'forget'",
                                                 [&id], |r| r.get(0))).unwrap();
    let kept: Value = serde_json::from_str(&kept).unwrap();
    assert_eq!(kept["line"], "- [Hive ban](no-hive-no-medallion.md) — blocking in reviews; see 2026-11 incident");
    assert_eq!(kept["at"], 3);
    // a line added at the end meanwhile does not move it
    std::fs::write(f.mem_dir().join("MEMORY.md"), format!("{}- [New](new.md) — n\n", f.index_md())).unwrap();
    restore(&w, &id, None).unwrap();
    assert_eq!(f.index_md(), format!("{index}- [New](new.md) — n\n"), "same wording, same place");
    // when the line before it is gone, it goes before the line that was after it
    forget(&w, &id, "again", None, None, "", "").unwrap();
    std::fs::write(f.mem_dir().join("MEMORY.md"), f.index_md().replace("## Rules\n", "## Policies\n")).unwrap();
    restore(&w, &id, None).unwrap();
    assert!(f.index_md().contains("## Policies\n- [Hive ban](no-hive-no-medallion.md) — blocking in reviews; see 2026-11 incident\n- [Tabs]"),
            "{}", f.index_md());
}

#[test]
fn an_update_stores_the_line_it_rewrites() {
    let f = Fixture::new("rewrite", None);
    let w = f.w();
    let (id, _) = hand_written(&f);
    let mut u = f.ask("no hive no medallion", "No hive_metastore and no medallion names", "No hive.\n\n**Why:** UC.");
    u.id = Some(id.clone());
    remember(&w, &u).unwrap();
    assert!(f.index_md().contains("- [Hive ban](no-hive-no-medallion.md) — No hive_metastore and no medallion names\n"));
    let kept: String = f.db.read(|c| c.query_row(
        "SELECT index_line FROM memory_versions WHERE memory_id = ? AND op = 'update' ORDER BY id DESC LIMIT 1", [&id], |r| r.get(0))).unwrap();
    assert!(kept.contains("blocking in reviews; see 2026-11 incident"), "{kept}");
}

#[test]
fn a_memory_index_that_is_not_utf8_is_left_alone() {
    let f = Fixture::new("latin1", None);
    let w = f.w();
    std::fs::create_dir_all(f.mem_dir()).unwrap();
    let bytes = b"- [Caf\xe9](cafe.md) \xe2\x80\x94 pasted\n".to_vec();
    std::fs::write(f.mem_dir().join("MEMORY.md"), &bytes).unwrap();
    let r = remember(&w, &f.ask("tabs rule", "Use tabs", "Tabs.\n\n**Why:** gofmt.")).unwrap();
    assert!(r["warnings"].to_string().contains("not valid UTF-8"), "{}", r["warnings"]);
    assert_eq!(std::fs::read(f.mem_dir().join("MEMORY.md")).unwrap(), bytes);
    // a topic file that is not UTF-8 is not rewritten either
    let p = f.mem_dir().join("tabs-rule.md");
    let mut raw = std::fs::read(&p).unwrap();
    raw.extend_from_slice(b"caf\xe9\n");
    std::fs::write(&p, &raw).unwrap();
    let mut u = f.ask("tabs rule", "Use tabs always", "Tabs.\n\n**Why:** gofmt.");
    u.id = r["id"].as_str().map(String::from);
    assert!(remember(&w, &u).unwrap_err().contains("not valid UTF-8"));
    assert_eq!(std::fs::read(&p).unwrap(), raw);
}

#[test]
fn an_outside_write_between_read_and_rename_is_not_lost() {
    let f = Fixture::new("race", None);
    let w = f.w();
    let r = remember(&w, &f.ask("tabs rule", "Use tabs", "Tabs.\n\n**Why:** gofmt.")).unwrap();
    let id = r["id"].as_str().unwrap().to_string();
    let p = f.mem_dir().join("tabs-rule.md");
    // a topic file written by auto memory between pond.wiki's read and its rename: a conflict, nothing written
    let theirs = read(&p).replace("Tabs.", "Tabs, said auto memory.");
    let t2 = theirs.clone();
    BEFORE_CHECK.with(|b| *b.borrow_mut() = Some(Box::new(move |at: &Path| {
        if at.ends_with("tabs-rule.md") {
            std::fs::write(at, &t2).unwrap();
        }
    })));
    let mut u = f.ask("tabs rule", "Use tabs always", "Tabs.\n\n**Why:** gofmt.");
    u.id = Some(id.clone());
    let err = remember(&w, &u).unwrap_err();
    BEFORE_CHECK.with(|b| *b.borrow_mut() = None);
    assert!(err.starts_with("conflict") && err.contains("outside pond.wiki"), "{err}");
    assert_eq!(read(&p), theirs);
    // a MEMORY.md line appended by auto memory in that window: the edit starts over and keeps it
    let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let o2 = once.clone();
    BEFORE_CHECK.with(|b| *b.borrow_mut() = Some(Box::new(move |at: &Path| {
        if at.ends_with("MEMORY.md") && !o2.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let t = std::fs::read_to_string(at).unwrap();
            std::fs::write(at, format!("{t}- [Auto](auto.md) — written by auto memory\n")).unwrap();
        }
    })));
    remember(&w, &f.ask("spaces rule", "Use spaces in YAML", "Spaces.\n\n**Why:** YAML.")).unwrap();
    BEFORE_CHECK.with(|b| *b.borrow_mut() = None);
    assert!(once.load(std::sync::atomic::Ordering::SeqCst));
    let index = f.index_md();
    assert!(index.contains("- [Auto](auto.md) — written by auto memory\n") && index.contains("(spaces-rule.md)"), "{index}");
}

#[test]
fn a_symlinked_file_stays_a_link() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new("symlink", None);
    let w = f.w();
    let r = remember(&w, &f.ask("tabs rule", "Use tabs", "Tabs.\n\n**Why:** gofmt.")).unwrap();
    let id = r["id"].as_str().unwrap().to_string();
    // MEMORY.md and the topic file kept in a dotfiles repo, linked into the memory folder
    let repo = f.dir.join("dotfiles");
    std::fs::create_dir_all(&repo).unwrap();
    for name in ["MEMORY.md", "tabs-rule.md"] {
        let p = f.mem_dir().join(name);
        std::fs::rename(&p, repo.join(name)).unwrap();
        std::os::unix::fs::symlink(repo.join(name), &p).unwrap();
    }
    std::fs::set_permissions(repo.join("tabs-rule.md"), std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut u = f.ask("tabs rule", "Use tabs always", "Tabs.\n\n**Why:** gofmt.");
    u.id = Some(id.clone());
    remember(&w, &u).unwrap();
    for name in ["MEMORY.md", "tabs-rule.md"] {
        assert!(std::fs::symlink_metadata(f.mem_dir().join(name)).unwrap().file_type().is_symlink(), "{name} is still a link");
    }
    assert!(read(&repo.join("tabs-rule.md")).contains("Use tabs always"));
    assert!(read(&repo.join("MEMORY.md")).contains("— Use tabs always"));
    assert_eq!(std::fs::metadata(repo.join("tabs-rule.md")).unwrap().permissions().mode() & 0o777, 0o600, "the mode stays");
    // forget: the trash holds the bytes, the link goes, the repo's file stays
    let bytes = std::fs::read(repo.join("tabs-rule.md")).unwrap();
    let r = forget(&w, &id, "moving it", None, None, "", "").unwrap();
    let trashed = PathBuf::from(r["trashed_to"].as_str().unwrap());
    assert!(!std::fs::symlink_metadata(&trashed).unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read(&trashed).unwrap(), bytes);
    assert!(std::fs::symlink_metadata(f.mem_dir().join("tabs-rule.md")).is_err());
    assert_eq!(std::fs::read(repo.join("tabs-rule.md")).unwrap(), bytes);
    assert!(r["warnings"].to_string().contains("was a link"));
}

#[test]
fn restore_refuses_an_id_renamed_to_a_live_file() {
    let f = Fixture::new("alias", None);
    let w = f.w();
    let r = remember(&w, &f.ask("tabs rule", "Use tabs", "Tabs.\n\n**Why:** gofmt.")).unwrap();
    let old = r["id"].as_str().unwrap().to_string();
    // a rename outside pond.wiki, seen by the watch
    let (a, b) = (f.mem_dir().join("tabs-rule.md"), f.mem_dir().join("tabs.md"));
    std::fs::rename(&a, &b).unwrap();
    let opts = memstore::Opts::default();
    memstore::observe_in(&f.db, &f.ix, &a, opts).unwrap();
    memstore::observe_in(&f.db, &f.ix, &b, opts).unwrap();
    let new = format!("claude:memory/{}/tabs", f.folder());
    let err = restore(&w, &old, None).unwrap_err();
    assert!(err.contains("renamed") && err.contains(&new), "{err}");
    assert!(!a.exists());
    let alias: Option<String> = f.db.read(|c| c.query_row("SELECT alias_of FROM memory_files WHERE id = ?", [&old], |r| r.get(0))).unwrap();
    assert_eq!(alias.as_deref(), Some(new.as_str()), "the rename link stays");
}

#[test]
fn temp_files_of_both_names_are_ours() {
    assert!(is_our_tmp(".style.pondwiki-12-0.tmp"));
    assert!(is_our_tmp(".style.pensieve-12-0.tmp"));
    assert!(!is_our_tmp("style.pensieve-12-0.tmp"));
    assert!(!is_our_tmp(".style.other-12-0.tmp"));
}
