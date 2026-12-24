"""#976: the kernel crate is built for size, and the functions of a context switch and a service call ask for speed one by
one. An attribute that gets lost (a rewrite, a merge, a function that moves) costs microseconds and breaks nothing, so no
other check sees it. This pins which functions carry one.

What it does not see: a new function on the way of a switch that nobody marked. Only a measurement shows that: run check-b
and compare kernel.ctx_switch and kernel.ipc.svc_rtt with perf/targets.toml (perf/README.md, "Hot functions")."""
import pathlib
import re
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
TREES = [ROOT / "kernel" / "src", ROOT / "kcore" / "src"]
SPEED = "#[optimize(speed)]"

# file: the functions that carry the attribute, each with the `impl` types and modules around it.
HOT = {
    "kernel/src/sched.rs": {"load_view", "schedule"},
    "kernel/src/pmp.rs": {"switch"},
    "kernel/src/smp.rs": {"C1Ends::send", "Link::send", "Link::try_recv"},
    "kernel/src/forward.rs": {"wait_fast", "drain_replies", "ipc"},
    "kernel/src/services.rs": {"poll"},
    "kernel/src/ipc.rs": {"syscall", "answered", "flush", "serve::Mail::answer", "serve::request", "serve::poll"},
    "kcore/src/ipc.rs": {"Router::done", "Router::svc_reply", "Router::poll", "Router::signals_pending",
                         "Router::flush_signals"},
}
# Small enough to disappear into their callers, which are in the kernel crate: they need the hint, not the attribute.
INLINE = {"kcore/src/mailbox.rs": {"Producer::push", "Consumer::pop"}}

FN = re.compile(r"^(\s*)(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:unsafe\s+)?(?:extern\s+\"C\"\s+)?fn\s+(\w+)")
MOD = re.compile(r"^(\s*)(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*\{")
IMPL = re.compile(r"^(\s*)(?:unsafe\s+)?impl(?:<[^{]*?>)?\s+(?:.*\bfor\s+)?(\w+)")


def marked(text: str, attr: str) -> list[str]:
    """The functions of one rustfmt-formatted file with `attr` among their attributes, in order."""
    lines, found = text.splitlines(), []
    for i, line in enumerate(lines):
        if line.strip() != attr:
            continue
        j = i + 1
        while lines[j].strip().startswith(("#[", "//")):
            j += 1
        fn = FN.match(lines[j])
        if fn is None:
            raise ValueError(f"line {i + 1}: {attr} is not followed by a function")
        name, indent = fn[2], len(fn[1])
        for up in reversed(lines[:i]):
            around = MOD.match(up) or IMPL.match(up)
            if around and len(around[1]) < indent:
                name, indent = f"{around[2]}::{name}", len(around[1])
        found.append(name)
    return found


class HotFunctionTests(unittest.TestCase):
    def test_the_hot_functions_are_built_for_speed(self):
        got = {}
        for tree in TREES:
            for path in sorted(tree.rglob("*.rs")):
                if names := marked(path.read_text(), SPEED):
                    self.assertEqual(len(names), len(set(names)), path)
                    got[str(path.relative_to(ROOT))] = set(names)
        self.assertEqual(got, HOT, "measure kernel.ctx_switch and kernel.ipc.svc_rtt (check-b), then change the list")

    def test_the_mailbox_ends_carry_the_inline_hint(self):
        for path, want in INLINE.items():
            self.assertLessEqual(want, set(marked((ROOT / path).read_text(), "#[inline]")), path)

    def test_a_name_carries_the_impl_and_the_module_around_it(self):
        src = ("impl Port for Direct {\n    fn answer(&mut self) {}\n}\npub mod serve {\n    impl Port for Mail<'_> {\n"
               "        #[optimize(speed)]\n        // why\n        #[cold]\n        fn answer(&mut self) {}\n    }\n\n"
               "    #[optimize(speed)]\n    pub fn poll(l: &mut Link) {}\n}\n\n#[optimize(speed)]\npub fn flush() {}\n"
               "impl<const P: usize> Router<P> {\n    #[optimize(speed)]\n    fn done(&mut self) {}\n}\n")
        self.assertEqual(marked(src, SPEED), ["serve::Mail::answer", "serve::poll", "flush", "Router::done"])
        self.assertEqual(marked(src.replace(SPEED, "", 1), SPEED), ["serve::poll", "flush", "Router::done"])


if __name__ == "__main__":
    unittest.main()
