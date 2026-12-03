"""#689 audit L3: after scan-out starts, the only mutable way into the display framebuffer is kernel
`dma::frame_mut` (lichen-gfx `FrameMut`, which writes back what it drew). Before scan-out, `display::paint` draws
the bring-up frame and writes the whole region back itself. This pins both: no other kernel source turns a
`ScanoutBuf`'s address into a mutable pointer, and `paint` runs only from `framebuffer`, before the DMA starts."""
import pathlib
import re
import unittest

KERNEL = pathlib.Path(__file__).resolve().parent.parent / "kernel" / "src"
# A ScanoutBuf's address made into a mutable pointer (`fb.addr() as *mut ..`, any receiver name).
MUT_FB = re.compile(r"\.addr\(\)\s+as\s+\*mut\b")
ALLOWED = {("dma.rs", "frame_mut"), ("prod/display.rs", "paint")}


def enclosing_fn(lines, i):
    for j in range(i, -1, -1):
        m = re.match(r"\s*(?:pub(?:\([a-z]+\))?\s+)?(?:unsafe\s+)?fn\s+(\w+)", lines[j])
        if m:
            return m.group(1)
    return None


def mutable_fb_sites():
    sites = set()
    for p in sorted(KERNEL.rglob("*.rs")):
        lines = p.read_text().splitlines()
        for i, line in enumerate(lines):
            if MUT_FB.search(line):
                sites.add((p.relative_to(KERNEL).as_posix(), enclosing_fn(lines, i)))
    return sites


class FramebufferAccess(unittest.TestCase):
    def test_only_frame_mut_and_the_boot_paint_make_the_framebuffer_mutable(self):
        sites = mutable_fb_sites()
        self.assertIn(("dma.rs", "frame_mut"), sites, "the guard's own site moved: update this test")
        self.assertLessEqual(sites, ALLOWED, f"a new mutable framebuffer path: {sites - ALLOWED}")

    def test_paint_runs_only_before_scan_out(self):
        src = (KERNEL / "prod" / "display.rs").read_text()
        lines = src.splitlines()
        calls = [enclosing_fn(lines, i) for i, l in enumerate(lines) if re.search(r"\bpaint\(&", l)]
        self.assertEqual(calls, ["framebuffer"], "paint must only run while the frame is prepared, before up()")
        # framebuffer() hands the source to hw::dsi::up afterwards: the DMA starts after paint.
        self.assertLess(src.index("let Some(src) = framebuffer()"), src.index("hw::dsi::up("))

    def test_the_pattern_catches_a_new_site(self):
        self.assertTrue(MUT_FB.search("let p = fb.addr() as *mut u16;"))
        self.assertFalse(MUT_FB.search("let p = fb.addr() as *const u16;"))


if __name__ == "__main__":
    unittest.main()
