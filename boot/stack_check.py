#!/usr/bin/env python3
"""Static stack bound of a boot stage ELF (#784): the deepest call chain from stage_main plus the trap path, strict.

Usage: stack_check.py OBJDUMP ELF ANNOTATIONS LIMIT ROM_LO-ROM_HI ROOT [TRAP_ROOT]

stack_depth.py (the kernel's tool) reads each function's frame (the `sp` decrements in its body) and its direct calls.
It lets an indirect call add a flat 1 KiB and skips recursion, which is a guess. This gate does not guess: every edge it
cannot follow must be named in ANNOTATIONS (a file next to the stage, each line carries its reason) or the gate fails:

  indirect-dyn | <function regex> | <callee regex>   an indirect call (a vtable, a function pointer) that can reach
                                                       exactly the functions the callee regex matches in this ELF;
                                                       `address-taken` means every function whose address is stored in
                                                       .rodata/.data (every vtable entry and function pointer)
  indirect-rom | <function regex> | <bytes>          an indirect call into the chip ROM at a fixed address: the
                                                       target register must be a constant inside the --rom range in
                                                       the function (a linear scan of lui/addi/li, which is not path
                                                       sensitive); the ROM
                                                       runs on the stage's stack and its use is not in the ELF, so
                                                       this is an ASSUMPTION; the verbose build's stack high-water
                                                       report measures it on the bench
  indirect-handoff | <function regex> | <n>         up to n indirect calls in the function whose target is not a ROM
                                                       constant and not a vtable entry: the jump to the trampoline
                                                       copy in the handoff page, which runs on its own stack and
                                                       never returns here. Also an ASSUMPTION; bounded by the count
  indirect-caller | <exact function> | <bytes>      a compiler-outlined fragment (OUTLINED_FUNCTION_n) whose indirect
                                                       call takes its target from a register its callers set (a ROM
                                                       address there): not checkable inside the fragment, so the
                                                       ROM allowance is assumed; name each fragment exactly
  recursion    | <function regex> | <bytes>          a call-graph cycle through a function matching the regex; <bytes>
                                                       is the most stack the cycle can add beyond the acyclic path

A function with an indirect call (`jalr`/`jr` through a register other than ra) that no annotation covers, a cycle no
annotation covers, a callee that is not in the ELF, an untracked `sub sp`, an annotation that matches nothing (stale),
or a write to mstatus/mie other than `csrci mstatus` (interrupts must stay off, so no interrupt frame ever nests) fails.

The bound is depth(ROOT) + depth(TRAP_ROOT): a trap resets sp to the stack top (boot.S), so the sum over-counts on
purpose (the owner asked for the trap frame on top of the deepest point). Exit 0 within LIMIT, 1 over or unsound.
"""
import os
import re
import subprocess
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "tools"))
import stack_depth as sd  # noqa: E402

FUNC = re.compile(r"^([0-9a-f]+) <(.+)>:$")
INSN = re.compile(r"^\s*[0-9a-f]+:\s+(\S+)\s*(.*)$")
RET = ("ra", "0(ra)", "zero, 0(ra)")
INT_CSR = re.compile(r"^(csrs|csrw|csrrs|csrrw|csrsi|csrwi|csrrsi|csrrwi|csrc|csrrc|csrrci|csrrc)\s")


CALL_OPS = ("jal", "jalr", "call", "c.jal", "c.jalr")
TARGET = re.compile(r"<([^>+]+)(?:\+0x[0-9a-f]+)?>\s*$")
CONST_SRC = re.compile(r"^(-?(?:0x)?[0-9a-f]+)$")


def imm(x):
    return int(x, 0)


