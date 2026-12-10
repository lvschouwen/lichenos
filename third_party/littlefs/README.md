# littlefs

A compact, allocation-free implementation of the littlefs v2 filesystem
(on-disk versions 2.0 and 2.1) in safe Rust. Images are interchangeable with C
littlefs v2.11.

- `#![no_std]`, no heap, `#![forbid(unsafe_code)]`, no dependencies.
- Geometry, limits and buffer sizes are part of the `Storage` type, so
  alignment math is resolved at compile time and an invalid configuration
  fails to compile.
- `Filesystem` shares its read buffer between metadata reads and allocation. A
  metadata writer owns its program cache for the duration of one commit.
  Each open `File` has its own cache.
- Several files and directories can be open at once (`N` slots, default 4).
  Handles borrow the filesystem, so unmounting with open handles does not
  compile; dropping a `File` syncs and closes it.

```rust
use littlefs::{Filesystem, OpenFlags, ram::RamStorage};

let mut image = [0u8; 512 * 32];
let mut flash = RamStorage::<512>::new(&mut image);
Filesystem::<_>::format(&mut flash)?;
let fs = Filesystem::<_>::mount(&mut flash)?;
fs.create_dir("/config")?;
fs.write_file("/config/name", b"sensor-01")?;
let mut buf = [0; 16];
let n = fs.read_file("/config/name", &mut buf)?;
assert_eq!(&buf[..n], b"sensor-01");
# Ok::<(), littlefs::Error>(())
```

A real device implements `Storage`:

```rust,ignore
impl littlefs::Storage for MyFlash {
    const READ_SIZE: u32 = 16;
    const PROG_SIZE: u32 = 16;
    const BLOCK_SIZE: u32 = 4096;
    const BLOCK_CYCLES: u32 = 500; // 0 disables metadata wear levelling
    type Cache = [u8; 64];
    type Lookahead = [u8; 16];
    fn block_count(&self) -> u32 { 256 }
    fn read(&mut self, block: u32, off: u32, buf: &mut [u8]) -> littlefs::Result<()> { /* ... */ }
    fn prog(&mut self, block: u32, off: u32, data: &[u8]) -> littlefs::Result<()> { /* ... */ }
    fn erase(&mut self, block: u32) -> littlefs::Result<()> { /* ... */ }
    fn sync(&mut self) -> littlefs::Result<()> { /* ... */ }
}
```

`prog`/`erase` may return `Error::Corrupt` for a bad block; littlefs then
relocates the data.

## API

`Filesystem`: `format`, `mount`, `with_mount`, `unmount`, `create_dir`, `remove`,
`rename`, `stat`, `stat_into`, `exists`, `options`, `open`,
`open_with_attributes`, `read_dir`, `write_file`, `read_file`, `attribute`,
`set_attribute`, `remove_attribute`, `info`, `used_blocks`, `traverse`, `gc`,
`make_consistent`, `grow`, `shrink`, `bad_blocks`. The optional `migrate`
feature adds `Filesystem::migrate`.

`Filesystem::options` returns an `OpenOptions` builder (`read`, `write`,
`append`, `truncate`, `create`, `create_new`, `flags`, `open`,
`open_with_attributes`). `OpenFlags` supports `EMPTY`, `READ`, `WRITE`, `RDWR`,
`CREATE`, `EXCL`, `TRUNC`, `APPEND`, bitwise `|`, `|=`, `&`, `&=`, and
`bits`/`is_empty`/`contains`/`without`. `Error` implements `Display`,
`core::error::Error`, and `Hash`.

`Filesystem::with_mount` invokes a fallible callback with a borrowed
read/write mount. Its caches and handle slots stay where they were
constructed while the callback runs.

`ReadOnlyFilesystem` mounts existing images for reading, including images
with pending recovery. It shares one cache across files and directories.
Each handle owns its cursor, so several readers can interleave seeks and
directory lookups. Opening a file with attributes fills the caller's
buffers immediately. Closing a handle requires only dropping it.

```rust
use littlefs::{ReadOnlyFilesystem, Storage};

fn read_header<S: Storage>(flash: &mut S) -> littlefs::Result<[u8; 8]> {
    let fs = ReadOnlyFilesystem::mount(flash)?;
    let mut header = [0; 8];
    fs.open("/data")?.read_exact(&mut header)?;
    Ok(header)
}
```

`File`: `read`, `read_exact`, `write`, `write_all`, `write_fmt` (`write!` /
`writeln!`), `seek`, `tell`, `rewind`, `size`, `set_len`, `sync`, `close`,
`attributes`. `Dir`: `read`, `read_into`, `seek`, `tell`, `rewind`,
`Iterator<Item = Result<Info>>`, and `FusedIterator`.

