"""Host tests for check_image.py: synthetic ELF and esptool images."""
import contextlib
import io
import os
import re
import struct
import tempfile
import unittest
from unittest import mock

import check_image as ci


def elf(segs):
    """segs: (paddr, filesz, memsz). Minimal ELF32 LE with program headers right after the 52-byte header."""
    d = bytearray(52 + 32 * len(segs))
    d[:4] = b"\x7fELF"
    d[4], d[5] = 1, 1
    struct.pack_into("<I", d, 0x1C, 52)
    struct.pack_into("<HH", d, 0x2A, 32, len(segs))
    for i, (pa, fs, ms) in enumerate(segs):
        struct.pack_into("<8I", d, 52 + 32 * i, 1, 0, pa, pa, fs, ms, 6, 4)
    return bytes(d)


def binimg(entry, segs):
    d = bytearray([0xE9, len(segs), 0, 0]) + struct.pack("<I", entry) + bytes(16)
    for addr, size in segs:
        d += struct.pack("<II", addr, size) + bytes(size)
    return bytes(d)


class ElfTests(unittest.TestCase):
    def test_clean(self):
        self.assertEqual(ci.check_elf_bytes(elf([(0x4FF01000, 0x1000, 0x1000), (0x4FF40000, 0, 0x4800)])), [])

    def test_flash_segment_is_refused(self):
        errs = ci.check_elf_bytes(elf([(0x42000000, 0x100, 0x100)]))
        self.assertEqual(len(errs), 1)
        self.assertIn("outside", errs[0])

    def test_loaded_image_into_rom_stack(self):
        self.assertTrue(ci.check_elf_bytes(elf([(0x4FF01000, 0x39C00, 0x39C00)])))

    def test_loaded_image_past_the_old_stage_bound(self):
        # #658: the load window ends at 0x4FF3ABD0, so an image past the old 0x4FF28ED0 bound passes
        self.assertEqual(ci.check_elf_bytes(elf([(0x4FF01000, 0x19000, 0x19000)])), [])
        # #740: the whole window, 236,496 B from 0x4FF01000, and not a byte below it
        self.assertEqual(ci.check_elf_bytes(elf([(0x4FF01000, 0x39BD0, 0x39BD0)])), [])
        self.assertTrue(ci.check_elf_bytes(elf([(0x4FF00C00, 0x100, 0x100)])))

    def test_noload_into_cache_carve(self):
        self.assertTrue(ci.check_elf_bytes(elf([(0x4FF40000, 0, 0x50000)])))

    def test_noload_below_the_load_limit(self):
        self.assertTrue(ci.check_elf_bytes(elf([(0x4FF30000, 0, 0x1000)])))

    def test_not_an_elf(self):
        with self.assertRaises(ValueError):
            ci.check_elf_bytes(b"nope" * 20)


def elf_with_symbols(syms: dict) -> bytes:
    """ELF32 with a null section, .symtab (link 2) and .strtab; section headers at the end."""
    strtab = b"\0"
    sym = bytes(16)
    for name, value in syms.items():
        sym += struct.pack("<IIIBBH", len(strtab), value, 0, 0, 0, 1)
        strtab += name + b"\0"
    d = bytearray(52) + sym + strtab
    symoff, stroff, shoff = 52, 52 + len(sym), len(d)
    d[:4] = b"\x7fELF"
    d[4], d[5] = 1, 1
    struct.pack_into("<I", d, 0x20, shoff)
    struct.pack_into("<HHH", d, 0x2E, 40, 3, 2)
    d += bytes(40)
    d += struct.pack("<10I", 0, 2, 0, 0, symoff, len(sym), 2, 0, 4, 16)
    d += struct.pack("<10I", 0, 3, 0, 0, stroff, len(strtab), 0, 0, 1, 0)
    return bytes(d)


def app_image(base=0x48300000, body=64, version=None, place=0x10000):
    """A synthetic app image linked at `base`: LAPP, version, entry, heap start, image end, place len (#749; None: the
    five-word header of an older ABI, version 1 by default; else the current layout's version), then filler."""
    if version is None:
        version = 1 if place is None else ci.PLACE_LEN_ABI
    if place is None:
        return struct.pack("<5I", 0x5050414C, version, base + 20, base + 0x9000, base + 20 + body) + bytes([0xA5]) * body
    head = struct.pack("<6I", 0x5050414C, version, base + 24, base + 0x9000, base + 24 + body, place)
    return head + bytes([0xA5]) * body


