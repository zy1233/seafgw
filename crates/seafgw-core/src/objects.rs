//! Seafile object formats: commits, directory objects and file objects.
//!
//! The formats follow seafile-server `common/fs-mgr.c` and
//! `common/commit-mgr.c` (repo version 1):
//!
//! * fs objects (dirs and files) are JSON, serialized like jansson's
//!   `json_dumps(obj, JSON_SORT_KEYS)`, then zlib-compressed. The object ID is
//!   the SHA-1 of the *uncompressed* JSON text.
//! * commit objects are plain (uncompressed) JSON. The commit ID is a SHA-1
//!   over selected fields, not over the JSON text.
//! * an empty directory or an empty file has the ID [`EMPTY_SHA1`] and has
//!   no stored object.

use std::io::{Read, Write};

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::error::{Error, Result};

/// ID of the empty directory and of the empty file.
pub const EMPTY_SHA1: &str = "0000000000000000000000000000000000000000";

/// `SEAF_METADATA_TYPE_FILE`
pub const TYPE_FILE: i64 = 1;
/// `SEAF_METADATA_TYPE_DIR`
pub const TYPE_DIR: i64 = 3;

/// Mode of a regular file dirent (S_IFREG | 0644).
pub const MODE_FILE: u32 = 0o100644;
/// Mode of a directory dirent (S_IFDIR).
pub const MODE_DIR: u32 = 0o040000;

const S_IFMT: u32 = 0o170000;

pub fn mode_is_dir(mode: u32) -> bool {
    mode & S_IFMT == 0o040000
}

pub fn mode_is_regular(mode: u32) -> bool {
    mode & S_IFMT == 0o100000
}

/// Returns true for a 40-character lower-case hex string.
pub fn is_object_id(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn sha1_hex(data: &[u8]) -> String {
    hex::encode(Sha1::digest(data))
}

// ---------------------------------------------------------------------------
// jansson-compatible JSON writer
// ---------------------------------------------------------------------------

/// Writes `s` as a JSON string the way jansson's `json_dumps` does without
/// `JSON_ENSURE_ASCII` and `JSON_ESCAPE_SLASH`: UTF-8 is kept as is, `"` and
/// `\` are escaped, control characters use the short escapes or `\uXXXX`.
fn write_json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

// ---------------------------------------------------------------------------
// fs objects
// ---------------------------------------------------------------------------

/// One entry of a directory object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dirent {
    pub id: String,
    pub mode: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modifier: Option<String>,
    #[serde(default)]
    pub mtime: i64,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
}

impl Dirent {
    pub fn new_file(name: &str, id: &str, mtime: i64, modifier: &str, size: i64) -> Self {
        Dirent {
            id: id.to_string(),
            mode: MODE_FILE,
            modifier: Some(modifier.to_string()),
            mtime,
            name: name.to_string(),
            size: Some(size),
        }
    }

    pub fn new_dir(name: &str, id: &str, mtime: i64) -> Self {
        Dirent {
            id: id.to_string(),
            mode: MODE_DIR,
            modifier: None,
            mtime,
            name: name.to_string(),
            size: None,
        }
    }

    pub fn is_dir(&self) -> bool {
        mode_is_dir(self.mode)
    }

    pub fn is_file(&self) -> bool {
        mode_is_regular(self.mode)
    }

    /// Keys sorted: id, mode, modifier, mtime, name, size. `modifier` and
    /// `size` are only present for regular files.
    fn write_json(&self, out: &mut String) {
        out.push_str("{\"id\": ");
        write_json_str(out, &self.id);
        out.push_str(&format!(", \"mode\": {}", self.mode));
        if self.is_file() {
            out.push_str(", \"modifier\": ");
            write_json_str(out, self.modifier.as_deref().unwrap_or(""));
        }
        out.push_str(&format!(", \"mtime\": {}", self.mtime));
        out.push_str(", \"name\": ");
        write_json_str(out, &self.name);
        if self.is_file() {
            out.push_str(&format!(", \"size\": {}", self.size.unwrap_or(0)));
        }
        out.push('}');
    }
}

