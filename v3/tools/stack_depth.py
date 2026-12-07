#!/usr/bin/env python3
"""Worst-case stack depth of a kernel ELF from its frames (rev-624d H1, #624).

For every function, its frame is the sum of the stack pointer decrements in its body (`addi sp, sp, -N` and the
`lui`/`addi` + `sub sp, sp, rX` form of a large frame). Its depth is its frame plus the deepest function it calls
directly (`jal`/`jalr` to a symbol, tail calls included). A root's depth must fit the stack it runs on, else the check
fails: a kernel whose boot path outgrows its 16 KB stack overwrites whatever lies below it, silently.

Bounds, on purpose: the sum of decrements over-counts a shrink-wrapped function (an upper bound); indirect calls
(function pointers, `dyn`) and recursion are not followed and are reported as counts, so a path through them is not
covered. Usage: stack_depth.py OBJDUMP ELF ROOT[+ROOT...]=LIMIT ...: the depths of `+`-joined roots add up (a trap
handler runs on the kernel stack below the frames of whatever entered U mode, so `kmain+trap_handler` bounds core 0's
stack); a spec is skipped when its first root is missing from the ELF, and a later root that is missing counts 0.
"""
import re
import subprocess
import sys

FUNC = re.compile(r"^([0-9a-f]+) <(.+)>:$")
INSN = re.compile(r"^\s*[0-9a-f]+:\s+(\S+)\s*(.*)$")
TARGET = re.compile(r"<([^>+]+)(\+0x[0-9a-f]+)?>\s*$")


def imm(s):
    return int(s, 0)


def parse(lines):
    """{function: (frame bytes, set of direct callees, indirect call count)}"""
    funcs = {}
    name, frame, calls, indirect, regs = None, 0, set(), 0, {}

    def close():
        if name is not None:
            funcs[name] = (frame, calls, indirect)

    for line in lines:
        m = FUNC.match(line)
        if m:
            close()
            name, frame, calls, indirect, regs = m.group(2), 0, set(), 0, {}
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
        elif op == "addi" and len(args) == 3 and args[0] == args[1] and args[0] in regs:
            regs[args[0]] += imm(args[2])
        elif op == "sub" and args[:2] == ["sp", "sp"] and len(args) == 3:
            frame += regs.get(args[2], 0)
        elif op in ("jal", "jalr", "j", "jr", "tail", "call"):
            t = TARGET.search(m.group(2))
            if t and t.group(1) != name and not t.group(2):
                calls.add(t.group(1))
            elif not t and op in ("jalr", "jr") and m.group(2).strip() not in ("ra", "0(ra)", "zero, 0(ra)"):
                indirect += op == "jalr"
    close()
    return funcs


def depth(funcs, root):
    """(worst depth, the path to it, recursion edges skipped, indirect calls on the reachable set)"""
    memo, on, rec = {}, set(), [0]

    def go(f):
        if f in memo:
            return memo[f]
        if f not in funcs:
            return 0, [f]
        on.add(f)
        frame, calls, _ = funcs[f]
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
    return d, p, rec[0], indirect


def main(argv):
    if len(argv) < 4:
        print(__doc__, file=sys.stderr)
        return 2
    objdump, elf, roots = argv[1], argv[2], argv[3:]
    out = subprocess.run([objdump, "-d", "--no-show-raw-insn", elf], check=True, capture_output=True, text=True)
    funcs = parse(out.stdout.splitlines())
    bad = 0
    for r in roots:
        spec, limit = r.split("=")
        names = spec.split("+")
        if names[0] not in funcs:
            continue
        parts = [depth(funcs, n) for n in names if n in funcs]
        d = sum(p[0] for p in parts)
        rec, ind = sum(p[2] for p in parts), sum(p[3] for p in parts)
        ok = d <= int(limit, 0)
        bad += not ok
        print(f"stack_depth: {elf.split('/')[-1]} {spec}: {d} of {int(limit, 0)} bytes "
              f"({'ok' if ok else 'OVER'}; {ind} indirect calls and {rec} recursive edges not followed)")
        if not ok:
            for p in parts:
                for f in p[1]:
                    print(f"  {funcs.get(f, (0,))[0]:6} {f}")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