def scan(lines, tables=()):
    """(calls, sites, csr): the direct call edges per function (a self-call and a `<sym+off>` target included), the
    indirect call sites per function as a list of the target's constant value or None, and the writes to mstatus/mie
    other than `csrci mstatus`. Constants are tracked linearly through lui/li/addi (callee-saved registers survive a
    call), so a path-dependent register can be misjudged; the ROM check is a tripwire for a changed call, not a proof."""
    calls, sites, csr = {}, {}, []
    name, regs = None, {}
    for line in lines:
        m = FUNC.match(line)
        if m:
            name, regs = m.group(2), {}
            calls.setdefault(name, set())
            continue
        m = INSN.match(line)
        if not m or name is None:
            continue
        op, rest = m.group(1), m.group(2).strip()
        args = [x.strip() for x in rest.split("<")[0].split(",")]
        t = TARGET.search(rest)
        if op in CALL_OPS and t:
            calls[name].add(t.group(1))  # a self-call is an edge too: recursion
        elif op in ("j", "tail", "c.j") and t and t.group(1) != name:
            calls[name].add(t.group(1))  # a tail call; a `j` inside the function is a loop, no stack
        elif re.match(r"^(c\.)?b[a-z]+$", op) and t and t.group(1) != name:
            calls[name].add(t.group(1))  # a branch into another symbol's body: merged tail code, followed to be safe
        if op in ("jalr", "jr", "c.jalr", "c.jr") and not t and rest not in RET and rest:
            reg = (re.search(r"\(([^)]+)\)", rest) or [None, args[-1]])[1]
            jump_table = op in ("jr", "c.jr") and name in tables  # switch dispatch inside the function
            if reg != "ra" and not jump_table:
                sites.setdefault(name, []).append(regs.get(reg))
        if op in CALL_OPS:
            regs = {r: v for r, v in regs.items() if r.startswith("s")}  # a callee clobbers the caller-saved ones
        elif op == "lui" and len(args) == 2:
            regs[args[0]] = imm(args[1]) << 12
        elif op in ("li", "c.li") and len(args) == 2 and CONST_SRC.match(args[1]):
            regs[args[0]] = imm(args[1])
        elif op in ("addi", "c.addi") and len(args) == 3 and args[1] in regs:
            regs[args[0]] = (regs[args[1]] + imm(args[2])) & 0xFFFFFFFF
        elif op in ("addi", "c.addi") and len(args) == 2 and args[0] in regs:
            regs[args[0]] = (regs[args[0]] + imm(args[1])) & 0xFFFFFFFF
        elif args and not re.match(r"^(c\.)?(s[bhw]|b[a-z]*|j|jr|csrw|csrs|csrc)$", op):
            regs.pop(args[0], None)
        if re.match(r"^csr", op) and re.search(r"\b(mstatus|mie)\b", rest) and op != "csrci":
            csr.append(f"{name}: {op} {rest}")
    return calls, sites, csr


def address_taken(tools, elf):
    """Names of the functions whose entry address appears as a word in .rodata or .data (vtables, function pointer
    tables): the only functions an indirect call through a vtable or a stored function pointer can reach. A pointer
    built in code by auipc+addi is not seen: the stage has none (a ROM address is a constant, handled as indirect-rom)."""
    import tempfile
    nm = subprocess.run([tools + "/llvm-nm", "-S", "--defined-only", elf], check=True, capture_output=True, text=True).stdout
    addr = {}
    for line in nm.splitlines():
        p = line.split()
        if len(p) == 4 and p[2] in "tT":
            addr.setdefault(int(p[0], 16), p[3])
    hdr = subprocess.run([tools + "/llvm-objdump", "-h", elf], check=True, capture_output=True, text=True).stdout
    taken, tables = set(), set()
    starts = sorted(addr)
    import bisect
    for line in hdr.splitlines():
        p = line.split()
        if len(p) > 4 and p[1] in (".rodata", ".data", ".sdata", ".srodata"):
            base, size = int(p[3], 16), int(p[2], 16)
            with tempfile.TemporaryDirectory() as td:
                subprocess.run([tools + "/llvm-objcopy", "-O", "binary", f"--only-section={p[1]}", elf, td + "/s.bin"], check=True)
                data = open(td + "/s.bin", "rb").read()[:size]
            for i in range(0, len(data) - 3, 4):
                w = int.from_bytes(data[i:i + 4], "little")
                if w in addr:
                    taken.add(addr[w])
                elif starts and starts[0] <= w:
                    j = bisect.bisect_right(starts, w) - 1
                    # a word inside a function, not at its entry: a jump table entry (switch dispatch by `jr`)
                    if w - starts[j] < 0x10000 and p[1] in (".rodata", ".srodata"):
                        tables.add(addr[starts[j]])
    return taken, tables


def absolute_sp(lines):
    """`la sp, sym` assembles to `auipc sp, hi` + `addi sp, sp, lo`: an absolute stack, not a frame. stack_depth.py would
    read the addi as a frame of -lo bytes (the C6 trap_entry showed 1408), so those two instructions are blanked."""
    out, prev = [], ""
    for line in lines:
        m = INSN.match(line)
        if m and m.group(1) == "addi" and re.match(r"sp,\s*sp,", m.group(2)) and prev == "auipc-sp":
            line = re.sub(r"addi\s+sp,\s*sp,\s*\S+", "nop", line)
        prev = "auipc-sp" if m and m.group(1) == "auipc" and m.group(2).startswith("sp,") else ""
        out.append(line)
    return out


def load_annotations(text, label="annotations"):
    ann = []
    for n, raw in enumerate(text.splitlines(), 1):
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        kind, fn, arg = [p.strip() for p in line.split("|")[:3]]
        if kind not in ("indirect-dyn", "indirect-rom", "indirect-handoff", "indirect-caller", "recursion"):
            raise SystemExit(f"{label}:{n}: unknown kind {kind!r}")
        ann.append({"kind": kind, "fn": re.compile(fn), "arg": arg, "used": False, "line": n, "text": fn})
    return ann


