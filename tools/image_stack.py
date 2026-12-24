#!/usr/bin/env python3
"""Worst-case stack of the system services and the core apps against the size each was built with (#970, #978).

A process's stack is the lowest block of its data place, of a fixed size: `stack!(bytes)` in a service, `entry!(main, stack
= bytes)` in an app. Below it nothing is granted to the process, so a stack that grows too far ends the process with a
fault. This tool finds that before the badge does: it takes every image of the bundle that ships (apps/sys-prod.json),
computes the deepest stack from `_start` with `stack_depth.py`, and compares it with the size of the image's stack.

    image_stack.py bundle [NAME...]     every image of the bundle (or the named ones), as built by build.sh
    image_stack.py examples             the SDK's example apps, as built by sdk/check.sh
    image_stack.py app ELF...           somebody else's apps built with the SDK: what cannot be judged is a warning; fails
                                        on an image it cannot read or one whose stack is too small
    image_stack.py app --strict ELF...  the same, and what cannot be judged fails too: for the build script of an app

What `stack_depth.py` only counts must be accounted for here, by tools/image_stack.toml, each entry with its reason:

- A call through a pointer (`dyn`, a function pointer; a tail call through one too): a `[[call]]` entry names who calls and
  whom it may reach, and how many such calls each function has (one, unless its `calls` says another number). A call no
  entry names fails, and so does another number: a new call in a function that is on the list already. So does a
  function whose address is taken and that no entry's `to` names: a new target of an old call. What stays unseen, twice:
  a call that is replaced by another in the same function, with the same number and to a target some entry names; and a
  new function that a wide `from` (one with a `*`) matches and that has exactly one such call: the entry's targets are
  trusted to be right for it too.
- Recursion: a `[[recursion]]` entry says how often a function can be on the stack at once. A cycle without one fails.
- A stack the process moves itself (net-svc): a `[[switch]]` entry names the function that moves it, the one that then
  runs, and the constant in the source that holds the new stack's size. Each part is judged against its own room.

Everything else it cannot follow fails: a missing image, tool or symbol, an image whose code is not the code of the ELF
with the symbols, a frame of unknown size, a jump into the middle of another function.

The need is an upper bound: every function counts with its whole frame, also under a tail call, and every pointer may
reach every target its entry names. The line of an image also says what its stack and static data leave for a heap in the
same place, of which the kernel keeps STACK_RESERVE bytes at the top. Named as well, as information: every frame over
BIG_FRAME bytes. The target has no stack probes, so one such frame can step over the ground right below the place.

Exit 0: all fit (a WARNING under an eighth of the stack). 1: one does not fit or cannot be judged. 2: usage.
"""
import collections
import json
import pathlib
import re
import struct
import subprocess
import sys
import tomllib

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import stack_depth as sd  # noqa: E402
import sysbundle  # noqa: E402

ROOT = pathlib.Path(__file__).resolve().parent.parent
RULES = ROOT / "tools" / "image_stack.toml"
SPEC = ROOT / "apps" / "sys-prod.json"
IMAGES = ROOT / "target" / "lichen" / "esp32p4"
EXAMPLES = ROOT / "sdk" / "examples"
TARGET = "riscv32imac-unknown-none-elf"
ENTRY = "_start"
BIG_FRAME = 4096

# One stack of an image: whose, bytes needed, bytes it has, the deepest path, the functions with a BIG_FRAME it can reach
Part = collections.namedtuple("Part", "what need room path big")


class Refused(Exception):
    """The image cannot be judged; the message says why."""


def call_counts(rule):
    """[(pattern, number)] of an entry's `calls`; a function no pattern matches has one."""
    counts = rule.get("calls", {})
    if any(type(n) is not int or n < 1 for n in counts.values()):
        raise Refused(f"`calls` wants a number from 1 for each name: {counts}")
    return [(glob(p), n) for p, n in counts.items()]


