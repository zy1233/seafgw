//! Server side of the protocol between seafgwd and the Samba VFS module
//! `vfs_seafile` (adapters/samba-vfs).
//!
//! Each smbd tree connect opens one connection to the Unix socket and
//! names its user once (HELLO). Requests and replies are frames:
//!
//! ```text
//! request: u32 len | u8 op | body          (len counts op and body)
//! reply:   u32 len | i32 errno | body      (len counts errno and body)
//! ```
//!
//! Integers are little endian. A string is `u32 len | bytes`. An attribute
//! block is `u8 kind (1 file, 2 dir) | u64 ino | u64 size | i64 mtime |
//! u16 perm`. Paths are relative to the user's root, with "/" separators,
//! for example `/Docs/a.txt` ("/" is the list of libraries).
//!
//! OPEN of a file sends a descriptor with the reply (SCM_RIGHTS): the
//! writable copy for a write open, a read-only file for a read open. smbd
//! reads and writes that descriptor itself, so file data does not pass
//! through the socket. CLOSE (`u64 handle | u8 written | i64 mtime`) says
//! whether smbd wrote to it and which mtime smbd set on it (0 = none).
//!
//! Only root can connect (the socket is mode 0600, and the peer's uid is
//! checked): smbd runs the VFS connect hook as root, before it switches
//! to the user.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use seafgw_core::fs::{Attr, SeafFs};
use seafgw_core::library::Kind;
use tracing::{debug, info, warn};

use crate::gateway::{valid_user_name, Gateway};

const OP_HELLO: u8 = 1;
const OP_STAT: u8 = 2;
const OP_LIST: u8 = 3;
const OP_OPEN: u8 = 4;
const OP_CLOSE: u8 = 5;
const OP_MKDIR: u8 = 6;
const OP_UNLINK: u8 = 7;
const OP_RMDIR: u8 = 8;
const OP_RENAME: u8 = 9;
const OP_TRUNCATE: u8 = 10;
const OP_UTIMES: u8 = 11;
const OP_STATFS: u8 = 12;
const OP_FSYNC: u8 = 13;

/// Largest request: two paths of 4 KiB and some integers.
const MAX_FRAME: usize = 64 * 1024;

pub fn start(gw: Arc<Gateway>, socket: &Path) -> Result<()> {
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket).with_context(|| format!("bind {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    info!(socket = %socket.display(), "Samba VFS socket ready");
    std::thread::Builder::new().name("vfs".into()).spawn(move || {
        for conn in listener.incoming() {
            match conn {
                Ok(c) => {
                    let gw = gw.clone();
                    let _ = std::thread::Builder::new().name("vfs-conn".into()).spawn(move || {
                        let mut conn = Conn { gw, user: None, handles: HashMap::new() };
                        if let Err(e) = conn.run(c) {
                            debug!("vfs connection: {e:#}");
                        }
                        conn.close_all();
                    });
                }
                Err(e) => {
                    warn!("vfs accept: {e}");
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
    })?;
    Ok(())
}

/// Uid of the process at the other end of the socket.
fn peer_uid(s: &UnixStream) -> std::io::Result<u32> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `len` bytes into `cred`.
    let r = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(cred.uid)
}

/// Sends `data` with one descriptor attached.
fn send_with_fd(s: &UnixStream, data: &[u8], fd: RawFd) -> std::io::Result<()> {
    let mut iov = libc::iovec { iov_base: data.as_ptr() as *mut libc::c_void, iov_len: data.len() };
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
    let mut cbuf = vec![0u8; space];
    // SAFETY: msghdr is plain data; all pointers stay valid during sendmsg.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = space as _;
    // SAFETY: the control buffer has room for one header with one fd.
    unsafe {
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(c) as *mut RawFd, fd);
    }
    // SAFETY: valid socket and message.
    let n = unsafe { libc::sendmsg(s.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let n = n as usize;
    if n < data.len() {
        (&*s).write_all(&data[n..])?;
    }
    Ok(())
}

struct Req<'a> {
    b: &'a [u8],
}

impl<'a> Req<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.b.len() < n {
            bail!("short request");
        }
        let (a, rest) = self.b.split_at(n);
        self.b = rest;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
    }
    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into()?))
    }
    fn str(&mut self) -> Result<String> {
        let n = self.u32()? as usize;
        Ok(std::str::from_utf8(self.take(n)?)?.to_string())
    }
}

#[derive(Default)]
struct Reply {
    b: Vec<u8>,
}

