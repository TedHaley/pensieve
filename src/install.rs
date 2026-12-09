//! `install`, `status` and `uninstall`: the LaunchAgent that runs the daemon, the MCP server in each agent, and the
//! skill. These are the only commands that a user runs.

use std::path::{Path, PathBuf};
use std::process::Command;

use regex::Regex;
use serde_json::{Value, json};

const LABEL: &str = "tools.pensieve";
const SERVER: &str = "pensieve";
const SKILLS: [(&str, &str); 3] = [
    ("pensieve-search", include_str!("../static/integrations/skills/pensieve-search/SKILL.md")),
    ("pensieve-thoughts", include_str!("../static/integrations/skills/pensieve-thoughts/SKILL.md")),
    ("pensieve-memory", include_str!("../static/integrations/skills/pensieve-memory/SKILL.md")),
];
const MD_START: &str = "<!-- pensieve:memory:start -->";
const MD_END: &str = "<!-- pensieve:memory:end -->";
/// Backups of each file that install changes in ~/.claude, kept per file name.
const BACKUPS_KEPT: usize = 5;
/// The hook's timeout in Claude Code's settings, in seconds: a backstop only, the client's own deadline is 120 ms.
const HOOK_TIMEOUT_S: u64 = 1;
/// A file in each folder that Pensieve made, so that uninstall removes only its own folders.
const MARK: &str = ".pensieve";
const TOML_START: &str = "# pensieve:start";
const TOML_END: &str = "# pensieve:end";

fn home() -> PathBuf {
    store::home()
}

fn plist_path() -> PathBuf {
    home().join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

/// Install keeps its own copy of the program, so that `cargo clean` or a moved download does not break the
/// LaunchAgent or the agents' MCP entries.
fn installed_exe() -> PathBuf {
    store::data_dir().join("bin/pensieve")
}

fn exe() -> String {
    let p = installed_exe();
    if p.is_file() {
        return p.to_string_lossy().to_string();
    }
    std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| "pensieve".into())
}

/// Copy through a temporary name, so that a daemon that runs the old copy never sees a half-written file.
fn copy_exe() -> Result<String, String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let to = installed_exe();
    if std::fs::canonicalize(&me).ok() != std::fs::canonicalize(&to).ok() {
        std::fs::create_dir_all(to.parent().ok_or("no folder")?).map_err(|e| e.to_string())?;
        let tmp = to.with_extension("new");
        std::fs::copy(&me, &tmp).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &to).map_err(|e| e.to_string())?;
    }
    Ok(to.display().to_string())
}

/// With PENSIEVE_NO_LAUNCHD set, install writes the files but does not load the LaunchAgent (tests).
fn launchd_allowed() -> bool {
    std::env::var_os("PENSIEVE_NO_LAUNCHD").is_none()
}

