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
not follow. Cold code runs on core 0's kernel stack under whatever called its trampoline, so the deepest `__kcold_entry_*`
in the ELF is added once to every root that starts at `kmain`, and named in the output; a cold entry that grows is caught.

Usage: stack_depth.py OBJDUMP ELF [?]ROOT[+ROOT...]=LIMIT ...: the depths of `+`-joined roots add up (a trap handler
runs on the kernel stack below the frames of whatever entered U mode, so `kmain+trap_handler` bounds core 0's stack);
a later root that is missing from the ELF counts 0 (a trap path one profile does not link). A missing first root is
an error (exit 2, #731: a renamed `kmain` must not turn the gate green), unless the spec starts with `?`, which skips
it. Exit 0 all fit, 1 a root over its limit or with an untracked frame, 2 a missing root or bad usage (2 wins).
"""
import re
import subprocess
import sys

FUNC = re.compile(r"^([0-9a-f]+) <(.+)>:$")
INSN = re.compile(r"^\s*[0-9a-f]+:\s+(\S+)\s*(.*)$")
TARGET = re.compile(r"<([^>+]+)(\+0x[0-9a-f]+)?>\s*$")
# Instructions whose first operand is read, not written: stores and branches (and the CSR writes without rd).
READS_ONLY = re.compile(r"^(c\.)?(s[bhw]|sw?sp|fs[wd]|b[a-z]*|csrw|csrs|csrc|csrwi|csrsi|csrci)$")
# Bytes added to a root whose reachable code makes indirect calls (#731): about a core::fmt write_fmt path.
INDIRECT_ALLOWANCE = 1024


def imm(s):
    return int(s, 0)


def parse(lines):
    """{function: (frame bytes, set of direct callees, indirect call count, registers of untracked `sub sp`)}"""
    funcs = {}
    name, frame, calls, indirect, regs, untracked = None, 0, set(), 0, {}, []

    def close():
        if name is not None:
            funcs[name] = (frame, calls, indirect, untracked)

    for line in lines:
        m = FUNC.match(line)
        if m:
            close()
            name, frame, calls, indirect, regs, untracked = m.group(2), 0, set(), 0, {}, []
            continue
        m = INSN.match(line)
        if not m or name is None:
            continue
        op, args = m.group(1), [a.strip() for a in m.group(2).split("<")[0].split(",")]
        if op in ("addi", "c.addi16sp") and args[:2] == ["sp", "sp"] and len(args) == 3:
            v = imm(args[2])
            frame += -v if v < 0 else 0
        elif op == "lui" and len(args) == 2:
            regs[args[0]] = imm(args[1]) << 12
        elif op in ("li", "c.li") and len(args) == 2:
            regs[args[0]] = imm(args[1])
        elif op == "addi" and len(args) == 3 and args[0] == args[1] and args[0] in regs:
            regs[args[0]] += imm(args[2])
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


def cold_depth(funcs):
    """(depth, name) of the deepest KCOLD entry in the ELF, (0, None) with none."""
    best = (0, None)
    for n in sorted(funcs):
        if n.startswith(COLD_ENTRY):
            d = depth(funcs, n)[0]
            if d > best[0]:
                best = (d, n)
    return best


def check(funcs, elf, roots):
    """Judge each spec; returns the exit code (see the module doc) and prints one line per spec."""
    missing, bad = False, False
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
        cold, cold_name = cold_depth(funcs) if names[0] == "kmain" else (0, None)
        d = sum(p[0] for p in parts) + allowance + cold
        rec, ind = sum(p[2] for p in parts), sum(p[3] for p in parts)
        untracked = [f for p in parts for f in p[4]]
        ok = d <= int(limit, 0) and not untracked
        bad |= not ok
        print(f"stack_depth: {elf} {spec}: {d} of {int(limit, 0)} bytes ({'ok' if ok else 'FAIL'}; {allowance} of "
              f"it for {ind} indirect calls not followed, {rec} recursive edges not followed"
              f"{f'; {cold} for {cold_name}, reached through the KCOLD table' if cold else ''})")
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
    return check(parse(out.stdout.splitlines()), elf.split("/")[-1], roots)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
