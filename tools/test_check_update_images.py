import os
import tempfile
import unittest

import check_update_images as c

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
        files = {"kernel.bin": b"x", "kernel-sys-dev.bin": KEY, "kernel-sys-dev-prod.bin": rec(1),
                 "kernel-display-bench.bin": b"nothing"}
        self.assertEqual(self.run_dir(files), [])

    def test_the_dev_key_in_a_production_or_bench_image_fails(self):
        files = {"kernel.bin": KEY, "kernel-sys-dev.bin": KEY}
        self.assertEqual(self.run_dir(files), ["kernel.bin holds the development update key"])
        self.assertTrue(self.run_dir({"kernel-x.kcold.blob": KEY, "kernel-sys-dev.bin": KEY}))

    def test_a_blind_scan_fails_its_self_test(self):
        self.assertTrue(any("self-test" in p for p in self.run_dir({"kernel-sys-dev.bin": b"no key here"})))

    def test_the_version_record_must_be_one_and_equal_the_constant(self):
        for data, bad in ((b"none", True), (rec(1) + rec(1), True), (rec(2), True), (rec(1), False)):
            p = self.run_dir({"kernel-sys-dev-prod.bin": data, "kernel-sys-dev.bin": KEY})
            self.assertEqual(bool(p), bad, (data, p))

    def test_the_sources_still_name_what_the_check_reads(self):
        self.assertEqual(len(c.dev_key(open(os.path.join(c.ROOT, "kernel/src/p4up/cold.rs")).read())), 32)
        self.assertGreaterEqual(c.image_version(open(os.path.join(c.ROOT, "kcore/src/updsig.rs")).read()), 1)


if __name__ == "__main__":
    unittest.main()
