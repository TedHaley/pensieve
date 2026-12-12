//! Project families: which repo a path or a Claude Code project folder belongs to, so that every worktree and every
//! clone of one repo shares one set of memories.
//!
//! The key of a path is the normalized URL of its repo's `origin` remote (`github.com/owner/repo`), or the main
//! worktree root when the repo has no remote. It is found by reading git's files only, never by running git: walk up
//! to `.git`; a `.git` file names the worktree's git folder, whose `commondir` names the shared one; its `config`
//! holds the remote. A path that is in no repo has no key.
//!
//! A memory folder's family adds one rule: the folder of the home directory is `HOME`. Other folders that are in no
//! repo (the Desktop) have no family, which ranking treats as neutral.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// The family of the home directory's memory folder: memories for every repo.
pub const HOME: &str = "HOME";
/// A key is read from disk again after this long.
const CACHE_AGE: Duration = Duration::from_secs(600);
const CACHE_MAX: usize = 256;

/// path -> (when it was read, its key)
type Cache = HashMap<PathBuf, (Instant, Option<String>)>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

/// The git folders of the checkout that holds `path`: (its own git folder, the common git folder that all its
/// worktrees share). None when no folder above `path` has a `.git`.
pub fn git_dirs(path: &Path) -> Option<(PathBuf, PathBuf)> {
    for dir in path.ancestors() {
        let dot = dir.join(".git");
        let gitdir = if dot.is_dir() {
            dot
        } else if dot.is_file() {
            let text = std::fs::read_to_string(&dot).ok()?;
            let target = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
            let p = Path::new(target);
            if p.is_absolute() { p.to_path_buf() } else { dir.join(p) }
        } else {
            continue;
        };
        let common = match std::fs::read_to_string(gitdir.join("commondir")) {
            Ok(c) => {
                let c = c.trim();
                let p = Path::new(c);
                let p = if p.is_absolute() { p.to_path_buf() } else { gitdir.join(p) };
                p.canonicalize().unwrap_or(p)
            }
            Err(_) => gitdir.clone(),
        };
        return Some((gitdir, common));
    }
    None
}

/// The folder of the main worktree: the parent of the common git folder.
pub fn main_root(path: &Path) -> Option<PathBuf> {
    let (_, common) = git_dirs(path)?;
    let common = common.canonicalize().unwrap_or(common);
    if common.file_name().is_some_and(|n| n == ".git") { common.parent().map(Path::to_path_buf) } else { Some(common) }
}

/// The `url` of `[remote "origin"]` in a git config file.
fn origin_url(config: &str) -> Option<String> {
    let mut inside = false;
    for line in config.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            inside = l.trim_start_matches('[').trim_end_matches(']').split_whitespace().collect::<Vec<_>>() == ["remote", "\"origin\""];
            continue;
        }
        if inside && let Some((k, v)) = l.split_once('=') && k.trim() == "url" && !v.trim().is_empty() {
            return Some(v.trim().to_string());
        }
    }
    None
}

/// A remote URL as a key: lowercase, no scheme, no user, no port, no `.git`; `host:owner/repo` as
/// `host/owner/repo`. So the SSH and the HTTPS URL of one repo give the same key.
pub fn normalize_url(url: &str) -> String {
    let mut u = url.trim().to_lowercase();
    let had_scheme = match u.find("://") {
        Some(i) => {
            u = u[i + 3..].to_string();
            true
        }
        None => false,
    };
    let slash = u.find('/').unwrap_or(u.len());
    if let Some(at) = u[..slash].rfind('@') {
        u = u[at + 1..].to_string();
    }
    let slash = u.find('/').unwrap_or(u.len());
    if let Some(colon) = u[..slash].find(':') {
        let rest = &u[colon + 1..];
        // ssh://host:22/owner/repo carries a port; host:owner/repo is the scp form
        if had_scheme && rest[..rest.find('/').unwrap_or(rest.len())].chars().all(|c| c.is_ascii_digit()) {
            u = format!("{}{}", &u[..colon], &rest[rest.find('/').unwrap_or(rest.len())..]);
        } else {
            u = format!("{}/{}", &u[..colon], rest);
        }
    }
    let u = u.trim_end_matches('/');
    let u = u.strip_suffix(".git").unwrap_or(u);
    u.trim_end_matches('/').to_string()
}

