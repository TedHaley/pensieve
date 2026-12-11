//! The MCP server, at /mcp on the daemon (streamable HTTP, JSON answers) and through `pondwiki mcp` (stdio,
//! bridged to the daemon). It serves the five search tools of pensieve 0.21, with 0.21's descriptions and schemas.

use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::{Map, Value, json};

use index::thoughts::Link;

use crate::engine::Engine;
use crate::usage;

const PROTOCOL: &str = "2025-06-18";

pub const INSTRUCTIONS: &str = "pond.wiki indexes the user's repos, documents and past agent sessions on this Mac. To find \
code, call search with what the code does plus the names you would guess it uses, before Grep or find. The first hit is \
usually right; open it at its line. Use grep to list every use of a name you already know. When the user pastes a \
pondwiki://thought/ or pondwiki://session/ link, call recall with the link, then continue that work. Give the id in \
brackets at the end of a search hit as is to read, similar or recall. Before you recommend a design, a threshold, a \
table, a rule or an approach, and before you decide again something that the user may have decided, call decisions \
with the topic. If an earlier decision conflicts with your plan, name it with its date and link and ask the user.";

static TOOLS: LazyLock<Vec<Value>> = LazyLock::new(|| serde_json::from_str(include_str!("../static/mcp-tools.json")).unwrap_or_default());

/// The connection's query: `?scope=`, `?cwd=`, `?client=`, `?conn=`.
#[derive(Default, Clone)]
pub struct Conn {
    pub scope: String,
    pub cwd: String,
    pub client: String,
    pub id: String,
}

/// One JSON-RPC message. None for a notification, which gets no answer.
pub fn handle(msg: &Value, conn: &Conn, engine: Option<&Arc<Engine>>) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let p = &msg["params"];
    let result = match msg["method"].as_str().unwrap_or("") {
        "initialize" => Ok(json!({"protocolVersion": p["protocolVersion"].as_str().unwrap_or(PROTOCOL),
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": "pondwiki", "version": env!("CARGO_PKG_VERSION")}, "instructions": INSTRUCTIONS})),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": *TOOLS})),
        "tools/call" => {
            let name = p["name"].as_str().unwrap_or("");
            let args = p["arguments"].as_object().cloned().unwrap_or_default();
            let t0 = std::time::Instant::now();
            usage::take_note();
            usage::take_session();
            let out = match engine {
                Some(e) => call(name, &args, conn, e),
                None => Err("pond.wiki is opening its index; try again in a few seconds".into()),
            };
            let (n_results, results) = usage::take_note().unzip();
            usage::record(usage::Call {
                n_results, results,
                source: "mcp", tool: name.to_string(), client: conn.client.clone(), conn: conn.id.clone(), cwd: conn.cwd.clone(),
                scope: conn.scope.clone(), args: Value::Object(args.clone()), ms: t0.elapsed().as_secs_f64() * 1000.0,
                ok: out.is_ok(), error: out.as_ref().err().cloned(),
                out_chars: out.as_ref().map(|v| v.as_str().map_or_else(|| v.to_string().len(), str::len)).unwrap_or(0),
                session_id: usage::take_session().or_else(|| crate::memstore::db().and_then(|db| crate::memstore::bound_session(db, &conn.id))),
                laps: None,
            });
            Ok(tool_result(out))
        }
        m => Err(json!({"code": -32601, "message": format!("method not found: {m}")})),
    };
    Some(match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": e}),
    })
}

/// The result of tools/call. MCP requires structuredContent to be an object, so other JSON values (such as the
/// array of list_repos) go back as text only.
fn tool_result(out: Result<Value, String>) -> Value {
    match out {
        Ok(Value::String(s)) => json!({"content": [{"type": "text", "text": s}], "isError": false}),
        Ok(v) if v.is_object() => json!({"content": [{"type": "text", "text": v.to_string()}], "structuredContent": v, "isError": false}),
        Ok(v) => json!({"content": [{"type": "text", "text": v.to_string()}], "isError": false}),
        Err(e) => json!({"content": [{"type": "text", "text": e}], "isError": true}),
    }
}

static HIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\S.*?)  .*\[([a-z]+:[^\]]+)\]$").expect("regex"));

/// [id, where] of each hit line of the search tool's answer, for the usage log.
fn hits(text: &str) -> Vec<Value> {
    text.lines().filter_map(|l| HIT.captures(l)).map(|c| {
        let path = Some(c[1].split(':').next().unwrap_or("")).filter(|p| !p.starts_with('"') && !p.starts_with("session \""));
        json!([c[2].to_string(), path])
    }).collect()
}

/// [id, null] of each row of the decisions tool's answer, for the usage log.
fn decision_hits(text: &str) -> Vec<Value> {
    text.lines().filter(|l| l.starts_with("- ")).filter_map(|l| l.split_once(index::thoughts::SESSION_LINK))
        .map(|(_, sid)| json!([format!("session:{}", sid.split('#').next().unwrap_or(sid)), null])).collect()
}

fn s(a: &Map<String, Value>, k: &str) -> String {
    a.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

fn n(a: &Map<String, Value>, k: &str, d: i64) -> i64 {
    a.get(k).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))).unwrap_or(d)
}

/// The argument of recall: "thought", else "id" or "query", which agents send in its place. Empty when none is set.
fn recall_arg(a: &Map<String, Value>) -> String {
    ["thought", "id", "query"].iter().map(|k| s(a, k)).find(|v| !v.trim().is_empty()).unwrap_or_default()
}

