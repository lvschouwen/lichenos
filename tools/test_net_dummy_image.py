"""#865: `build.sh esp32p4 sys-dev-net-dummy` (and sys-dev-bt-dummy, #873) is the network image with the gate's dummy credentials,
whatever the caller had set."""
import os
import subprocess
import tempfile
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
# The first tool build.sh calls after its guards: it says what the build would have used and stops it there.
STUB = ('#!/bin/sh\necho "file=${LICHEN_WIFI_FILE:-none} out=${LICHEN_WIFI_OUT:-none} c6=${LICHEN_C6_MANIFEST:-none}" >&2\n'
        'echo "v6only=${LICHEN_NET_V6_ONLY:-no}" >&2\n'
        'echo "kernel=[${KERNEL_RUSTFLAGS:-}${KERNEL_CARGO_CFG:-}${KERNEL_TARGET_DIR:-}]" >&2\n'
        'exit 1\n')


def build(*args, **variables):
    with tempfile.TemporaryDirectory() as tmp:
        stub = os.path.join(tmp, "rustc")
        with open(stub, "w") as f:
            f.write(STUB)
        os.chmod(stub, 0o755)
        env = {k: v for k, v in os.environ.items() if not k.startswith("LICHEN_")}
        env.update(variables, PATH=tmp + os.pathsep + env["PATH"], LICHEN_LOCK_DIR=tmp, LICHEN_RAM_GUARDED="1",
                   LICHEN_MIN_DISK_MB="0", LICHEN_MIN_MEM_MB="0")
        return subprocess.run(["./build.sh", *args], cwd=ROOT, env=env, capture_output=True, text=True, timeout=60)


class NetDummy(unittest.TestCase):
    def test_the_word_uses_the_dummy_and_builds_in_place(self):
        dummy = os.path.join(ROOT, "tools", "tests", "wifi-gate-dummy")
        c6 = os.path.join(ROOT, "tools", "tests", "c6-gate-manifest")
        self.assertTrue(os.path.exists(dummy) and os.path.exists(c6))
        words = {"sys-dev-net-dummy": "no", "sys-dev-bt-dummy": "no", "sys-dev-net-v6only-dummy": "1"}
        for variables in ({}, {"LICHEN_WIFI_FILE": "/some/real/file", "LICHEN_WIFI_OUT": "/some/folder", "LICHEN_NET_V6_ONLY": "1"}):
            for word, v6only in words.items():
                r = build("esp32p4", word, **variables)
                self.assertIn(f"file={dummy} out=none c6={c6}\nv6only={v6only}\n", r.stderr)
                self.assertNotEqual(r.returncode, 0)

    def test_the_word_takes_the_callers_radio_chip_image(self):
        r = build("esp32p4", "sys-dev-net-dummy", LICHEN_C6_MANIFEST="/some/c6.man")
        self.assertIn("out=none c6=/some/c6.man", r.stderr)

    def test_the_other_images_keep_what_the_caller_set(self):
        r = build("esp32p4", "sys-dev-net", LICHEN_WIFI_FILE="/some/real/file", LICHEN_WIFI_OUT="/some/folder")
        self.assertIn("file=/some/real/file out=/some/folder c6=none", r.stderr)

    def test_kernel_settings_of_the_callers_shell_reach_no_image(self):
        r = build("esp32p4", "prod", KERNEL_RUSTFLAGS="-Cx", KERNEL_CARGO_CFG="--config=x", KERNEL_TARGET_DIR="/x")
        self.assertIn("kernel=[]", r.stderr)


if __name__ == "__main__":
    unittest.main()
