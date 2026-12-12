//! NFS export: maps NFS uids to gateway users and runs the NFS server.

use std::collections::HashMap;
use std::ffi::CStr;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use seafgw_nfs::{Flusher, Options, Server, Sessions, UserSession};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use zerofs_nfsserve::nfs::nfsstat3;

use crate::config::Cidr;
use crate::gateway::{valid_user_name, Gateway};

/// Stable small numbers for gateway users. They are part of NFS file
/// handles, so they are kept on disk.
pub struct Slots {
    db: Mutex<Connection>,
    cache: Mutex<HashMap<String, u16>>,
}

impl Slots {
    pub fn open(path: &Path) -> Result<Slots> {
        let db = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS slots (
                 slot INTEGER PRIMARY KEY AUTOINCREMENT,
                 user TEXT NOT NULL UNIQUE);",
        )?;
        Ok(Slots { db: Mutex::new(db), cache: Mutex::new(HashMap::new()) })
    }

    pub fn slot(&self, user: &str) -> Result<u16> {
        if let Some(s) = self.cache.lock().get(user) {
            return Ok(*s);
        }
        let db = self.db.lock();
        let s = match db
            .query_row("SELECT slot FROM slots WHERE user = ?1", params![user], |r| r.get::<_, i64>(0))
            .optional()?
        {
            Some(s) => s,
            None => {
                db.execute("INSERT INTO slots (user) VALUES (?1)", params![user])?;
                db.last_insert_rowid()
            }
        };
        let s = u16::try_from(s).ok().filter(|s| *s > 0).context("no free NFS user slot")?;
        self.cache.lock().insert(user.to_string(), s);
        Ok(s)
    }
}

/// uid -> user name through the system user database.
fn passwd_name(uid: u32) -> Option<String> {
    let mut buf = vec![0u8; 16384];
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: getpwuid_r writes into our buffers; we read pw_name only when
    // it returned an entry.
    let r = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr().cast(), buf.len(), &mut out) };
    if r != 0 || out.is_null() {
        return None;
    }
    // SAFETY: pw_name points into buf and is NUL terminated.
    let name = unsafe { CStr::from_ptr(pw.pw_name) };
    name.to_str().ok().map(str::to_string)
}

pub struct NfsUsers {
    gw: Arc<Gateway>,
    slots: Slots,
    uid_map: HashMap<u32, String>,
    names: Mutex<HashMap<u32, (Option<String>, Instant)>>,
}

impl NfsUsers {
    fn user_of(&self, uid: u32) -> Option<String> {
        if let Some(n) = self.uid_map.get(&uid) {
            return Some(n.clone());
        }
        // root and nobody only through uid_map.
        if uid == 0 || uid == 65534 || uid == u32::MAX {
            return None;
        }
        if let Some((n, at)) = self.names.lock().get(&uid) {
            if at.elapsed() < Duration::from_secs(60) {
                return n.clone();
            }
        }
        let n = passwd_name(uid);
        self.names.lock().insert(uid, (n.clone(), Instant::now()));
        n
    }
}

impl Sessions for NfsUsers {
    fn session_cached(&self, uid: u32) -> Option<UserSession> {
        let user = self.uid_map.get(&uid).cloned().or_else(|| {
            let n = self.names.lock();
            n.get(&uid).and_then(|(n, _)| n.clone())
        })?;
        let fs = self.gw.session_if_open(&user)?;
        let name = Gateway::dir_name(&user);
        let slot = self.slots.slot(&name).ok()?;
        Some(UserSession { name, slot, fs })
    }

    fn session(&self, uid: u32, _gid: u32) -> Result<UserSession, nfsstat3> {
        let Some(user) = self.user_of(uid).filter(|u| valid_user_name(u)) else {
            return Err(nfsstat3::NFS3ERR_ACCES);
        };
        let name = Gateway::dir_name(&user);
        let slot = self.slots.slot(&name).map_err(|e| {
            warn!("NFS slot: {e:#}");
            nfsstat3::NFS3ERR_SERVERFAULT
        })?;
        match self.gw.session(&user) {
            Ok(fs) => Ok(UserSession { name, slot, fs }),
            Err(e) => {
                warn!(uid, %user, "NFS session: {e:#}");
                Err(nfsstat3::NFS3ERR_ACCES)
            }
        }
    }
}

pub struct Running {
    stop: CancellationToken,
    flusher: Flusher,
    thread: std::thread::JoinHandle<()>,
}

impl Running {
    /// Stops the server and closes the open files (their changes go to the
    /// commit queue). Call before the sessions end.
    pub fn stop(self) {
        self.stop.cancel();
        let _ = self.thread.join();
        self.flusher.flush_all();
    }
}

pub fn start(gw: Arc<Gateway>) -> Result<Running> {
    let cfg = gw.config().clone();
    let addr: SocketAddr = cfg.nfs.listen.parse().context("nfs.listen")?;
    let nets: Vec<Cidr> = cfg.nfs_networks()?;
    let privileged = cfg.nfs.require_privileged_port;
    std::fs::create_dir_all(&cfg.gateway.cache_root)?;
    let users = Arc::new(NfsUsers {
        gw,
        slots: Slots::open(&cfg.gateway.cache_root.join("nfs-slots.db"))?,
        uid_map: cfg.nfs_uid_map()?,
        names: Mutex::new(HashMap::new()),
    });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("seafgw-nfs")
        .max_blocking_threads(64)
        .build()?;
    let opts = Options { write_idle: Duration::from_millis(cfg.nfs.write_idle_ms.max(100)) };
    let mut server = rt.block_on(Server::bind(addr, &cfg.nfs.export, users, opts)).with_context(|| format!("NFS listen {addr}"))?;
    server.set_peer_filter(Arc::new(move |peer: &SocketAddr| {
        if privileged && peer.port() >= 1024 {
            return false;
        }
        nets.iter().any(|n| n.contains(peer.ip()))
    }));
    let flusher = server.flusher();
    let stop = CancellationToken::new();
    let st = stop.clone();
    info!(%addr, export = %cfg.nfs.export, "NFS export on");
    let thread = std::thread::Builder::new().name("nfs".into()).spawn(move || {
        if let Err(e) = rt.block_on(server.serve(st)) {
            warn!("NFS server stopped: {e}");
        }
        rt.shutdown_timeout(Duration::from_secs(5));
    })?;
    Ok(Running { stop, flusher, thread })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_are_stable() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s.db");
        let a = Slots::open(&p).unwrap();
        let x = a.slot("alice").unwrap();
        let y = a.slot("bob").unwrap();
        assert_ne!(x, y);
        drop(a);
        let b = Slots::open(&p).unwrap();
        assert_eq!(b.slot("bob").unwrap(), y);
        assert_eq!(b.slot("alice").unwrap(), x);
    }
}