/// A directory object (`SeafDir`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SeafDir {
    /// Entries in Seafile order: names sorted descending by byte value
    /// (`strcmp(b, a)`).
    pub entries: Vec<Dirent>,
}

#[derive(Deserialize)]
struct SeafDirJson {
    #[serde(rename = "type")]
    obj_type: i64,
    version: i64,
    dirents: Vec<Dirent>,
}

impl SeafDir {
    pub fn new(mut entries: Vec<Dirent>) -> Self {
        sort_dirents(&mut entries);
        SeafDir { entries }
    }

    /// Canonical JSON text. The object ID is the SHA-1 of this text.
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(64 + self.entries.len() * 128);
        out.push_str("{\"dirents\": [");
        for (i, d) in self.entries.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            d.write_json(&mut out);
        }
        out.push_str(&format!("], \"type\": {}, \"version\": 1}}", TYPE_DIR));
        out
    }

    /// Returns `(id, compressed object)`. An empty directory returns
    /// [`EMPTY_SHA1`] and an empty buffer; it is never uploaded.
    pub fn encode(&self) -> (String, Vec<u8>) {
        if self.entries.is_empty() {
            return (EMPTY_SHA1.to_string(), Vec::new());
        }
        let json = self.to_json();
        (sha1_hex(json.as_bytes()), zlib_compress(json.as_bytes()))
    }

    pub fn decode(id: &str, compressed: &[u8]) -> Result<SeafDir> {
        if id == EMPTY_SHA1 {
            return Ok(SeafDir::default());
        }
        let raw = zlib_decompress(compressed)?;
        let j: SeafDirJson = serde_json::from_slice(&raw)
            .map_err(|e| Error::Format(format!("dir object {id}: {e}")))?;
        if j.obj_type != TYPE_DIR || j.version < 1 {
            return Err(Error::Format(format!("object {id} is not a v1 dir object")));
        }
        for d in &j.dirents {
            if !is_object_id(&d.id) {
                return Err(Error::Format(format!("dir object {id}: bad dirent id {}", d.id)));
            }
        }
        let mut entries = j.dirents;
        if !is_sorted_desc(&entries) {
            // Only some very old objects are not sorted.
            sort_dirents(&mut entries);
        }
        Ok(SeafDir { entries })
    }

    pub fn get(&self, name: &str) -> Option<&Dirent> {
        self.entries.iter().find(|d| d.name == name)
    }
}

fn sort_dirents(entries: &mut [Dirent]) {
    entries.sort_by(|a, b| b.name.as_bytes().cmp(a.name.as_bytes()));
}

fn is_sorted_desc(entries: &[Dirent]) -> bool {
    entries.windows(2).all(|w| w[0].name.as_bytes() >= w[1].name.as_bytes())
}

/// A file object (`Seafile`): the ordered list of block IDs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SeafFile {
    pub size: u64,
    pub block_ids: Vec<String>,
}

#[derive(Deserialize)]
struct SeafFileJson {
    #[serde(rename = "type")]
    obj_type: i64,
    version: i64,
    size: u64,
    block_ids: Vec<String>,
}

