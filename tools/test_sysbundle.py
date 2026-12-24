"""Host tests for sysbundle.py (#782): synthetic system images, the table and the bundle layout."""
import hashlib
import itertools
import json
import re
import sys
import subprocess
import pathlib
import shutil
import struct
import tempfile
import unittest

import check_image as ci
import sysbundle as sb


def manifest(name="echo-svc", caps=0, services=0, heap=0, shm=0, handles=8, cpu=100, abi=2, version="0.1.0"):
    b = struct.pack("<IHIIIIIHH", sb.MANIFEST_MAGIC, 1, abi, caps, services, heap, shm, handles, cpu)
    for s in (name, version):
        b += struct.pack("<H", len(s)) + s.encode()
    return b


def elf(place=0, man=None, man_flags=0, text_off=0, data_len=0x10, data_file=0, load_off=0, core=False):
    """A minimal ELF32 RISC-V executable: one text and one data PT_LOAD of system place `place`, a manifest section, and
    the header and 1 KiB of stack that a heap in the data place is judged by (#978).
    `data_file` bytes of the data segment are loaded (from `text + 0x40 + load_off`), `data_len` is its memory size."""
    row = sb.core_place(place) if core else sb.SYS_TABLE[place]  # core: an app-window core app place (#814)
    text = sb.CACHED_BASE + row[0] + text_off
    data = sb.CACHED_BASE + row[2]
    man = manifest() if man is None else man
    ph = struct.pack("<8I", 1, 0x1000, text, text, 0x40, 0x40, 5, 4) + struct.pack("<8I", 1, 0x1040, data, text + 0x40 + load_off, data_file, data_len, 6, 4)
    names = b"\0.lichen.manifest\0.shstrtab\0.header\0.stack\0"
    hdr = struct.pack("<6I", 0x5050414C, 2, 0, data + 1024 + data_len, 0, 0)
    body_off = 52 + len(ph)
    shoff = body_off + len(man) + len(names) + len(hdr)
    shdr = bytes(40)
    shdr += struct.pack("<10I", 1, 1, man_flags, 0, body_off, len(man), 0, 0, 1, 0)
    shdr += struct.pack("<10I", 17, 3, 0, 0, body_off + len(man), len(names), 0, 0, 1, 0)
    shdr += struct.pack("<10I", names.index(b".header"), 1, 2, text, body_off + len(man) + len(names), len(hdr), 0, 0, 4, 0)
    shdr += struct.pack("<10I", names.index(b".stack"), 8, 3, data, 0, 1024, 0, 0, 16, 0)
    h = bytearray(52)
    h[:4] = b"\x7fELF"
    h[4], h[5] = 1, 1
    struct.pack_into("<HHI", h, 0x10, 2, 243, 1)
    struct.pack_into("<I", h, 0x1C, 52)
    struct.pack_into("<I", h, 0x20, shoff)
    struct.pack_into("<HHHHHH", h, 0x28, 52, 32, 2, 40, 5, 2)
    return bytes(h) + ph + man + names + hdr + shdr


def mkdtemp():
    """A temp dir removed when the module's tests end (#820)."""
    d = tempfile.mkdtemp()
    unittest.addModuleCleanup(shutil.rmtree, d, True)
    return d


def spec_dir(images):
    d = pathlib.Path(mkdtemp())
    entries = []
    for i, (name, blob, extra) in enumerate(images):
        (d / f"{name}.elf").write_bytes(blob)
        e = dict(elf=f"{name}.elf", role="service", service=6 + i, window="system", place=i, restart="backoff")
        e.update(extra)
        entries.append(e)
    (d / "spec.json").write_text(json.dumps(dict(images=entries)))
    return d


