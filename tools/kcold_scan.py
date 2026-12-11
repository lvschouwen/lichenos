"""Scan RV32IMAC code for a call into KCOLD (#793): the check_image side of "resident code never names a cold address".

Cold code is reached only through the call table (`kernel/src/kcold.rs`): the table's data holds the addresses, resident code
loads one and calls it through a register the compiler cannot see through. A direct `jal`, `c.j`, `c.jal`, or a `jalr`,
`c.jr`, `c.jalr` whose register the same basic block built out of `lui`, `auipc`, `addi`, `c.li`, `c.lui`, `c.addi`, with a
target inside KCOLD, would call the cold code without going through the table (and so without the NotReady check): refused.
Building a KCOLD address as data (the install copies into the region, the table adopts its base) is allowed: the register has
to reach a jump. Control transfer ends the block: tracked values are dropped, so a stale value never gives a false finding.
Resident data is scanned too (`scan_words`, #829): check_image refuses a word in a non-code section that holds a KCOLD address,
except a cold function's own jump table and the one keep-alive pointer per cold entry.
"""
import struct

M32 = 0xFFFFFFFF


def _sx(v: int, bits: int) -> int:
    return v - (1 << bits) if v & (1 << (bits - 1)) else v


def _jal_imm(w: int) -> int:
    return _sx(((w >> 31) & 1) << 20 | ((w >> 12) & 0xFF) << 12 | ((w >> 20) & 1) << 11 | ((w >> 21) & 0x3FF) << 1, 21)


def _cj_imm(h: int) -> int:
    b = lambda i: (h >> i) & 1
    return _sx(b(12) << 11 | b(8) << 10 | ((h >> 9) & 3) << 8 | b(6) << 7 | b(7) << 6 | b(2) << 5 | b(11) << 4 | ((h >> 3) & 7) << 1, 12)


def scan(code: bytes, base: int, lo: int, hi: int, named: frozenset = frozenset()) -> list:
    """[(address, text)] of every call into [lo, hi) found in `code` (linked at `base`), and (#852) every address in
    `named` (the cold functions' starts) that the code builds in a register: a function pointer to cold code (a
    `core::fmt` formatter handed to `fmt::Arguments`, a callback) is called through a register this scan cannot follow,
    without the table, so building one is refused as such a call would be."""
    found = []
    val = {}  # register -> known value in this basic block
    i = 0

    def hit(pc, what, target):
        if lo <= target < hi:
            found.append((pc, f"{what} to {target:#x}"))

    def built(pc, rd):
        if val.get(rd) in named:
            found.append((pc, f"builds the address {val[rd]:#x} of a cold function"))

    while i + 2 <= len(code):
        pc = base + i
        h = struct.unpack_from("<H", code, i)[0]
        if h & 3 != 3:  # a 16-bit instruction
            i += 2
            q, f3 = h & 3, h >> 13
            rd = (h >> 7) & 31
            if q == 1 and f3 == 0 and rd:  # c.addi
                val[rd] = (val[rd] + _sx(((h >> 12) & 1) << 5 | (h >> 2) & 31, 6)) & M32 if rd in val else None
                if val[rd] is None:
                    del val[rd]
                built(pc, rd)
            elif q == 1 and f3 == 2 and rd:  # c.li
                val[rd] = _sx(((h >> 12) & 1) << 5 | (h >> 2) & 31, 6) & M32
            elif q == 1 and f3 == 3 and rd not in (0, 2):  # c.lui
                val[rd] = (_sx(((h >> 12) & 1) << 5 | (h >> 2) & 31, 6) << 12) & M32
            elif q == 1 and f3 == 3 and rd == 2:  # c.addi16sp
                val.pop(2, None)
            elif q == 1 and f3 in (1, 5):  # c.jal, c.j
                hit(pc, "c.jal" if f3 == 1 else "c.j", (pc + _cj_imm(h)) & M32)
                val.clear()
            elif q == 1 and f3 in (6, 7):  # c.beqz, c.bnez
                val.clear()
            elif q == 1 and f3 == 4:  # c.srli, c.srai, c.andi, c.sub...: rd' = 8 + bits 9:7
                val.pop(8 + ((h >> 7) & 7), None)
            elif q == 2 and f3 == 4:
                rs2 = (h >> 2) & 31
                if rs2 == 0 and rd:  # c.jr (bit 12 clear) or c.jalr (bit 12 set)
                    if rd in val:
                        hit(pc, "c.jalr" if h & 0x1000 else "c.jr", val[rd])
                    val.clear()
                elif rs2 == 0:  # c.ebreak
                    val.clear()
                elif h & 0x1000:  # c.add
                    val.pop(rd, None)
                else:  # c.mv
                    if rs2 in val:
                        val[rd] = val[rs2]
                    else:
                        val.pop(rd, None)
            elif q == 0 and f3 in (0, 2, 3):  # c.addi4spn, c.lw: rd' = 8 + bits 4:2
                val.pop(8 + ((h >> 2) & 7), None)
            elif q == 2 and f3 in (0, 2, 3):  # c.slli, c.lwsp
                val.pop(rd, None)
            continue
        if i + 4 > len(code):
            break
        w = struct.unpack_from("<I", code, i)[0]
        i += 4
        op, rd, rs1 = w & 0x7F, (w >> 7) & 31, (w >> 15) & 31
        if op == 0x37:  # lui
            val[rd] = w & 0xFFFFF000
            built(pc, rd)
        elif op == 0x17:  # auipc
            val[rd] = (pc + (w & 0xFFFFF000)) & M32
            built(pc, rd)
        elif op == 0x13 and (w >> 12) & 7 == 0:  # addi
            val[rd] = (val[rs1] + _sx(w >> 20, 12)) & M32 if rs1 in val else None
            if val[rd] is None:
                del val[rd]
            built(pc, rd)
        elif op == 0x6F:  # jal
            hit(pc, "jal", (pc + _jal_imm(w)) & M32)
            val.clear()
        elif op == 0x67:  # jalr
            if rs1 in val:
                hit(pc, "jalr", (val[rs1] + _sx(w >> 20, 12)) & M32)
            val.clear()
        elif op == 0x63:  # branch
            val.clear()
        elif op not in (0x23, 0x0F):  # anything else that writes rd (stores and fences write none)
            val.pop(rd, None)
        val.pop(0, None)
    return found


def scan_words(data: bytes, base: int, lo: int, hi: int) -> list:
    """[(address, value)] of every 4-aligned little-endian word of `data` (linked at `base`) inside [lo, hi) and even (RV32C code starts on a
    2-byte boundary; an odd word is a coincidental constant, #829).

    Resident data that holds a KCOLD address (a function pointer, a vtable slot, a fmt Debug impl) lets resident code reach
    cold code without the call table (#829). An unaligned stored address cannot occur in compiler-emitted data."""
    out = []
    for off in range((-base) % 4, len(data) - 3, 4):
        v = struct.unpack_from("<I", data, off)[0]
        if lo <= v < hi and not v & 1:
            out.append((base + off, v))
    return out