impl SeafFile {
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(64 + self.block_ids.len() * 44);
        out.push_str("{\"block_ids\": [");
        for (i, b) in self.block_ids.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            write_json_str(&mut out, b);
        }
        out.push_str(&format!(
            "], \"size\": {}, \"type\": {}, \"version\": 1}}",
            self.size, TYPE_FILE
        ));
        out
    }

    /// Returns `(id, compressed object)`. An empty file returns
    /// [`EMPTY_SHA1`] and an empty buffer.
    pub fn encode(&self) -> (String, Vec<u8>) {
        if self.block_ids.is_empty() {
            return (EMPTY_SHA1.to_string(), Vec::new());
        }
        let json = self.to_json();
        (sha1_hex(json.as_bytes()), zlib_compress(json.as_bytes()))
    }

    pub fn decode(id: &str, compressed: &[u8]) -> Result<SeafFile> {
        if id == EMPTY_SHA1 {
            return Ok(SeafFile::default());
        }
        let raw = zlib_decompress(compressed)?;
        let j: SeafFileJson = serde_json::from_slice(&raw)
            .map_err(|e| Error::Format(format!("file object {id}: {e}")))?;
        if j.obj_type != TYPE_FILE || j.version < 1 {
            return Err(Error::Format(format!("object {id} is not a v1 file object")));
        }
        for b in &j.block_ids {
            if !is_object_id(b) {
                return Err(Error::Format(format!("file object {id}: bad block id {b}")));
            }
        }
        Ok(SeafFile { size: j.size, block_ids: j.block_ids })
    }
}

/// Decoded fs object of either kind.
#[derive(Debug, Clone)]
pub enum FsObject {
    Dir(SeafDir),
    File(SeafFile),
}

impl FsObject {
    /// Decodes a compressed fs object when the caller does not know its kind
    /// (for example, from a `pack-fs` response).
    pub fn decode(id: &str, compressed: &[u8]) -> Result<FsObject> {
        let raw = zlib_decompress(compressed)?;
        let v: serde_json::Value = serde_json::from_slice(&raw)
            .map_err(|e| Error::Format(format!("fs object {id}: {e}")))?;
        match v.get("type").and_then(|t| t.as_i64()) {
            Some(TYPE_DIR) => Ok(FsObject::Dir(SeafDir::decode(id, compressed)?)),
            Some(TYPE_FILE) => Ok(FsObject::File(SeafFile::decode(id, compressed)?)),
            other => Err(Error::Format(format!("fs object {id}: unknown type {other:?}"))),
        }
    }
}

// ---------------------------------------------------------------------------
// commits
// ---------------------------------------------------------------------------

/// A commit object. Field order follows `commit_to_json_object()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub commit_id: String,
    pub root_id: String,
    pub repo_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_name: Option<String>,
    pub creator: String,
    pub description: String,
    pub ctime: i64,
    pub parent_id: Option<String>,
    pub second_parent_id: Option<String>,
    #[serde(default)]
    pub repo_name: String,
    #[serde(default)]
    pub repo_desc: String,
    #[serde(default)]
    pub repo_category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enc_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_local_history: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_merge: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repaired: Option<i64>,
}

/// `creator` value used by clients that do not set a peer ID.
pub const NULL_CREATOR: &str = "0000000000000000000000000000000000000000";

impl Commit {
    /// Creates a new commit on top of `parent` with a new root tree. The
    /// commit ID is computed as `compute_commit_id()` in commit-mgr.c does.
    pub fn new_child(
        parent: &Commit,
        root_id: &str,
        creator_name: &str,
        description: &str,
        ctime: i64,
        device_name: &str,
    ) -> Commit {
        let mut c = Commit {
            commit_id: String::new(),
            root_id: root_id.to_string(),
            repo_id: parent.repo_id.clone(),
            creator_name: Some(creator_name.to_string()),
            creator: NULL_CREATOR.to_string(),
            description: description.to_string(),
            ctime,
            parent_id: Some(parent.commit_id.clone()),
            second_parent_id: None,
            repo_name: parent.repo_name.clone(),
            repo_desc: parent.repo_desc.clone(),
            repo_category: None,
            device_name: Some(device_name.to_string()),
            client_version: Some(concat!("seafgw-", env!("CARGO_PKG_VERSION")).to_string()),
            encrypted: None,
            enc_version: None,
            no_local_history: None,
            version: Some(parent.version.unwrap_or(1)),
            conflict: None,
            new_merge: None,
            repaired: None,
        };
        c.commit_id = c.compute_id();
        c
    }

