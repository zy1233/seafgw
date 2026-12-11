//! seafgw-core: read/write access to Seafile libraries over the HTTP sync
//! protocol, exposed as a POSIX-style file system with stable inodes.
//!
//! Layers, bottom up:
//! * [`objects`], [`chunker`]: Seafile object formats and CDC.
//! * [`transport`]: sync protocol (`/seafhttp`) and Web API clients.
//! * [`store`]: on-disk object and block cache.
//! * [`inode`]: stable inode table in SQLite.
//! * [`library`]: one library: head tracking, overlay of pending changes,
//!   commit queue.
//! * [`fs`]: the file system API used by protocol adapters.

pub mod chunker;
pub mod error;
pub mod fs;
pub mod inode;
pub mod library;
pub mod objects;
pub mod store;
pub mod transport;
pub mod tree;

pub use error::{Error, Result};
