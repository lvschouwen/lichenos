"""rev-748 L2: the PSRAM link places v3/build.sh links apps for (PTEXT0, PTEND, PDATA0, PDEND, PSTRIDE, PLEN, PLACES)
are kcore palloc's (EXEC_LINK, DATA_LINK, LINK_STRIDE, LINK_REGION, LINK_PLACES over CACHED_BASE). A drift would still
link (app.ld.in only checks the build.sh windows) and fail only on the badge, when the kernel refuses the image
(`PlaceError::Window`); this catches it in the gate."""
import pathlib
import re
import unittest

V3 = pathlib.Path(__file__).resolve().parent.parent
BUILD_SH = V3 / "build.sh"
PALLOC = V3 / "kcore" / "src" / "palloc.rs"

NUM = r"(0x[0-9A-Fa-f_]+|[0-9_]+)"


def number(s: str) -> int:
    return int(s.replace("_", ""), 0)


def build_sh_values(src: str) -> dict:
    """`NAME=$((0x...))` and `NAME=16` assignments of the place variables."""
    out = {}
    for name in ["PTEXT0", "PTEND", "PDATA0", "PDEND", "PSTRIDE", "PLEN", "PLACES"]:
        m = re.findall(r"(?:^|[\s;])" + name + r"=(?:\$\(\(" + NUM + r"\)\)|" + NUM + r")(?=[\s;]|$)", src, re.M)
        if len(m) != 1:
            raise ValueError(f"build.sh: {name} assigned {len(m)} times")
        out[name] = number(m[0][0] or m[0][1])
    return out


def palloc_values(src: str) -> dict:
    """The scalar and pair consts the link places come from, written as literals in palloc.rs."""
    out = {}
    for name in ["CACHED_BASE", "LINK_STRIDE", "LINK_REGION", "LINK_PLACES"]:
        m = re.findall(r"pub const " + name + r": usize = " + NUM + r";", src)
        if len(m) != 1:
            raise ValueError(f"palloc.rs: {name} not a single literal")
        out[name] = number(m[0])
    for name in ["EXEC_LINK", "DATA_LINK"]:
        m = re.findall(r"pub const " + name + r": \(usize, usize\) = \(" + NUM + r", " + NUM + r"\);", src)
        if len(m) != 1:
            raise ValueError(f"palloc.rs: {name} not a single literal pair")
        out[name] = (number(m[0][0]), number(m[0][1]))
    return out


def mismatches(build: dict, k: dict) -> list:
    base = k["CACHED_BASE"]
    want = {
        "PTEXT0": base + k["EXEC_LINK"][0],
        "PTEND": base + k["EXEC_LINK"][0] + k["EXEC_LINK"][1],
        "PDATA0": base + k["DATA_LINK"][0],
        "PDEND": base + k["DATA_LINK"][0] + k["DATA_LINK"][1],
        "PSTRIDE": k["LINK_STRIDE"],
        "PLEN": k["LINK_REGION"],
        "PLACES": k["LINK_PLACES"],
    }
    return [f"{n}: build.sh {build[n]:#x}, palloc {w:#x}" for n, w in want.items() if build[n] != w]


class LinkPlaces(unittest.TestCase):
    def test_build_sh_links_the_places_palloc_reserves(self):
        build = build_sh_values(BUILD_SH.read_text())
        k = palloc_values(PALLOC.read_text())
        self.assertEqual(mismatches(build, k), [])


LIFE = V3 / "kcore" / "src" / "life.rs"


def group_values(build_src: str, life_src: str) -> list:
    """#749: build.sh's group rules (GFIRST, GMAX) against kcore life's GROUP_FIRST, GROUP_MAX_LOG2."""
    out = []
    for sh, rs, ty in [("GFIRST", "GROUP_FIRST", "usize"), ("GMAX", "GROUP_MAX_LOG2", "u32")]:
        b = re.findall(r"(?:^|[\s;])" + sh + r"=([0-9]+)(?=[\s;]|$)", build_src, re.M)
        k = re.findall(r"pub const " + rs + r": " + ty + r" = ([0-9]+);", life_src)
        if len(b) != 1 or len(k) != 1:
            raise ValueError(f"{sh} / {rs} not a single literal")
        out.append((sh, int(b[0]), int(k[0])))
    return [f"{n}: build.sh {b}, life {k}" for n, b, k in out if b != k]


class Groups(unittest.TestCase):
    def test_build_sh_takes_the_groups_life_takes(self):
        self.assertEqual(group_values(BUILD_SH.read_text(), LIFE.read_text()), [])

    def test_a_drifted_group_rule_is_found(self):
        bad = re.sub(r"GMAX=[0-9]+", "GMAX=4", BUILD_SH.read_text())
        self.assertEqual(group_values(bad, LIFE.read_text()), ["GMAX: build.sh 4, life 3"])


class SelfTest(unittest.TestCase):
    def test_a_drifted_window_end_is_found(self):
        k = palloc_values(PALLOC.read_text())
        src = BUILD_SH.read_text()
        good = build_sh_values(src)
        bad = re.sub(r"PDEND=\$\(\(0x[0-9A-Fa-f]+\)\)", "PDEND=$((0x48800000))", src)
        self.assertNotEqual(bad, src, "PDEND not found in build.sh")
        self.assertEqual(mismatches(build_sh_values(bad), k), [f"PDEND: build.sh 0x48800000, palloc {good['PDEND']:#x}"])

    def test_a_moved_window_in_palloc_is_found(self):
        k = palloc_values(PALLOC.read_text())
        k["DATA_LINK"] = (k["DATA_LINK"][0], k["DATA_LINK"][1] - 0x1_0000)
        self.assertEqual(len(mismatches(build_sh_values(BUILD_SH.read_text()), k)), 1)

    def test_a_missing_or_doubled_assignment_is_an_error(self):
        with self.assertRaises(ValueError):
            build_sh_values("PTEXT0=$((0x48300000))")
        with self.assertRaises(ValueError):
            palloc_values("pub const LINK_STRIDE: usize = 0x2_0000;")


if __name__ == "__main__":
    unittest.main()
