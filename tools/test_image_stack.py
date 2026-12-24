"""image_stack.py on synthetic objdump text: what must fail, fails (#970)."""
import contextlib
import io
import os
import pathlib
import re
import struct
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import image_stack as im  # noqa: E402

# _start with an assembler label in it, a call through a vtable word (0xc) and a tail call through one
DIS = """
48000000 <_start>:
48000000:      	auipc	t0, 0x1

48000004 <.Lpcrel_hi1>:
48000004:      	jal	0x48000010 <app_main>
48000008:      	unimp

48000010 <app_main>:
48000010:      	addi	sp, sp, -0x100
48000012:      	jal	0x48000040 <work>
48000014:      	addi	sp, sp, 0x100
48000016:      	ret

48000040 <work>:
48000040:      	addi	sp, sp, -0x40
48000042:      	lw	a5, 0xc(a1)
48000044:      	jalr	a5
48000046:      	addi	sp, sp, 0x40
48000048:      	ret

48000060 <target>:
48000060:      	addi	sp, sp, -0x200
48000062:      	addi	sp, sp, 0x200
48000064:      	ret
"""
WORDS = {0x48000060}
RULE = {"from": ["work"], "to": ["target"], "reason": "a test"}


def image(dis=DIS, words=WORDS, names=None):
    return im.Image(dis.splitlines(), words, names or {})


def rules(call=(RULE,), **more):
    return im.Rules({"call": list(call), **more})