fn domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The daemon at standard priority: the indexing threads put themselves in the background band (engine::spawn).
/// A process in the background band throttles all of its threads, and then /status and MCP calls took up to 7 s
/// while indexing ran. launchd starts the daemon again if it stops.
fn plist(port: u16) -> String {
    let log = store::data_dir().join("serve.log");
    format!(r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>serve</string><string>--port</string><string>{port}</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Standard</string>
  <key>StandardOutPath</key><string>{}</string>
  <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#, esc(&exe()), esc(&log.to_string_lossy()), esc(&log.to_string_lossy()))
}

fn which(name: &str) -> Option<String> {
    let path = std::env::var("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = path.split(':').map(PathBuf::from).collect();
    dirs.extend([home().join(".local/bin"), home().join(".claude/local"), PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin")]);
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file()).map(|p| p.to_string_lossy().to_string())
}

fn write(f: &Path, text: &str) -> Result<(), String> {
    if let Some(d) = f.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let tmp = f.with_extension("pensieve-tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, f).map_err(|e| e.to_string())
}

fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(cmd).args(args).output().map_err(|e| format!("{cmd}: {e}"))?;
    let text = String::from_utf8_lossy(if out.stderr.is_empty() { &out.stdout } else { &out.stderr }).trim().to_string();
    if out.status.success() { Ok(text) } else { Err(if text.is_empty() { format!("{cmd} failed") } else { text }) }
}

fn launch_agent(port: u16, on: bool) -> Result<(), String> {
    let p = plist_path();
    if launchd_allowed() && p.exists() {
        let service = format!("{}/{LABEL}", domain());
        let _ = run("launchctl", &["bootout", &service]);
        // launchd refuses a bootstrap while the old daemon stops
        for _ in 0..50 {
            if run("launchctl", &["print", &service]).is_err() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    if !on {
        if p.exists() {
            std::fs::remove_file(&p).map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    std::fs::create_dir_all(store::data_dir()).map_err(|e| e.to_string())?;
    write(&p, &plist(port))?;
    if launchd_allowed() {
        run("launchctl", &["bootstrap", &domain(), &p.to_string_lossy()])?;
    }
    Ok(())
}

/// Claude Code, through its CLI, which owns ~/.claude.json. A server named pensieve that runs another program
/// stays: Pensieve does not change what it did not add.
fn claude_mcp(on: bool) -> Result<&'static str, String> {
    let Some(claude) = which("claude") else { return Ok("Claude Code is not installed") };
    let have = run(&claude, &["mcp", "get", SERVER]).ok();
    let ours = have.as_deref().is_some_and(|t| t.contains(&exe()));
    if have.is_some() && !ours {
        return Err(format!("Claude Code has an MCP server named {SERVER} that Pensieve did not add; remove it with `claude mcp remove --scope user {SERVER}` and run install again"));
    }
    if on && !ours {
        run(&claude, &["mcp", "add", "--scope", "user", SERVER, "--", &exe(), "mcp"])?;
    } else if !on && ours {
        run(&claude, &["mcp", "remove", "--scope", "user", SERVER])?;
    }
    Ok(if on { "added to Claude Code" } else { "removed from Claude Code" })
}

/// Codex reads ~/.codex/config.toml. Pensieve's block sits between two marker lines.
fn codex_mcp(on: bool) -> Result<&'static str, String> {
    let dir = home().join(".codex");
    if !dir.is_dir() {
        return Ok("Codex is not installed");
    }
    let f = dir.join("config.toml");
    let text = std::fs::read_to_string(&f).unwrap_or_default();
    let block_re = Regex::new(&format!(r"(?s)\n*{}.*?{}\n?", regex::escape(TOML_START), regex::escape(TOML_END))).map_err(|e| e.to_string())?;
    let rest = block_re.replace_all(&text, "\n").trim_matches('\n').to_string();
    let theirs = Regex::new(&format!(r"(?m)^\s*\[mcp_servers\.{SERVER}\]")).map_err(|e| e.to_string())?.is_match(&rest);
    if theirs {
        return Err(format!("{} has an MCP server named {SERVER} that Pensieve did not add", f.display()));
    }
    let block = format!("{TOML_START}\n[mcp_servers.{SERVER}]\ncommand = {}\nargs = [\"mcp\"]\n{TOML_END}\n", json!(exe()));
    let out = if on { format!("{}{block}", if rest.is_empty() { String::new() } else { format!("{rest}\n\n") }) }
              else if rest.is_empty() { String::new() } else { format!("{rest}\n") };
    if out != text {
        write(&f, &out)?;
    }
    Ok(if on { "added to Codex" } else { "removed from Codex" })
}

fn skills_dir() -> PathBuf {
    home().join(".agents/skills")
}

/// Agents that read only their own skills folder get a link to the shared copy.
fn skill_links(name: &str) -> Vec<PathBuf> {
    [home().join(".claude/skills"), home().join(".codex/skills")].into_iter()
        .filter(|d| d.parent().is_some_and(Path::is_dir)).map(|d| d.join(name)).collect()
}

fn skills(on: bool) -> Result<String, String> {
    for (name, text) in SKILLS {
        skill(name, text, on)?;
    }
    Ok(if on { SKILLS.map(|s| s.0).join(", ") } else { "removed".into() })
}

fn skill(name: &str, text: &str, on: bool) -> Result<(), String> {
    let d = skills_dir().join(name);
    if d.exists() && !d.join(MARK).exists() {
        return Err(format!("{} exists and Pensieve did not make it; leaving it alone", d.display()));
    }
    for link in skill_links(name) {
        if link.is_symlink() {
            let _ = std::fs::remove_file(&link);
        } else if link.join(MARK).exists() {
            let _ = std::fs::remove_dir_all(&link);
        }
    }
    if d.exists() {
        std::fs::remove_dir_all(&d).map_err(|e| e.to_string())?;
    }
    if !on {
        return Ok(());
    }
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    std::fs::write(d.join("SKILL.md"), text).map_err(|e| e.to_string())?;
    std::fs::write(d.join(MARK), "Pensieve made this folder. `pensieve uninstall` removes it.\n").map_err(|e| e.to_string())?;
    for link in skill_links(name) {
        if link.exists() {
            continue; // someone else's skill of the same name
        }
        if let Some(parent) = link.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::os::unix::fs::symlink(&d, &link).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn claude_settings() -> PathBuf {
    home().join(".claude/settings.json")
}

fn claude_md_path() -> PathBuf {
    home().join(".claude/CLAUDE.md")
}

fn backup_dir() -> PathBuf {
    store::data_dir().join("backup")
}

fn install_record() -> PathBuf {
    store::data_dir().join("install.json")
}

/// The file's modification time, None when it is missing.
fn mtime(f: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(f).and_then(|m| m.modified()).ok()
}

/// Copy `f` to `dir/<name>.<time>` and keep the newest BACKUPS_KEPT copies of that name.
fn backup(f: &Path, dir: &Path) -> Result<Option<PathBuf>, String> {
    if !f.is_file() {
        return Ok(None);
    }
    let name = f.file_name().and_then(|n| n.to_str()).ok_or("no file name")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let to = dir.join(format!("{name}.{}", chrono::Local::now().format("%Y%m%d-%H%M%S-%3f")));
    std::fs::copy(f, &to).map_err(|e| format!("backup of {}: {e}", f.display()))?;
    let prefix = format!("{name}.");
    let mut old: Vec<PathBuf> = std::fs::read_dir(dir).map_err(|e| e.to_string())?.flatten().map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&prefix))).collect();
    old.sort();
    let extra = old.len().saturating_sub(BACKUPS_KEPT);
    for p in &old[..extra] {
        let _ = std::fs::remove_file(p);
    }
    Ok(Some(to))
}

/// Write through a temporary file that is synced before the rename, with the permissions of the old file, and only
/// if nobody changed the file since `before` (the time it was read).
fn write_checked(f: &Path, text: &str, before: Option<std::time::SystemTime>) -> Result<(), String> {
    use std::io::Write as _;
    if mtime(f) != before {
        return Err(format!("{} changed while install read it; run install again", f.display()));
    }
    if let Some(d) = f.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let tmp = f.with_extension("pensieve-tmp");
    let mut file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    file.write_all(text.as_bytes()).and_then(|_| file.sync_all()).map_err(|e| e.to_string())?;
    if let Ok(m) = std::fs::metadata(f) {
        let _ = std::fs::set_permissions(&tmp, m.permissions());
    }
    std::fs::rename(&tmp, f).map_err(|e| e.to_string())
}

/// The hook handler that install adds to `UserPromptSubmit` (exec form: no shell).
fn hook_handler(exe: &str, port: u16) -> Value {
    json!({"type": "command", "command": exe, "args": ["hook", "prompt", "--port", port.to_string()], "timeout": HOOK_TIMEOUT_S})
}

/// A handler that Pensieve added: it runs this exact program with `hook prompt`, in exec form or as the fallback
/// shell string that starts with the quoted program. A handler of another program named pensieve is not ours.
fn is_ours(h: &Value, exe: &str) -> bool {
    let Some(cmd) = h["command"].as_str() else { return false };
    let args: Vec<&str> = h["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    (cmd == exe && args.len() >= 2 && args[..2] == ["hook", "prompt"])
        || (h.get("args").is_none() && cmd.starts_with(&format!("'{exe}'")) && cmd.contains(" hook prompt "))
}

/// The hook's port in our handler, if it names one.
fn hook_port(h: &Value) -> Option<u16> {
    let args: Vec<&str> = h["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let words: Vec<&str> = if args.is_empty() { h["command"].as_str().unwrap_or("").split_whitespace().collect() } else { args };
    words.iter().position(|w| *w == "--port").and_then(|i| words.get(i + 1)).and_then(|p| p.parse().ok())
}

/// Every hook handler in the settings, with its event name.
fn handlers(v: &Value) -> Vec<(&str, &Value)> {
    let mut out = Vec::new();
    for (event, groups) in v["hooks"].as_object().into_iter().flatten() {
        for g in groups.as_array().into_iter().flatten() {
            for h in g["hooks"].as_array().into_iter().flatten() {
                out.push((event.as_str(), h));
            }
        }
    }
    out
}

/// Pretty JSON as Claude Code writes it (two spaces), with the old text's final newline.
fn json_text(v: &Value, newline: bool) -> Result<String, String> {
    let mut s = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    if newline {
        s.push('\n');
    }
    Ok(s)
}

/// Parse settings.json text. An empty text (a missing file) is `{}`. Err for invalid JSON, for a value that is not an
/// object, and for a layout that install could not write back unchanged.
fn parse_settings(text: &str) -> Result<Value, String> {
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    let v: Value = serde_json::from_str(text).map_err(|e| format!("settings.json is not valid JSON ({e}); Pensieve does not change it"))?;
    if !v.is_object() {
        return Err("settings.json is not a JSON object; Pensieve does not change it".into());
    }
    if json_text(&v, text.ends_with('\n'))? != text {
        return Err("settings.json is not in the layout that Claude Code writes (2-space JSON), so a change would rewrite \
                    lines that are not Pensieve's; Pensieve does not change it".into());
    }
    Ok(v)
}

/// The settings text with our hook handler added (`on`) or removed. None: no change. Only our handlers are removed;
/// a group, an event or `hooks` goes only when our handler was the last thing in it.
fn hook_edit(text: &str, exe: &str, port: u16, on: bool) -> Result<Option<String>, String> {
    let mut v = parse_settings(text)?;
    if v.get("hooks").is_some_and(|h| !h.is_object()) {
        return Err("settings.json has a `hooks` value that is not an object; Pensieve does not change it".into());
    }
    let mut removed_any = false;
    if let Some(events) = v.get_mut("hooks").and_then(Value::as_object_mut) {
        let names: Vec<String> = events.keys().cloned().collect();
        for name in names {
            let Some(groups) = events.get_mut(&name).and_then(Value::as_array_mut) else { continue };
            let mut removed_here = false;
            groups.retain_mut(|g| {
                let Some(hs) = g.get_mut("hooks").and_then(Value::as_array_mut) else { return true };
                let before = hs.len();
                hs.retain(|h| !is_ours(h, exe));
                let removed = hs.len() < before;
                removed_here |= removed;
                !(removed && hs.is_empty())
            });
            removed_any |= removed_here;
            // on: keep the list in its place, our new group goes into it
            if removed_here && groups.is_empty() && !(on && name == "UserPromptSubmit") {
                events.shift_remove(&name);
            }
        }
    }
    if on {
        let events = v.as_object_mut().expect("object").entry("hooks").or_insert_with(|| json!({}));
        let groups = events.as_object_mut().expect("object").entry("UserPromptSubmit").or_insert_with(|| json!([]));
        groups.as_array_mut().ok_or("settings.json has a `hooks.UserPromptSubmit` value that is not a list")?
            .push(json!({"hooks": [hook_handler(exe, port)]}));
    } else if removed_any && v["hooks"].as_object().is_some_and(serde_json::Map::is_empty) {
        v.as_object_mut().expect("object").shift_remove("hooks");
    }
    let out = json_text(&v, text.is_empty() || text.ends_with('\n'))?;
    Ok(if out == text || (text.trim().is_empty() && !on) { None } else { Some(out) })
}

/// The hook entry's state in the settings text: on (ours, this port), stale (ours with another port, or a
/// `pensieve hook prompt` handler of another program), off.
fn hook_state(text: &str, exe: &str, port: u16) -> &'static str {
    let Ok(v) = serde_json::from_str::<Value>(if text.trim().is_empty() { "{}" } else { text }) else { return "unreadable" };
    let hs = handlers(&v);
    if hs.iter().any(|(e, h)| *e == "UserPromptSubmit" && is_ours(h, exe) && hook_port(h) == Some(port)) {
        return "on";
    }
    let other = |h: &Value| {
        let args: Vec<&str> = h["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        h["command"].as_str().is_some_and(|c| c.ends_with("/pensieve") || c.contains("/pensieve' hook prompt"))
            && (args.starts_with(&["hook", "prompt"]) || h["command"].as_str().is_some_and(|c| c.contains(" hook prompt ")))
    };
    if hs.iter().any(|(_, h)| is_ours(h, exe) || other(h)) { "stale" } else { "off" }
}

fn claude_hook_at(settings: &Path, backups: &Path, exe: &str, port: u16, on: bool) -> Result<String, String> {
    if !on && !settings.exists() {
        return Ok("not installed".into());
    }
    let before = mtime(settings);
    let text = match std::fs::read(settings) {
        Ok(b) => String::from_utf8(b).map_err(|_| "settings.json is not UTF-8; Pensieve does not change it".to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.to_string()),
    };
    let Some(out) = hook_edit(&text, exe, port, on)? else {
        return Ok(if on { "already in Claude Code (shadow until the floor is measured)".into() } else { "not installed".into() });
    };
    backup(settings, backups)?;
    write_checked(settings, &out, before)?;
    Ok(if on { format!("UserPromptSubmit hook on port {port}") } else { "hook removed".into() })
}

/// The `memory_hook` setting: install turns `off` into `shadow`; it never turns `shadow` into `on` (calibration and
/// the user do that).
fn hook_mode_shadow() -> Result<String, String> {
    let now = crate::hook::mode();
    if now == crate::hook::HookMode::Off {
        let mut m = serde_json::Map::new();
        m.insert("memory_hook".into(), json!("shadow"));
        crate::settings::update(&m)?;
        return Ok("memory_hook = shadow (logs what it would show, shows nothing)".into());
    }
    Ok(format!("memory_hook stays {}", crate::settings::load()["memory_hook"].as_str().unwrap_or("?")))
}

fn claude_hook(on: bool, port: u16) -> Result<String, String> {
    if !home().join(".claude").is_dir() {
        return Ok("Claude Code is not installed".into());
    }
    let r = claude_hook_at(&claude_settings(), &backup_dir(), &installed_exe().to_string_lossy(), port, on)?;
    if on {
        return Ok(format!("{r}; {}", hook_mode_shadow()?));
    }
    Ok(r)
}

/// The CLAUDE.md block (spec 12.1). Its first line says what is true now: auto memory on or off.
fn md_block(auto_memory_off: bool) -> String {
    let first = if auto_memory_off {
        "Claude auto memory is off. Pensieve keeps memories in ~/.claude/projects/*/memory."
    } else {
        "Pensieve keeps memories in ~/.claude/projects/*/memory, the folders of Claude auto memory."
    };
    format!("{MD_START}
## Memory (Pensieve)
{first}
- At the start of a task in a repo, call the Pensieve `memory` tool with the topic (or with no arguments for this repo's list).
- Cards titled \"Pensieve memories that may apply\" can come with a prompt. They are saved notes and can be stale. Read the file before you rely on details. Check PR and ticket state with gh.
- Save with `remember`, not with Write, Edit or Bash. Save when the user corrects you or states a preference, confirms an approach, makes a decision, or gives a project fact or reference you will need again. Use absolute dates.
- Do not save what the code or git history shows, details of only this conversation, or secrets.
- If `remember` says a similar memory exists, update that one (pass its id). Use `forget` with a reason for a wrong memory.
- When you stop or hand off work, call `record_state` with status, next step and blocker.
- Details: skill pensieve-memory.
{MD_END}")
}

/// The CLAUDE.md text with our block put in or replaced (Some) or taken out (None). Only the text between the
/// markers changes; unbalanced or repeated markers are an error.
fn md_edit(text: &str, block: Option<&str>) -> Result<String, String> {
    let (starts, ends) = (text.matches(MD_START).count(), text.matches(MD_END).count());
    if starts > 1 || ends > 1 || starts != ends {
        return Err(format!("CLAUDE.md has {starts} `{MD_START}` and {ends} `{MD_END}` lines; fix them by hand, Pensieve does not change it"));
    }
    if starts == 1 {
        let s = text.find(MD_START).expect("found");
        let e = text.find(MD_END).expect("found") + MD_END.len();
        if e < s + MD_START.len() {
            return Err("CLAUDE.md has Pensieve's end marker before its start marker; Pensieve does not change it".into());
        }
        return Ok(match block {
            Some(b) => format!("{}{b}{}", &text[..s], &text[e..]),
            None => {
                let after = text[e..].strip_prefix('\n').unwrap_or(&text[e..]);
                let mut head = text[..s].to_string();
                if after.is_empty() && head.ends_with("\n\n") {
                    head.pop();
                }
                format!("{head}{after}")
            }
        });
    }
    Ok(match block {
        None => text.to_string(),
        Some(b) if text.is_empty() => format!("{b}\n"),
        Some(b) if text.ends_with('\n') => format!("{text}\n{b}\n"),
        Some(b) => format!("{text}\n\n{b}\n"),
    })
}

fn claude_md_at(f: &Path, backups: &Path, block: Option<&str>) -> Result<&'static str, String> {
    let before = mtime(f);
    let text = match std::fs::read_to_string(f) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if block.is_none() {
                return Ok("no CLAUDE.md");
            }
            String::new()
        }
        Err(e) => return Err(e.to_string()),
    };
    let out = md_edit(&text, block)?;
    if out == text {
        return Ok(if block.is_some() { "memory block already current" } else { "no memory block" });
    }
    backup(f, backups)?;
    write_checked(f, &out, before)?;
    Ok(if block.is_some() { "memory block written" } else { "memory block removed" })
}

fn claude_md(on: bool) -> Result<&'static str, String> {
    if !home().join(".claude").is_dir() {
        return Ok("Claude Code is not installed");
    }
    let block = on.then(|| md_block(auto_memory_value(&claude_settings()) == Some(false)));
    claude_md_at(&claude_md_path(), &backup_dir(), block.as_deref())
}

/// `autoMemoryEnabled` in Claude Code's settings: None when absent.
fn auto_memory_value(settings: &Path) -> Option<bool> {
    std::fs::read_to_string(settings).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["autoMemoryEnabled"].as_bool())
}

/// The settings text with `autoMemoryEnabled` set to `to` (None removes the key).
fn auto_memory_edit(text: &str, to: Option<bool>) -> Result<String, String> {
    let mut v = parse_settings(text)?;
    let o = v.as_object_mut().expect("object");
    match to {
        Some(b) => {
            o.insert("autoMemoryEnabled".into(), json!(b));
        }
        None => {
            o.shift_remove("autoMemoryEnabled");
        }
    }
    json_text(&v, text.is_empty() || text.ends_with('\n'))
}

/// `install --memory` turns Claude auto memory off and records the value it had; uninstall puts that value back,
/// only when Pensieve set it and it is still off.
fn auto_memory_at(settings: &Path, record: &Path, backups: &Path, on: bool) -> Result<String, String> {
    let rec: Value = std::fs::read_to_string(record).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}));
    let before = mtime(settings);
    let text = std::fs::read_to_string(settings).unwrap_or_default();
    let now = auto_memory_value(settings);
    let save_rec = |r: &Value| write(record, &format!("{}\n", serde_json::to_string_pretty(r).unwrap_or_default()));
    if on {
        if now == Some(false) {
            return Ok("auto memory already off".into());
        }
        let out = auto_memory_edit(&text, Some(false))?;
        backup(settings, backups)?;
        save_rec(&json!({"set_auto_memory": true, "prior_auto_memory": now}))?;
        write_checked(settings, &out, before)?;
        return Ok("auto memory off".into());
    }
    if rec["set_auto_memory"] != true {
        return Ok("auto memory left as it is".into());
    }
    let msg = if now == Some(false) {
        let out = auto_memory_edit(&text, rec["prior_auto_memory"].as_bool())?;
        backup(settings, backups)?;
        write_checked(settings, &out, before)?;
        "auto memory restored"
    } else {
        "auto memory was changed after install; left as it is"
    };
    save_rec(&json!({}))?;
    Ok(msg.into())
}