def glob(pattern):
    """`*` matches anything; everything else is literal (Rust paths are full of `[`, `?` and `<`)."""
    return re.compile(".*".join(re.escape(p) for p in pattern.split("*")) + r"\Z", re.S)


class Rules:
    def __init__(self, data):
        self.calls = [([glob(p) for p in r["from"]], [glob(p) for p in r["to"]], r) for r in data.get("call", [])]
        self.counts = {id(r): call_counts(r) for _, _, r in self.calls}
        self.recursion = [(glob(r["function"]), r["times"], r) for r in data.get("recursion", [])]
        self.switches = [(glob(r["from"]), glob(r["to"]), r) for r in data.get("switch", [])]
        self.used = set()
        for r in self.entries():
            if not r.get("reason", "").strip():
                raise Refused(f"an entry of the list has no reason: {r}")

    def count(self, r, name):
        """How many pointer calls entry `r` says that function `name` has."""
        return next((n for p, n in self.counts[id(r)] if p.match(name)), 1)

    def entries(self):
        return [r for _, _, r in self.calls] + [r for _, _, r in self.recursion] + [r for _, _, r in self.switches]

    def unused(self):
        """The entries that no image of the bundle needed, without those that say they are for card apps."""
        return [r for r in self.entries() if id(r) not in self.used and not r.get("cards")]


class Image:
    """The functions of one ELF, by symbol, with readable names."""

    def __init__(self, lines, words, names):
        lines, self.stack_top = own_stack(lines)
        self.funcs = sd.parse(lines)
        self.names = names
        at = sd.addresses(lines)
        dup = len(at) != sum(1 for line in lines if sd.FUNC.match(line))
        if dup:
            raise Refused("two functions have one name: their frames cannot be told apart")
        seen = sd.materialised(lines) | set(words)
        self.taken = {f for f, a in at.items() if a in seen and f != ENTRY}
        self.tables = functions_with_tables(at, words)

    def name(self, f):
        return self.names.get(f, f)

    def pointer_calls(self, f):
        """How many of the function's jumps through a register are calls, those of the pieces the compiler cut out of it
        included. `jr` is a jump table if its target was loaded from offset 0 of a base plus an index, the frame is
        still there, and a data word points into the function; else a tail call."""
        fn = self.funcs[f]
        own = sum(1 for op, off, popped, table in fn.jumps
                  if op == "jalr" or popped or off != 0 or not table or f not in self.tables)
        return own + sum(self.pointer_calls(p) for p in fn.pieces if p in self.funcs)


def own_stack(lines):
    """(the lines without the two instructions of `la sp, _stack_top` in `_start`, the address those put in sp): a new
    stack, not a frame. (lines, None) without them: an image from before #978. Anywhere else such a pair stays what it
    is, a stack pointer that moves to an unknown place."""
    inside = False
    for i, line in enumerate(lines[:-1]):
        head = sd.FUNC.match(line)
        if head:
            inside = head.group(2) == ENTRY
        m = sd.INSN.match(line) if inside else None
        if not m or m.group(1) != "auipc" or not m.group(2).startswith("sp,"):
            continue
        # the assembler's label of the pair may stand between the two
        j = next(k for k in range(i + 1, len(lines)) if sd.INSN.match(lines[k]))
        op, args = sd.INSN.match(lines[j]).groups()
        low = re.match(r"sp,\s*sp(?:,\s*(-?\w+))?\s*(?:<.*>)?$", args)
        if not low or op != ("addi" if low.group(1) else "mv"):
            return lines, None
        high = int(m.group(2).split(",")[1].split("<")[0], 0) << 12
        top = int(line.split(":")[0], 16) + high + int(low.group(1) or "0", 0)
        return [x for k, x in enumerate(lines) if k not in (i, j)], top & 0xFFFFFFFF
    return lines, None


def functions_with_tables(at, words):
    """The functions a data word points into, past their start: those have jump tables."""
    import bisect
    starts = sorted((a, f) for f, a in at.items())
    keys = [a for a, _ in starts]
    found = set()
    for w in words:
        i = bisect.bisect_right(keys, w) - 1
        if i >= 0 and w != keys[i]:
            found.add(starts[i][1])
    return found


