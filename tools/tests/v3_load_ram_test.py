#!/usr/bin/env python3
"""Host test (#614): tools/v3-load-ram.sh refuses images that touch flash or leave the RAM window, refuses while main
holds the bench or another run holds the lock, and passes a RAM-only image on to badge.sh load-ram (a stub here).
Fixtures are built in memory: a tiny ELF32 with program headers and an esptool image."""
import os
import re
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import unittest

# A pre-push hook exports GIT_DIR and friends, and `git -C` does not override them: clear them so the temp repos
# below can never be the real one (#671).
for _v in list(os.environ):
    if _v in ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES",
              "GIT_COMMON_DIR", "GIT_PREFIX", "GIT_QUARANTINE_PATH", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT") \
            or _v.startswith(("GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_")):
        del os.environ[_v]

TOOLS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
RAM = 0x4FF10000
FLASH = 0x42000000


def elf(segs):
    """segs: (vaddr, filesz, memsz); data is zero-filled."""
    phoff, phsize = 52, 32
    data_off = phoff + phsize * len(segs)
    hdr = b"\x7fELF" + bytes([1, 1, 1]) + bytes(9) + struct.pack("<HHIIIIIHHHHHH", 2, 243, 1, RAM, phoff, 0, 0, 52, 32, len(segs), 40, 0, 0)
    ph, body = b"", b""
    for va, fsz, msz in segs:
        ph += struct.pack("<IIIIIIII", 1, data_off + len(body), va, va, fsz, msz, 7, 4)
        body += bytes(fsz)
    return hdr + ph + body


def image(segs, entry=RAM):
    out = struct.pack("<BBBBI", 0xE9, len(segs), 2, 0x20, entry) + bytes(16)
    for addr, size in segs:
        out += struct.pack("<II", addr, size) + bytes(size)
    return out


class WrapperTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.tmp)
        tools = os.path.join(self.tmp, "tools")
        os.mkdir(tools)
        subprocess.run(["git", "init", "-q", self.tmp], check=True)  # the wrapper finds its checkout through git
        for f in ("v3-load-ram.sh", "v3_load_ram_check.py"):
            shutil.copy(os.path.join(TOOLS, f), tools)
        os.mkdir(os.path.join(self.tmp, "kernel"))  # the bound is read from the linker script (#800)
        shutil.copy(os.path.join(TOOLS, "..", "kernel", "link-esp32p4.ld"), os.path.join(self.tmp, "kernel"))
        self.record = os.path.join(self.tmp, "badge-args")
        self.write_exec(os.path.join(tools, "badge.sh"), f'#!/bin/sh\necho "$@" > "{self.record}"\ncp "$3" "{self.tmp}/seen"\n'
                        f'printf %s "$BADGE_EXTRA_PORTS" > "{self.tmp}/extra"\n'
                        f'env > "{self.tmp}/env"\n')
        self.good_bin = os.path.join(self.tmp, "good.bin")
        self.put(self.good_bin, image([(RAM, 64)]))
        # stand-in for the elf-to-image converter: always yields the good image, and says it ran
        stub = os.path.join(self.tmp, ".local", "bin")  # the wrapper's fixed PATH ends in $HOME/.local/bin
        os.makedirs(stub)
        self.write_exec(os.path.join(stub, "esptool"), f'#!/bin/sh\ncp "{self.good_bin}" "$5"\ntouch "{self.tmp}/converted"\n')
        self.env = dict(os.environ, HOME=self.tmp, BADGE_PORT="/dev/ttyACM7", XDG_CONFIG_HOME=self.tmp,
                        BADGE_HOST="flashhost", BADGE_VENV="/evil")

    def write_exec(self, path, text):
        with open(path, "w") as f:
            f.write(text)
        os.chmod(path, os.stat(path).st_mode | stat.S_IXUSR)

    def put(self, path, data):
        with open(path, "wb") as f:
            f.write(data)
        return path

    def run_wrapper(self, *args):
        r = subprocess.run(["bash", os.path.join(self.tmp, "tools", "v3-load-ram.sh"), *args], env=self.env,
                           capture_output=True, text=True, timeout=30)
        return r.returncode, r.stderr

    def called(self):
        return os.path.exists(self.record)

    def refused(self, path, why):
        rc, err = self.run_wrapper(path)
        self.assertEqual(rc, 1, err)
        self.assertIn(why, err)
        self.assertFalse(self.called())

    def test_flash_segment_elf_refused(self):
        self.refused(self.put(f"{self.tmp}/a.elf", elf([(RAM, 64, 64), (FLASH, 64, 64)])), "flash-mapped")

    def test_flash_segment_bin_refused(self):
        self.refused(self.put(f"{self.tmp}/a.bin", image([(FLASH, 64)])), "flash-mapped")

    def test_high_flash_alias_refused(self):
        self.refused(self.put(f"{self.tmp}/a.bin", image([(0x80000000, 64)])), "flash-mapped")

    def test_too_big_refused(self):
        self.refused(self.put(f"{self.tmp}/a.bin", image([(RAM, 0x30000)])), "outside the loaded window")

    def test_too_big_elf_refused(self):
        self.refused(self.put(f"{self.tmp}/a.elf", elf([(RAM, 0x30000, 0x30000)])), "outside the loaded window")

    def test_low_window_images_accepted(self):
        # #740: kernels load from 0x4FF01000 and probe-low loads a pattern over 0x4FF00000..0x4FF10000
        for base in (0x4FF00000, 0x4FF01000):
            with self.subTest(base=hex(base)):
                path = self.put(f"{self.tmp}/low-{base:x}.bin", image([(base, 0x1000)], entry=base))
                rc, err = self.run_wrapper(path)
                self.assertEqual(rc, 0, err)

    def test_intact_bound_is_the_linker_constant(self):
        # #800: the ROM download corrupts what it loads past __map_ram_intact; one byte over is refused, the bound itself passes
        with open(os.path.join(TOOLS, "..", "kernel", "link-esp32p4.ld")) as f:
            ld = f.read()
        bound = int(re.search(r"^__map_ram_intact\s*=\s*(0x[0-9A-Fa-f]+);", ld, re.M).group(1), 16)
        self.assertEqual(bound, 0x4FF38FC0)
        ok = self.put(f"{self.tmp}/at.bin", image([(0x4FF01000, bound - 0x4FF01000)], entry=0x4FF01000))
        self.assertEqual(self.run_wrapper(ok)[0], 0)

    def test_one_byte_over_the_intact_bound_refused(self):
        bound = 0x4FF38FC0
        over = self.put(f"{self.tmp}/over.bin", image([(0x4FF01000, bound - 0x4FF01000 + 1)], entry=0x4FF01000))
        self.refused(over, "outside the loaded window")

    def test_min_headroom_flag(self):
        # #827: an ELF ending less than the floor below the intact bound fails the headroom check, one ending exactly at it passes
        chk = os.path.join(TOOLS, "v3_load_ram_check.py")
        bound = 0x4FF38FC0

        def run(end):
            f = self.put(f"{self.tmp}/h.elf", elf([(0x4FF01000, end - 0x4FF01000, end - 0x4FF01000)]))
            return subprocess.run([sys.executable, "-I", chk, f, "--min-headroom", "1024"], capture_output=True, text=True)

        self.assertEqual(run(bound - 1024).returncode, 0)
        r = run(bound - 1023)
        self.assertEqual(r.returncode, 1)
        self.assertIn("want >= 1024 B", r.stderr)

    def test_the_prod_slot_kernel_is_refused_as_a_ram_image(self):
        # #803: prod's table names the gfx service, the service start path stays in, and the image ends at 0x4FF397C8, past
        # the bound: prod is slot-booted only (services run from a slot anyway)
        prod = self.put(f"{self.tmp}/prod.bin", image([(0x4FF01000, 0x4FF397C8 - 0x4FF01000)], entry=0x4FF01000))
        self.refused(prod, "outside the loaded window")

    def test_window_end_still_refused(self):
        self.refused(self.put(f"{self.tmp}/a.bin", image([(0x4FF3AF00, 0x200)], entry=0x4FF3AF00)),
                     "outside the loaded window")

    def test_bss_outside_l2mem_refused(self):
        self.refused(self.put(f"{self.tmp}/a.elf", elf([(RAM, 64, 0x200000)])), "outside L2MEM")

    def test_bss_above_load_window_accepted(self):
        elf_path = self.put(f"{self.tmp}/a.elf", elf([(RAM, 64, 64), (0x4FF40000, 0, 0x1000)]))
        self.assertEqual(self.run_wrapper(elf_path)[0], 0)

    def test_entry_outside_refused(self):
        self.refused(self.put(f"{self.tmp}/a.bin", image([(RAM, 64)], entry=FLASH)), "entry")

    def test_garbage_refused(self):
        self.refused(self.put(f"{self.tmp}/a.bin", b"hello"), "not an ELF")

    def test_ram_bin_accepted(self):
        rc, err = self.run_wrapper(self.good_bin)
        self.assertEqual(rc, 0, err)
        with open(self.record) as f:
            args = f.read().split()
        self.assertEqual(args[:2], ["load-ram", "/dev/ttyACM7"])
        self.assertEqual(args[3:], ["--baud", "460800", "--timeout", "20"])

    def test_ram_elf_converted_and_accepted(self):
        rc, err = self.run_wrapper(self.put(f"{self.tmp}/a.elf", elf([(RAM, 64, 64)])), "--follow", "--timeout", "5")
        self.assertEqual(rc, 0, err)
        self.assertTrue(os.path.exists(f"{self.tmp}/converted"))
        with open(self.record) as f:
            args = f.read().split()
        self.assertEqual(args[-3:], ["--timeout", "5", "--follow"])

    def test_copy_is_what_gets_checked_and_passed_on(self):
        rc, err = self.run_wrapper(self.good_bin)
        self.assertEqual(rc, 0, err)
        with open(self.record) as f:
            sent = f.read().split()[2]
        self.assertNotEqual(sent, self.good_bin)  # a private copy, not the caller's file
        self.assertIn("v3-load-ram.", sent)
        with open(f"{self.tmp}/seen", "rb") as f, open(self.good_bin, "rb") as g:
            self.assertEqual(f.read(), g.read())
        self.assertFalse(os.path.exists(sent))  # and it is gone afterwards

    def test_bad_ports_refused(self):
        for port in ["x; touch /tmp/pwned", "/dev/ttyACM0 --x", "/dev/ttyACM", "/dev/../etc/x", "$(id)", "ttyACM0",
                     "/dev/serial/by-id/a b", "/dev/serial/by-id/a;b", "/dev/ttyACM0\n"]:
            self.env["BADGE_PORT"] = port
            rc, err = self.run_wrapper(self.good_bin)
            self.assertEqual(rc, 1, port)
            self.assertIn("is not /dev/", err)
            self.assertFalse(self.called())

    def test_good_ports_accepted(self):
        for port in ["/dev/ttyACM0", "/dev/ttyUSB12", "/dev/serial/by-id/usb-Espressif_USB_JTAG:serial_debug_unit_AB-if00"]:
            self.env["BADGE_PORT"] = port
            self.assertEqual(self.run_wrapper(self.good_bin)[0], 0, port)

    def test_bench_lock_refuses(self):
        os.makedirs(f"{self.tmp}/badge-logs", exist_ok=True)
        open(f"{self.tmp}/badge-logs/bench.lock", "w").close()
        rc, err = self.run_wrapper(self.good_bin)
        self.assertEqual(rc, 1)
        self.assertIn("main holds the bench", err)
        self.assertFalse(self.called())

    def test_held_run_lock_refuses_and_is_not_stale(self):
        os.makedirs(f"{self.tmp}/badge-logs", exist_ok=True)
        holder = subprocess.Popen(["flock", f"{self.tmp}/badge-logs/v3-load-ram.lock", "sleep", "30"],
                                  start_new_session=True)
        self.addCleanup(holder.wait)
        subprocess.run(["sleep", "0.3"])
        rc, err = self.run_wrapper(self.good_bin)
        self.assertEqual(rc, 1)
        self.assertIn("another v3-load-ram run", err)
        os.killpg(holder.pid, 9)  # the sleep child holds the lock too
        holder.wait()
        self.assertEqual(self.run_wrapper(self.good_bin)[0], 0)  # a leftover lock file never blocks

    def test_no_port_refused(self):
        del self.env["BADGE_PORT"]
        rc, err = self.run_wrapper(self.good_bin)
        self.assertEqual(rc, 1)
        self.assertIn("no port", err)

    def extra(self):
        with open(f"{self.tmp}/extra") as f:
            return f.read()

    def test_port_file_port_passed_as_extra(self):
        del self.env["BADGE_PORT"]
        os.makedirs(f"{self.tmp}/why2025-badge")
        port = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0"
        with open(f"{self.tmp}/why2025-badge/port", "w") as f:
            f.write(port + "\n")
        rc, err = self.run_wrapper(self.good_bin)
        self.assertEqual(rc, 0, err)
        with open(self.record) as f:
            self.assertEqual(f.read().split()[1], port)
        self.assertEqual(self.extra(), port)

    def test_env_port_gets_no_extra_pass(self):
        self.assertEqual(self.run_wrapper(self.good_bin)[0], 0)
        self.assertEqual(self.extra(), "")

    def test_clean_env_for_badge_sh(self):
        self.assertEqual(self.run_wrapper(self.good_bin)[0], 0)
        with open(f"{self.tmp}/env") as f:
            env = dict(line.split("=", 1) for line in f.read().splitlines() if "=" in line)
        self.assertEqual(env.get("BADGE_HOST"), "flashhost")
        self.assertNotIn("BADGE_VENV", env)
        self.assertNotIn("XDG_CONFIG_HOME", env)

    def test_bad_hosts_refused(self):
        for host in ["-oProxyCommand=id", "a;b", "", "$(id)"]:
            self.env["BADGE_HOST"] = host
            rc, err = self.run_wrapper(self.good_bin)
            self.assertEqual(rc, 1, host)
            self.assertIn("plain host name", err)
            self.assertFalse(self.called())

    def test_host_from_file(self):
        del self.env["BADGE_HOST"]
        os.makedirs(f"{self.tmp}/.config/why2025-badge")
        with open(f"{self.tmp}/.config/why2025-badge/host", "w") as f:
            f.write("-oProxyCommand=touch\n")
        self.assertEqual(self.run_wrapper(self.good_bin)[0], 1)
        with open(f"{self.tmp}/.config/why2025-badge/host", "w") as f:
            f.write("bench-pi\n")
        self.assertEqual(self.run_wrapper(self.good_bin)[0], 0)

    def test_bad_timeout(self):
        self.assertEqual(self.run_wrapper(self.good_bin, "--timeout", "0")[0], 2)
        self.assertEqual(self.run_wrapper(self.good_bin, "--timeout", "x")[0], 2)
        self.assertEqual(self.run_wrapper(self.good_bin, "--timeout", "901")[0], 2)


if __name__ == "__main__":
    sys.exit(unittest.main(verbosity=1))