class Judge(unittest.TestCase):
    def need(self, img, r=None, room=1 << 20):
        return im.judge(img, r or rules(), room)[0][1]

    def refused(self, text, img, r=None):
        with self.assertRaises(im.Refused) as e:
            self.need(img, r)
        self.assertIn(text, str(e.exception))

    def test_the_path_goes_through_an_assembler_label_and_a_pointer(self):
        (_, need, room, path), = im.judge(image(), rules(), 4096)
        self.assertEqual((need, room), (0x100 + 0x40 + 0x200, 4096))
        self.assertEqual(path, ("_start", "app_main", "work", "target"))

    def test_a_call_through_a_pointer_that_is_not_listed_fails(self):
        self.refused("call through a pointer in `work`", image(), rules([dict(RULE, **{"from": ["other"]})]))

    def test_another_call_in_a_listed_function_fails(self):
        """The list is per function: without the number, a second call to anywhere would pass (review of #970, H1)."""
        two = DIS.replace("48000046:", "48000045:      \tjalr\ts1\n48000046:")
        self.refused("`work` has 2 calls through a pointer, image_stack.toml says 1", image(two))
        said = rules([dict(RULE, calls={"wo*": 2})])
        self.assertEqual(self.need(image(two), said), 0x100 + 0x40 + 0x200)
        self.refused("has 1 calls through a pointer, image_stack.toml says 2", image(), said)
        # two entries for one function must agree
        self.refused("says 1 and 2", image(two), rules([RULE, dict(RULE, calls={"work": 2})]))
        for bad in (0, -1, True, "2"):
            with self.assertRaises(im.Refused):
                rules([dict(RULE, calls={"work": bad})])

    def test_a_jump_to_a_label_outside_the_function_fails(self):
        inside = DIS.replace("48000048:", "48000047:      \tbeqz\ta0, 0x48000042 <.Lpcrel_hi9>\n48000048:")
        self.assertEqual(self.need(image(inside)), 0x100 + 0x40 + 0x200)
        for op in ("jal", "j", "beqz\ta0,", "jalr\t0x20(ra)"):
            away = DIS.replace("48000048:", f"48000047:      \t{op}\t0x48000062 <.Ltmp3>\n48000048:")
            self.refused("jumps into another", image(away))

    def test_a_tail_call_through_a_pointer_counts(self):
        tail = DIS.replace("jalr\ta5\n48000046:      \taddi\tsp, sp, 0x40\n48000048:      \tret", "jr\ta5")
        self.assertNotEqual(tail, DIS)
        self.assertEqual(self.need(image(tail)), 0x100 + 0x40 + 0x200)
        self.refused("call through a pointer in `work`", image(tail), rules([dict(RULE, **{"from": []})]))

    def test_a_jump_table_is_no_call(self):
        plain = DIS.replace("lw\ta5, 0xc(a1)", "lw\ta5, 0x0(a1)").replace("jalr\ta5", "jr\ta5")
        table = plain.replace("48000042:", "48000041:      \tadd\ta1, a1, a0\n48000042:")
        self.assertNotEqual(table, plain)
        # the table is a data word that points into `work`
        self.assertEqual(self.need(image(table, {0x48000046}), rules([])), 0x100 + 0x40)
        # without a table it may be the first word of a vtable, and just after the frame was given back it is a tail call
        self.refused("call through a pointer", image(table, set()), rules([]))
        # without an index in the address it is the first word of a vtable, whatever tables the function has besides
        self.refused("call through a pointer", image(plain, {0x48000046}), rules([]))
        late = table.replace("48000042:", "48000041:      \tmv\ta1, s0\n48000042:")
        self.refused("call through a pointer", image(late, {0x48000046}), rules([]))
        popped = table.replace("48000044:      \tjr", "48000043:      \taddi\tsp, sp, 0x40\n48000044:      \tjr")
        self.refused("call through a pointer", image(popped, {0x48000046}), rules([]))

    def test_a_new_target_of_a_listed_call_fails(self):
        new = DIS + "\n48000080 <newcomer>:\n48000080:      \tret\n"
        self.refused("address of `newcomer` is taken", image(new, WORDS | {0x48000080}))

    def test_a_list_entry_that_finds_no_target_fails_unless_it_says_why(self):
        self.refused("none of the functions", image(words=set()))
        self.assertEqual(self.need(image(words=set()), rules([dict(RULE, empty="nobody sets it")])), 0x140)

    def test_recursion_fails_unless_it_is_listed_and_then_counts_that_often(self):
        rec = DIS.replace("48000062:      \taddi\tsp, sp, 0x200", "48000062:      \tjal\t0x48000040 <work>")
        self.refused("recursion that is not on the list", image(rec))
        listed = rules(recursion=[{"function": "work", "times": 3, "reason": "a test"}])
        self.assertEqual(self.need(image(rec), listed), 0x100 + 3 * (0x40 + 0x200))

    def test_a_function_that_calls_itself_is_recursion_and_a_loop_to_its_start_is_not(self):
        own = DIS.replace("48000062:      \taddi\tsp, sp, 0x200", "48000062:      \tjal\t0x48000060 <target>")
        self.refused("recursion that is not on the list", image(own))
        loop = own.replace("jal\t0x48000060", "j\t0x48000060")
        self.assertEqual(self.need(image(loop)), 0x100 + 0x40 + 0x200)

    def test_a_missing_start_or_callee_fails(self):
        self.refused("no `_start`", image(DIS.replace("<_start>", "<begin>")))
        self.refused("unknown callee `gone`", image(DIS.replace("0x48000040 <work>", "0x48000040 <gone>")))

    def test_a_frame_of_unknown_size_fails(self):
        for line in ("sub\tsp, sp, a2", "mv\tsp, a2", "andi\tsp, sp, -0x40", "add\tsp, sp, a2"):
            self.refused("unknown frame", image(DIS.replace("addi\tsp, sp, -0x200", line)))

    def test_a_frame_built_with_a_shift_is_known(self):
        big = DIS.replace("addi\tsp, sp, -0x200", "li\ta4, 0x1b\n48000061:      \tslli\ta4, a4, 0x8\n"
                          "48000061:      \tsub\tsp, sp, a4")
        self.assertEqual(self.need(image(big)), 0x100 + 0x40 + 27 * 256)

    def test_a_jump_into_another_function_fails(self):
        self.refused("jumps into another", image(DIS.replace("<work>\n48000014", "<work+0x2>\n48000014")))

    def test_two_functions_of_one_name_fail(self):
        with self.assertRaises(im.Refused):
            image(DIS + "\n48000080 <work>:\n48000080:      \tret\n")

    def test_a_piece_the_compiler_cut_out_has_the_calls_of_its_callers(self):
        cut = DIS.replace("48000044:      \tjalr\ta5", "48000044:      \tjal\tt0, 0x48000080 <OUTLINED_FUNCTION_3>") + (
            "\n48000080 <OUTLINED_FUNCTION_3>:\n48000080:      \tlw\ta3, 0x18(a3)\n48000082:      \tjalr\ta3\n"
            "48000084:      \tjr\tt0\n")
        self.assertEqual(self.need(image(cut)), 0x100 + 0x40 + 0x200)
        self.refused("call through a pointer in `work`", image(cut), rules([dict(RULE, **{"from": []})]))
        # a second way into the same piece is a second call
        again = cut.replace("48000046:", "48000045:      \tjal\tt0, 0x48000080 <OUTLINED_FUNCTION_3>\n48000046:")
        self.refused("`work` has 2 calls through a pointer", image(again))
        low = cut.replace("48000084", "48000083:      \taddi\tsp, sp, -0x10\n48000084")
        self.refused("unknown frame", image(low))

    def test_a_stack_switch_is_judged_in_two_parts(self):
        dis = DIS.replace("48000012:      \tjal", "48000011:      \tmv\tsp, a2\n48000012:      \tjal")
        switch = {"from": "app_main", "to": "work", "room": "kcore/src/image.rs:STACK_RESERVE", "reason": "a test"}
        self.assertEqual([(w, n, r) for w, n, r, _ in im.judge(image(dis), rules(switch=[switch]), 8192)],
                         [("", 0x100, 8192), (" on its own stack", 0x240, 4096)])
        self.refused("unknown frame", image(dis))
        wrong = dict(switch, to="target")
        self.refused("is not what the list says", image(dis), rules(switch=[wrong]))

    def test_an_entry_needs_a_reason(self):
        with self.assertRaises(im.Refused):
            rules([dict(RULE, reason=" ")])