Both mount types support `stat_into` and directory `read_into` with a caller's
`Info` buffer. Start with `Info::default()` and reuse it for the lifetime of
a directory loop. `read_into` returns `true` when it fills the buffer and
`false` at the end. The buffer's name can be borrowed until the next fill.

A `File` from `open` uses the zero-sized `NoAttributes` type.
`open_with_attributes` returns a `FileHandle` that borrows the caller's
descriptor list. Closing or dropping the handle releases that borrow, so
the same descriptors and buffers can be reused across files and mounts.

The default name limit is 255 bytes. For volumes with longer names, enable
`long-names` and set `Storage::NAME_MAX` to the required limit, up to 1022.
The feature enlarges the name buffer in each `Info`. The mounted
superblock determines the effective limit when opening an existing image.

Storage implementations default to `DiskVersion::V2_1`. Set
`const DISK_VERSION: littlefs::DiskVersion = littlefs::DiskVersion::V2_0;`
to format and update media for v2.0 readers. This setting rejects v2.1
volumes at mount. With the default setting, read-only access to a v2.0
volume preserves its version, and `make_consistent` upgrades it to v2.1.

`shrink` consumes the mount, checks that every live block fits in the
requested prefix and commits its new length. Once it succeeds, the caller
can trim the physical image. `bad_blocks()` counts explicit device program/erase
bad-block reports since mount, including repeated reports for one block.
See [allocation accounting](docs/allocator-integration.md) for how open
files stay live without keeping a bitmap proportional to the device size.

Enable `migrate` to convert a littlefs v1 volume in place. The converter
preserves file data blocks, checks metadata ownership before writing, and
switches the superblock after writing the v2 directories. Retry `migrate`
after a power cut or a transient device read error. An unreadable v1 revision
stops conversion before its partner can be chosen as a writable spare.
If only one v2 superblock survives, migration verifies its committed
records, syncs the source and rebuilds the spare. Either copy can then be
mounted independently. With two valid v2 copies, migration issues one sync
to make a previously interrupted conversion durable.
Conversion needs the actual device geometry and enough room for
v2 metadata. File names are byte strings; legacy private attribute payloads
are not migrated. To convert a regular image into a new file, for example:

```sh
cargo run --release --features migrate --example migrate_image -- v1.img v2.img 256
```

## Compared with C littlefs v2.11.3

Host timings use optimization level 3 and LTO for both implementations.
The ARM size and QEMU probes use size optimization and LTO. The standard
write traces use 64-byte caches. Pass `--cache-size` to measure both
implementations with a different cache size. Commands and measurement
details are in `DESIGN.md`.

| | Rust | C |
|---|---:|---:|
| Mixed v2 filesystem workload (host, paired medians) | 468.8 µs | 617.2 µs |
| Write I/O workloads (host, short-run median time relative to C) | 0.096–0.818x | 1x |
| Read calls, mixed workload | 14013 | 18138 |
| Bytes read, mixed workload | 435536 | 441488 |
| Allocated blocks, mixed workload | 82 | 82 |
| Flash, Cortex-M0, same API trace, -Oz LTO | 19502 B | 18906 B |
| Flash, Cortex-M4 | 18792 B | 17756 B |
| Flash with write-only file-open attributes, Cortex-M0 | 20576 B | 19138 B |
| Flash with write-only file-open attributes, Cortex-M4 | 19832 B | 17986 B |
| Flash including read/write file-open attributes, Cortex-M0 | 21064 B | 19402 B |
| Flash including read/write file-open attributes, Cortex-M4 | 20366 B | 18270 B |
| QEMU Cortex-M0 trace (virtual SysTick ticks) | 10810 | 16341 |
| QEMU Cortex-M4 trace (virtual SysTick ticks) | 12598 | 18932 |
| Peak simultaneous stack and live heap, QEMU Cortex-M0 | 2816 B | 2920 B |
| Peak simultaneous stack and live heap, QEMU Cortex-M4 | 2712 B | 2808 B |
| Estimated stack plus peak heap, 64-block Cortex-M4 trace | 3408 B | 3512 B |
| Same estimate with write-only file-open attributes | 3440 B | 3520 B |
| Same estimate including read/write file-open attributes | 3456 B | 3512 B |