class CoreAppsTests(unittest.TestCase):
    def test_a_kernel_without_apps_is_clean(self):
        self.assertEqual(ci.check_core_apps_bytes(elf([(0x4FF01000, 16, 16)]) + bytes(100)), [])

    def test_an_embedded_test_app_is_a_finding(self):
        errs = ci.check_core_apps_bytes(bytes(37) + app_image() + bytes(40))
        self.assertEqual(len(errs), 1)
        self.assertIn("offset 0x25", errs[0])
        self.assertIn("88 bytes", errs[0])

    def test_the_layout_follows_the_abi_word_not_word_5(self):
        """rev-749 L1: a v1 image whose first instruction looks like a place len is still 20-byte; a current image with
        a bad place len is still 24-byte."""
        v1 = bytearray(app_image(version=1, place=None, body=64))
        struct.pack_into("<I", v1, 20, 0x10000)  # a power of two the image fits in, at offset 20
        cur = bytearray(app_image(version=ci.PLACE_LEN_ABI, body=64))
        struct.pack_into("<I", cur, 20, 3)
        for img in (bytes(v1), bytes(cur)):
            found = ci.embedded_apps(img + bytes(8))
            self.assertEqual([(off, n) for off, n, _ in found], [(0, len(img))], img[:24].hex())

    def test_place_len_abi_is_read_from_lichen_abi(self):
        self.assertGreaterEqual(ci.PLACE_LEN_ABI, 1)
        self.assertEqual(ci.place_len_abi("pub const ABI_VERSION: u32 = 7;\npub const PLACE_LEN_ABI: u32 = 2;\n"), 2)
        self.assertEqual(ci.place_len_abi("pub const ABI_VERSION: u32 = 7;\npub const PLACE_LEN_ABI: u32 = ABI_VERSION;\n"), 7)
        with self.assertRaises(ValueError):
            ci.place_len_abi("pub const ABI_VERSION: u32 = 7;\n")

    def test_both_header_layouts_are_found_with_their_length(self):
        for img in [app_image(version=ci.PLACE_LEN_ABI), app_image(version=1, place=None),
                    app_image(version=ci.PLACE_LEN_ABI, place=0x80000, body=1000)]:
            found = ci.embedded_apps(bytes(5) + img + bytes(64))
            self.assertEqual([(off, n) for off, n, _ in found], [(5, len(img))], img[:24].hex())

    def test_every_embedded_app_is_named(self):
        d = app_image() + bytes(8) + app_image(base=0x48320000) + app_image(base=0x4FF60000)
        self.assertEqual(len(ci.check_core_apps_bytes(d)), 3)

    def test_a_core_app_on_the_list_passes(self):
        import hashlib
        img = app_image()
        old = dict(ci.CORE_APPS)
        ci.CORE_APPS[hashlib.sha256(img).hexdigest()] = "home"
        try:
            self.assertEqual(ci.check_core_apps_bytes(bytes(8) + img), [])
        finally:
            ci.CORE_APPS.clear()
            ci.CORE_APPS.update(old)

    def test_any_abi_version_and_any_link_place_is_found(self):
        self.assertEqual(len(ci.check_core_apps_bytes(app_image(version=2))), 1)
        self.assertEqual(len(ci.check_core_apps_bytes(app_image(version=0xFFFF))), 1)
        self.assertEqual(len(ci.check_core_apps_bytes(app_image(base=0x4FF01000))), 1)
        self.assertEqual(len(ci.check_core_apps_bytes(app_image(base=0x484E0000))), 1)

    def test_a_stray_magic_word_is_not_an_app(self):
        # a truncated header, an end before the entry, an image larger than any link place
        self.assertEqual(ci.check_core_apps_bytes(app_image()[:12]), [])
        bad = bytearray(app_image())
        struct.pack_into("<I", bad, 16, 0x48300000)
        self.assertEqual(ci.check_core_apps_bytes(bytes(bad)), [])
        struct.pack_into("<I", bad, 16, 0x48300000 + 20 + (2 << 20))
        self.assertEqual(ci.check_core_apps_bytes(bytes(bad) + bytes(3 << 20)), [])

    def test_the_allow_list_is_empty_for_now(self):
        self.assertEqual(ci.CORE_APPS, {})


class RamTextTests(unittest.TestCase):
    def test_in_l2mem(self):
        self.assertEqual(ci.check_ram_text_bytes(elf_with_symbols({b"_ram_text_start": 0x4FF10200, b"_ram_text_end": 0x4FF10280})), [])

    def test_outside_l2mem(self):
        self.assertTrue(ci.check_ram_text_bytes(elf_with_symbols({b"_ram_text_start": 0x42000000, b"_ram_text_end": 0x42000080})))

    def test_empty(self):
        self.assertTrue(ci.check_ram_text_bytes(elf_with_symbols({b"_ram_text_start": 0x4FF10200, b"_ram_text_end": 0x4FF10200})))

    def test_missing(self):
        self.assertTrue(ci.check_ram_text_bytes(elf_with_symbols({b"other": 1})))


