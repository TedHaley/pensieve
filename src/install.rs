//! `install`, `status` and `uninstall`: the LaunchAgent that runs the daemon, the MCP server in each agent, and the
//! skill. These are the only commands that a user runs.

use std::path::{Path, PathBuf};
use std::process::Command;

use regex::Regex;
use serde_json::{Value, json};

const LABEL: &str = "wiki.pond";
const SERVER: &str = "pondwiki";
const SKILLS: [(&str, &str); 3] = [
    ("pondwiki-search", include_str!("../static/integrations/skills/pondwiki-search/SKILL.md")),
    ("pondwiki-thoughts", include_str!("../static/integrations/skills/pondwiki-thoughts/SKILL.md")),
    ("pondwiki-memory", include_str!("../static/integrations/skills/pondwiki-memory/SKILL.md")),
];
const MD_START: &str = "<!-- pondwiki:memory:start -->";
const MD_END: &str = "<!-- pondwiki:memory:end -->";
/// Backups of each file that install changes in ~/.claude, kept per file name.
const BACKUPS_KEPT: usize = 5;
/// The hook's timeout in Claude Code's settings, in seconds: a backstop only, the client's own deadline is 120 ms.
const HOOK_TIMEOUT_S: u64 = 1;
/// A file in each folder that pond.wiki made, so that uninstall removes only its own folders.
const MARK: &str = ".pondwiki";
const TOML_START: &str = "# pondwiki:start";
const TOML_END: &str = "# pondwiki:end";

// The names before the rename to pond.wiki. Install and uninstall find and replace what install made under them.
const LEGACY_LABEL: &str = "tools.pensieve";
const LEGACY_SERVER: &str = "pensieve";
const LEGACY_SKILLS: [&str; 3] = ["pensieve-search", "pensieve-thoughts", "pensieve-memory"];
const LEGACY_MARK: &str = ".pensieve";
const LEGACY_MD_START: &str = "<!-- pensieve:memory:start -->";
const LEGACY_MD_END: &str = "<!-- pensieve:memory:end -->";
const LEGACY_TOML_START: &str = "# pensieve:start";
const LEGACY_TOML_END: &str = "# pensieve:end";
/// Install puts a link of the old program name next to the program, for one release.
const LEGACY_EXE_NAME: &str = "pensieve";

fn home() -> PathBuf {
    store::home()
}

fn plist_path() -> PathBuf {
    home().join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

fn legacy_plist_path() -> PathBuf {
    home().join("Library/LaunchAgents").join(format!("{LEGACY_LABEL}.plist"))
}

/// Install keeps its own copy of the program, so that `cargo clean` or a moved download does not break the
/// LaunchAgent or the agents' MCP entries.
fn installed_exe() -> PathBuf {
    store::data_dir().join("bin/pondwiki")
}

fn legacy_installed_exe() -> PathBuf {
    home().join(store::LEGACY_DATA_DIR).join("bin").join(LEGACY_EXE_NAME)
}

/// The old program path for an installed program path `<home>/.pondwiki/bin/pondwiki`, else None.
fn legacy_exe_of(exe: &str) -> Option<String> {
    exe.strip_suffix(&format!("{}/bin/pondwiki", store::DATA_DIR))
        .map(|home| format!("{home}{}/bin/{LEGACY_EXE_NAME}", store::LEGACY_DATA_DIR))
}

fn exe() -> String {
    let p = installed_exe();
    if p.is_file() {
        return p.to_string_lossy().to_string();
    }
    std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| "pondwiki".into())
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
    let alias = old_name_link(&to)?;
    Ok(format!("{}{alias}", to.display()))
}

