//! NFSv3 adapter: serves the libraries of every gateway user over NFSv3.
//!
//! NFSv3 with AUTH_SYS sends a uid with every request and nothing else, so
//! the gateway maps the uid to a gateway user ([`Sessions`]) and runs the
//! request with that user's Seafile session. Use it only in a trusted
//! network, and limit the client addresses ([`Server::set_peer_filter`]).
//!
//! Layout: the export root ([`ROOT_ID`]) holds one directory per user,
//! named like the user's SMB share (`/seafile/<user>/<library>/...`). A
//! caller sees and can open only their own directory. Each user has own
//! file ids, so the client never shares cached data of one user with
//! another (the client caches per file id, not per uid).
//!
//! File ids: every id except the export root is `slot << 48 | ino`, where
//! `slot` is the user's slot (stable, from the gateway) and `ino` the
//! stable inode number from [`seafgw_core::inode`] (the user's directory
//! is `ino` 1). A file handle holds the id only, so handles stay valid
//! after a gateway restart. A handle with another user's slot is refused.
//!
//! NFSv3 has no open and close. Writes go to a write handle that stays open
//! until no write came for [`Options::write_idle`]; then the handle is
//! closed, and the change goes into the commit queue like a closed file.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::Mutex;
use seafgw_core::fs::{Attr, SeafFs};
use seafgw_core::inode::{INO_LIMIT, ROOT_INO};
use seafgw_core::library::Kind;
use seafgw_core::Error;
use tracing::{debug, info, warn};
use zerofs_nfsserve::nfs::{
    fattr3, fileid3, filename3, fsstat3, ftype3, nfspath3, nfsstat3, nfstime3, post_op_attr, sattr3,
    set_mtime, set_size3, specdata3, writeverf3,
};
use zerofs_nfsserve::tcp::{NFSTcp, NFSTcpListener};
use zerofs_nfsserve::vfs::{AuthContext, DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};

pub use zerofs_nfsserve::tcp::PeerFilter;

/// File id of the export root.
pub const ROOT_ID: fileid3 = 1;

/// The gateway side: who is the caller?
pub trait Sessions: Send + Sync + 'static {
    /// Returns the user of this uid: their directory name in the export
    /// root, their slot and their session. The call may open a session (and
    /// ask the server for a token), so it blocks.
    fn session(&self, uid: u32, gid: u32) -> Result<UserSession, nfsstat3>;

    /// Like [`Sessions::session`], but only when the session is open
    /// already; never blocks for long.
    fn session_cached(&self, uid: u32) -> Option<UserSession>;
}

pub struct UserSession {
    pub name: String,
    pub slot: u16,
    pub fs: Arc<SeafFs>,
}

#[derive(Debug, Clone)]
pub struct Options {
    /// A write handle is closed when no write came for this long.
    pub write_idle: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options { write_idle: Duration::from_millis(1000) }
    }
}

struct OpenWrite {
    fs: Arc<SeafFs>,
    fh: u64,
    last: Mutex<Instant>,
    busy: AtomicUsize,
}

struct Inner {
    sessions: Arc<dyn Sessions>,
    opts: Options,
    writers: Mutex<HashMap<fileid3, Arc<OpenWrite>>>,
}

/// What a request runs with.
struct Ctx {
    name: String,
    slot: u16,
    fs: Arc<SeafFs>,
    uid: u32,
    gid: u32,
}

