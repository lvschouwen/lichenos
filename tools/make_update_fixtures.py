#!/usr/bin/env python3
"""The bad-bundle fixtures of the update scenarios (#861 U6): one good signed manifest and the damaged ones the badge must
refuse before any erase, for `lichen-bench scenario update-refused --manifest <file>`.

  make_update_fixtures.py --seed-file F --version V --link-major L --p4 slot.bin --c6 c6-kernel.bin --stage stage.bin --out-dir D

Writes into D: good.bin, bad-signature.bin (one signature bit flipped), bad-manifest.bin (one manifest bit flipped),
wrong-key.bin (a throwaway key's signature under the dev key id), truncated.bin, old-version.bin (version 0, below any
installed one), wrong-version.bin (signed as a version the image does not carry), hash-mismatch.bin (signed over a copy of the slot image with one byte changed: the signature holds, the
bytes uploaded do not match). The seed file (the dev seed, outside the repository) is read, never printed.
"""
import argparse
import hashlib
import os
import struct
import sys

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

import sign_update


def manifest(key_id, link, version, min_version, p4, c6, stage):
    img = lambda d: struct.pack("<I", len(d)) + hashlib.sha256(d).digest()  # noqa: E731
    return (b"LSUM" + bytes([1, key_id]) + struct.pack("<HII", link, version, min_version)
            + img(p4) + img(c6) + img(stage))


def signed(seed, m):
    return m + Ed25519PrivateKey.from_private_bytes(seed).sign(sign_update.DOMAIN + m)


def flip(b, i):
    return b[:i] + bytes([b[i] ^ 1]) + b[i + 1:]


def build(seed, key_id, version, link, p4, c6, stage):
    """{file name: bytes} of the good manifest and every damaged one."""
    m = manifest(key_id, link, version, 0, p4, c6, stage)
    good = signed(seed, m)
    other = hashlib.sha256(b"a throwaway key, not the dev key" + seed).digest()
    flipped_p4 = flip(p4, len(p4) // 2)
    return {
        "good.bin": good,
        "bad-signature.bin": flip(good, len(m) + 7),
        "bad-manifest.bin": flip(good, 40),
        "wrong-key.bin": signed(other, m),
        "truncated.bin": good[: len(m) - 9],
        "old-version.bin": signed(seed, manifest(key_id, link, 0, 0, p4, c6, stage)),
        # signed as another version than the image carries (#886): the badge must refuse it after the write
        "wrong-version.bin": signed(seed, manifest(key_id, link, version + 1, 0, p4, c6, stage)),
        "hash-mismatch.bin": signed(seed, manifest(key_id, link, version, 0, flipped_p4, c6, stage)),
    }


def main():
    a = argparse.ArgumentParser()
    a.add_argument("--seed-file", required=True)
    a.add_argument("--key-id", type=int, default=1)
    a.add_argument("--version", type=int, help="default: the version compiled into the --p4 image")
    a.add_argument("--link-major", type=int, required=True)
    for n in ("p4", "c6", "stage"):
        a.add_argument("--" + n, required=True)
    a.add_argument("--out-dir", required=True)
    o = a.parse_args()
    seed = bytes.fromhex(open(o.seed_file).read().strip())
    read = lambda p: open(p, "rb").read()  # noqa: E731
    p4 = read(o.p4)
    version = o.version if o.version is not None else sign_update.find_version(p4)
    files = build(seed, o.key_id, version, o.link_major, p4, read(o.c6), read(o.stage))
    os.makedirs(o.out_dir, exist_ok=True)
    for name, data in files.items():
        with open(os.path.join(o.out_dir, name), "wb") as f:
            f.write(data)
    print(f"{len(files)} fixtures in {o.out_dir}")


if __name__ == "__main__":
    sys.exit(main())
