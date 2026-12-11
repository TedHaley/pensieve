//! Query stats for the menu bar: how many tool calls agents made in the last day, week and month, and an estimate of
//! the tokens and time that those calls saved against the grep path. The calls come from the `usage_calls` table of
//! store.db (see `usage`).
//!
//! The estimate is a model, not a measurement of each call. Each lookup that answered gets the credit of its tool's
//! model: the share of such lookups that stand in for a grep hunt (`HUNT_SHARE`) times what one hunt costs. Every
//! lookup's own output and time count as spent, whether it saved a hunt or not. The stats give saved and spent
//! apart, so that one large output does not hide the savings of a window. `read` gets no credit and no cost: the
//! grep path reads the same bodies, so the hunt costs below count search output only.
//!
//! The hunt costs come from the user's agent transcripts, measured 2026-12-08: 2,150 hunts (runs of grep, rg, find,
//! Grep and Glob calls between other actions). Output filters (`cargo … | grep`), polls (`until … grep -q`), writes,
//! scratchpad paths and greps of one named file are not hunts and are left out. The output of sed, cat and Read
//! inside a hunt is counted apart and is not in these costs.

use serde_json::{Value, json};

/// The cost of one grep hunt that a tool stands in for. `tokens`: the mean tokens of search output that it put into
/// the agent's context (output chars / 4), without the largest 1% of hunts. The stats add up tokens, so the mean
/// fits, and the tail is long (median 639, mean 1,606 for code). `secs`: the median seconds from its first call to
/// the next action. A mean of seconds would count the time that the user was away.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hunt {
    pub tokens: f64,
    pub secs: f64,
}

/// A hunt in code and files: 2,094 hunts.
pub const CODE_HUNT: Hunt = Hunt { tokens: 1421.0, secs: 14.1 };
/// A hunt in past sessions and memory files (a grep of `~/.claude/projects` or a memory folder): 56 hunts.
pub const SESSION_HUNT: Hunt = Hunt { tokens: 2819.0, secs: 21.7 };
/// The share of answered lookups that stand in for a grep hunt. In a replay of 45 grep hunts with pond.wiki calls,
/// grep was the right tool in 26: a known name, a known file or a list of every use. pond.wiki was the better tool
/// in the other 19.
pub const HUNT_SHARE: f64 = 19.0 / 45.0;
/// Characters per token, as in the hunt measure.
const CHARS_PER_TOKEN: f64 = 4.0;
/// The longest time that a logged call can really take. A longer time is a bad value (one `thoughts` call logged
/// about one hour), so it is not counted as time spent.
const MAX_CALL_MS: f64 = 120_000.0;
/// The windows that the menu shows, in seconds.
const WINDOWS: [(&str, f64); 3] = [("day", 86_400.0), ("week", 7.0 * 86_400.0), ("month", 30.0 * 86_400.0)];

/// One logged call: when, which tool, whether it answered, its output size and its time. `kind`: the kind argument
/// of a search (code, file, session, doc), if any.
pub struct Row {
    pub at: f64,
    pub tool: String,
    pub kind: Option<String>,
    pub ok: bool,
    pub n_results: Option<i64>,
    pub out_chars: i64,
    pub ms: f64,
}

/// The hunt that a call stands in for. None: a tool that stands in for none (`read`, `list_repos`, `name_thought`,
/// and the memory tools).
pub fn model(tool: &str, kind: Option<&str>) -> Option<Hunt> {
    match (tool, kind) {
        ("search", Some("session" | "doc")) => Some(SESSION_HUNT),
        ("search" | "similar" | "repo", _) => Some(CODE_HUNT),
        ("decisions" | "recall" | "thoughts", _) => Some(SESSION_HUNT),
        _ => None,
    }
}

/// The tools that log how many results they found (`usage::note`). A row of one of these without a count found
/// nothing that can be counted, so it is not an answer.
const COUNTED: [&str; 4] = ["search", "decisions", "similar", "thoughts"];

/// A lookup that answered: it did not fail, and it found something. `recall` fails when it finds nothing, and
/// `repo` fails on an unknown repo. So for them, a call that did not fail is an answer.
fn answered(r: &Row) -> bool {
    model(&r.tool, r.kind.as_deref()).is_some() && r.ok
        && match r.n_results {
            Some(n) => n > 0,
            None => !COUNTED.contains(&r.tool.as_str()),
        }
}

