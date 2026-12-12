//! POSIX-style file system over all libraries of one user.
//!
//! The root directory lists the user's libraries (encrypted libraries are
//! left out). Every node has a stable inode number from [`InodeTable`].
//! Protocol adapters (FUSE, NFS, the Samba VFS module) call this API.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tracing::{info, warn};

use crate::error::{Error, Result};
use crate::inode::{InodeTable, ROOT_INO};
use crate::library::{check_name, now_secs, Kind, LibConfig, Library, ReadSrc, Stat, Writer};
use crate::store::ObjectStore;
use crate::transport::{ApiClient, RepoInfo};
use crate::tree::{join_path, split_path};

#[derive(Debug, Clone)]
pub struct FsConfig {
    /// seahub root, for example `https://seafile.example.com`.
    pub server_url: String,
    /// File server root. Default: `<server_url>/seafhttp`.
    pub fileserver_url: Option<String>,
    /// Cache and state directory of this user.
    pub cache_dir: PathBuf,
    pub block_cache_bytes: u64,
    /// `None`: use Pro locks when the server is Seafile Pro.
    pub locks: Option<bool>,
    pub lib: LibConfig,
    /// How long the library list is cached.
    pub repo_ttl: Duration,
}

#[derive(Debug, Clone)]
pub struct Attr {
    pub ino: u64,
    pub kind: Kind,
    pub size: u64,
    pub mtime: i64,
    /// Permission bits (0o755, 0o555, 0o644, 0o444).
    pub perm: u16,
}

enum Handle {
    Read { lib: Arc<Library>, src: ReadSrc },
    Write { lib: Arc<Library>, path: String, w: Arc<Writer> },
}

struct RepoList {
    at: Option<Instant>,
    /// display name -> repo
    by_name: HashMap<String, RepoInfo>,
}

pub struct SeafFs {
    api: Arc<ApiClient>,
    fileserver: String,
    store: Arc<ObjectStore>,
    inodes: InodeTable,
    lib_cfg: Arc<LibConfig>,
    repo_ttl: Duration,
    repos: Mutex<RepoList>,
    libs: Mutex<HashMap<String, Arc<Library>>>,
    opening: Mutex<()>,
    handles: Mutex<HashMap<u64, Handle>>,
    /// Last attributes of removed or replaced files, for handles that are
    /// still open (POSIX: an unlinked open file stays usable).
    orphans: Mutex<HashMap<u64, Attr>>,
    next_fh: AtomicU64,
    quota: Mutex<Option<(Instant, u64, u64)>>,
}

/// Internal path: "/<repo_id>/<path>".
struct Loc {
    repo: String,
    path: String,
}

fn parse_internal(p: &str) -> Option<Loc> {
    let rest = p.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }
    let (repo, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    Some(Loc { repo: repo.to_string(), path: path.to_string() })
}

fn display_names(repos: Vec<RepoInfo>) -> HashMap<String, RepoInfo> {
    let mut count: HashMap<String, usize> = HashMap::new();
    for r in &repos {
        *count.entry(r.name.clone()).or_default() += 1;
    }
    let mut out = HashMap::new();
    for r in repos {
        let mut name = r.name.replace('/', "_");
        if count[&r.name] > 1 {
            name = format!("{name} ({})", &r.id[..8.min(r.id.len())]);
        }
        out.insert(name, r);
    }
    out
}

impl SeafFs {
    pub fn new(cfg: FsConfig, api: ApiClient) -> Result<SeafFs> {
        let api = Arc::new(api);
        std::fs::create_dir_all(&cfg.cache_dir)?;
        let store = Arc::new(ObjectStore::open(&cfg.cache_dir.join("objects"), cfg.block_cache_bytes)?);
        let inodes = InodeTable::open(&cfg.cache_dir.join("inodes.db"))?;
        let mut lib = cfg.lib.clone();
        lib.state_dir = cfg.cache_dir.clone();
        lib.locks = match cfg.locks {
            Some(l) => l,
            None => match api.server_info() {
                Ok(i) => i.is_pro(),
                Err(e) => {
                    warn!("server-info failed, file locks off: {e}");
                    false
                }
            },
        };
        if lib.user.is_empty() {
            lib.user = api.account_info()?.email;
        }
        info!(user = %lib.user, locks = lib.locks, "file system ready");
        let fileserver = cfg
            .fileserver_url
            .clone()
            .unwrap_or_else(|| format!("{}/seafhttp", cfg.server_url.trim_end_matches('/')));
        Ok(SeafFs {
            api,
            fileserver,
            store,
            inodes,
            lib_cfg: Arc::new(lib),
            repo_ttl: cfg.repo_ttl,
            repos: Mutex::new(RepoList { at: None, by_name: HashMap::new() }),
            libs: Mutex::new(HashMap::new()),
            opening: Mutex::new(()),
            handles: Mutex::new(HashMap::new()),
            orphans: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            quota: Mutex::new(None),
        })
    }

