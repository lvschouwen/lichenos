#!/usr/bin/env python3
"""Worst-case stack depth of a kernel ELF from its frames (rev-624d H1, #624).

For every function, its frame is the sum of the stack pointer decrements in its body (`addi sp, sp, -N` and the
`lui`/`addi` + `sub sp, sp, rX` form of a large frame). Its depth is its frame plus the deepest function it calls
directly (`jal`/`jalr` to a symbol, tail calls included). A root's depth must fit the stack it runs on, else the check
fails: a kernel whose boot path outgrows its 16 KB stack overwrites whatever lies below it, silently.

Bounds, on purpose: the sum of decrements over-counts a shrink-wrapped function (an upper bound); recursion is not
followed and is reported as a count. Indirect calls (function pointers, `dyn`, core::fmt's vtables) are not followed
either: a root whose reachable code makes any gets a fixed INDIRECT_ALLOWANCE on top (#731), so a modest callee
behind one is covered; a deep one still is not. A `sub sp, sp, rX` whose rX the tool did not see loaded (lui/addi or
li) fails the root that reaches it (#731): its frame would otherwise count as 0.

KCOLD entries (#793): the resident trampoline reaches `__kcold_entry_<n>` through a table, an indirect `jalr` this tool does
not follow. Cold code runs on the kernel stack under whatever called its trampoline. #852: the trampoline of entry n is the
out-of-line symbol `__kcold_tramp_<n>` (kernel/src/kcold.rs `kcold_fn!`), so the tool adds entry n as a direct callee of
trampoline n and charges a cold entry only on the paths that reach it. An entry with no such trampoline (a renamed or
inlined one) falls back to the old bound, fail closed: the deepest of them is added once to every root that starts at
`kmain`, and named in the output. So does an entry whose trampoline's address is taken (built in a register by
`auipc`/`lui` + `addi`, or a word in a data section): it may be called through a pointer the tool does not follow.

Usage: stack_depth.py OBJDUMP ELF [?]ROOT[+ROOT...]=LIMIT ...: the depths of `+`-joined roots add up (a trap handler
runs on the kernel stack below the frames of whatever entered U mode, so `kmain+trap_handler` bounds core 0's stack);
a later root that is missing from the ELF counts 0 (a trap path one profile does not link). A missing first root is
an error (exit 2, #731: a renamed `kmain` must not turn the gate green), unless the spec starts with `?`, which skips
it. Exit 0 all fit, 1 a root over its limit or with an untracked frame, 2 a missing root or bad usage (2 wins).
"""
import collections
import re
import subprocess
import sys

# A label the assembler made (`.Lpcrel_hi1`, `.Ltmp0`: hand-written entry code) is a place inside a function, not the
# start of one (#970): taken as a function it would cut `_start` in pieces and lose every call behind the first label.
FUNC = re.compile(r"^([0-9a-f]+) <(?!\.L)(.+)>:$")
INSN = re.compile(r"^\s*[0-9a-f]+:\s+(\S+)\s*(.*)$")
TARGET = re.compile(r"<(?!\.L)([^>+]+)(\+0x[0-9a-f]+)?>\s*$")
# A jump to such a label: `parse` follows none, and one outside the function would be a call that nobody counts.
LABEL = re.compile(r"(?:(0x[0-9a-f]+)\s+)?<\.L[^>]*>\s*$")
# Instructions whose first operand is read, not written: stores and branches (and the CSR writes without rd).
READS_ONLY = re.compile(r"^(c\.)?(s[bhw]|sw?sp|fs[wd]|b[a-z]*|csrw|csrs|csrc|csrwi|csrsi|csrci)$")
# Bytes added to a root whose reachable code makes indirect calls (#731): about a core::fmt write_fmt path.
INDIRECT_ALLOWANCE = 1024