def targets(img, f, rules):
    """The functions the pointer calls of `f` may reach; Refused when no entry names `f`, when `f` has another number of
    them than its entries say, or when they name nothing."""
    if f.startswith(sd.OUTLINED):
        # a piece the compiler cut out of several functions: its calls are theirs (its own name changes with every build)
        callers = {c for c, fn in img.funcs.items() if f in fn.calls and c != f}
        if not callers:
            raise Refused(f"a call through a pointer in `{f}`, which nothing calls directly")
        return set().union(*(targets(img, c, rules) for c in callers))
    name, out, said, empty = img.name(f), set(), set(), False
    for froms, tos, r in rules.calls:
        if any(p.match(name) for p in froms):
            said.add(rules.count(r, name))
            empty |= "empty" in r
            rules.used.add(id(r))
            out |= {t for t in img.taken if any(p.match(img.name(t)) for p in tos)}
    if not said:
        raise Refused(f"a call through a pointer in `{name}` is not on the list: say in {RULES.name} whom it may reach")
    if said != {img.pointer_calls(f)}:
        raise Refused(f"`{name}` has {img.pointer_calls(f)} calls through a pointer, {RULES.name} says "
                      f"{' and '.join(map(str, sorted(said)))}: see whom each may reach before you change the number")
    if not out and not empty:
        raise Refused(f"a call through a pointer in `{name}`: the image has none of the functions the list names")
    return out


def graph(img, root, rules, cut=frozenset()):
    """{function: callees} of all `root` reaches. `cut`: (from, to) pairs that do not add up (a stack switch)."""
    out, todo = {}, [root]
    while todo:
        f = todo.pop()
        if f in out:
            continue
        if f not in img.funcs:
            raise Refused(f"`{img.name(f)}` is not in the image" if f == root else f"unknown callee `{img.name(f)}`")
        fn = img.funcs[f]
        odd = [] if any(a == f for a, _ in cut) else fn.odd
        if fn.untracked or odd:
            raise Refused(f"unknown frame: `{img.name(f)}` moves its stack pointer by {', '.join(fn.untracked + odd)}")
        if fn.strays:
            raise Refused(f"`{img.name(f)}` jumps into another function: {', '.join(fn.strays)}")
        callees = {c for c in fn.calls if (f, c) not in cut}
        if fn.again:
            callees.add(f)
        if img.pointer_calls(f):
            callees |= targets(img, f, rules)
        out[f] = callees
        todo += callees
    return out


def cycles(g):
    """The groups of functions that call each other (Tarjan, without Python recursion)."""
    index, low, stack, on, out = {}, {}, [], set(), []
    for start in g:
        if start in index:
            continue
        work = [(start, iter(sorted(g[start])))]
        index[start] = low[start] = len(index)
        stack.append(start)
        on.add(start)
        while work:
            v, it = work[-1]
            for w in it:
                if w not in g:
                    continue
                if w not in index:
                    index[w] = low[w] = len(index)
                    stack.append(w)
                    on.add(w)
                    work.append((w, iter(sorted(g[w]))))
                    break
                if w in on:
                    low[v] = min(low[v], index[w])
            else:
                work.pop()
                if work:
                    low[work[-1][0]] = min(low[work[-1][0]], low[v])
                if low[v] == index[v]:
                    group = []
                    while not group or group[-1] != v:
                        group.append(stack.pop())
                        on.discard(group[-1])
                    if len(group) > 1 or v in g[v]:
                        out.append(sorted(group))
    return out


def bounds(img, g, rules):
    """{function: how often it may be on the stack} for the listed functions that lie on a cycle; Refused when a cycle
    is left without one."""
    found = {}
    for f in {f for group in cycles(g) for f in group}:
        for pattern, times, r in rules.recursion:
            if pattern.match(img.name(f)):
                rules.used.add(id(r))
                found[f] = min(times, found.get(f, times))
    left = cycles({f: {c for c in cs if c not in found} for f, cs in g.items() if f not in found})
    if left:
        raise Refused("recursion that is not on the list: " + " -> ".join(f"`{img.name(f)}`" for f in left[0]))
    return found