pub fn errno_to_nfs(errno: i32) -> nfsstat3 {
    match errno {
        libc::ENOENT => nfsstat3::NFS3ERR_NOENT,
        libc::EEXIST => nfsstat3::NFS3ERR_EXIST,
        libc::ENOTDIR => nfsstat3::NFS3ERR_NOTDIR,
        libc::EISDIR => nfsstat3::NFS3ERR_ISDIR,
        libc::ENOTEMPTY => nfsstat3::NFS3ERR_NOTEMPTY,
        libc::EACCES => nfsstat3::NFS3ERR_ACCES,
        libc::EPERM => nfsstat3::NFS3ERR_PERM,
        libc::EROFS => nfsstat3::NFS3ERR_ROFS,
        libc::EXDEV => nfsstat3::NFS3ERR_XDEV,
        libc::EDQUOT => nfsstat3::NFS3ERR_DQUOT,
        libc::ENOSPC => nfsstat3::NFS3ERR_NOSPC,
        libc::EINVAL => nfsstat3::NFS3ERR_INVAL,
        libc::ENAMETOOLONG => nfsstat3::NFS3ERR_NAMETOOLONG,
        libc::EFBIG => nfsstat3::NFS3ERR_FBIG,
        // A Seafile Pro lock: the client retries later.
        libc::ETXTBSY => nfsstat3::NFS3ERR_JUKEBOX,
        _ => nfsstat3::NFS3ERR_IO,
    }
}

fn nfs_err(e: Error) -> nfsstat3 {
    match e {
        Error::Unauthorized => nfsstat3::NFS3ERR_ACCES,
        // Network errors: let the client retry instead of failing.
        Error::Http(_) => nfsstat3::NFS3ERR_JUKEBOX,
        e => errno_to_nfs(e.errno()),
    }
}

fn to_id(slot: u16, ino: u64) -> fileid3 {
    (slot as u64) << 48 | ino
}

fn name_of(n: &filename3) -> Result<String, nfsstat3> {
    let s = std::str::from_utf8(&n.0).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
    if s.is_empty() || s.contains('/') || s.contains('\0') {
        return Err(nfsstat3::NFS3ERR_INVAL);
    }
    if s.len() > 255 {
        return Err(nfsstat3::NFS3ERR_NAMETOOLONG);
    }
    Ok(s.to_string())
}

fn time(secs: i64) -> nfstime3 {
    nfstime3 { seconds: secs.clamp(0, u32::MAX as i64) as u32, nseconds: 0 }
}

impl Ctx {
    /// Inode of `id` in the caller's tree. The export root has none (it is
    /// read-only).
    fn ino(&self, id: fileid3) -> Result<u64, nfsstat3> {
        if id == ROOT_ID {
            return Err(nfsstat3::NFS3ERR_ACCES);
        }
        let slot = (id >> 48) as u16;
        let ino = id & (INO_LIMIT - 1);
        if slot == 0 || ino == 0 {
            return Err(nfsstat3::NFS3ERR_BADHANDLE);
        }
        if slot != self.slot {
            return Err(nfsstat3::NFS3ERR_ACCES);
        }
        Ok(ino)
    }

    fn id(&self, ino: u64) -> fileid3 {
        to_id(self.slot, ino)
    }

    fn fattr(&self, a: &Attr) -> fattr3 {
        let dir = a.kind == Kind::Dir;
        fattr3 {
            ftype: if dir { ftype3::NF3DIR } else { ftype3::NF3REG },
            mode: a.perm as u32,
            nlink: if dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            size: if dir { 4096 } else { a.size },
            used: if dir { 4096 } else { a.size.div_ceil(4096) * 4096 },
            rdev: specdata3::default(),
            fsid: 0x5eaf_9a7e,
            fileid: self.id(a.ino),
            atime: time(a.mtime),
            mtime: time(a.mtime),
            ctime: time(a.mtime),
        }
    }
}

impl Inner {
    fn ctx(&self, auth: &AuthContext) -> Result<Ctx, nfsstat3> {
        let u = self.sessions.session(auth.uid, auth.gid)?;
        Ok(Ctx { name: u.name, slot: u.slot, fs: u.fs, uid: auth.uid, gid: auth.gid })
    }

    fn writer(&self, id: fileid3, fs: &Arc<SeafFs>) -> Option<Arc<OpenWrite>> {
        let w = self.writers.lock().get(&id).cloned()?;
        Arc::ptr_eq(&w.fs, fs).then_some(w)
    }

