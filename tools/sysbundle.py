#!/usr/bin/env python3
"""Pack the system image bundle and generate the kernel's SYSTEM_IMAGES table (#782, ADR-001 section 3).

    sysbundle.py table  <spec.json> <elf-dir> <table.bin>
    sysbundle.py pack   <spec.json> <elf-dir> <kernel.bin> <slot.bin> [<kcold.blob>]
    sysbundle.py empty  <table.bin>
    sysbundle.py names  <spec.json>          (#962: the spec's images as build.sh's `shared` takes them, space separated)
    sysbundle.py room   <elf>                (#890: the bytes left in the image's text place, with a WARNING line when few)
    sysbundle.py place  <n>                  (prints "text data text_len data_len" of system place n, absolute addresses)
    sysbundle.py places                      (prints the number of system places)
    sysbundle.py check-prod-image <kernel.bin>...                 (the health gate, #783/#791: the table EMBEDDED in each
                                                                   kernel image (exactly one LSIT table) may hold a
                                                                   Service entry only if the image carries the gate)
    sysbundle.py gate-image <kernel.bin>...                       (each image carries the gate, whatever its table says)

The spec lists the images (an empty list is the prod bundle: no images, no bundle in the slot image):

    {"images": [{"name": "echo-svc", "elf": "sys-echo-svc.elf", "role": "service", "service": 6,
                 "window": "system", "place": 0, "restart": "backoff"}]}

`role` is "service" or "coreapp", `window` "system" or "app", `restart` "backoff" or "never". Caps, services and limits are
never in the spec: they are copied from the image's own `.lichen.manifest`, so the table entry equals the manifest by
construction (the kernel refuses an image whose manifest differs, kcore sysimg `check_manifest`).

Table: the binary format of kcore/src/sysimg.rs (magic "LSIT", version 1, 84-byte entries, image offsets from the start of
the bundle). Slot image: the kernel's ESP image, 0xFF to the bundle offset 0x40000, then the bundle: a 4 KiB header block
("LSYB", u16 version 1, u16 image count, u32 total length, the rest 0xFF; bench/src/bundle.rs reads it) and the images,
each padded with 0xFF to 4 KiB. Everything is deterministic: the same inputs give the same bytes.
"""
import hashlib
import json
import pathlib
import struct
import sys

# A kernel slot (#734): the kernel's ESP image below KCOLD_SLOT_OFFSET, the KCOLD blob there, the bundle from
# BUNDLE_OFFSET to the end of the slot (kcore kcold::SLOT_OFFSET and sysimg::BUNDLE_OFFSET; test_kcold_pack pins them).
KCOLD_SLOT_OFFSET = 0x40000
KCOLD_SLOT_MAX = 0x40100
BUNDLE_OFFSET = 0x90000
SLOT_SIZE = 0x600000
BLOCK = 0x1000
BUNDLE_MAGIC = b"LSYB"
BUNDLE_VERSION = 1
TABLE_MAGIC = b"LSIT"
TABLE_VERSION = 1
ENTRY_LEN = 84
MAX_ENTRIES = 16
NAME_LEN = 16
CACHED_BASE = 0x48000000
# kcore palloc SYS_TABLE (#789): the six system places, each a text and a data size class, physical (offset, length)
# pairs (text_off, text_len, data_off, data_len). tools/test_sysbundle.py pins this list to the Rust table; build.sh asks
# `sysbundle.py place N` for a place's numbers, so the numbers live here and in palloc.rs only.
SYS_TABLE = [
    (0x280000, 0x40000, 0x5C0000, 0x20000),
    (0x2D0000, 0x10000, 0x5E8000, 0x8000),
    (0x2E8000, 0x8000, 0x5E2000, 0x2000),
    (0x2C4000, 0x4000, 0x5F2000, 0x2000),
    (0x2F4000, 0x4000, 0x5F6000, 0x2000),
    (0x520000, 0x20000, 0x5FA000, 0x2000),
]
SYS_PLACES = len(SYS_TABLE)
# The services one table may hold (kcore procman SERVICE_SLOTS, pinned by tools/test_sysbundle.py): each needs a process index
# of its own. The kernel refuses a whole table with more, and would boot without any system image (#874).
SERVICE_SLOTS = 5
# The kernel's staging block holds one ELF file of at most this many bytes (kernel/src/prod/svc.rs FILE_MAX, pinned by
# tools/test_sysbundle.py): a larger image would be refused at every boot, so the packer refuses it first (#840).
FILE_MAX = 384 * 1024
# The core apps' link places (#814, kcore procman::CORE_APPS: home, settings, status, updater, apps): app-window places
# 0-2, 64 KiB text and data each at kcore palloc EXEC_LINK / DATA_LINK with LINK_STRIDE. Those from Status on share
# place 2 (#864, #874: places 8-15 are the SD apps', and the indices 3-7 the services'); the launcher runs one of them at
# a time. The system window is services only.
CORE_PLACE_LIST = (0, 1, 2, 2, 2, 2, 2, 2, 2)
CORE_PLACES = len(set(CORE_PLACE_LIST))
EXEC_LINK = 0x300000
DATA_LINK = 0x600000
LINK_STRIDE = 0x20000
LINK_REGION = 0x10000
MANIFEST_MAGIC = 0x4E414D4C
MANIFEST_FORMAT = 1
ET_EXEC = 2
EM_RISCV = 243
PT_LOAD = 1
SHF_ALLOC = 2
# abi manifest.rs: a heap grant up to SD_LIMITS.heap_max (a service: under SVC_HEAP_BLOCK_MIN) stays in the data place, of
# which the kernel keeps the last STACK_RESERVE bytes (kcore image.rs); test_sysbundle.py compares all three
HEAP_IN_PLACE_MAX = 1 << 20
SVC_HEAP_BLOCK_MIN = 64 << 10
STACK_RESERVE = 4096
HEAP_STEP = 4096  # the SDK's heap.rs STEP: the heap grows by whole pages


