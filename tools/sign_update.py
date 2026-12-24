#!/usr/bin/env python3
"""Build and sign an update manifest (#866, #886, docs/update-trust.md).

A release, whose key is on a machine without a network (docs/release-key.md), takes two steps here and one there:

  sign_update.py --prepare --key-id N [--version V] [--min-version M] --link-major L \
      --p4 slot.bin --c6 c6-kernel.bin --stage c6-stage.bin --out release.req
  release_key.py sign KEYFILE release.req release.sig                (offline, in between)
  sign_update.py --attach --request release.req --signature release.sig \
      --p4 slot.bin --c6 c6-kernel.bin --stage c6-stage.bin --out signed.bin [--hex]

--prepare writes the 124 manifest bytes and, beside them, the readable summary (release.req.txt). --attach puts manifest
and signature together only when the manifest names these image files and the signature is by the key that badges have in
the slot it names (boot/boot-esp32p4/release-keys.txt). Both refuse what no badge could install: an empty slot N, a key N
that this very release refuses (REFUSED_KEYS), a --p4 image that does not carry the C6 manifest of --c6 and --stage.
--prepare also refuses an image of another version than this tree's IMAGE_VERSION.

A development image is signed in one step, with a seed on this machine:

  sign_update.py --seed-file F --key-id N [--version V] [--min-version M] --link-major L \
      --p4 slot.bin --c6 c6-kernel.bin --stage c6-stage.bin --out signed.bin [--hex]

The version is the one compiled into the --p4 image (its version record); --version only checks it.
The seed file holds the 32-byte Ed25519 private seed as hex; it stays outside the repository. Output: the 124-byte
manifest followed by the 64-byte signature, or with --hex the `p4up put <hex>` lines (40 bytes each), then `p4up verify`.
"""
import argparse
import hashlib
import os
import struct
import sys
import zlib

from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey, Ed25519PublicKey

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import check_update_images  # noqa: E402
import release_key  # noqa: E402
from release_key import DOMAIN, Refused  # noqa: E402

# kcore updsig::version_record: the version the kernel image is built as (tag, version, its complement). The signed
# version is read from the image, so it cannot differ from the compiled one (#886).
VERSION_TAG = b"lichen-fw-ver-v1"


def find_version(data):
    """The version of the one valid record in a kernel image; ValueError for none or several."""
    found = []
    at = data.find(VERSION_TAG)
    while at >= 0:
        rec = data[at + 16:at + 24]
        if len(rec) == 8:
            v = struct.unpack("<I", rec[:4])[0]
            if rec[4:] == struct.pack("<I", ~v & 0xFFFFFFFF):
                found.append(v)
        at = data.find(VERSION_TAG, at + 1)
    if len(found) != 1:
        raise ValueError(f"the image holds {len(found)} version records, expected exactly one")
    return found[0]


def c6_record(p4):
    """The 64 bytes of the one C6 manifest in a kernel image (boot-core `c6man`). The badge refuses an image with none or
    several after it has written it."""
    found, at = [], p4.find(b"LC6M")
    while at >= 0:
        m = p4[at:at + 64]
        if len(m) == 64 and zlib.crc32(m[:60]) == int.from_bytes(m[60:], "little") and m[4] == 1 and not any(m[6:8]):
            found.append(m)
        at = p4.find(b"LC6M", at + 1)
    if len(found) != 1:
        raise Refused(f"the --p4 image holds {len(found)} C6 manifests, expected one: was LICHEN_C6_MANIFEST set for its build?")
    return found[0]


def c6_manifest(p4):
    """(link major, stage, kernel) of the C6 pair a kernel image names, each image as (length, CRC-32, MD5)."""
    m = c6_record(p4)
    return m[5], struct.unpack_from("<II16s", m, 12), struct.unpack_from("<II16s", m, 36)


def c6_fw_id(p4):
    """The id of the C6 image a kernel image names."""
    return struct.unpack_from("<I", c6_record(p4), 8)[0]


def check_pair(p4, c6, stage, link_major):
    """The kernel image was built for exactly these C6 images and this link major."""
    major, want_stage, want_c6 = c6_manifest(p4)
    if major != link_major:
        raise Refused(f"the --p4 image was built for link major {major}, not {link_major}")
    for name, data, want in (("--stage", stage, want_stage), ("--c6", c6, want_c6)):
        if (len(data), zlib.crc32(data), hashlib.md5(data, usedforsecurity=False).digest()) != want:
            raise Refused(f"the --p4 image was built for another {name} file")


def check_current(p4):
    """A new request is for an image of this tree's version: an older build may lack what this tree refuses."""
    built, want = find_version(p4), check_update_images.tree_version()
    if built != want:
        raise Refused(f"the --p4 image is version {built}, this tree is version {want} (IMAGE_VERSION): build it again")


def signing_key(key_id):
    """The public release key that badges have in slot `key_id`, when this release may be signed with it."""
    slots, refused, _dev, problems = check_update_images.tree_keys()
    if problems:
        raise Refused("; ".join(problems))
    key = slots[key_id]
    if key is None:
        raise Refused(f"release key slot {key_id} is empty in release-keys.txt: no badge would take this update")
    if key in refused:
        raise Refused(f"this release refuses the key of slot {key_id} (REFUSED_KEYS). Is the right key on the "
                      "list? Never sign with the leaked one")
    return key