impl Reply {
    fn u8(&mut self, v: u8) {
        self.b.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.b.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.b.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.b.extend_from_slice(&v.to_le_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.b.extend_from_slice(&v.to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.b.extend_from_slice(s.as_bytes());
    }
    fn attr(&mut self, a: &Attr) {
        self.u8(if a.kind == Kind::Dir { 2 } else { 1 });
        self.u64(a.ino);
        self.u64(a.size);
        self.i64(a.mtime);
        self.u16(a.perm);
    }
}

/// An error with an errno for the module.
struct Errno(i32);

impl From<seafgw_core::Error> for Errno {
    fn from(e: seafgw_core::Error) -> Self {
        if matches!(e, seafgw_core::Error::Http(_) | seafgw_core::Error::Io(_)) {
            warn!("vfs: {e}");
        }
        Errno(e.errno())
    }
}

type OpResult = std::result::Result<(Reply, Option<std::fs::File>), Errno>;

struct Open {
    fs: Arc<SeafFs>,
    fh: u64,
    ino: u64,
}

struct Conn {
    gw: Arc<Gateway>,
    user: Option<String>,
    /// Open handles of this connection, closed when smbd goes away.
    handles: HashMap<u64, Open>,
}

/// Splits "/a/b/c" into ("/a/b", "c").
fn split(path: &str) -> std::result::Result<(&str, &str), Errno> {
    let p = path.trim_end_matches('/');
    match p.rfind('/') {
        Some(i) if i + 1 < p.len() => Ok((if i == 0 { "/" } else { &p[..i] }, &p[i + 1..])),
        _ => Err(Errno(libc::EINVAL)),
    }
}

impl Conn {
    fn run(&mut self, s: UnixStream) -> Result<()> {
        let uid = peer_uid(&s)?;
        if uid != 0 {
            bail!("refused connection from uid {uid}");
        }
        let mut r = &s;
        loop {
            let mut len = [0u8; 4];
            match r.read_exact(&mut len) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(e) => return Err(e.into()),
            }
            let len = u32::from_le_bytes(len) as usize;
            if len == 0 || len > MAX_FRAME {
                bail!("bad frame length {len}");
            }
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf)?;
            let op = buf[0];
            let res = self.op(op, &buf[1..]);
            let (err, body, file) = match res {
                Ok((b, f)) => (0i32, b.b, f),
                Err(Errno(e)) => (e, Vec::new(), None),
            };
            let mut out = Vec::with_capacity(8 + body.len());
            out.extend_from_slice(&((4 + body.len()) as u32).to_le_bytes());
            out.extend_from_slice(&err.to_le_bytes());
            out.extend_from_slice(&body);
            match file {
                Some(f) => send_with_fd(&s, &out, f.as_raw_fd())?,
                None => (&s).write_all(&out)?,
            }
        }
    }

    fn fs(&self) -> std::result::Result<Arc<SeafFs>, Errno> {
        let Some(u) = &self.user else { return Err(Errno(libc::EPERM)) };
        self.gw.session(u).map_err(|e| {
            warn!(user = %u, "vfs session: {e:#}");
            Errno(libc::EACCES)
        })
    }

