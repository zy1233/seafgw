//! HTTP clients for Seafile.
//!
//! * [`SyncClient`]: the sync protocol served by the file server under
//!   `/seafhttp/repo/<repo_id>/...` (handlers in seafile-server
//!   `fileserver/sync_api.go` and `server/http-server.c`). It authenticates
//!   with a per-library sync token in the `Seafile-Repo-Token` header.
//! * [`ApiClient`]: the seahub Web API (`/api2/`, `/api/v2.1/`), used for the
//!   library list, sync tokens and Pro file locks. It authenticates with the
//!   user's API token (`Authorization: Token <key>`).

use std::time::Duration;

use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::StatusCode;
use serde::Deserialize;

use crate::error::{Error, Result};
use crate::objects::Commit;

/// Status codes the file server uses in addition to the standard ones.
pub mod status {
    pub const NO_QUOTA: u16 = 443;
    pub const REPO_DELETED: u16 = 444;
    pub const REPO_CORRUPTED: u16 = 445;
    pub const BLOCK_MISSING: u16 = 446;
}

/// Builds the shared HTTP client. One client keeps one connection pool.
pub fn http_client() -> Client {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(300))
        .pool_max_idle_per_host(16)
        .user_agent(concat!("seafgw/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("http client")
}

fn map_status(resp: Response, what: &str) -> Result<Response> {
    let code = resp.status();
    if code.is_success() {
        return Ok(resp);
    }
    let body = resp.text().unwrap_or_default();
    let body = body.chars().take(200).collect::<String>();
    Err(match code.as_u16() {
        401 => Error::Unauthorized,
        403 => Error::PermissionDenied,
        404 => Error::NotFound,
        status::NO_QUOTA => Error::NoQuota,
        status::REPO_DELETED => Error::NotFound,
        _ => Error::Server(format!("{what}: HTTP {code}: {body}")),
    })
}

/// Retries a request on connection errors and 5xx responses.
fn send_retry(make: impl Fn() -> RequestBuilder, what: &str) -> Result<Response> {
    let mut delay = Duration::from_millis(200);
    let mut last_err = None;
    for attempt in 0..4 {
        if attempt > 0 {
            std::thread::sleep(delay);
            delay *= 3;
        }
        match make().send() {
            Ok(r) if r.status().is_server_error() => {
                last_err = Some(map_status(r, what).unwrap_err());
            }
            Ok(r) => return map_status(r, what),
            Err(e) if e.is_connect() || e.is_timeout() => {
                last_err = Some(Error::Http(format!("{what}: {e}")));
            }
            Err(e) => return Err(Error::Http(format!("{what}: {e}"))),
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Http(what.to_string())))
}

// ---------------------------------------------------------------------------
// Sync protocol
// ---------------------------------------------------------------------------

/// Client for one library on the file server.
#[derive(Clone)]
pub struct SyncClient {
    http: Client,
    base: String,
    repo_id: String,
    token: String,
}

#[derive(Deserialize)]
struct HeadResp {
    #[serde(default)]
    is_corrupted: i32,
    #[serde(default)]
    head_commit_id: Option<String>,
}

/// Upper bound for one `recv-fs` request body.
const RECV_FS_BATCH: usize = 2 * 1024 * 1024;
/// Upper bound of IDs per `pack-fs`, `check-fs` and `check-blocks` request.
const ID_BATCH: usize = 1000;

impl SyncClient {
    /// `fileserver_url` is the file server root, for example
    /// `https://seafile.example.com/seafhttp`.
    pub fn new(http: Client, fileserver_url: &str, repo_id: &str, token: &str) -> Self {
        SyncClient {
            http,
            base: format!("{}/repo/{}", fileserver_url.trim_end_matches('/'), repo_id),
            repo_id: repo_id.to_string(),
            token: token.to_string(),
        }
    }

    pub fn repo_id(&self) -> &str {
        &self.repo_id
    }

    fn get(&self, path: &str) -> RequestBuilder {
        self.http
            .get(format!("{}/{}", self.base, path))
            .header("Seafile-Repo-Token", &self.token)
    }

    fn req(&self, method: reqwest::Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, format!("{}/{}", self.base, path))
            .header("Seafile-Repo-Token", &self.token)
    }

    /// `GET permission-check/?op=download|upload`
    pub fn permission_check(&self, upload: bool) -> Result<()> {
        let op = if upload { "upload" } else { "download" };
        send_retry(
            || {
                self.get("permission-check/").query(&[
                    ("op", op),
                    ("client_id", "0000000000000000000000000000000000000000"),
                    ("client_name", "seafgw"),
                ])
            },
            "permission-check",
        )?;
        Ok(())
    }

    /// `GET quota-check/?delta=N`
    pub fn quota_check(&self, delta: i64) -> Result<()> {
        send_retry(
            || self.get("quota-check/").query(&[("delta", delta.to_string())]),
            "quota-check",
        )?;
        Ok(())
    }

    /// `GET commit/HEAD`
    pub fn get_head(&self) -> Result<String> {
        let r: HeadResp = send_retry(|| self.get("commit/HEAD"), "get head")?.json()?;
        if r.is_corrupted != 0 {
            return Err(Error::Server("library is corrupted".into()));
        }
        r.head_commit_id.ok_or_else(|| Error::Server("no head commit".into()))
    }

    /// `GET commit/<id>`
    pub fn get_commit(&self, id: &str) -> Result<Commit> {
        let data = send_retry(|| self.get(&format!("commit/{id}")), "get commit")?.bytes()?;
        Commit::from_json(&data)
    }

    /// `PUT commit/<id>`
    pub fn put_commit(&self, c: &Commit) -> Result<()> {
        let body = c.to_json();
        send_retry(
            || self.req(reqwest::Method::PUT, &format!("commit/{}", c.commit_id)).body(body.clone()),
            "put commit",
        )?;
        Ok(())
    }

    /// `PUT commit/HEAD?head=<id>`. The server fast-forwards or does a
    /// three-way merge with conflict copies when the head moved.
    pub fn update_head(&self, new_head: &str) -> Result<()> {
        send_retry(
            || self.req(reqwest::Method::PUT, "commit/HEAD").query(&[("head", new_head)]),
            "update head",
        )?;
        Ok(())
    }

    /// `GET fs-id-list/?server-head=..&client-head=..`: IDs of fs objects
    /// reachable from `server_head` and not from `client_head`.
    pub fn fs_id_list(&self, server_head: &str, client_head: Option<&str>, dir_only: bool) -> Result<Vec<String>> {
        let mut q: Vec<(&str, &str)> = vec![("server-head", server_head)];
        if let Some(c) = client_head {
            q.push(("client-head", c));
        }
        if dir_only {
            q.push(("dir-only", "1"));
        }
        Ok(send_retry(|| self.get("fs-id-list/").query(&q), "fs-id-list")?.json()?)
    }

    /// `POST pack-fs`: fetches compressed fs objects. The server stops after
    /// about 1 MB, so this repeats until all objects arrived.
    pub fn pack_fs(&self, ids: &[String]) -> Result<Vec<(String, Vec<u8>)>> {
        let mut out = Vec::with_capacity(ids.len());
        let mut rest: &[String] = ids;
        while !rest.is_empty() {
            let batch = &rest[..rest.len().min(ID_BATCH)];
            let body = serde_json::to_vec(batch).expect("json");
            let data = send_retry(
                || self.req(reqwest::Method::POST, "pack-fs/").body(body.clone()),
                "pack-fs",
            )?
            .bytes()?;
            let parsed = parse_pack(&data)?;
            if parsed.is_empty() {
                return Err(Error::Server("pack-fs returned no objects".into()));
            }
            let n = parsed.len();
            out.extend(parsed);
            rest = &rest[n..];
        }
        Ok(out)
    }

    fn check_exist(&self, path: &str, ids: &[String]) -> Result<Vec<String>> {
        let mut needed = Vec::new();
        for batch in ids.chunks(ID_BATCH) {
            let body = serde_json::to_vec(batch).expect("json");
            let v: Vec<String> = send_retry(
                || self.req(reqwest::Method::POST, path).body(body.clone()),
                path,
            )?
            .json()?;
            needed.extend(v);
        }
        Ok(needed)
    }

    /// `POST check-fs`: returns the IDs the server does not have.
    pub fn check_fs(&self, ids: &[String]) -> Result<Vec<String>> {
        self.check_exist("check-fs/", ids)
    }

    /// `POST check-blocks`: returns the IDs the server does not have.
    pub fn check_blocks(&self, ids: &[String]) -> Result<Vec<String>> {
        self.check_exist("check-blocks/", ids)
    }

    /// `POST recv-fs`: uploads compressed fs objects. Body: for each object,
    /// 40-byte ID, 4-byte big-endian length, data.
    pub fn recv_fs(&self, objs: &[(String, Vec<u8>)]) -> Result<()> {
        let mut body = Vec::new();
        let flush = |body: &mut Vec<u8>| -> Result<()> {
            if body.is_empty() {
                return Ok(());
            }
            let b = std::mem::take(body);
            send_retry(|| self.req(reqwest::Method::POST, "recv-fs/").body(b.clone()), "recv-fs")?;
            Ok(())
        };
        for (id, data) in objs {
            body.extend_from_slice(id.as_bytes());
            body.extend_from_slice(&(data.len() as u32).to_be_bytes());
            body.extend_from_slice(data);
            if body.len() >= RECV_FS_BATCH {
                flush(&mut body)?;
            }
        }
        flush(&mut body)
    }

    /// `GET block/<id>`
    pub fn get_block(&self, id: &str) -> Result<Vec<u8>> {
        Ok(send_retry(|| self.get(&format!("block/{id}")), "get block")?.bytes()?.to_vec())
    }

    /// `PUT block/<id>`
    pub fn put_block(&self, id: &str, data: Vec<u8>) -> Result<()> {
        send_retry(
            || self.req(reqwest::Method::PUT, &format!("block/{id}")).body(data.clone()),
            "put block",
        )?;
        Ok(())
    }

    /// `GET block-map/<file_id>`: size of each block of a file.
    pub fn block_map(&self, file_id: &str) -> Result<Vec<u64>> {
        Ok(send_retry(|| self.get(&format!("block-map/{file_id}")), "block-map")?.json()?)
    }
}

