"""#689 audit L3, review-684-s6b L3: after scan-out starts, the only mutable way into the display framebuffer is
kernel `dma::frame_mut` (lichen-gfx `FrameMut`, which writes back what it drew).

The type system does most of it: `ScanoutBuf::addr()` is an opaque `FbAddr` that never becomes an integer or a
pointer outside the platform crate (compile_fail doc tests in platform `dma.rs`), so the pixels are reached only
through `ScanoutBuf`'s unsafe views. What a type cannot say is pinned here, by whole-file search (no per-line regex):

- the views `region_words` and `draw_parts` are called only by the boot paint (before the DMA starts) and by
  `frame_mut`, the exact number of times; the scan-out ring writer `write_ring` (slack only, #632) and the cached
  reader `read_pixels` only by the display's boot ring and the compositor's flip and checks;
- the framebuffer's fixed address cannot be rebuilt from its constants: they appear only in the files that define,
  assert or deny-test it."""
import pathlib
import re
import unittest

V3 = pathlib.Path(__file__).resolve().parent.parent
TREES = [V3 / "kernel" / "src", V3 / "platform" / "esp32p4" / "src", V3 / "kcore" / "src"]

# Calls of the unsafe views (whitespace and newlines allowed between the name and the parenthesis).
VIEW = re.compile(r"\.\s*(region_words|draw_parts|write_ring|read_pixels)\s*\(", re.S)
VIEW_CALLS = {
    "kernel/src/dma.rs": {"draw_parts": 1},  # frame_mut
    # paint, before scan-out; the ring (#632) written once at boot, before scan-out; and the display service's flip (#790,
    # `ring_to`: the ring in internal SRAM since #917, never a frame pixel; flip and the #795 restore after an uncertain
    # flip share it)
    "kernel/src/prod/display.rs": {"region_words": 1, "draw_parts": 1, "write_ring": 2},
    # #632: the flip (`point`, the ring in internal SRAM since #917, never a frame pixel) and the two read-only checks
    "kernel/src/prod/compositor.rs": {"write_ring": 1, "read_pixels": 2},
    # #917: read-only chip reads of one row each, right after `drop_lines` wrote the row back and dropped it, so every
    # read fills its line from the chip (the uncached alias cannot be read under the MSPI ECC): gfxbench's frame CRC and
    # the #916 screen capture
    "kernel/src/prod/gfxbench.rs": {"read_pixels": 1},
    "kernel/src/prod/shot.rs": {"read_pixels": 1},
}

# The framebuffers' address constants, and their cached addresses as literals (FB0 0x4801_0000, FB1 0x4812_0000, #748).
# Also what rebuilds them (review-684-s6b L4): kcore's KERNEL_PSRAM base plus FB_PAGE, and their physical offsets
# (0x1_0000, 0x12_0000) added to the cached base. The offsets alone are not searched since #748: 0x1_0000 is every 64 KB
# length and page in the tree (rev-748 L3).
_END = r"(?![0-9A-Fa-f_])"
CONST = re.compile(
    r"\b(DISPLAY_FB1?_CACHED|PSRAM_DISPLAY_FB1?|DISPLAY_FB1?|KERNEL_PSRAM|FB_PAGE)\b"
    r"|\b0x48(01|12)_?0000" + _END + r"|\b(CACHED_BASE|PSRAM_CACHED)\s*\+\s*0x(1_?0000|12_?0000)" + _END,
    re.S,
)
CONST_FILES = {
    "kcore/src/palloc.rs",  # defines DISPLAY_FB, DISPLAY_FB1, KERNEL_PSRAM and FB_PAGE
    "abi/src/svc/display.rs",  # the wire's FRAME_ADDR literals (a kcore const assert pins them to palloc)
    "kcore/src/gfxwin.rs",  # the gfx service's back-buffer window, by flip state (#790)
    "kcore/src/gfxwin/tests.rs",  # its tests
    "kcore/src/image.rs",  # refuses an image placed in KERNEL_PSRAM
    "kcore/src/palloc/tests.rs",  # allocator tests keep off it
    "platform/esp32p4/src/mem.rs",  # defines PSRAM_DISPLAY_FB(1) and DISPLAY_FB(1)_CACHED
    "platform/esp32p4/src/dma.rs",  # the map's host tests
    "platform/esp32p4/src/psram/map.rs",  # write-back host tests (a range value)
    "platform/esp32p4/src/dsi/tests.rs",  # scan-out host tests (a Source value)
    "kernel/src/dma.rs",  # the DmaMap's framebuffer span (map(), the claim checks it)
    "kernel/src/bringup_map.rs",  # const asserts (check only)
    "kernel/src/bringup_u.rs",  # U deny rows: U loads it and must fault (check only)
    "kernel/src/bringup_apm.rs",  # DMA map deny rows (check only)
}


