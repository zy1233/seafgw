//! Per-user sessions: one SeafFs per gateway user, shared by the SMB share
//! (through a FUSE mount) and the NFS export.

use std::collections::HashMap;
use std::ffi::CString;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use seafgw_core::fs::{FsConfig, SeafFs};
use seafgw_core::library::LibConfig;
use seafgw_core::transport::{http_client, ApiClient};
use seafgw_core::Error;
use seafgw_fuse::MountConfig;
use tracing::{info, warn};

use crate::config::{Config, LockMode};
use crate::token::TokenProvider;

struct Mount {
    session: seafgw_fuse::BackgroundSession,
    path: PathBuf,
}

struct Session {
    email: String,
    fs: Arc<SeafFs>,
    /// The FUSE mount for Samba, when SMB uses this session.
    mount: Option<Mount>,
}

pub struct Gateway {
    cfg: Config,
    tokens: Box<dyn TokenProvider>,
    sessions: Mutex<HashMap<String, Session>>,
    user_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

/// Accepts plain user names only, so that a name can be a directory name.
pub fn valid_user_name(u: &str) -> bool {
    !u.is_empty()
        && u.len() <= 128
        && u != "."
        && u != ".."
        && u.chars().all(|c| c.is_alphanumeric() || "._-@+\\".contains(c))
        && !u.starts_with('-')
}

fn unix_user(name: &str) -> Result<(u32, u32)> {
    let c = CString::new(name)?;
    // SAFETY: getpwnam returns a pointer to static storage or NULL; we copy
    // the two fields at once. Calls are serialized by the caller's lock.
    unsafe {
        let pw = libc::getpwnam(c.as_ptr());
        if pw.is_null() {
            bail!("no Unix account {name}");
        }
        Ok(((*pw).pw_uid, (*pw).pw_gid))
    }
}

pub(crate) fn is_mountpoint(p: &Path) -> bool {
    match (std::fs::metadata(p), p.parent().map(std::fs::metadata)) {
        (Ok(a), Some(Ok(b))) => a.dev() != b.dev(),
        // A dead FUSE mount gives ENOTCONN.
        (Err(e), _) => e.raw_os_error() == Some(libc::ENOTCONN),
        _ => false,
    }
}

fn lazy_unmount(p: &Path) {
    let ok = Command::new("fusermount3").arg("-uz").arg(p).status().map(|s| s.success()).unwrap_or(false);
    if !ok {
        let _ = Command::new("umount").arg("-l").arg(p).status();
    }
}

impl Gateway {
    pub fn new(cfg: Config, tokens: Box<dyn TokenProvider>) -> Gateway {
        Gateway { cfg, tokens, sessions: Mutex::new(HashMap::new()), user_locks: Mutex::new(HashMap::new()) }
    }

    fn user_lock(&self, user: &str) -> Arc<Mutex<()>> {
        self.user_locks.lock().entry(user.to_string()).or_default().clone()
    }