    /// Returns the open write handle of `id`, opening one if needed. The
    /// handle is marked busy; call [`Inner::done`] after use.
    fn take_writer(&self, c: &Ctx, id: fileid3, ino: u64) -> Result<Arc<OpenWrite>, nfsstat3> {
        let mut stale = None;
        {
            let mut m = self.writers.lock();
            if let Some(w) = m.get(&id) {
                if Arc::ptr_eq(&w.fs, &c.fs) {
                    w.busy.fetch_add(1, Ordering::SeqCst);
                    return Ok(w.clone());
                }
                // From an earlier session of this user.
                stale = m.remove(&id);
            }
        }
        if let Some(s) = stale {
            let _ = s.fs.release(s.fh);
        }
        let fh = c.fs.open(ino, true, false).map_err(nfs_err)?;
        self.insert_writer(c, id, fh)
    }

    fn insert_writer(&self, c: &Ctx, id: fileid3, fh: u64) -> Result<Arc<OpenWrite>, nfsstat3> {
        let w = Arc::new(OpenWrite {
            fs: c.fs.clone(),
            fh,
            last: Mutex::new(Instant::now()),
            busy: AtomicUsize::new(1),
        });
        let mut m = self.writers.lock();
        if let Some(old) = m.get(&id) {
            if Arc::ptr_eq(&old.fs, &c.fs) {
                // Another request opened one at the same time: use it.
                old.busy.fetch_add(1, Ordering::SeqCst);
                let old = old.clone();
                drop(m);
                let _ = c.fs.release(fh);
                return Ok(old);
            }
        }
        if let Some(old) = m.insert(id, w.clone()) {
            drop(m);
            let _ = old.fs.release(old.fh);
        }
        Ok(w)
    }

    fn done(w: &OpenWrite) {
        *w.last.lock() = Instant::now();
        w.busy.fetch_sub(1, Ordering::SeqCst);
    }

    /// Closes write handles that are idle (or all of them).
    fn reap(&self, all: bool) {
        let idle = self.opts.write_idle;
        let gone: Vec<(fileid3, Arc<OpenWrite>)> = {
            let mut m = self.writers.lock();
            let ids: Vec<fileid3> = m
                .iter()
                .filter(|(_, w)| w.busy.load(Ordering::SeqCst) == 0 && (all || w.last.lock().elapsed() >= idle))
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter().filter_map(|id| m.remove(&id).map(|w| (id, w))).collect()
        };
        for (id, w) in gone {
            debug!(id, "closing NFS write handle");
            if let Err(e) = w.fs.release(w.fh) {
                warn!(id, "close after NFS writes: {e}");
            }
        }
    }

    fn getattr(&self, c: &Ctx, id: fileid3) -> Result<fattr3, nfsstat3> {
        if id == ROOT_ID {
            return Ok(export_root(c.uid, c.gid));
        }
        let ino = c.ino(id)?;
        let fh = self.writer(id, &c.fs).map(|w| w.fh);
        let a = c.fs.getattr_fh(ino, fh).map_err(nfs_err)?;
        Ok(c.fattr(&a))
    }

    fn lookup(&self, c: &Ctx, dirid: fileid3, name: &filename3) -> Result<fileid3, nfsstat3> {
        if dirid == ROOT_ID {
            return match &name.0[..] {
                b"." | b".." => Ok(ROOT_ID),
                n if n == c.name.as_bytes() => Ok(c.id(ROOT_INO)),
                _ => Err(nfsstat3::NFS3ERR_NOENT),
            };
        }
        let dir = c.ino(dirid)?;
        match &name.0[..] {
            b"." => return Ok(dirid),
            b".." if dir == ROOT_INO => return Ok(ROOT_ID),
            b".." => return Ok(c.id(c.fs.parent(dir).map_err(nfs_err)?)),
            _ => {}
        }
        let a = c.fs.lookup(dir, &name_of(name)?).map_err(nfs_err)?;
        Ok(c.id(a.ino))
    }

