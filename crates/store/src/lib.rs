//! The parts that every crate of pond.wiki shares: the data folder, the time, and SQLite files in WAL mode. Each crate
//! owns its own tables: it passes its schema to `Db::open` with a version, and the schema runs again when the version
//! goes up. A schema must be idempotent (`CREATE TABLE IF NOT EXISTS`).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use rusqlite;
use rusqlite::{Connection, OpenFlags};

const BUSY: Duration = Duration::from_secs(10);

/// The data folder in the home folder.
pub const DATA_DIR: &str = ".pondwiki";
/// The data folder before the rename to pond.wiki. Install and the daemon move it to DATA_DIR and leave a link here
/// for one release.
pub const LEGACY_DATA_DIR: &str = ".pensieve";

/// The value of `PONDWIKI_<name>`, else of `PENSIEVE_<name>` (the name before the rename, read for one release).
pub fn env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(format!("PONDWIKI_{name}")).or_else(|| std::env::var_os(format!("PENSIEVE_{name}")))
}

/// `env` as text; None when it is not set or not UTF-8.
pub fn env_str(name: &str) -> Option<String> {
    env(name).and_then(|v| v.into_string().ok())
}

/// A folder, not a link to one.
fn is_real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// `<home>/.pondwiki`; `<home>/.pensieve` while it is a real folder and `.pondwiki` does not exist (not migrated).
pub fn default_data_dir(home: &Path) -> PathBuf {
    let (new, old) = (home.join(DATA_DIR), home.join(LEGACY_DATA_DIR));
    if !new.exists() && !new.is_symlink() && is_real_dir(&old) { old } else { new }
}

/// `~/.pondwiki`, or `$PONDWIKI_DATA` (`$PENSIEVE_DATA`) when it is set (tests and benchmarks use a copy).
pub fn data_dir() -> PathBuf {
    let d = env("DATA").map(PathBuf::from).unwrap_or_else(|| default_data_dir(&home()));
    let _ = std::fs::create_dir_all(&d);
    d
}

/// What `migrate_data_dir` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Migration {
    /// No old folder, or it is a link already.
    NotNeeded,
    /// The old folder was moved to the new path, and a link to it is at the old path.
    Moved,
    /// Both folders exist. Nothing was changed.
    BothExist,
}

/// Move `<home>/.pensieve` to `<home>/.pondwiki` (a rename, not a copy) and put a link `.pensieve` -> `.pondwiki` at
/// the old path. Only when the old path is a real folder and the new path does not exist. It never deletes data.
/// The caller stops the old daemon first.
pub fn migrate_data_dir(home: &Path) -> Result<Migration, String> {
    let (new, old) = (home.join(DATA_DIR), home.join(LEGACY_DATA_DIR));
    if !is_real_dir(&old) {
        return Ok(Migration::NotNeeded);
    }
    if new.exists() || new.is_symlink() {
        return Ok(Migration::BothExist);
    }
    std::fs::rename(&old, &new).map_err(|e| format!("move {} to {}: {e}", old.display(), new.display()))?;
    std::os::unix::fs::symlink(&new, &old)
        .map_err(|e| format!("moved the data to {}, but the link at {} failed: {e}", new.display(), old.display()))?;
    Ok(Migration::Moved)
}

