"""tools/wifi_image.py (#770): the bench network goes into a finished image, and nothing else changes."""
import hashlib
import os
import stat
import struct
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import wifi_image as w  # noqa: E402

TOOL = os.path.join(os.path.dirname(os.path.abspath(__file__)), "wifi_image.py")


def image(*payloads, tail=b"\xff" * 40 + b"the cold code and the services"):
    """An ESP image as esptool writes it, with what follows it in a slot."""
    d = bytearray(b"\xe9" + bytes([len(payloads)]) + bytes(21) + b"\x01")
    check = 0xEF
    for n, p in enumerate(payloads):
        d += struct.pack("<II", 0x4FF00000 + n * 0x1000, len(p)) + p
        for b in p:
            check ^= b
    d += bytes(15 - len(d) % 16) + bytes([check])
    return bytes(d + hashlib.sha256(d).digest() + tail)


DUMMY = w.block(b"lichen-gate-dummy-ssid", b"lichen-gate-dummy-psk")


class WifiImage(unittest.TestCase):
    def test_only_the_block_and_the_seal_change(self):
        for front in (b"code", b"codes", bytes(range(100))):
            old = image(front, b"rodata " + DUMMY + b" more", b"data")
            new = w.fill(old, b"a net", b"a longer passphrase than before")
            self.assertEqual(new, image(front, b"rodata " + w.block(b"a net", b"a longer passphrase than before") + b" more", b"data"))
            self.assertNotIn(b"dummy", new)
            self.assertEqual(w.fill(new, b"lichen-gate-dummy-ssid", b"lichen-gate-dummy-psk"), old, "and back")

    def test_what_is_not_such_an_image_is_refused(self):
        good = image(b"code", DUMMY)
        broken = bytearray(good)
        broken[40] ^= 1
        cut = image(b"code" + DUMMY[:50], DUMMY[50:])
        for bad in (image(b"code", b"no block"), image(DUMMY, DUMMY), image(b"code", tail=DUMMY), cut, bytes(broken), good[:60], b"",
                    good[:23] + b"\0" + good[24:], image()):
            with self.assertRaises(w.ImageError):
                w.fill(bad, b"net", b"")

    def test_the_network_file(self):
        self.assertEqual(w.network("# note\nssid=a = b\npsk=eight888\n"), (b"a = b", b"eight888"))
        self.assertEqual(w.network("ssid=open\r\n"), (b"open", b""))
        self.assertEqual(w.network("ssid=a\u2028b\n"), ("a\u2028b".encode(), b""), "no other sign ends a line")
        self.assertEqual(w.network(f"ssid={'s' * 32}\npsk={'aB' * 32}"), (b"s" * 32, b"aB" * 32))
        for bad in ("", "psk=eight888", f"ssid={'s' * 33}", "ssid=n\npsk=seven77", f"ssid=n\npsk={'x' * 64}", f"ssid=n\npsk={'a' * 65}"):
            with self.assertRaises(w.ImageError):
                w.network(bad)

    def test_the_command(self):
        with tempfile.TemporaryDirectory() as tmp:
            src, net, out = (os.path.join(tmp, n) for n in ("in", "net", "out"))
            with open(src, "wb") as f:
                f.write(image(b"code", DUMMY))
            with open(net, "w") as f:
                f.write("ssid=secret-name\npsk=secret-word\n")
            run = lambda *a: subprocess.run([sys.executable, "-I", TOOL, *a], capture_output=True, text=True)  # noqa: E731
            r = run(src, net, out)
            self.assertEqual((r.returncode, "secret" in r.stdout + r.stderr), (0, False), r.stderr)
            self.assertEqual(stat.S_IMODE(os.stat(out).st_mode), 0o600)
            with open(out, "rb") as f:
                self.assertEqual(f.read(), image(b"code", w.block(b"secret-name", b"secret-word")))
            self.assertEqual(run(src, src, out).returncode, 1, "a file that is no text")
            # a worktree has a file .git, the main checkout a folder; a link into one counts too
            tree, link = os.path.join(tmp, "tree"), os.path.join(tmp, "link")
            os.makedirs(os.path.join(tree, "target"))
            with open(os.path.join(tree, ".git"), "w") as f:
                f.write("gitdir: elsewhere\n")
            os.symlink(os.path.join(tree, "target"), link)
            for folder in (os.path.join(tree, "target"), link, os.path.dirname(TOOL)):
                inside = os.path.join(folder, "x.slot.bin")
                r = run(src, net, inside)
                self.assertEqual((r.returncode, os.path.exists(inside)), (1, False), folder)


if __name__ == "__main__":
    unittest.main()
