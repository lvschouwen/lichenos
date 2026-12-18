"""Option A (#864): a publisher is trusted only by a key press at the badge. The places in the kernel and kcore that
can put a key into a trust store are a short list; any other file that builds a `TrustStore` or a `PublisherKey`, or
adds to a store, fails here until it is reviewed and listed."""
import pathlib
import re
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent

# file -> why it may hold or change a trust store
ALLOWED = {
    "kcore/src/apppkg.rs": "the store type and the package format",
    "kcore/src/sigdomain.rs": "the key type",
    "kcore/src/pubtrust.rs": "the gate: the only add, behind the press",
    "kcore/src/instjob.rs": "the install job around the gate",
    "kcore/src/appinstall.rs": "plan() reads a store",
    "kcore/src/systemsvc.rs": "load/save the saved store; revoke removes",
    "kcore/src/pkgcmd.rs": "the sys-dev console words (jobcmd, dev images only, guarded in check.sh)",
    "kernel/src/prod/pkginstall.rs": "the production install glue; its only add is the sys-dev console word `pkg add` (test below)",
    "kernel/src/prod/system.rs": "the host's pass-through to pkginstall",
}
PATTERN = re.compile(r"\b(TrustStore|PublisherKey)\b")


class TrustPaths(unittest.TestCase):
    def test_only_listed_files_touch_a_trust_store(self):
        found = set()
        for top in ("kernel/src", "kcore/src", "abi/src"):
            for f in (ROOT / top).rglob("*.rs"):
                rel = f.relative_to(ROOT).as_posix()
                if "/tests" in rel or rel.endswith("tests.rs"):
                    continue
                if PATTERN.search(f.read_text()):
                    found.add(rel)
        self.assertEqual(sorted(found - ALLOWED.keys()), [], "a file that handles publisher trust is not listed")
        self.assertEqual(sorted(ALLOWED.keys() - found), [], "a listed file no longer handles trust: shrink the list")

    def test_the_gate_is_the_only_adder_in_production_code(self):
        # every `.add(` in the listed files, whatever the binding is called (review-864 L7): the gate adds after the press,
        # the loader puts saved keys back, and the kernel glue adds only in the sys-dev console's functions
        adders = set()
        for rel in ALLOWED:
            body = (ROOT / rel).read_text().split("#[cfg(test)]")[0]
            if re.search(r"\.(add|set_slot)\(", body):
                adders.add(rel)
        self.assertEqual(
            sorted(adders),
            [
                "kcore/src/apppkg.rs",
                "kcore/src/pubtrust.rs",
                "kcore/src/systemsvc.rs",
                "kernel/src/prod/pkginstall.rs",
            ],
        )
        glue = (ROOT / "kernel/src/prod/pkginstall.rs").read_text().split("#[cfg(test)]")[0]
        dev_only = {"dev_word", "with_dev", "persistent", "answer"}
        for m in re.finditer(r"\.(add|set_slot)\(", glue):
            fn = glue.rindex("fn ", 0, m.start())
            name = re.match(r"fn (\w+)", glue[fn:]).group(1) if re.match(r"fn \w+", glue[fn:]) else "save"
            self.assertIn(name, dev_only, "a trust add outside the sys-dev console's functions")
            # the add sits in a sys-dev-only item: its attribute, or a cfg block / statement above it inside the function
            head = glue[glue.rindex("\n\n", 0, fn) : m.start()]
            self.assertIn('#[cfg(feature = "sys-dev")]', head, f"{name} is not sys-dev only")


    def test_the_press_is_the_only_caller_of_the_gate_input_in_the_kernel(self):
        callers = [
            f.relative_to(ROOT).as_posix()
            for f in (ROOT / "kernel/src").rglob("*.rs")
            if re.search(r"\bjob\.input\(", f.read_text())
        ]
        self.assertEqual(callers, ["kernel/src/prod/pkginstall.rs"])
        text = (ROOT / "kernel/src/prod/pkginstall.rs").read_text()
        self.assertEqual(len(re.findall(r"\bjob\.input\(", text)), 1)
        # it is reached from the key scan only
        scan = (ROOT / "kernel/src/prod/input.rs").read_text()
        self.assertIn("pkginstall::on_key", scan)
        sys = (ROOT / "kernel/src/prod/system.rs").read_text()
        self.assertNotIn("on_key", sys)
        self.assertNotIn("answer(", sys)


if __name__ == "__main__":
    unittest.main()
