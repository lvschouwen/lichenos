import contextlib
import io
import os
import tempfile
import unittest
import zlib

import check_update_images as c
import release_key

KEY = bytes(range(32))


def rec(v):
    return b"lichen-fw-ver-v1" + v.to_bytes(4, "little") + ((~v) & 0xFFFFFFFF).to_bytes(4, "little")


class Check(unittest.TestCase):
    def run_dir(self, files):
        with tempfile.TemporaryDirectory() as d:
            for n, data in files.items():
                with open(os.path.join(d, n), "wb") as f:
                    f.write(data)
            return c.check(d, KEY, 1)[0]

    def test_a_clean_set_passes(self):
        files = {"kernel.bin": rec(1), "kernel-sys-dev.bin": KEY, "kernel-sys-dev-prod.bin": rec(1),
                 "kernel-display-bench.bin": b"nothing"}
        self.assertEqual(self.run_dir(files), [])

    def test_the_dev_key_in_a_production_or_bench_image_fails(self):
        files = {"kernel.bin": KEY + rec(1), "kernel-sys-dev.bin": KEY}
        self.assertEqual(self.run_dir(files), ["kernel.bin holds the development update key"])
        self.assertTrue(self.run_dir({"kernel-x.kcold.blob": KEY, "kernel-sys-dev.bin": KEY}))

    def test_a_blind_scan_fails_its_self_test(self):
        self.assertTrue(any("self-test" in p for p in self.run_dir({"kernel-sys-dev.bin": b"no key here"})))

    def test_the_version_record_must_be_one_and_equal_the_constant(self):
        for data, bad in ((b"none", True), (rec(1) + rec(1), True), (rec(2), True), (rec(1), False)):
            for name in c.UPDATERS:
                p = self.run_dir({name: data + KEY * ("sys-dev" in name), "kernel-sys-dev.bin": KEY})
                self.assertEqual(bool(p), bad, (name, data, p))

    def test_the_sources_still_name_what_the_check_reads(self):
        src = c.read_text("kernel/src/p4up/cold.rs")
        self.assertEqual(len(c.dev_key(src)), 32)
        c.refused_keys(src)
        c.release_file(c.read_text("boot/boot-esp32p4/release-keys.txt"))
        self.assertGreaterEqual(c.image_version(c.read_text("kcore/src/updsig.rs")), 1)
        fwkeys, layout = c.read_text("boot/boot-core/src/fwkeys.rs"), c.read_text("boot/boot-core/src/layout.rs")
        self.assertIn(f"FLASH_OFFSET: u32 = STAGE_OFFSET + {c.STAGE_RECORD_AT:#x};", fwkeys)
        self.assertIn(f"RECORD_LEN: usize = {c.RECORD_LEN};", fwkeys)
        self.assertIn("STAGE_OFFSET: u32 = 0x2000;", layout)


def good_key():
    return release_key.public_of(os.urandom(32))


def shown(key):
    return f"public key   {key.hex()}\nfingerprint  {release_key.fingerprint(key)}"


def stage(slots, spare=b"\0\0"):
    """A packed stage as boot-core `fwkeys::record` builds its record."""
    r = b"LKEY\x01" + bytes([sum(1 << i for i, k in enumerate(slots) if k)]) + spare
    r += b"".join(k or bytes(32) for k in slots) + bytes(4)
    return b"\xe9" + bytes(31) + r + zlib.crc32(r).to_bytes(4, "little") + b"code"


