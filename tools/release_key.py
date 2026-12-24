#!/usr/bin/env -S python3 -I
"""The release key, on the owner's machine without a network (#886, docs/release-key.md).

  python3 -I release_key.py COMMAND ...

  new FILE                      make the key; prints the public key and its fingerprint
  public FILE                   print the public key and its fingerprint again
  paper FILE                    show the paper copy (on a terminal only)
  restore FILE                  make the key file again from the typed paper copy
  restore --check FILE          prove that the typed paper copy gives the key in FILE; writes nothing
  sign FILE REQUEST SIGNATURE   sign a request of `sign_update.py --prepare`

This one file is all the offline machine needs, with Python 3 and its `cryptography` package. It opens no connection.
The private seed leaves it in two ways only: into a key file (mode 0600, never inside a git repository) and onto the
terminal with `paper`.

It runs only with -I. Without it Python looks for modules beside this file first, so a file that came along on a USB stick
could run before anything here does.
"""
import sys

if __name__ == "__main__" and not sys.flags.isolated:
    sys.exit("release_key: nothing was done. Start it as: python3 -I ~/key/release_key.py ...")

import argparse
import hashlib
import os
import re
import stat
import struct

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat

# sigdomain::Domain::Firmware.tag(): a firmware signature is never an app-package signature
DOMAIN = b"lichen/fw-update/v1\0"
MANIFEST_LEN, SIG_LEN, SEED_LEN = 124, 64, 32
KEY_HEADER = "lichen-release-key-v1"
PAPER_LINES, PAPER_BYTES = 8, 4


class Refused(Exception):
    """A plain sentence for the person at the table."""


def groups(h):
    """Hex in groups of four, as it is read aloud."""
    return " ".join(h[i:i + 4] for i in range(0, len(h), 4))


# ---- public keys ----

# Curve25519 in Edwards form, only to judge a public key; signing and verifying are the library's.
P = 2**255 - 19
L = 2**252 + 27742317777372353535851937790883648493
D = -121665 * pow(121666, -1, P) % P


def _add(a, b):
    (x1, y1), (x2, y2) = a, b
    t = D * x1 * x2 * y1 * y2 % P
    return ((x1 * y2 + x2 * y1) * pow(1 + t, -1, P) % P, (y1 * y2 + x1 * x2) * pow(1 - t, -1, P) % P)


def _times(n, pt):
    out = (0, 1)
    while n:
        if n & 1:
            out = _add(out, pt)
        pt, n = _add(pt, pt), n >> 1
    return out