    fn read(&self, c: &Ctx, id: fileid3, off: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        let ino = c.ino(id)?;
        if let Some(w) = self.writer(id, &c.fs) {
            let size = c.fs.getattr_fh(ino, Some(w.fh)).map_err(nfs_err)?.size;
            let data = c.fs.read(w.fh, off, count as usize).map_err(nfs_err)?;
            let eof = off + data.len() as u64 >= size;
            return Ok((data, eof));
        }
        let a = c.fs.getattr(ino).map_err(nfs_err)?;
        if a.kind == Kind::Dir {
            return Err(nfsstat3::NFS3ERR_ISDIR);
        }
        if off >= a.size {
            return Ok((Vec::new(), true));
        }
        let fh = c.fs.open(ino, false, false).map_err(nfs_err)?;
        let r = c.fs.read(fh, off, count as usize);
        let _ = c.fs.release(fh);
        let data = r.map_err(nfs_err)?;
        let eof = off + data.len() as u64 >= a.size;
        Ok((data, eof))
    }

    fn write(&self, c: &Ctx, id: fileid3, off: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        let ino = c.ino(id)?;
        let w = self.take_writer(c, id, ino)?;
        let r = c.fs.write(w.fh, off, data).and_then(|_| c.fs.getattr_fh(ino, Some(w.fh)));
        Inner::done(&w);
        Ok(c.fattr(&r.map_err(nfs_err)?))
    }

    fn create(&self, c: &Ctx, dirid: fileid3, name: &filename3, attr: &sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let dir = c.ino(dirid)?;
        let name = name_of(name)?;
        let (a, fh) = c.fs.create(dir, &name).map_err(nfs_err)?;
        let id = c.id(a.ino);
        let w = self.insert_writer(c, id, fh)?;
        let r = (|| {
            if let set_size3::size(s) = attr.size {
                c.fs.setattr(a.ino, Some(w.fh), Some(s), None)?;
            }
            c.fs.getattr_fh(a.ino, Some(w.fh))
        })();
        Inner::done(&w);
        Ok((id, c.fattr(&r.map_err(nfs_err)?)))
    }

    fn setattr(&self, c: &Ctx, id: fileid3, s: &sattr3) -> Result<fattr3, nfsstat3> {
        let ino = c.ino(id)?;
        let size = match s.size {
            set_size3::size(v) => Some(v),
            set_size3::Void => None,
        };
        let mtime = match &s.mtime {
            set_mtime::DONT_CHANGE => None,
            set_mtime::SET_TO_SERVER_TIME => Some(seafgw_core::library::now_secs()),
            set_mtime::SET_TO_CLIENT_TIME(t) => Some(t.seconds as i64),
        };
        // Mode, owner and atime are not stored in Seafile: accepted and
        // ignored, like on the SMB share.
        if size.is_none() && mtime.is_none() {
            return self.getattr(c, id);
        }
        if ino == ROOT_INO {
            return Err(nfsstat3::NFS3ERR_ACCES);
        }
        let w = match size {
            Some(_) => self.writer(id, &c.fs),
            None => None,
        };
        let a = c.fs.setattr(ino, w.as_ref().map(|w| w.fh), size, mtime).map_err(nfs_err)?;
        let a = match &w {
            Some(w) => c.fs.getattr_fh(ino, Some(w.fh)).map_err(nfs_err)?,
            None => a,
        };
        Ok(c.fattr(&a))
    }

    fn remove(&self, c: &Ctx, dirid: fileid3, name: &filename3) -> Result<(), nfsstat3> {
        let dir = c.ino(dirid)?;
        let name = name_of(name)?;
        let a = c.fs.lookup(dir, &name).map_err(nfs_err)?;
        if a.kind == Kind::Dir {
            c.fs.rmdir(dir, &name).map_err(nfs_err)
        } else {
            c.fs.unlink(dir, &name).map_err(nfs_err)?;
            // The written content of a removed file is not needed.
            if let Some(w) = self.writers.lock().remove(&c.id(a.ino)) {
                let _ = w.fs.release(w.fh);
            }
            Ok(())
        }
    }

