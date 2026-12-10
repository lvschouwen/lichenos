#!/usr/bin/env python3
"""Independent known answers for rng/src/rng/tests.rs (#773): SHA-256 from hashlib and ChaCha20 written from RFC 8439 here, none
of the Rust code. Run: python3 -I rng/kat.py. The first line must be the published zero-key keystream."""
import hashlib, struct


def rotl(x, n):
    return ((x << n) & 0xFFFFFFFF) | (x >> (32 - n))


def block(key, ctr):
    st = [0x61707865, 0x3320646E, 0x79622D32, 0x6B206574, *struct.unpack("<8I", key), ctr & 0xFFFFFFFF, ctr >> 32, 0, 0]
    w = st[:]

    def qr(a, b, c, d):
        w[a] = (w[a] + w[b]) & 0xFFFFFFFF; w[d] = rotl(w[d] ^ w[a], 16)
        w[c] = (w[c] + w[d]) & 0xFFFFFFFF; w[b] = rotl(w[b] ^ w[c], 12)
        w[a] = (w[a] + w[b]) & 0xFFFFFFFF; w[d] = rotl(w[d] ^ w[a], 8)
        w[c] = (w[c] + w[d]) & 0xFFFFFFFF; w[b] = rotl(w[b] ^ w[c], 7)

    for _ in range(10):
        qr(0, 4, 8, 12); qr(1, 5, 9, 13); qr(2, 6, 10, 14); qr(3, 7, 11, 15)
        qr(0, 5, 10, 15); qr(1, 6, 11, 12); qr(2, 7, 8, 13); qr(3, 4, 9, 14)
    return struct.pack("<16I", *[(w[i] + st[i]) & 0xFFFFFFFF for i in range(16)])


def stream(key, n):
    out, ctr = b"", 0
    while len(out) < n:
        out += block(key, ctr)
        ctr += 1
    return out[:n]


x = 1
mixes = 0


def seed_digest(codes=1024, mix=16):
    """One seed's conditioner input (lichen-rng SEED_WORDS counted samples, then MIX_WORDS uncounted words): the test
    source's LCG codes, then its mix words 0xA5A50000 | n (n counts from 1 over the source's life)."""
    global x, mixes
    h = hashlib.sha256()
    for _ in range(codes):
        x = (x * 1664525 + 1013904223) & 0xFFFFFFFF
        h.update(struct.pack("<I", x))
    for _ in range(mix):
        mixes += 1
        h.update(struct.pack("<I", 0xA5A50000 | mixes))
    return h.digest()


DOMAIN = b"lichen-rng v2 seed"
print(stream(bytes(32), 32).hex())
seed_digest(1024, 0)  # the start-up test draws 1024 samples and discards them (STARTUP_WORDS); it reads no mix words
key = hashlib.sha256(DOMAIN + b"\x00" + seed_digest()).digest()
s = stream(key, 80)
print("48 bytes:", s[:48].hex())
s2 = stream(s[48:80], 48)  # the erased key
print("16 bytes:", s2[:16].hex())
old = stream(s2[16:48], 32)  # a reseed consumes 32 bytes of the (erased-key) generator
key2 = hashlib.sha256(DOMAIN + b"\x01" + old + seed_digest()).digest()
print("8 bytes after reseed:", stream(key2, 8).hex())
