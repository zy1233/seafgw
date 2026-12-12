//! One library: its working tree, reads, writes and the commit worker.
//!
//! Every library has one worker thread. The worker:
//!
//! * commits local changes after the debounce rule (quiet time, maximum
//!   delay or number of changes);
//! * polls the server head and merges remote changes into the tree;
//! * releases Pro file locks after the change that needed them is committed.
//!
//! All tree changes go through [`Library::with_tree`], which fetches missing
//! directory objects outside the tree lock and retries.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Condvar, Mutex};
use tracing::{debug, info, warn};

use crate::chunker;
use crate::error::{Error, Result};
use crate::objects::{Commit, Dirent, SeafDir, SeafFile, EMPTY_SHA1};
use crate::store::ObjectStore;
use crate::transport::{ApiClient, RepoInfo, SyncClient};
use crate::tree::{
    join_path, parent_and_name, split_path, CommitResult, DirNode, DirSource, FileContent, FileNode, NeedDir, Node,
    SnapDir, SnapNode, Staged, Tree, WalkResult,
};

/// Settings shared by all libraries of one user.
#[derive(Debug, Clone)]
pub struct LibConfig {
    /// Commit after this much time without a change.
    pub quiet: Duration,
    /// Commit at the latest this long after the first change.
    pub max_delay: Duration,
    /// Commit when this many changes wait.
    pub max_changes: u32,
    /// Interval to poll the server head.
    pub poll: Duration,
    /// Use Seafile Pro file locks.
    pub locks: bool,
    /// Seafile user (email) written as modifier and commit creator.
    pub user: String,
    /// Device name in commits (shows in the web history).
    pub device_name: String,
    /// Directory for staging files and lock state.
    pub state_dir: PathBuf,
}

impl Default for LibConfig {
    fn default() -> Self {
        LibConfig {
            quiet: Duration::from_secs(2),
            max_delay: Duration::from_secs(10),
            max_changes: 500,
            poll: Duration::from_secs(5),
            locks: false,
            user: String::new(),
            device_name: "seafgw".into(),
            state_dir: std::env::temp_dir().join("seafgw"),
        }
    }
}

pub fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
}

#[derive(Debug, Clone)]
pub struct Stat {
    pub kind: Kind,
    pub size: u64,
    pub mtime: i64,
    /// Another user holds the Pro lock on this file.
    pub locked: bool,
}

/// An open, writable copy of one file. All write handles of one path share
/// it; it becomes a staged version when the last handle closes.
pub struct Writer {
    /// Current path in the library. `None` after the file was removed or
    /// replaced by a rename: then the content goes nowhere on close.
    path: Mutex<Option<String>>,
    file: Mutex<File>,
    tmp: PathBuf,
    size: AtomicU64,
    dirty: AtomicBool,
    refs: AtomicUsize,
}

impl Writer {
    /// Current size. Another process can write to the file through a
    /// descriptor from [`Writer::file`], so the file's own length counts.
    pub fn size(&self) -> u64 {
        let len = self.file.lock().metadata().map(|m| m.len()).ok();
        match len {
            Some(n) => {
                self.size.store(n, Ordering::Relaxed);
                n
            }
            None => self.size.load(Ordering::Relaxed),
        }
    }

    /// A descriptor of the open copy, for a process that writes to it
    /// directly (the Samba VFS module). Call [`Writer::mark_dirty`] after.
    pub fn file(&self) -> Result<File> {
        Ok(self.file.lock().try_clone()?)
    }

    /// Records that the content changed outside [`Writer::write`].
    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn write(&self, off: u64, data: &[u8]) -> Result<usize> {
        let f = self.file.lock();
        f.write_all_at(data, off)?;
        self.size.fetch_max(off + data.len() as u64, Ordering::Relaxed);
        self.dirty.store(true, Ordering::Relaxed);
        Ok(data.len())
    }

    pub fn read(&self, off: u64, len: usize) -> Result<Vec<u8>> {
        let size = self.size();
        let f = self.file.lock();
        if off >= size {
            return Ok(Vec::new());
        }
        let n = len.min((size - off) as usize);
        let mut buf = vec![0u8; n];
        f.read_exact_at(&mut buf, off)?;
        Ok(buf)
    }

    pub fn truncate(&self, size: u64) -> Result<()> {
        let f = self.file.lock();
        f.set_len(size)?;
        self.size.store(size, Ordering::Relaxed);
        self.dirty.store(true, Ordering::Relaxed);
        Ok(())
    }
}

/// What an open handle reads from.
#[derive(Clone)]
pub enum ReadSrc {
    Remote { file_id: String, size: u64 },
    Local(Arc<Staged>),
    Writer(Arc<Writer>),
}

#[derive(Default)]
struct LockState {
    writers: usize,
    /// Change generation that must be committed before unlock.
    pending_gen: u64,
}

struct LibState {
    tree: Tree,
    head: Commit,
    changes: u32,
    first_change: Option<Instant>,
    last_change: Option<Instant>,
    change_gen: u64,
    committed_gen: u64,
    flush: bool,
    last_error: Option<String>,
    locks: HashMap<String, LockState>,
    lock_cache: HashMap<String, (Instant, HashSet<String>)>,
}

pub struct Library {
    pub id: String,
    pub name: String,
    writable: AtomicBool,
    sync: SyncClient,
    api: Arc<ApiClient>,
    store: Arc<ObjectStore>,
    cfg: Arc<LibConfig>,
    staging: PathBuf,
    st: Mutex<LibState>,
    cv: Condvar,
    writers: Mutex<HashMap<String, Arc<Writer>>>,
    block_maps: Mutex<HashMap<String, Arc<Vec<u64>>>>,
    prefetching: Mutex<HashSet<String>>,
    shutdown: AtomicBool,
    abort: AtomicBool,
    worker: Mutex<Option<JoinHandle<()>>>,
}

struct Src<'a> {
    store: &'a ObjectStore,
    repo: &'a str,
}

impl DirSource for Src<'_> {
    fn cached_dir(&self, id: &str) -> Option<SeafDir> {
        if id == EMPTY_SHA1 {
            return Some(SeafDir::default());
        }
        self.store.get_dir(self.repo, id)
    }
}

fn lock_state_file(cfg: &LibConfig, repo: &str) -> PathBuf {
    cfg.state_dir.join("locks").join(format!("{repo}.json"))
}