/// The stats of the rows in each window that ends at `now`.
pub fn summarize(rows: &[Row], now: f64) -> Value {
    let mut out = serde_json::Map::new();
    for (name, secs) in WINDOWS {
        let inside: Vec<&Row> = rows.iter().filter(|r| r.at >= now - secs && r.at <= now).collect();
        let lookups: Vec<&&Row> = inside.iter().filter(|r| model(&r.tool, r.kind.as_deref()).is_some()).collect();
        let credit = |f: fn(&Hunt) -> f64| lookups.iter().filter(|r| answered(r))
            .filter_map(|r| model(&r.tool, r.kind.as_deref())).map(|h| HUNT_SHARE * f(&h)).sum::<f64>();
        let tokens_spent = lookups.iter().map(|r| r.out_chars as f64 / CHARS_PER_TOKEN).sum::<f64>();
        let secs_spent = lookups.iter().filter(|r| r.ms <= MAX_CALL_MS).map(|r| r.ms / 1000.0).sum::<f64>();
        out.insert(name.into(), json!({
            "calls": inside.len(), "lookups": lookups.len(), "answered": lookups.iter().filter(|r| answered(r)).count(),
            "tokens_saved": credit(|h| h.tokens).round() as i64, "tokens_spent": tokens_spent.round() as i64,
            "seconds_saved": credit(|h| h.secs).round() as i64, "seconds_spent": secs_spent.round() as i64,
        }));
    }
    out.insert("model".into(), json!({
        "hunt_share": HUNT_SHARE,
        "code_hunt": {"tokens": CODE_HUNT.tokens, "secs": CODE_HUNT.secs},
        "session_hunt": {"tokens": SESSION_HUNT.tokens, "secs": SESSION_HUNT.secs},
    }));
    Value::Object(out)
}

/// One call of the prompt hook. `reason`: why it showed nothing (a skip, `no_hits`, `shadow`), None when it showed
/// cards. `ids`: the cards shown, or in shadow mode those it would have shown.
pub struct HookRow {
    pub at: f64,
    pub ms: f64,
    pub reason: Option<String>,
    pub mode: Option<String>,
    pub session: Option<String>,
    pub ids: Vec<String>,
}

/// The rows that reached the ranking: all others were skipped before it.
fn ranked(r: &HookRow) -> bool {
    matches!(r.reason.as_deref(), None | Some("no_hits" | "shadow" | "too_long"))
}

/// The value at quantile `q` (nearest rank) of sorted values, 0 when there are none.
fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((q * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len()) - 1;
    (sorted[i] * 10.0).round() / 10.0
}

/// The hook section of the stats (spec 10), per window: calls; skips by reason; server ms p50/p95/p99 of every
/// call; of the prompts that reached the ranking, the share with no card (`empty_rate`) and cards per prompt; the
/// shown and shadow (would show) counts apart; and "opened after shown": cards whose memory the same session opened
/// (`opens`: session, memory id, at) at or after the show. Shadow cards count apart, as candidates to label.
pub fn hook_summary(rows: &[HookRow], opens: &[(String, String, f64)], now: f64) -> Value {
    let mut out = serde_json::Map::new();
    for (name, secs) in WINDOWS {
        let inside: Vec<&HookRow> = rows.iter().filter(|r| r.at >= now - secs && r.at <= now).collect();
        let mut skips: std::collections::BTreeMap<String, usize> = Default::default();
        for r in inside.iter().filter(|r| !ranked(r)) {
            let why = r.reason.as_deref().unwrap_or("");
            let why = why.split(':').next().unwrap_or(why);
            *skips.entry(why.to_string()).or_default() += 1;
        }
        let mut ms: Vec<f64> = inside.iter().map(|r| r.ms).collect();
        ms.sort_by(f64::total_cmp);
        let asked: Vec<&&HookRow> = inside.iter().filter(|r| ranked(r)).collect();
        let empty = asked.iter().filter(|r| r.ids.is_empty()).count();
        let cards: usize = asked.iter().map(|r| r.ids.len()).sum();
        let ratio = |a: usize, b: usize| if b == 0 { 0.0 } else { (a as f64 / b as f64 * 1000.0).round() / 1000.0 };
        let opened = |shadow: bool| {
            let mut pairs: std::collections::HashSet<(&str, &str)> = Default::default();
            let mut hit: std::collections::HashSet<(&str, &str)> = Default::default();
            for r in asked.iter().filter(|r| (r.mode.as_deref() == Some("shadow")) == shadow) {
                let Some(s) = r.session.as_deref() else { continue };
                for id in &r.ids {
                    pairs.insert((s, id));
                    if opens.iter().any(|(os, oid, at)| os == s && oid == id && *at >= r.at) {
                        hit.insert((s, id));
                    }
                }
            }
            json!({"opened": hit.len(), "of": pairs.len()})
        };
        out.insert(name.into(), json!({
            "calls": inside.len(),
            "skips": skips,
            "ms": {"p50": quantile(&ms, 0.5), "p95": quantile(&ms, 0.95), "p99": quantile(&ms, 0.99)},
            "ranked": asked.len(),
            "empty_rate": ratio(empty, asked.len()),
            "cards_per_prompt": ratio(cards, asked.len()),
            "shown": asked.iter().filter(|r| r.mode.as_deref() == Some("on") && !r.ids.is_empty()).count(),
            "shadow_would_show": asked.iter().filter(|r| r.mode.as_deref() == Some("shadow") && !r.ids.is_empty()).count(),
            "opened_after_shown": opened(false),
            "opened_after_would_show": opened(true),
        }));
    }
    Value::Object(out)
}