# What `parse` knows of a function. The first four are what the kernel's check judges. The others are what it does not
# follow and `image_stack.py` must account for (#970): `jumps`, each jump through a register as (op, offset its target
# was loaded from or None, whether the frame was given back just before it, whether the load's address was the sum of two
# registers, as a table's is); `odd`, what else moves the stack pointer down or to an unknown place; `strays`, jumps into
# the middle of another function; `again`, whether it calls itself; `pieces`, the outlined piece each such call goes to.
OUTLINED = ("OUTLINED_FUNCTION_", "__riscv_save_", "__riscv_restore_")
Func = collections.namedtuple("Func", "frame calls indirect untracked jumps odd strays again pieces")


def imm(s):
    return int(s, 0)


def parse(lines):
    """{function: Func}"""
    funcs = {}
    name, frame, calls, indirect, regs, untracked = None, 0, set(), 0, {}, []
    extra = Extra("", 0)

    def close():
        if name is not None:
            funcs[name] = Func(frame, calls, indirect, untracked, *extra.fields(frame))

    for line in lines:
        m = FUNC.match(line)
        if m:
            close()
            name, frame, calls, indirect, regs, untracked = m.group(2), 0, set(), 0, {}, []
            extra = Extra(name, int(m.group(1), 16))
            continue
        m = INSN.match(line)
        if not m or name is None:
            continue
        op, args = m.group(1), [a.strip() for a in m.group(2).split("<")[0].split(",")]
        extra.last = int(line.split(":")[0], 16)
        extra.see(op, args, m.group(2), regs)
        if op in ("addi", "c.addi16sp") and args[:2] == ["sp", "sp"] and len(args) == 3:
            v = imm(args[2])
            frame += -v if v < 0 else 0
        elif op == "lui" and len(args) == 2:
            regs[args[0]] = imm(args[1]) << 12
        elif op in ("li", "c.li") and len(args) == 2:
            regs[args[0]] = imm(args[1])
        elif op == "addi" and len(args) == 3 and args[0] == args[1] and args[0] in regs:
            regs[args[0]] += imm(args[2])
        elif op == "slli" and len(args) == 3 and args[0] == args[1] and args[0] in regs:
            regs[args[0]] <<= imm(args[2])  # `li a4, 27; slli a4, a4, 8`: how a frame of 6,912 bytes is built (#970)
        elif op == "sub" and args[:2] == ["sp", "sp"] and len(args) == 3:
            if args[2] in regs:
                frame += regs[args[2]]
            else:
                untracked.append(args[2])
        elif op in ("jal", "jalr", "j", "jr", "tail", "call"):
            # A callee may clobber every caller-saved register (rev-628 L1).
            regs = {r: v for r, v in regs.items() if r.startswith("s")}
            t = TARGET.search(m.group(2))
            if t and t.group(1) != name and not t.group(2):
                calls.add(t.group(1))
            elif not t and op in ("jalr", "jr") and m.group(2).strip() not in ("ra", "0(ra)", "zero, 0(ra)"):
                indirect += op == "jalr"
        elif args and not READS_ONLY.match(op):
            # Any other write to a tracked register leaves it unknown (rev-628 L1: `li a2, 16; mv a2, a0`).
            regs.pop(args[0], None)
    close()
    return funcs