    fn fs_config(&self, user_dir: &str) -> FsConfig {
        let c = &self.cfg;
        FsConfig {
            server_url: c.server.url.clone(),
            fileserver_url: c.server.fileserver_url.clone(),
            cache_dir: c.gateway.cache_root.join("users").join(user_dir),
            block_cache_bytes: c.gateway.block_cache_mb << 20,
            locks: match c.locks.mode {
                LockMode::Auto => None,
                LockMode::On => Some(true),
                LockMode::Off => Some(false),
            },
            lib: LibConfig {
                quiet: Duration::from_millis(c.commit.quiet_ms),
                max_delay: Duration::from_millis(c.commit.max_delay_ms),
                max_changes: c.commit.max_changes,
                poll: Duration::from_millis(c.commit.poll_ms),
                device_name: format!("seafgw@{}", c.gateway.name),
                ..LibConfig::default()
            },
            repo_ttl: Duration::from_secs(10),
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Directory name of a user (cache and mount point).
    pub fn dir_name(user: &str) -> String {
        user.replace('\\', "+")
    }

    /// The Seafile session of `user` (a gateway user name), opened if
    /// needed. The caller holds the user's lock.
    fn session_locked(&self, user: &str) -> Result<Arc<SeafFs>> {
        if let Some(s) = self.sessions.lock().get(user) {
            return Ok(s.fs.clone());
        }
        let email = self.cfg.seafile_user(user)?;
        let grant = self.tokens.token(&email)?;
        let api = ApiClient::new(http_client(), &self.cfg.server.url, &grant.token);
        let fs = Arc::new(SeafFs::new(self.fs_config(&Self::dir_name(user)), api).context("open Seafile session")?);
        let expected = grant.username.as_deref().unwrap_or(&email);
        if fs.user() != expected {
            warn!(%email, %expected, got = %fs.user(), "token belongs to another account");
            bail!("token for {email} belongs to {}", fs.user());
        }
        info!(%user, %email, "session opened");
        self.sessions.lock().insert(user.to_string(), Session { email, fs: fs.clone(), mount: None });
        Ok(fs)
    }

    /// The session of `user` if it is open.
    pub fn session_if_open(&self, user: &str) -> Option<Arc<SeafFs>> {
        self.sessions.lock().get(user).map(|s| s.fs.clone())
    }

    /// The Seafile session of `user`, without a mount (NFS).
    pub fn session(&self, user: &str) -> Result<Arc<SeafFs>> {
        if !valid_user_name(user) {
            bail!("bad user name");
        }
        if let Some(s) = self.sessions.lock().get(user) {
            return Ok(s.fs.clone());
        }
        let lock = self.user_lock(user);
        let _g = lock.lock();
        self.session_locked(user)
    }

    /// Mounts the libraries of `smb_user` (once) and returns the mount path.
    pub fn ensure_mount(&self, smb_user: &str) -> Result<PathBuf> {
        if !valid_user_name(smb_user) {
            bail!("bad user name");
        }
        let lock = self.user_lock(smb_user);
        let _g = lock.lock();
        let dir_name = Self::dir_name(smb_user);
        let mountpoint = self.cfg.gateway.mount_root.join(&dir_name);
        let dead = {
            let mut m = self.sessions.lock();
            match m.get_mut(smb_user).and_then(|s| s.mount.take()) {
                Some(mt) if is_mountpoint(&mt.path) => {
                    let p = mt.path.clone();
                    m.get_mut(smb_user).unwrap().mount = Some(mt);
                    return Ok(p);
                }
                other => other,
            }
        };
        // A mount that is gone (unmounted from outside); the session stays.
        drop(dead);
        let (uid, gid) = unix_user(&dir_name.replace('+', "\\")).or_else(|_| unix_user(smb_user))?;
        let fs = self.session_locked(smb_user)?;
        let email = self.sessions.lock().get(smb_user).map(|s| s.email.clone()).unwrap_or_default();

        std::fs::create_dir_all(&self.cfg.gateway.mount_root)?;
        if is_mountpoint(&mountpoint) {
            lazy_unmount(&mountpoint);
        }
        std::fs::create_dir_all(&mountpoint)?;
        std::fs::set_permissions(&mountpoint, std::fs::Permissions::from_mode(0o700))?;
        let c = CString::new(mountpoint.as_os_str().as_encoded_bytes())?;
        // SAFETY: plain syscall on a valid C string.
        if unsafe { libc::chown(c.as_ptr(), uid, gid) } != 0 {
            warn!("chown {}: {}", mountpoint.display(), std::io::Error::last_os_error());
        }
        let mc = MountConfig {
            uid,
            gid,
            allow_other: true,
            threads: self.cfg.gateway.fuse_threads,
            fsname: format!("seafgw:{email}"),
        };
        let mount = seafgw_fuse::spawn_mount(fs.clone(), &mountpoint, &mc).context("FUSE mount")?;
        info!(user = %smb_user, %email, path = %mountpoint.display(), "mounted");
        match self.sessions.lock().get_mut(smb_user) {
            Some(s) => s.mount = Some(Mount { session: mount, path: mountpoint.clone() }),
            None => bail!("session ended while mounting"),
        }
        Ok(mountpoint)
    }

    /// Ends the session of `smb_user`. `commit` waits for pending changes.
    pub fn end_session(&self, smb_user: &str, commit: bool, reason: &str) {
        let Some(s) = self.sessions.lock().remove(smb_user) else { return };
        info!(user = %smb_user, email = %s.email, reason, "ending session");
        if self.cfg.gateway.kick_smb_sessions && !commit {
            kick_smb(smb_user);
        }
        if commit {
            s.fs.shutdown();
        } else {
            s.fs.abort();
        }
        if let Some(m) = s.mount {
            let mp = m.path.clone();
            if let Err(e) = m.session.umount_and_join() {
                warn!(path = %mp.display(), "unmount: {e}; detaching");
                lazy_unmount(&mp);
            }
        }
    }

    /// (user, Seafile account, mount path or "-").
    pub fn list(&self) -> Vec<(String, String, String)> {
        self.sessions
            .lock()
            .iter()
            .map(|(u, s)| {
                let p = s.mount.as_ref().map(|m| m.path.display().to_string()).unwrap_or_else(|| "-".into());
                (u.clone(), s.email.clone(), p)
            })
            .collect()
    }

    /// Ends sessions whose token stopped working (device removed on the web).
    pub fn check_tokens(&self) {
        let users: Vec<(String, Arc<SeafFs>)> =
            self.sessions.lock().iter().map(|(u, s)| (u.clone(), s.fs.clone())).collect();
        for (u, fs) in users {
            match fs.check_auth() {
                Err(Error::Unauthorized) => self.end_session(&u, false, "token revoked"),
                Err(e) => warn!(user = %u, "token check failed: {e}"),
                Ok(()) => {}
            }
        }
    }

    pub fn shutdown(&self) {
        let users: Vec<String> = self.sessions.lock().keys().cloned().collect();
        for u in users {
            self.end_session(&u, true, "gateway stops");
        }
    }

    pub fn check_interval(&self) -> Duration {
        Duration::from_secs(self.cfg.gateway.check_interval_secs.max(1))
    }
}

/// Closes the SMB connections of a user, so that Windows shows the share as
/// disconnected at once.
fn kick_smb(user: &str) {
    let out = match Command::new("smbstatus").args(["-b", "-u", user]).output() {
        Ok(o) => o,
        Err(e) => {
            warn!("smbstatus: {e}");
            return;
        }
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut it = line.split_whitespace();
        let (Some(pid), Some(name)) = (it.next(), it.next()) else { continue };
        if pid.parse::<u32>().is_ok() && name.eq_ignore_ascii_case(user) {
            let _ = Command::new("smbcontrol").args([pid, "shutdown"]).status();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_names() {
        assert!(valid_user_name("zhang"));
        assert!(valid_user_name("CORP\\zhang"));
        assert!(!valid_user_name("../etc"));
        assert!(!valid_user_name("a/b"));
        assert!(!valid_user_name("-x"));
    }
}