fn call(name: &str, a: &Map<String, Value>, conn: &Conn, e: &Arc<Engine>) -> Result<Value, String> {
    let ix = &e.ix;
    let cwd = if conn.cwd.is_empty() { None } else { Some(conn.cwd.as_str()) };
    let sc = e.scope(&conn.scope, &conn.cwd).map_err(|err| format!("unknown pond.wiki scope: {err}"))?;
    let sc = sc.as_ref();
    match name {
        "search" => {
            let kind = a.get("kind").and_then(Value::as_str);
            let out = ix.mcp_search(&s(a, "query"), n(a, "limit", 8).clamp(1, 50) as usize, kind, sc, cwd)?;
            let found = hits(&out);
            usage::note(found.len() as i64, Value::Array(found));
            Ok(Value::String(out))
        }
        "read" => {
            let at = s(a, "ref");
            let out = ix.mcp_read(&s(a, "id"), n(a, "max_chars", 12000).max(200) as usize, sc, a.contains_key("max_chars"), Some(at.as_str()));
            if out.is_ok() {
                crate::memtool::read_opened(e, &s(a, "id"), conn);
            }
            out
        }
        "similar" => {
            let out = ix.mcp_similar(&s(a, "id"), n(a, "limit", 8).clamp(1, 50) as usize, sc, cwd)?;
            let found = hits(&out);
            usage::note(found.len() as i64, Value::Array(found));
            Ok(Value::String(out))
        }
        "thoughts" => {
            let query = s(a, "query");
            // the agent's state goes after each card's evidence
            let with_states = |mut cards: Value| {
                if let Some(db) = crate::memstore::db() {
                    crate::memtool::add_states(db, ix, &mut cards);
                }
                cards
            };
            let query = match index::thoughts::link(&query) {
                Some(Link::Session(sid)) => {
                    let card = ix.session_card(&sid).ok_or_else(|| format!("no thought holds session {sid}"))?;
                    usage::note(1, json!([[card["id"], null]]));
                    return Ok(Value::String(with_states(json!({"thoughts": [card], "total": 1, "query": query})).to_string()));
                }
                Some(Link::Thought(id)) => id,
                None => query.trim().to_string(),
            };
            let query = query.as_str();
            if query.starts_with("th_") && !query.contains(char::is_whitespace) {
                let card = ix.thought_card(query, None).ok_or_else(|| format!("no thought {query}"))?;
                usage::note(1, json!([[card["id"], null]]));
                return Ok(Value::String(with_states(json!({"thoughts": [card], "total": 1, "query": query})).to_string()));
            }
            let cards = with_states(ix.thought_cards(query, n(a, "limit", 8).clamp(1, 30) as usize));
            let ids: Vec<Value> = cards["thoughts"].as_array().into_iter().flatten().map(|c| json!([c["id"], null])).collect();
            usage::note(ids.len() as i64, Value::Array(ids));
            Ok(Value::String(cards.to_string()))
        }
        "name_thought" => {
            let (id, name) = (s(a, "id"), s(a, "name"));
            let t = ix.thought_rename(&id, &name)?;
            Ok(Value::String(format!("Thought {id} now has the name \"{}\".", t["name"].as_str().unwrap_or(""))))
        }
        "recall" => crate::memtool::mcp_recall(e, &recall_arg(a), a, conn),
        "decisions" => {
            let topic = Some(s(a, "query")).filter(|q| !q.trim().is_empty()).unwrap_or_else(|| s(a, "topic"));
            let since = Some(s(a, "since")).filter(|v| !v.trim().is_empty())
                .map(|v| index::search::query::when(&v, false)).transpose()?;
            // the CLI is no agent session, so nothing is live to leave out
            let live = if conn.client == "cli" { None } else { cwd.and_then(|c| ix.calling_session(c, &topic)) };
            // a scope that the connection names limits the sessions; 'auto' does not (see index::decisions)
            let sessions = sc.filter(|x| conn.scope != "auto" && x.agents.is_some()).map(|x| ix.scope_session_ids(x));
            let ask = index::decisions::Ask {
                limit: n(a, "limit", index::decisions::ROWS as i64).clamp(1, index::decisions::MAX_ROWS as i64) as usize,
                since, project: Some(s(a, "project")).filter(|p| !p.trim().is_empty()),
                exclude: Some(s(a, "exclude_session")).filter(|x| !x.trim().is_empty()).into_iter().collect(),
                topic, live, sessions,
            };
            let out = ix.decisions(&ask)?;
            let found = decision_hits(&out);
            usage::note(found.len() as i64, Value::Array(found));
            Ok(Value::String(out))
        }
        "remember" => crate::remember::mcp_remember(e, a, conn),
        "forget" => crate::remember::mcp_forget(e, a, conn),
        "memory" => crate::memtool::mcp_memory(e, a, conn),
        "record_state" => crate::memtool::mcp_record_state(e, a, conn),
        "list_repos" => Ok(ix.mcp_list_repos(&|root| index::scopes::repo_allowed(sc, root))),
        "repo" => {
            let part = a.get("part").and_then(Value::as_str).unwrap_or("overview");
            let repo = s(a, "repo");
            let root = if repo.is_empty() {
                match sc.and_then(|s| s.repos.as_ref()).filter(|r| r.len() == 1) {
                    Some(r) => r.iter().next().cloned().unwrap_or_default(),
                    None => return Err("name the repo: list_repos lists them".into()),
                }
            } else {
                let root = ix.repo_root(&repo).ok_or_else(|| format!("unknown repo '{repo}'"))?;
                if !index::scopes::repo_allowed(sc, &root) {
                    return Err(format!("repo '{repo}' is outside this connection's scope ({})", sc.map_or("all", |s| s.name.as_str())));
                }
                root
            };
            ix.mcp_repo(&root, part, n(a, "inactive_days", 180), None)
        }
        _ => Err(format!("unknown tool {name}")),
    }
}