def analyze(lines, ann_text, taken, tables, limit, rom, root, trap=None):
    """(ok, total, results, errors, funcs) for the objdump `lines`. `taken`/`tables` come from address_taken, `rom` is
    the (lo, hi) address range of the chip ROM."""
    lines = absolute_sp(lines)
    funcs = sd.parse(lines)  # frames and untracked `sub sp`; its call sets are NOT used (it drops self-calls)
    calls, sites, csr = scan(lines, tables)
    ann = load_annotations(ann_text)
    errors = []
    memo, on = {}, []

    def match(kind, name):
        hit = [a for a in ann if a["kind"] == kind and a["fn"].search(name)]
        for a in hit:
            a["used"] = True
        return hit

    def indirect(f, children):
        """Judge f's indirect call sites; returns the extra stack the annotations allow for ROM calls."""
        extra, rom_sites, other = 0, [c for c in sites[f] if c is not None and rom[0] <= c < rom[1]], 0
        other = len(sites[f]) - len(rom_sites)
        rom_ann = match("indirect-rom", f)
        if rom_sites and not rom_ann:
            errors.append(f"{f}: {len(rom_sites)} ROM call(s) with no indirect-rom annotation")
        if rom_ann and not rom_sites:
            errors.append(f"{f}: indirect-rom annotation but no call target is a constant in the ROM range")
        for a in rom_ann:
            extra = max(extra, int(a["arg"]))
        dyn, hand = match("indirect-dyn", f), match("indirect-handoff", f)
        caller = match("indirect-caller", f)
        for a in caller:
            extra = max(extra, int(a["arg"]))
        if other and not dyn and not hand and not caller:
            errors.append(f"{f}: {other} indirect call(s) that are not ROM constants and have no annotation")
        if other and hand and not dyn and other > sum(int(a["arg"]) for a in hand):
            errors.append(f"{f}: {other} non-ROM indirect call(s), the indirect-handoff annotation allows fewer")
        for a in dyn:
            hits = [g for g in funcs if g in taken] if a["arg"] == "address-taken" else [g for g in funcs if re.search(a["arg"], g)]
            if not hits:
                errors.append(f"annotation line {a['line']}: callee regex {a['arg']!r} matches nothing")
            children |= set(hits)
        return extra

    def go(f):
        if f in memo:
            return memo[f]
        if f not in funcs:
            errors.append(f"callee {f} is not in the ELF")
            return 0, [f]
        frame, untracked = funcs[f].frame, funcs[f].untracked
        if untracked:
            errors.append(f"{f}: untracked sub sp ({', '.join(untracked)})")
        on.append(f)
        best, path = 0, []
        children = set(calls.get(f, ()))
        extra = indirect(f, children) if sites.get(f) else 0
        for c in sorted(children):
            if c in on:
                rec = match("recursion", c) or match("recursion", f)
                if not rec:
                    errors.append(f"unannotated recursion: {f} -> {c}")
                else:
                    extra = max(extra, max(int(a["arg"]) for a in rec))
                continue
            d, p = go(c)
            if d > best:
                best, path = d, p
        on.pop()
        if extra > best:
            best, path = extra, ["<assumed ROM/cycle allowance>"]
        memo[f] = (frame + best, [f] + path)
        return memo[f]

    results = []
    for r in [root] + ([trap] if trap else []):
        if r not in funcs:
            errors.append(f"root {r} is not in the ELF")
            continue
        results.append((r, go(r)))
    for a in ann:
        if not a["used"]:
            errors.append(f"annotation line {a['line']} ({a['kind']} {a['text']}) matched nothing: stale")
    errors += [f"interrupts may be enabled: {c}" for c in csr]
    total = sum(d for _, (d, _) in results)
    return (not errors and total <= limit), total, results, sorted(set(errors)), funcs


def main(argv):
    if len(argv) < 7:
        print(__doc__, file=sys.stderr)
        return 2
    objdump, elf, annpath, limit, romr, root = argv[1:7]
    trap = argv[7] if len(argv) > 7 else None
    limit = int(limit, 0)
    lo, hi = (int(x, 0) for x in romr.split("-"))
    lines = subprocess.run([objdump, "-d", "--no-show-raw-insn", elf], check=True, capture_output=True, text=True).stdout.splitlines()
    taken, tables = address_taken(os.path.dirname(objdump), elf)
    ok, total, results, errors, funcs = analyze(lines, open(annpath).read(), taken, tables, limit, (lo, hi), root, trap)
    parts = " + ".join(f"{r} {d}" for r, (d, _) in results)
    print(f"stack_check: {os.path.basename(elf)}: {parts} = {total} of {limit} bytes ({'ok' if ok else 'FAIL'})")
    for r, (_d, p) in results:
        for f in p:
            print(f"  {funcs.get(f, (0,))[0]:6} {f[:140]}")
    for e in errors:
        print(f"  ERROR {e}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