class BinTests(unittest.TestCase):
    def test_clean(self):
        self.assertEqual(ci.check_bin_bytes(binimg(0x4FF01000, [(0x4FF01000, 0x190C)])), [])

    def test_load_ram_end(self):
        # #777: the ROM download mode faulted at an image end of 0x4FF3A9C0; the gate refuses it, and takes the limit
        self.assertTrue(ci.check_bin_bytes(binimg(0x4FF01000, [(0x4FF01000, 0x4FF3A9C0 - 0x4FF01000)])))
        self.assertTrue(ci.check_bin_bytes(binimg(0x4FF01000, [(0x4FF01000, 0x4FF3A001 - 0x4FF01000)])))
        self.assertEqual(ci.check_bin_bytes(binimg(0x4FF01000, [(0x4FF01000, 0x4FF3A000 - 0x4FF01000)])), [])
        self.assertEqual(ci.check_bin_bytes(binimg(0x4FF01000, [(0x4FF01000, 0x4FF39BB0 - 0x4FF01000)])), [])

    def test_flash_only_images_may_end_up_to_the_window_top(self):
        # #630: a slot-booted image is copied by the stage, not by the ROM's RAM download, so #777's bound is not theirs
        between = binimg(0x4FF01000, [(0x4FF01000, 0x4FF3A400 - 0x4FF01000)])
        self.assertTrue(ci.check_bin_bytes(between), "a load-ram image past 0x4FF3A000 still fails")
        self.assertEqual(ci.check_bin_bytes(between, False, True), [], "a slot image between the two bounds passes")
        top = binimg(0x4FF01000, [(0x4FF01000, ci.LOAD_LIMIT - 0x4FF01000)])
        self.assertEqual(ci.check_bin_bytes(top, False, True), [], "the window's top is the limit")
        past = binimg(0x4FF01000, [(0x4FF01000, ci.LOAD_LIMIT + 4 - 0x4FF01000)])
        self.assertTrue(ci.check_bin_bytes(past, False, True), "past the #740 window nothing passes")
        self.assertTrue(ci.check_bin_bytes(past, True, False))

    def test_ram_run_intact_end(self):
        # #792: the RAM download corrupts what it loads past the highest end measured good; only `ram_run` images (the
        # check halves) are held to it
        good = ci.LOAD_RAM_INTACT_END - 0x4FF01000
        self.assertEqual(ci.check_bin_bytes(binimg(0x4FF01000, [(0x4FF01000, good)]), True), [])
        self.assertTrue(ci.check_bin_bytes(binimg(0x4FF01000, [(0x4FF01000, good + 4)]), True))
        self.assertTrue(ci.check_bin_bytes(binimg(0x4FF01000, [(0x4FF01000, 0x4FF392D0 - 0x4FF01000)]), True), "2ec26bab")
        self.assertEqual(ci.check_bin_bytes(binimg(0x4FF01000, [(0x4FF01000, 0x4FF392D0 - 0x4FF01000)])), [], "not ram_run")
        self.assertEqual(ci.check_bin_bytes(binimg(0x4FF01000, [(0x4FF01000, 0x4FF38130 - 0x4FF01000)]), True), [])

    def test_flash_mapped_segment(self):
        errs = ci.check_bin_bytes(binimg(0x4FF01000, [(0x4FF01000, 16), (0x40000000, 16)]))
        self.assertEqual(len(errs), 1)

    def test_entry_outside(self):
        self.assertTrue(ci.check_bin_bytes(binimg(0x4FF20000, [(0x4FF01000, 16)])))

    def test_truncated(self):
        with self.assertRaises(ValueError):
            ci.check_bin_bytes(binimg(0x4FF01000, [(0x4FF01000, 16)])[:26])



class LoadBytesTests(unittest.TestCase):
    """The load size is the sum of the bin's segments; the window (LOAD_LIMIT) is the only limit (#703)."""

    def img(self, *sizes):
        return binimg(0x4FF01000, [(0x4FF01000 + 0x10000 * i, n) for i, n in enumerate(sizes)])

    def test_the_load_is_the_sum_of_the_segments(self):
        self.assertEqual(ci.bin_load_bytes(self.img(0x1000, 0x200)), 0x1200)