    fn rename(&self, c: &Ctx, from: fileid3, fname: &filename3, to: fileid3, tname: &filename3) -> Result<(), nfsstat3> {
        let (fd, td) = (c.ino(from)?, c.ino(to)?);
        let (fname, tname) = (name_of(fname)?, name_of(tname)?);
        // A file that is replaced: its open write handle is not needed.
        let replaced = c.fs.lookup(td, &tname).ok().map(|a| c.id(a.ino));
        c.fs.rename(fd, &fname, td, &tname).map_err(nfs_err)?;
        if let Some(id) = replaced {
            if let Some(w) = self.writers.lock().remove(&id) {
                let _ = w.fs.release(w.fh);
            }
        }
        Ok(())
    }

    fn readdir(&self, c: &Ctx, dirid: fileid3, start_after: u64, max: usize) -> Result<ReadDirResult, nfsstat3> {
        let mut list = if dirid == ROOT_ID {
            // Only the caller's own directory.
            vec![(c.name.clone(), c.fs.getattr(ROOT_INO).map_err(nfs_err)?)]
        } else {
            c.fs.readdir(c.ino(dirid)?).map_err(nfs_err)?
        };
        list.sort_by(|a, b| a.0.cmp(&b.0));
        // Cookie = position + 1 in the sorted list.
        let start = start_after as usize;
        if start > list.len() {
            return Err(nfsstat3::NFS3ERR_BAD_COOKIE);
        }
        let mut entries = Vec::new();
        for (i, (name, a)) in list.iter().enumerate().skip(start).take(max.max(1)) {
            let mut a = a.clone();
            if let Some(w) = self.writer(c.id(a.ino), &c.fs) {
                if let Ok(x) = c.fs.getattr_fh(a.ino, Some(w.fh)) {
                    a = x;
                }
            }
            entries.push(DirEntry {
                fileid: c.id(a.ino),
                name: name.as_bytes().to_vec().into(),
                attr: c.fattr(&a),
                cookie: (i + 1) as u64,
            });
        }
        let end = start + entries.len() >= list.len();
        Ok(ReadDirResult { entries, end })
    }
}

/// The NFS file system (one for all users).
pub struct SeafNfs {
    inner: Arc<Inner>,
}

impl SeafNfs {
    async fn run<T, F>(&self, auth: &AuthContext, f: F) -> Result<T, nfsstat3>
    where
        T: Send + 'static,
        F: FnOnce(&Inner, &Ctx) -> Result<T, nfsstat3> + Send + 'static,
    {
        let inner = self.inner.clone();
        let auth = auth.clone();
        tokio::task::spawn_blocking(move || {
            let c = inner.ctx(&auth)?;
            f(&inner, &c)
        })
        .await
        .map_err(|_| nfsstat3::NFS3ERR_SERVERFAULT)?
    }
}