def deepest(img, g, root, bound):
    """(bytes, path) of the deepest stack, no function of `bound` on it more often than its number."""
    order = sorted(bound)
    memo = {}

    def go(f, left):
        if f in bound:
            i = order.index(f)
            if left[i] == 0:
                return None
            left = left[:i] + (left[i] - 1,) + left[i + 1:]
        key = (f, left)
        if key not in memo:
            best = (0, ())
            for c in sorted(g[f]):
                d = go(c, left)
                if d is not None and d[0] > best[0]:
                    best = d
            memo[key] = (img.funcs[f].frame + best[0], (f,) + best[1])
        return memo[key]

    limit = sys.getrecursionlimit()
    sys.setrecursionlimit(max(limit, 20000))
    try:
        return go(root, tuple(bound[f] for f in order))
    finally:
        sys.setrecursionlimit(limit)


def constant(where):
    """The value of `path:NAME`, a `const NAME: usize = <number> [* 1024];` in the source."""
    path, name = where.split(":")
    text = (ROOT / path).read_text()
    m = re.search(rf"^(?:pub )?const {name}: usize = ([0-9_]+)(?: \* (1024))?;", text, re.M)
    if not m:
        raise Refused(f"no constant {name} in {path}")
    return int(m.group(1).replace("_", "")) * int(m.group(2) or 1)


def judge(img, rules, room):
    """The `Part`s of an image whose stack has `room` bytes; Refused when it cannot be judged."""
    if ENTRY not in img.funcs:
        raise Refused(f"no `{ENTRY}` in the image")
    for f in sorted(img.taken):
        by = [(froms, r) for froms, tos, r in rules.calls if any(p.match(img.name(f)) for p in tos)]
        rules.used |= {id(r) for froms, r in by if not froms}
        if not by:
            raise Refused(f"the address of `{img.name(f)}` is taken, and no entry of {RULES.name} says who calls it")
    parts, cut = [(ENTRY, "", room)], set()
    for a, b, r in rules.switches:
        froms = [f for f in img.funcs if a.match(img.name(f))]
        tos = [f for f in img.funcs if b.match(img.name(f))]
        if not froms or not tos or not img.funcs[froms[0]].odd:
            continue
        if len(froms) != 1 or len(tos) != 1 or tos[0] not in img.funcs[froms[0]].calls:
            raise Refused(f"the stack switch from `{r['from']}` to `{r['to']}` is not what the list says")
        rules.used.add(id(r))
        cut.add((froms[0], tos[0]))
        parts.append((tos[0], " on its own stack", constant(r["room"])))
    out = []
    for root, what, size in parts:
        g = graph(img, root, rules, cut)
        need, path = deepest(img, g, root, bounds(img, g, rules))
        big = sorted((f for f in g if img.funcs[f].frame > BIG_FRAME), key=lambda f: -img.funcs[f].frame)
        out.append(Part(what, need, size, path, big))
    return out


def find_objdump():
    """llvm-objdump of the pinned toolchain."""
    run = subprocess.run(["rustc", "--print", "sysroot"], cwd=ROOT, check=True, capture_output=True, text=True)
    found = sorted(pathlib.Path(run.stdout.strip()).glob("lib/rustlib/*/bin/llvm-objdump"))
    if not found:
        raise Refused("no llvm-objdump in the toolchain (rustup component add llvm-tools)")
    return str(found[0])


def symbols(objdump, elf):
    """{symbol: readable name}: the symbol table read twice, once with the names demangled."""
    def table(*extra):
        run = subprocess.run([objdump, "-t", *extra, str(elf)], check=True, capture_output=True, text=True)
        return [line.split("\t", 1)[-1] for line in run.stdout.splitlines() if "\t" in line]
    raw, nice = table(), table("--demangle")
    if not raw or len(raw) != len(nice):
        raise Refused("no symbols in the ELF")
    cut = [(a.split(" ", 1)[-1], b.split(" ", 1)[-1]) for a, b in zip(raw, nice)]
    return {a.removeprefix(".hidden "): b.removeprefix(".hidden ") for a, b in cut}


