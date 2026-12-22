"""#863, #944: the two Home bench variants (LICHEN_HOME_SPEED, LICHEN_HOME_REDRAW_LOG) reach only the bench images that
carry Home. A variable left in the shell never reaches the gate or a prod image."""
import os
import subprocess
import tempfile
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
NAMES = ("LICHEN_HOME_SPEED", "LICHEN_HOME_REDRAW_LOG")


def run(cmd, name):
    with tempfile.TemporaryDirectory() as lock:
        env = {k: v for k, v in os.environ.items() if k not in NAMES + ("LICHEN_HEAVY_TOKEN", "LICHEN_PREFLIGHT")}
        # were the refusal missing, the disk preflight stops the run before it builds anything
        env.update({name: "1", "LICHEN_LOCK_DIR": lock, "LICHEN_MIN_DISK_MB": "999999999", "LICHEN_CHECK_FORCE": "1"})
        return subprocess.run(cmd, cwd=ROOT, env=env, capture_output=True, text=True, timeout=60)


class HomeVariantEnv(unittest.TestCase):
    def test_build_sh_refuses_them_for_every_image_but_the_bench_ones(self):
        for args in ([], ["prod"], ["links"], ["wifi-bench"], ["sys-home"]):
            for name in NAMES:
                with self.subTest(args=args, name=name):
                    r = run(["./build.sh", "esp32p4", *args], name)
                    self.assertEqual(r.returncode, 2, r.stderr)
                    self.assertIn(f"{name} is only for", r.stderr)

    def test_check_sh_refuses_them(self):
        for name in NAMES:
            with self.subTest(name=name):
                r = run(["./check.sh"], name)
                self.assertNotEqual(r.returncode, 0)
                self.assertIn(f"unset {name}", r.stderr)


if __name__ == "__main__":
    unittest.main()
