#!/usr/bin/env python3
"""Build and sign an update manifest (#866, docs/update-trust.md).

  sign_update.py --seed-file F --key-id N --version V [--min-version M] --link-major L \
      --p4 slot.bin --c6 c6-kernel.bin --stage c6-stage.bin --out signed.bin [--hex]

The seed file holds the 32-byte Ed25519 private seed as hex; it stays outside the repository. Output: the 124-byte
manifest followed by the 64-byte signature, or with --hex the `p4up put <hex>` lines (40 bytes each), then `p4up verify`.
"""
import argparse
import hashlib
import struct
import sys

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey


# sigdomain::Domain::Firmware.tag(): a firmware signature is never an app-package signature
DOMAIN = b"lichen/fw-update/v1\0"


def image(path):
    d = open(path, "rb").read()
    return struct.pack("<I", len(d)) + hashlib.sha256(d).digest()


def main():
    a = argparse.ArgumentParser()
    a.add_argument("--seed-file", required=True)
    a.add_argument("--key-id", type=int, required=True)
    a.add_argument("--version", type=int, required=True)
    a.add_argument("--min-version", type=int, default=0)
    a.add_argument("--link-major", type=int, required=True)
    a.add_argument("--p4", required=True)
    a.add_argument("--c6", required=True)
    a.add_argument("--stage", required=True)
    a.add_argument("--out", required=True)
    a.add_argument("--hex", action="store_true")
    o = a.parse_args()
    m = b"LSUM" + bytes([1, o.key_id]) + struct.pack("<HII", o.link_major, o.version, o.min_version)
    m += image(o.p4) + image(o.c6) + image(o.stage)
    assert len(m) == 124
    key = Ed25519PrivateKey.from_private_bytes(bytes.fromhex(open(o.seed_file).read().strip()))
    blob = m + key.sign(DOMAIN + m)
    if o.hex:
        with open(o.out, "w") as f:
            for i in range(0, len(blob), 40):
                f.write("p4up put " + blob[i : i + 40].hex() + "\n")
            f.write("p4up verify\n")
    else:
        open(o.out, "wb").write(blob)


if __name__ == "__main__":
    sys.exit(main())