impl Library {
    /// Connects to one library and starts its worker.
    pub fn open(
        api: Arc<ApiClient>,
        fileserver_url: &str,
        repo: &RepoInfo,
        store: Arc<ObjectStore>,
        cfg: Arc<LibConfig>,
    ) -> Result<Arc<Library>> {
        if repo.encrypted {
            return Err(Error::Invalid("encrypted libraries are not supported".into()));
        }
        let token = api.sync_token(&repo.id)?;
        let sync = SyncClient::new(api.http().clone(), fileserver_url, &repo.id, &token);
        sync.permission_check(false)?;
        let writable = repo.writable() && sync.permission_check(true).is_ok();
        let head_id = sync.get_head()?;
        let head = sync.get_commit(&head_id)?;
        if head.is_encrypted() {
            return Err(Error::Invalid("encrypted libraries are not supported".into()));
        }
        let staging = cfg.state_dir.join("staging").join(&repo.id);
        fs::create_dir_all(&staging)?;
        let lib = Arc::new(Library {
            id: repo.id.clone(),
            name: repo.name.clone(),
            writable: AtomicBool::new(writable),
            sync,
            api,
            store,
            staging,
            st: Mutex::new(LibState {
                tree: Tree::new(&head.root_id),
                head,
                changes: 0,
                first_change: None,
                last_change: None,
                change_gen: 0,
                committed_gen: 0,
                flush: false,
                last_error: None,
                locks: HashMap::new(),
                lock_cache: HashMap::new(),
            }),
            cfg,
            cv: Condvar::new(),
            writers: Mutex::new(HashMap::new()),
            block_maps: Mutex::new(HashMap::new()),
            prefetching: Mutex::new(HashSet::new()),
            shutdown: AtomicBool::new(false),
            abort: AtomicBool::new(false),
            worker: Mutex::new(None),
        });
        lib.release_stale_locks();
        let w = lib.clone();
        let h = std::thread::Builder::new()
            .name(format!("seafgw-lib-{}", &repo.id[..8.min(repo.id.len())]))
            .spawn(move || w.worker_loop())?;
        *lib.worker.lock() = Some(h);
        info!(repo = %lib.id, name = %lib.name, writable, "library opened");
        Ok(lib)
    }

    pub fn writable(&self) -> bool {
        self.writable.load(Ordering::Relaxed)
    }

    pub fn head_id(&self) -> String {
        self.st.lock().head.commit_id.clone()
    }

    pub fn last_error(&self) -> Option<String> {
        self.st.lock().last_error.clone()
    }

