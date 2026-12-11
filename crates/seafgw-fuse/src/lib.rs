//! FUSE adapter: exposes a [`SeafFs`] as a Linux file system.
//!
//! seafgwd mounts one file system per user at `/srv/seafgw/<user>` and Samba
//! exports that directory. Every file belongs to the configured uid/gid;
//! the permission bits say whether the library or file is writable.

use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    KernelConfig, LockOwner, MountOption, OpenAccMode, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyIoctl, ReplyStatfs, ReplyStatx, ReplyWrite, ReplyXattr, Request, IoctlFlags, StatxMask, SessionACL, TimeOrNow,
    WriteFlags,
};
pub use fuser::BackgroundSession;
use seafgw_core::fs::{Attr, SeafFs};
use seafgw_core::library::Kind;
use seafgw_core::Error;
use tracing::debug;

const TTL: Duration = Duration::from_secs(1);
const BLOCK: u32 = 4096;

pub struct SeafFuse {
    fs: Arc<SeafFs>,
    uid: u32,
    gid: u32,
}

fn errno(e: &Error) -> Errno {
    Errno::from_i32(e.errno())
}

fn to_time(secs: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs.max(0) as u64)
}

fn name_str(name: &OsStr) -> Result<&str, Errno> {
    name.to_str().ok_or(Errno::EINVAL)
}

impl SeafFuse {
    pub fn new(fs: Arc<SeafFs>, uid: u32, gid: u32) -> SeafFuse {
        SeafFuse { fs, uid, gid }
    }

    fn attr(&self, a: &Attr) -> FileAttr {
        let t = to_time(a.mtime);
        FileAttr {
            ino: INodeNo(a.ino),
            size: a.size,
            blocks: a.size.div_ceil(512),
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind: match a.kind {
                Kind::Dir => FileType::Directory,
                Kind::File => FileType::RegularFile,
            },
            // Only the owner (the SMB user) may use the mount.
            perm: a.perm & 0o700,
            nlink: if a.kind == Kind::Dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: BLOCK,
            flags: 0,
        }
    }
}

macro_rules! tryr {
    ($reply:expr, $e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => {
                debug!("fuse error: {e}");
                $reply.error(errno(&e));
                return;
            }
        }
    };
}

macro_rules! tryn {
    ($reply:expr, $e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => {
                $reply.error(e);
                return;
            }
        }
    };
}

impl Filesystem for SeafFuse {
    fn init(&mut self, _req: &Request, _config: &mut KernelConfig) -> std::io::Result<()> {
        Ok(())
    }

    fn destroy(&mut self) {
        self.fs.shutdown();
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name = tryn!(reply, name_str(name));
        let a = tryr!(reply, self.fs.lookup(parent.0, name));
        reply.entry(&TTL, &self.attr(&a), Generation(0));
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        let a = tryr!(reply, self.fs.getattr_fh(ino.0, fh.map(|f| f.0)));
        reply.attr(&TTL, &self.attr(&a));
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let mtime = mtime.map(|t| {
            let t = match t {
                TimeOrNow::SpecificTime(t) => t,
                TimeOrNow::Now => SystemTime::now(),
            };
            t.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
        });
        let a = tryr!(reply, self.fs.setattr(ino.0, fh.map(|f| f.0), size, mtime));
        reply.attr(&TTL, &self.attr(&a));
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let name = tryn!(reply, name_str(name));
        let a = tryr!(reply, self.fs.mkdir(parent.0, name));
        reply.entry(&TTL, &self.attr(&a), Generation(0));
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = tryn!(reply, name_str(name));
        tryr!(reply, self.fs.unlink(parent.0, name));
        reply.ok();
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = tryn!(reply, name_str(name));
        tryr!(reply, self.fs.rmdir(parent.0, name));
        reply.ok();
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        if !flags.is_empty() {
            // RENAME_EXCHANGE / RENAME_NOREPLACE are not supported.
            reply.error(Errno::EINVAL);
            return;
        }
        let name = tryn!(reply, name_str(name));
        let newname = tryn!(reply, name_str(newname));
        tryr!(reply, self.fs.rename(parent.0, name, newparent.0, newname));
        reply.ok();
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, _kill_suid_gid: bool, reply: ReplyOpen) {
        let write = !matches!(flags.acc_mode(), OpenAccMode::O_RDONLY);
        let trunc = flags.0 & libc::O_TRUNC != 0;
        let fh = tryr!(reply, self.fs.open(ino.0, write, trunc));
        reply.opened(FileHandle(fh), FopenFlags::empty());
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let data = tryr!(reply, self.fs.read(fh.0, offset, size as usize));
        reply.data(&data);
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let n = tryr!(reply, self.fs.write(fh.0, offset, data));
        reply.written(n as u32);
    }