#[async_trait]
impl NFSFileSystem for SeafNfs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    fn root_dir(&self) -> fileid3 {
        ROOT_ID
    }

    async fn lookup(&self, auth: &AuthContext, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = filename.clone();
        self.run(auth, move |i, c| i.lookup(c, dirid, &name)).await
    }

    async fn getattr(&self, auth: &AuthContext, id: fileid3) -> Result<fattr3, nfsstat3> {
        match self.run(auth, move |i, c| i.getattr(c, id)).await {
            // The client mounts as root, which has no Seafile account: it
            // sees an empty root directory and nothing else.
            Err(nfsstat3::NFS3ERR_ACCES) if id == ROOT_ID => Ok(export_root(auth.uid, auth.gid)),
            r => r,
        }
    }

    async fn setattr(&self, auth: &AuthContext, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        self.run(auth, move |i, c| i.setattr(c, id, &setattr)).await
    }

    async fn read(&self, auth: &AuthContext, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        self.run(auth, move |i, c| i.read(c, id, offset, count)).await
    }

    async fn write(&self, auth: &AuthContext, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        let data = data.to_vec();
        self.run(auth, move |i, c| i.write(c, id, offset, &data)).await
    }

    async fn create(&self, auth: &AuthContext, dirid: fileid3, filename: &filename3, attr: sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = filename.clone();
        self.run(auth, move |i, c| i.create(c, dirid, &name, &attr)).await
    }

    async fn create_exclusive(&self, auth: &AuthContext, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = filename.clone();
        self.run(auth, move |i, c| {
            if i.lookup(c, dirid, &name).is_ok() {
                return Err(nfsstat3::NFS3ERR_EXIST);
            }
            i.create(c, dirid, &name, &sattr3::default()).map(|(id, _)| id)
        })
        .await
    }

    async fn mkdir(&self, auth: &AuthContext, dirid: fileid3, dirname: &filename3, _attrs: &sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = dirname.clone();
        self.run(auth, move |_, c| {
            let dir = c.ino(dirid)?;
            let a = c.fs.mkdir(dir, &name_of(&name)?).map_err(nfs_err)?;
            Ok((c.id(a.ino), c.fattr(&a)))
        })
        .await
    }

    async fn remove(&self, auth: &AuthContext, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        let name = filename.clone();
        self.run(auth, move |i, c| i.remove(c, dirid, &name)).await
    }

    async fn rename(
        &self,
        auth: &AuthContext,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        let (f, t) = (from_filename.clone(), to_filename.clone());
        self.run(auth, move |i, c| i.rename(c, from_dirid, &f, to_dirid, &t)).await
    }

    async fn readdir(&self, auth: &AuthContext, dirid: fileid3, start_after: fileid3, max_entries: usize) -> Result<ReadDirResult, nfsstat3> {
        match self.run(auth, move |i, c| i.readdir(c, dirid, start_after, max_entries)).await {
            Err(nfsstat3::NFS3ERR_ACCES) if dirid == ROOT_ID => Ok(ReadDirResult { entries: Vec::new(), end: true }),
            r => r,
        }
    }

    // NFS3ERR_NOTSUPP shows on Linux as errno 524, which programs do not
    // know; NFS3ERR_PERM gives EPERM, like the SMB share.
    async fn symlink(&self, _: &AuthContext, _: fileid3, _: &filename3, _: &nfspath3, _: &sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_PERM)
    }

    async fn readlink(&self, _: &AuthContext, _: fileid3) -> Result<nfspath3, nfsstat3> {
        Err(nfsstat3::NFS3ERR_INVAL)
    }

    async fn mknod(&self, _: &AuthContext, _: fileid3, _: &filename3, _: ftype3, _: &sattr3, _: Option<&specdata3>) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_PERM)
    }

    async fn link(&self, _: &AuthContext, _: fileid3, _: fileid3, _: &filename3) -> Result<(), nfsstat3> {
        Err(nfsstat3::NFS3ERR_PERM)
    }

    async fn commit(&self, auth: &AuthContext, fileid: fileid3, _offset: u64, _count: u32) -> Result<writeverf3, nfsstat3> {
        self.run(auth, move |i, c| {
            if let Some(w) = i.writer(fileid, &c.fs) {
                c.fs.fsync(w.fh).map_err(nfs_err)?;
            }
            Ok(())
        })
        .await?;
        Ok(self.get_write_verf())
    }

    async fn fsstat(&self, auth: &AuthContext, fileid: fileid3) -> Result<fsstat3, nfsstat3> {
        if fileid == ROOT_ID && self.inner.sessions.session_cached(auth.uid).is_none() {
            let a = self.getattr(auth, fileid).await?;
            return Ok(fsstat3 {
                obj_attributes: post_op_attr::attributes(a),
                tbytes: 0,
                fbytes: 0,
                abytes: 0,
                tfiles: 0,
                ffiles: 0,
                afiles: 0,
                invarsec: 0,
            });
        }
        self.run(auth, move |i, c| {
            let attr = i.getattr(c, fileid).ok();
            let (total, used) = c.fs.statfs();
            let free = total.saturating_sub(used);
            Ok(fsstat3 {
                obj_attributes: match attr {
                    Some(a) => post_op_attr::attributes(a),
                    None => post_op_attr::Void,
                },
                tbytes: total,
                fbytes: free,
                abytes: free,
                tfiles: 1 << 30,
                ffiles: 1 << 29,
                afiles: 1 << 29,
                invarsec: 0,
            })
        })
        .await
    }
}

