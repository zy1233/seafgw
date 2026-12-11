//! Tests against a real Seafile server.
//!
//! Start one with `tests/e2e/seafile-ce.yml`, then run
//!
//! ```text
//! SEAFGW_TEST_URL=http://127.0.0.1:8000 cargo test -p seafgw-core --test live_server -- --test-threads=1
//! ```
//!
//! Without `SEAFGW_TEST_URL` the tests do nothing.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use reqwest::blocking::{multipart, Client};
use seafgw_core::fs::{FsConfig, SeafFs};
use seafgw_core::library::{Kind, LibConfig};
use seafgw_core::transport::{http_client, ApiClient};
use serde_json::Value;

const ADMIN: &str = "admin@seafgw.test";
const ADMIN_PW: &str = "seafgw-admin";

struct Server {
    url: String,
    http: Client,
    token: String,
}

impl Server {
    fn get() -> Option<Server> {
        let url = std::env::var("SEAFGW_TEST_URL").ok()?;
        let http = http_client();
        let user = std::env::var("SEAFGW_TEST_USER").unwrap_or_else(|_| ADMIN.into());
        let pw = std::env::var("SEAFGW_TEST_PASSWORD").unwrap_or_else(|_| ADMIN_PW.into());
        let token = ApiClient::login(&http, &url, &user, &pw).expect("login");
        Some(Server { url, http, token })
    }

    fn auth(&self, rb: reqwest::blocking::RequestBuilder) -> reqwest::blocking::RequestBuilder {
        rb.header("Authorization", format!("Token {}", self.token))
    }

    fn create_repo(&self, name: &str) -> String {
        let r: Value = self
            .auth(self.http.post(format!("{}/api2/repos/", self.url)))
            .form(&[("name", name), ("desc", "seafgw test")])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        r["repo_id"].as_str().unwrap().to_string()
    }

    fn delete_repo(&self, id: &str) {
        let _ = self.auth(self.http.delete(format!("{}/api2/repos/{}/", self.url, id))).send();
    }

    fn download(&self, repo: &str, path: &str) -> Option<Vec<u8>> {
        let r = self
            .auth(self.http.get(format!("{}/api2/repos/{}/file/", self.url, repo)))
            .query(&[("p", path)])
            .send()
            .unwrap();
        if !r.status().is_success() {
            return None;
        }
        let link: String = r.json().unwrap();
        Some(self.http.get(link).send().unwrap().error_for_status().unwrap().bytes().unwrap().to_vec())
    }

    fn list(&self, repo: &str, dir: &str) -> Vec<String> {
        let v: Value = self
            .auth(self.http.get(format!("{}/api2/repos/{}/dir/", self.url, repo)))
            .query(&[("p", dir)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        let mut names: Vec<String> =
            v.as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap().to_string()).collect();
        names.sort();
        names
    }

    fn upload(&self, repo: &str, dir: &str, name: &str, data: &[u8]) {
        let link: String = self
            .auth(self.http.get(format!("{}/api2/repos/{}/upload-link/", self.url, repo)))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        let form = multipart::Form::new()
            .text("parent_dir", dir.to_string())
            .text("replace", "1")
            .part("file", multipart::Part::bytes(data.to_vec()).file_name(name.to_string()));
        self.auth(self.http.post(link)).multipart(form).send().unwrap().error_for_status().unwrap();
    }

    fn fs(&self, cache: &std::path::Path) -> SeafFs {
        let cfg = FsConfig {
            server_url: self.url.clone(),
            fileserver_url: None,
            cache_dir: cache.to_path_buf(),
            block_cache_bytes: 256 << 20,
            locks: None,
            lib: LibConfig {
                quiet: Duration::from_millis(300),
                max_delay: Duration::from_secs(2),
                poll: Duration::from_millis(500),
                device_name: "seafgw-test".into(),
                ..LibConfig::default()
            },
            repo_ttl: Duration::from_millis(200),
        };
        SeafFs::new(cfg, ApiClient::new(self.http.clone(), &self.url, &self.token)).unwrap()
    }
}

fn random_bytes(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            (x.wrapping_mul(0x2545F4914F6CDD1D) >> 56) as u8
        })
        .collect()
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(30) {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("timeout: {what}");
}

fn names(fs: &SeafFs, ino: u64) -> HashMap<String, seafgw_core::fs::Attr> {
    fs.readdir(ino).unwrap().into_iter().collect()
}

fn write_file(fs: &SeafFs, parent: u64, name: &str, data: &[u8]) -> u64 {
    let (attr, fh) = fs.create(parent, name).unwrap();
    // Write in 128 KiB pieces, as SMB and FUSE do.
    for (i, c) in data.chunks(128 << 10).enumerate() {
        fs.write(fh, (i * (128 << 10)) as u64, c).unwrap();
    }
    fs.release(fh).unwrap();
    attr.ino
}

fn read_file(fs: &SeafFs, ino: u64) -> Vec<u8> {
    let fh = fs.open(ino, false, false).unwrap();
    let mut out = Vec::new();
    loop {
        let b = fs.read(fh, out.len() as u64, 1 << 20).unwrap();
        if b.is_empty() {
            break;
        }
        out.extend_from_slice(&b);
    }
    fs.release(fh).unwrap();
    out
}