fn auto_memory(on: bool) -> Result<String, String> {
    if !home().join(".claude").is_dir() {
        return Ok("Claude Code is not installed".into());
    }
    auto_memory_at(&claude_settings(), &install_record(), &backup_dir(), on)
}

/// What `install --memory` needs before it turns auto memory off (spec 11). Err names each check that failed.
fn memory_ready(port: u16) -> Result<(), String> {
    let text = std::fs::read_to_string(claude_settings()).unwrap_or_default();
    let hook_on = hook_state(&text, &installed_exe().to_string_lossy(), port) == "on";
    let imported = || crate::memstore::db()
        .and_then(|db| db.read(|c| c.query_row("SELECT COUNT(*) FROM memory_files", [], |r| r.get::<_, i64>(0))).ok())
        .is_some_and(|n| n > 0);
    memory_checks(hook_on, index::memory::HOOK_FLOOR, crate::hook::mode(), imported)
}

fn memory_checks(hook_on: bool, floor: Option<f32>, mode: crate::hook::HookMode, imported: impl Fn() -> bool) -> Result<(), String> {
    let mut failed = Vec::new();
    if !hook_on {
        failed.push("the prompt hook is not installed in Claude Code");
    }
    if floor.is_none() {
        failed.push("the hook's relevance floor is not measured for the embedding model");
    }
    if mode != crate::hook::HookMode::On {
        failed.push("the setting memory_hook is not on");
    }
    if !imported() {
        failed.push("the daemon has not imported the memory files yet");
    }
    if failed.is_empty() { Ok(()) } else { Err(format!("auto memory stays on: {}", failed.join("; "))) }
}