class Extra:
    """The fields of `Func` the kernel's check does not use, collected instruction by instruction (#970)."""

    def __init__(self, name, start):
        self.name, self.start, self.last = name, start, start
        self.loads, self.sums, self.labels, self.popped = {}, set(), [], False
        self.jumps, self.odd, self.strays, self.again, self.pieces = [], [], [], False, []
        self.given = 0

    def fields(self, frame):
        # a piece the compiler cut out runs inside its caller: a frame it leaves behind would be on nobody's account
        if self.name.startswith(OUTLINED) and self.given != frame:
            self.odd.append("a different amount than it gives back")
        # known only now: where the function ends
        self.strays += [text for at, text in self.labels if at is None or not self.start <= at <= self.last]
        return self.jumps, self.odd, self.strays, self.again, self.pieces

    def see(self, op, args, text, regs):
        if op in ("jal", "jalr", "j", "jr", "tail", "call") or re.match(r"b[a-z]+$", op):
            self.jump(op, args, text)
            return
        if op == "ret":
            self.popped = False  # what follows is another path, with the frame still there
            return
        if args[0] == "sp" and not READS_ONLY.match(op):
            self.moved(op, args, regs)
        if args[0] and not READS_ONLY.match(op):
            self.loads.pop(args[0], None)
            m = re.match(r"(-?0x[0-9a-f]+)\((\w+)\)", args[1]) if op == "lw" and len(args) == 2 else None
            if m:
                self.loads[args[0]] = (imm(m.group(1)), m.group(2) in self.sums)
            self.sums.discard(args[0])
            if op == "add" and len(args) == 3:
                self.sums.add(args[0])

    def moved(self, op, args, regs):
        """`addi sp, sp` and `sub sp, sp` are `parse`'s; `add sp, sp, rX` gives a large frame back if rX is positive."""
        if op == "addi" and args[1] == "sp":
            self.popped |= imm(args[2]) > 0
            self.given += max(imm(args[2]), 0)
        elif op == "add" and args[1] == "sp" and 0 < regs.get(args[2], -1) < 1 << 31:
            self.popped = True
            self.given += regs[args[2]]
        elif not (op == "sub" and args[1] == "sp"):
            self.odd.append(f"{op} {', '.join(args)}")

    def jump(self, op, args, text):
        popped, self.popped = self.popped, False
        label = LABEL.search(text)
        if label:
            self.labels.append((label.group(1) and int(label.group(1), 16), f"{op} {text}"))
            return
        t = TARGET.search(text)
        if t:
            if t.group(1) != self.name:
                if t.group(1).startswith(OUTLINED) and not t.group(2):
                    self.pieces.append(t.group(1))
                # `parse` follows a jump or call to the start of a function; a branch there is a tail call too
                if t.group(2) or op[0] == "b":
                    self.strays.append(f"{op} {t.group(1)}{t.group(2) or ''}")
            elif not t.group(2) and (op == "call" or (op in ("jal", "jalr") and args[0] not in ("zero", "x0"))):
                self.again = True
            return
        if op not in ("jalr", "jr"):
            return
        reg = args[-1].split("(")[-1].rstrip(")")
        # an outlined piece returns through t0 (LLVM calls it with `jal t0`)
        if reg == "ra" and op == "jr" or reg == "t0" and self.name.startswith(OUTLINED):
            return
        offset, table = self.loads.get(reg, (None, False))
        self.jumps.append((op, offset, popped, table))


def depth(funcs, root):
    """(worst depth, the path to it, recursion edges skipped, indirect calls on the reachable set, reachable functions
    with an untracked `sub sp`)"""
    memo, on, rec = {}, set(), [0]

    def go(f):
        if f in memo:
            return memo[f]
        if f not in funcs:
            return 0, [f]
        on.add(f)
        frame, calls = funcs[f][0], funcs[f][1]
        best, path = 0, []
        for c in sorted(calls):
            if c in on:
                rec[0] += 1
                continue
            d, p = go(c)
            if d > best:
                best, path = d, p
        on.discard(f)
        memo[f] = (frame + best, [f] + path)
        return memo[f]

    d, p = go(root)
    indirect = sum(funcs[f][2] for f in memo if f in funcs)
    untracked = sorted(f for f in memo if f in funcs and funcs[f][3])
    return d, p, rec[0], indirect, untracked


COLD_ENTRY = "__kcold_entry_"
COLD_TRAMP = "__kcold_tramp_"


