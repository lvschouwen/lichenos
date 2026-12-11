"""The update fixtures (#861): each damaged manifest differs from the good one in the one way its name says."""
import hashlib
import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import make_update_fixtures as m  # noqa: E402
import sign_update  # noqa: E402
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey  # noqa: E402

SEED = bytes([7]) * 32
P4, C6, STAGE = b"p" * 100, b"c" * 50, b"s" * 20


def files():
    return m.build(SEED, 1, 5, 2, P4, C6, STAGE)


def verifies(blob, seed=SEED):
    pk = Ed25519PrivateKey.from_private_bytes(seed).public_key()
    try:
        pk.verify(blob[124:188], sign_update.DOMAIN + blob[:124])
        return True
    except Exception:  # noqa: BLE001
        return False


class Fixtures(unittest.TestCase):
    def test_the_good_manifest_verifies_and_the_damaged_ones_are_named(self):
        f = files()
        assert len(f["good.bin"]) == 188 and verifies(f["good.bin"])
        assert not verifies(f["bad-signature.bin"]) and not verifies(f["bad-manifest.bin"])
        assert not verifies(f["wrong-key.bin"])
        assert len(f["truncated.bin"]) < 124
        # signed by the right key, but old, or naming bytes the upload does not have
        assert verifies(f["old-version.bin"]) and f["old-version.bin"][8:12] == bytes(4)
        assert verifies(f["hash-mismatch.bin"])
        assert f["hash-mismatch.bin"][20:52] != f["good.bin"][20:52]
        assert f["hash-mismatch.bin"][20:52] != hashlib.sha256(P4).digest()

    def test_the_python_signer_and_the_fixture_builder_agree(self):
        good = files()["good.bin"]
        assert good[:124] == m.manifest(1, 2, 5, 0, P4, C6, STAGE)
        assert good[:4] == b"LSUM" and good[4:6] == bytes([1, 1])


class VersionRecord(unittest.TestCase):
    REC = b"lichen-fw-ver-v1" + (7).to_bytes(4, "little") + ((~7) & 0xFFFFFFFF).to_bytes(4, "little")

    def test_the_signer_reads_the_version_the_kernel_carries(self):
        self.assertEqual(sign_update.find_version(b"\0" * 50 + self.REC + b"\1" * 9), 7)
        for bad in (b"no record", self.REC + self.REC, b"lichen-fw-ver-v1" + bytes(8)):
            with self.assertRaises(ValueError):
                sign_update.find_version(bad)

    def test_a_wrong_version_fixture_signs_another_version_than_the_image(self):
        f = files()
        self.assertEqual(f["wrong-version.bin"][8:12], (6).to_bytes(4, "little"))
        self.assertTrue(verifies(f["wrong-version.bin"]))


if __name__ == "__main__":
    unittest.main()