def image(data):
    return struct.pack("<I", len(data)) + hashlib.sha256(data).digest()


def read(path):
    with open(path, "rb") as f:
        return f.read()


def build_manifest(key_id, link_major, min_version, p4, c6, stage, version=None):
    """The 124 bytes to sign, for the bytes of the three images; `version` only checks the compiled one."""
    compiled = find_version(p4)
    if version is not None and version != compiled:
        raise Refused(f"--version {version} is not the version compiled into the image ({compiled})")
    m = b"LSUM" + bytes([1, key_id]) + struct.pack("<HII", link_major, compiled, min_version)
    return m + image(p4) + image(c6) + image(stage)


def attach(request, signature, p4, c6, stage):
    """Manifest || signature, once the request names these images and the signature is by the key of the slot it names."""
    r = release_key.parse_request(request)
    public = signing_key(r["key_id"])
    if len(signature) != release_key.SIG_LEN:
        raise Refused(f"the signature is {len(signature)} bytes, not {release_key.SIG_LEN}")
    for name, data, at in (("--p4", p4, 16), ("--c6", c6, 52), ("--stage", stage, 88)):
        if request[at:at + 36] != image(data):
            raise Refused(f"the {name} file is not the image the request names")
    if find_version(p4) != r["version"]:
        raise Refused("the version in the request is not the one compiled into the --p4 image")
    check_pair(p4, c6, stage, r["link"])
    try:
        Ed25519PublicKey.from_public_bytes(public).verify(signature, DOMAIN + request)
    except InvalidSignature:
        raise Refused(f"this is no signature of this request by the key of slot {r['key_id']}") from None
    return request + signature


def write_signed(path, blob, as_hex):
    if as_hex:
        with open(path, "w") as f:
            for i in range(0, len(blob), 40):
                f.write("p4up put " + blob[i : i + 40].hex() + "\n")
            f.write("p4up verify\n")
    else:
        with open(path, "wb") as f:
            f.write(blob)


def read_seed(path):
    text = read(path).decode("ascii", "replace").strip()
    if text.startswith(release_key.KEY_HEADER):
        raise Refused(f"{path} is a release key: it belongs on the offline machine. Use --prepare here")
    return bytes.fromhex(text)


def arguments(argv):
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    how = a.add_mutually_exclusive_group(required=True)
    how.add_argument("--seed-file", help="sign here, with the seed in this file (development images)")
    how.add_argument("--prepare", action="store_true", help="write the request for the offline machine")
    how.add_argument("--attach", action="store_true", help="put the request and its signature together")
    a.add_argument("--request")
    a.add_argument("--signature")
    a.add_argument("--key-id", type=int, choices=(0, 1))
    a.add_argument("--version", type=int, help="default and check: the version compiled into the --p4 image")
    a.add_argument("--min-version", type=int)
    a.add_argument("--link-major", type=int)
    a.add_argument("--p4", required=True)
    a.add_argument("--c6", required=True)
    a.add_argument("--stage", required=True)
    a.add_argument("--out", required=True)
    a.add_argument("--hex", action="store_true")
    o = a.parse_args(argv)
    build, join = ("key_id", "link_major"), ("request", "signature")
    need, other = (join, (*build, "version", "min_version")) if o.attach else (build, join)
    for n in need:
        if getattr(o, n) is None:
            a.error(f"--{n.replace('_', '-')} is needed here")
    for n in other:
        if getattr(o, n) is not None:
            a.error(f"--{n.replace('_', '-')} has no use here")
    if o.prepare and o.hex:
        a.error("--hex has no use here")
    return o


def run(o):
    p4, c6, stage = read(o.p4), read(o.c6), read(o.stage)
    if o.attach:
        blob = attach(read(o.request), read(o.signature), p4, c6, stage)
        write_signed(o.out, blob, o.hex)
        print(release_key.summary(blob[:release_key.MANIFEST_LEN]), end="")
        print(f"signed by     {release_key.fingerprint(signing_key(blob[5]))}")
        return
    m = build_manifest(o.key_id, o.link_major, o.min_version or 0, p4, c6, stage, o.version)
    if o.prepare:
        key = signing_key(o.key_id)
        check_pair(p4, c6, stage, o.link_major)
        check_current(p4)
        text = release_key.summary(m)
        with open(o.out, "wb") as f:
            f.write(m)
        with open(o.out + ".txt", "w") as f:
            f.write(text)
        print(text, end="")
        print(f"to sign with  {release_key.fingerprint(key)}")
        return
    key = Ed25519PrivateKey.from_private_bytes(read_seed(o.seed_file))
    write_signed(o.out, m + key.sign(DOMAIN + m), o.hex)


def main(argv=None):
    o = arguments(argv)
    try:
        run(o)
    except (Refused, ValueError, OSError) as e:
        print(f"sign_update: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
