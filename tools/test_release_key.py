"""The owner's release key tool (#886): the key file, the paper copy, what a good public key is. Signing is in
test_sign_update.py. Every key here is a throw-away one, made in a temporary folder by the test itself."""
import contextlib
import hashlib
import io
import os
import pathlib
import pty
import re
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import release_key as rk  # noqa: E402


class Bench(unittest.TestCase):
    """A temporary folder outside any repository, and the tools' `main` with typed lines."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = pathlib.Path(tmp.name)
        self.key = str(self.dir / "key")

    def path(self, name, data=None):
        p = self.dir / name
        if data is not None:
            p.write_bytes(data)
        return str(p)

    def call(self, main, args, typed=()):
        """(exit code, standard output, standard error); input ends after the `typed` lines."""
        out, err, lines = io.StringIO(), io.StringIO(), iter(typed)

        def answer(prompt=""):
            out.write(prompt)
            try:
                return next(lines)
            except StopIteration:
                raise EOFError from None

        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err), mock.patch("builtins.input", answer):
            code = main([str(a) for a in args])
        return code, out.getvalue(), err.getvalue()

    def rk(self, *args, typed=()):
        return self.call(rk.main, args, typed)

    def new_key(self, name="key"):
        code, out, err = self.rk("new", self.dir / name)
        self.assertEqual((code, err), (0, ""))
        return rk.read_key(str(self.dir / name)), re.search(r"public key +([0-9a-f]{64})\n", out).group(1)

    def refused(self, result, words):
        code, _out, err = result
        self.assertEqual(code, 1)
        self.assertIn(words, err)


class Start(Bench):
    def test_no_file_beside_the_tool_runs_before_it(self):
        tool, ran = self.path("release_key.py", (HERE / "release_key.py").read_bytes()), self.dir / "ran"
        for name in ("argparse", "hashlib", "struct", "cryptography"):
            self.path(f"{name}.py", f"open({str(ran)!r}, 'w')\n".encode())
        for how in ([], ["-E"], ["-s"]):
            r = subprocess.run([sys.executable, *how, tool, "new", self.key], capture_output=True, text=True, cwd=self.dir)
            self.assertEqual(r.returncode, 1)
            self.assertIn("nothing was done. Start it as: python3 -I", r.stderr)
        r = subprocess.run([sys.executable, "-I", tool, "--help"], capture_output=True, text=True, cwd=self.dir)
        self.assertEqual((r.returncode, r.stderr), (0, ""))
        self.assertFalse(ran.exists() or os.path.exists(self.key))


class KeyFile(Bench):
    def test_new_prints_only_the_public_half_and_writes_a_private_file(self):
        code, out, _ = self.rk("new", self.key)
        self.assertEqual(code, 0)
        seed = rk.read_key(self.key)
        self.assertEqual(stat.S_IMODE(os.stat(self.key).st_mode), 0o600)
        self.assertNotIn(seed.hex(), out)
        public = rk.public_of(seed)
        self.assertEqual(out, f"public key   {public.hex()}\nfingerprint  {rk.fingerprint(public)}\n")
        self.assertEqual(self.rk("public", self.key), (0, out, ""))
        self.assertEqual(rk.fingerprint(public).replace(" ", ""), hashlib.sha256(public).hexdigest()[:32])

    def test_the_mode_does_not_depend_on_the_umask(self):
        old = os.umask(0)
        try:
            self.new_key()
        finally:
            os.umask(old)
        self.assertEqual(stat.S_IMODE(os.stat(self.key).st_mode), 0o600)

    def test_an_existing_file_or_link_is_never_overwritten(self):
        self.path("key", b"something of mine")
        self.refused(self.rk("new", self.key), "exists already")
        self.refused(self.rk("restore", self.key), "exists already")
        self.assertEqual(pathlib.Path(self.key).read_bytes(), b"something of mine")
        os.symlink(self.dir / "elsewhere", self.dir / "link")
        self.refused(self.rk("new", self.dir / "link"), "exists already")
        self.assertFalse((self.dir / "elsewhere").exists())

    def test_a_path_inside_a_git_repository_is_refused(self):
        (self.dir / "repo" / ".git").mkdir(parents=True)
        (self.dir / "repo" / "deep" / "er").mkdir(parents=True)
        (self.dir / "tree").mkdir()
        (self.dir / "tree" / ".git").write_text("gitdir: elsewhere\n")  # a worktree or a submodule
        for n in ("objects", "refs"):
            (self.dir / "bare.git" / n).mkdir(parents=True)
        (self.dir / "bare.git" / "HEAD").write_text("ref: refs/heads/main\n")
        os.symlink(self.dir / "repo" / "deep", self.dir / "looks-outside")
        for where in ("repo", "repo/deep/er", "tree", "bare.git", "bare.git/refs", "looks-outside"):
            for command in ("new", "restore"):
                with self.subTest(where=where, command=command):
                    self.refused(self.rk(command, self.dir / where / "key"), "inside the git repository")
                    self.assertFalse((self.dir / where / "key").exists())
        self.refused(self.rk("new", HERE / "key"), "inside the git repository")

    def test_a_file_system_without_modes_gets_no_seed(self):
        real = os.fstat
        shown = lambda fd: os.stat_result((stat.S_IFREG | 0o755, *real(fd)[1:]))  # noqa: E731
        with mock.patch.object(rk.os, "fstat", shown):
            self.refused(self.rk("new", self.key), "cannot be made private")
        self.assertFalse(os.path.exists(self.key))

    def test_a_key_others_can_read_is_not_used(self):
        self.new_key()
        for mode in (0o640, 0o604, 0o644, 0o660):
            os.chmod(self.key, mode)
            for args in (("public", self.key), ("restore", "--check", self.key), ("sign", self.key, "r", "s")):
                self.refused(self.rk(*args), "others can read the key")

    def test_a_damaged_key_file_is_named(self):
        self.new_key()
        good = pathlib.Path(self.key).read_text()
        seed = good.split()[1]
        flipped = good.replace(seed, ("0" if seed[0] != "0" else "1") + seed[1:])
        for text, words in ((flipped, "damaged"), (seed + "\n", "not a release key file"), ("", "not a release key")):
            pathlib.Path(self.key).write_text(text)
            self.refused(self.rk("public", self.key), words)


class Paper(Bench):
    def setUp(self):
        super().setUp()
        self.seed, self.public = self.new_key()
        self.lines = rk.paper_lines(self.seed)

    def test_the_paper_copy_makes_the_same_file_again(self):
        code, out, _ = self.rk("restore", self.dir / "again", typed=self.lines)
        self.assertEqual(code, 0)
        self.assertIn(self.public, out)
        self.assertNotIn(self.seed.hex(), out)
        self.assertEqual((self.dir / "again").read_bytes(), pathlib.Path(self.key).read_bytes())
        self.assertEqual(stat.S_IMODE(os.stat(self.dir / "again").st_mode), 0o600)

    def test_how_a_line_is_typed_does_not_matter(self):
        plain = [line.split(":")[1].replace(" ", "").upper().replace("0", "O").replace("1", "l") for line in self.lines]
        self.assertEqual(self.rk("restore", "--check", self.key, typed=plain)[0], 0)

    def test_every_wrong_line_is_named_and_only_those_are_asked_again(self):
        typed = list(self.lines)
        typed[2] = typed[2][:-1] + ("0" if typed[2][-1] != "0" else "2")  # its check
        typed[6] = "7: 1234"  # too short
        code, out, err = self.rk("restore", self.dir / "again", typed=typed[:8])
        self.assertEqual(code, 1)
        self.assertEqual(re.findall(r"line (\d) is wrong", out), ["3", "7"])
        self.assertIn("no right line 3, 7", err)
        self.assertFalse((self.dir / "again").exists())
        code, out, _ = self.rk("restore", self.dir / "again", typed=typed[:8] + [self.lines[2], self.lines[6], self.lines[8]])
        self.assertEqual(code, 0)
        self.assertEqual(rk.read_key(str(self.dir / "again")), self.seed)

    def test_any_wrong_digit_and_any_swap_is_noticed(self):
        for n in range(1, 9):
            digits = "".join(self.lines[n - 1].split(":")[1].split())
            for i, c in enumerate(digits):
                other = f"{int(c, 16) ^ 1:x}"
                self.assertIsNone(rk.paper_part(n, digits[:i] + other + digits[i + 1:]), (n, i))
            self.assertIsNone(rk.paper_part(n % 8 + 1, digits), "a line in another line's place")

    def test_lines_of_two_papers_are_no_key(self):
        other = rk.paper_lines(bytes(b ^ 0x55 for b in self.seed))
        mixed = self.lines[:4] + other[4:8] + [self.lines[8]]
        code, out, _ = self.rk("restore", self.dir / "again", typed=mixed)
        self.assertEqual(code, 1)
        self.assertIn("line all is wrong", out)
        self.assertFalse((self.dir / "again").exists())

    def test_check_tells_a_paper_of_another_key(self):
        self.new_key("other")
        self.refused(self.rk("restore", "--check", self.dir / "other", typed=self.lines), "ANOTHER key")
        self.assertEqual(self.rk("restore", "--check", self.key, typed=self.lines)[0], 0)

    def test_paper_goes_to_a_terminal_only(self):
        args = [sys.executable, "-I", str(HERE / "release_key.py"), "paper", self.key]
        piped = subprocess.run(args, capture_output=True, text=True, stdin=subprocess.DEVNULL)
        self.assertEqual((piped.returncode, piped.stdout), (1, ""))
        self.assertIn("terminal only", piped.stderr)
        master, slave = pty.openpty()
        try:
            shown = subprocess.run(args, stdout=slave, stderr=subprocess.PIPE, stdin=subprocess.DEVNULL)
            text = os.read(master, 1 << 16).decode()
        finally:
            os.close(master)
            os.close(slave)
        self.assertEqual(shown.returncode, 0)
        for line in self.lines:
            self.assertIn(line, text)


class PublicKeys(unittest.TestCase):
    def test_made_keys_are_good(self):
        for i in range(8):
            self.assertIsNone(rk.key_problem(rk.public_of(hashlib.sha256(bytes([i])).digest())))

    def test_the_bad_ones_are_named(self):
        y8 = "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc05"
        cases = [(bytes(32), "all zeros"), (bytes(31), "31 bytes"),
                 (bytes([1]) + bytes(31), "small order"),  # the neutral element
                 (bytes.fromhex("ec" + "ff" * 30 + "7f"), "small order"),  # order 2
                 (bytes(31) + b"\x80", "small order"),  # order 4
                 (bytes.fromhex(y8), "small order"), (bytes.fromhex(y8[:-2] + "85"), "small order"),  # order 8
                 (bytes.fromhex("ed" + "ff" * 30 + "7f"), "not a point"),  # y = p, zero written another way
                 (bytes([2]) + bytes(31), "not a point")]
        good = rk._point(rk.public_of(bytes([9]) * 32))
        x, y = rk._add(good, rk._point(bytes.fromhex(y8)))
        cases.append(((y | (x & 1) << 255).to_bytes(32, "little"), "prime-order"))  # a good key plus a small one
        for key, words in cases:
            self.assertIn(words, rk.key_problem(key) or "", key.hex())
            with self.assertRaises(rk.Refused):
                rk.parse_public(key.hex())


if __name__ == "__main__":
    unittest.main()