/// A link `pensieve` -> `pondwiki` next to the program, for one release after the rename, so that a PATH or a
/// script that names the old program keeps working. It replaces the old program file of before the rename, and the
/// old media helper goes too (install writes pondwiki-media).
fn old_name_link(exe: &Path) -> Result<String, String> {
    let dir = exe.parent().ok_or("no folder")?;
    let link = dir.join(LEGACY_EXE_NAME);
    let target = exe.file_name().ok_or("no file name")?;
    if std::fs::read_link(&link).ok().as_deref() != Some(Path::new(target)) {
        if link.exists() || link.is_symlink() {
            std::fs::remove_file(&link).map_err(|e| format!("{}: {e}", link.display()))?;
        }
        std::os::unix::fs::symlink(target, &link).map_err(|e| format!("{}: {e}", link.display()))?;
    }
    let old_media = dir.join("pensieve-media");
    if old_media.is_file() {
        let _ = std::fs::remove_file(&old_media);
    }
    Ok(format!("; {} links to it until the next release", link.display()))
}

/// The folders where install can put the command link, best first. Homebrew's folder and /usr/local/bin are on
/// the PATH of a terminal on most Macs, and a user can write to them on some. `~/.local/bin` is the fallback: it
/// goes first when the PATH of this process names it.
fn command_dirs() -> Vec<PathBuf> {
    let local = home().join(".local/bin");
    let on_path = std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d == local));
    let mut dirs = vec![PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin"), local.clone()];
    if on_path {
        dirs.insert(0, local);
    }
    dirs
}

/// Links `pondwiki` to the program in the first folder of `dirs` that takes it, so that a terminal finds the
/// command. The last folder is made if it is absent. A file that is not a link to the program is not replaced.
fn command_link(dirs: &[PathBuf], exe: &Path) -> Result<PathBuf, String> {
    let name = exe.file_name().ok_or("no file name")?;
    for (i, dir) in dirs.iter().enumerate() {
        let link = dir.join(name);
        if std::fs::read_link(&link).ok().as_deref() == Some(exe) {
            return Ok(link);
        }
        if link.exists() || link.is_symlink() {
            continue;
        }
        if i + 1 == dirs.len() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::os::unix::fs::symlink(exe, &link).is_ok() {
            return Ok(link);
        }
    }
    Err(format!("no folder took the link; type {}", exe.display()))
}

fn command_unlink(dirs: &[PathBuf], exe: &Path) -> usize {
    let name = exe.file_name().unwrap_or_default();
    let links = dirs.iter().map(|d| d.join(name)).filter(|l| std::fs::read_link(l).ok().as_deref() == Some(exe));
    links.filter(|l| std::fs::remove_file(l).is_ok()).count()
}

fn command(on: bool) -> Result<String, String> {
    let (dirs, exe) = (command_dirs(), installed_exe());
    if !on {
        return Ok(format!("removed {} link(s)", command_unlink(&dirs, &exe)));
    }
    let link = command_link(&dirs, &exe)?;
    let dir = link.parent().unwrap_or(Path::new(""));
    let shown = std::env::var_os("PATH").is_none_or(|p| std::env::split_paths(&p).any(|d| d == dir));
    let note = if shown || !dir.starts_with(home()) { "" } else { "; add ~/.local/bin to your PATH to type `pondwiki`" };
    Ok(format!("{}{note}", link.display()))
}

/// With NO_LAUNCHD set, install writes the files but does not load the LaunchAgent.
fn launchd_allowed() -> bool {
    store::env("NO_LAUNCHD").is_none()
}