    pub fn locks_enabled(&self) -> bool {
        self.lib_cfg.locks
    }

    pub fn user(&self) -> &str {
        &self.lib_cfg.user
    }

    fn repo_list(&self, force: bool) -> Result<HashMap<String, RepoInfo>> {
        {
            let r = self.repos.lock();
            if let Some(at) = r.at {
                if !force && at.elapsed() < self.repo_ttl {
                    return Ok(r.by_name.clone());
                }
            }
        }
        let list: Vec<RepoInfo> = self.api.list_repos()?.into_iter().filter(|r| !r.encrypted).collect();
        // A library shared in several ways is listed more than once.
        let mut seen = std::collections::HashSet::new();
        let list: Vec<RepoInfo> = list.into_iter().filter(|r| seen.insert(r.id.clone())).collect();
        let by_name = display_names(list);
        let mut r = self.repos.lock();
        r.at = Some(Instant::now());
        r.by_name = by_name.clone();
        Ok(by_name)
    }

    fn repo_by_id(&self, id: &str) -> Result<RepoInfo> {
        for force in [false, true] {
            if let Some(r) = self.repo_list(force)?.into_values().find(|r| r.id == id) {
                return Ok(r);
            }
        }
        Err(Error::NotFound)
    }

    /// Returns the open library, connecting on first use.
    pub fn library(&self, repo_id: &str) -> Result<Arc<Library>> {
        if let Some(l) = self.libs.lock().get(repo_id) {
            return Ok(l.clone());
        }
        let _g = self.opening.lock();
        if let Some(l) = self.libs.lock().get(repo_id) {
            return Ok(l.clone());
        }
        let info = self.repo_by_id(repo_id)?;
        let lib = Library::open(self.api.clone(), &self.fileserver, &info, self.store.clone(), self.lib_cfg.clone())?;
        self.libs.lock().insert(repo_id.to_string(), lib.clone());
        Ok(lib)
    }

    fn path_of(&self, ino: u64) -> Result<String> {
        self.inodes.path(ino)?.ok_or(Error::NotFound)
    }

    fn attr_of(&self, ipath: &str, st: &Stat, writable: bool) -> Result<Attr> {
        let ino = self.inodes.ino(ipath)?;
        let w = writable && !st.locked;
        let perm = match (st.kind, w) {
            (Kind::Dir, true) => 0o755,
            (Kind::Dir, false) => 0o555,
            (Kind::File, true) => 0o644,
            (Kind::File, false) => 0o444,
        };
        Ok(Attr { ino, kind: st.kind, size: st.size, mtime: st.mtime, perm })
    }

    fn root_attr(&self) -> Attr {
        Attr { ino: ROOT_INO, kind: Kind::Dir, size: 0, mtime: now_secs(), perm: 0o555 }
    }

    pub fn getattr(&self, ino: u64) -> Result<Attr> {
        self.getattr_fh(ino, None)
    }

    /// Attributes of `ino`; with an open handle, also of a removed file.
    pub fn getattr_fh(&self, ino: u64, fh: Option<u64>) -> Result<Attr> {
        if ino == ROOT_INO {
            return Ok(self.root_attr());
        }
        let r = (|| {
            let ip = self.path_of(ino)?;
            let loc = parse_internal(&ip).ok_or(Error::NotFound)?;
            let lib = self.library(&loc.repo)?;
            let st = lib.stat(&loc.path)?;
            self.attr_of(&ip, &st, lib.writable())
        })();
        let mut a = match r {
            Err(Error::NotFound) => self.orphans.lock().get(&ino).cloned().ok_or(Error::NotFound)?,
            r => r?,
        };
        if let Some(fh) = fh {
            if let Some(Handle::Write { w, .. }) = self.handles.lock().get(&fh) {
                if a.ino == ino {
                    a.size = w.size();
                }
            }
        }
        Ok(a)
    }

