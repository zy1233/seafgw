//! Stable inode numbers.
//!
//! An inode number belongs to a path `/<repo_id>/<path in library>`. The
//! mapping is kept in SQLite so that the numbers stay the same after a
//! restart (NFS file handles depend on this). A rename moves the number with
//! the path; the paths below a renamed directory move too.
//!
//! A new table starts its numbers at a random base below 2^46. If the cache
//! directory is lost, the new table uses other numbers, so an old NFS file
//! handle gives "stale handle" and never names another file.

use std::collections::HashMap;
use std::path::Path;

use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};

use crate::error::Result;

pub const ROOT_INO: u64 = 1;

/// Inode numbers stay below this, so that adapters can put other data in
/// the high bits (the NFS adapter puts a user slot there).
pub const INO_LIMIT: u64 = 1 << 48;

/// Path of the row that fixes the random base. It is not a valid path.
const BASE_ROW: &str = "#base";

pub struct InodeTable {
    db: Mutex<Connection>,
    cache: Mutex<HashMap<u64, String>>,
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

impl InodeTable {
    pub fn open(path: &Path) -> Result<InodeTable> {
        let db = Connection::open(path)?;
        Self::init(db)
    }

    pub fn in_memory() -> Result<InodeTable> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(db: Connection) -> Result<InodeTable> {
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS inodes (ino INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE);",
        )?;
        let fresh: i64 = db.query_row("SELECT count(*) FROM inodes", [], |r| r.get(0))?;
        db.execute("INSERT OR IGNORE INTO inodes (ino, path) VALUES (?1, '/')", params![ROOT_INO as i64])?;
        if fresh == 0 {
            // New numbers are max(ino) + 1, so this row sets the base.
            let base = rand::random::<u64>() % (1u64 << 46) + (1 << 20);
            db.execute("INSERT OR IGNORE INTO inodes (ino, path) VALUES (?1, ?2)", params![base as i64, BASE_ROW])?;
        }
        Ok(InodeTable { db: Mutex::new(db), cache: Mutex::new(HashMap::new()) })
    }

    /// Returns the inode number of `path`, allocating one if needed.
    pub fn ino(&self, path: &str) -> Result<u64> {
        let db = self.db.lock();
        if let Some(ino) = db
            .query_row("SELECT ino FROM inodes WHERE path = ?1", params![path], |r| r.get::<_, i64>(0))
            .optional()?
        {
            return Ok(ino as u64);
        }
        db.execute("INSERT INTO inodes (path) VALUES (?1)", params![path])?;
        let ino = db.last_insert_rowid() as u64;
        if ino >= INO_LIMIT {
            db.execute("DELETE FROM inodes WHERE ino = ?1", params![ino as i64])?;
            return Err(crate::Error::Invalid("inode numbers used up".into()));
        }
        self.cache.lock().insert(ino, path.to_string());
        Ok(ino)
    }

    /// Inode number of `path` if it has one; allocates nothing.
    pub fn lookup(&self, path: &str) -> Result<Option<u64>> {
        let db = self.db.lock();
        Ok(db
            .query_row("SELECT ino FROM inodes WHERE path = ?1", params![path], |r| r.get::<_, i64>(0))
            .optional()?
            .map(|i| i as u64))
    }

    pub fn path(&self, ino: u64) -> Result<Option<String>> {
        if ino == 0 || ino >= INO_LIMIT {
            return Ok(None);
        }
        if let Some(p) = self.cache.lock().get(&ino) {
            return Ok(Some(p.clone()));
        }
        let db = self.db.lock();
        let p: Option<String> = db
            .query_row("SELECT path FROM inodes WHERE ino = ?1", params![ino as i64], |r| r.get(0))
            .optional()?
            .filter(|p: &String| p.starts_with('/'));
        if let Some(p) = &p {
            self.cache.lock().insert(ino, p.clone());
        }
        Ok(p)
    }

    /// Moves `from` (and every path below it) to `to`. An existing entry at
    /// `to` is replaced (rename over an existing file).
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let below_to = format!("{}/%", escape_like(to));
        tx.execute("DELETE FROM inodes WHERE path = ?1 OR path LIKE ?2 ESCAPE '\\'", params![to, below_to])?;
        tx.execute("UPDATE inodes SET path = ?2 WHERE path = ?1", params![from, to])?;
        let below_from = format!("{}/%", escape_like(from));
        tx.execute(
            "UPDATE inodes SET path = ?2 || substr(path, ?3) WHERE path LIKE ?1 ESCAPE '\\'",
            params![below_from, to, (from.len() + 1) as i64],
        )?;
        tx.commit()?;
        self.cache.lock().clear();
        Ok(())
    }

    /// Forgets `path` and the paths below it.
    pub fn remove(&self, path: &str) -> Result<()> {
        let db = self.db.lock();
        let below = format!("{}/%", escape_like(path));
        db.execute("DELETE FROM inodes WHERE path = ?1 OR path LIKE ?2 ESCAPE '\\'", params![path, below])?;
        self.cache.lock().clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_moves_subtree() {
        let t = InodeTable::in_memory().unwrap();
        assert_eq!(t.ino("/").unwrap(), ROOT_INO);
        let a = t.ino("/r/a").unwrap();
        let b = t.ino("/r/a/b_x").unwrap();
        let other = t.ino("/r/ab").unwrap();
        let victim = t.ino("/r/c").unwrap();
        t.rename("/r/a", "/r/c").unwrap();
        assert_eq!(t.path(a).unwrap().as_deref(), Some("/r/c"));
        assert_eq!(t.path(b).unwrap().as_deref(), Some("/r/c/b_x"));
        assert_eq!(t.path(other).unwrap().as_deref(), Some("/r/ab"));
        assert_eq!(t.path(victim).unwrap(), None);
        assert_eq!(t.ino("/r/c").unwrap(), a);
        t.remove("/r/c").unwrap();
        assert_eq!(t.path(b).unwrap(), None);
    }

    #[test]
    fn random_base() {
        let t = InodeTable::in_memory().unwrap();
        let a = t.ino("/r").unwrap();
        assert!(a > 1 << 20 && a < INO_LIMIT, "{a}");
        let u = InodeTable::in_memory().unwrap();
        assert_ne!(u.ino("/r").unwrap(), a);
        // The base row is not a path.
        assert_eq!(t.path(a - 1).unwrap(), None);
    }
}