def read_image(objdump, elf):
    run = subprocess.run([objdump, "-d", "--no-show-raw-insn", str(elf)], check=True, capture_output=True, text=True)
    lines = run.stdout.splitlines()
    img = Image(lines, sd.data_words(str(elf)), symbols(objdump, elf))
    img.lines = lines
    return img


def built_elf(name, bin_dir):
    """The ELF with the symbols that `sys-<name>.elf` was stripped from: the one executable of its target directory."""
    if not bin_dir.is_dir():
        raise Refused(f"no build of it in {bin_dir}")
    found = [p for p in sorted(bin_dir.iterdir()) if p.is_file() and p.read_bytes()[:4] == b"\x7fELF"]
    if len(found) != 1:
        raise Refused(f"{len(found)} executables in {bin_dir}, expected the one of {name}")
    return found[0]


def same_code(shipped, built):
    for s in (b".header", b".text", b".rodata", b".data"):
        if sysbundle.section(shipped, s) != sysbundle.section(built, s):
            raise Refused(f"the image that ships and the ELF with its symbols differ in {s.decode()}")


def header(elf):
    """The words of the image header (kcore image.rs)."""
    h = sysbundle.section(elf, b".header")
    if h is None or len(h[1]) < 24:
        raise Refused("no image header: not an image of this SDK")
    return struct.unpack_from("<6I", h[1])


def place_of(entry):
    """(address, length) of the data place an entry of the bundle is linked for."""
    if entry["window"] == "app":
        row = sysbundle.core_place(entry["place"])
    else:
        row = sysbundle.SYS_TABLE[entry["place"]]
    return sysbundle.CACHED_BASE + row[2], row[3]


def app_place(elf):
    """(address, length) of the data place an SDK app is linked for: its header has the length, and its stack is the
    first thing in it."""
    at = stack_of(elf)[0]
    if (at - sysbundle.CACHED_BASE - sysbundle.DATA_LINK) % sysbundle.LINK_STRIDE:
        raise Refused(f"its stack is at {at:#x}, not at the start of a data place")
    return at, header(elf)[5]


def stack_of(elf):
    """(address, size) of the image's stack."""
    found = sysbundle.section_range(elf, b".stack")
    if found is None:
        raise Refused("it has no stack of its own: built with an SDK from before that; build it again")
    return found


def stack_room(elf, img, place):
    """The size of the image's stack; Refused when it is not the lowest block of the place or not what `_start` uses."""
    at, size = stack_of(elf)
    if at != place[0]:
        raise Refused(f"its stack is at {at:#x}, not at the bottom of the data place {place[0]:#x}: no fault below it")
    if img.stack_top != at + size:
        raise Refused(f"`{ENTRY}` does not start at the top of its stack")
    if header(elf)[3] < at + size:
        raise Refused("its heap starts inside its stack")
    return size


def heap_words(elf, place, service):
    """What the line of an image says about its heap. That what it asks for fits is the packers' check."""
    m = sysbundle.section(elf, b".lichen.manifest")
    if m is None:
        raise Refused("no manifest in the image")
    heap = sysbundle.decode_manifest(m[1])["heap_max"]
    if heap == 0:
        return "no heap"
    if not sysbundle.heap_in_place(heap, service):
        return "its heap has a block of its own"
    return f"heap: asks for {heap} of {sysbundle.heap_room(elf, place)[0]} bytes left"