/// Opens of memories by a known session since `since`: (session, memory id, at).
fn memory_opens(since: f64) -> Vec<(String, String, f64)> {
    let Some(db) = crate::memstore::db() else { return Vec::new() };
    db.read(|c| {
        c.prepare("SELECT session_id, memory_id, at FROM memory_use WHERE kind IN ('opened', 'file_read') \
                   AND session_id IS NOT NULL AND at >= ?1")?
            .query_map([since as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as f64)))?.collect()
    }).unwrap_or_default()
}

/// The stats from store.db, for GET /stats. Calls of the last 30 days only are read.
pub fn load() -> Value {
    let now = store::now();
    let since = now - WINDOWS[2].1;
    let rows = crate::usage::rows_since(since);
    let mut out = summarize(&rows, now);
    out["hook"] = hook_summary(&crate::usage::hook_rows_since(since), &memory_opens(since), now);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(age: f64, tool: &str, kind: Option<&str>, ok: bool, n: Option<i64>, chars: i64, ms: f64) -> Row {
        Row { at: 1_000_000.0 - age, tool: tool.into(), kind: kind.map(String::from), ok, n_results: n, out_chars: chars, ms }
    }

    #[test]
    fn each_tool_has_the_hunt_it_stands_in_for() {
        assert_eq!(model("search", None), Some(CODE_HUNT));
        assert_eq!(model("search", Some("code")), Some(CODE_HUNT));
        assert_eq!(model("search", Some("session")), Some(SESSION_HUNT));
        assert_eq!(model("decisions", None), Some(SESSION_HUNT));
        assert_eq!(model("read", None), None);
        assert_eq!(model("list_repos", None), None);
    }

    #[test]
    fn windows_credit_a_share_of_answered_lookups_and_charge_every_lookup() {
        let rows = vec![
            row(60.0, "search", None, true, Some(3), 400, 100.0),        // day: credit 0.42 * 639, cost 100 tokens
            row(60.0, "search", None, true, Some(0), 40, 50.0),          // found nothing: cost 10 tokens, no credit
            row(60.0, "recall", None, false, None, 0, 5.0),              // failed: no credit
            row(60.0, "list_repos", None, true, None, 900, 5.0),         // not a lookup: neither
            row(60.0, "read", None, true, None, 4000, 5.0),              // a read: neither
            row(3.0 * 86_400.0, "decisions", None, true, Some(2), 2000, 200.0), // week: credit 0.42 * 1430, cost 500
            row(40.0 * 86_400.0, "search", None, true, Some(1), 0, 0.0), // outside all windows
        ];
        let s = summarize(&rows, 1_000_000.0);
        let day = HUNT_SHARE * CODE_HUNT.tokens;
        assert_eq!(s["day"]["calls"], 5);
        assert_eq!(s["day"]["answered"], 1);
        assert_eq!(s["day"]["tokens_saved"], day.round() as i64);
        assert_eq!(s["day"]["tokens_spent"], 110);
        assert_eq!(s["day"]["seconds_saved"], (HUNT_SHARE * CODE_HUNT.secs).round() as i64);
        assert_eq!(s["day"]["seconds_spent"], 0);
        assert_eq!(s["week"]["answered"], 2);
        assert_eq!(s["week"]["tokens_saved"], (day + HUNT_SHARE * SESSION_HUNT.tokens).round() as i64);
        assert_eq!(s["week"]["tokens_spent"], 610);
        assert_eq!(s["month"]["calls"], 6);
        // a large output shows as spent and does not hide the saving
        let s = summarize(&[row(60.0, "search", None, true, Some(3), 40_000, 0.0)], 1_000_000.0);
        assert_eq!(s["day"]["tokens_saved"], day.round() as i64);
        assert_eq!(s["day"]["tokens_spent"], 10_000);
    }

    #[test]
    fn a_call_logged_as_longer_than_two_minutes_spends_no_time() {
        let rows = vec![
            row(60.0, "thoughts", None, true, Some(4), 400, 3_800_000.0),
            row(60.0, "search", None, true, Some(2), 400, 90_000.0),
        ];
        assert_eq!(summarize(&rows, 1_000_000.0)["day"]["seconds_spent"], 90);
    }

    #[test]
    fn an_empty_answer_earns_nothing_and_only_lookups_are_queries() {
        let rows = vec![
            row(60.0, "similar", None, true, Some(0), 20, 10.0),
            row(60.0, "similar", None, true, None, 20, 10.0),
            row(60.0, "thoughts", None, true, Some(0), 20, 10.0),
            row(60.0, "repo", None, true, None, 400, 10.0),
            row(60.0, "read", None, true, None, 4000, 5.0),
            row(60.0, "name_thought", None, true, None, 50, 5.0),
        ];
        let s = summarize(&rows, 1_000_000.0);
        assert_eq!(s["day"]["calls"], 6);
        assert_eq!(s["day"]["lookups"], 4);
        // only the repo overview answered
        assert_eq!(s["day"]["answered"], 1);
    }
}
