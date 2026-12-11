//! On-disk cache of immutable objects.
//!
//! Layout under the cache directory:
//!
//! ```text
//! fs/<repo>/<id[0..2]>/<id[2..]>       compressed fs objects
//! blocks/<repo>/<id[0..2]>/<id[2..]>   blocks
//! ```
//!
//! Objects are content-addressed, so a cached object never goes stale.
//! Blocks are evicted, oldest access first, when the block cache is larger
//! than its limit. fs objects are small and are kept.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use parking_lot::Mutex;

use crate::error::Result;
use crate::objects::{SeafDir, SeafFile};

pub struct ObjectStore {
    root: PathBuf,
    block_limit: u64,
    block_bytes: AtomicU64,
    evict_lock: Mutex<()>,
}

fn obj_path(base: &Path, kind: &str, repo: &str, id: &str) -> PathBuf {
    base.join(kind).join(repo).join(&id[..2]).join(&id[2..])
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let tmp = path.with_extension(format!("tmp{}", rand::random::<u32>()));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

impl ObjectStore {
    pub fn open(root: &Path, block_limit: u64) -> Result<ObjectStore> {
        fs::create_dir_all(root.join("fs"))?;
        fs::create_dir_all(root.join("blocks"))?;
        let s = ObjectStore {
            root: root.to_path_buf(),
            block_limit,
            block_bytes: AtomicU64::new(0),
            evict_lock: Mutex::new(()),
        };
        s.block_bytes.store(dir_size(&root.join("blocks")), Ordering::Relaxed);
        Ok(s)
    }

    pub fn get_fs_raw(&self, repo: &str, id: &str) -> Option<Vec<u8>> {
        fs::read(obj_path(&self.root, "fs", repo, id)).ok()
    }

    pub fn put_fs_raw(&self, repo: &str, id: &str, data: &[u8]) -> Result<()> {
        let p = obj_path(&self.root, "fs", repo, id);
        if p.exists() {
            return Ok(());
        }
        write_atomic(&p, data)
    }

    pub fn get_dir(&self, repo: &str, id: &str) -> Option<SeafDir> {
        let raw = self.get_fs_raw(repo, id)?;
        SeafDir::decode(id, &raw).ok()
    }

    pub fn get_file(&self, repo: &str, id: &str) -> Option<SeafFile> {
        let raw = self.get_fs_raw(repo, id)?;
        SeafFile::decode(id, &raw).ok()
    }

    pub fn block_path(&self, repo: &str, id: &str) -> PathBuf {
        obj_path(&self.root, "blocks", repo, id)
    }

    /// Returns the path of a cached block and marks it as recently used.
    pub fn block(&self, repo: &str, id: &str) -> Option<PathBuf> {
        let p = self.block_path(repo, id);
        if p.exists() {
            let _ = fs::File::options().append(true).open(&p).and_then(|f| f.set_modified(SystemTime::now()));
            Some(p)
        } else {
            None
        }
    }

    pub fn put_block(&self, repo: &str, id: &str, data: &[u8]) -> Result<PathBuf> {
        let p = self.block_path(repo, id);
        if !p.exists() {
            write_atomic(&p, data)?;
            let total = self.block_bytes.fetch_add(data.len() as u64, Ordering::Relaxed) + data.len() as u64;
            if total > self.block_limit {
                self.evict();
            }
        }
        Ok(p)
    }

    /// Removes the least recently used blocks until the cache is at 90 % of
    /// its limit.
    pub fn evict(&self) {
        let Some(_g) = self.evict_lock.try_lock() else { return };
        let mut files = Vec::new();
        collect_files(&self.root.join("blocks"), &mut files);
        files.sort_by_key(|(_, _, t)| *t);
        let mut total: u64 = files.iter().map(|(_, s, _)| *s).sum();
        let target = self.block_limit / 10 * 9;
        for (p, size, _) in files {
            if total <= target {
                break;
            }
            if fs::remove_file(&p).is_ok() {
                total -= size;
            }
        }
        self.block_bytes.store(total, Ordering::Relaxed);
    }
}

fn collect_files(dir: &Path, out: &mut Vec<(PathBuf, u64, SystemTime)>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(md) = e.metadata() else { continue };
        if md.is_dir() {
            collect_files(&e.path(), out);
        } else {
            out.push((e.path(), md.len(), md.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
        }
    }
}

fn dir_size(dir: &Path) -> u64 {
    let mut v = Vec::new();
    collect_files(dir, &mut v);
    v.iter().map(|(_, s, _)| *s).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_are_evicted_oldest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(tmp.path(), 3000).unwrap();
        let ids: Vec<String> = (0..4).map(|i| format!("{:040x}", i)).collect();
        for id in &ids {
            s.put_block("r", id, &[0u8; 1000]).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(s.block("r", &ids[0]).is_none());
        assert!(s.block("r", &ids[3]).is_some());
    }
}