/// The normalized `origin` URL (`host/owner/repo`) of the repo that holds `path`, read from disk. None when `path` is
/// in no repo or its repo has no `origin` remote.
pub fn remote_key(path: &Path) -> Option<String> {
    let (_, common) = git_dirs(path)?;
    std::fs::read_to_string(common.join("config")).ok().as_deref().and_then(origin_url).map(|u| normalize_url(&u))
}

/// The family key of `path`, read from disk (see the module doc).
pub fn key_uncached(path: &Path) -> Option<String> {
    let (_, common) = git_dirs(path)?;
    if let Some(url) = std::fs::read_to_string(common.join("config")).ok().as_deref().and_then(origin_url) {
        return Some(normalize_url(&url));
    }
    main_root(path).map(|p| p.to_string_lossy().into_owned())
}

/// The family key of `path`, cached for CACHE_AGE.
pub fn key(path: &Path) -> Option<String> {
    let now = Instant::now();
    if let Some((at, k)) = CACHE.lock().ok().and_then(|c| c.get(path).cloned()) && now.duration_since(at) < CACHE_AGE {
        return k;
    }
    let k = key_uncached(path);
    if let Ok(mut c) = CACHE.lock() {
        if c.len() >= CACHE_MAX && let Some(old) = c.iter().min_by_key(|(_, (t, _))| *t).map(|(p, _)| p.clone()) {
            c.remove(&old);
        }
        c.insert(path.to_path_buf(), (now, k.clone()));
    }
    k
}

/// The branch checked out at `path`, from its git folder's HEAD. None when detached or not in a repo.
pub fn branch(path: &Path) -> Option<String> {
    let (gitdir, _) = git_dirs(path)?;
    let head = std::fs::read_to_string(gitdir.join("HEAD")).ok()?;
    head.trim().strip_prefix("ref: refs/heads/").map(String::from)
}

