//! `pondwiki` with no command and no terminal on stdin prints nothing and exits 0 (spec test 16): a hook entry whose
//! arguments a Claude Code build drops must inject nothing into the prompt.

use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn no_command_without_a_terminal_prints_nothing() {
    let data = std::env::temp_dir().join(format!("pondwiki-cli-silent-{}", std::process::id()));
    for input in [&b""[..], b"{\"session_id\":\"s\",\"prompt\":\"hello there friend\",\"cwd\":\"/tmp\"}"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_pondwiki"))
            .env("PONDWIKI_DATA", &data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{:?}", out.status);
        assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
    }
    let out = Command::new(env!("CARGO_BIN_EXE_pondwiki")).arg("help").env("PONDWIKI_DATA", &data)
        .stdin(Stdio::null()).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("usage: pondwiki"));
    let _ = std::fs::remove_dir_all(&data);
}