class PackError(Exception):
    pass


def _find(elf: bytes, name: bytes):
    """The header words of the named ELF32 section, or None."""
    if len(elf) < 52 or elf[:4] != b"\x7fELF" or elf[4] != 1 or elf[5] != 1:
        raise PackError("not a little-endian ELF32")
    shoff, = struct.unpack_from("<I", elf, 0x20)
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", elf, 0x2E)
    if shentsize < 40 or shoff + shentsize * shnum > len(elf):
        raise PackError("ELF section table is malformed")

    def hdr(i):
        return struct.unpack_from("<10I", elf, shoff + i * shentsize)

    stroff = hdr(shstrndx)[4]
    for i in range(shnum):
        n = hdr(i)[0]
        if elf[stroff + n:elf.index(b"\0", stroff + n)] == name:
            return hdr(i)
    return None


def section(elf: bytes, name: bytes):
    """(flags, bytes) of the named ELF32 section, or None."""
    h = _find(elf, name)
    if h is None:
        return None
    flags, off, size = h[2], h[4], h[5]
    if off + size > len(elf):
        raise PackError("section runs past the file")
    return flags, elf[off:off + size]


def section_range(elf: bytes, name: bytes):
    """(address, size) of the named section, or None. Also for one without bytes in the file (.stack, .bss)."""
    h = _find(elf, name)
    return h and (h[3], h[5])


def decode_manifest(blob: bytes) -> dict:
    """lichen_abi::manifest::Manifest::decode (strict, same layout)."""
    if len(blob) < 32:
        raise PackError("manifest is too short")
    magic, fmt, abi, caps, services, heap, shm, handles, cpu = struct.unpack_from("<IHIIIIIHH", blob, 0)
    if magic != MANIFEST_MAGIC or fmt != MANIFEST_FORMAT:
        raise PackError("manifest has a wrong magic or format")
    at = 30
    strs = []
    for _ in range(2):
        (n,) = struct.unpack_from("<H", blob, at)
        s = blob[at + 2:at + 2 + n]
        if len(s) != n or b"\0" in s:
            raise PackError("manifest string is malformed")
        strs.append(s.decode("utf-8"))
        at += 2 + n
    if at != len(blob):
        raise PackError("manifest has trailing bytes")
    return dict(abi=abi, caps=caps, services=services, heap_max=heap, shm_max=shm, handles=handles, cpu=cpu,
                name=strs[0], version=strs[1])


def core_place(i: int) -> tuple:
    """(text_off, text_len, data_off, data_len) of core app place i, as SYS_TABLE rows."""
    return (EXEC_LINK + i * LINK_STRIDE, LINK_REGION, DATA_LINK + i * LINK_STRIDE, LINK_REGION)


