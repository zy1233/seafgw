//! Content-defined chunking (CDC), compatible with seafile-server
//! `common/cdc/cdc.c` and `common/cdc/rabin-checksum.c`.
//!
//! The parameters are the ones the desktop client uses: 1 MiB average,
//! 256 KiB minimum, 4 MiB maximum, 48-byte window, break value 0x0013. Using
//! the same parameters gives the same block boundaries, so the server can
//! de-duplicate blocks that other clients already uploaded.
//!
//! A block ID is the SHA-1 of the block content (non-encrypted libraries).

use std::io::Read;
use std::sync::OnceLock;

use sha1::{Digest, Sha1};

pub const BLOCK_SZ: usize = 1024 * 1024;
pub const BLOCK_MIN_SZ: usize = 256 * 1024;
pub const BLOCK_MAX_SZ: usize = 4 * 1024 * 1024;
pub const BLOCK_WIN_SZ: usize = 48;
const BREAK_VALUE: u32 = 0x0013;
const READ_SIZE: usize = 4 * 1024;

const POLY: u64 = 0xbfe6_b8a5_bf37_8d83;

struct Tables {
    t: [u64; 256],
    u: [u64; 256],
    shift: u32,
}

fn fls64(v: u64) -> u32 {
    // Position of the highest set bit, 1-based; 0 for v == 0.
    64 - v.leading_zeros()
}

fn polymod(mut nh: u64, mut nl: u64, d: u64) -> u64 {
    let k = fls64(d) as i32 - 1;
    let d = d << (63 - k);
    if nh != 0 {
        if nh & (1u64 << 63) != 0 {
            nh ^= d;
        }
        let mut i: i32 = 62;
        while i >= 0 {
            if nh & (1u64 << i) != 0 {
                nh ^= d >> (63 - i);
                nl ^= d.wrapping_shl((i + 1) as u32);
            }
            i -= 1;
        }
    }
    let mut i: i32 = 63;
    while i >= k {
        if nl & (1u64 << i) != 0 {
            nl ^= d >> (63 - i);
        }
        i -= 1;
    }
    nl
}

fn polymult(x: u64, y: u64) -> (u64, u64) {
    let mut ph = 0u64;
    let mut pl = 0u64;
    if x & 1 != 0 {
        pl = y;
    }
    for i in 1..64u32 {
        if x & (1u64 << i) != 0 {
            ph ^= y >> (64 - i);
            pl ^= y << i;
        }
    }
    (ph, pl)
}

fn polymmult(x: u64, y: u64, d: u64) -> u64 {
    let (h, l) = polymult(x, y);
    polymod(h, l, d)
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let xshift = fls64(POLY) - 1;
        let shift = xshift - 8;
        let t1 = polymod(0, 1u64 << xshift, POLY);
        let mut t = [0u64; 256];
        for (j, slot) in t.iter_mut().enumerate() {
            *slot = polymmult(j as u64, t1, POLY) | ((j as u64) << xshift);
        }
        let mut tables = Tables { t, u: [0u64; 256], shift };
        let mut sizeshift: u64 = 1;
        for _ in 1..BLOCK_WIN_SZ {
            sizeshift = append8(&tables, sizeshift, 0);
        }
        for i in 0..256usize {
            tables.u[i] = polymmult(i as u64, sizeshift, POLY);
        }
        tables
    })
}

#[inline]
fn append8(t: &Tables, p: u64, m: u8) -> u64 {
    ((p << 8) | m as u64) ^ t.t[(p >> t.shift) as usize]
}

/// `rabin_rolling_checksum()`: the result is truncated to 32 bits like the
/// C `unsigned int` return value.
#[inline]
fn rolling(t: &Tables, csum: u32, c1: u8, c2: u8) -> u32 {
    append8(t, csum as u64 ^ t.u[c1 as usize], c2) as u32
}

fn checksum(t: &Tables, buf: &[u8]) -> u32 {
    let mut sum = 0u32;
    for &b in buf {
        sum = rolling(t, sum, 0, b);
    }
    sum
}

/// One chunk of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub offset: u64,
    pub len: usize,
    /// SHA-1 of the chunk content, hex.
    pub id: String,
}