class HeadroomTests(unittest.TestCase):
    """#852: the headroom line is measured against the image's own class bound, and warns early."""

    def test_the_end_is_the_highest_segment_end(self):
        self.assertEqual(ci.bin_end_bytes(binimg(0x4FF01000, [(0x4FF20000, 0x10), (0x4FF01000, 0x100)])), 0x4FF20010)

    def test_each_class_has_its_bound_and_threshold(self):
        end = 0x4FF38000
        self.assertEqual(ci.headroom(end, False, True)[:2], (ci.LOAD_LIMIT - end, ci.LOAD_LIMIT))
        self.assertEqual(ci.headroom(end, True, False)[:2], (ci.LOAD_RAM_INTACT_END - end, ci.LOAD_RAM_INTACT_END))
        self.assertEqual(ci.headroom(end, False, False)[:2], (ci.LOAD_RAM_END - end, ci.LOAD_RAM_END))
        self.assertEqual(ci.headroom(end, False, True)[3], 16 * 1024)
        self.assertEqual(ci.headroom(end, True, False)[3], 4 * 1024)

    def test_a_flash_only_image_past_the_ram_bound_must_be_kcold(self):
        past = ci.LOAD_RAM_INTACT_END + 4
        self.assertTrue(ci.check_flash_only_kcold(past, True, False))
        self.assertEqual(ci.check_flash_only_kcold(past, True, True), [])
        self.assertEqual(ci.check_flash_only_kcold(ci.LOAD_RAM_INTACT_END, True, False), [], "at the bound: still loadable")
        self.assertEqual(ci.check_flash_only_kcold(past, False, False), [], "a load-ram image fails its own bound instead")

    def test_main_warns_under_the_threshold_and_still_passes(self):
        import contextlib
        import io
        import tempfile
        size = ci.LOAD_LIMIT - 0x1000 - 0x4FF01000  # ends 4 KiB under the window's top
        out = io.StringIO()
        with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(out):
            rc = CliTests().run_main(tmp, "--flash-only", "--kcold", size=size)
            # the same image without --kcold: past the RAM bound, so a finding (#852), and still the headroom line
            rc_plain = CliTests().run_main(tmp, "--flash-only", size=size)
        self.assertEqual(rc, 0, out.getvalue())
        self.assertEqual(rc_plain, 1, out.getvalue())
        self.assertIn("LOAD headroom 4096 B to the flash-boot limit", out.getvalue())
        self.assertIn("WARNING", out.getvalue())


def mapped_elf(segs=None, sections=None, syms=None, drop=()):
    """A kernel-like ELF32: program headers `segs` (paddr, filesz, memsz), allocated sections (name, nobits, addr,
    size), and a symbol table with the link script's __map_* symbols and edge markers (overridden by `syms`, minus
    the names in `drop`)."""
    size = 0x1000
    segs = segs if segs is not None else [(0x4FF01000, size, size), (0x4FF40000, 0, 0x4800)]
    sections = sections if sections is not None else [
        (b".text", False, 0x4FF01000, size),
        (b".bss", True, 0x4FF40000, 0x800),
        (b".stack", True, 0x4FF40800, 0x4000),
        (b".udata", True, 0x4FF70000, 0x1000),
    ]
    sym = {b"__map_" + k.encode(): v for k, v in ci.MAP.items()}
    sym.update({b"_load_start": 0x4FF01000, b"_load_end": 0x4FF01000 + size, b"_noload_start": 0x4FF40000,
                b"_noload_end": 0x4FF44800})
    sym.update(syms or {})
    for k in drop:
        sym.pop(k)
    d = bytearray(52 + 32 * len(segs))
    d[:4] = b"\x7fELF"
    d[4], d[5] = 1, 1
    struct.pack_into("<I", d, 0x1C, 52)
    struct.pack_into("<HH", d, 0x2A, 32, len(segs))
    for i, (pa, fs, ms) in enumerate(segs):
        struct.pack_into("<8I", d, 52 + 32 * i, 1, 0, pa, pa, fs, ms, 6, 4)
    shstr, strtab, symtab = b"\0", b"\0", bytes(16)
    for name, value in sym.items():
        symtab += struct.pack("<IIIBBH", len(strtab), value, 0, 0, 0, 0xFFF1)
        strtab += name + b"\0"
    names = []
    for n in [s[0] for s in sections] + [b".symtab", b".strtab", b".shstrtab"]:
        names.append(len(shstr))
        shstr += n + b"\0"
    symoff = len(d)
    d += symtab
    stroff = len(d)
    d += strtab
    shstroff = len(d)
    d += shstr
    shoff = len(d)
    n = len(sections)
    struct.pack_into("<I", d, 0x20, shoff)
    struct.pack_into("<HHH", d, 0x2E, 40, n + 4, n + 3)
    d += bytes(40)
    for i, (_name, nobits, addr, sz) in enumerate(sections):
        d += struct.pack("<10I", names[i], 8 if nobits else 1, 2 | 4, addr, 0, sz, 0, 0, 4, 0)
    d += struct.pack("<10I", names[n], 2, 0, 0, symoff, len(symtab), n + 2, 0, 4, 16)
    d += struct.pack("<10I", names[n + 1], 3, 0, 0, stroff, len(strtab), 0, 0, 1, 0)
    d += struct.pack("<10I", names[n + 2], 3, 0, 0, shstroff, len(shstr), 0, 0, 1, 0)
    return bytes(d)


