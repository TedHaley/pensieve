//! The measured eval of the memory ranker (spec 13.2, evals A, B, D, E): a dump of every memory's raw scores for
//! each query of a labelled set, which a script then sweeps offline. Runs only by hand, on a copy of the data:
//!
//! PENSIEVE_DATA=<copy of ~/.pensieve> PENSIEVE_EVAL_IN=<queries.jsonl> PENSIEVE_EVAL_OUT=<scores.jsonl> \
//!   cargo test --release -- --ignored memeval::dump --nocapture
//!
//! Each input line: `{"qid", "kind": "hook"|"tool"|"dup", "cwd"?, "folder"?, "text"}`. A hook query is embedded as
//! the route embeds it (`hook::query_text`, HOOK_QUERY_TOKENS); a tool query and a dup text as `memory` and
//! `remember` embed them. Each output line holds the caller's family, the query's content words, and for every
//! live memory its raw cosine, scope term, type, family, stale flag, and the query words it holds with each word's
//! document frequency over the memories, so that the script can apply any floor, margin or RARE_MAX_DF.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::Path;
use std::time::Duration;

use index::memory;
use serde_json::{Value, json};

#[test]
#[ignore]
fn dump() {
    let (Ok(inp), Ok(out)) = (std::env::var("PENSIEVE_EVAL_IN"), std::env::var("PENSIEVE_EVAL_OUT")) else {
        panic!("set PENSIEVE_DATA, PENSIEVE_EVAL_IN and PENSIEVE_EVAL_OUT");
    };
    assert!(std::env::var_os("PENSIEVE_DATA").is_some(), "PENSIEVE_DATA must name a copy of the data");
    let e = crate::engine::Engine::open().expect("engine");
    e.gemma.model().expect("model");
    let ix = &e.ix;
    let home = store::home();
    ix.on_memory_use(crate::memstore::use_counts);
    ix.memory_rebuild();
    let cache = ix.mem_cache();
    // the document frequencies must match the cache build's, which reads the joined chunk text of each memory
    let rows: Vec<(String, String)> = ix.db.read(|c| {
        c.prepare("SELECT session_id, COALESCE(text, '') FROM chunks WHERE session_id LIKE 'claude:memory/%' ORDER BY session_id, idx, id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    }).expect("chunks");
    let mut texts: HashMap<String, String> = HashMap::new();
    for (sid, t) in rows {
        let s = texts.entry(sid).or_default();
        s.push_str(&t);
        s.push('\n');
    }
    let words: HashMap<&str, HashSet<String>> = cache.mems.iter()
        .map(|m| (m.id.as_str(), memory::content_words(texts.get(&m.id).map_or("", String::as_str)))).collect();
    let mut df: HashMap<&str, usize> = HashMap::new();
    for ws in words.values() {
        for w in ws {
            *df.entry(w.as_str()).or_default() += 1;
        }
    }
    // spec 13.2 B: the card-vector variant
    let card_texts: Vec<String> = cache.mems.iter().map(|m| format!("{}: {}", m.name, m.description)).collect();
    let card_refs: Vec<&str> = card_texts.iter().map(String::as_str).collect();
    let cards: Vec<Vec<f32>> = ix.embedder.embed(&card_refs, false).into_iter().map(|v| index::vectors::unit(&v)).collect();
    let mut w = std::io::BufWriter::new(std::fs::File::create(&out).expect("out"));
    let lines = std::io::BufReader::new(std::fs::File::open(&inp).expect("in")).lines();
    for line in lines {
        let line = line.expect("line");
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(&line).expect("json");
        let kind = v["kind"].as_str().unwrap_or("hook");
        let raw = v["text"].as_str().unwrap_or("");
        let (text, q) = match kind {
            "hook" => {
                let prompt: String = raw.chars().take(2000).collect();
                let t = crate::hook::query_text(&prompt);
                let q = e.gemma.embed_query_capped(&t, crate::hook::HOOK_QUERY_TOKENS, Duration::from_secs(60)).unwrap_or_default();
                (t, q)
            }
            _ => (raw.to_string(), ix.embed_query(raw)),
        };
        let fam = match kind {
            "dup" => v["folder"].as_str().and_then(|f| index::family::of_folder(&home.join(".claude/projects").join(f), &home)),
            _ => v["cwd"].as_str().filter(|c| !c.is_empty()).and_then(|c| crate::memtool::caller_family(Path::new(c), &home)),
        };
        let qw = memory::content_words(&text);
        let mut best: HashMap<usize, f32> = HashMap::new();
        if q.len() == cache.dim {
            for (i, &m) in cache.chunk_mem.iter().enumerate() {
                let s = index::vectors::dot(cache.vec(i), &q);
                let b = best.entry(m as usize).or_insert(f32::NEG_INFINITY);
                if s > *b {
                    *b = s;
                }
            }
        }
        let mems: Vec<Value> = cache.mems.iter().enumerate().filter_map(|(i, m)| {
            let sem = *best.get(&i)?;
            let shared: Vec<Value> = words.get(m.id.as_str()).map(|ws| {
                let mut s: Vec<&String> = ws.intersection(&qw).collect();
                s.sort();
                s.into_iter().map(|x| json!([x, df.get(x.as_str()).copied().unwrap_or(0)])).collect()
            }).unwrap_or_default();
            Some(json!({
                "id": m.id, "sem": sem, "card": cards.get(i).filter(|c| c.len() == q.len()).map(|c| index::vectors::dot(c, &q)), "scope": memory::scope_term(m, fam.as_deref()),
                "type": m.mtype.map(|t| t.as_str()), "family": m.family, "stale": m.stale_status,
                "modified": m.modified, "shared": shared, "use_score": m.use_score, "ignored": m.ignored,
            }))
        }).collect();
        let shipped: Vec<String> = if kind == "tool" {
            let qv: Vec<String> = qw.iter().cloned().collect();
            ix.memory_rank(&q, &qv, &memory::Ctx::new(memory::Mode::Tool, fam.as_deref(), 5)).hits.into_iter().map(|h| h.mem.id).collect()
        } else {
            Vec::new()
        };
        let row = json!({"qid": v["qid"], "kind": kind, "family": fam, "text": text, "n_mems": cache.mems.len(), "mems": mems,
                         "shipped": shipped});
        writeln!(w, "{row}").expect("write");
    }
}