class Tables(unittest.TestCase):
    def two(self):
        return spec_dir([("a", elf(0, manifest("echo-svc", caps=3, services=0x28, heap=0x1000, shm=0x2000, handles=9, cpu=250)), {}),
                         ("b", elf(1, manifest("rogue-svc")), {})])

    def test_the_prod_table_is_a_header_with_no_entries(self):
        self.assertEqual(sb.table_bytes([]), b"LSIT" + struct.pack("<HHHH", 1, 0, 84, 0))

    def test_entries_have_the_fields_of_kcore_sysimg(self):
        d = self.two()
        imgs = sb.load_images(d / "spec.json", d)
        sb.layout(imgs)
        t = sb.table_bytes(imgs)
        self.assertEqual(len(t), 12 + 2 * 84)
        self.assertEqual(t[:12], b"LSIT\x01\x00\x02\x00\x54\x00\x00\x00")
        e = t[12:12 + 84]
        self.assertEqual(e[:16], b"echo-svc" + bytes(8))
        off, ln = struct.unpack_from("<II", e, 16)
        self.assertEqual((off, ln), (0x1000, len(imgs[0]["elf"])))
        self.assertEqual(e[24:56], hashlib.sha256(imgs[0]["elf"]).digest())
        self.assertEqual(struct.unpack_from("<BBH", e, 56), (1, 0, 6))  # service, place 0, id 6
        self.assertEqual(struct.unpack_from("<IIIIHH", e, 60), (3, 0x28, 0x1000, 0x2000, 9, 250))  # the manifest's own
        self.assertEqual(struct.unpack_from("<BBH", e, 80), (1, 1, 0))  # backoff, system window
        self.assertEqual(struct.unpack_from("<I", t, 12 + 84 + 16)[0], 0x1000 + 0x1000)  # the next image after the first's block

    def test_home_is_a_core_app_at_app_place_0_with_the_manifest_it_declares(self):
        # #805: role 0 (core app), no service id, app window, place 0; the limits are the manifest's own
        d = spec_dir([("home", elf(0, core=True, man=manifest("Home", caps=0x100, services=0x3E, heap=8 * 1024, shm=1152 * 1024, handles=16, cpu=200)), {})])
        s = json.loads((d / "spec.json").read_text())
        s["images"][0].update(role="coreapp", restart="never", window="app")
        s["images"][0].pop("service", None)
        (d / "spec.json").write_text(json.dumps(s))
        imgs = sb.load_images(d / "spec.json", d)
        sb.layout(imgs)
        e = sb.table_bytes(imgs)[12:]
        self.assertEqual(e[:16], b"Home" + bytes(12))
        self.assertEqual(struct.unpack_from("<BBH", e, 56), (0, 0, 0))  # core app, app place 0, no service
        self.assertEqual(struct.unpack_from("<IIIIHH", e, 60), (0x100, 0x3E, 8 * 1024, 1152 * 1024, 16, 200))
        self.assertEqual(struct.unpack_from("<BBH", e, 80), (0, 0, 0))  # never restarted, app window (#814)

    def test_the_committed_home_spec_names_the_core_app_at_app_place_0(self):
        spec = json.loads((pathlib.Path(__file__).resolve().parent.parent / "apps" / "sys-home.json").read_text())
        self.assertEqual(spec["images"], [{"elf": "sys-lichen-home-app.elf", "role": "coreapp", "window": "app",
                                           "place": 0, "restart": "never"}])

    def test_a_core_app_belongs_in_the_app_window_and_a_service_in_the_system_window(self):
        # #814: the system window is services only; a core app takes one of the app window's places 0-2
        d = spec_dir([("a", elf(0, manifest("echo-svc")), dict(role="coreapp", restart="never", service=0))])
        with self.assertRaises(sb.PackError):
            sb.load_images(d / "spec.json", d)
        d = spec_dir([("a", elf(0, core=True), dict(window="app"))])  # a service in the app window
        with self.assertRaises(sb.PackError):
            sb.load_images(d / "spec.json", d)
        d = spec_dir([("a", elf(0, core=True), dict(role="coreapp", restart="never", window="app", place=4))])  # past the places
        with self.assertRaises(sb.PackError):
            sb.load_images(d / "spec.json", d)

    def test_no_more_services_than_the_kernel_has_process_indices(self):
        # #874: kcore SysTable::parse refuses the whole table, so the image would boot without any service
        root = pathlib.Path(__file__).resolve().parent.parent
        slots = re.search(r"pub const SERVICE_SLOTS: usize = (\d+);", (root / "kcore/src/procman.rs").read_text())
        self.assertEqual(int(slots.group(1)), sb.SERVICE_SLOTS)

        def load(n):
            d = spec_dir([(f"s{i}", elf(i, manifest(f"s{i}-svc")), dict(place=i, service=i + 1)) for i in range(n)])
            return sb.load_images(d / "spec.json", d)

        self.assertEqual(len(load(sb.SERVICE_SLOTS)), sb.SERVICE_SLOTS)
        with self.assertRaisesRegex(sb.PackError, "process indices"):
            load(sb.SERVICE_SLOTS + 1)

    def test_no_two_images_share_what_the_kernel_tells_them_apart_by(self):
        # #874: SysTable::parse answers Duplicate for the whole table. (name, system place, service id) of two services
        def load(a, b):
            d = spec_dir([(f"f{i}", elf(place, manifest(name)), dict(place=place, service=service))
                          for i, (name, place, service) in enumerate((a, b))])
            return sb.load_images(d / "spec.json", d)

        self.assertEqual(len(load(("a-svc", 0, 6), ("b-svc", 1, 7))), 2)
        for b, what in ((("b-svc", 0, 7), "system place 0"), (("b-svc", 1, 6), "service id 6"), (("a-svc", 1, 7), "the name a-svc")):
            with self.assertRaisesRegex(sb.PackError, what):
                load(("a-svc", 0, 6), b)

        def app(place, name):
            return (f"c{name}", elf(place, manifest(name), core=True), dict(role="coreapp", restart="never", window="app", place=place, service=0))

        d = spec_dir([("s", elf(0, manifest("same")), {}), app(0, "same")])  # a service and a core app
        with self.assertRaisesRegex(sb.PackError, "the name same"):
            sb.load_images(d / "spec.json", d)
        d = spec_dir([("s", elf(0, manifest("a-svc")), {}), app(0, "Home")])  # place 0 of either window
        self.assertEqual(len(sb.load_images(d / "spec.json", d)), 2)

    def test_core_apps_take_their_table_place_and_no_more_than_five(self):
        # kcore SysTable::parse (#814): the n-th core app is linked for app place n
        count = itertools.count()

        def core(place):
            n = next(count)
            return (f"c{n}", elf(place, manifest(f"app{n}"), core=True), dict(role="coreapp", restart="never", window="app", place=place))

        def load(images):
            d = spec_dir(images)
            s = json.loads((d / "spec.json").read_text())
            for e in s["images"]:
                e.pop("service", None)
            (d / "spec.json").write_text(json.dumps(s))
            return sb.load_images(d / "spec.json", d)

        load([core(0), core(1)])
        with self.assertRaises(sb.PackError):
            load([core(1)])  # the first core app is not at place 1
        with self.assertRaises(sb.PackError):
            load([core(1), core(0)])  # table order is the ordinal
        load([core(p) for p in sb.CORE_PLACE_LIST])  # those from Status on share place 2
        spec = [core(p) for p in sb.CORE_PLACE_LIST] + [core(0)]
        with self.assertRaises(sb.PackError):
            load(spec)

    def test_it_is_deterministic(self):
        d = self.two()
        a = sb.slot_image(b"\xe9" * 100, sb.load_images(d / "spec.json", d))
        b = sb.slot_image(b"\xe9" * 100, sb.load_images(d / "spec.json", d))
        self.assertEqual(a, b)

    def test_a_service_needs_an_id_and_a_core_app_none(self):
        d = spec_dir([("a", elf(0), {})])
        s = json.loads((d / "spec.json").read_text())
        s["images"][0]["role"] = "coreapp"
        (d / "spec.json").write_text(json.dumps(s))
        with self.assertRaises(sb.PackError):
            sb.load_images(d / "spec.json", d)


