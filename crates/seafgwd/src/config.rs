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

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let c: Config = toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        if c.gateway.name.is_empty() || c.gateway.name.len() > 30 {
            bail!("gateway.name must have 1 to 30 characters");
        }
        Ok(c)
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
    }
}