class MapTests(unittest.TestCase):
    """#662: the image keeps the memory map; each violating fixture fails."""

    def test_clean(self):
        self.assertEqual(ci.check_map_bytes(mapped_elf()), [])

    def test_drifted_map_symbol(self):
        errs = ci.check_map_bytes(mapped_elf(syms={b"__map_slots": 0x4FF68000}))
        self.assertEqual(len(errs), 1)
        self.assertIn("__map_slots", errs[0])

    def test_missing_map_symbol_fails_closed(self):
        self.assertIn("missing", ci.check_map_bytes(mapped_elf(drop=[b"__map_rom"]))[0])
        self.assertTrue(ci.check_map_bytes(mapped_elf(drop=[b"_noload_end"])))

    def test_kernel_noload_into_the_slots(self):
        secs = [(b".text", False, 0x4FF01000, 0x1000), (b".stack1", True, 0x4FF5F000, 0x2000)]
        errs = ci.check_map_bytes(mapped_elf(sections=secs, syms={b"_noload_end": 0x4FF61000}))
        self.assertEqual(len(errs), 2)
        self.assertTrue(any(".stack1" in e for e in errs))

    def test_loaded_section_in_the_handoff_page(self):
        errs = ci.check_map_bytes(mapped_elf(sections=[(b".data", False, 0x4FF00C00, 0x80)]))
        self.assertIn("outside load", errs[0])

    def test_loaded_section_in_the_rom_reserve(self):
        self.assertTrue(ci.check_map_bytes(mapped_elf(sections=[(b".rodata", False, 0x4FF3AB00, 0x200)])))

    def test_udata_outside_the_slots(self):
        self.assertTrue(ci.check_map_bytes(mapped_elf(sections=[(b".udata", True, 0x4FF50000, 0x1000)])))

    def test_nobits_in_the_l2_cache(self):
        self.assertTrue(ci.check_map_bytes(mapped_elf(sections=[(b".bss", True, 0x4FF80000, 0x10)])))

    def test_load_start_off_the_region_edge(self):
        errs = ci.check_map_bytes(mapped_elf(syms={b"_load_start": 0x4FF01100}))
        self.assertEqual(len(errs), 1)
        self.assertIn("_load_start", errs[0])

    def test_load_end_into_the_rom_reserve(self):
        errs = ci.check_map_bytes(mapped_elf(syms={b"_load_end": 0x4FF3ABD4}))
        self.assertEqual(len(errs), 1)
        self.assertIn("_load_end", errs[0])

    def test_load_end_at_the_limit_passes(self):
        self.assertEqual(ci.check_map_bytes(mapped_elf(syms={b"_load_end": 0x4FF3ABD0})), [])

    def test_noload_start_off_the_region_edge(self):
        errs = ci.check_map_bytes(mapped_elf(syms={b"_noload_start": 0x4FF40010}))
        self.assertEqual(len(errs), 1)
        self.assertIn("_noload_start", errs[0])

    def test_overlapping_sections(self):
        secs = [(b".text", False, 0x4FF01000, 0x1000), (b".rodata", False, 0x4FF01800, 0x100)]
        self.assertTrue(any("overlap" in e for e in ci.check_map_bytes(mapped_elf(sections=secs))))


HERE = os.path.dirname(os.path.abspath(__file__))


def rust_consts(path):
    """`pub const NAME: usize = 0x...;` lines of a Rust file, as {NAME: value}."""
    with open(path) as f:
        src = f.read()
    return {m[1]: int(m[2].replace("_", ""), 16) for m in re.finditer(r"pub const (\w+): usize = (0x[0-9A-Fa-f_]+);", src)}