/// `migrate_data_dir` for the home folder, unless `PONDWIKI_DATA` or `PENSIEVE_DATA` names another data folder.
pub fn migrate_default_data_dir() -> Result<Migration, String> {
    if env("DATA").is_some() {
        return Ok(Migration::NotNeeded);
    }
    migrate_data_dir(&home())
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

/// Seconds since 1970, UTC.
pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// One SQLite file: one connection that writes, behind a lock, and a new read-only connection for each reader.
/// In WAL mode readers never wait for the writer.
pub struct Db {
    path: PathBuf,
    writer: Mutex<Connection>,
}

fn setup(c: &Connection) -> rusqlite::Result<()> {
    c.busy_timeout(BUSY)?;
    c.pragma_update(None, "foreign_keys", "ON")?;
    c.pragma_update(None, "synchronous", "NORMAL")
}

impl Db {
    /// Open (or make) `path`, and run `schema` when the file's `user_version` is less than `version`.
    pub fn open(path: &Path, schema: &str, version: i64) -> rusqlite::Result<Db> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let c = Connection::open(path)?;
        setup(&c)?;
        let mode: String = c.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        debug_assert_eq!(mode.to_lowercase(), "wal");
        let have: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if have < version {
            c.execute_batch(&format!("BEGIN; {schema}; PRAGMA user_version = {version}; COMMIT;"))?;
        }
        Ok(Db { path: path.to_path_buf(), writer: Mutex::new(c) })
    }

    /// An in-memory file, for tests.
    pub fn memory(schema: &str) -> rusqlite::Result<Db> {
        let c = Connection::open_in_memory()?;
        c.execute_batch(schema)?;
        Ok(Db { path: PathBuf::new(), writer: Mutex::new(c) })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The writer's connection. Hold it only for one block of statements.
    pub fn write(&self) -> MutexGuard<'_, Connection> {
        self.writer.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `f` in one transaction on the writer: all of its changes commit, or none do.
    pub fn tx<T>(&self, f: impl FnOnce(&rusqlite::Transaction) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        let mut c = self.write();
        let t = c.transaction()?;
        let out = f(&t)?;
        t.commit()?;
        Ok(out)
    }

    /// A read-only connection of its own. An in-memory Db reads through the writer instead.
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        if self.path.as_os_str().is_empty() {
            return f(&self.write());
        }
        let c = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        setup(&c)?;
        f(&c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_the_schema_once_per_version() {
        let dir = std::env::temp_dir().join(format!("store-test-{}", std::process::id()));
        let p = dir.join("t.db");
        let schema = "CREATE TABLE IF NOT EXISTS t (k TEXT PRIMARY KEY, v INTEGER NOT NULL) STRICT";
        let db = Db::open(&p, schema, 1).unwrap();
        db.tx(|t| t.execute("INSERT INTO t VALUES ('a', 1)", [])).unwrap();
        drop(db);
        let db = Db::open(&p, schema, 1).unwrap();
        assert_eq!(db.read(|c| c.query_row("SELECT v FROM t", [], |r| r.get::<_, i64>(0))).unwrap(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A scratch home folder for one test. PONDWIKI_TEST_HOME names the parent folder (default: the temp folder).
    fn scratch_home(name: &str) -> PathBuf {
        let base = std::env::var_os("PONDWIKI_TEST_HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let h = base.join(format!("store-home-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&h);
        std::fs::create_dir_all(&h).unwrap();
        h
    }

    #[test]
    fn migration_moves_the_old_folder_and_leaves_a_link() {
        let h = scratch_home("move");
        let (old, new) = (h.join(LEGACY_DATA_DIR), h.join(DATA_DIR));
        std::fs::create_dir_all(old.join("bin")).unwrap();
        std::fs::write(old.join("settings.json"), "{\"a\": 1}\n").unwrap();
        std::fs::write(old.join("bin/pensieve"), "old program").unwrap();
        // not migrated: the old folder is the data folder, and nothing makes the new one
        assert_eq!(default_data_dir(&h), old);
        assert!(!new.exists());
        let inode = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(old.join("settings.json")).unwrap());

        assert_eq!(migrate_data_dir(&h).unwrap(), Migration::Moved);
        assert!(is_real_dir(&new));
        assert!(old.is_symlink());
        assert_eq!(std::fs::read_link(&old).unwrap(), new);
        assert_eq!(std::fs::read_to_string(new.join("settings.json")).unwrap(), "{\"a\": 1}\n");
        // a rename keeps the file itself, a copy would not
        assert_eq!(std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(new.join("settings.json")).unwrap()), inode);
        // the old path still reads the data through the link
        assert_eq!(std::fs::read_to_string(old.join("bin/pensieve")).unwrap(), "old program");
        assert_eq!(default_data_dir(&h), new);

        // a second run changes nothing
        assert_eq!(migrate_data_dir(&h).unwrap(), Migration::NotNeeded);
        assert!(old.is_symlink() && is_real_dir(&new));
        std::fs::remove_dir_all(&h).unwrap();
    }

    #[test]
    fn migration_leaves_both_folders_when_both_exist() {
        let h = scratch_home("both");
        let (old, new) = (h.join(LEGACY_DATA_DIR), h.join(DATA_DIR));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(old.join("a"), "old").unwrap();
        std::fs::write(new.join("b"), "new").unwrap();
        assert_eq!(migrate_data_dir(&h).unwrap(), Migration::BothExist);
        assert_eq!(std::fs::read_to_string(old.join("a")).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(new.join("b")).unwrap(), "new");
        assert!(!old.is_symlink());
        assert_eq!(default_data_dir(&h), new);
        std::fs::remove_dir_all(&h).unwrap();
    }

    #[test]
    fn migration_without_old_folder_does_nothing() {
        let h = scratch_home("none");
        assert_eq!(migrate_data_dir(&h).unwrap(), Migration::NotNeeded);
        assert!(!h.join(DATA_DIR).exists() && !h.join(LEGACY_DATA_DIR).exists());
        assert_eq!(default_data_dir(&h), h.join(DATA_DIR));
        std::fs::remove_dir_all(&h).unwrap();
    }
}
