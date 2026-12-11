//! Spec test 12: `pondwiki hook prompt` against servers that fail in each way. It must exit 0 every time, print
//! nothing except for a valid answer, stay under 130 ms of wall time, and send no request for a prompt it skips.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const VALID: &str = r#"{"hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":"pond.wiki memories that may apply:\n- x (feedback, 2026-12-01): rule ~/.claude/projects/-a/memory/x.md"}}"#;

#[derive(Clone, Copy)]
enum Answer {
    /// Accept, then never answer.
    Silent,
    Status(u16, &'static str),
}

/// A server on a free port that answers each request as `answer` says. Counts requests, and keeps the length of
/// the last body's `prompt`.
struct Server {
    port: u16,
    requests: Arc<AtomicUsize>,
    prompt_chars: Arc<AtomicUsize>,
}

fn read_request(s: &mut TcpStream) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 65536];
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    while let Ok(n) = s.read(&mut buf) {
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..at]).to_lowercase();
            let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
            if raw.len() >= at + 4 + len {
                return raw[at + 4..at + 4 + len].to_vec();
            }
        }
    }
    Vec::new()
}

fn server(answer: Answer) -> Server {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let requests = Arc::new(AtomicUsize::new(0));
    let prompt_chars = Arc::new(AtomicUsize::new(0));
    let (r, p) = (requests.clone(), prompt_chars.clone());
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for mut s in l.incoming().flatten() {
            let body = read_request(&mut s);
            r.fetch_add(1, Ordering::SeqCst);
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            p.store(v["prompt"].as_str().map_or(0, |t| t.chars().count()), Ordering::SeqCst);
            match answer {
                Answer::Silent => held.push(s),
                Answer::Status(code, text) => {
                    let _ = write!(s, "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
                }
            }
        }
    });
    Server { port, requests, prompt_chars }
}

fn closed_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

/// Run the hook with `stdin` against `port`: (exit code, stdout, wall time).
fn hook(port: u16, stdin: &[u8]) -> (Option<i32>, String, Duration) {
    let t = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pondwiki"))
        .args(["hook", "prompt", "--port", &port.to_string()])
        .env_remove("PONDWIKI_HOOK")
        .env_remove("PONDWIKI_HOOK_DEBUG")
        .env_remove("PENSIEVE_HOOK")
        .env_remove("PENSIEVE_HOOK_DEBUG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin);
    let out = child.wait_with_output().unwrap();
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), t.elapsed())
}

fn input(prompt: &str) -> Vec<u8> {
    serde_json::json!({"session_id": "s1", "cwd": "/tmp", "transcript_path": "/tmp/t.jsonl", "prompt": prompt,
                       "hook_event_name": "UserPromptSubmit"}).to_string().into_bytes()
}

const PROMPT: &str = "fix the failing test in parsers.rs please";
const LIMIT: Duration = Duration::from_millis(130);

fn quiet(port: u16, stdin: &[u8], what: &str) {
    // a cold first spawn of a debug binary can be slow on a busy machine: the best of 3 runs must be in time
    let mut best = Duration::MAX;
    for _ in 0..3 {
        let (code, out, took) = hook(port, stdin);
        assert_eq!(code, Some(0), "{what}: exit code");
        assert!(out.is_empty(), "{what}: printed {out}");
        best = best.min(took);
    }
    assert!(best < LIMIT, "{what}: {best:?}");
}

#[test]
fn the_hook_client_is_silent_fast_and_exits_0_on_every_failure() {
    quiet(closed_port(), &input(PROMPT), "closed port");
    let silent = server(Answer::Silent);
    quiet(silent.port, &input(PROMPT), "a server that never answers");
    assert!(silent.requests.load(Ordering::SeqCst) >= 1);
    quiet(server(Answer::Status(500, r#"{"detail":"boom"}"#)).port, &input(PROMPT), "500");
    quiet(server(Answer::Status(200, "<html><body>hi</body></html>")).port, &input(PROMPT), "HTML");
    quiet(server(Answer::Status(200, "{\"hookSpecificOutput\": ")).port, &input(PROMPT), "invalid JSON");
    quiet(server(Answer::Status(200, r#"{"hookSpecificOutput":{"additionalContext":""}}"#)).port, &input(PROMPT), "empty context");
    quiet(server(Answer::Status(204, "")).port, &input(PROMPT), "204");
    let big = format!(r#"{{"hookSpecificOutput":{{"additionalContext":"{}"}}}}"#, "x".repeat(12_000));
    quiet(server(Answer::Status(200, Box::leak(big.into_boxed_str()))).port, &input(PROMPT), "an answer over 10,000 chars");

    // local skips: no request at all
    let counting = server(Answer::Status(200, VALID));
    for (stdin, what) in [
        (b"\x00\xffnot json at all".to_vec(), "garbage stdin"),
        (Vec::new(), "empty stdin"),
        (serde_json::json!({"session_id": "s", "cwd": "/tmp", "prompt": PROMPT, "agent_id": "a1"}).to_string().into_bytes(), "agent_id"),
        (input("/review the change in this branch"), "/cmd"),
        (input("yes"), "yes"),
        (input("<task-notification>agent finished its work</task-notification>"), "<task-notification>"),
        (serde_json::json!({"session_id": "s", "prompt": PROMPT}).to_string().into_bytes(), "no cwd"),
    ] {
        quiet(counting.port, &stdin, what);
    }
    assert_eq!(counting.requests.load(Ordering::SeqCst), 0, "a skipped prompt sends no request");

    // the valid answer is printed as is
    let (code, out, took) = hook(counting.port, &input(PROMPT));
    assert_eq!(code, Some(0));
    assert_eq!(out, VALID);
    assert!(out.len() < 10_000 && serde_json::from_str::<serde_json::Value>(&out).is_ok());
    assert!(took < LIMIT * 2, "{took:?}");
    assert_eq!(counting.requests.load(Ordering::SeqCst), 1);

    // an 18 KB prompt: sent cut to 2,000 characters, the answer printed
    let long = "words about the hive metastore rule ".repeat(520);
    assert!(long.len() > 18_000);
    let (code, out, _) = hook(counting.port, &input(&long));
    assert_eq!((code, out.as_str()), (Some(0), VALID));
    assert_eq!(counting.prompt_chars.load(Ordering::SeqCst), 2000);

    // PONDWIKI_HOOK=0: nothing, no request
    let before = counting.requests.load(Ordering::SeqCst);
    let mut child = Command::new(env!("CARGO_BIN_EXE_pondwiki")).args(["hook", "prompt", "--port", &counting.port.to_string()])
        .env("PONDWIKI_HOOK", "0").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(&input(PROMPT)).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && out.stdout.is_empty());
    assert_eq!(counting.requests.load(Ordering::SeqCst), before);

    // another hook event, or none: exit 0, nothing
    for args in [&["hook"][..], &["hook", "session-start"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_pondwiki")).args(args).stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success() && out.stdout.is_empty(), "{args:?}");
    }
}
