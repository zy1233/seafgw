//! In-memory working tree of one library.
//!
//! The tree is copy-on-write over the remote snapshot:
//!
//! * a directory is either `Unloaded` (only its remote object ID is known)
//!   or `Loaded` (its children are in memory);
//! * a file is either `Remote` (a file object ID on the server) or `Local`
//!   (an immutable staged file that waits for upload).
//!
//! Local changes are changes to this tree. A commit takes a [`Snapshot`] of
//! the dirty part, uploads it without holding the tree lock, and then marks
//! the nodes that did not change in the meantime as clean ([`Tree::mark_committed`]).
//! A new remote head is merged into the tree with a three-way rule
//! ([`Tree::rebase`]) so that local changes that are not committed yet are
//! kept.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::objects::{Dirent, SeafDir, EMPTY_SHA1};

static NEXT_NODE_ID: AtomicU64 = AtomicU64::new(1);

/// When set, dropped staged files are kept on disk (process shutdown with
/// changes that are not committed; the journal replays them).
pub static KEEP_STAGING: AtomicBool = AtomicBool::new(false);

fn next_node_id() -> u64 {
    NEXT_NODE_ID.fetch_add(1, Ordering::Relaxed)
}

/// A closed, immutable local file version. The staging file is removed when
/// the last reference goes away.
#[derive(Debug)]
pub struct Staged {
    pub path: PathBuf,
    pub size: u64,
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !KEEP_STAGING.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[derive(Debug, Clone)]
pub enum FileContent {
    Remote { id: String },
    Local { staged: Arc<Staged> },
}

#[derive(Debug, Clone)]
pub struct FileNode {
    pub size: u64,
    pub mtime: i64,
    pub modifier: String,
    pub content: FileContent,
}

impl FileNode {
    pub fn remote_id(&self) -> Option<&str> {
        match &self.content {
            FileContent::Remote { id } => Some(id),
            FileContent::Local { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum DirState {
    Unloaded {
        id: String,
    },
    Loaded {
        children: BTreeMap<String, Node>,
        /// `Some(id)` when the directory equals remote object `id`.
        clean_id: Option<String>,
        /// Remote version this directory was derived from (for three-way
        /// rebase). [`EMPTY_SHA1`] for a new directory.
        orig_id: String,
        /// Changes when the entries of this directory change.
        version: u64,
    },
}

#[derive(Debug, Clone)]
pub struct DirNode {
    pub node_id: u64,
    pub mtime: i64,
    pub state: DirState,
}

#[derive(Debug, Clone)]
pub enum Node {
    File(FileNode),
    Dir(DirNode),
}

impl Node {
    pub fn is_dir(&self) -> bool {
        matches!(self, Node::Dir(_))
    }

    pub fn from_dirent(d: &Dirent) -> Node {
        if d.is_dir() {
            Node::Dir(DirNode::unloaded(&d.id, d.mtime))
        } else {
            Node::File(FileNode {
                size: d.size.unwrap_or(0).max(0) as u64,
                mtime: d.mtime,
                modifier: d.modifier.clone().unwrap_or_default(),
                content: FileContent::Remote { id: d.id.clone() },
            })
        }
    }

    /// Object ID when the node equals a remote object.
    pub fn clean_id(&self) -> Option<&str> {
        match self {
            Node::File(f) => f.remote_id(),
            Node::Dir(d) => d.clean_id(),
        }
    }

    pub fn mtime(&self) -> i64 {
        match self {
            Node::File(f) => f.mtime,
            Node::Dir(d) => d.mtime,
        }
    }
}

impl DirNode {
    pub fn unloaded(id: &str, mtime: i64) -> DirNode {
        DirNode { node_id: next_node_id(), mtime, state: DirState::Unloaded { id: id.to_string() } }
    }

    pub fn new_empty(mtime: i64) -> DirNode {
        DirNode {
            node_id: next_node_id(),
            mtime,
            state: DirState::Loaded {
                children: BTreeMap::new(),
                clean_id: None,
                orig_id: EMPTY_SHA1.to_string(),
                version: 1,
            },
        }
    }

    pub fn clean_id(&self) -> Option<&str> {
        match &self.state {
            DirState::Unloaded { id } => Some(id),
            DirState::Loaded { clean_id, .. } => clean_id.as_deref(),
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.clean_id().is_none()
    }

    fn load_from(&mut self, dir: &SeafDir, id: &str) {
        let children = dir.entries.iter().map(|d| (d.name.clone(), Node::from_dirent(d))).collect();
        self.state = DirState::Loaded {
            children,
            clean_id: Some(id.to_string()),
            orig_id: id.to_string(),
            version: 0,
        };
    }

    pub fn children(&self) -> Option<&BTreeMap<String, Node>> {
        match &self.state {
            DirState::Loaded { children, .. } => Some(children),
            DirState::Unloaded { .. } => None,
        }
    }
}

/// Result of a tree walk that met a directory whose object is not cached.
#[derive(Debug)]
pub struct NeedDir(pub String);

/// Source of directory objects: returns `None` when the object is not in
/// the local cache. The caller fetches it and retries.
pub trait DirSource {
    fn cached_dir(&self, id: &str) -> Option<SeafDir>;
}

pub type WalkResult<T> = std::result::Result<Result<T>, NeedDir>;

/// Splits "/a/b" into ["a", "b"]. The root is "" or "/".
pub fn split_path(path: &str) -> Vec<&str> {
    path.split('/').filter(|c| !c.is_empty()).collect()
}

pub fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() || parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

pub fn parent_and_name(path: &str) -> (String, String) {
    let comps = split_path(path);
    match comps.split_last() {
        None => ("/".to_string(), String::new()),
        Some((last, rest)) => (format!("/{}", rest.join("/")), last.to_string()),
    }
}

fn ensure_loaded(dir: &mut DirNode, src: &dyn DirSource) -> std::result::Result<(), NeedDir> {
    if let DirState::Unloaded { id } = &dir.state {
        let id = id.clone();
        if id == EMPTY_SHA1 {
            dir.load_from(&SeafDir::default(), &id);
        } else {
            match src.cached_dir(&id) {
                Some(d) => dir.load_from(&d, &id),
                None => return Err(NeedDir(id)),
            }
        }
    }
    Ok(())
}

fn mark_changed(dir: &mut DirNode) {
    if let DirState::Loaded { clean_id, version, .. } = &mut dir.state {
        *clean_id = None;
        *version += 1;
    }
}

/// The working tree of one library.
#[derive(Debug)]
pub struct Tree {
    pub root: DirNode,
}

impl Tree {
    pub fn new(root_id: &str) -> Tree {
        Tree { root: DirNode::unloaded(root_id, 0) }
    }

    pub fn is_dirty(&self) -> bool {
        self.root.is_dirty()
    }

    /// Finds a node, loading directories from the cache on the way.
    pub fn get(&mut self, path: &str, src: &dyn DirSource) -> WalkResult<Option<&Node>> {
        let comps = split_path(path);
        let mut dir = &mut self.root;
        for (i, c) in comps.iter().enumerate() {
            ensure_loaded(dir, src)?;
            let DirState::Loaded { children, .. } = &mut dir.state else { unreachable!() };
            let Some(node) = children.get_mut(*c) else { return Ok(Ok(None)) };
            if i + 1 == comps.len() {
                return Ok(Ok(Some(&*node)));
            }
            match node {
                Node::Dir(d) => dir = d,
                Node::File(_) => return Ok(Err(Error::NotDir)),
            }
        }
        // The root is not a `Node`; callers use `dir()` for it.
        ensure_loaded(dir, src)?;
        Ok(Err(Error::Invalid("root has no node".into())))
    }

    /// Returns the loaded directory at `path`.
    pub fn dir(&mut self, path: &str, src: &dyn DirSource) -> WalkResult<&DirNode> {
        let comps = split_path(path);
        let mut dir = &mut self.root;
        for c in comps {
            ensure_loaded(dir, src)?;
            let DirState::Loaded { children, .. } = &mut dir.state else { unreachable!() };
            match children.get_mut(c) {
                Some(Node::Dir(d)) => dir = d,
                Some(Node::File(_)) => return Ok(Err(Error::NotDir)),
                None => return Ok(Err(Error::NotFound)),
            }
        }
        ensure_loaded(dir, src)?;
        Ok(Ok(&*dir))
    }

    /// Applies `f` to the children of the directory at `path`. If `f`
    /// returns `Ok(true)` the directory and its ancestors become dirty.
    pub fn modify_dir<T>(
        &mut self,
        path: &str,
        src: &dyn DirSource,
        mtime: i64,
        f: impl FnOnce(&mut BTreeMap<String, Node>) -> Result<(T, bool)>,
    ) -> WalkResult<T> {
        let comps = split_path(path);
        // First pass: make sure every directory on the path is loaded.
        {
            let mut dir = &mut self.root;
            for c in &comps {
                ensure_loaded(dir, src)?;
                let DirState::Loaded { children, .. } = &mut dir.state else { unreachable!() };
                match children.get_mut(*c) {
                    Some(Node::Dir(d)) => dir = d,
                    Some(Node::File(_)) => return Ok(Err(Error::NotDir)),
                    None => return Ok(Err(Error::NotFound)),
                }
            }
            ensure_loaded(dir, src)?;
        }
        // Second pass: apply and mark dirty bottom-up.
        fn apply<T>(
            dir: &mut DirNode,
            comps: &[&str],
            mtime: i64,
            f: impl FnOnce(&mut BTreeMap<String, Node>) -> Result<(T, bool)>,
        ) -> Result<(T, bool)> {
            let DirState::Loaded { children, .. } = &mut dir.state else { unreachable!() };
            let (out, changed) = match comps.split_first() {
                None => f(children)?,
                Some((c, rest)) => match children.get_mut(*c) {
                    Some(Node::Dir(d)) => apply(d, rest, mtime, f)?,
                    _ => unreachable!("checked in first pass"),
                },
            };
            if changed {
                if comps.is_empty() {
                    dir.mtime = mtime;
                }
                mark_changed(dir);
            }
            Ok((out, changed))
        }
        Ok(apply(&mut self.root, &comps, mtime, f).map(|(t, _)| t))
    }

    /// Loads every directory on `path` and its ancestors and returns the
    /// set of remote dir IDs that are missing from the cache, if any.
    pub fn need(&mut self, path: &str, src: &dyn DirSource) -> Option<String> {
        match self.dir(path, src) {
            Err(NeedDir(id)) => Some(id),
            Ok(_) => None,
        }
    }

    // -----------------------------------------------------------------
    // commit support
    // -----------------------------------------------------------------

    /// Takes a snapshot of the tree for upload.
    pub fn snapshot(&self) -> SnapDir {
        snap_dir(&self.root, "")
    }

    /// After a successful commit: marks nodes that did not change since the
    /// snapshot as clean, with their new object IDs.
    pub fn mark_committed(&mut self, done: &CommitResult) {
        mark_dir(&mut self.root, done);
    }

    /// Merges the remote tree `new_root` into the working tree. Local
    /// changes win; remote changes are taken where the local entry is
    /// unchanged. Returns the paths of directories whose entries changed.
    pub fn rebase(&mut self, new_root: &str, src: &dyn DirSource) -> std::result::Result<Vec<String>, NeedDir> {
        // Fetch phase: every directory object the merge reads must be cached.
        let mut missing = Vec::new();
        collect_rebase_needs(&self.root, new_root, src, &mut missing);
        if let Some(id) = missing.into_iter().next() {
            return Err(NeedDir(id));
        }
        let mut changed = Vec::new();
        rebase_dir(&mut self.root, new_root, src, "/", &mut changed);
        Ok(changed)
    }
}

// ---------------------------------------------------------------------------
// snapshot / mark
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum SnapNode {
    /// Unchanged subtree or file: only its dirent is needed.
    Clean(Dirent),
    /// A local file version to upload.
    File { name: String, mtime: i64, modifier: String, staged: Arc<Staged> },
    Dir(SnapDir),
}

#[derive(Debug)]
pub struct SnapDir {
    pub name: String,
    pub node_id: u64,
    pub version: u64,
    pub mtime: i64,
    pub children: Vec<SnapNode>,
}

fn snap_node(name: &str, n: &Node) -> SnapNode {
    match n {
        Node::File(f) => match &f.content {
            FileContent::Remote { id } => SnapNode::Clean(Dirent::new_file(name, id, f.mtime, &f.modifier, f.size as i64)),
            FileContent::Local { staged } => SnapNode::File {
                name: name.to_string(),
                mtime: f.mtime,
                modifier: f.modifier.clone(),
                staged: staged.clone(),
            },
        },
        Node::Dir(d) => match d.clean_id() {
            Some(id) => SnapNode::Clean(Dirent::new_dir(name, id, d.mtime)),
            None => SnapNode::Dir(snap_dir(d, name)),
        },
    }
}

fn snap_dir(d: &DirNode, name: &str) -> SnapDir {
    let (children, version) = match &d.state {
        DirState::Loaded { children, version, .. } => {
            (children.iter().map(|(n, c)| snap_node(n, c)).collect(), *version)
        }
        DirState::Unloaded { .. } => (Vec::new(), 0),
    };
    SnapDir { name: name.to_string(), node_id: d.node_id, version, mtime: d.mtime, children }
}

/// IDs computed while uploading a snapshot.
#[derive(Debug, Default)]
pub struct CommitResult {
    /// node_id -> (version at snapshot, new dir id)
    pub dirs: HashMap<u64, (u64, String)>,
    /// staged file pointer -> new file id
    pub files: Vec<(Arc<Staged>, String)>,
}

fn mark_dir(d: &mut DirNode, done: &CommitResult) -> bool {
    let entry = done.dirs.get(&d.node_id).cloned();
    let DirState::Loaded { children, clean_id, orig_id, version } = &mut d.state else {
        return true;
    };
    if clean_id.is_some() {
        return true;
    }
    let mut all_clean = true;
    for child in children.values_mut() {
        let clean = match child {
            Node::Dir(cd) => mark_dir(cd, done),
            Node::File(f) => {
                if let FileContent::Local { staged } = &f.content {
                    if let Some((_, id)) = done.files.iter().find(|(s, _)| Arc::ptr_eq(s, staged)) {
                        f.content = FileContent::Remote { id: id.clone() };
                    }
                }
                f.remote_id().is_some()
            }
        };
        all_clean &= clean;
    }
    match entry {
        Some((snap_version, new_id)) => {
            *orig_id = new_id.clone();
            if snap_version == *version && all_clean {
                *clean_id = Some(new_id);
                true
            } else {
                false
            }
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// rebase
// ---------------------------------------------------------------------------

fn dir_of(src: &dyn DirSource, id: &str) -> Option<SeafDir> {
    if id == EMPTY_SHA1 {
        Some(SeafDir::default())
    } else {
        src.cached_dir(id)
    }
}

fn collect_rebase_needs(d: &DirNode, new_id: &str, src: &dyn DirSource, missing: &mut Vec<String>) {
    let DirState::Loaded { children, clean_id, orig_id, .. } = &d.state else { return };
    if clean_id.is_some() {
        return;
    }
    let (Some(orig), Some(remote)) = (dir_of(src, orig_id), dir_of(src, new_id)) else {
        if dir_of(src, orig_id).is_none() {
            missing.push(orig_id.clone());
        }
        if dir_of(src, new_id).is_none() {
            missing.push(new_id.to_string());
        }
        return;
    };
    let _ = orig;
    for (name, child) in children {
        if let (Node::Dir(cd), Some(rd)) = (child, remote.get(name)) {
            if cd.is_dirty() && rd.is_dir() {
                collect_rebase_needs(cd, &rd.id, src, missing);
            }
        }
    }
}

fn same_entry(local: &Node, d: &Dirent) -> bool {
    local.is_dir() == d.is_dir() && local.clean_id() == Some(d.id.as_str())
}

fn rebase_dir(d: &mut DirNode, new_id: &str, src: &dyn DirSource, path: &str, changed: &mut Vec<String>) {
    let clean = d.clean_id().map(|s| s.to_string());
    if let Some(old) = clean {
        if old != new_id {
            d.state = DirState::Unloaded { id: new_id.to_string() };
            changed.push(path.to_string());
        }
        return;
    }
    let DirState::Loaded { children, orig_id, .. } = &mut d.state else { unreachable!() };
    let orig = dir_of(src, orig_id).expect("fetched in collect phase");
    let remote = dir_of(src, new_id).expect("fetched in collect phase");
    let names: BTreeSet<String> = children
        .keys()
        .cloned()
        .chain(orig.entries.iter().map(|e| e.name.clone()))
        .chain(remote.entries.iter().map(|e| e.name.clone()))
        .collect();
    let mut touched = false;
    for name in names {
        let o = orig.get(&name);
        let r = remote.get(&name);
        match children.get_mut(&name) {
            Some(local) => {
                let unchanged = o.map(|o| same_entry(local, o)).unwrap_or(false);
                if unchanged {
                    match r {
                        Some(r) if same_entry(local, r) => {}
                        Some(r) => {
                            *local = Node::from_dirent(r);
                            touched = true;
                        }
                        None => {
                            children.remove(&name);
                            touched = true;
                        }
                    }
                } else if let (Node::Dir(ld), Some(r)) = (&mut *local, r) {
                    if r.is_dir() && ld.is_dirty() {
                        rebase_dir(ld, &r.id, src, &join_path(path, &name), changed);
                    }
                }
            }
            None => {
                if o.is_none() {
                    if let Some(r) = r {
                        children.insert(name.clone(), Node::from_dirent(r));
                        touched = true;
                    }
                }
            }
        }
    }
    *orig_id = new_id.to_string();
    if touched {
        changed.push(path.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::sha1_hex;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Mem(RefCell<HashMap<String, SeafDir>>);
    impl DirSource for Mem {
        fn cached_dir(&self, id: &str) -> Option<SeafDir> {
            self.0.borrow().get(id).cloned()
        }
    }
    impl Mem {
        fn put(&self, d: SeafDir) -> String {
            let (id, _) = d.encode();
            self.0.borrow_mut().insert(id.clone(), d);
            id
        }
    }

    fn fid(s: &str) -> String {
        sha1_hex(s.as_bytes())
    }

    fn file(name: &str, content: &str) -> Dirent {
        Dirent::new_file(name, &fid(content), 1, "u", content.len() as i64)
    }

    fn names(t: &mut Tree, src: &Mem, path: &str) -> Vec<String> {
        t.dir(path, src).unwrap().unwrap().children().unwrap().keys().cloned().collect()
    }

    fn file_id(t: &mut Tree, src: &Mem, path: &str) -> Option<String> {
        match t.get(path, src).unwrap().unwrap() {
            Some(Node::File(f)) => f.remote_id().map(|s| s.to_string()),
            _ => None,
        }
    }

    #[test]
    fn walk_reports_missing_dir() {
        let src = Mem::default();
        let mut t = Tree::new(&fid("root"));
        assert!(t.dir("/", &src).is_err());
    }

    #[test]
    fn rebase_takes_remote_changes_and_keeps_local_ones() {
        let src = Mem::default();
        let sub = src.put(SeafDir::new(vec![file("s.txt", "s1")]));
        let base = src.put(SeafDir::new(vec![
            file("a.txt", "a1"),
            file("b.txt", "b1"),
            file("c.txt", "c1"),
            Dirent::new_dir("sub", &sub, 1),
        ]));
        let mut t = Tree::new(&base);
        // local: modify a (as a remote id change), delete b, add d
        t.modify_dir("/", &src, 5, |ch| {
            ch.insert("a.txt".into(), Node::from_dirent(&file("a.txt", "a-local")));
            ch.remove("b.txt");
            ch.insert("d.txt".into(), Node::from_dirent(&file("d.txt", "d-local")));
            Ok(((), true))
        })
        .unwrap()
        .unwrap();
        // remote: modify a and c, add e, sub changed
        let sub2 = src.put(SeafDir::new(vec![file("s.txt", "s2")]));
        let remote = src.put(SeafDir::new(vec![
            file("a.txt", "a-remote"),
            file("b.txt", "b1"),
            file("c.txt", "c2"),
            file("e.txt", "e1"),
            Dirent::new_dir("sub", &sub2, 2),
        ]));
        let changed = t.rebase(&remote, &src).unwrap();
        assert_eq!(changed, vec!["/".to_string()]);
        assert_eq!(names(&mut t, &src, "/"), vec!["a.txt", "c.txt", "d.txt", "e.txt", "sub"]);
        assert_eq!(file_id(&mut t, &src, "/a.txt"), Some(fid("a-local")));
        assert_eq!(file_id(&mut t, &src, "/c.txt"), Some(fid("c2")));
        assert_eq!(file_id(&mut t, &src, "/sub/s.txt"), Some(fid("s2")));
        assert!(t.is_dirty());
    }

    #[test]
    fn clean_tree_rebases_to_new_root() {
        let src = Mem::default();
        let a = src.put(SeafDir::new(vec![file("x", "1")]));
        let b = src.put(SeafDir::new(vec![file("y", "2")]));
        let mut t = Tree::new(&a);
        assert_eq!(names(&mut t, &src, "/"), vec!["x"]);
        t.rebase(&b, &src).unwrap();
        assert_eq!(names(&mut t, &src, "/"), vec!["y"]);
        assert!(!t.is_dirty());
    }

    #[test]
    fn mark_committed_keeps_later_changes_dirty() {
        let src = Mem::default();
        let base = src.put(SeafDir::new(vec![Dirent::new_dir("d", EMPTY_SHA1, 0)]));
        let mut t = Tree::new(&base);
        t.modify_dir("/d", &src, 1, |ch| {
            ch.insert("f".into(), Node::from_dirent(&file("f", "1")));
            Ok(((), true))
        })
        .unwrap()
        .unwrap();
        let snap = t.snapshot();
        // a change after the snapshot
        t.modify_dir("/", &src, 2, |ch| {
            ch.insert("g".into(), Node::from_dirent(&file("g", "2")));
            Ok(((), true))
        })
        .unwrap()
        .unwrap();
        let mut done = CommitResult::default();
        let d_snap = match &snap.children[0] {
            SnapNode::Dir(d) => d,
            other => panic!("{other:?}"),
        };
        done.dirs.insert(d_snap.node_id, (d_snap.version, fid("d-new")));
        done.dirs.insert(snap.node_id, (snap.version, fid("root-new")));
        t.mark_committed(&done);
        let d = t.dir("/d", &src).unwrap().unwrap();
        assert_eq!(d.clean_id(), Some(fid("d-new").as_str()));
        assert!(t.is_dirty(), "root changed after the snapshot");
    }
}
