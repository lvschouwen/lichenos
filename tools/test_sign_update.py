"""A release signed in three steps (#886): sign_update.py --prepare, release_key.py sign, sign_update.py --attach. Every key
here is a throw-away one, made in a temporary folder by the test itself."""
import contextlib
import hashlib
import io
import os
import pathlib
import struct
import subprocess
import sys
import unittest

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import sign_update as su  # noqa: E402
import test_release_key as t  # noqa: E402  (a module, so its own tests do not run twice)

VERSION = 7
RECORD = b"lichen-fw-ver-v1" + struct.pack("<II", VERSION, ~VERSION & 0xFFFFFFFF)
P4, C6, STAGE = b"kernel" * 40 + RECORD + b"tail", b"radio" * 30, b"stage" * 20


class Release(t.Bench):
    """prepare, sign, attach: the whole way, and each way it must end."""

    def setUp(self):
        super().setUp()
        self.seed, self.public = self.new_key()
        self.files = ["--p4", self.path("p4", P4), "--c6", self.path("c6", C6), "--stage", self.path("stage", STAGE)]
        self.req, self.sig, self.out = (str(self.dir / n) for n in ("r.req", "r.sig", "signed.bin"))

    def su(self, *args):
        return self.call(su.main, args)

    def prepare(self, req=None, *more):
        r = self.su("--prepare", "--key-id", 0, "--link-major", 2, "--min-version", 3, *more, *self.files,
                    "--out", req or self.req)
        self.assertEqual(r[0], 0, r[2])
        return r[1]

    def sign(self, req=None, sig=None, typed=(str(VERSION),), key=None):
        return self.rk("sign", key or self.key, req or self.req, sig or self.sig, typed=typed)

    def attach(self, *more, public=None, files=None):
        return self.su("--attach", "--request", self.req, "--signature", self.sig, "--public", public or self.public,
                       *(files or self.files), "--out", self.out, *more)

    def test_the_whole_way_gives_what_signing_in_one_step_gives(self):
        text = self.prepare()
        self.assertEqual(len(pathlib.Path(self.req).read_bytes()), 124)
        self.assertEqual(pathlib.Path(self.req + ".txt").read_text(), text)
        for part in ("version       7", "3 or newer", "key slot      0", "link major    2", f"{len(P4)} bytes",
                     hashlib.sha256(C6).hexdigest(), hashlib.sha256(STAGE).hexdigest()):
            self.assertIn(part, text)
        code, out, err = self.sign()
        self.assertEqual((code, err), (0, ""))
        self.assertIn(text, out)
        self.assertNotIn(self.seed.hex(), out)
        self.assertEqual(self.attach()[0], 0)
        seed_file = self.path("seed", self.seed.hex().encode())
        one = self.su("--seed-file", seed_file, "--key-id", 0, "--link-major", 2, "--min-version", 3, "--version", 7,
                      *self.files, "--out", self.dir / "one")
        self.assertEqual(one, (0, "", ""))
        self.assertEqual((self.dir / "one").read_bytes(), pathlib.Path(self.out).read_bytes())
        self.assertEqual(self.attach("--hex")[0], 0)
        lines = pathlib.Path(self.out).read_text().splitlines()
        self.assertEqual(lines[-1], "p4up verify")
        self.assertEqual("".join(x.split()[2] for x in lines[:-1]), (self.dir / "one").read_bytes().hex())

    def test_a_summary_that_came_along_changed_stops_the_signing(self):
        self.prepare()
        text = pathlib.Path(self.req + ".txt")
        text.write_text(text.read_text().replace("version       7", "version       8"))
        self.refused(self.sign(typed=("7",)), "says something else")
        self.assertFalse(os.path.exists(self.sig))
        text.unlink()  # without one, the bytes speak for themselves
        self.assertEqual(self.sign()[0], 0)

    def test_a_request_changed_after_the_summary_stops_the_signing(self):
        self.prepare()
        m = bytearray(pathlib.Path(self.req).read_bytes())
        m[20] ^= 1
        pathlib.Path(self.req).write_bytes(m)
        self.refused(self.sign(), "says something else")

    def test_nothing_is_signed_without_the_version_typed(self):
        self.prepare()
        for typed in ((), ("",), ("yes",), ("8",)):
            self.refused(self.sign(typed=typed), "not signed")
            self.assertFalse(os.path.exists(self.sig))
        self.path("r.sig", b"older")
        self.refused(self.sign(), "exists already")

    def test_what_is_no_request_is_not_signed(self):
        self.prepare()
        good = pathlib.Path(self.req).read_bytes()
        os.unlink(self.req + ".txt")
        cases = [(good[:-1], "123 bytes"), (good + b"x", "125 bytes"), (b"X" + good[1:], "not an update request"),
                 (good[:4] + b"\2" + good[5:], "not an update request"), (good[:5] + b"\2" + good[6:], "key slot 2"),
                 (good[:8] + bytes(8) + good[16:], "version 0"), (good[:12] + b"\x08" + good[13:], "updates from 8"),
                 (good[:52] + bytes(4) + good[56:], "empty image")]
        for data, words in cases:
            self.path("r.req", data)
            self.refused(self.sign(), words)
        self.assertFalse(os.path.exists(self.sig))

    def test_a_signature_of_another_request_is_refused(self):
        self.prepare()
        self.prepare(str(self.dir / "other.req"), "--version", 7)
        other = bytearray((self.dir / "other.req").read_bytes())
        other[12] = 4  # the same images, another "updates from"
        self.path("other.req", bytes(other))
        os.unlink(self.dir / "other.req.txt")
        self.assertEqual(self.sign(req=str(self.dir / "other.req"))[0], 0)
        self.refused(self.attach(), "not this key's signature of this request")
        self.assertFalse(os.path.exists(self.out))

    def test_attach_refuses_another_key_image_or_signature(self):
        self.prepare()
        self.assertEqual(self.sign()[0], 0)
        _, other = self.new_key("other")
        self.refused(self.attach(public=other), "not this key's signature")
        self.refused(self.attach(public="00" * 32), "all zeros")
        self.refused(self.attach(public="12"), "64 hex digits")
        for i, flag in ((1, "--p4"), (3, "--c6"), (5, "--stage")):
            files = list(self.files)
            files[i] = self.path("changed", pathlib.Path(files[i]).read_bytes() + b"!")
            self.refused(self.attach(files=files), f"the {flag} file is not the image")
        pathlib.Path(self.sig).write_bytes(bytes(63))
        self.refused(self.attach(), "63 bytes")
        self.assertFalse(os.path.exists(self.out))

    def test_the_build_machine_does_not_take_a_release_key_file(self):
        r = self.su("--seed-file", self.key, "--key-id", 0, "--link-major", 2, *self.files, "--out", self.out)
        self.refused(r, "belongs on the offline machine")
        self.assertNotIn(self.seed.hex(), r[2])

    def test_a_version_the_image_does_not_have_is_refused(self):
        r = self.su("--prepare", "--key-id", 0, "--link-major", 2, "--version", 8, *self.files, "--out", self.req)
        self.refused(r, "not the version compiled into the image (7)")

    def test_arguments_of_the_other_step_are_refused(self):
        for args in (["--prepare", "--link-major", 2], ["--prepare", "--key-id", 0, "--link-major", 2, "--public", "x"],
                     ["--attach", "--request", "r", "--signature", "s"], ["--prepare", "--attach"], [],
                     ["--attach", "--request", "r", "--signature", "s", "--public", "x", "--version", 7]):
            with self.assertRaises(SystemExit) as e, contextlib.redirect_stderr(io.StringIO()):
                su.main([str(a) for a in args] + self.files + ["--out", self.out])
            self.assertEqual(e.exception.code, 2)

    def test_the_tools_start_as_the_document_calls_them(self):
        for tool in ("release_key.py", "sign_update.py"):
            for flags in ([], ["-I"]):
                r = subprocess.run([sys.executable, *flags, str(HERE / tool), "--help"], capture_output=True, text=True)
                self.assertEqual((r.returncode, r.stderr), (0, ""), tool)


if __name__ == "__main__":
    unittest.main()