def strip_comments(src: str) -> str:
    """Drop // and /* */ comments (doc comments too); string literals are kept as they are."""
    src = re.sub(r"/\*.*?\*/", "", src, flags=re.S)
    return re.sub(r"//[^\n]*", "", src)


def sources():
    for tree in TREES:
        for p in sorted(tree.rglob("*.rs")):
            yield p.relative_to(V3).as_posix(), p.read_text()


def view_calls(files):
    found = {}
    for name, src in files:
        for m in VIEW.finditer(strip_comments(src)):
            found.setdefault(name, {}).setdefault(m.group(1), 0)
            found[name][m.group(1)] += 1
    return found


def const_files(files):
    return {name for name, src in files if CONST.search(strip_comments(src))}


class FramebufferAccess(unittest.TestCase):
    def test_the_views_are_called_only_by_frame_mut_and_the_boot_paint(self):
        self.assertEqual(view_calls(sources()), VIEW_CALLS)

    def test_the_address_constants_stay_in_their_files(self):
        found = const_files(sources())
        self.assertLessEqual(found, CONST_FILES, f"the framebuffer's address used in {found - CONST_FILES}")
        self.assertIn("platform/esp32p4/src/mem.rs", found, "the definition moved: update this test")

    def test_paint_runs_only_before_scan_out(self):
        src = strip_comments((V3 / "kernel" / "src" / "prod" / "display.rs").read_text())
        self.assertEqual(len(re.findall(r"\bpaint\s*\(", src)), 2, "the definition and one call")
        self.assertLess(src.index("paint(&mut fb)"), src.index("hw::dsi::up("), "paint runs before the DMA starts")


class SelfTest(unittest.TestCase):
    """review-684-s6b L3 (a)-(d): what the old per-line regex missed. (a)-(c) no longer compile (platform doc tests);
    the views and constants are found however they are spelled."""

    def test_a_view_call_anywhere_else_is_found(self):
        files = [("kernel/src/prod/status.rs", "let (px, _) = unsafe { fb\n    .draw_parts() };")]
        self.assertEqual(view_calls(files), {"kernel/src/prod/status.rs": {"draw_parts": 1}})

    def test_a_second_call_in_an_allowed_file_is_found(self):
        files = [("kernel/src/dma.rs", "fb.draw_parts(); let c = || unsafe { fb.draw_parts() };")]
        self.assertNotEqual(view_calls(files), {"kernel/src/dma.rs": {"draw_parts": 1}})

    def test_the_constants_are_found_split_cast_or_spelled_out(self):
        for src in [
            "let p = hw::mem::DISPLAY_FB_CACHED as *mut u16;",  # (d) cast directly
            "let p = (CACHED_BASE + palloc::DISPLAY_FB.0)\n    as usize as *mut u16;",  # (b) (c) (d)
            "let a = hw::mem::DISPLAY_FB_CACHED;\nlet p = a as *mut u16;",  # (a) via a binding
            "let p = 0x4801_0000 as *mut u16;",
            "let p = 0x48010000usize as *mut u16;",
            "let p = 0x4812_0000 as *mut u16;",  # FB1 (#748)
            "let fb1 = palloc::DISPLAY_FB1;",
        ]:
            self.assertEqual(const_files([("kernel/src/prod/status.rs", src)]), {"kernel/src/prod/status.rs"}, src)

    def test_the_pieces_it_can_be_rebuilt_from_are_found(self):
        for src in [
            "let p = (CACHED_BASE + palloc::KERNEL_PSRAM.0 + palloc::FB_PAGE) as *mut u16;",
            "let a = CACHED_BASE + lichen_kcore::palloc::KERNEL_PSRAM.0;",
            "let off = palloc::FB_PAGE;",
            "let p = (CACHED_BASE + 0x1_0000) as *mut u16;",  # FB0's offset next to a base (rev-748 L3)
            "let p = (hw::mem::PSRAM_CACHED + 0x10000) as *mut u16;",
            "let p = (palloc::CACHED_BASE +\n 0x12_0000) as *mut u16;",  # FB1's
        ]:
            self.assertEqual(const_files([("kernel/src/prod/status.rs", src)]), {"kernel/src/prod/status.rs"}, src)
        # A longer literal that only starts the same is not the address, and the pre-#748 one is free again.
        for src in [
            "let a = 0x4801_0000_0000u64;",
            "let a = 0x4841_0000;",
            "let len = 0x1_0000;",  # the offset alone is any 64 KB length
            "let a = CACHED_BASE + 0x1_0000_0000;",
            "let a = CACHED_BASE + 0x10_0000;",
        ]:
            self.assertEqual(const_files([("kernel/src/x.rs", src)]), set(), src)

    def test_comments_do_not_count(self):
        files = [("kernel/src/prod/status.rs", "// DISPLAY_FB_CACHED and fb.draw_parts()\n/* 0x4801_0000 */")]
        self.assertEqual(const_files(files), set())
        self.assertEqual(view_calls(files), {})


if __name__ == "__main__":
    unittest.main()