def check_elf_window(elf: bytes, window: str, place: int) -> None:
    """The image's segments lie in its place of the window, as the kernel's reader will require: loaded bytes inside the
    text region (their load address too), every segment inside the text region (code, rodata) or the data region."""
    if window == "app":
        if place not in CORE_PLACE_LIST:
            raise PackError(f"core app place {place} (they are {CORE_PLACE_LIST})")
        t_off, t_len, d_off, d_len = core_place(place)
    elif not 0 <= place < SYS_PLACES:
        raise PackError(f"system place {place} (there are {SYS_PLACES})")
    else:
        t_off, t_len, d_off, d_len = SYS_TABLE[place]
    etype, machine = struct.unpack_from("<HH", elf, 0x10)
    if etype != ET_EXEC or machine != EM_RISCV:
        raise PackError("not an executable RISC-V ELF")
    text, data = CACHED_BASE + t_off, CACHED_BASE + d_off
    phoff, = struct.unpack_from("<I", elf, 0x1C)
    phentsize, phnum = struct.unpack_from("<HH", elf, 0x2A)
    loads = 0
    for i in range(phnum):
        ptype, _off, vaddr, paddr, filesz, memsz = struct.unpack_from("<6I", elf, phoff + i * phentsize)
        if ptype != PT_LOAD:
            continue
        loads += 1
        if filesz > memsz:
            raise PackError(f"segment {vaddr:#x} has file size {filesz:#x} past its memory size {memsz:#x}")
        in_text = text <= vaddr and vaddr + memsz <= text + t_len
        in_data = data <= vaddr and vaddr + memsz <= data + d_len
        # parenthesised: the load address of the bytes lies wholly inside the text region (rev-782b precedence fix)
        loaded_ok = filesz == 0 or (text <= paddr and paddr + filesz <= text + t_len)
        if not (in_text or in_data) or not loaded_ok:
            raise PackError(f"segment {vaddr:#x} is outside system place {place} "
                            f"(text {t_len:#x} bytes, data {d_len:#x} bytes)")
    if loads == 0:
        raise PackError("no loadable segment")


def text_room(elf: bytes) -> tuple:
    """(free, place length) of a system image's text place, from its header (apps/sys.ld.in): words 4 and 5 are the
    image's end (header, text, rodata and the .data initialisers) and the place length; the section starts the place."""
    h = section(elf, b".header")
    if h is None or len(h[1]) < 24:
        raise PackError("no image header")
    end, place = struct.unpack_from("<II", h[1], 16)
    used = end - section_range(elf, b".header")[0]
    if not 0 < used <= place:
        raise PackError("the image header's end and place length do not match its address")
    return place - used, place


def room_lines(name: str, elf: bytes) -> list:
    """#890: the headroom line, and a warning under a sixteenth of the place (8 KiB of 128, 4 KiB of 64), so the lane that
    closes on the wall sees it before the link fails."""
    free, place = text_room(elf)
    lines = [f"{name}: {free} B free of the {place} B text place"]
    if free < place // 16:
        lines.append(f"WARNING: {name}: text headroom {free} B is under {place // 16} B (#890)")
    return lines


def heap_in_place(heap_max: int, service: bool) -> bool:
    """Whether a grant earns no block of its own (kcore heap.rs `block_len_for`): that heap grows in the data place."""
    return 0 < heap_max and (heap_max < SVC_HEAP_BLOCK_MIN if service else heap_max <= HEAP_IN_PLACE_MAX)


def heap_room(elf: bytes, data: tuple) -> tuple:
    """(bytes the data place `(address, length)` leaves for a heap, in whole pages, the stack, the static data) of a system image."""
    h, stack = section(elf, b".header"), section_range(elf, b".stack")
    if h is None or len(h[1]) < 24 or stack is None:
        raise PackError("no image header or no stack: not linked with apps/sys.ld.in")
    static = struct.unpack_from("<I", h[1], 12)[0] - sum(stack)
    if stack[0] != data[0] or static < 0:
        raise PackError(f"the stack at {stack[0]:#x} is not the lowest block of the data place {data[0]:#x}")
    left = max(data[1] - stack[1] - static - STACK_RESERVE, 0)
    return left // HEAP_STEP * HEAP_STEP, stack[1], static


