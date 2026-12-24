#!/usr/bin/env python3
"""Put a bench network into a finished image (#770).

    wifi_image.py <kernel-sys-dev-net.slot.bin> <file with ssid= and psk= lines> <out.slot.bin>

`./build.sh esp32p4 sys-dev-net-dummy` builds the network image with the gate's dummy network, like any other image: queued, cached,
anywhere. Its network is one block of bytes with a mark in front (kernel/build.rs `wifi_creds`). This fills in another network and
renews the image's checksum and SHA-256; no other byte changes. So a build never sees a real network, and one build serves the bench
network and a wrong password.

The output holds the network in the clear: it is written for its owner alone, and never into a git checkout. Nothing prints a value.
"""
import functools
import hashlib
import operator
import os
import struct
import sys

MARK = b"LICHEN-WIFI-NET:"
SSID_MAX, PSK_MAX = 32, 64
BLOCK = len(MARK) + 2 + SSID_MAX + PSK_MAX


class ImageError(Exception):
    pass


def network(text: str) -> tuple:
    """(ssid, psk) of a network file; the bounds are those of lichen_link::wifi::Creds."""
    def field(key):
        # as build.rs reads it: a line ends at \n or \r\n and nowhere else
        lines = (line.removesuffix("\r") for line in text.split("\n"))
        return next((line[len(key) + 1:].encode() for line in lines if line.startswith(key + "=")), b"")

    ssid, psk = field("ssid"), field("psk")
    hexkey = len(psk) == PSK_MAX and all(c in b"0123456789abcdefABCDEF" for c in psk)
    if not 1 <= len(ssid) <= SSID_MAX or not (not psk or 8 <= len(psk) < PSK_MAX or hexkey):
        raise ImageError("the network file: ssid 1..=32 bytes, psk empty, 8..=63 bytes or 64 hex digits")
    return ssid, psk


def block(ssid: bytes, psk: bytes) -> bytes:
    return MARK + bytes([len(ssid), len(psk)]) + ssid.ljust(SSID_MAX, b"\0") + psk.ljust(PSK_MAX, b"\0")


def segments(d: bytes) -> list:
    """(start, end) of the data of every segment of the ESP image at the front of `d`."""
    if len(d) < 24 or d[0] != 0xE9 or d[1] == 0 or d[23] != 1:
        raise ImageError("not an ESP image with a SHA-256 behind it")
    out, off = [], 24
    for _ in range(d[1]):
        if off + 8 > len(d):
            raise ImageError("a segment header past the end")
        size, = struct.unpack_from("<I", d, off + 4)
        out.append((off + 8, off + 8 + size))
        off += 8 + size
    if off + 48 > len(d):
        raise ImageError("a segment past the end")
    return out


def seal(d: bytes, segs: list) -> tuple:
    """(offset of the checksum byte, checksum, SHA-256): one byte at the end of a 16-byte line, then 32 bytes."""
    at = segs[-1][1] | 15
    check = functools.reduce(operator.xor, (b for s, e in segs for b in d[s:e]), 0xEF)
    return at, check, hashlib.sha256(d[:at] + bytes([check])).digest()


def fill(image: bytes, ssid: bytes, psk: bytes) -> bytes:
    segs = segments(image)
    at, check, sha = seal(image, segs)
    if image[at] != check or image[at + 1:at + 33] != sha:
        raise ImageError("the image's own checksum or SHA-256 is wrong")
    found = image.find(MARK)
    if found < 0 or image.find(MARK, found + 1) >= 0:
        raise ImageError("no network block, or more than one: only the sys-dev-net, sys-dev-bt and wifi-bench images have it")
    if not any(s <= found and found + BLOCK <= e for s, e in segs):
        raise ImageError("the network block is not inside one segment")
    d = bytearray(image)
    d[found:found + BLOCK] = block(ssid, psk)
    at, d[at], sha = seal(d, segs)
    d[at + 1:at + 33] = sha
    return bytes(d)


def in_checkout(path: str) -> bool:
    """Whether `path` lies in a git checkout, this one or another worktree: links are followed first."""
    d = os.path.dirname(os.path.realpath(path))
    while not os.path.lexists(os.path.join(d, ".git")):
        d, below = os.path.dirname(d), d
        if d == below:
            return False
    return True


def main(argv: list) -> int:
    if len(argv) != 4:
        print(__doc__.split("\n\n")[1], file=sys.stderr)
        return 2
    image, net, out = argv[1:]
    try:
        if in_checkout(out):
            raise ImageError("the output never goes into a git checkout")
        with open(image, "rb") as f:
            data = f.read()
        with open(net, encoding="utf-8") as f:
            filled = fill(data, *network(f.read()))
        tmp = f"{out}.new.{os.getpid()}"
        with os.fdopen(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb") as f:
            f.write(filled)
        os.replace(tmp, out)
    except (ImageError, OSError, UnicodeDecodeError) as e:
        print(f"wifi_image: {e if isinstance(e, (ImageError, OSError)) else 'the network file is not UTF-8'}", file=sys.stderr)
        return 1
    print(f"wifi_image: {out} ({len(filled)} bytes, readable for you alone)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