    /// Inode of the parent directory of `ino` (the root is its own parent).
    pub fn parent(&self, ino: u64) -> Result<u64> {
        if ino == ROOT_INO {
            return Ok(ROOT_INO);
        }
        let ip = self.path_of(ino)?;
        let loc = parse_internal(&ip).ok_or(Error::NotFound)?;
        if loc.path == "/" {
            return Ok(ROOT_INO);
        }
        let comps = split_path(&loc.path);
        let parent = comps[..comps.len() - 1].join("/");
        self.inodes.ino(&format!("/{}{}{}", loc.repo, if parent.is_empty() { "" } else { "/" }, parent))
    }

    /// Keeps the attributes of a file that is about to disappear.
    fn keep_orphan(&self, ipath: &str) {
        let Ok(Some(ino)) = self.inodes.lookup(ipath) else { return };
        let Some(loc) = parse_internal(ipath) else { return };
        let Ok(lib) = self.library(&loc.repo) else { return };
        let Ok(st) = lib.stat(&loc.path) else { return };
        if st.kind != Kind::File {
            return;
        }
        if let Ok(a) = self.attr_of(ipath, &st, lib.writable()) {
            let mut o = self.orphans.lock();
            if o.len() >= 4096 {
                o.clear();
            }
            o.insert(ino, a);
        }
    }

    pub fn lookup(&self, parent: u64, name: &str) -> Result<Attr> {
        if parent == ROOT_INO {
            let repos = self.repo_list(false)?;
            let r = repos.get(name).ok_or(Error::NotFound)?;
            let lib = self.library(&r.id)?;
            let st = lib.stat("/")?;
            return self.attr_of(&format!("/{}", r.id), &st, lib.writable());
        }
        let pp = self.path_of(parent)?;
        let loc = parse_internal(&pp).ok_or(Error::NotFound)?;
        let lib = self.library(&loc.repo)?;
        let path = join_path(&loc.path, name);
        let st = lib.stat(&path)?;
        self.attr_of(&format!("/{}{}", loc.repo, path), &st, lib.writable())
    }

    pub fn readdir(&self, ino: u64) -> Result<Vec<(String, Attr)>> {
        if ino == ROOT_INO {
            let repos = self.repo_list(false)?;
            let mut out = Vec::new();
            for (name, r) in repos {
                let ino = self.inodes.ino(&format!("/{}", r.id))?;
                let perm = if r.writable() { 0o755 } else { 0o555 };
                out.push((name, Attr { ino, kind: Kind::Dir, size: 0, mtime: r.mtime, perm }));
            }
            out.sort_by(|a, b| a.0.cmp(&b.0));
            return Ok(out);
        }
        let ip = self.path_of(ino)?;
        let loc = parse_internal(&ip).ok_or(Error::NotFound)?;
        let lib = self.library(&loc.repo)?;
        let mut out = Vec::new();
        for (name, st) in lib.list(&loc.path)? {
            let child = format!("/{}{}", loc.repo, join_path(&loc.path, &name));
            out.push((name, self.attr_of(&child, &st, lib.writable())?));
        }
        Ok(out)
    }

    fn loc_of(&self, ino: u64) -> Result<(Arc<Library>, Loc)> {
        if ino == ROOT_INO {
            return Err(Error::PermissionDenied);
        }
        let ip = self.path_of(ino)?;
        let loc = parse_internal(&ip).ok_or(Error::NotFound)?;
        Ok((self.library(&loc.repo)?, loc))
    }

    fn new_handle(&self, h: Handle) -> u64 {
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        self.handles.lock().insert(fh, h);
        fh
    }