def check_heap(name: str, elf: bytes, heap_max: int, data: tuple, service: bool) -> None:
    """#978: a heap that stays in the data place fits there, so the manifest's number is what the process can have."""
    if not heap_in_place(heap_max, service):
        return
    left, stack, static = heap_room(elf, data)
    if heap_max > left:
        block = f"from {SVC_HEAP_BLOCK_MIN}" if service else f"over {HEAP_IN_PLACE_MAX}"
        raise PackError(f"{name}: the heap does not fit: heap_max is {heap_max} bytes, the stack takes {stack} and the static "
                        f"data {static}, and the kernel keeps {STACK_RESERVE}: of the {data[1]} bytes of the data place {left} "
                        "are left, in whole pages. Ask for that much, or for a smaller stack (tools/image_stack.py bundle computes the "
                        f"need), or for a heap {block} bytes: that one gets a block of its own")


def load_images(spec_path: pathlib.Path, elf_dir: pathlib.Path) -> list:
    spec = json.loads(spec_path.read_text())
    out = []
    for e in spec["images"]:
        elf = (elf_dir / e["elf"]).read_bytes()
        if len(elf) > FILE_MAX:
            raise PackError(f"{e['elf']}: the ELF file is {len(elf)} bytes, the kernel stages at most {FILE_MAX}")
        try:
            out.append(load_one(e, elf))
        except (struct.error, IndexError, ValueError) as err:
            raise PackError(f"{e['elf']}: truncated or malformed ELF ({err})")
    if len(out) > MAX_ENTRIES:
        raise PackError(f"{len(out)} images, at most {MAX_ENTRIES}")
    services = [im["m"]["name"] for im in out if im["role"] == 1]
    if len(services) > SERVICE_SLOTS:
        raise PackError(f"{len(services)} services ({', '.join(services)}), and the kernel has {SERVICE_SLOTS} process indices for them")
    # kcore SysTable::parse: the n-th core app is linked for app place CORE_PLACE_LIST[n] and runs as the process of that index
    cores = [im for im in out if im["role"] == 0]
    if len(cores) > len(CORE_PLACE_LIST):
        raise PackError(f"{len(cores)} core apps, at most {len(CORE_PLACE_LIST)}")
    for n, im in enumerate(cores):
        if im["place"] != CORE_PLACE_LIST[n]:
            raise PackError(f"{im['m']['name']}: core app {n} must be linked for app place {CORE_PLACE_LIST[n]}, "
                            f"not {im['place']}")
    check_distinct(out)
    return out


def check_distinct(images: list) -> None:
    """kcore SysTable::parse answers Duplicate for the whole table, so such an image would boot without any service: no two
    images share a name, no two services a system place or a service id. Core apps may share an app place."""
    names, places, ids = {}, {}, {}
    for im in images:
        name = im["m"]["name"]
        keys = [(names, name, "the name")]
        if im["role"] == 1:
            keys += [(places, im["place"], "system place"), (ids, im["service"], "service id")]
        for seen, key, what in keys:
            if key in seen:
                raise PackError(f"{name} and {seen[key]} both have {what} {key}")
            seen[key] = name


def load_one(e: dict, elf: bytes) -> dict:
    sec = section(elf, b".lichen.manifest")
    if sec is None or sec[0] & SHF_ALLOC:
        raise PackError(f"{e['elf']}: no non-alloc .lichen.manifest section")
    m = decode_manifest(sec[1])
    if len(m["name"].encode()) > NAME_LEN or not m["name"]:
        raise PackError(f"{e['elf']}: manifest name '{m['name']}' does not fit the table's {NAME_LEN} bytes")
    role = {"service": 1, "coreapp": 0}[e["role"]]
    service = e.get("service", 0)
    if (role == 1) != (service != 0) or not 0 <= service < 32:
        raise PackError(f"{m['name']}: a service role needs an id below 32, a core app none")
    window = {"app": 0, "system": 1}[e["window"]]
    if (e["window"] == "app") != (role == 0):
        raise PackError(f"{m['name']}: a core app runs in the app window's places 0-{CORE_PLACES - 1} (the last is shared), a service in the "
                        "system window (#814)")
    check_elf_window(elf, e["window"], e["place"])
    row = core_place(e["place"]) if window == 0 else SYS_TABLE[e["place"]]
    check_heap(m["name"], elf, m["heap_max"], (CACHED_BASE + row[2], row[3]), role == 1)
    return dict(elf=elf, m=m, role=role, service=service, window=window, place=e["place"],
                restart={"never": 0, "backoff": 1}[e["restart"]])


