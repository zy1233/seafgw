#!/usr/bin/env python3
"""Deterministic CDC test inputs. Large inputs are not committed; they are
generated again by the Rust test from the same seed (see seed_bytes)."""
import struct, sys, os

def seed_bytes(n, seed):
    # xorshift64*, the same generator as tests/golden.rs
    x = seed
    out = bytearray(n)
    m = (1 << 64) - 1
    for i in range(n):
        x ^= x >> 12
        x ^= (x << 25) & m
        x ^= x >> 27
        out[i] = ((x * 0x2545F4914F6CDD1D) & m) >> 56
    return bytes(out)

d = sys.argv[1]
cases = {
    "small": seed_bytes(1000, 1),
    "min_minus_1": seed_bytes(256 * 1024 - 1, 2),
    "random_3m": seed_bytes(3 * 1024 * 1024 + 17, 3),
    "random_9m": seed_bytes(9 * 1024 * 1024 + 5, 4),
    "zeros_9m": bytes(9 * 1024 * 1024),
    "text_2m": (b"The quick brown fox jumps over the lazy dog. " * 50000)[:2 * 1024 * 1024],
}
for name, data in cases.items():
    with open(os.path.join(d, name + ".bin"), "wb") as f:
        f.write(data)