/// Parses a `pack-fs` response: repeated (40-byte ID, u32 BE length, data).
pub fn parse_pack(mut data: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    while !data.is_empty() {
        if data.len() < 44 {
            return Err(Error::Format("truncated pack-fs response".into()));
        }
        let id = std::str::from_utf8(&data[..40])
            .map_err(|_| Error::Format("bad id in pack-fs".into()))?
            .to_string();
        let len = u32::from_be_bytes(data[40..44].try_into().unwrap()) as usize;
        if data.len() < 44 + len {
            return Err(Error::Format("truncated pack-fs object".into()));
        }
        out.push((id, data[44..44 + len].to_vec()));
        data = &data[44 + len..];
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Web API
// ---------------------------------------------------------------------------

/// A library as `GET /api2/repos/` returns it.
#[derive(Debug, Clone, Deserialize)]
pub struct RepoInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub encrypted: bool,
    #[serde(default)]
    pub permission: String,
    #[serde(default, rename = "type")]
    pub repo_type: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub mtime: i64,
    #[serde(default)]
    pub head_commit_id: Option<String>,
}

impl RepoInfo {
    pub fn writable(&self) -> bool {
        self.permission == "rw"
    }
}

/// Lock state of one file, from a directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockInfo {
    pub name: String,
    pub owner: String,
    pub by_me: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AccountInfo {
    pub email: String,
    #[serde(default)]
    pub usage: i64,
    /// Bytes; negative means unlimited.
    #[serde(default)]
    pub total: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerInfo {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub features: Vec<String>,
}

impl ServerInfo {
    pub fn is_pro(&self) -> bool {
        self.features.iter().any(|f| f == "seafile-pro")
    }
}

/// Client for the seahub Web API with one user's API token.
#[derive(Clone)]
pub struct ApiClient {
    http: Client,
    base: String,
    token: String,
}

#[derive(Deserialize)]
struct DownloadInfo {
    token: String,
}

#[derive(Deserialize)]
struct DirListing {
    #[serde(default)]
    dirent_list: Vec<DirListingEntry>,
}

#[derive(Deserialize)]
struct DirListingEntry {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    #[serde(default)]
    is_locked: bool,
    #[serde(default)]
    lock_owner: Option<String>,
    #[serde(default)]
    locked_by_me: bool,
}

impl ApiClient {
    /// `server_url` is the seahub root, for example
    /// `https://seafile.example.com`.
    pub fn new(http: Client, server_url: &str, api_token: &str) -> Self {
        ApiClient {
            http,
            base: server_url.trim_end_matches('/').to_string(),
            token: api_token.to_string(),
        }
    }

    fn req(&self, method: reqwest::Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, format!("{}{}", self.base, path))
            .header("Authorization", format!("Token {}", self.token))
            .header("Accept", "application/json")
    }

    /// Logs in with a password and returns an API token. Used by tests and
    /// by the "static token" setup; the gateway itself uses delegated
    /// signing (see seafgwd).
    pub fn login(http: &Client, server_url: &str, username: &str, password: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct T {
            token: String,
        }
        let url = format!("{}/api2/auth-token/", server_url.trim_end_matches('/'));
        let r = http
            .post(url)
            .form(&[("username", username), ("password", password)])
            .send()?;
        if r.status() == StatusCode::BAD_REQUEST {
            return Err(Error::Unauthorized);
        }
        Ok(map_status(r, "auth-token")?.json::<T>()?.token)
    }

    pub fn http(&self) -> &Client {
        &self.http
    }

    pub fn server_url(&self) -> &str {
        &self.base
    }

    /// `GET /api2/server-info/`: version and feature list ("seafile-pro"
    /// on Seafile Pro).
    pub fn server_info(&self) -> Result<ServerInfo> {
        Ok(send_retry(|| self.req(reqwest::Method::GET, "/api2/server-info/"), "server-info")?.json()?)
    }

    pub fn account_info(&self) -> Result<AccountInfo> {
        Ok(send_retry(|| self.req(reqwest::Method::GET, "/api2/account/info/"), "account info")?.json()?)
    }

    /// All libraries the user can see, encrypted ones included.
    pub fn list_repos(&self) -> Result<Vec<RepoInfo>> {
        Ok(send_retry(|| self.req(reqwest::Method::GET, "/api2/repos/"), "list repos")?.json()?)
    }

    /// Sync token for one library, as the desktop client gets it.
    pub fn sync_token(&self, repo_id: &str) -> Result<String> {
        let path = format!("/api2/repos/{repo_id}/download-info/");
        let d: DownloadInfo = send_retry(|| self.req(reqwest::Method::GET, &path), "download-info")?.json()?;
        Ok(d.token)
    }

    /// Lock state of the files in one directory (Pro). On CE all files show
    /// as not locked.
    pub fn dir_locks(&self, repo_id: &str, dir: &str) -> Result<Vec<LockInfo>> {
        let path = format!("/api/v2.1/repos/{repo_id}/dir/");
        let l: DirListing = send_retry(
            || self.req(reqwest::Method::GET, &path).query(&[("p", dir), ("t", "f")]),
            "dir listing",
        )?
        .json()?;
        Ok(l.dirent_list
            .into_iter()
            .filter(|e| e.kind == "file" && e.is_locked)
            .map(|e| LockInfo { name: e.name, owner: e.lock_owner.unwrap_or_default(), by_me: e.locked_by_me })
            .collect())
    }

    fn file_op(&self, repo_id: &str, file: &str, op: &str) -> Result<()> {
        let path = format!("/api/v2.1/repos/{repo_id}/file/");
        let r = self
            .req(reqwest::Method::PUT, &path)
            .query(&[("p", file)])
            .form(&[("operation", op)])
            .send()?;
        if r.status() == StatusCode::BAD_REQUEST {
            let body = r.text().unwrap_or_default();
            // seahub answers 400 "File is locked" when another user holds it.
            return Err(if body.contains("locked") && op == "lock" {
                Error::Locked
            } else {
                Error::Server(format!("{op}: {body}"))
            });
        }
        map_status(r, op)?;
        Ok(())
    }

    /// Takes the Pro file lock for this user.
    pub fn lock_file(&self, repo_id: &str, file: &str) -> Result<()> {
        self.file_op(repo_id, file, "lock")
    }

    pub fn unlock_file(&self, repo_id: &str, file: &str) -> Result<()> {
        self.file_op(repo_id, file, "unlock")
    }

    pub fn refresh_lock(&self, repo_id: &str, file: &str) -> Result<()> {
        self.file_op(repo_id, file, "refresh-lock")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_parsing() {
        let mut b = Vec::new();
        for (id, d) in [("a".repeat(40), b"xyz".to_vec()), ("b".repeat(40), vec![])] {
            b.extend_from_slice(id.as_bytes());
            b.extend_from_slice(&(d.len() as u32).to_be_bytes());
            b.extend_from_slice(&d);
        }
        let p = parse_pack(&b).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].1, b"xyz");
        assert!(parse_pack(&b[..50]).is_err());
    }
}