def link_trampolines(funcs, taken=frozenset()):
    """#852: make `__kcold_entry_<n>` a direct callee of `__kcold_tramp_<n>` (the table call the tool cannot follow).
    Returns the entries charged the old, global way (`cold_depth`): those with no trampoline, those whose trampoline is
    in `taken` (its address is taken, so an indirect call may reach it), and those whose trampoline no function calls
    directly (review-852 L1: then nothing the tool sees reaches it, so a path it does not see must)."""
    unlinked = set()
    called = {c for f in funcs.values() for c in f[1]}
    for n in funcs:
        if not n.startswith(COLD_ENTRY):
            continue
        t = COLD_TRAMP + n[len(COLD_ENTRY):]
        if t in funcs and t not in taken and t in called:
            funcs[t][1].add(n)
        else:
            unlinked.add(n)
    return unlinked


def addresses(lines):
    """{function name: start address} from the disassembly."""
    return {m.group(2): int(m.group(1), 16) for m in map(FUNC.match, lines) if m}


def far_jump(op, args, reg):
    """Whether the instruction after an `auipc`/`lui` into `reg` is the second half of a far call (base ra, link ra) or
    of a tail call (link x0), after which `reg` holds the address for nobody. Any other jump through `reg` keeps it:
    `auipc s0; jalr ra, 0(s0)` leaves the pointer in s0 (review-852 L6)."""
    if op not in ("jalr", "jr", "c.jalr", "c.jr") or args[-1].split("(")[-1].rstrip(")") != reg:
        return False
    link = "zero" if op in ("jr", "c.jr") else args[0] if len(args) > 1 else "ra"
    return link in ("zero", "x0") or (link == "ra" and reg == "ra")


def offset_in_place(op, args, reg):
    """Whether the instruction replaces `reg` with `reg` plus a non-zero immediate (`addi reg, reg, imm`, `c.addi reg,
    imm`): the value `reg` held is then gone before any other use."""
    try:
        if op == "addi" and len(args) == 3 and args[0] == args[1] == reg:
            return imm(args[2]) != 0
        if op == "c.addi" and len(args) == 2 and args[0] == reg:
            return imm(args[1]) != 0
    except ValueError:
        return False
    return False


def materialised(lines):
    """Every value the code builds as an address: `auipc` (pc-relative) or `lui`, optionally plus an `addi` on the same
    register (#852: a trampoline's address in a register means a call through a pointer may reach it). A bare
    `auipc`/`lui` that the next instruction jumps through as a far direct call or tail call (`far_jump`, which `parse`
    already follows) is a call, not a pointer. Neither is a bare `lui`/`auipc` value that the next instruction overwrites
    in place with a non-zero `addi` (#917: `lui a0, <page>; addi a0, a0, -0x694` builds a lower address, and a
    trampoline that happens to start that page was counted as taken): the register never holds the page value, and the
    sum is counted as built."""
    vals, regs, pending = set(), {}, None
    for line in lines:
        if FUNC.match(line):
            regs, pending = {}, None
            continue
        m = INSN.match(line)
        if not m:
            continue
        pc = int(line.split(":")[0], 16)
        op, args = m.group(1), [a.strip() for a in m.group(2).split("<")[0].split(",")]
        if pending is not None:
            if not far_jump(op, args, pending[1]) and not offset_in_place(op, args, pending[1]):
                vals.add(pending[0])
            pending = None
        try:
            if op in ("auipc", "lui") and len(args) == 2:
                v = imm(args[1]) << 12
                regs[args[0]] = (pc + v if op == "auipc" else v) & 0xFFFFFFFF
                pending = (regs[args[0]], args[0])
            elif op in ("addi", "c.addi") and len(args) == 3 and args[1] in regs:
                regs[args[0]] = (regs[args[1]] + imm(args[2])) & 0xFFFFFFFF
                vals.add(regs[args[0]])
            elif op == "c.addi" and len(args) == 2 and args[0] in regs:
                # the two-operand form `c.addi rd, imm` (rd += imm): its sum is built like addi's (gate review of #917)
                regs[args[0]] = (regs[args[0]] + imm(args[1])) & 0xFFFFFFFF
                vals.add(regs[args[0]])
            elif args:
                regs.pop(args[0], None)
        except ValueError:
            regs.pop(args[0], None)
    if pending is not None:
        vals.add(pending[0])
    return vals


