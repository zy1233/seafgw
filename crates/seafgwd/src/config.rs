//! seafgwd configuration file (TOML).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    #[serde(default)]
    pub gateway: Gateway,
    #[serde(default)]
    pub users: Users,
    pub token: Token,
    #[serde(default)]
    pub commit: Commit,
    #[serde(default)]
    pub locks: Locks,
    #[serde(default)]
    pub nfs: Nfs,
    #[serde(default)]
    pub vfs: Vfs,
}

/// Socket for the Samba VFS module `vfs_seafile`. With it, Samba reads and
/// writes the libraries without a FUSE mount. Only root can connect.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Vfs {
    pub enabled: bool,
    pub socket: std::path::PathBuf,
}

impl Default for Vfs {
    fn default() -> Self {
        Vfs { enabled: true, socket: "/run/seafgw/vfs.sock".into() }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    /// seahub root, for example `https://seafile.example.com`.
    pub url: String,
    /// File server root. Default: `<url>/seafhttp`.
    pub fileserver_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Gateway {
    /// Name of this gateway. Shows in the device name "seafgw@<name>".
    pub name: String,
    pub mount_root: PathBuf,
    pub cache_root: PathBuf,
    pub socket: PathBuf,
    pub block_cache_mb: u64,
    pub fuse_threads: usize,
    /// Seconds between token checks of each user session.
    pub check_interval_secs: u64,
    /// Run `smbcontrol` to close the SMB sessions of a user whose token was
    /// revoked.
    pub kick_smb_sessions: bool,
}

impl Default for Gateway {
    fn default() -> Self {
        Gateway {
            name: "gateway".into(),
            mount_root: "/srv/seafgw".into(),
            cache_root: "/var/lib/seafgw".into(),
            socket: "/run/seafgw/ctl.sock".into(),
            block_cache_mb: 2048,
            fuse_threads: 8,
            check_interval_secs: 30,
            kick_smb_sessions: true,
        }
    }
}

/// How an SMB user name maps to a Seafile account.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Users {
    /// `zhang` -> `zhang@<email_domain>`.
    pub email_domain: Option<String>,
    /// Explicit names; win over `email_domain`.
    pub map: HashMap<String, String>,
    /// Remove a `DOMAIN\` or `DOMAIN+` prefix from the SMB user name.
    pub strip_domain: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, tag = "mode", rename_all = "lowercase")]
pub enum Token {
    /// Gateway delegated signing (seahub-plugin, mTLS).
    Delegated {
        #[serde(default = "default_endpoint")]
        endpoint: String,
        /// Full URL of the token endpoint when it is not under
        /// `server.url` (for example, a separate mTLS port).
        url: Option<String>,
        client_cert: PathBuf,
        client_key: PathBuf,
        /// Extra CA for the server certificate (private CA).
        ca: Option<PathBuf>,
    },
    /// Fixed tokens from a file (`email = "token"`). For tests only.
    Static { file: PathBuf },
}