fn report(step: &str, r: Result<impl std::fmt::Display, String>) -> bool {
    match r {
        Ok(m) => {
            let m = m.to_string();
            println!("  {step}{}", if m.is_empty() { String::new() } else { format!(": {m}") });
            true
        }
        Err(e) => {
            eprintln!("  {step}: {e}");
            false
        }
    }
}

/// `memory` (`install --memory`): Pensieve takes over memory, so `autoMemoryEnabled` is set false; refused unless
/// the hook is calibrated and on (spec 11).
pub fn install(port: u16, memory: bool) -> bool {
    println!("Installing Pensieve");
    if !report("program", copy_exe()) {
        return false;
    }
    let mut ok = report("decoder", crate::media::ensure());
    ok &= report("daemon", launch_agent(port, true).map(|_| "starts at login; indexing runs at background priority"));
    ok &= report("MCP", claude_mcp(true));
    ok &= report("MCP", codex_mcp(true));
    ok &= report("skills", skills(true));
    if memory {
        // before the CLAUDE.md block, whose first line says whether auto memory is off
        ok &= report("auto memory", memory_ready(port).and_then(|_| auto_memory(true)));
    }
    ok &= report("CLAUDE.md", claude_md(true));
    ok &= report("prompt hook", claude_hook(true, port));
    println!("Indexing starts now in the background. `pensieve status` shows the progress.");
    ok
}