#[test]
fn write_read_rename_delete_roundtrip() {
    let Some(srv) = Server::get() else { return };
    let repo_name = format!("seafgw-rt-{}", rand_suffix());
    let repo = srv.create_repo(&repo_name);
    let cache = tempfile::tempdir().unwrap();
    let fs = srv.fs(cache.path());

    let lib = fs.lookup(1, &repo_name).unwrap();
    assert_eq!(lib.kind, Kind::Dir);
    let docs = fs.mkdir(lib.ino, "docs").unwrap();
    let small = b"hello from seafgw\n".to_vec();
    let big = random_bytes(9 * 1024 * 1024 + 12345, 7);
    let a = write_file(&fs, docs.ino, "a.txt", &small);
    write_file(&fs, docs.ino, "big.bin", &big);
    write_file(&fs, lib.ino, "empty.txt", b"");
    fs.mkdir(lib.ino, "emptydir").unwrap();
    // Unicode name with characters that need JSON escaping rules.
    write_file(&fs, lib.ino, "报告 \"v2\".txt", "中文内容".as_bytes());
    fs.sync_all().unwrap();

    assert_eq!(srv.download(&repo, "/docs/a.txt").unwrap(), small);
    let got = srv.download(&repo, "/docs/big.bin").unwrap();
    eprintln!("downloaded big.bin: {} bytes", got.len());
    assert_eq!(got, big);
    assert_eq!(srv.download(&repo, "/empty.txt").unwrap(), b"");
    assert_eq!(srv.download(&repo, "/报告 \"v2\".txt").unwrap(), "中文内容".as_bytes());
    assert_eq!(srv.list(&repo, "/"), vec!["docs", "emptydir", "empty.txt", "报告 \"v2\".txt"].into_iter().map(String::from).collect::<Vec<_>>().tap_sort());

    // A second gateway with an empty cache reads the same content.
    let cache2 = tempfile::tempdir().unwrap();
    let fs2 = srv.fs(cache2.path());
    let lib2 = fs2.lookup(1, &repo_name).unwrap();
    let docs2 = fs2.lookup(lib2.ino, "docs").unwrap();
    let big2 = fs2.lookup(docs2.ino, "big.bin").unwrap();
    assert_eq!(big2.size, big.len() as u64);
    assert_eq!(read_file(&fs2, big2.ino), big);

    // Overwrite part of a file; rename; delete.
    let fh = fs.open(a, true, false).unwrap();
    fs.write(fh, 0, b"HELLO").unwrap();
    fs.release(fh).unwrap();
    fs.rename(docs.ino, "a.txt", lib.ino, "b.txt").unwrap();
    fs.unlink(docs.ino, "big.bin").unwrap();
    fs.rmdir(lib.ino, "emptydir").unwrap();
    fs.sync_all().unwrap();
    assert_eq!(srv.download(&repo, "/b.txt").unwrap(), b"HELLO from seafgw\n");
    assert!(srv.download(&repo, "/docs/a.txt").is_none());
    assert_eq!(srv.list(&repo, "/docs"), Vec::<String>::new());
    // The inode follows the rename.
    assert_eq!(fs.lookup(lib.ino, "b.txt").unwrap().ino, a);

    // A change made on the web shows up in the gateway.
    srv.upload(&repo, "/", "web.txt", b"from web");
    wait_for("web upload visible", || names(&fs, lib.ino).contains_key("web.txt"));
    let w = fs.lookup(lib.ino, "web.txt").unwrap();
    assert_eq!(read_file(&fs, w.ino), b"from web");

    fs.shutdown();
    fs2.shutdown();
    srv.delete_repo(&repo);
}

#[test]
fn concurrent_edit_keeps_both_versions() {
    let Some(srv) = Server::get() else { return };
    let repo_name = format!("seafgw-cf-{}", rand_suffix());
    let repo = srv.create_repo(&repo_name);
    let cache = tempfile::tempdir().unwrap();
    let fs = srv.fs(cache.path());
    let lib = fs.lookup(1, &repo_name).unwrap();
    let f = write_file(&fs, lib.ino, "doc.txt", b"base\n");
    fs.sync_all().unwrap();

    // Gateway edit that is not committed yet...
    let fh = fs.open(f, true, true).unwrap();
    fs.write(fh, 0, b"gateway version\n").unwrap();
    // ...while another client changes the same file.
    srv.upload(&repo, "/", "doc.txt", b"web version\n");
    fs.release(fh).unwrap();
    fs.sync_all().unwrap();

    wait_for("conflict copy", || srv.list(&repo, "/").len() == 2);
    let listing = srv.list(&repo, "/");
    eprintln!("conflict listing: {listing:?}");
    let contents: Vec<Vec<u8>> = listing.iter().map(|n| srv.download(&repo, &format!("/{n}")).unwrap()).collect();
    assert!(contents.contains(&b"gateway version\n".to_vec()), "{listing:?}");
    assert!(contents.contains(&b"web version\n".to_vec()), "{listing:?}");
    // The gateway sees both files too.
    wait_for("gateway sees conflict copy", || names(&fs, lib.ino).len() == 2);

    fs.shutdown();
    srv.delete_repo(&repo);
}

fn rand_suffix() -> String {
    format!("{:08x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos())
}

trait TapSort {
    fn tap_sort(self) -> Self;
}
impl TapSort for Vec<String> {
    fn tap_sort(mut self) -> Self {
        self.sort();
        self
    }
}