fn default_endpoint() -> String {
    "/api/v2.1/seafgw/user-token/".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Commit {
    pub quiet_ms: u64,
    pub max_delay_ms: u64,
    pub max_changes: u32,
    pub poll_ms: u64,
}

impl Default for Commit {
    fn default() -> Self {
        Commit { quiet_ms: 2000, max_delay_ms: 10000, max_changes: 500, poll_ms: 5000 }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LockMode {
    #[default]
    Auto,
    On,
    Off,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Locks {
    pub mode: LockMode,
}

/// NFSv3 export. NFSv3 trusts the uid that the client sends, so use it
/// only in a trusted network and list the client networks.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Nfs {
    pub enabled: bool,
    pub listen: String,
    /// Mount path, for example `/seafile` (`mount gw:/seafile /mnt`).
    pub export: String,
    /// Client networks (CIDR) that may connect. Required when enabled.
    pub allowed_networks: Vec<String>,
    /// Accept only clients that use a source port below 1024 (only root
    /// on the client can do that).
    pub require_privileged_port: bool,
    /// Close a file after this many ms without writes.
    pub write_idle_ms: u64,
    /// Explicit uid -> user name. Other uids are looked up in the system
    /// user database (local accounts, LDAP through NSS). The user name then
    /// maps to a Seafile account like an SMB user name.
    pub uid_map: HashMap<String, String>,
}

impl Default for Nfs {
    fn default() -> Self {
        Nfs {
            enabled: false,
            listen: "0.0.0.0:2049".into(),
            export: "/seafile".into(),
            allowed_networks: Vec::new(),
            require_privileged_port: true,
            write_idle_ms: 1000,
            uid_map: HashMap::new(),
        }
    }
}

/// An IP network in CIDR form.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cidr {
    addr: std::net::IpAddr,
    bits: u8,
}

impl Cidr {
    pub fn parse(s: &str) -> Result<Cidr> {
        let (a, b) = match s.split_once('/') {
            Some((a, b)) => (a, Some(b)),
            None => (s, None),
        };
        let addr: std::net::IpAddr = a.trim().parse().with_context(|| format!("bad address in {s}"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let bits = match b {
            Some(b) => b.trim().parse::<u8>().with_context(|| format!("bad prefix in {s}"))?,
            None => max,
        };
        if bits > max {
            bail!("bad prefix in {s}");
        }
        Ok(Cidr { addr, bits })
    }

    pub fn contains(&self, ip: std::net::IpAddr) -> bool {
        use std::net::IpAddr;
        // An IPv4 client on an IPv6 socket shows as ::ffff:a.b.c.d.
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
            v4 => v4,
        };
        match (self.addr, ip) {
            (IpAddr::V4(n), IpAddr::V4(a)) => {
                let mask = if self.bits == 0 { 0 } else { u32::MAX << (32 - self.bits) };
                u32::from(n) & mask == u32::from(a) & mask
            }
            (IpAddr::V6(n), IpAddr::V6(a)) => {
                let mask = if self.bits == 0 { 0 } else { u128::MAX << (128 - self.bits) };
                u128::from(n) & mask == u128::from(a) & mask
            }
            _ => false,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let c: Config = toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        if c.gateway.name.is_empty() || c.gateway.name.len() > 30 {
            bail!("gateway.name must have 1 to 30 characters");
        }
        if c.nfs.enabled {
            if c.nfs.allowed_networks.is_empty() {
                bail!("nfs.allowed_networks is empty: list the client networks (NFSv3 trusts the client)");
            }
            c.nfs_networks()?;
            c.nfs_uid_map()?;
            c.nfs.listen.parse::<std::net::SocketAddr>().context("nfs.listen")?;
        }
        Ok(c)
    }

    pub fn nfs_networks(&self) -> Result<Vec<Cidr>> {
        self.nfs.allowed_networks.iter().map(|n| Cidr::parse(n)).collect()
    }

    pub fn nfs_uid_map(&self) -> Result<HashMap<u32, String>> {
        self.nfs
            .uid_map
            .iter()
            .map(|(k, v)| Ok((k.parse::<u32>().with_context(|| format!("nfs.uid_map: bad uid {k}"))?, v.clone())))
            .collect()
    }

    /// Seafile account for an SMB user name.
    pub fn seafile_user(&self, smb_user: &str) -> Result<String> {
        let mut u = smb_user.to_string();
        if self.users.strip_domain {
            if let Some(i) = u.rfind(['\\', '+']) {
                u = u[i + 1..].to_string();
            }
        }
        if let Some(e) = self.users.map.get(&u) {
            return Ok(e.clone());
        }
        if u.contains('@') {
            return Ok(u);
        }
        match &self.users.email_domain {
            Some(d) => Ok(format!("{u}@{d}")),
            None => bail!("no Seafile account for user {smb_user}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_map_users() {
        let c: Config = toml::from_str(
            r#"
            [server]
            url = "https://seafile.example.com"
            [gateway]
            name = "gw1"
            [users]
            email_domain = "example.com"
            strip_domain = true
            map = { boss = "ceo@example.org" }
            [token]
            mode = "delegated"
            client_cert = "/etc/seafgw/gw.crt"
            client_key = "/etc/seafgw/gw.key"
            "#,
        )
        .unwrap();
        assert_eq!(c.seafile_user("CORP\\zhang").unwrap(), "zhang@example.com");
        assert_eq!(c.seafile_user("boss").unwrap(), "ceo@example.org");
        assert!(matches!(c.token, Token::Delegated { ref endpoint, .. } if endpoint == "/api/v2.1/seafgw/user-token/"));
        assert!(!c.nfs.enabled);
    }

    #[test]
    fn cidr() {
        let n = Cidr::parse("10.1.0.0/16").unwrap();
        assert!(n.contains("10.1.2.3".parse().unwrap()));
        assert!(n.contains("::ffff:10.1.2.3".parse().unwrap()));
        assert!(!n.contains("10.2.0.1".parse().unwrap()));
        assert!(Cidr::parse("0.0.0.0/0").unwrap().contains("8.8.8.8".parse().unwrap()));
        assert!(Cidr::parse("fd00::/8").unwrap().contains("fd12::1".parse().unwrap()));
        assert!(Cidr::parse("10.0.0.1").unwrap().contains("10.0.0.1".parse().unwrap()));
        assert!(Cidr::parse("10.0.0.0/33").is_err());
    }
}
