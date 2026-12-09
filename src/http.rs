//! A minimal HTTP/1.1 client for the daemon on 127.0.0.1. It opens one socket per request and starts no process.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

pub struct Response {
    pub status: u16,
    pub body: String,
}

/// One request to `path` on 127.0.0.1:`port`, with a JSON body when `body` is Some.
pub fn local(port: u16, method: &str, path: &str, body: Option<&str>, timeout: Duration) -> Result<Response, String> {
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(2)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    let body = body.unwrap_or("");
    let req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
                       Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).map_err(|e| e.to_string())?;
    let raw = String::from_utf8_lossy(&raw);
    let (head, body) = raw.split_once("\r\n\r\n").ok_or("no HTTP answer")?;
    let status = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or("no HTTP status")?;
    Ok(Response { status, body: body.to_string() })
}

/// `local` with a hard deadline, for the prompt hook (spec 8.2): connect within `connect`, and the whole request
/// within `total` from now. Each write and read gets the time that is left, and the answer ends at its
/// Content-Length, without waiting for the server to close. Err: refused, too slow, or not HTTP.
pub fn local_deadline(port: u16, method: &str, path: &str, body: Option<&str>, connect: Duration, total: Duration)
                      -> Result<Response, String> {
    let end = Instant::now() + total;
    let left = || end.checked_duration_since(Instant::now()).filter(|d| *d >= Duration::from_millis(1)).ok_or("deadline");
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), connect.min(left()?)).map_err(|e| e.to_string())?;
    let _ = s.set_nodelay(true);
    let body = body.unwrap_or("");
    let req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
                       Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    s.set_write_timeout(Some(left()?)).map_err(|e| e.to_string())?;
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        s.set_read_timeout(Some(left()?)).map_err(|e| e.to_string())?;
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e) => return Err(e.to_string()),
        }
        if raw.len() > 1 << 20 {
            return Err("answer too large".into());
        }
        if complete(&raw) {
            break;
        }
    }
    let raw = String::from_utf8_lossy(&raw);
    let (head, body) = raw.split_once("\r\n\r\n").ok_or("no HTTP answer")?;
    let status = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or("no HTTP status")?;
    Ok(Response { status, body: body.to_string() })
}

/// Whether `raw` holds a whole answer: its head, and as many body bytes as its Content-Length says.
fn complete(raw: &[u8]) -> bool {
    let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") else { return false };
    let head = String::from_utf8_lossy(&raw[..at]);
    let len = head.lines().filter_map(|l| l.split_once(':')).find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok());
    len.is_some_and(|n| raw.len() >= at + 4 + n)
}

pub fn encode(s: &str) -> String {
    s.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}