Writing 32 KiB in durable 64-byte appends read 737,328 bytes and took 516
erases in Rust. C read 767,712 bytes and took 606 erases. Both used 67
blocks. Four writers syncing in turn took 0.548×
C's time and used 70 blocks each. The fragmented workload used 209 blocks,
and both readers verified all 96 surviving files and the newly written file.
Buffered sequential and fragmented writes took 0.679× and
0.814× C's time. The 64-byte inline overwrite took 4.13 µs in Rust
and 5.05 µs in C. Both used two blocks and programmed 96 bytes. Rust read
2,160 bytes and C read 2,336.

With a 32 B cache, the fragmented workload still used 209 blocks in both
implementations. Keeping more of the scan in the existing allocation
cursor reduced Rust's reads from 8,952 to 6,851. C issued 5,725. Each
engine issued 1,043 programs, 65 erases and three syncs. Across 15 paired
samples of 192 iterations each, Rust took 0.838× C's time.

Updating a one-byte file attribute on each 256-byte write, with 136 bytes
of other configured attributes held constant, programmed 69,328 bytes in
Rust and 93,216 bytes in C. Both issued 257 device syncs and used 67 blocks.

On a RAM device with 4 KiB erase blocks, syncing 256 changed four-byte
attributes and a one-byte file write took 327.77 µs in Rust and 388.16 µs in C.
With 32 attributes the medians were 22.58 µs in Rust and 25.36 µs in C.
Both programmed the same number of bytes and issued the same number of
erases and syncs in each case.

On the host, opening a C-created file with 256 configured attributes and
reading seven bytes of data took 25.01 µs with the general mount and
23.23 µs with the immutable mount. The paired C builds took 257.64 µs and
269.95 µs respectively.

With 256 consecutive attribute types on a 4 KiB RAM image, opening and
reading the file took 10.64 µs in Rust and 260.73 µs in C. The previous
Rust build took 27.94 µs. Rechecking those attributes during sync with
their values intact took 3.79 µs, down from 12.49 µs.

On 16 KiB erase blocks, adding the 255th file to a sorted directory took
8,321 reads in Rust and 715,463 in C. Both programmed 3,136 bytes and
erased two blocks. The C reader verified all 255 names on the Rust image.

Mounting a volume with 192 files created in name order and counting its used
blocks took 1,268 reads in Rust and 82,306 in C. Both found six occupied
16 KiB blocks. With the same names created in shuffled order, Rust took
17,688 reads.

On a 192-file directory with one attribute per file and 16 KiB erase blocks,
mounting and moving the middle file to another directory took 1,976 device
reads in Rust and 119,501 in C on the same starting image. Both programmed
112 bytes and used two syncs.

A four-slot mount uses 288 B in both implementations. With one file open
the resident totals are 388 B for Rust and 436 B for C. Four files use
688 B and 880 B respectively. A single-slot Rust mount with one file uses
292 B. With a 32 B cache, the four-slot mounts use 256 B in Rust and 224 B
in C. With one file open, they use 324 B and 340 B respectively. Guest
RAM and virtual timing use a 16-block device. The standard
64-block trace uses 596 B more Flash than C on M0 and 1036 B more on M4.
With read/write file-open attributes, the gaps are 1662 B and 2096 B.
At a 32 B cache, M4's static stack plus peak heap estimate is 3360 B
versus 3400 B with write-only file-open attributes and 3416 B in both
implementations with read/write file-open attributes.
At a 128-byte cache, the read/write attribute trace peaks at 3080 B on M0
for both engines, and at 2960 B in Rust and 2968 B in C on M4.
With 256-byte caches, Rust uses 8 B less peak RAM than C on M0 and
8 B less on M4 in that trace. For cache buffers that occupy 32 to 64 B and
need no destructor, `Filesystem::mount` validates the volume with a short
borrow and uses the discovered metadata to construct the mount in the
caller. With larger buffers that need no destructor, it inlines a single
construction and validation step. With a 512 B cache, the read/write
attribute trace peaks at 4072 B on M0 and 3960 B on M4, below C's 4232 B
and 4120 B. It links 21032 B and 20366 B of Flash, against 19406 B and
18274 B for C.

The `--attribute-reopens` trace adds 96 attribute updates with metadata
relocations. With a 512 B cache, Rust takes 254751 and 184319 virtual ticks
on M0 and M4, compared with 273764 and 198666 for C. The peak RAM values
are 4280 and 4096 B in Rust, compared with 4472 and 4360 B in C.
With a 32 B cache, the M4 trace takes 180587 ticks in Rust and 186496 in C.
Its peak RAM is 2848 B in Rust and 2952 B in C.

The same write traces can use `Filesystem::with_mount`, which borrows the
mount in its final location. With a 512-byte cache, the read/write file-open
attribute trace peaks at 4064 B on M0 and matches the by-value mount at 3960 B on M4.
The scoped trace takes 24356 and 17866 virtual ticks, against 34961
and 27063 for C. It links 21008 B and 20384 B of Flash, above C's 19406 B
and 18274 B. Use `--scoped-mount` to reproduce the comparison.