class HealthGate(unittest.TestCase):
    """#791: a table with a Service entry needs the health gate in its image; the empty table needs none."""

    def kernel(self, table, extra=b""):
        return b"\xe9" + bytes(50) + table + bytes(20) + extra

    def table(self, role):
        d = spec_dir([("a", elf(0, core=role == "coreapp"), {})])
        s = json.loads((d / "spec.json").read_text())
        if role == "coreapp":
            s["images"][0].update(role="coreapp", service=0, window="app")
        (d / "spec.json").write_text(json.dumps(s))
        imgs = sb.load_images(d / "spec.json", d)
        sb.layout(imgs)
        return sb.table_bytes(imgs)

    def check(self, image, name="k.bin"):
        p = pathlib.Path(mkdtemp()) / name
        p.write_bytes(image)
        return sb.main(["x", "check-prod-image", str(p)]), sb.main(["x", "gate-image", str(p)])

    def test_a_service_table_without_the_gate_fails(self):
        self.assertEqual(self.check(self.kernel(self.table("service")))[0], 1)

    def test_a_service_table_with_the_gate_passes(self):
        k = self.kernel(self.table("service"), sb.GATE_TEXT)
        self.assertEqual(self.check(k), (0, 0))

    def test_an_empty_or_core_app_table_needs_no_gate_but_the_prod_kernel_must_have_it(self):
        for t in (sb.table_bytes([]), self.table("coreapp")):
            self.assertEqual(self.check(self.kernel(t)), (0, 1))  # fine as a table, but gate-image refuses it
            self.assertEqual(self.check(self.kernel(t, sb.GATE_TEXT)), (0, 0))

    def test_the_prod_table_generator_no_longer_refuses_services(self):
        d = spec_dir([("a", elf(0), {})])
        self.assertEqual(sb.main(["x", "table", str(d / "spec.json"), str(d), str(d / "t.bin")]), 0)