pub fn uninstall(purge: bool) -> bool {
    println!("Removing Pensieve");
    // the hook entry goes before the program that it runs
    let mut ok = report("auto memory", auto_memory(false));
    ok &= report("prompt hook", claude_hook(false, 0));
    ok &= report("CLAUDE.md", claude_md(false));
    ok &= report("skills", skills(false));
    ok &= report("MCP", codex_mcp(false));
    ok &= report("MCP", claude_mcp(false));
    ok &= report("daemon", launch_agent(0, false).map(|_| "stopped"));
    if purge {
        let d = store::data_dir();
        ok &= report("index", std::fs::remove_dir_all(&d).map(|_| format!("removed {}", d.display())).map_err(|e| e.to_string()));
    } else {
        println!("  The index stays in {}. `pensieve uninstall --purge` removes it.", store::data_dir().display());
    }
    ok
}

pub fn status(port: u16) -> bool {
    let loaded = launchd_allowed() && run("launchctl", &["print", &format!("{}/{LABEL}", domain())]).is_ok();
    println!("daemon: {}", if loaded { "loaded in launchd" } else if plist_path().exists() { "installed, not loaded" } else { "not installed" });
    let answer = crate::http::local(port, "GET", "/status", None, std::time::Duration::from_secs(5));
    match answer.ok().and_then(|r| serde_json::from_str::<Value>(&r.body).ok()) {
        Some(s) if s["opening"] == true => println!("index: opening"),
        Some(s) if s.get("sessions").is_none() => println!("index: counting, ask again in a few seconds"),
        Some(s) => {
            println!("index: {} repos, {} code chunks, {} files, {} sessions", s["repos"], s["code_chunks"], s["files"], s["sessions"]);
            let busy: Vec<&str> = s["busy"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            println!("now: {}", if busy.is_empty() { "idle".to_string() } else { format!("indexing {}", busy.join(", ")) });
            if let Some(d) = s.get("downloading") {
                println!("model download: {} of {} bytes", d["done"], d["total"]);
            }
        }
        None => println!("index: not answering on port {port}"),
    }
    let settings = std::fs::read_to_string(claude_settings()).unwrap_or_default();
    println!("memory hook: entry {}, mode {}, floor {}", hook_state(&settings, &installed_exe().to_string_lossy(), port),
             crate::settings::load()["memory_hook"].as_str().unwrap_or("off"),
             index::memory::HOOK_FLOOR.map_or("not measured (cards are never shown)".to_string(), |f| format!("{f}")));
    println!("auto memory: {}", match auto_memory_value(&claude_settings()) {
        Some(false) => "off",
        Some(true) => "on",
        None => "on (not set)",
    });
    let md = std::fs::read_to_string(claude_md_path()).unwrap_or_default();
    println!("CLAUDE.md memory block: {}", if md.contains(MD_START) { "present" } else { "absent" });
    println!("backups: {}", backup_dir().display());
    if home().join(".claude/hooks/pensieve-gate.sh").exists() {
        println!("0.21 leftover ~/.claude/hooks/pensieve-gate.sh exists, unused; Pensieve does not remove it");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_runs_serve_at_standard_priority() {
        let p = plist(8790);
        assert!(p.contains("<string>serve</string>"));
        assert!(p.contains("<key>ProcessType</key><string>Standard</string>"));
        assert!(!p.contains("LowPriorityIO"));
    }

    const EXE: &str = "/Users/u/.pensieve/bin/pensieve";

    /// A settings.json as Claude Code writes it: three foreign UserPromptSubmit groups, plugin entries, a
    /// foreign `pensieve hook prompt` of another program, and non-ASCII text.
    fn fixture() -> String {
        let v = json!({
            "env": {"NOTE": "café ✓ — naïve"},
            "permissions": {"allow": ["mcp__plugin_x__y"], "deny": []},
            "hooks": {
                "Notification": [{"hooks": [{"type": "command", "command": "/Users/u/.config/iterm2/cc-status"}]}],
                "UserPromptSubmit": [
                    {"hooks": [{"type": "command", "command": "[ -n \"$X\" ] && notify.sh || true"}]},
                    {"hooks": [{"type": "command", "command": "/Users/u/.config/iterm2/cc-status"}]},
                    {"matcher": "*", "hooks": [{"type": "command", "command": "/opt/other/pensieve", "args": ["hook", "prompt", "--port", "8790"]}]}
                ],
                "Stop": [{"hooks": [{"type": "command", "command": "echo stop", "timeout": 10}]}]
            },
            "enabledPlugins": {"a@b": true},
            "theme": "dark"
        });
        format!("{}\n", serde_json::to_string_pretty(&v).unwrap())
    }

    fn ups(text: &str) -> Vec<Value> {
        serde_json::from_str::<Value>(text).unwrap()["hooks"]["UserPromptSubmit"].as_array().cloned().unwrap_or_default()
    }

    #[test]
    fn hook_install_adds_one_group_and_uninstall_restores_bytes() {
        let before = fixture();
        let on = hook_edit(&before, EXE, 8790, true).unwrap().expect("changed");
        let groups = ups(&on);
        assert_eq!(groups.len(), 4);
        assert_eq!(groups[3], json!({"hooks": [{"type": "command", "command": EXE, "args": ["hook", "prompt", "--port", "8790"], "timeout": 1}]}));
        let mut v: Value = serde_json::from_str(&on).unwrap();
        v["hooks"]["UserPromptSubmit"].as_array_mut().unwrap().pop();
        assert_eq!(format!("{}\n", serde_json::to_string_pretty(&v).unwrap()), before);
        assert!(on.contains("café ✓ — naïve"));
        assert_eq!(hook_state(&on, EXE, 8790), "on");
        assert_eq!(hook_edit(&on, EXE, 8790, true).unwrap(), None);
        // the other program's handler stays
        assert_eq!(hook_edit(&on, EXE, 8790, false).unwrap().as_deref(), Some(before.as_str()));
        assert_eq!(hook_edit(&before, EXE, 8790, false).unwrap(), None);
    }

    #[test]
    fn hook_other_port_is_replaced_and_foreign_pensieve_is_kept() {
        let on = hook_edit(&fixture(), EXE, 8790, true).unwrap().unwrap();
        assert_eq!(hook_state(&on, EXE, 9000), "stale");
        let moved = hook_edit(&on, EXE, 9000, true).unwrap().unwrap();
        let groups = ups(&moved);
        assert_eq!(groups.len(), 4);
        assert_eq!(groups[3]["hooks"][0]["args"][3], "9000");
        assert_eq!(groups[2]["hooks"][0]["command"], "/opt/other/pensieve");
        assert_eq!(hook_state(&moved, EXE, 9000), "on");
        let shell = json!({"hooks": {"UserPromptSubmit": [{"hooks": [{"type": "command", "command": format!("'{EXE}' hook prompt --port 8790 2>/dev/null || true")}]}]}});
        let text = format!("{}\n", serde_json::to_string_pretty(&shell).unwrap());
        assert_eq!(hook_edit(&text, EXE, 8790, false).unwrap().as_deref(), Some("{}\n"));
    }

    #[test]
    fn hook_settings_that_cannot_be_written_back_are_refused() {
        assert!(hook_edit("{\"a\": ", EXE, 8790, true).unwrap_err().contains("not valid JSON"));
        assert!(hook_edit("[]\n", EXE, 8790, true).is_err());
        assert!(hook_edit("{\"theme\":\"dark\"}\n", EXE, 8790, true).unwrap_err().contains("layout"));
        assert!(hook_edit("{\n  \"hooks\": 3\n}\n", EXE, 8790, true).is_err());
        let new = hook_edit("", EXE, 8790, true).unwrap().unwrap();
        assert_eq!(ups(&new).len(), 1);
        assert!(new.ends_with("}\n"));
        assert_eq!(hook_edit("", EXE, 8790, false).unwrap(), None);
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("pensieve-install-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn hook_file_step_backs_up_and_keeps_five() {
        let d = temp("hookfile");
        let (f, backups) = (d.join("settings.json"), d.join("backup"));
        std::fs::write(&f, fixture()).unwrap();
        for i in 0..7 {
            claude_hook_at(&f, &backups, EXE, 8790 + (i % 2), true).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        assert_eq!(std::fs::read_dir(&backups).unwrap().count(), BACKUPS_KEPT);
        claude_hook_at(&f, &backups, EXE, 8790, false).unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), fixture());
        assert!(!d.join("settings.pensieve-tmp").exists());
        let text = std::fs::read_to_string(&f).unwrap();
        let old = mtime(&f);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&f, &text).unwrap();
        assert!(write_checked(&f, "{}\n", old).unwrap_err().contains("changed"));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), text);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn claude_md_block_insert_replace_remove() {
        let user = "# Rules\n\nBe brief.\n";
        assert_eq!(md_edit("", Some("b")).unwrap(), "b\n");
        let a = md_edit(user, Some(&md_block(false))).unwrap();
        assert!(a.starts_with(user) && a.ends_with(&format!("{MD_END}\n")));
        assert!(a.contains("the folders of Claude auto memory"));
        let b = md_edit(&a, Some(&md_block(true))).unwrap();
        assert!(b.starts_with(user) && b.contains("Claude auto memory is off.") && !b.contains("the folders of Claude auto memory"));
        assert_eq!(md_edit(&b, Some(&md_block(true))).unwrap(), b);
        assert_eq!(md_edit(&b, None).unwrap(), user);
        assert_eq!(md_edit(user, None).unwrap(), user);
        let mid = format!("{}tail\n", md_edit(user, Some("x")).unwrap().replace('x', &md_block(false)));
        assert!(md_edit(&mid, None).unwrap().ends_with("tail\n"));
        assert!(md_edit(&format!("{user}{MD_START}\n"), None).is_err());
        assert!(md_edit(&format!("{MD_START}\n{MD_END}\n{MD_START}\n{MD_END}\n"), Some("x")).is_err());
        assert!(md_edit(&format!("{MD_END}\n{MD_START}\n"), Some("x")).is_err());
    }

    #[test]
    fn auto_memory_restores_absent_true_and_false() {
        let d = temp("auto");
        let (f, rec, backups) = (d.join("settings.json"), d.join("install.json"), d.join("backup"));
        for prior in [None, Some(true), Some(false)] {
            let mut v = json!({"theme": "dark"});
            if let Some(b) = prior {
                v["autoMemoryEnabled"] = json!(b);
            }
            let text = format!("{}\n", serde_json::to_string_pretty(&v).unwrap());
            std::fs::write(&f, &text).unwrap();
            let _ = std::fs::remove_file(&rec);
            auto_memory_at(&f, &rec, &backups, true).unwrap();
            assert_eq!(auto_memory_value(&f), Some(false));
            auto_memory_at(&f, &rec, &backups, false).unwrap();
            assert_eq!(std::fs::read_to_string(&f).unwrap(), text, "prior {prior:?}");
        }
        // a value the user changed after install stays
        std::fs::write(&f, "{\n  \"theme\": \"dark\"\n}\n").unwrap();
        let _ = std::fs::remove_file(&rec);
        auto_memory_at(&f, &rec, &backups, true).unwrap();
        let on = auto_memory_edit(&std::fs::read_to_string(&f).unwrap(), Some(true)).unwrap();
        std::fs::write(&f, on).unwrap();
        assert!(auto_memory_at(&f, &rec, &backups, false).unwrap().contains("left as it is"));
        assert_eq!(auto_memory_value(&f), Some(true));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn install_memory_is_refused_until_the_hook_is_calibrated_and_on() {
        use crate::hook::HookMode;
        let e = memory_checks(true, None, HookMode::Shadow, || true).unwrap_err();
        assert!(e.contains("floor") && e.contains("memory_hook is not on") && !e.contains("not installed"));
        assert!(memory_checks(false, Some(0.8), HookMode::On, || false).unwrap_err().contains("imported"));
        assert!(memory_checks(true, Some(0.8), HookMode::On, || true).is_ok());
        // this build has no floor, so `install --memory` refuses whatever else holds
        assert!(memory_checks(true, index::memory::HOOK_FLOOR, HookMode::On, || true).is_err());
    }

    #[test]
    fn uninstall_removes_the_hook_before_the_program() {
        let src = include_str!("install.rs");
        let body = &src[src.find("pub fn uninstall").unwrap()..];
        let at = |s: &str| body.find(s).unwrap();
        assert!(at("auto_memory(false)") < at("claude_hook(false") && at("claude_hook(false") < at("launch_agent(0, false)"));
    }
}