    pub fn open(&self, ino: u64, write: bool, truncate: bool) -> Result<u64> {
        let (lib, loc) = self.loc_of(ino)?;
        if write {
            let w = lib.open_write(&loc.path, truncate)?;
            Ok(self.new_handle(Handle::Write { lib, path: loc.path, w }))
        } else {
            let src = lib.open_read(&loc.path)?;
            Ok(self.new_handle(Handle::Read { lib, src }))
        }
    }

    pub fn create(&self, parent: u64, name: &str) -> Result<(Attr, u64)> {
        check_name(name)?;
        let (lib, loc) = self.loc_of(parent)?;
        let path = join_path(&loc.path, name);
        lib.create(&path)?;
        let w = lib.open_write(&path, true)?;
        let st = lib.stat(&path)?;
        let attr = self.attr_of(&format!("/{}{}", loc.repo, path), &st, lib.writable())?;
        Ok((attr, self.new_handle(Handle::Write { lib, path, w })))
    }

    pub fn read(&self, fh: u64, off: u64, size: usize) -> Result<Vec<u8>> {
        let (lib, src) = match self.handles.lock().get(&fh) {
            Some(Handle::Read { lib, src }) => (lib.clone(), src.clone()),
            Some(Handle::Write { lib, w, .. }) => (lib.clone(), ReadSrc::Writer(w.clone())),
            None => return Err(Error::Invalid("bad file handle".into())),
        };
        lib.read(&src, off, size)
    }

    pub fn write(&self, fh: u64, off: u64, data: &[u8]) -> Result<usize> {
        let w = match self.handles.lock().get(&fh) {
            Some(Handle::Write { w, .. }) => w.clone(),
            Some(Handle::Read { .. }) => return Err(Error::Invalid("handle not open for writing".into())),
            None => return Err(Error::Invalid("bad file handle".into())),
        };
        w.write(off, data)
    }

    pub fn fsync(&self, fh: u64) -> Result<()> {
        let h = match self.handles.lock().get(&fh) {
            Some(Handle::Write { lib, path, w }) => Some((lib.clone(), path.clone(), w.clone())),
            _ => None,
        };
        if let Some((lib, path, w)) = h {
            lib.fsync(&path, &w)?;
        }
        Ok(())
    }

    /// A descriptor with the content of an open handle: the writable copy
    /// for a write handle, a read-only file for a read handle.
    pub fn handle_file(&self, fh: u64) -> Result<std::fs::File> {
        let (lib, src) = match self.handles.lock().get(&fh) {
            Some(Handle::Read { lib, src }) => (lib.clone(), src.clone()),
            Some(Handle::Write { lib, w, .. }) => (lib.clone(), ReadSrc::Writer(w.clone())),
            None => return Err(Error::Invalid("bad file handle".into())),
        };
        lib.read_file(&src)
    }

    /// Records that a write handle's file was changed through its
    /// descriptor.
    pub fn mark_written(&self, fh: u64) {
        if let Some(Handle::Write { w, .. }) = self.handles.lock().get(&fh) {
            w.mark_dirty();
        }
    }

    /// Attributes of a path such as `/<library>/dir/file` ("/" is the root).
    pub fn resolve(&self, path: &str) -> Result<Attr> {
        let mut a = self.getattr(ROOT_INO)?;
        for c in path.split('/').filter(|c| !c.is_empty()) {
            if a.kind != Kind::Dir {
                return Err(Error::NotDir);
            }
            a = self.lookup(a.ino, c)?;
        }
        Ok(a)
    }

    pub fn release(&self, fh: u64) -> Result<()> {
        match self.handles.lock().remove(&fh) {
            Some(Handle::Write { lib, path, w }) => lib.release_writer(&path, &w),
            _ => Ok(()),
        }
    }

    pub fn setattr(&self, ino: u64, fh: Option<u64>, size: Option<u64>, mtime: Option<i64>) -> Result<Attr> {
        let (lib, loc) = self.loc_of(ino)?;
        let open_w = fh.and_then(|fh| match self.handles.lock().get(&fh) {
            Some(Handle::Write { w, .. }) => Some(w.clone()),
            _ => None,
        });
        match (size, open_w) {
            (Some(s), Some(w)) => {
                w.truncate(s)?;
                lib.set_attr(&loc.path, None, mtime)?;
            }
            _ => lib.set_attr(&loc.path, size, mtime)?,
        }
        self.getattr(ino)
    }