    fn op(&mut self, op: u8, body: &[u8]) -> OpResult {
        let mut q = Req { b: body };
        let bad = |_| Errno(libc::EINVAL);
        let mut out = Reply::default();
        if op == OP_HELLO {
            let user = q.str().map_err(bad)?;
            if self.user.is_some() || !valid_user_name(&user) {
                return Err(Errno(libc::EINVAL));
            }
            // Opens the session now, so that a bad user fails the connect.
            self.user = Some(user);
            if let Err(e) = self.fs() {
                self.user = None;
                return Err(e);
            }
            info!(user = %self.user.as_deref().unwrap_or(""), "vfs connect");
            return Ok((out, None));
        }
        let fs = self.fs()?;
        match op {
            OP_STAT => {
                let a = fs.resolve(&q.str().map_err(bad)?)?;
                out.attr(&a);
            }
            OP_LIST => {
                let a = fs.resolve(&q.str().map_err(bad)?)?;
                let list = fs.readdir(a.ino)?;
                out.u32(list.len() as u32);
                for (name, a) in &list {
                    out.str(name);
                    out.attr(a);
                }
            }
            OP_OPEN => {
                let path = q.str().map_err(bad)?;
                let flags = q.u32().map_err(bad)? as i32;
                let write = flags & libc::O_ACCMODE != libc::O_RDONLY;
                let (a, fh) = match fs.resolve(&path) {
                    Ok(a) => {
                        if flags & libc::O_CREAT != 0 && flags & libc::O_EXCL != 0 {
                            return Err(Errno(libc::EEXIST));
                        }
                        if a.kind == Kind::Dir {
                            if write {
                                return Err(Errno(libc::EISDIR));
                            }
                            out.attr(&a);
                            out.u64(0);
                            return Ok((out, None));
                        }
                        if flags & libc::O_DIRECTORY != 0 {
                            return Err(Errno(libc::ENOTDIR));
                        }
                        let fh = fs.open(a.ino, write, write && flags & libc::O_TRUNC != 0)?;
                        (fs.getattr(a.ino)?, fh)
                    }
                    Err(seafgw_core::Error::NotFound) if flags & libc::O_CREAT != 0 => {
                        let (dir, name) = split(&path)?;
                        let parent = fs.resolve(dir)?;
                        fs.create(parent.ino, name)?
                    }
                    Err(e) => return Err(e.into()),
                };
                let file = match fs.handle_file(fh) {
                    Ok(f) => f,
                    Err(e) => {
                        let _ = fs.release(fh);
                        return Err(e.into());
                    }
                };
                let id = fh;
                self.handles.insert(id, Open { fs: fs.clone(), fh, ino: a.ino });
                out.attr(&a);
                out.u64(id);
                return Ok((out, Some(file)));
            }
            OP_CLOSE | OP_FSYNC => {
                let id = q.u64().map_err(bad)?;
                let written = q.u8().map_err(bad)? != 0;
                let close = op == OP_CLOSE;
                // CLOSE: mtime that smbd set on the open file (0 = none).
                let mtime = if close { q.i64().map_err(bad)? } else { 0 };
                let h = if close { self.handles.remove(&id) } else { None };
                let (hfs, fh, ino) = match (&h, self.handles.get(&id)) {
                    (Some(o), _) | (None, Some(o)) => (o.fs.clone(), o.fh, o.ino),
                    _ => return Err(Errno(libc::EBADF)),
                };
                if written {
                    hfs.mark_written(fh);
                }
                if close {
                    hfs.release(fh)?;
                    // The upload sets mtime to now; apply the client's time after it.
                    if mtime != 0 {
                        if let Err(e) = hfs.setattr(ino, None, None, Some(mtime)) {
                            debug!("vfs: mtime after close: {e}");
                        }
                    }
                } else {
                    hfs.fsync(fh)?;
                }
            }
            OP_MKDIR => {
                let path = q.str().map_err(bad)?;
                let (dir, name) = split(&path)?;
                let parent = fs.resolve(dir)?;
                fs.mkdir(parent.ino, name)?;
            }
            OP_UNLINK | OP_RMDIR => {
                let path = q.str().map_err(bad)?;
                let (dir, name) = split(&path)?;
                let parent = fs.resolve(dir)?;
                if op == OP_UNLINK {
                    fs.unlink(parent.ino, name)?;
                } else {
                    fs.rmdir(parent.ino, name)?;
                }
            }
            OP_RENAME => {
                let from = q.str().map_err(bad)?;
                let to = q.str().map_err(bad)?;
                let (fd, fname) = split(&from)?;
                let (td, tname) = split(&to)?;
                let fp = fs.resolve(fd)?;
                let tp = fs.resolve(td)?;
                fs.rename(fp.ino, fname, tp.ino, tname)?;
            }
            OP_TRUNCATE => {
                let path = q.str().map_err(bad)?;
                let size = q.u64().map_err(bad)?;
                let a = fs.resolve(&path)?;
                fs.setattr(a.ino, None, Some(size), None)?;
            }
            OP_UTIMES => {
                let path = q.str().map_err(bad)?;
                let mtime = q.i64().map_err(bad)?;
                let a = fs.resolve(&path)?;
                fs.setattr(a.ino, None, None, Some(mtime))?;
            }
            OP_STATFS => {
                let (total, used) = fs.statfs();
                out.u64(total);
                out.u64(total.saturating_sub(used));
            }
            _ => return Err(Errno(libc::ENOSYS)),
        }
        Ok((out, None))
    }

    fn close_all(&mut self) {
        for (_, o) in self.handles.drain() {
            if let Err(e) = o.fs.release(o.fh) {
                warn!("vfs: closing a handle of a lost connection: {e}");
            }
        }
        if let Some(u) = &self.user {
            debug!(user = %u, "vfs disconnect");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_paths() {
        assert!(matches!(split("/a"), Ok(("/", "a"))));
        assert!(matches!(split("/a/b/c"), Ok(("/a/b", "c"))));
        assert!(matches!(split("/a/b/"), Ok(("/a", "b"))));
        assert!(split("/").is_err());
    }
}