    fn flush(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _lock_owner: LockOwner, reply: ReplyEmpty) {
        reply.ok();
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        tryr!(reply, self.fs.release(fh.0));
        reply.ok();
    }

    fn fsync(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        tryr!(reply, self.fs.fsync(fh.0));
        reply.ok();
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let list = tryr!(reply, self.fs.readdir(ino.0));
        let mut entries: Vec<(u64, FileType, String)> =
            vec![(ino.0, FileType::Directory, ".".into()), (ino.0, FileType::Directory, "..".into())];
        for (name, a) in list {
            let kind = if a.kind == Kind::Dir { FileType::Directory } else { FileType::RegularFile };
            entries.push((a.ino, kind, name));
        }
        for (i, (ino, kind, name)) in entries.into_iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(ino), (i + 1) as u64, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    // The kernel falls back to getattr.
    fn statx(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: Option<FileHandle>,
        _flags: u32,
        _mask: StatxMask,
        reply: ReplyStatx,
    ) {
        reply.error(Errno::ENOSYS);
    }

    // No ioctls (programs ask for terminal settings on every file).
    fn ioctl(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: IoctlFlags,
        _cmd: u32,
        _in_data: &[u8],
        _out_size: u32,
        reply: ReplyIoctl,
    ) {
        reply.error(Errno::ENOTTY);
    }

    // Seafile keeps no extended attributes. Answer without the default
    // warnings: "no such attribute" for reads, "not supported" for writes.
    fn getxattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, _size: u32, reply: ReplyXattr) {
        reply.error(Errno::ENODATA);
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, size: u32, reply: ReplyXattr) {
        if size == 0 {
            reply.size(0);
        } else {
            reply.data(&[]);
        }
    }

    fn setxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _value: &[u8],
        _flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::EOPNOTSUPP);
    }

    fn removexattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::ENODATA);
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let (total, used) = self.fs.statfs();
        let b = BLOCK as u64;
        let blocks = total / b;
        let free = total.saturating_sub(used) / b;
        reply.statfs(blocks, free, free, 1 << 20, 1 << 20, BLOCK, 255, BLOCK);
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let name = tryn!(reply, name_str(name));
        let (a, fh) = tryr!(reply, self.fs.create(parent.0, name));
        reply.created(&TTL, &self.attr(&a), Generation(0), FileHandle(fh), FopenFlags::empty());
    }
}

/// Mount options for seafgwd.
pub struct MountConfig {
    pub uid: u32,
    pub gid: u32,
    /// Let other users (Samba) use the mount; needs `user_allow_other` in
    /// /etc/fuse.conf when not root.
    pub allow_other: bool,
    pub threads: usize,
    pub fsname: String,
}

fn config(mc: &MountConfig) -> Config {
    let mut c = Config::default();
    c.mount_options = vec![
        MountOption::FSName(mc.fsname.clone()),
        MountOption::Subtype("seafgw".into()),
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
        MountOption::NoAtime,
    ];
    c.acl = if mc.allow_other { SessionACL::All } else { SessionACL::Owner };
    c.n_threads = Some(mc.threads.max(1));
    c
}

/// Mounts in the background. Dropping the session unmounts.
pub fn spawn_mount(fs: Arc<SeafFs>, mountpoint: &Path, mc: &MountConfig) -> std::io::Result<BackgroundSession> {
    fuser::spawn_mount(SeafFuse::new(fs, mc.uid, mc.gid), mountpoint, &config(mc))
}

/// Mounts and serves until the file system is unmounted.
pub fn mount(fs: Arc<SeafFs>, mountpoint: &Path, mc: &MountConfig) -> std::io::Result<()> {
    fuser::mount(SeafFuse::new(fs, mc.uid, mc.gid), mountpoint, &config(mc))
}