/// Stop and remove the LaunchAgent of before the rename (tools.pensieve), then move ~/.pensieve to ~/.pondwiki and
/// leave a link at the old path. The old daemon must stop first: it holds the index open.
fn migrate() -> Result<String, String> {
    let mut done = Vec::new();
    let p = legacy_plist_path();
    if p.exists() {
        if launchd_allowed() {
            stop_service(LEGACY_LABEL);
        }
        std::fs::remove_file(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        done.push(format!("stopped and removed the old LaunchAgent {LEGACY_LABEL}"));
    }
    match store::migrate_default_data_dir()? {
        store::Migration::Moved => done.push(format!("moved ~/{} to ~/{}; ~/{} links to it until the next release",
                                                     store::LEGACY_DATA_DIR, store::DATA_DIR, store::LEGACY_DATA_DIR)),
        store::Migration::BothExist => done.push(format!("~/{} and ~/{} both exist; ~/{} is used and ~/{} stays as it is",
                                                         store::LEGACY_DATA_DIR, store::DATA_DIR, store::DATA_DIR, store::LEGACY_DATA_DIR)),
        store::Migration::NotNeeded => {}
    }
    Ok(if done.is_empty() { "nothing to move".into() } else { done.join("; ") })
}

fn stop_service(label: &str) {
    let service = format!("{}/{label}", domain());
    let _ = run("launchctl", &["bootout", &service]);
    // launchd refuses a bootstrap while the old daemon stops
    for _ in 0..50 {
        if run("launchctl", &["print", &service]).is_err() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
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
    plist_text(&exe(), &store::data_dir().join("serve.log"), port)
}

fn plist_text(exe: &str, log: &Path, port: u16) -> String {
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
"#, esc(exe), esc(&log.to_string_lossy()), esc(&log.to_string_lossy()))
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
    let tmp = f.with_extension("pondwiki-tmp");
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
        stop_service(LABEL);
    }
    if !on {
        for f in [p, legacy_plist_path()] {
            if f.exists() {
                if launchd_allowed() && f != plist_path() {
                    stop_service(LEGACY_LABEL);
                }
                std::fs::remove_file(&f).map_err(|e| e.to_string())?;
            }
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

/// Claude Code, through its CLI, which owns ~/.claude.json. A server named pondwiki that runs another program
/// stays: pond.wiki does not change what it did not add.
fn claude_mcp(on: bool) -> Result<String, String> {
    let Some(claude) = which("claude") else { return Ok("Claude Code is not installed".into()) };
    let old = claude_mcp_legacy(&claude);
    claude_mcp_server(&claude, on).map(|m| format!("{m}{old}"))
}

/// The server named pensieve of before the rename goes when it runs our old program path (or this program); another
/// program's server of that name stays.
fn claude_mcp_legacy(claude: &str) -> String {
    let Ok(have) = run(claude, &["mcp", "get", LEGACY_SERVER]) else { return String::new() };
    if !have.contains(&*legacy_installed_exe().to_string_lossy()) && !have.contains(&exe()) {
        return format!("; the MCP server {LEGACY_SERVER} runs another program and stays");
    }
    match run(claude, &["mcp", "remove", "--scope", "user", LEGACY_SERVER]) {
        Ok(_) => format!("; removed the old server {LEGACY_SERVER}"),
        Err(e) => format!("; the old server {LEGACY_SERVER} was not removed: {e}"),
    }
}

fn claude_mcp_server(claude: &str, on: bool) -> Result<&'static str, String> {
    let claude = claude.to_string();
    let have = run(&claude, &["mcp", "get", SERVER]).ok();
    let ours = have.as_deref().is_some_and(|t| t.contains(&exe()));
    if have.is_some() && !ours {
        return Err(format!("Claude Code has an MCP server named {SERVER} that pond.wiki did not add; remove it with `claude mcp remove --scope user {SERVER}` and run install again"));
    }
    if on && !ours {
        run(&claude, &["mcp", "add", "--scope", "user", SERVER, "--", &exe(), "mcp"])?;
    } else if !on && ours {
        run(&claude, &["mcp", "remove", "--scope", "user", SERVER])?;
    }
    Ok(if on { "added to Claude Code" } else { "removed from Claude Code" })
}

/// Codex reads ~/.codex/config.toml. pond.wiki's block sits between two marker lines.
fn codex_mcp(on: bool) -> Result<&'static str, String> {
    let dir = home().join(".codex");
    if !dir.is_dir() {
        return Ok("Codex is not installed");
    }
    let f = dir.join("config.toml");
    let text = std::fs::read_to_string(&f).unwrap_or_default();
    let out = codex_edit(&text, &exe(), on).map_err(|e| format!("{}: {e}", f.display()))?;
    if out != text {
        write(&f, &out)?;
    }
    Ok(if on { "added to Codex" } else { "removed from Codex" })
}

/// The config text without our block, and without the `[mcp_servers.pensieve]` block that install wrote between
/// `# pensieve:start` and `# pensieve:end` before the rename; with `on`, our block at the end.
fn codex_edit(text: &str, exe: &str, on: bool) -> Result<String, String> {
    let mut rest = text.to_string();
    for (start, end) in [(TOML_START, TOML_END), (LEGACY_TOML_START, LEGACY_TOML_END)] {
        let block_re = Regex::new(&format!(r"(?s)\n*{}.*?{}\n?", regex::escape(start), regex::escape(end))).map_err(|e| e.to_string())?;
        rest = block_re.replace_all(&rest, "\n").to_string();
    }
    let rest = rest.trim_matches('\n').to_string();
    let theirs = Regex::new(&format!(r"(?m)^\s*\[mcp_servers\.{SERVER}\]")).map_err(|e| e.to_string())?.is_match(&rest);
    if theirs {
        return Err(format!("it has an MCP server named {SERVER} that pond.wiki did not add"));
    }
    let block = format!("{TOML_START}\n[mcp_servers.{SERVER}]\ncommand = {}\nargs = [\"mcp\"]\n{TOML_END}\n", json!(exe));
    Ok(if on { format!("{}{block}", if rest.is_empty() { String::new() } else { format!("{rest}\n\n") }) }
       else if rest.is_empty() { String::new() } else { format!("{rest}\n") })
}

fn skills_dir() -> PathBuf {
    home().join(".agents/skills")
}

/// Agents that read only their own skills folder get a link to the shared copy.
fn skill_links(name: &str) -> Vec<PathBuf> {
    skill_link_dirs().into_iter().map(|d| d.join(name)).collect()
}

fn skill_link_dirs() -> Vec<PathBuf> {
    [home().join(".claude/skills"), home().join(".codex/skills")].into_iter()
        .filter(|d| d.parent().is_some_and(Path::is_dir)).collect()
}

fn skills(on: bool) -> Result<String, String> {
    let old = remove_legacy_skills(&skills_dir(), &skill_link_dirs());
    for (name, text) in SKILLS {
        skill(name, text, on)?;
    }
    let msg = if on { SKILLS.map(|s| s.0).join(", ") } else { "removed".into() };
    Ok(if old.is_empty() { msg } else { format!("{msg}; removed the old {}", old.join(", ")) })
}

/// Remove the pensieve-* skill folders that install made before the rename (they hold the old mark file), and the
/// links to them in `link_dirs`. A folder without the mark, or a link to another place, stays.
fn remove_legacy_skills(skills: &Path, link_dirs: &[PathBuf]) -> Vec<String> {
    let mut removed = Vec::new();
    for name in LEGACY_SKILLS {
        let d = skills.join(name);
        let ours = |p: &Path| p.join(LEGACY_MARK).is_file() || p.join(MARK).is_file();
        for link in link_dirs.iter().map(|l| l.join(name)) {
            if link.is_symlink() {
                if std::fs::read_link(&link).is_ok_and(|t| t == d) {
                    let _ = std::fs::remove_file(&link);
                }
            } else if ours(&link) {
                let _ = std::fs::remove_dir_all(&link);
            }
        }
        if !d.is_symlink() && ours(&d) && std::fs::remove_dir_all(&d).is_ok() {
            removed.push(name.to_string());
        }
    }
    removed
}

fn skill(name: &str, text: &str, on: bool) -> Result<(), String> {
    let d = skills_dir().join(name);
    if d.exists() && !d.join(MARK).exists() {
        return Err(format!("{} exists and pond.wiki did not make it; leaving it alone", d.display()));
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
    std::fs::write(d.join(MARK), "pond.wiki made this folder. `pondwiki uninstall` removes it.\n").map_err(|e| e.to_string())?;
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
    let tmp = f.with_extension("pondwiki-tmp");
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

/// A handler that pond.wiki added: it runs this exact program with `hook prompt`, in exec form or as the fallback
/// shell string that starts with the quoted program, or the same program at its path before the rename
/// (~/.pensieve/bin/pensieve). A handler of another program named pondwiki is not ours.
fn is_ours(h: &Value, exe: &str) -> bool {
    is_ours_exact(h, exe) || legacy_exe_of(exe).is_some_and(|old| is_ours_exact(h, &old))
}

/// A handler that runs exactly `exe` with `hook prompt`.
fn is_ours_exact(h: &Value, exe: &str) -> bool {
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
    let v: Value = serde_json::from_str(text).map_err(|e| format!("settings.json is not valid JSON ({e}); pond.wiki does not change it"))?;
    if !v.is_object() {
        return Err("settings.json is not a JSON object; pond.wiki does not change it".into());
    }
    if json_text(&v, text.ends_with('\n'))? != text {
        return Err("settings.json is not in the layout that Claude Code writes (2-space JSON), so a change would rewrite \
                    lines that are not pond.wiki's; pond.wiki does not change it".into());
    }
    Ok(v)
}

/// The settings text with our hook handler added (`on`) or removed. None: no change. Only our handlers are removed;
/// a group, an event or `hooks` goes only when our handler was the last thing in it.
fn hook_edit(text: &str, exe: &str, port: u16, on: bool) -> Result<Option<String>, String> {
    let mut v = parse_settings(text)?;
    if v.get("hooks").is_some_and(|h| !h.is_object()) {
        return Err("settings.json has a `hooks` value that is not an object; pond.wiki does not change it".into());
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
/// `pondwiki hook prompt` handler of another program), off.
fn hook_state(text: &str, exe: &str, port: u16) -> &'static str {
    let Ok(v) = serde_json::from_str::<Value>(if text.trim().is_empty() { "{}" } else { text }) else { return "unreadable" };
    let hs = handlers(&v);
    if hs.iter().any(|(e, h)| *e == "UserPromptSubmit" && is_ours_exact(h, exe) && hook_port(h) == Some(port)) {
        return "on";
    }
    let other = |h: &Value| {
        let args: Vec<&str> = h["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        h["command"].as_str().is_some_and(|c| ["pondwiki", LEGACY_EXE_NAME].iter()
            .any(|n| c.ends_with(&format!("/{n}")) || c.contains(&format!("/{n}' hook prompt"))))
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
        Ok(b) => String::from_utf8(b).map_err(|_| "settings.json is not UTF-8; pond.wiki does not change it".to_string())?,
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
        "Claude auto memory is off. pond.wiki keeps memories in ~/.claude/projects/*/memory."
    } else {
        "pond.wiki keeps memories in ~/.claude/projects/*/memory, the folders of Claude auto memory."
    };
    format!("{MD_START}
## Memory (pond.wiki)
{first}
- At the start of a task in a repo, call the pondwiki `memory` tool with the topic (or with no arguments for this repo's list).
- Cards titled \"pond.wiki memories that may apply\" can come with a prompt. They are saved notes and can be stale. Read the file before you rely on details. Check PR and ticket state with gh.
- Save with `remember`, not with Write, Edit or Bash. Save when the user corrects you or states a preference, confirms an approach, makes a decision, or gives a project fact or reference you will need again. Use absolute dates.
- Do not save what the code or git history shows, details of only this conversation, or secrets.
- If `remember` says a similar memory exists, update that one (pass its id). Use `forget` with a reason for a wrong memory.
- When you stop or hand off work, call `record_state` with status, next step and blocker.
- Details: skill pondwiki-memory.
{MD_END}")
}

/// The CLAUDE.md text with our block put in or replaced (Some) or taken out (None). Only the text between the
/// markers changes; unbalanced or repeated markers are an error.
fn md_edit(text: &str, block: Option<&str>) -> Result<String, String> {
    // A block that install wrote before the rename to pond.wiki has pensieve markers.
    let renamed = text.replace(LEGACY_MD_START, MD_START).replace(LEGACY_MD_END, MD_END);
    let text = renamed.as_str();
    let (starts, ends) = (text.matches(MD_START).count(), text.matches(MD_END).count());
    if starts > 1 || ends > 1 || starts != ends {
        return Err(format!("CLAUDE.md has {starts} `{MD_START}` and {ends} `{MD_END}` lines; fix them by hand, pond.wiki does not change it"));
    }
    if starts == 1 {
        let s = text.find(MD_START).expect("found");
        let e = text.find(MD_END).expect("found") + MD_END.len();
        if e < s + MD_START.len() {
            return Err("CLAUDE.md has pond.wiki's end marker before its start marker; pond.wiki does not change it".into());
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
/// only when pond.wiki set it and it is still off.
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

/// `memory` (`install --memory`): pond.wiki takes over memory, so `autoMemoryEnabled` is set false; refused unless
/// the hook is calibrated and on (spec 11).
pub fn install(port: u16, memory: bool) -> bool {
    println!("Installing pond.wiki");
    if !report("data folder", migrate()) {
        return false;
    }
    if !report("program", copy_exe()) {
        return false;
    }
    let mut ok = report("decoder", crate::media::ensure());
    ok &= report("command", command(true));
    ok &= report("daemon",launch_agent(port, true).map(|_| "starts at login; indexing runs at background priority"));
    ok &= report("MCP", claude_mcp(true));
    ok &= report("MCP", codex_mcp(true));
    ok &= report("skills", skills(true));
    if memory {
        // before the CLAUDE.md block, whose first line says whether auto memory is off
        ok &= report("auto memory", memory_ready(port).and_then(|_| auto_memory(true)));
    }
    ok &= report("CLAUDE.md", claude_md(true));
    ok &= report("prompt hook", claude_hook(true, port));
    println!("Indexing starts now in the background. `pondwiki status` shows the progress.");
    println!("Next: start a new Claude Code or Codex session. A session that is open now does not have the tools.");
    ok
}

pub fn uninstall(purge: bool) -> bool {
    println!("Removing pond.wiki");
    // the hook entry goes before the program that it runs
    let mut ok = report("auto memory", auto_memory(false));
    ok &= report("prompt hook", claude_hook(false, 0));
    ok &= report("CLAUDE.md", claude_md(false));
    ok &= report("skills", skills(false));
    ok &= report("MCP", codex_mcp(false));
    ok &= report("MCP", claude_mcp(false));
    ok &= report("daemon", launch_agent(0, false).map(|_| "stopped"));
    ok &= report("command", command(false));
    if purge {
        let d = store::data_dir();
        ok &= report("index", std::fs::remove_dir_all(&d).map(|_| format!("removed {}", d.display())).map_err(|e| e.to_string()));
    } else {
        println!("  The index stays in {}. `pondwiki uninstall --purge` removes it.", store::data_dir().display());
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
    println!("CLAUDE.md memory block: {}", if md.contains(MD_START) { "present" } else if md.contains(LEGACY_MD_START) {
        "present with the old pensieve markers; install replaces it" } else { "absent" });
    if legacy_plist_path().exists() {
        println!("old LaunchAgent {LEGACY_LABEL} is installed; `pondwiki install` replaces it");
    }
    println!("backups: {}", backup_dir().display());
    if home().join(".claude/hooks/pensieve-gate.sh").exists() {
        println!("0.21 leftover ~/.claude/hooks/pensieve-gate.sh exists, unused; pond.wiki does not remove it");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_runs_serve_at_standard_priority() {
        let p = plist_text(EXE, Path::new("/Users/u/.pondwiki/serve.log"), 8790);
        assert!(p.contains("<string>serve</string>"));
        assert!(p.contains("<key>ProcessType</key><string>Standard</string>"));
        assert!(!p.contains("LowPriorityIO"));
    }

    const EXE: &str = "/Users/u/.pondwiki/bin/pondwiki";

    /// A settings.json as Claude Code writes it: three foreign UserPromptSubmit groups, plugin entries, a
    /// foreign `pondwiki hook prompt` of another program, and non-ASCII text.
    fn fixture() -> String {
        let v = json!({
            "env": {"NOTE": "café ✓ — naïve"},
            "permissions": {"allow": ["mcp__plugin_x__y"], "deny": []},
            "hooks": {
                "Notification": [{"hooks": [{"type": "command", "command": "/Users/u/.config/iterm2/cc-status"}]}],
                "UserPromptSubmit": [
                    {"hooks": [{"type": "command", "command": "[ -n \"$X\" ] && notify.sh || true"}]},
                    {"hooks": [{"type": "command", "command": "/Users/u/.config/iterm2/cc-status"}]},
                    {"matcher": "*", "hooks": [{"type": "command", "command": "/opt/other/pondwiki", "args": ["hook", "prompt", "--port", "8790"]}]}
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
    fn hook_other_port_is_replaced_and_foreign_pondwiki_is_kept() {
        let on = hook_edit(&fixture(), EXE, 8790, true).unwrap().unwrap();
        assert_eq!(hook_state(&on, EXE, 9000), "stale");
        let moved = hook_edit(&on, EXE, 9000, true).unwrap().unwrap();
        let groups = ups(&moved);
        assert_eq!(groups.len(), 4);
        assert_eq!(groups[3]["hooks"][0]["args"][3], "9000");
        assert_eq!(groups[2]["hooks"][0]["command"], "/opt/other/pondwiki");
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

    #[test]
    fn command_link_takes_the_first_free_folder_and_unlink_removes_only_its_own() {
        let d = temp("command");
        let exe = d.join("data/bin/pondwiki");
        let (taken, free, last) = (d.join("taken"), d.join("free"), d.join("made/bin"));
        std::fs::create_dir_all(&taken).unwrap();
        std::fs::create_dir_all(&free).unwrap();
        std::fs::write(taken.join("pondwiki"), "another program").unwrap();
        let dirs = [d.join("absent"), taken.clone(), free.clone(), last.clone()];
        assert_eq!(command_link(&dirs, &exe).unwrap(), free.join("pondwiki"));
        assert_eq!(command_link(&dirs, &exe).unwrap(), free.join("pondwiki"));
        assert_eq!(command_link(&[d.join("absent"), last.clone()], &exe).unwrap(), last.join("pondwiki"));
        assert_eq!(command_unlink(&dirs, &exe), 2);
        assert_eq!(std::fs::read_to_string(taken.join("pondwiki")).unwrap(), "another program");
        assert!(!free.join("pondwiki").is_symlink());
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("pondwiki-install-{name}-{}", std::process::id()));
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
        assert!(!d.join("settings.pondwiki-tmp").exists());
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

    const OLD_EXE: &str = "/Users/u/.pensieve/bin/pensieve";

    #[test]
    fn legacy_exe_is_the_old_path_of_the_installed_program() {
        assert_eq!(legacy_exe_of(EXE).as_deref(), Some(OLD_EXE));
        assert_eq!(legacy_exe_of("/opt/other/pondwiki"), None);
    }

    #[test]
    fn hook_of_the_old_program_path_is_replaced() {
        let old = json!({"hooks": {"UserPromptSubmit": [{"hooks": [hook_handler(OLD_EXE, 8790)]}]}});
        let text = format!("{}\n", serde_json::to_string_pretty(&old).unwrap());
        assert_eq!(hook_state(&text, EXE, 8790), "stale");
        let on = hook_edit(&text, EXE, 8790, true).unwrap().unwrap();
        let groups = ups(&on);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["hooks"][0]["command"], EXE);
        assert_eq!(hook_state(&on, EXE, 8790), "on");
        assert_eq!(hook_edit(&text, EXE, 8790, false).unwrap().as_deref(), Some("{}\n"));
        // another program named pensieve is not ours
        let foreign = json!({"hooks": {"UserPromptSubmit": [{"hooks": [hook_handler("/opt/other/pensieve", 8790)]}]}});
        let text = format!("{}\n", serde_json::to_string_pretty(&foreign).unwrap());
        assert_eq!(hook_state(&text, EXE, 8790), "stale");
        assert_eq!(hook_edit(&text, EXE, 8790, false).unwrap(), None);
    }

    #[test]
    fn codex_block_of_the_old_name_is_replaced() {
        let user = "model = \"o3\"\n\n[mcp_servers.other]\ncommand = \"x\"\n";
        let old = format!("{user}\n{LEGACY_TOML_START}\n[mcp_servers.pensieve]\ncommand = \"{OLD_EXE}\"\nargs = [\"mcp\"]\n{LEGACY_TOML_END}\n");
        let on = codex_edit(&old, EXE, true).unwrap();
        assert!(!on.contains("pensieve"), "{on}");
        assert!(on.starts_with(user) && on.contains(&format!("{TOML_START}\n[mcp_servers.pondwiki]\ncommand = \"{EXE}\"")));
        assert_eq!(codex_edit(&on, EXE, true).unwrap(), on);
        assert_eq!(codex_edit(&old, EXE, false).unwrap(), user);
        assert_eq!(codex_edit(&on, EXE, false).unwrap(), user);
        // a server named pondwiki that install did not write is refused
        assert!(codex_edit("[mcp_servers.pondwiki]\ncommand = \"y\"\n", EXE, true).is_err());
    }

    #[test]
    fn claude_md_block_of_the_old_name_is_replaced() {
        let user = "# Rules\n\nBe brief.\n";
        let old = format!("{user}\n{LEGACY_MD_START}\n## Memory (Pensieve)\nold text\n{LEGACY_MD_END}\n");
        let new = md_edit(&old, Some(&md_block(false))).unwrap();
        assert!(new.starts_with(user) && new.contains(MD_START) && new.contains(MD_END));
        assert!(!new.contains("pensieve") && !new.contains("old text"), "{new}");
        assert_eq!(md_edit(&old, None).unwrap(), user);
    }

    #[test]
    fn old_skills_go_only_when_install_made_them() {
        let d = temp("legacy-skills");
        let (skills, links) = (d.join(".agents/skills"), d.join(".claude/skills"));
        std::fs::create_dir_all(&links).unwrap();
        for name in LEGACY_SKILLS {
            std::fs::create_dir_all(skills.join(name)).unwrap();
            std::fs::write(skills.join(name).join("SKILL.md"), "x").unwrap();
        }
        std::fs::write(skills.join("pensieve-search").join(LEGACY_MARK), "").unwrap();
        std::fs::write(skills.join("pensieve-memory").join(LEGACY_MARK), "").unwrap();
        std::os::unix::fs::symlink(skills.join("pensieve-search"), links.join("pensieve-search")).unwrap();
        std::os::unix::fs::symlink(d.join("elsewhere"), links.join("pensieve-memory")).unwrap();
        let removed = remove_legacy_skills(&skills, std::slice::from_ref(&links));
        assert_eq!(removed, ["pensieve-search", "pensieve-memory"]);
        assert!(!skills.join("pensieve-search").exists() && !links.join("pensieve-search").is_symlink());
        // no mark file: someone else's folder
        assert!(skills.join("pensieve-thoughts/SKILL.md").is_file());
        // a link to another place stays
        assert!(links.join("pensieve-memory").is_symlink());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn old_program_name_is_a_link_to_the_program() {
        let d = temp("old-name");
        let exe = d.join("pondwiki");
        std::fs::write(&exe, "new").unwrap();
        std::fs::write(d.join("pensieve"), "old program").unwrap();
        std::fs::write(d.join("pensieve-media"), "old helper").unwrap();
        old_name_link(&exe).unwrap();
        assert_eq!(std::fs::read_link(d.join("pensieve")).unwrap(), Path::new("pondwiki"));
        assert_eq!(std::fs::read_to_string(d.join("pensieve")).unwrap(), "new");
        assert!(!d.join("pensieve-media").exists());
        old_name_link(&exe).unwrap();
        assert_eq!(std::fs::read_link(d.join("pensieve")).unwrap(), Path::new("pondwiki"));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