    /// SHA-1 over root_id\0, creator\0, creator_name\0 (if set),
    /// description\0 and ctime as a big-endian i64.
    pub fn compute_id(&self) -> String {
        let mut h = Sha1::new();
        h.update(self.root_id.as_bytes());
        h.update([0u8]);
        h.update(self.creator.as_bytes());
        h.update([0u8]);
        if let Some(n) = &self.creator_name {
            h.update(n.as_bytes());
            h.update([0u8]);
        }
        h.update(self.description.as_bytes());
        h.update([0u8]);
        h.update(self.ctime.to_be_bytes());
        hex::encode(h.finalize())
    }

    pub fn is_encrypted(&self) -> bool {
        matches!(self.encrypted.as_deref(), Some("true"))
    }

    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("commit serializes")
    }

    pub fn from_json(data: &[u8]) -> Result<Commit> {
        let c: Commit =
            serde_json::from_slice(data).map_err(|e| Error::Format(format!("commit: {e}")))?;
        if !is_object_id(&c.commit_id) || !is_object_id(&c.root_id) {
            return Err(Error::Format("commit has a bad id".into()));
        }
        Ok(c)
    }
}

// ---------------------------------------------------------------------------
// zlib
// ---------------------------------------------------------------------------

pub fn zlib_compress(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data).expect("write to Vec");
    e.finish().expect("finish to Vec")
}

pub fn zlib_decompress(data: &[u8]) -> Result<Vec<u8>> {
    let mut d = flate2::read::ZlibDecoder::new(data);
    let mut out = Vec::new();
    d.read_to_end(&mut out).map_err(|e| Error::Format(format!("zlib: {e}")))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_json_matches_jansson_layout() {
        let d = SeafDir::new(vec![
            Dirent::new_dir("a", "1111111111111111111111111111111111111111", 10),
            Dirent::new_file("b.txt", "2222222222222222222222222222222222222222", 20, "u@x.com", 5),
        ]);
        assert_eq!(
            d.to_json(),
            "{\"dirents\": [{\"id\": \"2222222222222222222222222222222222222222\", \"mode\": 33188, \
             \"modifier\": \"u@x.com\", \"mtime\": 20, \"name\": \"b.txt\", \"size\": 5}, \
             {\"id\": \"1111111111111111111111111111111111111111\", \"mode\": 16384, \"mtime\": 10, \
             \"name\": \"a\"}], \"type\": 3, \"version\": 1}"
        );
    }

    #[test]
    fn dir_roundtrip_keeps_id() {
        let d = SeafDir::new(vec![
            Dirent::new_file("中文 \"q\"\n.txt", "2222222222222222222222222222222222222222", 20, "u", 5),
            Dirent::new_dir("x", EMPTY_SHA1, 1),
        ]);
        let (id, data) = d.encode();
        let back = SeafDir::decode(&id, &data).unwrap();
        assert_eq!(back, d);
        assert_eq!(back.encode().0, id);
    }

    #[test]
    fn file_json() {
        let f = SeafFile { size: 7, block_ids: vec!["a".repeat(40)] };
        assert_eq!(
            f.to_json(),
            format!("{{\"block_ids\": [\"{}\"], \"size\": 7, \"type\": 1, \"version\": 1}}", "a".repeat(40))
        );
        let (id, data) = f.encode();
        assert_eq!(SeafFile::decode(&id, &data).unwrap(), f);
        assert_eq!(SeafFile::default().encode().0, EMPTY_SHA1);
    }

    #[test]
    fn dirents_sorted_descending() {
        let d = SeafDir::new(vec![
            Dirent::new_dir("B", EMPTY_SHA1, 0),
            Dirent::new_dir("a", EMPTY_SHA1, 0),
            Dirent::new_dir("c", EMPTY_SHA1, 0),
        ]);
        let names: Vec<_> = d.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["c", "a", "B"]);
    }

    #[test]
    fn control_chars_escape_uppercase_hex() {
        let mut s = String::new();
        write_json_str(&mut s, "a\u{1}/b");
        assert_eq!(s, "\"a\\u0001/b\"");
    }
}