def data_words(path):
    """Every aligned 32-bit word of the ELF's allocated, non-executable PROGBITS sections (function pointers, vtables)."""
    import struct
    with open(path, "rb") as f:
        d = f.read()
    if d[:4] != b"\x7fELF" or d[4] != 1:
        return set()
    shoff, shentsize, shnum = struct.unpack_from("<I", d, 32)[0], *struct.unpack_from("<HH", d, 46)
    words = set()
    for i in range(shnum):
        _, typ, flags, _, off, size = struct.unpack_from("<IIIIII", d, shoff + i * shentsize)
        if typ == 1 and flags & 2 and not flags & 4:
            words.update(struct.unpack_from(f"<{size // 4}I", d, off))
    return words


def taken_trampolines(lines, words=frozenset()):
    """The `__kcold_tramp_<n>` whose address the code builds or a data word holds."""
    seen = materialised(lines) | set(words)
    return {n for n, a in addresses(lines).items() if n.startswith(COLD_TRAMP) and a in seen}


def cold_depth(funcs, only=None):
    """(depth, name) of the deepest KCOLD entry in the ELF (of `only`, when given), (0, None) with none."""
    best = (0, None)
    for n in sorted(funcs):
        if n.startswith(COLD_ENTRY) and (only is None or n in only):
            d = depth(funcs, n)[0]
            if d > best[0]:
                best = (d, n)
    return best


def check(funcs, elf, roots, taken=frozenset()):
    """Judge each spec; returns the exit code (see the module doc) and prints one line per spec. `taken`: trampolines
    whose address is taken (`taken_trampolines`)."""
    missing, bad = False, False
    unlinked = link_trampolines(funcs, taken)
    for r in roots:
        spec, limit = r.split("=")
        optional = spec.startswith("?")
        names = spec.lstrip("?").split("+")
        if names[0] not in funcs:
            print(f"stack_depth: {elf} {spec}: {names[0]} not in the ELF"
                  f"{' (optional: skipped)' if optional else ': ERROR, the gate cannot check this stack'}")
            missing |= not optional
            continue
        parts = [depth(funcs, n) for n in names if n in funcs]
        allowance = sum(INDIRECT_ALLOWANCE for p in parts if p[3])
        cold, cold_name = cold_depth(funcs, unlinked) if names[0] == "kmain" else (0, None)
        d = sum(p[0] for p in parts) + allowance + cold
        rec, ind = sum(p[2] for p in parts), sum(p[3] for p in parts)
        untracked = [f for p in parts for f in p[4]]
        ok = d <= int(limit, 0) and not untracked
        bad |= not ok
        print(f"stack_depth: {elf} {spec}: {d} of {int(limit, 0)} bytes ({'ok' if ok else 'FAIL'}; {allowance} of "
              f"it for {ind} indirect calls not followed, {rec} recursive edges not followed"
              f"{f'; {cold} for {cold_name}, reached through the KCOLD table, no trampoline or its address taken' if cold else ''})")
        for f in untracked:
            print(f"  untracked frame: {f} subtracts {', '.join(funcs[f][3])} from sp, a value the tool did not see")
        if d > int(limit, 0):
            for p in parts:
                for f in p[1]:
                    print(f"  {funcs.get(f, (0,))[0]:6} {f}")
    return 2 if missing else 1 if bad else 0


def main(argv):
    if len(argv) < 4:
        print(__doc__, file=sys.stderr)
        return 2
    objdump, elf, roots = argv[1], argv[2], argv[3:]
    out = subprocess.run([objdump, "-d", "--no-show-raw-insn", elf], check=True, capture_output=True, text=True)
    lines = out.stdout.splitlines()
    return check(parse(lines), elf.split("/")[-1], roots, taken_trampolines(lines, data_words(elf)))


if __name__ == "__main__":
    sys.exit(main(sys.argv))