/// Attributes of the export root.
fn export_root(uid: u32, gid: u32) -> fattr3 {
    fattr3 {
        ftype: ftype3::NF3DIR,
        mode: 0o555,
        nlink: 2,
        uid,
        gid,
        size: 4096,
        used: 4096,
        rdev: specdata3::default(),
        fsid: 0x5eaf_9a7e,
        fileid: ROOT_ID,
        atime: time(0),
        mtime: time(0),
        ctime: time(0),
    }
}

/// A running NFS server.
pub struct Server {
    listener: NFSTcpListener<SeafNfs>,
    inner: Arc<Inner>,
}

impl Server {
    pub async fn bind(addr: SocketAddr, export: &str, sessions: Arc<dyn Sessions>, opts: Options) -> std::io::Result<Server> {
        let inner = Arc::new(Inner { sessions, opts, writers: Mutex::new(HashMap::new()) });
        let mut listener = NFSTcpListener::bind(addr, SeafNfs { inner: inner.clone() }).await?;
        listener.with_export_name(export);
        Ok(Server { listener, inner })
    }

    pub fn set_peer_filter(&mut self, f: PeerFilter) {
        self.listener.set_peer_filter(f);
    }

    pub fn port(&self) -> u16 {
        self.listener.get_listen_port()
    }

    /// A handle that can close all open write handles (before shutdown).
    pub fn flusher(&self) -> Flusher {
        Flusher { inner: self.inner.clone() }
    }

    /// Serves until `stop` is cancelled. Closes idle write handles on the
    /// way.
    pub async fn serve(self, stop: tokio_util::sync::CancellationToken) -> std::io::Result<()> {
        let inner = self.inner.clone();
        let reaper_stop = stop.clone();
        let period = (inner.opts.write_idle / 4).max(Duration::from_millis(50));
        let reaper = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = reaper_stop.cancelled() => break,
                    _ = tokio::time::sleep(period) => {}
                }
                let i = inner.clone();
                let _ = tokio::task::spawn_blocking(move || i.reap(false)).await;
            }
        });
        info!(port = self.port(), "NFS server ready");
        let r = self.listener.handle_with_shutdown(stop).await;
        let _ = reaper.await;
        r
    }
}

#[derive(Clone)]
pub struct Flusher {
    inner: Arc<Inner>,
}

impl Flusher {
    /// Closes every open write handle, so that the changes are queued for
    /// commit. Blocks.
    pub fn flush_all(&self) {
        self.inner.reap(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert_ne!(to_id(3, ROOT_INO), ROOT_ID);
        let id = to_id(3, 77);
        assert_eq!(id >> 48, 3);
        assert_eq!(id & (INO_LIMIT - 1), 77);
    }

    #[test]
    fn names() {
        assert!(name_of(&b"a.txt".to_vec().into()).is_ok());
        assert!(matches!(name_of(&b"a/b".to_vec().into()), Err(nfsstat3::NFS3ERR_INVAL)));
        assert!(matches!(name_of(&vec![b'x'; 256].into()), Err(nfsstat3::NFS3ERR_NAMETOOLONG)));
        assert!(matches!(name_of(&vec![0xff, 0xfe].into()), Err(nfsstat3::NFS3ERR_INVAL)));
    }
}