On the ordinary trace, using `stat_into` and `read_into` took 10655 virtual
ticks on M0 and 12454 on M4. It links 19494 B on M0 and 18748 B on M4.
M4 peak RAM was 2720 B. The C trace uses the same caller-owned entry
interface in both runs.

For a 32 KiB file and cache widths of 64, 256 and 512 B, paired runs with the
general mount took 0.878–0.932× C's time for sequential eight-byte reads
and 0.719–0.773× C's time for random 32-byte reads.
With the immutable mount and a 64 B cache, a separate 21-sample paired run
measured sequential reads at 0.806× C's time.
Both engines issued zero programs, erases and syncs during these reads.
The emulated firmware reads a C-generated 4 KiB file through both the
general four-slot mount and `ReadOnlyFilesystem`. The general mount also
has a C comparison with writes enabled at build time.

| Firmware and metric | Rust M0 | C M0 | Rust M4 | C M4 |
|---|---:|---:|---:|---:|
| Immutable mount, linked Flash (B) | 5040 | 5690 | 4474 | 4904 |
| Immutable mount, virtual ticks | 9028 | 11493 | 9620 | 10005 |
| Immutable mount, peak RAM (B) | 808 | 896 | 736 | 784 |
| General mount vs. `LFS_READONLY`, linked Flash (B) | 5924 | 5690 | 5334 | 4904 |
| General mount vs. `LFS_READONLY`, virtual ticks | 9158 | 11493 | 9896 | 10005 |
| General mount vs. `LFS_READONLY`, peak RAM (B) | 1008 | 896 | 920 | 784 |
| General mount vs. writable C, linked Flash (B) | 5924 | 13940 | 5334 | 13142 |
| General mount vs. writable C, virtual ticks | 9158 | 11988 | 9896 | 10581 |
| General mount vs. writable C, peak RAM (B) | 1008 | 1016 | 920 | 984 |
| `with_mount` vs. writable C, linked Flash (B) | 5776 | 13940 | 5146 | 13142 |
| `with_mount` vs. writable C, virtual ticks | 9147 | 11988 | 9841 | 10581 |
| `with_mount` vs. writable C, peak RAM (B) | 992 | 1016 | 912 | 984 |

A `ReadOnlyFilesystem` with this geometry occupies 160 B. Each open file
adds 28 B, so four files and the mount together use 272 B.

On the 48-block v1 migration fixture, Rust programmed 1184 bytes and erased
8 blocks. The C converter programmed 3968 bytes and erased 23 blocks. The
converted trees used 18 and 28 blocks respectively.

The migration firmware converts that image, mounts it with four handle slots
and reads the 1,151-byte file through EOF. Linked Flash includes the caller.

| Migration trace | Rust M0 | C M0 | Rust M4 | C M4 |
|---|---:|---:|---:|---:|
| Flash (B) | 11,254 | 15,740 | 10,986 | 14,892 |
| QEMU virtual SysTick ticks | 56,709 | 129,861 | 62,786 | 129,881 |
| Peak simultaneous stack and live heap (B) | 1,544 | 1,960 | 1,448 | 1,840 |

## Differences from C

- When a corrupt directory read can hide a newer entry ID, a writable lookup
  retries the pair once. Repeated corruption returns `Error::Corrupt`.
  A read-only lookup can still use the surviving directory revision.
- If mounting used a partial directory after a read failure, the first mutation
  rechecks the metadata thread. Superblock upgrades and directory repairs also
  verify the current directory before publishing changes.
- A pending cross-directory move only hides its source entry; C also
  renumbers the entries after it, which makes the following entry
  unreadable until the move is resolved.
- Moving a directory into its own subtree returns `Error::Invalid`. C v2.11.3
  accepts the move and the original path becomes unreachable.
- After relocation, `rename` resolves the pending move using its persisted source.
- Recovery repairs orphans before resolving a pending move, so power loss
  during recovery cannot delete an extra entry; `make_consistent` stores a
  pending gstate in another pair when the root is full.
- Paths are raw bytes: any `AsRef<[u8]>` works (`"/a"`, `b"/raw-\xff"`).

See `DESIGN.md` for the design and measurement details.

## License

Licensed under the BSD-3-Clause license ([LICENSE](LICENSE)). The pinned
upstream C reference sources under `reference/littlefs/` are also licensed
under BSD-3-Clause (`reference/littlefs/LICENSE.md`).