    fn src(&self) -> Src<'_> {
        Src { store: &self.store, repo: &self.id }
    }

    /// Downloads fs objects into the cache.
    fn fetch_fs(&self, ids: &[String]) -> Result<()> {
        let ids: Vec<String> = ids.iter().filter(|i| *i != EMPTY_SHA1).cloned().collect();
        if ids.is_empty() {
            return Ok(());
        }
        for (id, data) in self.sync.pack_fs(&ids)? {
            self.store.put_fs_raw(&self.id, &id, &data)?;
        }
        for id in &ids {
            if self.store.get_fs_raw(&self.id, id).is_none() {
                return Err(Error::Server(format!("fs object {id} not returned by server")));
            }
        }
        Ok(())
    }

    /// Runs `f` on the tree; fetches missing directories and retries.
    fn with_tree<T>(&self, mut f: impl FnMut(&mut LibState, &dyn DirSource) -> WalkResult<T>) -> Result<T> {
        let mut last_need: Option<String> = None;
        loop {
            let need = {
                let mut st = self.st.lock();
                match f(&mut st, &self.src()) {
                    Ok(r) => return r,
                    Err(NeedDir(id)) => id,
                }
            };
            if last_need.as_deref() == Some(need.as_str()) {
                return Err(Error::Server(format!("dir object {need} stays missing")));
            }
            self.fetch_fs(&[need.clone()])?;
            last_need = Some(need);
        }
    }

    fn note_change(&self, st: &mut LibState) {
        let now = Instant::now();
        st.changes += 1;
        st.change_gen += 1;
        st.first_change.get_or_insert(now);
        st.last_change = Some(now);
        self.cv.notify_all();
    }

    fn check_writable(&self) -> Result<()> {
        if self.writable() {
            Ok(())
        } else {
            Err(Error::ReadOnly)
        }
    }

    // ------------------------------------------------------------------
    // metadata
    // ------------------------------------------------------------------

    fn file_stat(&self, path: &str, f: &FileNode, locked: bool) -> Stat {
        let size = self.writers.lock().get(path).map(|w| w.size()).unwrap_or(f.size);
        Stat { kind: Kind::File, size, mtime: f.mtime, locked }
    }

    fn node_stat(&self, path: &str, n: &Node, locked: bool) -> Stat {
        match n {
            Node::File(f) => self.file_stat(path, f, locked),
            Node::Dir(d) => Stat { kind: Kind::Dir, size: 0, mtime: d.mtime, locked: false },
        }
    }

    pub fn stat(&self, path: &str) -> Result<Stat> {
        if split_path(path).is_empty() {
            // A local change sets the root node's mtime before the change is
            // committed, so that clients see the directory change at once.
            let st = self.st.lock();
            let mtime = st.head.ctime.max(st.tree.root.mtime);
            return Ok(Stat { kind: Kind::Dir, size: 0, mtime, locked: false });
        }
        let node = self.with_tree(|st, src| match st.tree.get(path, src)? {
            Ok(Some(n)) => Ok(Ok(n.clone())),
            Ok(None) => Ok(Err(Error::NotFound)),
            Err(e) => Ok(Err(e)),
        })?;
        let locked = match &node {
            Node::File(_) => {
                let (dir, name) = parent_and_name(path);
                self.locked_by_others(&dir).contains(&name)
            }
            Node::Dir(_) => false,
        };
        Ok(self.node_stat(path, &node, locked))
    }

    pub fn list(&self, path: &str) -> Result<Vec<(String, Stat)>> {
        let entries: Vec<(String, Node)> = self.with_tree(|st, src| {
            let d = match st.tree.dir(path, src)? {
                Ok(d) => d,
                Err(e) => return Ok(Err(e)),
            };
            let shallow = d
                .children()
                .map(|c| {
                    c.iter()
                        .map(|(n, node)| {
                            let node = match node {
                                Node::Dir(d) => Node::Dir(DirNode { node_id: d.node_id, mtime: d.mtime, state: crate::tree::DirState::Unloaded { id: String::new() } }),
                                f => f.clone(),
                            };
                            (n.clone(), node)
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(Ok(shallow))
        })?;
        let locked = self.locked_by_others(path);
        Ok(entries
            .into_iter()
            .map(|(name, n)| {
                let p = join_path(path, &name);
                let l = locked.contains(&name);
                let s = self.node_stat(&p, &n, l);
                (name, s)
            })
            .collect())
    }

    /// Names of the files in `dir` that other users hold a Pro lock on.
    fn locked_by_others(&self, dir: &str) -> HashSet<String> {
        if !self.cfg.locks {
            return HashSet::new();
        }
        let key = if dir.is_empty() { "/".to_string() } else { dir.to_string() };
        if let Some((t, set)) = self.st.lock().lock_cache.get(&key) {
            if t.elapsed() < Duration::from_secs(5) {
                return set.clone();
            }
        }
        let set: HashSet<String> = match self.api.dir_locks(&self.id, &key) {
            Ok(l) => l.into_iter().filter(|l| !l.by_me).map(|l| l.name).collect(),
            Err(e) => {
                debug!(repo = %self.id, dir = %key, "lock listing failed: {e}");
                HashSet::new()
            }
        };
        let mut st = self.st.lock();
        if st.lock_cache.len() > 4096 {
            st.lock_cache.clear();
        }
        st.lock_cache.insert(key, (Instant::now(), set.clone()));
        set
    }

    // ------------------------------------------------------------------
    // reads
    // ------------------------------------------------------------------

    pub fn open_read(&self, path: &str) -> Result<ReadSrc> {
        if let Some(w) = self.writers.lock().get(path) {
            return Ok(ReadSrc::Writer(w.clone()));
        }
        let node = self.with_tree(|st, src| match st.tree.get(path, src)? {
            Ok(Some(n)) => Ok(Ok(n.clone())),
            Ok(None) => Ok(Err(Error::NotFound)),
            Err(e) => Ok(Err(e)),
        })?;
        match node {
            Node::Dir(_) => Err(Error::IsDir),
            Node::File(f) => Ok(match f.content {
                FileContent::Remote { id } => ReadSrc::Remote { file_id: id, size: f.size },
                FileContent::Local { staged } => ReadSrc::Local(staged),
            }),
        }
    }

    /// A read-only file with the whole content of `src`, for a process
    /// that reads it directly (the Samba VFS module). Remote content is
    /// copied from the block cache into an unlinked temporary file.
    pub fn read_file(self: &Arc<Self>, src: &ReadSrc) -> Result<File> {
        match src {
            ReadSrc::Writer(w) => w.file(),
            ReadSrc::Local(s) => Ok(File::open(&s.path)?),
            ReadSrc::Remote { file_id, size } => {
                let tmp = self.new_tmp();
                let r = (|| -> Result<File> {
                    let mut out = File::options().read(true).write(true).create_new(true).open(&tmp)?;
                    if *size > 0 {
                        let fobj = self.file_obj(file_id)?;
                        self.prefetch(fobj.block_ids.iter().take(4).cloned().collect());
                        for bid in &fobj.block_ids {
                            let mut b = File::open(self.block_file(bid)?)?;
                            std::io::copy(&mut b, &mut out)?;
                        }
                    }
                    if out.metadata()?.len() != *size {
                        return Err(Error::Format(format!("size of {file_id} does not match")));
                    }
                    Ok(out)
                })();
                let _ = fs::remove_file(&tmp);
                r
            }
        }
    }

    fn file_obj(&self, file_id: &str) -> Result<SeafFile> {
        if file_id == EMPTY_SHA1 {
            return Ok(SeafFile::default());
        }
        if let Some(f) = self.store.get_file(&self.id, file_id) {
            return Ok(f);
        }
        self.fetch_fs(&[file_id.to_string()])?;
        self.store.get_file(&self.id, file_id).ok_or_else(|| Error::Format(format!("bad file object {file_id}")))
    }

    fn block_sizes(&self, file_id: &str) -> Result<Arc<Vec<u64>>> {
        if let Some(m) = self.block_maps.lock().get(file_id) {
            return Ok(m.clone());
        }
        let m = Arc::new(self.sync.block_map(file_id)?);
        let mut maps = self.block_maps.lock();
        if maps.len() > 10000 {
            maps.clear();
        }
        maps.insert(file_id.to_string(), m.clone());
        Ok(m)
    }

    /// Returns the cached path of a block, downloading it if needed.
    fn block_file(&self, id: &str) -> Result<PathBuf> {
        if let Some(p) = self.store.block(&self.id, id) {
            return Ok(p);
        }
        let data = self.sync.get_block(id)?;
        self.store.put_block(&self.id, id, &data)
    }

    fn prefetch(self: &Arc<Self>, ids: Vec<String>) {
        for id in ids {
            if self.store.block_path(&self.id, &id).exists() {
                continue;
            }
            if !self.prefetching.lock().insert(id.clone()) {
                continue;
            }
            let lib = self.clone();
            std::thread::spawn(move || {
                if let Err(e) = lib.block_file(&id) {
                    debug!("prefetch {id}: {e}");
                }
                lib.prefetching.lock().remove(&id);
            });
        }
    }

    pub fn read(self: &Arc<Self>, src: &ReadSrc, off: u64, len: usize) -> Result<Vec<u8>> {
        match src {
            ReadSrc::Writer(w) => w.read(off, len),
            ReadSrc::Local(s) => {
                let f = File::open(&s.path)?;
                if off >= s.size {
                    return Ok(Vec::new());
                }
                let n = len.min((s.size - off) as usize);
                let mut buf = vec![0u8; n];
                f.read_exact_at(&mut buf, off)?;
                Ok(buf)
            }
            ReadSrc::Remote { file_id, size } => {
                if off >= *size || len == 0 {
                    return Ok(Vec::new());
                }
                let fobj = self.file_obj(file_id)?;
                let sizes = self.block_sizes(file_id)?;
                if sizes.len() != fobj.block_ids.len() {
                    return Err(Error::Format(format!("block map of {file_id} does not match")));
                }
                let end = (off + len as u64).min(*size);
                let mut out = Vec::with_capacity((end - off) as usize);
                let mut boff = 0u64;
                let mut last = 0;
                for (i, (bid, bsize)) in fobj.block_ids.iter().zip(sizes.iter()).enumerate() {
                    let bend = boff + bsize;
                    if bend > off && boff < end {
                        let p = self.block_file(bid)?;
                        let f = File::open(p)?;
                        let from = off.max(boff) - boff;
                        let to = end.min(bend) - boff;
                        let mut buf = vec![0u8; (to - from) as usize];
                        f.read_exact_at(&mut buf, from)?;
                        out.extend_from_slice(&buf);
                        last = i;
                    }
                    if boff >= end {
                        break;
                    }
                    boff = bend;
                }
                let next: Vec<String> = fobj.block_ids.iter().skip(last + 1).take(2).cloned().collect();
                self.prefetch(next);
                Ok(out)
            }
        }
    }

    // ------------------------------------------------------------------
    // writes
    // ------------------------------------------------------------------

    fn new_tmp(&self) -> PathBuf {
        self.staging.join(format!("{:016x}", rand::random::<u64>()))
    }

    /// Takes the Pro lock for `path` (one lock per path, counted).
    fn acquire_lock(&self, path: &str) -> Result<()> {
        if !self.cfg.locks {
            return Ok(());
        }
        {
            let mut st = self.st.lock();
            if let Some(l) = st.locks.get_mut(path) {
                l.writers += 1;
                return Ok(());
            }
        }
        match self.api.lock_file(&self.id, path) {
            Ok(()) => {}
            Err(Error::Locked) => {
                let (dir, name) = parent_and_name(path);
                let mine = self
                    .api
                    .dir_locks(&self.id, if dir.is_empty() { "/" } else { &dir })
                    .map(|l| l.iter().any(|l| l.name == name && l.by_me))
                    .unwrap_or(false);
                if !mine {
                    return Err(Error::Locked);
                }
            }
            Err(Error::NotFound) => {}
            Err(e) => return Err(e),
        }
        let mut st = self.st.lock();
        st.locks.entry(path.to_string()).or_default().writers += 1;
        self.save_lock_state(&st);
        Ok(())
    }

    fn release_lock(&self, path: &str, published: bool) {
        if !self.cfg.locks {
            return;
        }
        let mut st = self.st.lock();
        let gen = st.change_gen;
        if let Some(l) = st.locks.get_mut(path) {
            l.writers = l.writers.saturating_sub(1);
            if published {
                l.pending_gen = gen;
            }
        }
        self.cv.notify_all();
    }

    fn save_lock_state(&self, st: &LibState) {
        let p = lock_state_file(&self.cfg, &self.id);
        let paths: Vec<&String> = st.locks.keys().collect();
        let _ = fs::create_dir_all(p.parent().unwrap());
        if let Err(e) = fs::write(&p, serde_json::to_vec(&paths).unwrap_or_default()) {
            warn!("cannot save lock state: {e}");
        }
    }

    /// Releases locks that a previous run took and did not release.
    fn release_stale_locks(&self) {
        let p = lock_state_file(&self.cfg, &self.id);
        let Ok(data) = fs::read(&p) else { return };
        let paths: Vec<String> = serde_json::from_slice(&data).unwrap_or_default();
        for path in paths {
            if let Err(e) = self.api.unlock_file(&self.id, &path) {
                debug!("stale unlock {path}: {e}");
            }
        }
        let _ = fs::remove_file(p);
    }

    /// Opens `path` for writing. `truncate` skips copying the old content.
    pub fn open_write(&self, path: &str, truncate: bool) -> Result<Arc<Writer>> {
        self.check_writable()?;
        if let Some(w) = self.writers.lock().get(path).cloned() {
            w.refs.fetch_add(1, Ordering::Relaxed);
            if truncate {
                w.truncate(0)?;
            }
            self.acquire_lock(path).ok();
            return Ok(w);
        }
        let node = self.with_tree(|st, src| match st.tree.get(path, src)? {
            Ok(Some(Node::File(f))) => Ok(Ok(f.clone())),
            Ok(Some(Node::Dir(_))) => Ok(Err(Error::IsDir)),
            Ok(None) => Ok(Err(Error::NotFound)),
            Err(e) => Ok(Err(e)),
        })?;
        if matches!(node.content, FileContent::Remote { .. }) {
            self.acquire_lock(path)?;
        }
        let tmp = self.new_tmp();
        let fill = || -> Result<u64> {
            let mut f = File::create(&tmp)?;
            if truncate {
                return Ok(0);
            }
            match &node.content {
                FileContent::Local { staged } => {
                    let mut src = File::open(&staged.path)?;
                    std::io::copy(&mut src, &mut f)?;
                    Ok(staged.size)
                }
                FileContent::Remote { id } => {
                    let fobj = self.file_obj(id)?;
                    for b in &fobj.block_ids {
                        let p = self.block_file(b)?;
                        let mut bf = File::open(p)?;
                        std::io::copy(&mut bf, &mut f)?;
                    }
                    Ok(fobj.size)
                }
            }
        };
        let size = match fill() {
            Ok(s) => s,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                if matches!(node.content, FileContent::Remote { .. }) {
                    self.release_lock(path, false);
                }
                return Err(e);
            }
        };
        let file = File::options().read(true).write(true).open(&tmp)?;
        let w = Arc::new(Writer {
            path: Mutex::new(Some(path.to_string())),
            file: Mutex::new(file),
            tmp,
            size: AtomicU64::new(size),
            dirty: AtomicBool::new(truncate && node.size > 0),
            refs: AtomicUsize::new(1),
        });
        let mut ws = self.writers.lock();
        // Another thread may have opened the same path meanwhile.
        if let Some(other) = ws.get(path).cloned() {
            other.refs.fetch_add(1, Ordering::Relaxed);
            let _ = fs::remove_file(&w.tmp);
            if truncate {
                other.truncate(0)?;
            }
            return Ok(other);
        }
        ws.insert(path.to_string(), w.clone());
        Ok(w)
    }

    /// Makes the writer's content the new version of its file in the tree.
    ///
    /// `closing`: the last handle closed. Then the temporary file becomes
    /// the staged version and the writer leaves the map, in one step under
    /// the tree lock, so that a rename or an open in between cannot lose
    /// data. If another handle opened the writer again meanwhile, nothing
    /// happens; that handle publishes later.
    fn publish(&self, w: &Arc<Writer>, closing: bool) -> Result<()> {
        let staged_path = self.new_tmp();
        if !closing {
            let f = w.file.lock();
            let mut src = f.try_clone()?;
            src.seek(SeekFrom::Start(0))?;
            let mut dst = File::create(&staged_path)?;
            std::io::copy(&mut (&mut src).take(w.size()), &mut dst)?;
            dst.sync_all()?;
        }
        let mtime = now_secs();
        let user = self.cfg.user.clone();
        let mut staged_tmp = Some(staged_path);
        let r = self.with_tree(|st, src| {
            // Path under the tree lock: rename changes it under this lock.
            let Some(path) = w.path.lock().clone() else {
                if closing {
                    let _ = fs::remove_file(&w.tmp);
                }
                return Ok(Ok(()));
            };
            let (dir, name) = parent_and_name(&path);
            // Load the parent first: after this point nothing needs a fetch,
            // so the side effects below run once.
            if let Err(e) = st.tree.dir(&dir, src)? {
                return Ok(Err(e));
            }
            if closing {
                let mut ws = self.writers.lock();
                if w.refs.load(Ordering::Acquire) > 0 {
                    return Ok(Ok(()));
                }
                if ws.get(&path).map(|x| Arc::ptr_eq(x, w)).unwrap_or(false) {
                    ws.remove(&path);
                }
                drop(ws);
                let f = w.file.lock();
                let moved = f.sync_all().and_then(|_| fs::rename(&w.tmp, staged_tmp.as_ref().unwrap()));
                if let Err(e) = moved {
                    return Ok(Err(e.into()));
                }
            }
            w.dirty.store(false, Ordering::Relaxed);
            let staged = Arc::new(Staged { path: staged_tmp.take().unwrap(), size: w.size() });
            let user = user.clone();
            let r = st.tree.modify_dir(&dir, src, mtime, move |children| match children.get_mut(&name) {
                Some(Node::File(f)) => {
                    f.size = staged.size;
                    f.mtime = mtime;
                    f.modifier = user;
                    f.content = FileContent::Local { staged };
                    Ok(((), true))
                }
                // The file was removed or replaced while open: drop the data.
                _ => Ok(((), false)),
            })?;
            if r.is_ok() {
                self.note_change(st);
            }
            Ok(r)
        });
        if let Some(p) = staged_tmp {
            let _ = fs::remove_file(p);
        }
        match r {
            Ok(()) | Err(Error::NotFound) | Err(Error::NotDir) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Closes one write handle. The last close publishes the content.
    pub fn release_writer(&self, path: &str, w: &Arc<Writer>) -> Result<()> {
        let lock_path = w.path.lock().clone().unwrap_or_else(|| path.to_string());
        if w.refs.fetch_sub(1, Ordering::AcqRel) > 1 {
            self.release_lock(&lock_path, false);
            return Ok(());
        }
        let dirty = w.dirty.load(Ordering::Relaxed);
        let r = if dirty {
            self.publish(w, true)
        } else {
            let mut ws = self.writers.lock();
            if w.refs.load(Ordering::Acquire) == 0 {
                if let Some(p) = w.path.lock().clone() {
                    if ws.get(&p).map(|x| Arc::ptr_eq(x, w)).unwrap_or(false) {
                        ws.remove(&p);
                    }
                }
                let _ = fs::remove_file(&w.tmp);
            }
            Ok(())
        };
        if r.is_err() {
            // Keep nothing half done: drop the writer.
            let mut ws = self.writers.lock();
            if let Some(p) = w.path.lock().clone() {
                if ws.get(&p).map(|x| Arc::ptr_eq(x, w)).unwrap_or(false) && w.refs.load(Ordering::Acquire) == 0 {
                    ws.remove(&p);
                }
            }
        }
        let cur = w.path.lock().clone();
        self.release_lock(cur.as_deref().unwrap_or(&lock_path), dirty && cur.is_some());
        r
    }

    /// Detaches the writer of `path`: its content is dropped on close.
    fn detach_writer(ws: &mut HashMap<String, Arc<Writer>>, path: &str) {
        if let Some(w) = ws.remove(path) {
            *w.path.lock() = None;
        }
    }

    /// Publishes the current content of an open writer and waits until it
    /// is committed.
    pub fn fsync(&self, _path: &str, w: &Arc<Writer>) -> Result<()> {
        let cur = w.path.lock().clone();
        if cur.is_some() && w.dirty.load(Ordering::Relaxed) {
            self.publish(w, false)?;
        }
        self.sync_all()
    }

    /// Waits until every change made so far is committed.
    pub fn sync_all(&self) -> Result<()> {
        let mut st = self.st.lock();
        let gen = st.change_gen;
        if !st.tree.is_dirty() {
            return Ok(());
        }
        st.flush = true;
        self.cv.notify_all();
        let deadline = Instant::now() + Duration::from_secs(300);
        while st.committed_gen < gen {
            if self.cv.wait_until(&mut st, deadline).timed_out() {
                return Err(Error::Server(st.last_error.clone().unwrap_or_else(|| "commit timeout".into())));
            }
        }
        Ok(())
    }

    pub fn create(&self, path: &str) -> Result<()> {
        self.check_writable()?;
        let (dir, name) = parent_and_name(path);
        check_name(&name)?;
        let mtime = now_secs();
        let user = self.cfg.user.clone();
        self.with_tree(|st, src| {
            let name = name.clone();
            let user = user.clone();
            let r = st.tree.modify_dir(&dir, src, mtime, move |children| {
                if children.contains_key(&name) {
                    return Err(Error::Exists);
                }
                children.insert(
                    name,
                    Node::File(FileNode {
                        size: 0,
                        mtime,
                        modifier: user,
                        content: FileContent::Remote { id: EMPTY_SHA1.into() },
                    }),
                );
                Ok(((), true))
            })?;
            if r.is_ok() {
                self.note_change(st);
            }
            Ok(r)
        })
    }

    pub fn mkdir(&self, path: &str) -> Result<()> {
        self.check_writable()?;
        let (dir, name) = parent_and_name(path);
        check_name(&name)?;
        let mtime = now_secs();
        self.with_tree(|st, src| {
            let name = name.clone();
            let r = st.tree.modify_dir(&dir, src, mtime, move |children| {
                if children.contains_key(&name) {
                    return Err(Error::Exists);
                }
                children.insert(name, Node::Dir(DirNode::new_empty(mtime)));
                Ok(((), true))
            })?;
            if r.is_ok() {
                self.note_change(st);
            }
            Ok(r)
        })
    }

    /// Removes a file (`dir == false`) or an empty directory.
    pub fn remove(&self, path: &str, dir: bool) -> Result<()> {
        self.check_writable()?;
        let (parent, name) = parent_and_name(path);
        if name.is_empty() {
            return Err(Error::PermissionDenied);
        }
        if dir {
            // Load the directory to see whether it is empty.
            let empty = self.with_tree(|st, src| match st.tree.dir(path, src)? {
                Ok(d) => Ok(Ok(d.children().map(|c| c.is_empty()).unwrap_or(false))),
                Err(e) => Ok(Err(e)),
            })?;
            if !empty {
                return Err(Error::NotEmpty);
            }
        } else if self.cfg.locks && self.locked_by_others(&parent).contains(&name) {
            return Err(Error::Locked);
        }
        let mtime = now_secs();
        self.with_tree(|st, src| {
            let name = name.clone();
            let r = st.tree.modify_dir(&parent, src, mtime, move |children| match children.get(&name) {
                None => Err(Error::NotFound),
                Some(Node::Dir(_)) if !dir => Err(Error::IsDir),
                Some(Node::File(_)) if dir => Err(Error::NotDir),
                Some(_) => {
                    children.remove(&name);
                    Ok(((), true))
                }
            })?;
            if r.is_ok() {
                self.note_change(st);
                if !dir {
                    Self::detach_writer(&mut self.writers.lock(), path);
                }
            }
            Ok(r)
        })
    }

    /// Renames inside this library. Replaces a file or an empty directory
    /// at `to`.
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.check_writable()?;
        let (fp, fname) = parent_and_name(from);
        let (tp, tname) = parent_and_name(to);
        check_name(&tname)?;
        if fname.is_empty() || tname.is_empty() {
            return Err(Error::PermissionDenied);
        }
        if from == to {
            return Ok(());
        }
        if to.starts_with(&format!("{}/", from.trim_end_matches('/'))) {
            return Err(Error::Invalid("cannot move a directory into itself".into()));
        }
        if self.cfg.locks && self.locked_by_others(&fp).contains(&fname) {
            return Err(Error::Locked);
        }
        let mtime = now_secs();
        self.with_tree(|st, src| {
            // Load both parents and a directory at the target first, so
            // that no fetch is needed between the two changes below.
            if let Err(e) = st.tree.dir(&fp, src)? {
                return Ok(Err(e));
            }
            if let Err(e) = st.tree.dir(&tp, src)? {
                return Ok(Err(e));
            }
            if let Ok(Some(Node::Dir(_))) = st.tree.get(to, src)? {
                let _ = st.tree.dir(to, src)?;
            }
            // Check the target.
            let target_ok: Result<()> = {
                let src_is_dir = matches!(st.tree.get(from, src)?, Ok(Some(Node::Dir(_))));
                match st.tree.get(from, src)? {
                    Ok(Some(_)) => {}
                    Ok(None) => return Ok(Err(Error::NotFound)),
                    Err(e) => return Ok(Err(e)),
                }
                match st.tree.get(to, src)? {
                    Ok(Some(Node::Dir(d))) => {
                        if !src_is_dir {
                            Err(Error::IsDir)
                        } else if d.children().map(|c| !c.is_empty()).unwrap_or(true) {
                            Err(Error::NotEmpty)
                        } else {
                            Ok(())
                        }
                    }
                    Ok(Some(Node::File(_))) if src_is_dir => Err(Error::NotDir),
                    _ => Ok(()),
                }
            };
            if let Err(e) = target_ok {
                return Ok(Err(e));
            }
            let fname = fname.clone();
            let taken = st.tree.modify_dir(&fp, src, mtime, move |c| match c.remove(&fname) {
                Some(n) => Ok((n, true)),
                None => Err(Error::NotFound),
            })?;
            let node = match taken {
                Ok(n) => n,
                Err(e) => return Ok(Err(e)),
            };
            let tname = tname.clone();
            let r = st.tree.modify_dir(&tp, src, mtime, move |c| {
                c.insert(tname, node);
                Ok(((), true))
            })?;
            if r.is_ok() {
                self.note_change(st);
                // Writers follow the path; a writer of a replaced file
                // is detached.
                let mut ws = self.writers.lock();
                let moved: Vec<(String, Arc<Writer>)> = ws
                    .iter()
                    .filter(|(p, _)| *p == from || p.starts_with(&format!("{from}/")))
                    .map(|(p, w)| (p.clone(), w.clone()))
                    .collect();
                for (p, _) in &moved {
                    ws.remove(p);
                }
                Self::detach_writer(&mut ws, to);
                for (p, w) in moved {
                    let np = format!("{to}{}", &p[from.len()..]);
                    *w.path.lock() = Some(np.clone());
                    ws.insert(np, w);
                }
            }
            Ok(r)
        })
    }

    /// Changes the size (with no open writer) or the mtime of a path.
    pub fn set_attr(&self, path: &str, size: Option<u64>, mtime: Option<i64>) -> Result<()> {
        self.check_writable()?;
        if let Some(size) = size {
            let w = self.open_write(path, size == 0)?;
            let r = w.truncate(size);
            self.release_writer(path, &w)?;
            r?;
        }
        if let Some(mtime) = mtime {
            let (dir, name) = parent_and_name(path);
            if name.is_empty() {
                return Ok(());
            }
            let now = now_secs();
            self.with_tree(|st, src| {
                let name = name.clone();
                let r = st.tree.modify_dir(&dir, src, now, move |c| match c.get_mut(&name) {
                    Some(Node::File(f)) if f.mtime != mtime => {
                        f.mtime = mtime;
                        Ok(((), true))
                    }
                    Some(Node::Dir(d)) if d.mtime != mtime => {
                        d.mtime = mtime;
                        Ok(((), true))
                    }
                    Some(_) => Ok(((), false)),
                    None => Err(Error::NotFound),
                })?;
                Ok(r)
            })?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // worker
    // ------------------------------------------------------------------

    /// Stops the worker after it commits pending changes.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.cv.notify_all();
        if let Some(h) = self.worker.lock().take() {
            let _ = h.join();
        }
    }

    /// Stops the worker without committing (for example, after the token
    /// was revoked). Changes that are not committed are lost.
    pub fn abort(&self) {
        self.abort.store(true, Ordering::Relaxed);
        if self.st.lock().tree.is_dirty() {
            warn!(repo = %self.id, "stopping with changes that are not committed");
        }
        self.shutdown();
    }

    fn worker_loop(self: Arc<Self>) {
        let mut last_poll = Instant::now();
        let mut backoff = Duration::from_secs(0);
        let mut retry_at: Option<Instant> = None;
        loop {
            let commit_due;
            {
                let mut st = self.st.lock();
                loop {
                    let now = Instant::now();
                    let stopping = self.shutdown.load(Ordering::Relaxed);
                    let dirty = st.tree.is_dirty();
                    if stopping && (!dirty || backoff >= Duration::from_secs(30) || self.abort.load(Ordering::Relaxed)) {
                        drop(st);
                        self.unlock_committed();
                        return;
                    }
                    let mut deadline = last_poll + self.cfg.poll;
                    let mut due = false;
                    if dirty {
                        let quiet_at = st.last_change.map(|t| t + self.cfg.quiet).unwrap_or(now);
                        let max_at = st.first_change.map(|t| t + self.cfg.max_delay).unwrap_or(now);
                        let mut at = quiet_at.min(max_at);
                        if st.flush || stopping || st.changes >= self.cfg.max_changes {
                            at = now;
                        }
                        if let Some(r) = retry_at {
                            at = at.max(r);
                        }
                        if at <= now {
                            due = true;
                        } else {
                            deadline = deadline.min(at);
                        }
                    }
                    if due || deadline <= now {
                        commit_due = due;
                        break;
                    }
                    self.cv.wait_until(&mut st, deadline);
                }
            }
            if commit_due {
                match self.commit_once() {
                    Ok(()) => {
                        backoff = Duration::from_secs(0);
                        retry_at = None;
                        self.st.lock().last_error = None;
                    }
                    Err(e) => {
                        warn!(repo = %self.id, "commit failed: {e}");
                        if matches!(e, Error::PermissionDenied | Error::ReadOnly) {
                            self.writable.store(false, Ordering::Relaxed);
                        }
                        backoff = (backoff * 2).clamp(Duration::from_secs(1), Duration::from_secs(60));
                        retry_at = Some(Instant::now() + backoff);
                        let mut st = self.st.lock();
                        st.last_error = Some(e.to_string());
                        self.cv.notify_all();
                    }
                }
                self.unlock_committed();
            } else {
                last_poll = Instant::now();
                if let Err(e) = self.poll_remote() {
                    debug!(repo = %self.id, "poll failed: {e}");
                    if matches!(e, Error::NotFound | Error::Unauthorized) {
                        self.st.lock().last_error = Some(e.to_string());
                    }
                }
            }
        }
    }

    fn unlock_committed(&self) {
        if !self.cfg.locks {
            return;
        }
        let ready: Vec<String> = {
            let st = self.st.lock();
            st.locks
                .iter()
                .filter(|(_, l)| l.writers == 0 && l.pending_gen <= st.committed_gen)
                .map(|(p, _)| p.clone())
                .collect()
        };
        if ready.is_empty() {
            return;
        }
        for p in &ready {
            if let Err(e) = self.api.unlock_file(&self.id, p) {
                debug!(repo = %self.id, path = %p, "unlock failed: {e}");
            }
        }
        let mut st = self.st.lock();
        for p in &ready {
            if st.locks.get(p).map(|l| l.writers == 0).unwrap_or(false) {
                st.locks.remove(p);
            }
        }
        self.save_lock_state(&st);
    }

    /// Merges the server head into the tree when it moved.
    fn poll_remote(&self) -> Result<()> {
        let head = self.sync.get_head()?;
        if head == self.st.lock().head.commit_id {
            return Ok(());
        }
        let commit = self.sync.get_commit(&head)?;
        self.apply_remote(commit)
    }

    fn apply_remote(&self, commit: Commit) -> Result<()> {
        let root = commit.root_id.clone();
        let changed = self.with_tree(|st, src| {
            let c = st.tree.rebase(&root, src)?;
            Ok(Ok(c))
        })?;
        let mut st = self.st.lock();
        debug!(repo = %self.id, head = %commit.commit_id, ?changed, "merged remote head");
        st.head = commit;
        st.lock_cache.clear();
        Ok(())
    }

    fn upload_file(&self, staged: &Staged, files: &mut Vec<(String, Vec<u8>)>) -> Result<(String, u64)> {
        let f = File::open(&staged.path)?;
        let chunks = chunker::chunk_stream(f, |c, data| {
            self.store.put_block(&self.id, &c.id, data).map(|_| ()).map_err(std::io::Error::other)
        })?;
        let ids: Vec<String> = chunks.iter().map(|c| c.id.clone()).collect();
        let mut uniq: Vec<String> = ids.clone();
        uniq.sort();
        uniq.dedup();
        let needed: HashSet<String> = self.sync.check_blocks(&uniq)?.into_iter().collect();
        let sf = File::open(&staged.path)?;
        let mut sent = HashSet::new();
        for c in &chunks {
            if needed.contains(&c.id) && sent.insert(c.id.clone()) {
                let mut buf = vec![0u8; c.len];
                sf.read_exact_at(&mut buf, c.offset)?;
                self.sync.put_block(&c.id, buf)?;
            }
        }
        let size: u64 = chunks.iter().map(|c| c.len as u64).sum();
        let fobj = SeafFile { size, block_ids: ids };
        let (id, data) = fobj.encode();
        if id != EMPTY_SHA1 {
            self.store.put_fs_raw(&self.id, &id, &data)?;
            files.push((id.clone(), data));
            self.block_maps.lock().insert(id.clone(), Arc::new(chunks.iter().map(|c| c.len as u64).collect()));
        }
        Ok((id, size))
    }

    fn upload_dir(
        &self,
        d: &SnapDir,
        objs: &mut Vec<(String, Vec<u8>)>,
        res: &mut CommitResult,
        names: &mut Vec<String>,
    ) -> Result<String> {
        let mut ents = Vec::with_capacity(d.children.len());
        for c in &d.children {
            match c {
                SnapNode::Clean(de) => ents.push(de.clone()),
                SnapNode::File { name, mtime, modifier, staged } => {
                    let (id, size) = self.upload_file(staged, objs)?;
                    res.files.push((staged.clone(), id.clone()));
                    names.push(name.clone());
                    ents.push(Dirent::new_file(name, &id, *mtime, modifier, size as i64));
                }
                SnapNode::Dir(sd) => {
                    let id = self.upload_dir(sd, objs, res, names)?;
                    ents.push(Dirent::new_dir(&sd.name, &id, sd.mtime));
                }
            }
        }
        let (id, data) = SeafDir::new(ents).encode();
        if id != EMPTY_SHA1 {
            self.store.put_fs_raw(&self.id, &id, &data)?;
            objs.push((id.clone(), data));
        }
        res.dirs.insert(d.node_id, (d.version, id.clone()));
        Ok(id)
    }

    /// Uploads the dirty part of the tree as one commit.
    fn commit_once(&self) -> Result<()> {
        let (snap, base, gen) = {
            let mut st = self.st.lock();
            if !st.tree.is_dirty() {
                st.flush = false;
                return Ok(());
            }
            st.changes = 0;
            st.first_change = None;
            st.last_change = None;
            st.flush = false;
            (st.tree.snapshot(), st.head.clone(), st.change_gen)
        };
        let mut objs = Vec::new();
        let mut res = CommitResult::default();
        let mut names = Vec::new();
        let root_id = self.upload_dir(&snap, &mut objs, &mut res, &mut names)?;
        if root_id == base.root_id {
            // Nothing changed in content (for example create then delete).
            let mut st = self.st.lock();
            st.tree.mark_committed(&res);
            st.committed_gen = st.committed_gen.max(gen);
            self.cv.notify_all();
            return Ok(());
        }
        objs.sort_by(|a, b| a.0.cmp(&b.0));
        objs.dedup_by(|a, b| a.0 == b.0);
        let ids: Vec<String> = objs.iter().map(|o| o.0.clone()).collect();
        let needed: HashSet<String> = self.sync.check_fs(&ids)?.into_iter().collect();
        let send: Vec<(String, Vec<u8>)> = objs.into_iter().filter(|o| needed.contains(&o.0)).collect();
        self.sync.recv_fs(&send)?;

        let desc = diff_description(&base.root_id, &root_id, |id| self.store.get_dir(&self.id, id))
            .unwrap_or_else(|| describe(&names));
        let commit = Commit::new_child(&base, &root_id, &self.cfg.user, &desc, now_secs(), &self.cfg.device_name);
        self.sync.put_commit(&commit)?;
        self.sync.update_head(&commit.commit_id)?;
        info!(repo = %self.id, commit = %commit.commit_id, files = names.len(), "committed");

        let head_id = self.sync.get_head()?;
        let head = if head_id == commit.commit_id { commit } else { self.sync.get_commit(&head_id)? };
        {
            let mut st = self.st.lock();
            st.tree.mark_committed(&res);
            st.committed_gen = st.committed_gen.max(gen);
            if head.root_id == root_id {
                st.head = head;
                self.cv.notify_all();
                return Ok(());
            }
        }
        // The server merged our commit with other changes.
        let r = self.apply_remote(head);
        self.cv.notify_all();
        r
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.staging);
    }
}

/// Commit description in the format of the Seafile desktop client
/// (same wording as `diff_results_to_description()` in seafile-server).
/// `None` when a directory object is not in the local store.
pub(crate) fn diff_description(
    old_root: &str,
    new_root: &str,
    load: impl Fn(&str) -> Option<SeafDir>,
) -> Option<String> {
    #[derive(Default)]
    struct D {
        added: Vec<(String, String)>,
        deleted: Vec<(String, String)>,
        modified: Vec<String>,
        added_dirs: Vec<String>,
        removed_dirs: Vec<String>,
    }
    fn entries(id: &str, load: &dyn Fn(&str) -> Option<SeafDir>) -> Option<Vec<Dirent>> {
        if id == EMPTY_SHA1 {
            return Some(Vec::new());
        }
        load(id).map(|d| d.entries)
    }
    fn walk(old: &str, new: &str, prefix: &str, load: &dyn Fn(&str) -> Option<SeafDir>, d: &mut D) -> Option<()> {
        if old == new {
            return Some(());
        }
        let o = entries(old, load)?;
        let n = entries(new, load)?;
        let om: HashMap<&str, &Dirent> = o.iter().map(|e| (e.name.as_str(), e)).collect();
        let nm: HashMap<&str, &Dirent> = n.iter().map(|e| (e.name.as_str(), e)).collect();
        for e in &n {
            let path = format!("{prefix}{}", e.name);
            match om.get(e.name.as_str()) {
                None if e.is_dir() => {
                    d.added_dirs.push(path.clone());
                    walk(EMPTY_SHA1, &e.id, &format!("{path}/"), load, d)?;
                }
                None => d.added.push((path, e.id.clone())),
                Some(oe) if oe.is_dir() && e.is_dir() => walk(&oe.id, &e.id, &format!("{path}/"), load, d)?,
                Some(oe) if oe.is_dir() != e.is_dir() => {
                    if oe.is_dir() {
                        d.removed_dirs.push(path.clone());
                        d.added.push((path, e.id.clone()));
                    } else {
                        d.deleted.push((path.clone(), oe.id.clone()));
                        d.added_dirs.push(path);
                    }
                }
                Some(oe) if oe.id != e.id => d.modified.push(path),
                Some(_) => {}
            }
        }
        for e in &o {
            if !nm.contains_key(e.name.as_str()) {
                let path = format!("{prefix}{}", e.name);
                if e.is_dir() {
                    d.removed_dirs.push(path);
                } else {
                    d.deleted.push((path, e.id.clone()));
                }
            }
        }
        Some(())
    }
    let mut d = D::default();
    walk(old_root, new_root, "", &load, &mut d)?;

    // A deleted and an added file with the same content is a rename or a move.
    let mut renamed = Vec::new();
    let mut moved = Vec::new();
    let mut added = Vec::new();
    for (path, id) in d.added {
        if id != EMPTY_SHA1 {
            if let Some(i) = d.deleted.iter().position(|(_, oid)| *oid == id) {
                let (old, _) = d.deleted.remove(i);
                let parent = |p: &str| p.rsplit_once('/').map(|x| x.0.to_string()).unwrap_or_default();
                if parent(&old) == parent(&path) { renamed.push(path) } else { moved.push(path) }
                continue;
            }
        }
        added.push(path);
    }
    let base = |p: &String| p.rsplit('/').next().unwrap_or(p).to_string();
    let mut lines = Vec::new();
    let mut line = |verb: &str, list: &[String], unit: &str| {
        match list.len() {
            0 => {}
            1 => lines.push(format!("{verb} \"{}\".", base(&list[0]))),
            n => lines.push(format!("{verb} \"{}\" and {} more {unit}.", base(&list[0]), n - 1)),
        }
    };
    line("Added", &added, "files");
    let deleted: Vec<String> = d.deleted.into_iter().map(|x| x.0).collect();
    line("Deleted", &deleted, "files");
    line("Modified", &d.modified, "files");
    line("Renamed", &renamed, "files");
    line("Moved", &moved, "files");
    match d.added_dirs.len() {
        0 => {}
        1 => lines.push(format!("Added directory \"{}\".", base(&d.added_dirs[0]))),
        n => lines.push(format!("Added \"{}\" and {} more directories.", base(&d.added_dirs[0]), n - 1)),
    }
    match d.removed_dirs.len() {
        0 => {}
        1 => lines.push(format!("Removed directory \"{}\".", base(&d.removed_dirs[0]))),
        n => lines.push(format!("Removed \"{}\" and {} more directories.", base(&d.removed_dirs[0]), n - 1)),
    }
    if lines.is_empty() {
        return None;
    }
    Some(lines.join("\n"))
}

fn describe(names: &[String]) -> String {
    match names.len() {
        0 => "Changed directories through seafgw".to_string(),
        1 => format!("Modified \"{}\"", names[0]),
        n => format!("Modified \"{}\" and {} more files", names[0], n - 1),
    }
}

/// Seafile does not accept these names (see `should_ignore_on_checkout`).
pub fn check_name(name: &str) -> Result<()> {
    if name.len() > 255 {
        return Err(Error::NameTooLong);
    }
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(Error::Invalid(format!("bad name {name:?}")));
    }
    Ok(())
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn f<T: Send + Sync>() {}
    f::<Library>();
}

#[allow(dead_code)]
fn _unused(_: &Path, _: &mut dyn Write, _: &mut dyn Read) {}

#[cfg(test)]
mod desc_tests {
    use super::*;

    fn file(name: &str, id: &str) -> Dirent {
        Dirent::new_file(name, id, 0, "u", 1)
    }

    #[test]
    fn describes_like_the_desktop_client() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let c = "c".repeat(40);
        let (sub_old, sub_old_data) = SeafDir::new(vec![file("x.txt", &a)]).encode();
        let (sub_new, sub_new_data) = SeafDir::new(vec![file("y.txt", &a), file("z.txt", &b)]).encode();
        let (r_old, r_old_data) =
            SeafDir::new(vec![Dirent::new_dir("d", &sub_old, 0), file("m.txt", &b)]).encode();
        let (r_new, r_new_data) =
            SeafDir::new(vec![Dirent::new_dir("d", &sub_new, 0), file("m.txt", &c)]).encode();
        let objs: HashMap<String, Vec<u8>> = [
            (sub_old, sub_old_data),
            (sub_new, sub_new_data),
            (r_old.clone(), r_old_data),
            (r_new.clone(), r_new_data),
        ]
        .into_iter()
        .collect();
        let load = |id: &str| objs.get(id).and_then(|d| SeafDir::decode(id, d).ok());
        let d = diff_description(&r_old, &r_new, load).unwrap();
        assert_eq!(d, "Added \"z.txt\".\nModified \"m.txt\".\nRenamed \"y.txt\".");
        assert!(diff_description(&r_old, &"f".repeat(40), |_| None).is_none());
    }
}