class ProdBundle(unittest.TestCase):
    """#803, #787, #630: the prod system bundle is gfx-svc, fs-svc and Home, pinned; its table needs the health gate."""

    ROOT = pathlib.Path(__file__).resolve().parent.parent
    SPEC = ROOT / "apps" / "sys-prod.json"

    def spec(self):
        return json.loads(self.SPEC.read_text())

    def test_the_prod_bundle_is_the_gfx_and_fs_services_then_the_core_apps(self):
        self.assertEqual(
            self.spec()["images"],
            [
                dict(elf="sys-gfx-svc.elf", role="service", service=4, window="system", place=1, restart="backoff"),
                dict(elf="sys-fs-svc.elf", role="service", service=3, window="system", place=0, restart="backoff"),
                # #773: random bytes for apps, the only process that reads the kernel's entropy source
                dict(elf="sys-rng-svc.elf", role="service", service=10, window="system", place=2, restart="backoff"),
                # #770: sockets and DNS over the C6's Ethernet channel, system place 5 (128 KiB text) and a heap block
                dict(elf="sys-net-svc.elf", role="service", service=11, window="system", place=5, restart="backoff"),
                # #874: sound for the app in front, system place 3 (16 KiB text) and a heap block
                dict(elf="sys-audio-svc.elf", role="service", service=12, window="system", place=3, restart="backoff"),
                dict(elf="sys-lichen-home-app.elf", role="coreapp", window="app", place=0, restart="never"),
                # #822: the core apps in procman::CORE_APPS order (home 0, settings 1, the others share 2)
                dict(elf="sys-lichen-settings-app.elf", role="coreapp", window="app", place=1, restart="never"),
                dict(elf="sys-lichen-status-app.elf", role="coreapp", window="app", place=2, restart="never"),
                # #640: the Updater, launch-only like the others
                dict(elf="sys-lichen-updater-app.elf", role="coreapp", window="app", place=2, restart="never"),
                # #864: Apps (install, installed apps, publishers)
                dict(elf="sys-lichen-apps-app.elf", role="coreapp", window="app", place=2, restart="never"),
                # #863: Wi-Fi (scan, join, saved networks) left Settings
                dict(elf="sys-lichen-wifi-app.elf", role="coreapp", window="app", place=2, restart="never"),
                # #863: Files (browse, view, delete) too
                dict(elf="sys-lichen-files-app.elf", role="coreapp", window="app", place=2, restart="never"),
                # #863: Logs (the kernel log history, read-only)
                dict(elf="sys-lichen-logs-app.elf", role="coreapp", window="app", place=2, restart="never"),
                dict(elf="sys-lichen-notices-app.elf", role="coreapp", window="app", place=2, restart="never"),
            ],
        )

    def test_the_names_build_sh_links_are_the_specs_own(self):
        r = subprocess.run([sys.executable, "-I", str(self.ROOT / "tools" / "sysbundle.py"), "names", str(self.SPEC)],
                           capture_output=True, text=True, check=True)
        self.assertEqual([f"sys-{n}.elf" for n in r.stdout.split()], [e["elf"] for e in self.spec()["images"]])

    def test_the_gfx_service_id_is_the_abis(self):
        import re
        abi = (self.ROOT / "abi" / "src" / "svc" / "mod.rs").read_text()
        self.assertEqual(int(re.search(r"pub const GFX: u16 = (\d+);", abi).group(1)), self.spec()["images"][0]["service"])

    def test_no_stand_in_is_in_the_prod_spec(self):
        names = [e["elf"] for e in self.spec()["images"]]
        self.assertFalse([n for n in names if "echo" in n or "rogue" in n], names)

    def table(self):
        d = pathlib.Path(mkdtemp())
        for e, name in zip(self.spec()["images"], ("gfx-svc", "fs-svc", "rng-svc", "net-svc", "audio-svc", "Home", "Settings", "Status", "Updater", "Apps", "Wi-Fi", "Files", "Logs", "Notices")):
            (d / e["elf"]).write_bytes(elf(e["place"], manifest(name), core=e["window"] == "app"))
        (d / "spec.json").write_text(json.dumps(self.spec()))
        imgs = sb.load_images(d / "spec.json", d)
        sb.layout(imgs)
        return sb.table_bytes(imgs), d

    def test_the_generator_accepts_the_prod_spec_and_the_table_has_the_service_then_the_core_app(self):
        t, _ = self.table()
        self.assertEqual(sb.table_roles(t), [1] * 5 + [0] * 9)
        self.assertEqual(t[12:16], b"gfx-")
        self.assertEqual(t[96:100], b"fs-s")
        self.assertEqual(t[180:184], b"rng-")
        self.assertEqual(t[264:268], b"net-")
        self.assertEqual(t[348:352], b"audi")
        self.assertEqual(t[432:436], b"Home")

    def test_a_prod_image_with_that_table_needs_the_gate(self):
        t, d = self.table()
        kernel = b"\xe9" + bytes(50) + t + bytes(20)
        for body, want in ((kernel, 1), (kernel + sb.GATE_TEXT, 0)):
            (d / "k.bin").write_bytes(body)
            self.assertEqual(sb.main(["x", "check-prod-image", str(d / "k.bin")]), want)


class Embedded(unittest.TestCase):
    """M1: the lock reads the table inside the kernel image, whatever side file or names say."""

    def kernel(self, table, extra=b""):
        return b"\xe9" + bytes(50) + table + bytes(20) + extra

    def test_a_service_table_inside_an_image_fails_and_the_empty_one_passes(self):
        d = spec_dir([("a", elf(0), {})])
        imgs = sb.load_images(d / "spec.json", d)
        sb.layout(imgs)
        bad, good = sb.table_bytes(imgs), sb.table_bytes([])
        (d / "bad.bin").write_bytes(self.kernel(bad))
        (d / "good.bin").write_bytes(self.kernel(good))
        self.assertEqual(sb.main(["x", "check-prod-image", str(d / "bad.bin")]), 1)
        self.assertEqual(sb.main(["x", "check-prod-image", str(d / "good.bin")]), 0)
        self.assertEqual(sb.main(["x", "check-prod-image", str(d / "good.bin"), str(d / "bad.bin")]), 1)

    def test_none_or_two_tables_in_an_image_fail(self):
        d = pathlib.Path(mkdtemp())
        t = sb.table_bytes([])
        (d / "none.bin").write_bytes(b"\xe9" * 100)
        (d / "two.bin").write_bytes(self.kernel(t, t))
        self.assertEqual(sb.main(["x", "check-prod-image", str(d / "none.bin")]), 1)
        self.assertEqual(sb.main(["x", "check-prod-image", str(d / "two.bin")]), 1)