def elf(sections):
    """A small ELF32 with the given (name, flags, address, bytes) sections."""
    names = b"\0" + b"".join(n + b"\0" for n, *_ in sections) + b".shstrtab\0"
    body, heads, off = b"", [b"\0" * 40], 52
    for n, flags, addr, data in [*sections, (b".shstrtab", 0, 0, names)]:
        heads.append(struct.pack("<10I", names.index(n + b"\0"), 1, flags, addr, off + len(body), len(data), 0, 0, 4, 0))
        body += data
    top = b"\x7fELF\x01\x01\x01" + b"\0" * 9 + struct.pack("<HHIIIIIHHHHHH", 2, 243, 1, 0, 0, off + len(body), 0, 52, 32,
                                                          0, 40, len(heads), len(heads) - 1)
    return top + body + b"".join(heads)


def manifest(heap):
    return struct.pack("<IHIIIIIHH", 0x4E414D4C, 1, 1, 0, 0, heap, 0, 4, 50) + b"\x01\x00a" + b"\x01\x001"


def app_elf(heap, start=0x48600100, text=b"code"):
    header = struct.pack("<6I", 0x5050414C, 1, 0, start, 0, 0x10000)
    return elf([(b".header", 2, 0x48300000, header), (b".text", 6, 0x48300018, text), (b".rodata", 2, 0x48300020, b"ro"),
                (b".data", 3, 0x48600000, b"data"), (b".lichen.manifest", 0, 0, manifest(heap))])


class Rooms(unittest.TestCase):
    def test_the_room_of_a_card_app_is_what_its_heap_leaves(self):
        self.assertEqual(im.app_room(app_elf(0)), (0xFF00, 0xFF00))
        self.assertEqual(im.app_room(app_elf(16 << 10)), (0xFF00, 0xFF00 - (16 << 10)))
        self.assertEqual(im.app_room(app_elf(128 << 10)), (0xFF00, 4096))  # the kernel keeps STACK_RESERVE free
        self.assertEqual(im.app_room(app_elf(2 << 20)), (0xFF00, 0xFF00))  # a heap block of its own

    def test_what_cannot_be_judged_fails_for_our_examples_and_warns_for_others(self):
        with tempfile.TemporaryDirectory() as d, mock.patch.object(im, "read_image", lambda *_: image()):
            path = pathlib.Path(d) / "one"
            path.write_bytes(app_elf(0))
            for listed, ours, want, text in ((True, True, True, "(ok)"), (True, False, True, "(ok)"),
                                             (False, False, True, "WARNING: one: its stack cannot"),
                                             (False, True, False, "one: FAIL: ")):
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    self.assertEqual(im.app("objdump", path, rules([RULE] if listed else []), ours), want)
                self.assertIn(text, out.getvalue())

    def test_examples_are_ours(self):
        for what, ours in (("examples", True), ("app", False)):
            with mock.patch.object(im, "app", return_value=True) as app, \
                    mock.patch.object(im, "find_objdump", return_value="objdump"):
                self.assertEqual(im.main(["image_stack.py", what] + ([] if ours else ["x"])), 0)
            self.assertEqual({c.args[3] for c in app.call_args_list}, {ours})

    def test_the_heap_limits_are_the_abis(self):
        src = (im.ROOT / "abi" / "src" / "manifest.rs").read_text()
        self.assertIn("pub const SD_LIMITS: Limits = Limits { heap_max: 1 << 20,", src)
        self.assertEqual(im.HEAP_IN_PLACE_MAX, 1 << 20)
        self.assertIn("pub const SVC_HEAP_BLOCK_MIN: u32 = 64 << 10;", src)
        self.assertEqual(im.SVC_HEAP_BLOCK_MIN, 64 << 10)

    def test_a_constant_that_is_gone_fails(self):
        self.assertEqual(im.constant("apps/net-svc/src/main.rs:STACK"), 32 * 1024)
        with self.assertRaises(im.Refused):
            im.constant("apps/net-svc/src/main.rs:NO_SUCH")