def advice(need):
    """The stack to ask for: an eighth more than the need, in whole KiB."""
    return -(-need * 8 // (7 * 1024))


def report(name, img, parts, heap, path_too):
    """Prints one line for each stack of an image and what is worth knowing about it; whether all of it fits."""
    ok = True
    for p in parts:
        free = p.room - p.need
        tight = free < p.room // 8
        tail = "" if p.what else f"; {heap}"
        print(f"{name}{p.what}: needs {p.need} of {p.room} bytes, {free} free{tail} ({'FAIL: does not fit' if free < 0 else 'ok'})")
        if tight:
            print(f"{'  ' if free < 0 else 'WARNING: '}{name}{p.what}: under an eighth of its stack is free; "
                  f"{advice(p.need)} KiB would do")
        ok &= free >= 0
        if p.big:
            print(f"  frames over {BIG_FRAME}: " + ", ".join(f"{img.funcs[f].frame} {img.name(f)}" for f in p.big))
        if tight or path_too:
            steps = [f"{img.funcs[f].frame} {img.name(f)}" for f in p.path if img.funcs[f].frame] or ["no frame"]
            print("  deepest: " + "\n           ".join(steps))
    return ok


def app(objdump, path, rules, strict):
    """One card app: False when its stack is too small. Another author has no entry on our list, so what the list lacks is
    only a warning there, unless `strict`: our own examples, and an app whose build asks for it."""
    elf = path.read_bytes()
    header(elf)
    try:
        img, place = read_image(objdump, path), app_place(elf)
        parts = judge(img, rules, stack_room(elf, img, place))
        return report(path.name, img, parts, heap_words(elf, place, False), False)
    except Refused as err:
        print(f"{path.name}: FAIL: {err}" if strict else f"WARNING: {path.name}: its stack cannot be computed: {err}")
        return not strict


def bundle(objdump, only, rules):
    entries = json.loads(SPEC.read_text())["images"]
    names = [e["elf"].removeprefix("sys-").removesuffix(".elf") for e in entries]
    if not entries or set(only) - set(names):
        raise Refused(f"not in {SPEC.name}: {', '.join(sorted(set(only) - set(names))) or 'any image'}")
    ok = True
    for e, name in zip(entries, names):
        if only and name not in only:
            continue
        try:
            path = IMAGES / e["elf"]
            if not path.is_file():
                raise Refused(f"no {path}: build it first (./build.sh esp32p4 links)")
            shipped = path.read_bytes()
            built = built_elf(name, ROOT / "target" / f"app-sys-{name}-esp32p4" / TARGET / "release")
            same_code(shipped, built.read_bytes())
            img = read_image(objdump, built)
            place = place_of(e)
            parts = judge(img, rules, stack_room(shipped, img, place))
            ok &= report(name, img, parts, heap_words(shipped, place, e["role"] == "service"), bool(only))
        except (Refused, sysbundle.PackError) as err:
            print(f"{name}: FAIL: {err}")
            ok = False
    if not only:
        for r in rules.unused():
            name = r.get("function") or r["from"] or r["to"]
            print(f"note: an entry of {RULES.name} matches nothing any more: {name}")
    return ok


def main(argv):
    what, names = argv[1] if len(argv) > 1 else "", argv[2:]
    strict = what == "app" and names[:1] == ["--strict"]
    names = names[strict:]
    if any(n.startswith("-") for n in names) or what not in ("bundle", "examples", "app") or (what == "app" and not names) \
            or (what == "examples" and names):
        print(__doc__, file=sys.stderr)
        return 2
    try:
        rules = Rules(tomllib.loads(RULES.read_text()))
        objdump = find_objdump()
        if what == "bundle":
            return 0 if bundle(objdump, names, rules) else 1
        if what == "examples":
            names = [EXAMPLES / "target" / TARGET / "release" / p.stem for p in sorted(EXAMPLES.glob("src/bin/*.rs"))]
            if not names:
                raise Refused(f"no examples in {EXAMPLES}")
        return 0 if all([app(objdump, pathlib.Path(p), rules, strict or what == "examples") for p in names]) else 1
    except (Refused, sysbundle.PackError, OSError, subprocess.CalledProcessError) as err:
        print(f"image_stack: FAIL: {err}")
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
