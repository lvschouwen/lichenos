"""Host tests for kcold_pack.py (#793): the blob format against kcore's, the descriptor, the ELF side."""
import hashlib
import pathlib
import struct
import unittest

import kcold_pack as kp

HERE = pathlib.Path(__file__).resolve().parent


def body(n):
    return bytes((i * 7 + 3) & 0xFF for i in range(n))


def mini_elf(sections, symbols=()):
    """An ELF32 LE with the given {name: (addr, bytes)} PROGBITS sections and (name, value[, st_info]) symbols."""
    shstr, names = b"\0", {}
    for n in list(sections) + [b".symtab", b".strtab", b".shstrtab"]:
        names[n] = len(shstr)
        shstr += n + b"\0"
    strtab, sym = b"\0", [bytes(16)]
    for n, v, *info in symbols:
        sym.append(struct.pack("<IIIBBH", len(strtab), v, 0, info[0] if info else 0, 0, 0))
        strtab += n + b"\0"
    symtab = b"".join(sym)
    data, hdrs, off = b"", [bytes(40)], 52
    for n, (addr, b, *fl) in sections.items():
        hdrs.append(struct.pack("<10I", names[n], 1, fl[0] if fl else 2, addr, off + len(data), len(b), 0, 0, 1, 0))
        data += b
    hdrs.append(struct.pack("<10I", names[b".symtab"], 2, 0, 0, off + len(data), len(symtab), len(sections) + 2, 0, 4, 16))
    data += symtab
    hdrs.append(struct.pack("<10I", names[b".strtab"], 3, 0, 0, off + len(data), len(strtab), 0, 0, 1, 0))
    data += strtab
    hdrs.append(struct.pack("<10I", names[b".shstrtab"], 3, 0, 0, off + len(data), len(shstr), 0, 0, 1, 0))
    data += shstr
    shoff = off + len(data)
    h = bytearray(52)
    h[:4], h[4], h[5] = b"\x7fELF", 1, 1
    struct.pack_into("<I", h, 0x20, shoff)
    struct.pack_into("<HHH", h, 0x2E, 40, len(hdrs), len(hdrs) - 1)
    return bytes(h) + data + b"".join(hdrs)


class BlobTests(unittest.TestCase):
    def test_the_golden_blob_is_what_the_builder_makes_and_kcore_parses_it(self):
        golden = (HERE / "testdata" / "kcold_golden.bin").read_bytes()
        self.assertEqual(kp.build_blob(body(1000), [0, 64, 998]), golden)
        self.assertEqual(kp.parse_blob(golden), [0, 64, 998])
        desc = (HERE / "testdata" / "kcold_golden.desc").read_bytes()
        self.assertEqual(kp.descriptor(golden), desc)
        self.assertEqual(len(desc), kp.DESC_LEN)

    def test_every_single_bit_flip_is_refused(self):
        good = kp.build_blob(body(300), [0, 20, 200])
        for at in range(len(good)):
            for bit in (0, 7):
                bad = bytearray(good)
                bad[at] ^= 1 << bit
                with self.assertRaises(kp.PackError, msg=f"byte {at} bit {bit}"):
                    kp.parse_blob(bytes(bad))

    def test_bad_inputs_are_refused_at_build(self):
        for b, e in [(b"", [0]), (body(10), []), (body(10), [1]), (body(10), [10]), (body(10), [0] * 33),
                     (bytes(kp.BODY_MAX + 2), [0])]:
            with self.assertRaises(kp.PackError):
                kp.build_blob(b, e)
        kp.build_blob(bytes(kp.BODY_MAX), [0])

    def test_the_descriptor_binds_the_whole_blob(self):
        blob = kp.build_blob(body(50), [0])
        d = kp.descriptor(blob)
        self.assertEqual(d[:4], b"LKCH")
        self.assertEqual(struct.unpack_from("<I", d, 4)[0], len(blob))
        self.assertEqual(d[16:], hashlib.sha256(blob).digest())