/// `pondwiki mcp`: read JSON-RPC lines on stdin, send each to the daemon's /mcp, and write its answers.
pub fn stdio(port: u16, scope: &str) {
    use std::io::{BufRead, Write};
    let cwd = std::env::current_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
    let conn = format!("{:x}", (store::now() * 1e6) as u64 & 0xffff_ffff_ffff);
    let mut client = String::new();
    let stdout = std::io::stdout();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let msg = serde_json::from_str::<Value>(&line).ok();
        let id = msg.as_ref().and_then(|v| v.get("id").cloned());
        if client.is_empty() {
            client = msg.as_ref().and_then(|m| m["params"]["clientInfo"]["name"].as_str()).unwrap_or("").to_string();
        }
        let url = format!("/mcp?scope={}&cwd={}&conn={conn}&client={}", crate::http::encode(scope),
                          crate::http::encode(&cwd), crate::http::encode(&client));
        let answer = crate::http::local(port, "POST", &url, Some(&line), std::time::Duration::from_secs(120));
        let out = match answer {
            Ok(r) if r.status == 202 || r.body.trim().is_empty() => continue,
            Ok(r) => r.body,
            Err(e) => match id {
                Some(id) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000,
                    "message": format!("pond.wiki is not running on port {port}: {e}")}}).to_string(),
                None => continue,
            },
        };
        let mut o = stdout.lock();
        let _ = writeln!(o, "{}", out.trim()).and_then(|_| o.flush());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_content_is_only_an_object() {
        let list = tool_result(Ok(json!([{"name": "app"}])));
        assert!(list.get("structuredContent").is_none());
        assert_eq!(list["content"][0]["text"], r#"[{"name":"app"}]"#);
        assert_eq!(list["isError"], false);
        let obj = tool_result(Ok(json!({"overview": 1})));
        assert_eq!(obj["structuredContent"], json!({"overview": 1}));
        let text = tool_result(Ok(json!("hits")));
        assert!(text.get("structuredContent").is_none());
        assert_eq!(text["content"][0]["text"], "hits");
        assert_eq!(tool_result(Err("no".into()))["isError"], true);
    }

    #[test]
    fn recall_takes_id_or_query_in_place_of_thought() {
        let a = |v: Value| v.as_object().cloned().unwrap_or_default();
        assert_eq!(recall_arg(&a(json!({"thought": "th_1", "id": "x"}))), "th_1");
        assert_eq!(recall_arg(&a(json!({"thought": " ", "id": "session:claude:abc"}))), "session:claude:abc");
        assert_eq!(recall_arg(&a(json!({"query": "the webhook retry"}))), "the webhook retry");
        assert_eq!(recall_arg(&a(json!({}))), "");
    }

    #[test]
    fn decision_rows_are_logged_as_session_ids() {
        let text = "Earlier decisions about \"x\" (2 rows in 2 groups, newest first):\n\n## A · th_1 · 2026-01-05\n\
                    - 2026-01-05 pondwiki://session/claude:ab-1#3\n  asked: use tabs\n## Memory · style · 2026-01-02\n\
                    - 2026-01-02 pondwiki://session/claude:memory/-w/style\n  style: tabs\n\nrecall <link> gives the full context.";
        assert_eq!(decision_hits(text), vec![json!(["session:claude:ab-1", null]), json!(["session:claude:memory/-w/style", null])]);
    }

    #[test]
    fn guidance_names_real_tools_and_the_decision_rules() {
        let names: Vec<&str> = TOOLS.iter().filter_map(|t| t["name"].as_str()).collect();
        let texts = [
            ("INSTRUCTIONS", INSTRUCTIONS),
            ("pondwiki-search", include_str!("../static/integrations/skills/pondwiki-search/SKILL.md")),
            ("pondwiki-thoughts", include_str!("../static/integrations/skills/pondwiki-thoughts/SKILL.md")),
        ];
        for (what, text) in texts {
            for tool in ["decisions", "recall"] {
                assert!(names.contains(&tool) && text.contains(tool), "{what} does not name {tool}");
            }
            assert!(text.contains("before you decide again"), "{what}: no rule for deciding again");
            assert!(text.contains("date and link") && text.contains("ask the user"), "{what}: no rule for a conflict");
        }
        for tool in ["read", "similar"] {
            assert!(names.contains(&tool) && INSTRUCTIONS.contains(tool), "INSTRUCTIONS does not name {tool}");
        }
        assert!(INSTRUCTIONS.contains("search hit as is"));
    }

    #[test]
    fn every_listed_tool_parses_and_is_handled() {
        let tools: Vec<Value> = serde_json::from_str(include_str!("../static/mcp-tools.json")).expect("mcp-tools.json parses");
        assert_eq!(tools.len(), TOOLS.len());
        let src = include_str!("mcp.rs");
        for t in &tools {
            let name = t["name"].as_str().expect("a name");
            assert_eq!(t["inputSchema"]["type"], "object", "{name}");
            assert!(src.contains(&format!("\"{name}\" =>")), "call() does not handle {name}");
        }
    }
}