def layout(images: list) -> int:
    """Set each image's bundle offset (from the bundle start, after the header block); returns the bundle length."""
    at = BLOCK
    for im in images:
        im["offset"] = at
        at += -(-len(im["elf"]) // BLOCK) * BLOCK
    return at


def table_bytes(images: list) -> bytes:
    t = TABLE_MAGIC + struct.pack("<HHHH", TABLE_VERSION, len(images), ENTRY_LEN, 0)
    for im in images:
        m = im["m"]
        e = m["name"].encode().ljust(NAME_LEN, b"\0")
        e += struct.pack("<II", im["offset"], len(im["elf"])) + hashlib.sha256(im["elf"]).digest()
        e += struct.pack("<BBH", im["role"], im["place"], im["service"])
        e += struct.pack("<IIIIHH", m["caps"], m["services"], m["heap_max"], m["shm_max"], m["handles"], m["cpu"])
        e += struct.pack("<BBH", im["restart"], im["window"], 0)
        assert len(e) == ENTRY_LEN, len(e)
        t += e
    return t


def bundle_bytes(images: list) -> bytes:
    total = layout(images)
    if BUNDLE_OFFSET + total > SLOT_SIZE:
        raise PackError(f"the bundle ends at {BUNDLE_OFFSET + total:#x}, past the {SLOT_SIZE:#x}-byte slot")
    head = BUNDLE_MAGIC + struct.pack("<HHI", BUNDLE_VERSION, len(images), total)
    b = head.ljust(BLOCK, b"\xff")
    for im in images:
        b += im["elf"].ljust(-(-len(im["elf"]) // BLOCK) * BLOCK, b"\xff")
    assert len(b) == total
    return b


def slot_image(kernel: bytes, images: list) -> bytes:
    """The kernel's ESP image alone for an empty bundle (the prod slot image carries none)."""
    if len(kernel) > KCOLD_SLOT_OFFSET:
        raise PackError(f"the kernel image is {len(kernel):#x} bytes, past the room below {KCOLD_SLOT_OFFSET:#x}")
    if not images:
        return kernel
    return kernel.ljust(BUNDLE_OFFSET, b"\xff") + bundle_bytes(images)


def with_blob(slot: bytes, blob: bytes) -> bytes:
    """The slot image (kernel, then the bundle if any) with the KCOLD blob in its place between the two."""
    room = slot[KCOLD_SLOT_OFFSET:BUNDLE_OFFSET]
    if any(b != 0xFF for b in room):
        raise PackError(f"the slot image holds bytes at {KCOLD_SLOT_OFFSET:#x}, where the KCOLD blob goes")
    if not blob or len(blob) > KCOLD_SLOT_MAX or KCOLD_SLOT_OFFSET + len(blob) > BUNDLE_OFFSET:
        raise PackError(f"the KCOLD blob is {len(blob)} bytes: it must fit below the bundle at {BUNDLE_OFFSET:#x}")
    out = bytearray(slot.ljust(KCOLD_SLOT_OFFSET + len(blob), b"\xff"))
    out[KCOLD_SLOT_OFFSET:KCOLD_SLOT_OFFSET + len(blob)] = blob
    return bytes(out)


# The line the real service supervisor (kernel/src/prod/svc.rs `may_confirm_good`) prints when it withholds GOOD. It
# exists only in an image whose `confirm_good` asks the health window; the stand-in `svc` of the images without
# services (test-apps, c6-dev) does not have it, so its presence is the gate's marker (#791).
GATE_TEXT = b"svc.gate: GOOD withheld"


def require_gate(image: bytes, what: str = "the kernel image") -> None:
    if GATE_TEXT not in image:
        raise PackError(f"{what} has no health gate (a flash boot would confirm GOOD without its services being up)")


def release_gate(role_bytes: list, image: bytes) -> None:
    """The release lock's replacement (#791): a table with a Service-role entry needs the health gate in its image."""
    if any(r == 1 for r in role_bytes):
        require_gate(image, "an image whose table holds a Service entry")


def table_roles(t: bytes) -> list:
    if len(t) < 12 or t[:4] != TABLE_MAGIC:
        raise PackError("not a system image table")
    count, entry_len = struct.unpack_from("<HH", t, 6)
    if entry_len != ENTRY_LEN or len(t) != 12 + count * ENTRY_LEN:
        raise PackError("the system image table has the wrong size")
    return [t[12 + i * ENTRY_LEN + 56] for i in range(count)]


def embedded_table(image: bytes) -> bytes:
    """The one system image table inside a kernel image (header magic, version 1; exactly one, not zero, not two)."""
    key = TABLE_MAGIC + struct.pack("<H", TABLE_VERSION)
    at = [i for i in range(len(image)) if image.startswith(key, i)]
    if len(at) != 1:
        raise PackError(f"{len(at)} system image tables in the kernel image (want exactly 1)")
    count, entry_len = struct.unpack_from("<HH", image, at[0] + 6)
    return image[at[0]:at[0] + 12 + count * entry_len]


def main(argv: list) -> int:
    try:
        if argv[1:2] == ["names"] and len(argv) == 3:
            spec = json.loads(pathlib.Path(argv[2]).read_text())
            print(" ".join(e["elf"].removeprefix("sys-").removesuffix(".elf") for e in spec["images"]))
            return 0
        if argv[1:2] == ["places"] and len(argv) == 2:
            print(SYS_PLACES)
            return 0
        if argv[1:2] == ["place"] and len(argv) == 3:
            t_off, t_len, d_off, d_len = SYS_TABLE[int(argv[2])]
            print(f"{CACHED_BASE + t_off:#x} {CACHED_BASE + d_off:#x} {t_len:#x} {d_len:#x}")
            return 0
        if argv[1:2] == ["coreplaces"] and len(argv) == 2:
            print(CORE_PLACES)
            return 0
        if argv[1:2] == ["coreplace"] and len(argv) == 3:
            if int(argv[2]) not in CORE_PLACE_LIST:
                raise PackError(f"core app place {argv[2]} (they are {CORE_PLACE_LIST})")
            t_off, t_len, d_off, d_len = core_place(int(argv[2]))
            print(f"{CACHED_BASE + t_off:#x} {CACHED_BASE + d_off:#x} {t_len:#x} {d_len:#x}")
            return 0
        if argv[1:2] == ["check-prod-image"] and len(argv) >= 3:
            for f in argv[2:]:
                try:
                    image = pathlib.Path(f).read_bytes()
                    release_gate(table_roles(embedded_table(image)), image)
                except PackError as e:
                    raise PackError(f"{f}: {e}")
            return 0
        if argv[1:2] == ["gate-image"] and len(argv) >= 3:
            for f in argv[2:]:
                try:
                    require_gate(pathlib.Path(f).read_bytes())
                except PackError as e:
                    raise PackError(f"{f}: {e}")
            return 0
        if argv[1:2] == ["room"] and len(argv) == 3:
            path = pathlib.Path(argv[2])
            print("\n".join(room_lines(path.name, path.read_bytes())))
            return 0
        if argv[1:2] == ["empty"] and len(argv) == 3:
            pathlib.Path(argv[2]).write_bytes(table_bytes([]))
        elif argv[1:2] == ["table"] and len(argv) == 5:
            imgs = load_images(pathlib.Path(argv[2]), pathlib.Path(argv[3]))
            layout(imgs)
            pathlib.Path(argv[4]).write_bytes(table_bytes(imgs))
        elif argv[1:2] == ["pack"] and len(argv) in (6, 7):
            imgs = load_images(pathlib.Path(argv[2]), pathlib.Path(argv[3]))
            kernel = pathlib.Path(argv[4]).read_bytes()
            layout(imgs)
            slot = slot_image(kernel, imgs)
            if len(argv) == 7:  # the optional KCOLD blob (#793)
                slot = with_blob(slot, pathlib.Path(argv[6]).read_bytes())
            pathlib.Path(argv[5]).write_bytes(slot)
        else:
            print(__doc__, file=sys.stderr)
            return 2
    except (PackError, KeyError, OSError, ValueError, IndexError, struct.error) as e:
        print(f"sysbundle: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