class Malformed(unittest.TestCase):
    """L4: a cut or odd ELF is a clear error, not a traceback."""

    def test_truncated_and_inverted_segments_are_refused(self):
        whole = elf(0)
        for cut in (60, 100, len(whole) - 30):
            d = spec_dir([("a", whole[:cut], {})])
            self.assertEqual(sb.main(["x", "table", str(d / "spec.json"), str(d), str(d / "t.bin")]), 1, cut)
        bad = bytearray(whole)
        struct.pack_into("<I", bad, 52 + 16, 0x80)  # first segment: filesz 0x80 > memsz 0x40
        d = spec_dir([("a", bytes(bad), {})])
        with self.assertRaises(sb.PackError):
            sb.load_images(d / "spec.json", d)


class Slot(unittest.TestCase):
    def test_layout_and_header(self):
        d = spec_dir([("a", elf(0), {}), ("b", elf(1, manifest("rogue-svc")), {})])
        imgs = sb.load_images(d / "spec.json", d)
        k = b"\xe9" + bytes(99)
        s = sb.slot_image(k, imgs)
        self.assertEqual(s[:100], k)
        self.assertTrue(set(s[100:sb.BUNDLE_OFFSET]) == {0xFF})
        total = 0x1000 + 0x1000 * 2 * (-(-len(imgs[0]["elf"]) // 0x1000))
        self.assertEqual(s[sb.BUNDLE_OFFSET:sb.BUNDLE_OFFSET + 12], b"LSYB" + struct.pack("<HHI", 1, 2, total))
        self.assertEqual(len(s), sb.BUNDLE_OFFSET + total)
        self.assertTrue(set(s[sb.BUNDLE_OFFSET + 12:sb.BUNDLE_OFFSET + 0x1000]) == {0xFF})
        for im in imgs:  # each image sits at its table offset, intact
            at = sb.BUNDLE_OFFSET + im["offset"]
            self.assertEqual(s[at:at + len(im["elf"])], im["elf"])

    def test_the_prod_slot_image_is_the_kernel_alone(self):
        self.assertEqual(sb.slot_image(b"\xe9" * 10, []), b"\xe9" * 10)

    def test_a_kernel_past_its_room_is_refused(self):
        with self.assertRaises(sb.PackError):
            sb.slot_image(bytes(sb.KCOLD_SLOT_OFFSET + 1), [])
        sb.slot_image(bytes(sb.KCOLD_SLOT_OFFSET), [])

    def test_a_bundle_past_the_slot_is_refused(self):
        big = elf(0) + bytes(sb.SLOT_SIZE)
        d = spec_dir([("a", big, {})])
        with self.assertRaises(sb.PackError):
            sb.slot_image(b"\xe9", sb.load_images(d / "spec.json", d))

    def test_the_kernel_part_of_a_slot_image_is_still_checked_against_its_window(self):
        d = spec_dir([("a", elf(0), {})])
        k = bytes([0xE9, 1, 0, 0]) + struct.pack("<I", 0x4FF10000) + bytes(16) + struct.pack("<II", 0x4FF10000, 0x40) + bytes(0x40)
        s = sb.slot_image(k, sb.load_images(d / "spec.json", d))
        self.assertEqual(ci.check_bin_bytes(s), [])
        bad = bytes([0xE9, 1, 0, 0]) + struct.pack("<I", 0x4FF10000) + bytes(16) + struct.pack("<II", 0x4FF00000, 0x40) + bytes(0x40)
        self.assertTrue(ci.check_bin_bytes(sb.slot_image(bad, sb.load_images(d / "spec.json", d))))


class Images(unittest.TestCase):
    def refused(self, blob, **kw):
        d = spec_dir([("a", blob, kw)])
        with self.assertRaises(sb.PackError):
            sb.load_images(d / "spec.json", d)

    def test_an_image_outside_its_place_is_refused(self):
        self.refused(elf(2), place=0)  # linked for place 2, table says 0
        self.refused(elf(0, text_off=sb.SYS_TABLE[0][1]))  # starts at the end of its place
        self.refused(elf(0, data_len=0x20001))  # data past the 128 KiB data region (#782 M3, #960)

    def test_no_manifest_or_an_alloc_one_is_refused(self):
        self.refused(elf(0, man_flags=sb.SHF_ALLOC))
        self.refused(elf(0, man=b"junk"))
        self.refused(elf(0, man=manifest() + b"x"))

    def test_a_name_over_16_bytes_is_refused(self):
        self.refused(elf(0, man=manifest("a" * 17)))

    def test_the_header_the_bench_reads(self):
        # bench/src/bundle.rs holds the same bytes: magic, version 1, count 2, total 0x3000
        self.assertEqual(b"LSYB" + struct.pack("<HHI", 1, 2, 0x3000), bytes.fromhex("4c535942" "0100" "0200" "00300000"))


class Places(unittest.TestCase):
    """#789: every system place enforces its own text and data size class, at the boundary."""

    def refused(self, blob, place):
        d = spec_dir([("a", blob, dict(place=place))])
        with self.assertRaises(sb.PackError):
            sb.load_images(d / "spec.json", d)

    def accepted(self, blob, place):
        d = spec_dir([("a", blob, dict(place=place))])
        sb.load_images(d / "spec.json", d)

    def test_each_place_takes_its_own_sizes_and_refuses_one_byte_more(self):
        for i, (t_off, t_len, d_off, d_len) in enumerate(sb.SYS_TABLE):
            self.accepted(elf(i, data_len=d_len), i)  # .bss to the end of the data region
            self.refused(elf(i, data_len=d_len + 1), i)
            self.accepted(elf(i, text_off=t_len - 0x40), i)  # code to the end of the text region
            self.refused(elf(i, text_off=t_len - 0x40 + 1), i)
            self.refused(elf(i, text_off=t_len), i)
            # an image linked for the next place is refused here (another place's addresses)
            self.refused(elf((i + 1) % sb.SYS_PLACES), i)

    def test_a_load_address_past_the_text_region_is_refused(self):
        """rev-782b: `filesz and not A and B` once parsed as `A and (not B) and C`, so this passed."""
        for i, (t_off, t_len, d_off, d_len) in enumerate(sb.SYS_TABLE):
            self.accepted(elf(i, data_file=0x10), i)
            self.refused(elf(i, data_file=0x10, load_off=t_len), i)  # the initialisers are loaded past the text region
            self.refused(elf(i, data_file=0x10, load_off=t_len - 0x40 - 8), i)  # and a run that crosses its end

    def test_the_place_command_prints_the_tables_numbers(self):
        import contextlib
        import io
        for i, (t_off, t_len, d_off, d_len) in enumerate(sb.SYS_TABLE):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.assertEqual(sb.main(["x", "place", str(i)]), 0)
            self.assertEqual(out.getvalue().split(),
                             [f"{sb.CACHED_BASE + t_off:#x}", f"{sb.CACHED_BASE + d_off:#x}", f"{t_len:#x}", f"{d_len:#x}"])
        self.assertEqual(sb.main(["x", "place", str(sb.SYS_PLACES)]), 1)


class Windows(unittest.TestCase):
    """build.sh, sysbundle.py and kcore palloc.rs name one set of system places (a drift links, then fails on the badge)."""

    root = pathlib.Path(__file__).resolve().parent.parent

    def rust(self, rel, pat):
        import re
        m = re.search(pat, (self.root / rel).read_text())
        self.assertIsNotNone(m, pat)
        return [int(g.replace("_", ""), 0) for g in m.groups()]

    def test_the_staging_file_limit_is_the_kernels_and_an_oversized_elf_is_refused(self):
        """#840: an ELF past the kernel's FILE_MAX would fail every boot; the packer says so first."""
        import re
        m = re.search(r"const FILE_MAX: usize = ([0-9]+) \* 1024;", (self.root / "kernel/src/prod/svc.rs").read_text())
        self.assertEqual(int(m.group(1)) * 1024, sb.FILE_MAX)
        d = spec_dir([("a", elf(0) + b"\0" * sb.FILE_MAX, dict(place=0))])
        with self.assertRaises(sb.PackError):
            sb.load_images(d / "spec.json", d)

    def test_the_link_script_keeps_the_loaders_stack_reserve(self):
        """L6: without the ASSERT an image with .data+.bss near the region's end links and is refused only at boot."""
        ld = (self.root / "apps/sys.ld.in").read_text()
        self.assertIn("ASSERT(_heap_start <= ORIGIN(DATA) + LENGTH(DATA) - @STACK@", ld)
        build = (self.root / "build.sh").read_text()
        self.assertIn('-e "s/@STACK@/$STACK/"', build)
        self.assertEqual(self.rust("kcore/src/image.rs", r"pub const STACK_RESERVE: usize = ([0-9]+);")[0], 4096)
        self.assertIn("kcore/src/image.rs", build)

    def test_the_core_places_are_the_rust_link_places(self):
        import re
        from_rust = lambda n: int(re.search(r"pub const " + n + r": \(usize, usize\) = \((0x[0-9A-Fa-f_]+)", (self.root / "kcore/src/palloc.rs").read_text()).group(1).replace("_", ""), 0)
        self.assertEqual((from_rust("EXEC_LINK"), from_rust("DATA_LINK")), (sb.EXEC_LINK, sb.DATA_LINK))
        stride = self.rust("kcore/src/palloc.rs", r"pub const LINK_STRIDE: usize = (0x[0-9A-Fa-f_]+);")[0]
        region = self.rust("kcore/src/palloc.rs", r"pub const LINK_REGION: usize = (0x[0-9A-Fa-f_]+);")[0]
        self.assertEqual((stride, region), (sb.LINK_STRIDE, sb.LINK_REGION))
        rows = re.search(r"CORE_APPS: \[[^=]*=\s*(\[.*?\]);", (self.root / "kcore/src/procman.rs").read_text(), re.S).group(1)
        apps = re.findall(r'\("([a-z-]+)", (\d)\)', rows)
        self.assertEqual(tuple(int(p) for _, p in apps), sb.CORE_PLACE_LIST)
        # the kernel knows a started core app by its manifest's name (`core_app_at`): rename one and it is a stranger
        crates = [n.replace("-", "") for n, _ in apps]
        said = [re.search(r'^    name: "([^"]+)",$', (self.root / f"coreapps/{c}-app/src/main.rs").read_text(), re.M) for c in crates]
        self.assertEqual([m and m.group(1).lower() for m in said], [n for n, _ in apps])

    def test_the_python_table_is_the_rust_table(self):
        import re
        src = (self.root / "kcore/src/palloc.rs").read_text()
        hexn = r"(0x[0-9A-Fa-f_]+)"
        rows = re.findall(r"SysPlace \{ text: \(" + hexn + ", " + hexn + r"\), data: \(" + hexn + ", " + hexn + r"\) \},", src)
        parsed = [tuple(int(x.replace("_", ""), 0) for x in r) for r in rows]
        self.assertEqual(parsed, sb.SYS_TABLE)
        self.assertEqual(self.rust("kcore/src/palloc.rs", r"pub const SYS_TABLE: \[SysPlace; ([0-9]+)\]")[0], sb.SYS_PLACES)
        # the ranges the rows lie in (SYS_EXEC, SYS_DATA, SYS_TAIL)
        rng = lambda n: self.rust("kcore/src/palloc.rs", r"pub const " + n + r": \(usize, usize\) = \(" + hexn + ", " + hexn + r"\);")
        for t_off, t_len, d_off, d_len in sb.SYS_TABLE:
            self.assertTrue(any(w <= t_off and t_off + t_len <= w + wl for w, wl in (rng("SYS_EXEC"), rng("SYS_TAIL"))))
            self.assertTrue(rng("SYS_DATA")[0] <= d_off and d_off + d_len <= sum(rng("SYS_DATA")))

    def test_build_sh_takes_every_number_from_the_place_command(self):
        build = (self.root / "build.sh").read_text()
        self.assertIn('python3 -I tools/sysbundle.py "${PLACECMD:-place}" "$2"', build)  # place, or coreplace for a core app (#814)
        self.assertIn("python3 -I tools/sysbundle.py places", build)
        for old in ("STEXT0", "SDATA0", "SSTRIDE", "SDSTRIDE"):
            self.assertNotIn(old + "=", build)  # no second copy of the numbers in the shell


class BlobTests(unittest.TestCase):
    """#793, #734: the KCOLD blob goes between the kernel's room and the bundle, into neither."""

    def test_the_blob_follows_the_kernel_at_its_offset(self):
        slot = b"\xE9" * 100
        out = sb.with_blob(slot, b"B" * 300)
        self.assertEqual(out[:100], slot)
        self.assertEqual(set(out[100:sb.KCOLD_SLOT_OFFSET]), {0xFF})
        self.assertEqual(out[sb.KCOLD_SLOT_OFFSET:], b"B" * 300)

    def test_the_blob_goes_below_a_bundle_and_leaves_it_alone(self):
        bundled = b"\xE9" * 100 + b"\xFF" * (sb.BUNDLE_OFFSET - 100) + b"LSYB" + b"x" * 100
        out = sb.with_blob(bundled, b"B" * 300)
        self.assertEqual(len(out), len(bundled))
        self.assertEqual(out[sb.KCOLD_SLOT_OFFSET:sb.KCOLD_SLOT_OFFSET + 300], b"B" * 300)
        self.assertEqual(out[sb.BUNDLE_OFFSET:], bundled[sb.BUNDLE_OFFSET:])
        self.assertLessEqual(sb.KCOLD_SLOT_OFFSET + sb.KCOLD_SLOT_MAX, sb.BUNDLE_OFFSET)

    def test_a_slot_image_that_reaches_the_blob_or_a_blob_past_its_room_is_refused(self):
        with self.assertRaises(sb.PackError):
            sb.with_blob(bytes(sb.KCOLD_SLOT_OFFSET + 1), b"B")
        with self.assertRaises(sb.PackError):
            sb.with_blob(b"x", bytes(sb.KCOLD_SLOT_MAX + 1))
        with self.assertRaises(sb.PackError):
            sb.with_blob(b"x", b"")

    def test_it_is_the_offset_kcold_pack_and_kcore_use(self):
        import kcold_pack

        self.assertEqual(sb.KCOLD_SLOT_OFFSET, kcold_pack.SLOT_OFFSET)
        self.assertEqual(sb.KCOLD_SLOT_MAX, 0x100 + kcold_pack.BODY_MAX)


def heap_elf(stack: int, static: int, data: int) -> bytes:
    """A minimal ELF with an image header whose heap starts above `stack` bytes at `data` and `static` bytes of data."""
    hdr = struct.pack("<6I", 0x5050414C, 2, 0, data + stack + static, 0, 0x10000)
    names = b"\0.header\0.stack\0.shstrtab\0"
    shoff = 52 + len(hdr) + len(names)
    shdr = bytes(40)
    shdr += struct.pack("<10I", 1, 1, 2, 0x48280000, 52, len(hdr), 0, 0, 4, 0)
    shdr += struct.pack("<10I", 9, 8, 3, data, 1 << 30, stack, 0, 0, 16, 0)  # no bytes in the file
    shdr += struct.pack("<10I", 16, 3, 0, 0, 52 + len(hdr), len(names), 0, 0, 1, 0)
    h = bytearray(52)
    h[:6] = b"\x7fELF\x01\x01"
    struct.pack_into("<I", h, 0x20, shoff)
    struct.pack_into("<HHH", h, 0x2E, 40, 4, 3)
    return bytes(h) + hdr + names + shdr


class Heap(unittest.TestCase):
    """#978: the heap a manifest asks for is one the data place can give."""
    AT = 0x48600000

    def check(self, heap, service=False, place=0x10000, at=AT):
        sb.check_heap("Files", heap_elf(49 << 10, 16, self.AT), heap, (at, place), service)

    def test_it_fits_to_the_page_and_one_byte_more_is_refused_with_the_ways_out(self):
        left = 8192  # of 11,248 bytes: the heap grows by whole pages, so it never gets the rest
        self.check(left)
        for heap in (left + 1, 0x10000 - (49 << 10) - 16 - 4096, 128 << 10, 1 << 20):
            with self.assertRaises(sb.PackError) as e:
                self.check(heap)
            for part in (f"heap_max is {heap} bytes", f"the stack takes {49 << 10} and the static data 16", f"{left} are left",
                         "smaller stack", "over 1048576 bytes"):
                self.assertIn(part, str(e.exception))

    def test_a_heap_block_of_its_own_and_no_heap_need_no_room(self):
        self.check(0)
        self.check((1 << 20) + 1)
        self.check(64 << 10, service=True)
        with self.assertRaisesRegex(sb.PackError, "from 65536 bytes"):
            self.check((64 << 10) - 1, service=True)

    def test_a_stack_that_is_not_the_lowest_block_is_refused(self):
        with self.assertRaisesRegex(sb.PackError, "not the lowest block"):
            self.check(4096, at=self.AT - 16)
        with self.assertRaisesRegex(sb.PackError, "no stack"):
            sb.check_heap("x", with_header(100, 0x10000), 4096, (self.AT, 0x10000), False)

    def test_an_image_of_the_bundle_is_checked(self):
        d = spec_dir([("a", elf(3, manifest(heap=0)), dict(place=3))])  # 8 KiB of data place: no whole page is left
        sb.load_images(d / "spec.json", d)
        d = spec_dir([("a", elf(0, manifest(heap=60 << 10)), dict(place=0))])
        sb.load_images(d / "spec.json", d)
        d = spec_dir([("a", elf(3, manifest(heap=2048)), dict(place=3))])
        with self.assertRaisesRegex(sb.PackError, "echo-svc: the heap does not fit"):
            sb.load_images(d / "spec.json", d)

    def test_the_numbers_are_the_kernels(self):
        root = pathlib.Path(__file__).resolve().parent.parent
        abi = (root / "abi/src/manifest.rs").read_text()
        self.assertIn("pub const SD_LIMITS: Limits = Limits { heap_max: 1 << 20,", abi)
        self.assertEqual(sb.HEAP_IN_PLACE_MAX, 1 << 20)
        self.assertIn("pub const SVC_HEAP_BLOCK_MIN: u32 = 64 << 10;", abi)
        self.assertEqual(sb.SVC_HEAP_BLOCK_MIN, 64 << 10)
        self.assertIn(f"pub const STACK_RESERVE: usize = {sb.STACK_RESERVE};", (root / "kcore/src/image.rs").read_text())


def with_header(used: int, place: int, addr: int = 0x48280000) -> bytes:
    """A minimal ELF with only the image header section of apps/sys.ld.in: end = start + used, the place length."""
    hdr = struct.pack("<6I", 0x5050414C, 2, 0, 0, addr + used, place)
    names = b"\0.header\0.shstrtab\0"
    body_off = 52
    shoff = body_off + len(hdr) + len(names)
    shdr = bytes(40)
    shdr += struct.pack("<10I", 1, 1, 2, addr, body_off, len(hdr), 0, 0, 4, 0)
    shdr += struct.pack("<10I", 9, 3, 0, 0, body_off + len(hdr), len(names), 0, 0, 1, 0)
    h = bytearray(52)
    h[:4] = b"\x7fELF"
    h[4], h[5] = 1, 1
    struct.pack_into("<I", h, 0x20, shoff)
    struct.pack_into("<HHH", h, 0x2E, 40, 3, 2)
    return bytes(h) + hdr + names + shdr


class Room(unittest.TestCase):
    """#890: a system image says how much of its text place is left, and warns under a sixteenth of it."""

    def test_the_free_bytes_are_the_place_less_the_image(self):
        self.assertEqual(sb.text_room(with_header(114636, 0x20000)), (16436, 0x20000))
        self.assertEqual(sb.room_lines("fs", with_header(114636, 0x20000)), ["fs: 16436 B free of the 131072 B text place"])

    def test_under_a_sixteenth_warns(self):
        self.assertEqual(len(sb.room_lines("fs", with_header(0x20000 - 8192, 0x20000))), 1)
        lines = sb.room_lines("fs", with_header(0x20000 - 8191, 0x20000))
        self.assertIn("WARNING: fs: text headroom 8191 B is under 8192 B", lines[1])
        self.assertEqual(len(sb.room_lines("home", with_header(0x10000 - 4095, 0x10000))), 2)

    def test_an_image_without_a_header_or_past_its_place_is_refused(self):
        with self.assertRaises(sb.PackError):
            sb.text_room(elf())
        with self.assertRaises(sb.PackError):
            sb.text_room(with_header(0x10001, 0x10000))


if __name__ == "__main__":
    unittest.main()