class ProdProfileTests(unittest.TestCase):
    """#662b: a prod image links nothing into the L2MEM app slots; the check images keep the U data page."""

    PROD_SECS = [(b".text", False, 0x4FF01000, 0x1000), (b".bss", True, 0x4FF40000, 0x800),
                 (b".stack", True, 0x4FF40800, 0x4000)]
    EMPTY_PAGE = {b"_udata": 0x4FF70000, b"_eudata": 0x4FF70000}

    def test_prod_without_slots_passes(self):
        e = mapped_elf(sections=self.PROD_SECS, syms=self.EMPTY_PAGE)
        self.assertEqual(ci.check_prod_bytes(e), [])
        self.assertEqual(ci.check_map_bytes(e), [])

    def test_the_check_layout_fails_the_prod_profile(self):
        # The pre-#662b layout: a 4 KB .udata at 0x4FF70000 (what the check images still link).
        e = mapped_elf(syms={b"_udata": 0x4FF70000, b"_eudata": 0x4FF71000})
        self.assertEqual(ci.check_map_bytes(e), [])
        errs = ci.check_prod_bytes(e)
        self.assertEqual(len(errs), 2)
        self.assertIn(".udata", errs[0])

    def test_any_section_in_the_slots_fails(self):
        secs = self.PROD_SECS + [(b".bss2", True, 0x4FF5F000, 0x2000)]
        self.assertTrue(any("0x4ff5f000" in e for e in ci.check_prod_bytes(mapped_elf(sections=secs, syms=self.EMPTY_PAGE))))

    def test_check_image_needs_its_page(self):
        full = mapped_elf(syms={b"_udata": 0x4FF70000, b"_eudata": 0x4FF71000})
        self.assertEqual(ci.check_check_bytes(full), [])
        self.assertTrue(ci.check_check_bytes(mapped_elf(sections=self.PROD_SECS, syms=self.EMPTY_PAGE)))
        self.assertTrue(ci.check_check_bytes(mapped_elf()))

    def test_missing_page_symbols_fail_closed(self):
        self.assertTrue(ci.check_prod_bytes(mapped_elf(sections=self.PROD_SECS)))

    def test_prod_bss_may_run_into_the_unused_slots_but_a_check_image_may_not(self):
        # #852: the same layout, judged as each kind of image; the two rules must not be confused
        secs = [(b".text", False, 0x4FF01000, 0x1000), (b".bss", True, 0x4FF40000, 0x1F000),
                (b".stack", True, 0x4FF5F000, 0x8000), (b".stack1", True, 0x4FF67000, 0x8000)]
        e = mapped_elf(sections=secs, syms={b"_noload_end": 0x4FF6F000, **self.EMPTY_PAGE})
        self.assertEqual(ci.check_map_bytes(e, prod=True), [])
        self.assertEqual(ci.check_prod_bytes(e), [])
        self.assertTrue(ci.check_map_bytes(e, prod=False), "a check image keeps its bss and stacks below the slots")
        self.assertTrue(any(".stack" in x for x in ci.check_map_bytes(e)), "the default is the strict rule")

    def test_prod_stacks_may_span_the_empty_u_data_page(self):
        # review-852-noload L2: the empty .udata keeps its fixed address, inside a stack that has grown past it
        secs = [(b".text", False, 0x4FF01000, 0x1000), (b".bss", True, 0x4FF40000, 0x2F000),
                (b".stack1", True, 0x4FF6F000, 0x3800), (b".udata", True, 0x4FF70000, 0)]
        e = mapped_elf(sections=secs, syms={b"_noload_end": 0x4FF72800, **self.EMPTY_PAGE})
        self.assertEqual(ci.check_map_bytes(e, prod=True), [])
        self.assertEqual(ci.check_prod_bytes(e), [])

    def test_prod_bss_stops_at_the_l2_cache_carve(self):
        secs = [(b".text", False, 0x4FF01000, 0x1000), (b".bss", True, 0x4FF40000, 0x40001)]
        e = mapped_elf(sections=secs, syms={b"_noload_end": 0x4FF80001, **self.EMPTY_PAGE})
        self.assertTrue(ci.check_map_bytes(e, prod=True))

    def test_prod_loads_nothing_into_the_slots(self):
        secs = self.PROD_SECS + [(b".data", False, 0x4FF60000, 0x100)]
        e = mapped_elf(sections=secs, syms=self.EMPTY_PAGE)
        self.assertTrue(ci.check_prod_bytes(e))
        self.assertTrue(ci.check_map_bytes(e, prod=True), "a loaded section stays in the load window")

    def test_link_script_bounds_noload_by_the_kind_of_image(self):
        with open(os.path.join(HERE, "..", "kernel", "link-esp32p4.ld")) as f:
            src = f.read()
        self.assertIn("ASSERT(DEFINED(__lichen_check) ? _noload_end <= __map_slots : _noload_end <= __map_l2cache,", src)

    def test_link_script_keeps_the_page_for_check_only(self):
        with open(os.path.join(HERE, "..", "kernel", "link-esp32p4.ld")) as f:
            src = f.read()
        self.assertIn("DEFINED(__lichen_check) ? 4K : 0", src)
        self.assertIn("DEFINED(__lichen_check) || _eudata == _udata", src)
        with open(os.path.join(HERE, "..", "kernel", "build.rs")) as f:
            self.assertIn("--defsym=__lichen_check=1", f.read())