/// Claude Code's name for the project folder of `path`: every character that is not an ASCII letter or digit
/// becomes `-`.
pub fn encode(path: &str) -> String {
    path.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// The family of a Claude Code project folder (`~/.claude/projects/<name>`, the parent of its `memory/`): `HOME`
/// for the home directory's folder; else the key of the path that the folder name decodes to, when it exists; else
/// the key of the working folder of its transcripts. None for a folder that is in no repo.
pub fn of_folder(folder: &Path, home: &Path) -> Option<String> {
    let name = folder.file_name()?.to_string_lossy().into_owned();
    if name == encode(&home.to_string_lossy()) {
        return Some(HOME.into());
    }
    let decoded = crate::parsers::decode(&name);
    if !decoded.is_empty() {
        return key(Path::new(&decoded));
    }
    let cwd = crate::parsers::project_of(folder);
    if cwd.is_empty() { None } else { key(Path::new(&cwd)) }
}

/// A memory folder that `remember` can write to: its name (`-Users-me-app`), family and live memories.
#[derive(Debug, Clone)]
pub struct FolderInfo {
    pub name: String,
    pub family: Option<String>,
    pub live: usize,
}

/// The project folder name that `remember` writes to (spec 4.1), the first rule that applies:
/// 1. `global` (scope global, or a memory of type user): the home directory's folder;
/// 2. the family K of `path` (the `project` argument, else the session's or the connection's folder);
/// 3. folders of family K exist: the one with the most live memories (then the first by name);
/// 4. K but no folder: Claude Code's name for the main worktree root;
/// 5. no K: Claude Code's name for `path`.
///
/// None only when there is no path and the memory is not global.
pub fn write_folder(global: bool, path: Option<&Path>, folders: &[FolderInfo], home: &Path) -> Option<String> {
    if global {
        return Some(encode(&home.to_string_lossy()));
    }
    let p = path?;
    let Some(k) = key(p) else { return Some(encode(&p.to_string_lossy())) };
    let best = folders.iter().filter(|f| f.family.as_deref() == Some(k.as_str()))
        .max_by(|a, b| a.live.cmp(&b.live).then(b.name.cmp(&a.name)));
    if let Some(f) = best {
        return Some(f.name.clone());
    }
    let root = main_root(p).unwrap_or_else(|| p.to_path_buf());
    Some(encode(&root.to_string_lossy()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        // /tmp, not $TMPDIR: a Claude Code folder name cannot be decoded back to a path that has `_` in it
        let d = PathBuf::from("/tmp").canonicalize_or_self().join(format!("pondwiki-family-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    trait Canon {
        fn canonicalize_or_self(self) -> PathBuf;
    }
    impl Canon for PathBuf {
        fn canonicalize_or_self(self) -> PathBuf {
            let _ = std::fs::create_dir_all(&self);
            self.canonicalize().unwrap_or(self)
        }
    }

    /// A main checkout at `root` with a `.git` folder, its config (with `remote`, when given) and HEAD.
    fn repo(root: &Path, remote: Option<&str>, branch: &str) {
        let g = root.join(".git");
        std::fs::create_dir_all(&g).unwrap();
        let mut cfg = "[core]\n\trepositoryformatversion = 0\n".to_string();
        if let Some(r) = remote {
            cfg.push_str(&format!("[remote \"upstream\"]\n\turl = git@example.com:other/fork.git\n[remote \"origin\"]\n\turl = {r}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n"));
        }
        std::fs::write(g.join("config"), cfg).unwrap();
        std::fs::write(g.join("HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
    }

    /// A linked worktree of the repo at `main`, checked out at `at`, named `name`, the way git writes it.
    fn worktree(main: &Path, at: &Path, name: &str, branch: &str) {
        let wg = main.join(".git/worktrees").join(name);
        std::fs::create_dir_all(&wg).unwrap();
        std::fs::write(wg.join("commondir"), "../..\n").unwrap();
        std::fs::write(wg.join("HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
        std::fs::create_dir_all(at).unwrap();
        std::fs::write(at.join(".git"), format!("gitdir: {}\n", wg.display())).unwrap();
    }

    #[test]
    fn urls_of_one_repo_give_one_key() {
        let want = "github.com/acme/data-pipe";
        for u in ["git@github.com:acme/data-pipe.git", "https://github.com/Acme/data-pipe.git",
                  "https://user@github.com/acme/data-pipe", "ssh://git@github.com/acme/data-pipe.git",
                  "ssh://git@github.com:22/acme/data-pipe.git", "github.com:acme/data-pipe/"] {
            assert_eq!(normalize_url(u), want, "{u}");
        }
    }

    #[test]
    fn worktrees_and_clones_share_the_remote_key() {
        let d = tmp("remote");
        let main = d.join("pipe");
        repo(&main, Some("git@github.com:acme/data-pipe.git"), "main");
        std::fs::create_dir_all(main.join("src/deep")).unwrap();
        let clone = d.join("pipe-main");
        repo(&clone, Some("https://github.com/acme/data-pipe.git"), "main");
        // a worktree beside the checkout, one inside it (.claude/worktrees), and one in a temp folder elsewhere
        let beside = d.join("pipe-feature");
        worktree(&main, &beside, "pipe-feature", "feature");
        let inside = main.join(".claude/worktrees/fix");
        worktree(&main, &inside, "fix", "fix-it");
        let other = tmp("remote-tmpwt").join("wt");
        worktree(&main, &other, "wt", "tmp-branch");
        let k = Some("github.com/acme/data-pipe".to_string());
        for p in [&main, &main.join("src/deep"), &clone, &beside, &inside, &other] {
            assert_eq!(key_uncached(p), k, "{}", p.display());
        }
        // a path inside a checkout that is gone still finds the repo above it
        assert_eq!(key_uncached(&main.join("src/not-yet")), k);
        assert_eq!(main_root(&inside), Some(main.clone()));
        assert_eq!(main_root(&other), Some(main.clone()));
        assert_eq!(branch(&main).as_deref(), Some("main"));
        assert_eq!(branch(&inside).as_deref(), Some("fix-it"));
        assert_eq!(branch(&other).as_deref(), Some("tmp-branch"));
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(other.parent().unwrap());
    }

    #[test]
    fn a_repo_without_a_remote_is_keyed_by_its_main_root() {
        let d = tmp("local");
        let main = d.join("pondwiki");
        repo(&main, None, "invisible");
        let wt = d.join("pondwiki-wt");
        worktree(&main, &wt, "pondwiki-wt", "x");
        let k = Some(main.to_string_lossy().into_owned());
        assert_eq!(key_uncached(&main), k);
        assert_eq!(key_uncached(&wt), k);
        assert_eq!(key_uncached(&d), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn folders_map_to_home_none_or_their_repo() {
        let d = tmp("folders");
        let home = d.join("Users/me");
        let desktop = home.join("Desktop");
        let app = desktop.join("app");
        repo(&app, Some("git@github.com:me/app.git"), "main");
        let projects = home.join(".claude/projects");
        let f = |p: &Path| projects.join(encode(&p.to_string_lossy()));
        assert_eq!(of_folder(&f(&home), &home).as_deref(), Some(HOME));
        assert_eq!(of_folder(&f(&desktop), &home), None);
        assert_eq!(of_folder(&f(&app), &home).as_deref(), Some("github.com/me/app"));
        // a folder whose path is gone: the working folder of its transcripts
        let gone = projects.join(encode(&desktop.join("app-old-worktree").to_string_lossy()));
        std::fs::create_dir_all(&gone).unwrap();
        std::fs::write(gone.join("s.jsonl"), format!("{{\"type\":\"user\",\"cwd\":\"{}\"}}\n", app.join("src").display())).unwrap();
        assert_eq!(of_folder(&gone, &home).as_deref(), Some("github.com/me/app"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_write_folder_follows_the_rules() {
        let d = tmp("write");
        let home = d.join("Users/me");
        let main = home.join("Desktop/pipe");
        repo(&main, Some("git@github.com:acme/data-pipe.git"), "main");
        let wt = home.join("Desktop/pipe-wt");
        worktree(&main, &wt, "pipe-wt", "x");
        let solo = home.join("Desktop/solo");
        repo(&solo, Some("git@github.com:me/solo.git"), "main");
        let pipe = Some("github.com/acme/data-pipe".to_string());
        let folders = vec![
            FolderInfo { name: "-Users-me-Desktop-pipe-main".into(), family: pipe.clone(), live: 4 },
            FolderInfo { name: "-Users-me-Desktop-pipe".into(), family: pipe.clone(), live: 174 },
            FolderInfo { name: "-Users-me".into(), family: Some(HOME.into()), live: 11 },
        ];
        let home_folder = encode(&home.to_string_lossy());
        // scope=global (or type user) goes home whatever the path
        assert_eq!(write_folder(true, Some(&wt), &folders, &home), Some(home_folder.clone()));
        // every worktree and clone of pipe goes to the folder with the most memories
        assert_eq!(write_folder(false, Some(&wt), &folders, &home).as_deref(), Some("-Users-me-Desktop-pipe"));
        assert_eq!(write_folder(false, Some(&main.join("src")), &folders, &home).as_deref(), Some("-Users-me-Desktop-pipe"));
        // a repo with no folder yet: its main root's name
        assert_eq!(write_folder(false, Some(&solo.join("lib")), &folders, &home), Some(encode(&solo.to_string_lossy())));
        // not in a repo: the path's own name; the home directory is the home folder
        let notes = home.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        assert_eq!(write_folder(false, Some(&notes), &folders, &home), Some(encode(&notes.to_string_lossy())));
        assert_eq!(write_folder(false, Some(&home), &folders, &home), Some(home_folder));
        assert_eq!(write_folder(false, None, &folders, &home), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}
