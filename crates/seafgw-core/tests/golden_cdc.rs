//! Compares the Rust chunker with seafile-server's C chunker.
//! Golden files: tests/protocol-golden/data/*.cdc, made by gen.sh.

use seafgw_core::chunker::chunk_bytes;

fn seed_bytes(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8
        })
        .collect()
}

fn input(name: &str) -> Vec<u8> {
    match name {
        "small" => seed_bytes(1000, 1),
        "min_minus_1" => seed_bytes(256 * 1024 - 1, 2),
        "random_3m" => seed_bytes(3 * 1024 * 1024 + 17, 3),
        "random_9m" => seed_bytes(9 * 1024 * 1024 + 5, 4),
        "zeros_9m" => vec![0u8; 9 * 1024 * 1024],
        "text_2m" => b"The quick brown fox jumps over the lazy dog. "
            .iter()
            .copied()
            .cycle()
            .take(2 * 1024 * 1024)
            .collect(),
        _ => unreachable!(),
    }
}

#[test]
fn chunker_matches_seafile_server_c_implementation() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/protocol-golden/data");
    for name in ["small", "min_minus_1", "random_3m", "random_9m", "zeros_9m", "text_2m"] {
        let golden = std::fs::read_to_string(format!("{dir}/{name}.cdc")).unwrap();
        let got: String = chunk_bytes(&input(name))
            .iter()
            .map(|c| format!("{} {} {}\n", c.offset, c.len, c.id))
            .collect();
        assert_eq!(got, golden, "case {name}");
    }
}