class MapSourcesTests(unittest.TestCase):
    """#662: MAP, platform/esp32p4/src/mem.rs and the link script's __map_* lines are one map."""

    def test_mem_rs_matches(self):
        c = rust_consts(os.path.join(HERE, "..", "platform", "esp32p4", "src", "mem.rs"))
        want = {"L2MEM_BASE": "l2mem", "HANDOFF_BASE": "handoff", "LOAD_BASE": "load", "LOAD_LIMIT": "rom",
                "NOLOAD_BASE": "noload", "KERNEL_NOLOAD_LIMIT": "slots", "NOLOAD_LIMIT": "l2cache",
                "L2MEM_END": "l2mem_end"}
        for name, key in want.items():
            self.assertEqual(c[name], ci.MAP[key], name)
        # The U data page: inside the slots region, where the link script ASSERTs `_udata`.
        self.assertEqual(c["UDATA"], 0x4FF70000)
        self.assertTrue(ci.MAP["slots"] <= c["UDATA"] < ci.MAP["l2cache"])

    def test_link_script_matches(self):
        with open(os.path.join(HERE, "..", "kernel", "link-esp32p4.ld")) as f:
            src = f.read()
        got = {m[1]: int(m[2], 16) for m in re.finditer(r"^__map_(\w+) = (0x[0-9A-Fa-f]+);", src, re.M)}
        # #800: the load-ram bound lives beside the map but is no region; the checkers and the bench read this one line
        self.assertEqual(got.pop("ram_intact"), ci.LOAD_RAM_INTACT_END)
        self.assertEqual(got, ci.MAP)
        self.assertIn(f"ORIGIN = {ci.MAP['load']:#X}".replace("0X", "0x"), src)
        self.assertIn(f"ORIGIN = {ci.MAP['noload']:#X}".replace("0X", "0x"), src)


    def test_bench_copy_matches(self):
        """#800: the Rust bench gate mirrors the linker script's load-ram bound (the installed binary cannot read the file)."""
        with open(os.path.join(HERE, "..", "bench", "src", "image.rs")) as f:
            m = re.search(r"pub const LR_LOAD_HI: u32 = (0x[0-9A-Fa-f_]+);", f.read())
        self.assertEqual(int(m[1].replace("_", ""), 16), ci.LOAD_RAM_INTACT_END)

    def test_boot_stage_matches(self):
        """The stage (its own workspace) names the handoff page, the load window and the ROM reserve by literal."""
        with open(os.path.join(HERE, "..", "boot", "boot-esp32p4", "src", "hw.rs")) as f:
            src = f.read()
        got = {m[1]: (int(m[2].replace("_", ""), 16), int(m[3].replace("_", ""), 16))
               for m in re.finditer(r"pub const (\w+): Range = Range::new\((0x[0-9A-Fa-f_]+), (0x[0-9A-Fa-f_]+)\);", src)}
        self.assertEqual(got["HANDOFF"], (ci.MAP["handoff"], ci.MAP["load"]))
        # #740: the pre-#740 page, inside today's window, for a kernel linked at 0x4FF10000
        self.assertEqual(got["LEGACY_HANDOFF"], (0x4FF0F000, 0x4FF10000))
        self.assertTrue(ci.MAP["load"] <= got["LEGACY_HANDOFF"][0] < got["LEGACY_HANDOFF"][1] < ci.MAP["rom"])
        self.assertEqual(got["WINDOW"], (ci.MAP["load"], ci.MAP["rom"]))
        self.assertEqual(got["ROM_RESERVED"], (ci.MAP["rom"], ci.MAP["noload"]))
        self.assertIn("Range::new(0x4FF4_0000, 0x4FF4_0000 + (WINDOW.end - WINDOW.start))", src)
        self.assertEqual(ci.MAP["noload"], 0x4FF40000)