/// Splits a stream into chunks. `sink` receives each chunk's metadata and
/// data (for example, to store or upload it). Returns all chunks in order.
///
/// The control flow reproduces `file_chunk_cdc()` exactly, including how it
/// refills its 4 MiB buffer, because the refill pattern decides where the
/// scan restarts.
pub fn chunk_stream<R: Read>(
    mut src: R,
    mut sink: impl FnMut(&Chunk, &[u8]) -> std::io::Result<()>,
) -> std::io::Result<Vec<Chunk>> {
    let t = tables();
    let block_mask: u32 = (BLOCK_SZ as u32) - 1;
    let mut buf = vec![0u8; BLOCK_MAX_SZ];
    let mut tail: usize = 0;
    let mut cur: usize = 0;
    let mut offset: u64 = 0;
    let mut fingerprint: u32 = 0;
    let mut chunks = Vec::new();

    let mut emit = |buf: &mut Vec<u8>, tail: &mut usize, len: usize, offset: &mut u64| -> std::io::Result<()> {
        let id = hex::encode(Sha1::digest(&buf[..len]));
        let c = Chunk { offset: *offset, len, id };
        sink(&c, &buf[..len])?;
        chunks.push(c);
        *offset += len as u64;
        buf.copy_within(len..*tail, 0);
        *tail -= len;
        Ok(())
    };

    loop {
        let rsize = if tail < BLOCK_MIN_SZ {
            BLOCK_MIN_SZ - tail + READ_SIZE
        } else {
            std::cmp::min(BLOCK_MAX_SZ - tail, READ_SIZE)
        };
        let n = read_full(&mut src, &mut buf[tail..tail + rsize])?;
        tail += n;

        if tail < BLOCK_MIN_SZ || cur >= tail {
            if tail > 0 {
                let len = tail;
                emit(&mut buf, &mut tail, len, &mut offset)?;
            }
            break;
        }

        if cur < BLOCK_MIN_SZ - 1 {
            cur = BLOCK_MIN_SZ - 1;
        }

        while cur < tail {
            fingerprint = if cur == BLOCK_MIN_SZ - 1 {
                checksum(t, &buf[cur + 1 - BLOCK_WIN_SZ..=cur])
            } else {
                rolling(t, fingerprint, buf[cur - BLOCK_WIN_SZ], buf[cur])
            };
            if (fingerprint & block_mask) == (BREAK_VALUE & block_mask) || cur + 1 >= BLOCK_MAX_SZ {
                let len = cur + 1;
                emit(&mut buf, &mut tail, len, &mut offset)?;
                cur = 0;
                break;
            } else {
                cur += 1;
            }
        }
    }
    Ok(chunks)
}

/// `readn()`: reads until `buf` is full or EOF.
fn read_full<R: Read>(src: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        match src.read(&mut buf[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

/// Chunks a byte slice; convenience for tests and small files.
pub fn chunk_bytes(data: &[u8]) -> Vec<Chunk> {
    chunk_stream(data, |_, _| Ok(())).expect("reading a slice does not fail")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        // xorshift64*, deterministic test data
        let mut x = seed;
        (0..len)
            .map(|_| {
                x ^= x >> 12;
                x ^= x << 25;
                x ^= x >> 27;
                (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8
            })
            .collect()
    }

    #[test]
    fn small_file_is_one_block() {
        let data = b"hello seafile";
        let c = chunk_bytes(data);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].len, data.len());
        assert_eq!(c[0].id, crate::objects::sha1_hex(data));
    }

    #[test]
    fn empty_file_has_no_blocks() {
        assert!(chunk_bytes(b"").is_empty());
    }

    #[test]
    fn chunks_cover_input_and_respect_bounds() {
        let data = pseudo_random(9 * 1024 * 1024 + 123, 7);
        let c = chunk_bytes(&data);
        let total: usize = c.iter().map(|c| c.len).sum();
        assert_eq!(total, data.len());
        for (i, ch) in c.iter().enumerate() {
            assert!(ch.len <= BLOCK_MAX_SZ);
            if i + 1 < c.len() {
                assert!(ch.len >= BLOCK_MIN_SZ);
            }
        }
    }

    #[test]
    fn zero_data_splits_at_max_size() {
        let data = vec![0u8; 9 * 1024 * 1024];
        let c = chunk_bytes(&data);
        assert_eq!(c[0].len, BLOCK_MAX_SZ);
    }

    #[test]
    fn insert_only_changes_nearby_blocks() {
        let data = pseudo_random(8 * 1024 * 1024, 11);
        let mut edited = data.clone();
        edited.splice(5 * 1024 * 1024..5 * 1024 * 1024, b"inserted".iter().copied());
        let a: Vec<_> = chunk_bytes(&data).into_iter().map(|c| c.id).collect();
        let b: Vec<_> = chunk_bytes(&edited).into_iter().map(|c| c.id).collect();
        let shared = a.iter().filter(|id| b.contains(id)).count();
        assert!(shared + 2 >= a.len(), "shared {shared} of {}", a.len());
    }
}