def _point(key):
    """The point a canonical encoding names, or None."""
    n = int.from_bytes(key, "little")
    sign, y = n >> 255, n & (2**255 - 1)
    if y >= P:
        return None
    xx = (y * y - 1) * pow(D * y * y + 1, -1, P) % P
    x = pow(xx, (P + 3) // 8, P)
    if x * x % P != xx:
        x = x * pow(2, (P - 1) // 4, P) % P
    if x * x % P != xx or (x == 0 and sign):
        return None
    return (P - x if x & 1 != sign else x, y)


def key_problem(key):
    """Why `key` (32 bytes) must not be trusted as an update key, or None for a good one."""
    if len(key) != 32:
        return f"it is {len(key)} bytes, not 32"
    if not any(key):
        return "it is all zeros"
    pt = _point(key)
    if pt is None:
        return "it is not a point of the curve"
    if _times(8, pt) == (0, 1):
        return "it is a key of small order: anyone can sign for it"
    if _times(L, pt) != (0, 1):
        return "it is outside the prime-order group: no key generator makes it"
    return None


def fingerprint(key):
    """The first 16 bytes of the public key's SHA-256."""
    return groups(hashlib.sha256(key).hexdigest()[:32])


def parse_public(text):
    """A public key as 64 hex digits (spaces allowed)."""
    h = "".join(text.split())
    if not re.fullmatch(r"[0-9a-fA-F]{64}", h):
        raise Refused("a public key is 64 hex digits")
    key = bytes.fromhex(h)
    problem = key_problem(key)
    if problem:
        raise Refused(f"this public key is not usable: {problem}")
    return key


def public_of(seed):
    return Ed25519PrivateKey.from_private_bytes(seed).public_key().public_bytes(Encoding.Raw, PublicFormat.Raw)


def show_public(seed):
    key = public_of(seed)
    print(f"public key   {key.hex()}")
    print(f"fingerprint  {fingerprint(key)}")


# ---- the key file ----

def in_repository(folder):
    """The git repository (a work tree or a bare one) that holds `folder`, or None."""
    d = os.path.realpath(folder)
    while True:
        bare = all(os.path.exists(os.path.join(d, n)) for n in ("HEAD", "objects", "refs"))
        if bare or os.path.lexists(os.path.join(d, ".git")):
            return d
        if os.path.dirname(d) == d:
            return None
        d = os.path.dirname(d)


def check_new_path(path):
    folder = os.path.dirname(os.path.abspath(path))
    if not os.path.isdir(folder):
        raise Refused(f"there is no folder {folder}")
    repo = in_repository(folder)
    if repo:
        raise Refused(f"{path} is inside the git repository {repo}: keep the key outside of it")
    if os.path.lexists(path):
        raise Refused(f"{path} exists already: nothing is overwritten")


def key_check(seed):
    return hashlib.sha256(b"lichen-release-key-file\0" + seed).hexdigest()[:8]


def write_key(path, seed):
    """The seed into a file that did not exist, readable by its owner only."""
    check_new_path(path)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
    try:
        # before the first byte of the seed: a file system without modes (a FAT stick) shows the file to everyone
        if stat.S_IMODE(os.fstat(fd).st_mode) & 0o177:
            raise Refused(f"{path} cannot be made private: this file system has no file modes (a FAT stick?)")
        with os.fdopen(os.dup(fd), "w") as f:
            f.write(f"{KEY_HEADER}\n{seed.hex()}\n{key_check(seed)}\n")
        os.fsync(fd)
    except BaseException:
        os.unlink(path)  # ours: O_EXCL made it a moment ago
        raise
    finally:
        os.close(fd)


def read_key(path):
    try:
        with open(path, "rb") as f:
            st, data = os.fstat(f.fileno()), f.read(4096)
    except OSError as e:
        raise Refused(f"{path}: {e.strerror}") from None
    mode = stat.S_IMODE(st.st_mode)
    if mode & 0o077:
        raise Refused(f"{path} has mode {mode:04o}: others can read the key. It must be 0600")
    lines = data.decode("ascii", "replace").split()
    if len(lines) != 3 or lines[0] != KEY_HEADER or not re.fullmatch(r"[0-9a-f]{64}", lines[1]):
        raise Refused(f"{path} is not a release key file")
    seed = bytes.fromhex(lines[1])
    if lines[2] != key_check(seed):
        raise Refused(f"{path} is damaged: its check does not match. Use another copy")
    return seed


# ---- the paper copy ----

def paper_check(number, part):
    """The check of one line covers its number, so two swapped lines are both wrong."""
    return hashlib.sha256(b"lichen-release-paper\0" + bytes([number]) + part).hexdigest()[:4]


def paper_total(seed):
    return hashlib.sha256(b"lichen-release-paper-all\0" + seed).hexdigest()[:8]


def paper_lines(seed):
    out = []
    for n in range(1, PAPER_LINES + 1):
        part = seed[(n - 1) * PAPER_BYTES:n * PAPER_BYTES]
        out.append(f"{n}:   {groups(part.hex())}   {paper_check(n, part)}")
    return [*out, f"all: {groups(paper_total(seed))}"]


def typed_hex(text, label, digits):
    """The hex digits of a typed line without its label, or None. O, I and L cannot be hex, so they are 0, 1 and 1."""
    t = "".join(text.lower().split())
    if ":" in t:
        name, t = t.split(":", 1)
        if name != label:
            return None
    t = t.translate(str.maketrans("oil", "011"))
    return t if re.fullmatch(f"[0-9a-f]{{{digits}}}", t) else None


def paper_part(number, text):
    """The four bytes of a typed line, or None when the line is wrong."""
    h = typed_hex(text, str(number), 12)
    if h is None:
        return None
    part = bytes.fromhex(h[:8])
    return part if h[8:] == paper_check(number, part) else None


def ask(prompt):
    try:
        return input(prompt)
    except EOFError:
        print()
        return None


def type_paper():
    """The seed from the typed lines. Every wrong line is named and asked again; the end of the input gives up."""
    print("Type the paper copy, one line at a time. Spaces do not matter.")
    parts = {}
    todo = list(range(1, PAPER_LINES + 1))
    while True:
        for n in todo:
            text = ask(f"line {n}: ")
            if text is None:
                wrong = ", ".join(str(k) for k in range(1, PAPER_LINES + 1) if parts.get(k) is None)
                raise Refused(f"stopped: no right line {wrong}")
            parts[n] = paper_part(n, text)
        todo = [n for n in todo if parts[n] is None]
        for n in todo:
            print(f"line {n} is wrong")
        if todo:
            continue
        seed = b"".join(parts[n] for n in range(1, PAPER_LINES + 1))
        text = ask("line all: ")
        if text is None:
            raise Refused("stopped: no line all")
        if typed_hex(text, "all", 8) == paper_total(seed):
            return seed
        # each line is right by itself: a wrong last line, or lines of two papers
        print("line all is wrong. Compare every line with the paper: are they all of the same key?")
        todo = list(range(1, PAPER_LINES + 1))


# ---- the request ----

def parse_request(m):
    """The fields of the 124 bytes to sign (kcore `updsig`), refusing what no release can be."""
    if len(m) != MANIFEST_LEN:
        raise Refused(f"the request is {len(m)} bytes, not {MANIFEST_LEN}")
    magic, fmt, key_id, link, version, min_version = struct.unpack_from("<4sBBHII", m)
    if magic != b"LSUM" or fmt != 1:
        raise Refused("this is not an update request")
    images = [(struct.unpack_from("<I", m, at)[0], m[at + 4:at + 36].hex()) for at in (16, 52, 88)]
    if key_id > 1:
        raise Refused(f"the request names key slot {key_id}: there are only 0 and 1")
    if version == 0 or min_version > version:
        raise Refused(f"the request has version {version} and updates from {min_version}: no release is like that")
    if any(n == 0 for n, _ in images):
        raise Refused("the request names an empty image")
    return {"key_id": key_id, "link": link, "version": version, "min_version": min_version, "images": images}


def summary(m):
    """What a request says, from its bytes alone: the same text on the build machine and on the offline one."""
    r = parse_request(m)
    since = f"{r['min_version']} or newer" if r["min_version"] else "any version"
    out = ["Lichen update request", f"  version       {r['version']}", f"  updates from  {since}",
           f"  key slot      {r['key_id']}", f"  link major    {r['link']}"]
    for name, (size, sha) in zip(("P4 image", "C6 image", "C6 stage"), r["images"]):
        out += [f"  {name}      {size} bytes", f"    sha256 {sha}"]
    out.append(f"  request code  {groups(hashlib.sha256(m).hexdigest()[:32])}")
    return "\n".join(out) + "\n"


def read_file(path, limit=1 << 16):
    try:
        with open(path, "rb") as f:
            return f.read(limit)
    except OSError as e:
        raise Refused(f"{path}: {e.strerror}") from None


def check_companion(request_path, text):
    """The summary that came along is never shown; one that says something else means the two were changed apart."""
    path = request_path + ".txt"
    if os.path.lexists(path) and read_file(path) != text.encode():
        raise Refused(f"{path} says something else than the request itself. Do not sign; prepare it again")


def sign(seed, m):
    key = Ed25519PrivateKey.from_private_bytes(seed)
    sig = key.sign(DOMAIN + m)
    key.public_key().verify(sig, DOMAIN + m)
    return sig


# ---- the commands ----

def cmd_new(o):
    seed = os.urandom(SEED_LEN)
    write_key(o.file, seed)
    show_public(seed)


def cmd_public(o):
    show_public(read_key(o.file))


def cmd_paper(o):
    if not sys.stdout.isatty():
        raise Refused("the paper copy is shown on a terminal only, never written into a file or a pipe")
    seed = read_key(o.file)
    print("\nLichen release key, PRIVATE. Write down every line, with its number and its last group.\n")
    for line in paper_lines(seed):
        print("  " + line)
    print(f"\nfingerprint of the public key: {fingerprint(public_of(seed))}")
    print("Then prove the paper with `restore --check`. Close this terminal when you are done.")


def cmd_restore(o):
    if o.check:
        seed = read_key(o.file)
        if type_paper() != seed:
            raise Refused(f"the paper is a good copy of ANOTHER key than {o.file}")
        print(f"the paper copy gives the key in {o.file}")
    else:
        check_new_path(o.file)  # before the typing, not after it
        seed = type_paper()
        write_key(o.file, seed)
    show_public(seed)


def cmd_sign(o):
    seed = read_key(o.file)
    m = read_file(o.request)
    text = summary(m)
    check_companion(o.request, text)
    if os.path.lexists(o.signature):
        raise Refused(f"{o.signature} exists already: nothing is overwritten")
    print(text)
    print(f"signing key   {fingerprint(public_of(seed))}\n")
    version = str(parse_request(m)["version"])
    if (ask("Compare every line. Type the version number to sign, anything else stops: ") or "").strip() != version:
        raise Refused("not signed")
    with open(o.signature, "xb") as f:
        f.write(sign(seed, m))
    print(f"signed: {o.signature}")


def main(argv=None):
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = a.add_subparsers(dest="command", required=True)
    for name, run in (("new", cmd_new), ("public", cmd_public), ("paper", cmd_paper), ("restore", cmd_restore),
                      ("sign", cmd_sign)):
        s = sub.add_parser(name)
        s.set_defaults(run=run)
        if name == "restore":
            s.add_argument("--check", action="store_true")
        s.add_argument("file")
        if name == "sign":
            s.add_argument("request")
            s.add_argument("signature")
    o = a.parse_args(argv)
    try:
        o.run(o)
    except (Refused, OSError) as e:
        print(f"release_key: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