class CliTests(unittest.TestCase):
    def run_main(self, tmp, *opts, size=0x1000, drop=(), udata=None):
        udata = udata if udata is not None else {b"_udata": 0x4FF70000, b"_eudata": 0x4FF71000}
        e, b = os.path.join(tmp, "k.elf"), os.path.join(tmp, "k.bin")
        with open(e, "wb") as f:
            f.write(mapped_elf(segs=[(0x4FF01000, size, size)], sections=[(b".text", False, 0x4FF01000, size)],
                               syms={b"_load_end": 0x4FF01000 + size, **udata}, drop=drop))
        with open(b, "wb") as f:
            f.write(binimg(0x4FF01000, [(0x4FF01000, size)]))
        return ci.main(["check_image.py", *opts, e, b])

    def test_prod_option(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(self.run_main(tmp), 0)
            self.assertEqual(self.run_main(tmp, "--prod"), 1)  # a check image's page is not prod's
            empty = {b"_udata": 0x4FF70000, b"_eudata": 0x4FF70000}
            self.assertEqual(self.run_main(tmp, "--prod", udata=empty), 0)
            self.assertEqual(self.run_main(tmp, udata=empty), 1)  # a check image that lost __lichen_check

    def test_map_finding_fails_the_run(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            # A clean image except for one missing map symbol (a link script without the #662 map).
            self.assertEqual(self.run_main(tmp, drop=[b"__map_handoff"]), 1)


class KcoldTests(unittest.TestCase):
    """#793: cold code only in a slot-boot image, and only inside KCOLD."""

    def with_sections(self, secs):
        old = ci.elf_sections_and_symbols
        ci.elf_sections_and_symbols = lambda d: (secs, {})
        try:
            return ci.check_kcold_bytes(b"", self.allowed)
        finally:
            ci.elf_sections_and_symbols = old

    allowed = False

    def test_an_empty_section_is_clean_everywhere(self):
        for allowed in (False, True):
            self.allowed = allowed
            self.assertEqual(self.with_sections([(b".text.kcold", 1, 6, ci.KCOLD_BASE, 0)]), [])
            self.assertEqual(self.with_sections([(b".text", 1, 6, 0x4FF01000, 100)]), [])

    def test_cold_code_in_a_load_ram_image_is_refused(self):
        self.allowed = False
        errs = self.with_sections([(b".text.kcold", 1, 6, ci.KCOLD_BASE, 4096)])
        self.assertEqual(len(errs), 1)
        self.assertIn("cannot boot from a slot blob", errs[0])

    def test_a_slot_image_keeps_the_section_inside_kcold(self):
        self.allowed = True
        self.assertEqual(self.with_sections([(b".text.kcold", 1, 6, ci.KCOLD_BASE, ci.KCOLD_LEN)]), [])
        for addr, size in [(ci.KCOLD_BASE - 4, 8), (ci.KCOLD_BASE, ci.KCOLD_LEN + 4), (0x4FF01000, 16)]:
            self.assertTrue(self.with_sections([(b".text.kcold", 1, 6, addr, size)]), f"{addr:#x} {size}")

    def test_the_room_left_is_counted_from_the_end_of_the_cold_code(self):
        # #976
        def left(secs):
            with mock.patch.object(ci, "elf_sections_and_symbols", lambda d: (secs, {})):
                return ci.kcold_headroom(b"")
        self.assertEqual(left([(b".text.kcold", 1, 6, ci.KCOLD_BASE, ci.KCOLD_LEN - 100)]), 100)
        self.assertEqual(left([(b".text.kcold", 1, 6, ci.KCOLD_BASE + 60, ci.KCOLD_LEN - 100)]), 40)
        self.assertEqual(left([(b".text.kcold", 1, 6, ci.KCOLD_BASE, ci.KCOLD_LEN)]), 0)
        self.assertIsNone(left([(b".text.kcold", 1, 6, ci.KCOLD_BASE, 0), (b".text", 1, 6, 0x4FF01000, 100)]))

    def test_main_warns_when_kcold_runs_out_and_still_passes(self):
        # #976: a warning, not a finding: the check that fails is the one for a section past the region's end
        def run(left, *opts):
            out = io.StringIO()
            with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(out), \
                    mock.patch.object(ci, "kcold_headroom", lambda d: left):
                self.assertEqual(CliTests().run_main(tmp, *opts), 0, out.getvalue())
            return out.getvalue()
        slot = ("--flash-only", "--kcold")
        self.assertIn("WARNING: KCOLD headroom 6143 B is under 6144 B", run(6143, *slot))
        self.assertIn("WARNING: KCOLD headroom 0 B", run(0, *slot))
        roomy = run(6144, *slot)
        self.assertIn("KCOLD headroom 6144 B of 262144", roomy)
        self.assertNotIn("WARNING", roomy)
        self.assertNotIn("KCOLD", run(None, *slot), "no cold code, nothing to say")
        self.assertNotIn("KCOLD", run(0), "a load-ram image has no KCOLD")

    def test_kcold_matches_the_memory_map_and_the_link_script(self):
        import pathlib

        ld = (pathlib.Path(__file__).resolve().parent.parent / "kernel" / "link-esp32p4.ld").read_text()
        self.assertIn(f"__kcold_base = {ci.KCOLD_BASE:#x}", ld)
        self.assertIn(f"__kcold_limit = {ci.KCOLD_BASE + ci.KCOLD_LEN:#x}", ld)
        src = (pathlib.Path(__file__).resolve().parent.parent / "kcore" / "src" / "palloc.rs").read_text()
        self.assertIn("pub const KCOLD: (usize, usize) = (0x24_0000, 0x4_0000);", src)
        self.assertEqual(ci.KCOLD_BASE, 0x4800_0000 + 0x24_0000)


if __name__ == "__main__":
    unittest.main()
