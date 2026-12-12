//! seafgwd: Seafile multi-protocol gateway daemon.
//!
//! `seafgwd serve` runs the gateway: Samba calls `seafgwctl mount %U` before
//! it connects a user to the share; seafgwd then mounts that user's
//! libraries at `<mount_root>/<user>` and Samba exports that directory.
//!
//! With `[nfs] enabled = true` it also serves the libraries over NFSv3; an
//! NFS uid maps to a gateway user (see `config::Nfs`).
//!
//! `seafgwd mount` mounts the libraries of one user in the foreground (for
//! tests and for single-user use).

mod config;
mod gateway;
mod nfs;
mod vfs;
mod token;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use seafgw_core::fs::{FsConfig, SeafFs};
use seafgw_core::library::LibConfig;
use seafgw_core::transport::{http_client, ApiClient};
use tracing::{error, info, warn};

#[derive(Parser)]
#[command(version, about = "Seafile multi-protocol gateway")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the gateway daemon.
    Serve {
        #[arg(short, long, default_value = "/etc/seafgw/seafgwd.toml")]
        config: PathBuf,
    },
    /// Mount the libraries of one user in the foreground.
    Mount {
        /// seahub URL, for example https://seafile.example.com
        #[arg(long)]
        server: String,
        /// Seafile account. The password comes from SEAFGW_PASSWORD; an API
        /// token from SEAFGW_TOKEN is used instead when set.
        #[arg(long)]
        user: String,
        #[arg(long)]
        cache: Option<PathBuf>,
        /// Let other local users (Samba) use the mount.
        #[arg(long)]
        allow_other: bool,
        mountpoint: PathBuf,
    },
}

/// Blocks SIGINT and SIGTERM in all threads and returns a waiter for them.
fn block_signals() -> impl FnOnce() {
    // SAFETY: standard signal mask calls on a zeroed sigset.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        move || {
            let mut sig = 0;
            libc::sigwait(&set, &mut sig);
        }
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();
    let r = match cli.cmd {
        Cmd::Serve { config } => serve(config),
        Cmd::Mount { server, user, cache, allow_other, mountpoint } => {
            mount_one(server, user, cache, allow_other, mountpoint)
        }
    };
    if let Err(e) = r {
        error!("{e:#}");
        std::process::exit(1);
    }
}

fn mount_one(server: String, user: String, cache: Option<PathBuf>, allow_other: bool, mp: PathBuf) -> Result<()> {
    let wait = block_signals();
    let http = http_client();
    let token = match std::env::var("SEAFGW_TOKEN") {
        Ok(t) => t,
        Err(_) => {
            let pw = std::env::var("SEAFGW_PASSWORD").context("set SEAFGW_PASSWORD or SEAFGW_TOKEN")?;
            ApiClient::login(&http, &server, &user, &pw).context("login")?
        }
    };
    let cache = cache.unwrap_or_else(|| std::env::temp_dir().join(format!("seafgw-{user}")));
    let cfg = FsConfig {
        server_url: server.clone(),
        fileserver_url: None,
        cache_dir: cache,
        block_cache_bytes: 1 << 30,
        locks: None,
        lib: LibConfig { device_name: "seafgw-mount".into(), ..LibConfig::default() },
        repo_ttl: Duration::from_secs(10),
    };
    let fs = Arc::new(SeafFs::new(cfg, ApiClient::new(http, &server, &token))?);
    // SAFETY: getuid/getgid cannot fail.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let mc = seafgw_fuse::MountConfig { uid, gid, allow_other, threads: 8, fsname: format!("seafgw:{user}") };
    let session = seafgw_fuse::spawn_mount(fs.clone(), &mp, &mc).context("mount")?;
    info!(path = %mp.display(), "mounted; stop with Ctrl-C");
    // Stop also when someone unmounts the directory (fusermount3 -u).
    let watch = mp.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(2));
        if !gateway::is_mountpoint(&watch) {
            info!("unmounted from outside");
            // SAFETY: sends SIGTERM to this process; main waits for it.
            unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
            return;
        }
    });
    wait();
    info!("committing and unmounting");
    fs.shutdown();
    if let Err(e) = session.umount_and_join() {
        warn!("unmount: {e}");
    }
    Ok(())
}

fn serve(path: PathBuf) -> Result<()> {
    let wait = block_signals();
    let cfg = config::Config::load(&path)?;
    let tokens = token::provider(&cfg)?;
    let socket = cfg.gateway.socket.clone();
    let gw = Arc::new(gateway::Gateway::new(cfg, tokens));

    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).with_context(|| format!("bind {}", socket.display()))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    info!(socket = %socket.display(), "seafgwd ready");

    {
        let gw = gw.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                match conn {
                    Ok(c) => {
                        let gw = gw.clone();
                        std::thread::spawn(move || {
                            if let Err(e) = handle(&gw, c) {
                                warn!("control connection: {e:#}");
                            }
                        });
                    }
                    Err(e) => warn!("accept: {e}"),
                }
            }
        });
    }
    {
        let gw = gw.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(gw.check_interval());
            gw.check_tokens();
        });
    }
    if gw.config().vfs.enabled {
        let sock = gw.config().vfs.socket.clone();
        vfs::start(gw.clone(), &sock)?;
    }
    let nfs = if gw.config().nfs.enabled { Some(nfs::start(gw.clone())?) } else { None };
    wait();
    info!("stopping: committing changes and unmounting");
    if let Some(n) = nfs {
        n.stop();
    }
    gw.shutdown();
    let _ = std::fs::remove_file(&socket);
    Ok(())
}

/// Control protocol: one line per request, one line per answer.
///
/// ```text
/// mount <user>     -> ok <path> | err <message>
/// unmount <user>   -> ok
/// list             -> <user> <email> <path> lines, then "ok"
/// ```
fn handle(gw: &gateway::Gateway, c: UnixStream) -> Result<()> {
    // Only root (Samba's root preexec) may use the socket.
    let cred = peer_uid(&c)?;
    if cred != 0 {
        bail!("control socket used by uid {cred}");
    }
    let mut w = c.try_clone()?;
    let mut line = String::new();
    BufReader::new(c).read_line(&mut line)?;
    let mut it = line.split_whitespace();
    let cmd = it.next().unwrap_or("");
    let arg = it.next().unwrap_or("");
    match cmd {
        "mount" => match gw.ensure_mount(arg) {
            Ok(p) => writeln!(w, "ok {}", p.display())?,
            Err(e) => {
                warn!(user = %arg, "mount failed: {e:#}");
                writeln!(w, "err {}", format!("{e:#}").replace('\n', " "))?
            }
        },
        "unmount" => {
            gw.end_session(arg, true, "requested");
            writeln!(w, "ok")?;
        }
        "list" => {
            for (u, e, p) in gw.list() {
                writeln!(w, "{u} {e} {p}")?;
            }
            writeln!(w, "ok")?;
        }
        _ => writeln!(w, "err unknown command")?,
    }
    Ok(())
}

fn peer_uid(c: &UnixStream) -> Result<u32> {
    use std::os::fd::AsRawFd;
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt with a correctly sized ucred buffer.
    let r = unsafe {
        libc::getsockopt(
            c.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    if r != 0 {
        bail!("SO_PEERCRED: {}", std::io::Error::last_os_error());
    }
    Ok(cred.uid)
}