class ReleaseKeys(unittest.TestCase):
    def test_the_slots_are_empty_or_good_keys(self):
        a, b, small = good_key(), good_key(), bytes([1]) + bytes(31)
        for slots in ([None, None], [a, None], [None, b], [a, b]):
            self.assertEqual(c.release_problems(slots, KEY), [])
        for slots, words in (([a, b], "slot 0 is not usable: it is the development key"),
                             ([b, a], "slot 1 is not usable: it is the development key"),
                             ([b, bytes(32)], "slot 1 is not usable: it is all zeros"),
                             ([small, b], "slot 0 is not usable: it is a key of small order"),
                             ([b, b], "the same key")):
            self.assertIn(words, " ".join(c.release_problems(slots, a)))

    def test_the_owners_file_takes_what_the_tool_prints(self):
        a, b = good_key(), good_key()
        text = "# words\n\nslot 0\n%s\n\nslot 1\n%s\n"
        self.assertEqual(c.release_file(text % ("empty", "empty")), [None, None])
        self.assertEqual(c.release_file(text % (shown(a), shown(b))), [a, b])
        self.assertEqual(c.release_file(text % ("empty", shown(b))), [None, b])
        for bad in (text % (shown(a).splitlines()[0], "empty"), text % (shown(a)[1:], "empty"), text % ("", "empty"),
                    text % (shown(a).replace(shown(a).splitlines()[1], shown(b).splitlines()[1]), "empty"),
                    text % ("empty", "empty") + shown(a), "slot 1\nempty\nslot 0\nempty\n", ""):
            with self.assertRaises(ValueError, msg=bad):
                c.release_file(bad)

    def test_the_record_is_the_one_the_stage_carries(self):
        # the same bytes in boot-core `fwkeys` tests
        one = stage([b"\x11" * 32, b"\x22" * 32])
        self.assertEqual(one[c.STAGE_RECORD_AT + 76:][:4], (0x279F0DFC).to_bytes(4, "little"))
        self.assertEqual(c.stage_record(one), [b"\x11" * 32, b"\x22" * 32])
        for slots in ([None, None], [KEY, None], [None, KEY]):
            self.assertEqual(c.stage_record(stage(slots)), slots)
        cut, moved = one[:c.STAGE_RECORD_AT + 79], b"\0" * 16 + one
        flipped = one[:60] + bytes([one[60] ^ 1]) + one[61:]
        for bad in (cut, moved, flipped, b"", stage([None, None], spare=b"\1\0")):
            with self.assertRaises(ValueError):
                c.stage_record(bad)

    def test_a_stage_image_must_hold_the_keys_of_the_file(self):
        a, b = good_key(), good_key()
        with tempfile.TemporaryDirectory() as d:
            p = os.path.join(d, "stage.bin")

            def problems(data, slots):
                with open(p, "wb") as f:
                    f.write(data)
                return " ".join(c.check_stages([p], slots, KEY))
            self.assertEqual(problems(stage([a, b]), [a, b]), "")
            self.assertEqual(problems(stage([None, None]), [None, None]), "")
            self.assertIn("build it again", problems(stage([a, None]), [a, b]))
            self.assertIn("build it again", problems(stage([a, b]), [None, None]))
            self.assertIn("no release key record", problems(b"\x13" * 200, [None, None]))
            self.assertIn("development update key", problems(stage([a, b]) + KEY, [a, b]))

    def test_the_refusal_list_is_read_or_refused_never_taken_for_empty(self):
        line = "const REFUSED_KEYS: &[FirmwareKey] = &[%s];\n"
        item = "FirmwareKey::hex(\"%s\")"
        a, b = good_key(), good_key()
        self.assertEqual(c.refused_keys(line % ""), [])
        self.assertEqual(c.refused_keys(line % (item % a.hex())), [a])
        self.assertEqual(c.refused_keys(line % f"\n    // leaked\n    {item % a.hex()},\n    {item % b.hex()},\n"), [a, b])
        # rustfmt's own form of the list with one key, and with two
        self.assertEqual(c.refused_keys(f"const REFUSED_KEYS: &[FirmwareKey] =\n    &[{item % a.hex()}];\n"), [a])
        two = f"const REFUSED_KEYS: &[FirmwareKey] = &[\n    {item % a.hex()},\n    {item % b.hex()},\n];\n"
        self.assertEqual(c.refused_keys(two), [a, b])
        for bad in ("", line % "OLD_KEY", line % (item % a.hex()[1:]), line % "" + line % "",
                    line % f"FirmwareKey([{'0x11, ' * 32}])", "// " + line % ""):
            with self.assertRaises(ValueError, msg=bad):
                c.refused_keys(bad)

    def test_a_list_that_leaves_the_stage_no_key_fails(self):
        a, b, other = good_key(), good_key(), good_key()
        for slots, refused, bad in (([a, b], [], False), ([a, b], [a], False), ([a, b], [b, other], False),
                                    ([a, b], [b, a], True), ([a, None], [a], True), ([None, b], [a], False),
                                    ([None, None], [a, b], False)):
            self.assertEqual(bool(c.refused_problems(slots, refused)), bad, (slots, refused))

    def test_each_refused_key_is_shown_with_its_slot_or_none(self):
        a, b, other = good_key(), good_key(), good_key()
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            c.show_keys([a, b], [b, other])
        said = [x for x in out.getvalue().splitlines() if "refuses" in x]
        self.assertEqual(len(said), 2)
        self.assertIn(f"{release_key.fingerprint(b)}, slot 1", said[0])
        self.assertIn(f"{release_key.fingerprint(other)}, in NO slot", said[1])


if __name__ == "__main__":
    unittest.main()