class Bundle(unittest.TestCase):
    """`bundle` over a temporary tree with one service, its images made here and its code DIS."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = pathlib.Path(self.tmp.name)
        self.shipped = root / "images" / "sys-one-svc.elf"
        self.built = root / "target" / "app-sys-one-svc-esp32p4" / im.TARGET / "release" / "one-svc"
        for p in (self.shipped, self.built):
            p.parent.mkdir(parents=True)
        spec = root / "spec.json"
        spec.write_text('{"images": [{"elf": "sys-one-svc.elf", "role": "service", "window": "system", "place": 2}]}')
        for name, value in (("ROOT", root), ("IMAGES", root / "images"), ("SPEC", spec)):
            p = mock.patch.object(im, name, value)
            p.start()
            self.addCleanup(p.stop)
        p = mock.patch.object(im, "read_image", lambda *_: image())
        p.start()
        self.addCleanup(p.stop)
        row = im.sysbundle.SYS_TABLE[2]
        self.end = im.sysbundle.CACHED_BASE + row[2] + row[3]

    def run_bundle(self, room, only=(), built=None, heap=0):
        self.shipped.write_bytes(app_elf(heap, self.end - room))
        self.built.write_bytes(built or self.shipped.read_bytes())
        return self.again(only)

    def again(self, only=()):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            ok = im.bundle("objdump", only, rules())
        return ok, out.getvalue()

    def test_it_fits_to_the_byte_and_one_less_fails(self):
        need = 0x100 + 0x40 + 0x200
        ok, out = self.run_bundle(need)
        self.assertTrue(ok, out)
        self.assertIn(f"one-svc: needs {need} of {need} bytes", out)
        self.assertIn("WARNING", out)
        self.assertIn("512 target", out)
        ok, out = self.run_bundle(need - 1)
        self.assertFalse(ok)
        self.assertIn("does not fit", out)

    def test_a_heap_that_may_reach_the_stack_warns_and_does_not_fail(self):
        need = 0x100 + 0x40 + 0x200
        with mock.patch.object(im, "constant", return_value=need):
            ok, out = self.run_bundle(8192, heap=8192)
        self.assertTrue(ok)
        self.assertNotIn("WARNING", out)  # what is left is just enough
        with mock.patch.object(im, "constant", return_value=need - 1):
            ok, out = self.run_bundle(8192, heap=8192)
        self.assertTrue(ok, out)
        self.assertIn(f"its heap may grow until {need - 1} bytes are left, its stack needs {need} (#978)", out)
        self.assertNotIn("(ok)", out)

    def test_an_eighth_free_does_not_warn(self):
        self.assertNotIn("WARNING", self.run_bundle(1024)[1])

    def test_a_missing_image_or_build_fails(self):
        self.assertFalse(self.again()[0])
        self.assertTrue(self.run_bundle(4096)[0])
        self.built.unlink()
        self.assertFalse(self.again()[0])

    def test_other_code_than_the_image_that_ships_fails(self):
        ok, out = self.run_bundle(4096, built=app_elf(0, self.end - 4096, b"else"))
        self.assertFalse(ok)
        self.assertIn("differ in .text", out)

    def test_a_name_that_is_not_in_the_bundle_fails(self):
        with self.assertRaises(im.Refused):
            self.run_bundle(4096, ["two-svc"])

    def test_a_toolchain_without_objdump_fails(self):
        with tempfile.TemporaryDirectory() as empty, contextlib.redirect_stdout(io.StringIO()) as out, \
                mock.patch.object(im.subprocess, "run", return_value=mock.Mock(stdout=empty)):
            self.assertEqual(im.main(["image_stack.py", "bundle"]), 1)
        self.assertIn("no llvm-objdump", out.getvalue())


class Documents(unittest.TestCase):
    def test_the_abi_document_names_the_service_places_of_the_bundle(self):
        import json
        places = {e["elf"]: e["place"] for e in json.loads(im.SPEC.read_text())["images"] if e["role"] == "service"}
        found = 0
        for line in (im.ROOT / "docs" / "abi.md").read_text().splitlines():
            m = re.search(r"service place (\d+)", line)
            crate = re.search(r"apps/([a-z]+-svc)", line)
            if m and crate:
                found += 1
                self.assertEqual(int(m.group(1)), places[f"sys-{crate.group(1)}.elf"], crate.group(1))
        self.assertGreater(found, 0)


if __name__ == "__main__":
    unittest.main()