    pub fn mkdir(&self, parent: u64, name: &str) -> Result<Attr> {
        let (lib, loc) = self.loc_of(parent)?;
        let path = join_path(&loc.path, name);
        lib.mkdir(&path)?;
        let st = lib.stat(&path)?;
        self.attr_of(&format!("/{}{}", loc.repo, path), &st, lib.writable())
    }

    pub fn unlink(&self, parent: u64, name: &str) -> Result<()> {
        self.remove(parent, name, false)
    }

    pub fn rmdir(&self, parent: u64, name: &str) -> Result<()> {
        self.remove(parent, name, true)
    }

    fn remove(&self, parent: u64, name: &str, dir: bool) -> Result<()> {
        let (lib, loc) = self.loc_of(parent)?;
        let path = join_path(&loc.path, name);
        let ip = format!("/{}{}", loc.repo, path);
        if !dir {
            self.keep_orphan(&ip);
        }
        lib.remove(&path, dir)?;
        self.inodes.remove(&ip)?;
        Ok(())
    }

    pub fn rename(&self, parent: u64, name: &str, new_parent: u64, new_name: &str) -> Result<()> {
        let (lib, from) = self.loc_of(parent)?;
        let (_, to) = self.loc_of(new_parent)?;
        if from.repo != to.repo {
            return Err(Error::CrossDevice);
        }
        let fp = join_path(&from.path, name);
        let tp = join_path(&to.path, new_name);
        let tip = format!("/{}{}", to.repo, tp);
        self.keep_orphan(&tip);
        lib.rename(&fp, &tp)?;
        self.inodes.rename(&format!("/{}{}", from.repo, fp), &tip)?;
        Ok(())
    }

    /// (total bytes, used bytes) of the user's quota.
    pub fn statfs(&self) -> (u64, u64) {
        if let Some((at, t, u)) = *self.quota.lock() {
            if at.elapsed() < Duration::from_secs(60) {
                return (t, u);
            }
        }
        let (t, u) = match self.api.account_info() {
            Ok(a) => {
                let used = a.usage.max(0) as u64;
                let total = if a.total < 0 { (used + (1u64 << 40)).max(1 << 40) } else { a.total as u64 };
                (total, used)
            }
            Err(_) => (1 << 40, 0),
        };
        *self.quota.lock() = Some((Instant::now(), t, u));
        (t, u)
    }

    /// Waits until every library has committed its changes.
    pub fn sync_all(&self) -> Result<()> {
        let libs: Vec<Arc<Library>> = self.libs.lock().values().cloned().collect();
        for l in libs {
            l.sync_all()?;
        }
        Ok(())
    }

    /// Commits pending changes and stops all library workers.
    pub fn shutdown(&self) {
        let libs: Vec<Arc<Library>> = self.libs.lock().drain().map(|(_, l)| l).collect();
        for l in libs {
            l.shutdown();
        }
    }

    /// Checks that the user's token still works. `Err(Unauthorized)` means
    /// that it was revoked.
    pub fn check_auth(&self) -> Result<()> {
        self.api.account_info().map(|_| ())
    }

    /// Stops all libraries without committing.
    pub fn abort(&self) {
        let libs: Vec<Arc<Library>> = self.libs.lock().drain().map(|(_, l)| l).collect();
        for l in libs {
            l.abort();
        }
    }

    /// Path of `ino` as the user sees it (`/<library name>/<path>`), for logs.
    pub fn display_path(&self, ino: u64) -> String {
        let Ok(Some(ip)) = self.inodes.path(ino) else { return format!("<ino {ino}>") };
        let Some(loc) = parse_internal(&ip) else { return "/".into() };
        let name = self
            .repos
            .lock()
            .by_name
            .iter()
            .find(|(_, r)| r.id == loc.repo)
            .map(|(n, _)| n.clone())
            .unwrap_or(loc.repo);
        let comps = split_path(&loc.path);
        format!("/{name}/{}", comps.join("/"))
    }
}

impl Drop for SeafFs {
    fn drop(&mut self) {
        self.shutdown();
    }
}
