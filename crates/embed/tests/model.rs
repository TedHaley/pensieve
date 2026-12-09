//! Tests on the real model. They pass without running when the model is not in the Hugging Face cache.

use embed::{Embedder, Kind};

fn model() -> Option<Embedder> {
    let folder = embed::files::model_folder(embed::MODEL)?;
    embed::files::part_file(&folder, embed::Part::Text)?;
    Embedder::load(&folder, &[]).ok()
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

#[test]
fn the_embedder_can_be_shared_between_threads() {
    fn shared<T: Send + Sync>() {}
    shared::<Embedder>();
}

#[test]
fn a_text_gets_the_same_vector_alone_and_in_a_batch() {
    let Some(e) = model() else { return };
    let texts = ["a longer text about sorting a list of numbers in place, with a few more words", "short", "fn add(a: i32, b: i32) -> i32 { a + b }"];
    let all = e.embed_texts(&texts, Kind::Document(None)).unwrap();
    for (i, t) in texts.iter().enumerate() {
        let one = e.embed_texts(&[t], Kind::Document(None)).unwrap();
        assert!(dot(&one[0], &all[i]) > 0.9999, "text {i}");
    }
    assert_eq!(all[0].len(), e.dim());
    assert!((dot(&all[0], &all[0]) - 1.0).abs() < 1e-4);
}

#[test]
fn the_fast_path_gives_candles_vectors() {
    let Some(fast) = model() else { return };
    let long = "a long text that goes on ".repeat(60);
    let texts = ["fn add(a: i32, b: i32) -> i32 { a + b }", "short", long.as_str()];
    let a = fast.embed_texts(&texts, Kind::Document(None)).unwrap();
    let slow = fast.without_fast();
    let b = slow.embed_texts(&texts, Kind::Document(None)).unwrap();
    for i in 0..texts.len() {
        assert!(dot(&a[i], &b[i]) > 0.99999, "text {i}: {}", dot(&a[i], &b[i]));
    }
}

#[test]
fn a_query_is_nearer_the_text_that_answers_it() {
    let Some(e) = model() else { return };
    let q = e.embed_texts(&["how do I sort a list in place"], Kind::Query).unwrap();
    let d = e.embed_texts(&["Call list.sort() to sort a list in place.", "The weather is sunny and warm today."],
                          Kind::Document(None)).unwrap();
    assert!(dot(&q[0], &d[0]) > dot(&q[0], &d[1]));
}

#[test]
fn a_capped_query_is_the_query_cut_to_its_tokens() {
    let Some(e) = model() else { return };
    let wait = std::time::Duration::from_secs(5);
    let short = "should this table read hive_metastore";
    let plain = e.embed_texts(&[short], Kind::Query).unwrap();
    let capped = e.embed_query_capped(short, 128, wait).unwrap().unwrap();
    assert!(dot(&plain[0], &capped) > 0.9999, "{}", dot(&plain[0], &capped));
    let long = "the hook reads a long prompt about many things ".repeat(40);
    let ids = e.query_tokens(&long, 128).unwrap();
    assert_eq!(ids.len(), 128);
    assert_eq!(e.query_tokens(short, 128).unwrap().len(), e.query_tokens(short, 64).unwrap().len());
    assert!(e.query_tokens(&long, 64).unwrap().len() == 64);
    let v = e.embed_query_capped(&long, 128, wait).unwrap().unwrap();
    assert!((dot(&v, &v) - 1.0).abs() < 1e-4);
}

#[test]
fn a_capped_query_gives_up_when_the_lock_stays_busy_and_bulk_work_yields_to_it() {
    let Some(e) = model() else { return };
    let e = std::sync::Arc::new(e);
    let wait = std::time::Duration::from_millis(50);
    let t = std::time::Instant::now();
    let r = e.with_lock(|| e.embed_query_capped("a query that waits for the model", 128, wait).unwrap());
    assert!(r.is_none());
    assert!(t.elapsed() < wait + std::time::Duration::from_millis(15), "{:?}", t.elapsed());
    assert_eq!(e.queries_waiting(), 0);
    // indexing's worst case: slices of 8 texts, each cut at MAX_TOKENS
    let bulk = e.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s = stop.clone();
    let worker = std::thread::spawn(move || {
        let texts: Vec<String> = (0..8).map(|i| format!("{i} {}", "text that fills the whole window ".repeat(120))).collect();
        while !s.load(std::sync::atomic::Ordering::SeqCst) {
            bulk.embed_model_texts(&texts).unwrap();
        }
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    let mut waits = Vec::new();
    for i in 0..20 {
        let t = std::time::Instant::now();
        let got = e.embed_query_capped(&format!("query number {i} about the hook"), 128, std::time::Duration::from_secs(5)).unwrap();
        assert!(got.is_some());
        waits.push(t.elapsed().as_secs_f64() * 1000.0);
        std::thread::sleep(std::time::Duration::from_millis(37));
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    worker.join().unwrap();
    waits.sort_by(f64::total_cmp);
    eprintln!("capped query under bulk load, ms: p50 {:.1} max {:.1}", waits[waits.len() / 2], waits[waits.len() - 1]);
}

/// A measure, not a check: the time of one model call by batch size at 512 tokens, which bounds how long a query
/// waits for the batch in progress. `cargo test --release -p embed --test model -- --ignored --nocapture`.
#[test]
#[ignore]
fn batch_times_at_512_tokens() {
    let Some(e) = model() else { return };
    for (cap, reps) in [(0usize, 120usize), (512, 120), (0, 60), (512, 60), (0, 15), (512, 15)] {
        e.set_bulk_call_tokens(cap);
        for b in [1usize, 2, 4, 8] {
            let texts: Vec<String> = (0..b).map(|i| format!("{i} {}", "text that fills the whole window ".repeat(reps))).collect();
            e.embed_model_texts(&texts).unwrap();
            let t = std::time::Instant::now();
            for _ in 0..5 {
                e.embed_model_texts(&texts).unwrap();
            }
            let ms = t.elapsed().as_secs_f64() * 1000.0 / 5.0;
            eprintln!("cap {cap}, {reps} phrases, {b} texts: {ms:.1} ms, {:.1} ms per text", ms / b as f64);
        }
    }
    e.set_bulk_call_tokens(0);
    for cap in [64usize, 128] {
        let q = "the hook reads a long prompt about many things ".repeat(40);
        e.embed_query_capped(&q, cap, std::time::Duration::from_secs(5)).unwrap();
        let t = std::time::Instant::now();
        for _ in 0..10 {
            e.embed_query_capped(&q, cap, std::time::Duration::from_secs(5)).unwrap();
        }
        eprintln!("query at {cap} tokens: {:.1} ms", t.elapsed().as_secs_f64() * 100.0);
    }
}

#[test]
fn a_long_text_is_cut_at_512_tokens() {
    let Some(e) = model() else { return };
    let long = "word ".repeat(2000);
    let longer = format!("{long} and then a different ending that comes after the cut");
    let v = e.embed_texts(&[&long, &longer], Kind::Raw).unwrap();
    assert!(dot(&v[0], &v[1]) > 0.9999);
}