class ElfTests(unittest.TestCase):
    def test_an_empty_section_means_no_cold_code(self):
        self.assertIsNone(kp.blob_from_elf(mini_elf({b".text": (0x4FF01000, b"\x13" * 8), b".text.kcold": (0x48240000, b"")})))
        self.assertIsNone(kp.blob_from_elf(mini_elf({b".text": (0x4FF01000, b"\x13" * 8)})))

    def test_the_section_and_its_entry_symbols_become_the_blob(self):
        cold = body(64)
        elf = mini_elf({b".text.kcold": (0x48240000, cold)},
                       [(b"__kcold_entry_0", 0x48240000), (b"__kcold_entry_1", 0x48240010), (b"other", 0x48240020)])
        blob, desc = kp.blob_from_elf(elf)
        self.assertEqual(kp.parse_blob(blob), [0, 16])
        self.assertEqual(blob[kp.HEADER_LEN:], cold)
        self.assertEqual(desc, kp.descriptor(blob))

    def test_ids_after_a_gap_are_in_the_table(self):
        # prod has no entry 7 (sys-dev's console); 8 and 9 follow it and must be callable
        elf = mini_elf({b".text.kcold": (0x48240000, body(64))}, [(b"__kcold_entry_0", 0x48240000), (b"__kcold_entry_2", 0x48240010)])
        self.assertEqual(kp.parse_blob(kp.blob_from_elf(elf)[0]), [0, kp.ABSENT, 16])

    def test_an_id_past_the_table_is_refused(self):
        with self.assertRaises(kp.PackError):
            kp.blob_from_elf(mini_elf({b".text.kcold": (0x48240000, body(64))}, [(b"__kcold_entry_32", 0x48240000)]))

    def test_verify_slot_refuses_a_blob_that_lacks_one_of_the_elfs_entries(self):
        cold = body(64)
        blob = kp.build_blob(cold, [0])
        desc = kp.descriptor(blob)
        elf = mini_elf({b".lichen.kcold": (0x4FF30000, desc), b".text.kcold": (0x48240000, cold)},
                       [(b"__kcold_entry_0", 0x48240000), (b"__kcold_entry_2", 0x48240010)])
        img = bytes([0xE9, 1]) + bytes(22) + struct.pack("<II", 0x4FF30000, 48) + desc
        with self.assertRaises(kp.PackError):
            kp.verify_slot(kp.slot_image(img, blob), elf)

    def test_a_section_with_no_entry_is_refused(self):
        with self.assertRaises(kp.PackError):
            kp.blob_from_elf(mini_elf({b".text.kcold": (0x48240000, body(8))}))

    def test_the_descriptor_is_patched_into_its_section_and_nothing_else_moves(self):
        elf = mini_elf({b".lichen.kcold": (0x4FF30000, bytes(kp.DESC_LEN)), b".text": (0x4FF01000, b"\x13" * 8)})
        blob = kp.build_blob(body(20), [0])
        out = kp.patch_descriptor(elf, kp.descriptor(blob))
        self.assertEqual(len(out), len(elf))
        secs, _ = kp.elf_parts(out)
        off, size, _a, _t = secs[b".lichen.kcold"]
        self.assertEqual(out[off:off + size], kp.descriptor(blob))
        self.assertEqual(sum(a != b for a, b in zip(elf, out)) <= kp.DESC_LEN, True)
        with self.assertRaises(kp.PackError):
            kp.patch_descriptor(mini_elf({b".text": (0x4FF01000, b"\x13" * 8)}), kp.descriptor(blob))

    def test_the_slot_image_puts_the_blob_at_the_offset_kcore_names(self):
        kcore = (HERE.parent / "kcore/src/kcold.rs").read_text()
        want = int(next(l for l in kcore.splitlines() if l.startswith("pub const SLOT_OFFSET")).split("=")[1].strip(" ;").replace("_", ""), 16)
        self.assertEqual(kp.SLOT_OFFSET, want)
        import sysbundle
        sysimg = (HERE.parent / "kcore/src/sysimg.rs").read_text()
        bundle = int(next(l for l in sysimg.splitlines() if l.startswith("pub const BUNDLE_OFFSET")).split("=")[1].strip(" ;").replace("_", ""), 16)
        self.assertEqual((sysbundle.KCOLD_SLOT_OFFSET, sysbundle.BUNDLE_OFFSET, kp.BUNDLE_OFFSET), (want, bundle, bundle))
        layout = (HERE.parent / "boot/boot-core/src/layout.rs").read_text()
        slot = next(l for l in layout.splitlines() if l.startswith("pub const KERNEL_A:")).rstrip(");").split(",")[-1]
        self.assertEqual(int(slot.strip().replace("_", ""), 16), kp.SLOT_SIZE, "the layout's slot")
        self.assertEqual((sysbundle.SLOT_SIZE), kp.SLOT_SIZE)
        blob = kp.build_blob(body(30), [0])
        img = kp.slot_image(b"\xE9" * 100, blob)
        self.assertEqual(img[:100], b"\xE9" * 100)
        self.assertEqual(set(img[100:kp.SLOT_OFFSET]), {0xFF})
        self.assertEqual(img[kp.SLOT_OFFSET:], blob)
        with self.assertRaises(kp.PackError):
            kp.slot_image(bytes(0x40001), blob)
        with self.assertRaises(kp.PackError):
            kp.slot_image(b"", bytes(kp.BUNDLE_OFFSET - kp.SLOT_OFFSET + 1))

    def test_verify_slot_ties_the_slot_blob_to_the_descriptor_in_the_image(self):
        blob = kp.build_blob(body(30), [0])
        desc = kp.descriptor(blob)
        elf = mini_elf({b".lichen.kcold": (0x4FF30000, desc)})
        # an ESP image of one segment holding the descriptor
        img = bytes([0xE9, 1]) + bytes(22) + struct.pack("<II", 0x4FF30000, 48) + desc
        slot = kp.slot_image(img, blob)
        self.assertEqual(kp.verify_slot(slot, elf), len(blob))
        bad = bytearray(slot)
        bad[kp.SLOT_OFFSET + 270] ^= 1
        with self.assertRaises(kp.PackError):
            kp.verify_slot(bytes(bad), elf)
        with self.assertRaises(kp.PackError):
            kp.verify_slot(kp.slot_image(bytes([0xE9, 1]) + bytes(22) + struct.pack("<II", 0x4FF30000, 48) + bytes(48), blob), elf)


if __name__ == "__main__":
    unittest.main()
