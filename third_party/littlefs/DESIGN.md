# littlefs — design notes

Independent Rust implementation; it replaced an earlier 53k-line crate
(~6x C flash, ~1.6x C time) that was deleted.

## Goals

- littlefs v2.0 and v2.1 on-disk formats, interoperable with C littlefs v2.11.
- ROM, RAM and CPU at or below the C reference on the existing probes
  (`tools/size.py` trace, `tools/compare.py` v1 bench, `compare_io.py`).
- `no_std`, no heap, no `unsafe`, no dependencies.

## Key decisions

- **Compile-time geometry.** `Storage` carries `READ_SIZE`, `PROG_SIZE`,
  `BLOCK_SIZE`, cache/lookahead buffer types as associated consts/types.
  Alignment and division fold to shifts/masks; config errors are compile errors
  (inline `const` asserts). `block_count` stays runtime (0 = read superblock).
- **Zero allocation.** Caches and lookahead are inline arrays (`[u8; N]` via the
  `Buffer` trait). File caches live inside the `File` handle (caller memory).
- **Borrow-checked handles.** `Filesystem<'s, S, N>` borrows the storage;
  `File`/`Dir` borrow the filesystem (`RefCell` core), so several handles can be
  open at once and unmount-with-open-handles cannot compile. `N` = max open
  handles (fixed slot table replaces C's intrusive `mlist`).
- **Same algorithms as C where they define media/wear behaviour** (commit,
  compaction, split, relocation, allocator, CTZ). The mixed workload matches
  C's program and erase counts.
  Random overwrite copies the unchanged suffix in aligned chunks.
- **Rust-side improvements**: enums for commit sources/outcomes instead of
  magic ints and void pointers; non-recursive traversal with a one-level cursor
  stack; chunked copies instead of C's byte-at-a-time copies; panic-free slice
  helpers (no panic/fmt machinery is linked); `Result<(), Error>` encodes `Ok`
  as 0 like C's `int` returns.

See [allocation accounting](docs/allocator-integration.md) for lookahead and
bad-block reporting semantics. The opt-in v1 converter visits directories
repeatedly to emit entries in v2 lookup order. Each pass reads names into
one 255-byte buffer. The last emitted name and the current candidate each
keep a 16-byte prefix and an address in the original v1 page. Comparisons
read the suffix only when equal prefixes require it. Longer names precede
their strict prefixes, including across split pairs. Each page cursor
carries its own bound on the number of pairs it can visit. Conversion RAM
is independent of directory size. Mounts with up to 256 bytes of handle
slots reuse their metadata code during conversion. Larger handle tables and
migration-only callers with zero slots use a one-slot converter.

## Metadata reads and writes

The program cache records how far a write has initialized its current window.
A zero length frees the window for reuse, including writes to block zero.
A write beyond that frontier pads the gap with erased bytes. Flush pads only
to the device's next program boundary and retains the frontier if programming
or verification fails. A retry can still extend the data into that padding.
A regression reuses a buffer filled with stale data across blocks, gaps and
a failed flush. Across eight RAM geometries with program units from 1 to
2048 bytes, the resulting images and device operation counts matched the
previous writer. Upstream C read back all 200 files and eight attributes.

Each metadata pair needs two distinct block addresses so compaction can erase
the destination while retaining the active commit. Pair lookup checks this
before reading either revision. The converter checks both physical superblock
members for a v2 commit before deciding which format owns the tree. A v2
commit in either member makes v2 authoritative. This matters if power failed
during the switch and an application subsequently wrote a file on the v2 mount.
With one v2 member and one valid v1 member, all 428 single-read fault trials
preserved the later v2 file, including after retry. With two valid v2 members,
injecting both error kinds at each of 198 reads caused zero programs and erases in all
396 trials. Every retry also left the two superblocks intact.

If one v2 member survives, the converter authenticates its record history
and streams it into the spare with a 16-byte buffer. The first destination
checksum covers all copied records. The spare's revision is one less than
the source's, including across wraparound. A regression interrupts every
device read and mutation during repair of a root with four successive
attribute values. After retry, either member by itself retains the fourth
value. A second source check during copying rejects a changed payload
before publishing it. The tests also repair history beyond a smaller
configured metadata limit and exercise checksums spanning 2 KiB program units.
The upstream C reader mounts each member independently on four fixtures,
including a v2.0 image and interrupted directory operations.

A failed device sync can leave every byte visible to the next call. After
mounting v2, migration issues a device barrier before erasing the spare
or returning success with two valid members. A RAM device with separate
visible and durable images fails the final sync in a v1 conversion and in
a standby repair. After a successful retry and loss of either superblock,
the durable image retains every file. If the source barrier fails, the
converter leaves the only durable v1 member intact.

During v1 conversion, an invalid length or CRC on a successfully read page
allows the other revision to be considered. A device error stops the comparison
before either revision can be used as a writable spare. Previously a transient
corruption report at read 389 of the reference fixture let migration succeed
with 14 of 38 root directory entries. At every read in the corrected conversion,
one-shot I/O and corruption errors are followed by a successful migration or
retry. Each trial verifies all root entries, the raw-byte name and both nonempty
files. The reference fixture has 4,665 first-pass reads, giving 9,330 fault
trials. A permanently unreadable superblock member causes zero writes in both
the v1 and already-converted fixtures. Two further v1.7.2 images used 512-byte
and 1024-byte erase blocks with 22 names each, ranging from 15 through
255 bytes. After conversion C v2 verified each file's distinguishing byte
and the directory order, including names differing only at byte 255.

Only metadata blocks with a readable revision enter the commit scan. If the
newer log fails CRC verification, its readable partner can supply the last
committed state. A fault-injection test rejects each revision in turn, then
removes the backup and rejects the remaining revision-zero header. This
checks that a failed read cannot supply a zero seed for CRC verification.
A writable path lookup retries the pair once when a device read reports
corruption. A second uncertain read returns `Corrupt`. A read-only lookup
can still use the last verified commit. A RAM test interrupts aligned reads
in both members with the sibling sorted before and after the target. It
reopens the image to verify both files and checks that a persistently
unreadable revision prevents opening for write, removing the entry, garbage
collection and allocating a data block for an already open writer.

Mount and resize require the superblock selected by the current metadata
cursor to contain all six words. A standby log can pass CRC verification
with an invalid superblock length. In the growth regression, losing the
active member makes the engine select that standby. Lengths of 12, 23 and
25 bytes return `Corrupt` while preserving the mounted block count and
issuing zero programs or erases.

New metadata pairs check the standby's revision before linking the pair.
The allocator skips a free standby whose revision read returns `Corrupt`,
with an exception for the two fixed anchor blocks during format. A five-block
RAM image exercises directory creation, a child write and remount with an
unreadable free revision.
An erase can retire a standby that is already linked. Compaction passes
its verified source cursor to the allocator until a replacement is ready.
Reference searches retain the original and current source cursors while
redirecting links. The scanner accepts a missing standby in these walks
only after a complete active-member read matches a source pair and commit
frontier from the same edit. Both old members remain reserved until the
thread link changes. The regression exercises a cache-backed allocation
window and a separate scratch bitmap.
The initial commit returns before the link repair reserves space for its
source cursors. Reference searches return the nonzero parent or predecessor
tag to the caller.
Relocation redirects the parent and predecessor through one loop. Both
searches borrow the same source pair from its verified cursor. If either
redirect relocates its own pair, that cursor becomes the next source. The
standard write probes save 32 B of Flash on M0 and 30 B on M4. With 96
extra attribute updates and `BLOCK_CYCLES` set to 1, QEMU entered the
relocation loop three times at a 64 B cache and four times at 32 B, 128 B,
256 B and 512 B. The 64 B, 128 B and 512 B runs used 16 B more peak RAM on
M0 and 8 B more on M4 than the previous Rust build. All ten peaks stayed
below C. Across 572 injected power cuts, the recovered images and mutation
counts matched the preceding build. The pinned C reader recovered the
expected payload from each image.
Formatting a volume with room for fewer than eight metadata bytes returns
`NoSpace` when it cannot fit the initial commit.
A device that discovers its capacity from the superblock requires at least
two blocks for the anchor pair. The mount test writes checksummed headers
advertising zero, one and two blocks and verifies each result.

A v2.1 commit permits an append only if its own forward checksum covers
the next program unit on the mounted device. The reader discards the
previous forward checksum when a new commit starts. A commit checksum
must also fit entirely inside its declared tag payload. Tests cover a
missing or short forward checksum, an incomplete checksum word, and a real
volume moved from eight-byte to sixteen-byte program units. In the last
case the first update compacts into the other block and survives remount.

The terminal checksum is aligned within `METADATA_MAX`. A commit ending at
that limit still samples the next physical unit when it exists to encode
the validity bit, and omits the forward checksum. With 512 B erase blocks,
16 B program units and a 128 B metadata limit, adding a 52 B root attribute
programs 64 B and erases zero blocks in Rust. C v2.11.3 and the previous
Rust writer program 128 B and erase one block in the v2.1 trace. Both v2.0
and v2.1 images pass attribute readback in both directions.
The writer takes the perturbation bit from the first bytes of the next
program unit and checksums the remainder through its read cache. If either
read reports corruption, it omits the forward checksum and marks the log
for compaction. A fault test rejects the first and last read of a 64-byte
unit and checks the append decision both before and after remount.

A backwards lookup stops at the matching tag before reading the word that
links it to its predecessor. The structure decoder returns an inline payload
location, a CTZ head and length, or a child directory pair. Opening an inline
file can fill its handle cache directly from that location. Edits that fit
the mounted inline limit update the handle's bytes and length immediately.
Opening the file again returns the previous committed version until sync
publishes the metadata. Only a CTZ write has an unpublished data chain for
the allocator to visit. During compaction the forward traversal supplies
the length of the remaining committed log as its cache hint. A fill stays
within the aligned cache window. The traversal stops at the final verified
checksum header. Earlier checksums remain in the XOR chain.
Pending attributes pass through
that same cursor. A file sync that changes only attributes keeps the existing
file structure. Only the final occurrence of each custom attribute key is
emitted, in order of those final occurrences. On a two-block image, the
duplicate-key regression now produces the same bytes and erase count as a
batch containing just the final values. A torn-write test checks that file
contents and both attribute values all belong to the same committed version.
Compaction drops an attribute deletion even when it is the last pending
change. Appending still writes the deletion so it hides the older value.

Directory links, CTZ heads and lengths, and forward checksums travel through
the commit path as pairs of native words. The writer converts them to
little-endian at the media boundary.

A compaction redirects the parent only when it writes to a different
physical block. If the wear interval expires on a full volume, the child
can still compact into the other member of its existing pair. In a
four-block RAM image with 512-byte blocks and `BLOCK_CYCLES = 1`, 64
successive 48-byte attribute updates left the root pair byte-identical.
Starting at remount, Rust made 127 programs, 10 erases and 64 syncs. C
v2.11.3 changed the root and made 133 programs, 10 erases and 70 syncs.
Both readers recovered the file and the final attribute on their own images.
New pairs seed their first revision within the signed comparison range of
the recycled block. Tests exercise revision rollover and the maximum
`u32` wear interval.

A metadata commit owns its program cache until its CRC and sync complete.
The append attempt lends the same cache to compaction when it needs a
replacement log. Each split or replacement resets the cache and checksum
state before writing its own revision. That releases the previous data
without clearing the entire buffer. An I/O error ends the edit and drops
the buffer with it.

Metadata commits can use a 64-byte program window independently of the
file and read cache. This applies to inline byte-aligned caches larger than
128 B when 64 B is a multiple of the program unit and divides the erase
block. Backing storage with its own layout or destructor keeps the device's
cache type. Two mutable borrows give the shared writer the position and
byte slice. Wide configurations use this view for both file data and
metadata, so the programming loop is linked once for both buffer sizes.
The pinned inline copier aligns its verified copy to the program window it
actually holds. Its regression recycles the metadata of a 400-byte file
through a 256-byte file cache and checks all seven 64-byte programs.

The fault-injection test rejects the program for an attribute update, then
closes a dirty file in a different directory. After remount, the file has
its new data and the rejected attribute is absent. Split selection replays
live records against a byte budget and stops at the first record that would
exceed it. A device error while determining whether the range fits propagates
to the caller.

A checksum tag can span at most 1026 bytes. The complete footer takes 20
bytes before alignment. A program unit of at most 1007 bytes therefore
needs only one checksum, which the Rust compiler can determine from the
storage type. Wider units can require several linked checksums. After sync,
the writer verifies the original data, each intermediate tag and checksum,
and the final footer before publishing the next append position. A 4096-byte
page test omits a programmed byte at four positions and checks the next
append after remount. For program units of 1007, 1008 and 4096 bytes, both
implementations produced byte-identical freshly formatted images. The C
writer, Rust editor and C reader also preserved a 1559-byte file and its
custom attribute on each geometry.

## Slot table (replaces C mlist)

Each slot is 32 bytes on Cortex-M. The allocator sees each writer's current
block and the CTZ chain it extends. A directory uses the same words for its
committed log offset, previous tag and iteration position. Its flags also hold
the entry count and split bit. Advancing through a split reads the tail link
once. Namespace commits update each live cursor, including when removing the
last entry drops a pair from the thread.

The mount caches one committed parent in the suffix of its read buffer
when the allocator can describe the next free run in scalars. Writers can
reuse that descriptor with all slots occupied. An irregular window uses
the suffix for exact occupancy bits. When a writer requests the suffix,
the allocator keeps the current occupancy word in its cursor. A later scan
revisits the rest of the window. The writer invalidates the descriptor
before changing metadata, including on an append that subsequently fails.
A regression fills the last slot alternately with a file or directory
while three writers sync across two directories, then checks every byte.

File creation registers its handle after the metadata commit succeeds. A
local split translates the insertion id to the new pair; if the commit also
modified the thread, the path is resolved again before the slot is claimed.

Creating a child directory first compacts the unpublished pair and then links
the surviving pair into its parent. A rejected first program can replace the
destination block before any directory entry points to it. A regression test
remounts after this fault and verifies the child, its older sibling and the
additional two live blocks.

Directory reads advance the entry id after a successful read or a confirmed
missing entry. An I/O error preserves the current entry for a retry.
A directory move checks each ancestor while resolving the destination. The
parent metadata pair and name tag identify the source even through `.` and
`..` components. Moving it into itself returns `Invalid` before any move
record is written.

Namespace operations keep temporary directory descriptors on the caller's
stack. A commit reports whether it changed the metadata thread. After a
thread update, mkdir resolves its insertion position again. Remove and
rename recover orphans and finish the persisted move in the same order used by the first mutation
after remount. When the commit stays local, the saved directory
descriptor suffices to unlink an empty directory directly. Removal and
cross-directory rename use the same source deletion. The destination commit
returns before the source deletion starts, releasing its scratch storage
before another directory can split or relocate. Conditional operations that
are absent have a deleted length and a no-op type. A regression forces a
compaction while moving a file into a directory with one sibling. After
remount, both names, their contents and the moved attribute are checked.
This catches a carry from a placeholder entry id into the tag type that
previously wrote a zero-length name over the sibling.

A fault-injection test rejects writes to both members of the destination
metadata pair during a cross-parent directory replacement. It cuts power at
each program or erase, recovers the volume, and checks the exact tree and
block count. A completed replacement releases the empty directory's two blocks.

## Deliberate divergence from C

- **Pending-move ids stay physical.** C's `fetchmatch` renumbers entries
  after a pending move's source while `getslice` treats the source id as a
  hole, so until the move is resolved by the next write the entry right
  after the source cannot be read (seen with C's own `list` on an image cut
  during a cross-directory rename: `/a/f12` missing until `mkdir` triggers
  `demove`). Here the source is hidden and every other id is unchanged.
  Directory seek skips that physical ID when counting visible names. A
  forward seek within the current metadata pair needs no device reads.
- **Rename resolves the source again** when a relocation may have changed it
  during the destination commit (the source can be its predecessor).
- **Recovery order.** Orphans are repaired before a pending move is resolved.
  A move's source can sit in the off-thread replacement pair of a
  half-orphan; deleting it there first does not clear the move in the gstate
  a later mount sees, so a recovery interrupted after that delete replays the
  move and deletes the next entry. C has this order and loses
  `/relocated/file` on `tests/fixtures/half-orphan-alias-move.img` when power
  fails after its first recovery write.
- **`make_consistent` with a full root** writes the pending gstate to the
  next pair that has room (it is XORed over the thread); C returns NoSpace
  on `tests/fixtures/packed-global-recovery.img`.
- **Oversized inline files** (written with a larger cache) are not rewritten
  from a partial cache on sync. The file cache keeps the prefix; reads beyond it
  fetch the suffix from the metadata entry. An overwrite that needs promotion
  copies the prefix, edited bytes and original suffix into one data block.
  Truncation copies just the retained prefix. Tests cover promotion with only
  one free block, an unlinked but open handle, rejected programs and torn writes.

## Status

The measurements below used rustc 1.99.0 (LLVM 23.1.1) and Clang 17.0.1
on x86-64 Windows. Both host binaries used level 3 optimization and LTO.
Both ARM probes used size optimization and LTO.

- C interop both directions (`tools/compare.py --interop-only`). With
  4096-byte blocks and a 1022-byte name limit (`tools/check_long_names.py`),
  each engine also listed and
  read names of 255, 256, 511, 512, 768, 1021 and 1022 bytes written by the other,
  including a cross-directory rename at the limit.
- A host replay of the pinned upstream tests matched 3,008 configurations
  and 112,126,931 trace events. The cases covered file reads and writes, seeks,
  truncation, interleaved handles, directories, paths, attributes, allocation,
  entry resizing and moves. The allocation, entry and move replay checked
  live-block use after closing the handles. Rust used at most the C block
  count at each of those checkpoints.
- A second host replay checked 92 configurations and 305,816 API events
  from the upstream superblock, relocation and orphan suites on 512-byte
  and 4 KiB erase blocks. It covered discovering the block count at mount,
  superblock expansion across remounts, and directory and file operations
  under relocation with `BLOCK_CYCLES` set as low as one.
- A fragmented volume exchanged between Rust and C also passed with
  1-, 2-, 3-, 5- and 37-byte lookahead buffers. In that experiment the ordinary
  Cortex-M0 and M4 QEMU probes with a 16-byte cache and one-byte lookahead used
  2692 and 2592 B of peak RAM in Rust, against 2857 and 2729 B in C.
  Virtual ticks were 13494 and 15049 in Rust, against 19822 and 20770 in C.
  Linked Flash was 19080 and 18388 B in Rust, against 18910 and 17760 B in C.
- A separate RAM-device comparison ran the upstream bad-block scenarios
  on 512-byte and 4 KiB blocks, using three erase values and five failure
  modes. Both implementations passed all 120 configurations for single,
  contiguous, alternating and anchored bad blocks.
  A second comparison ran the two upstream exhaustion workloads across
  the same block sizes, erase values and failure modes. Both implementations
  passed all 60 configurations, checking every completed write cycle and
  reopening the volume after `NoSpace`.
- The 178 passing checks cover 42 unit, 37 API, 20 basic, 19 fixture,
  35 allocator, 11 migration, 8 power-loss and 6 rustdoc tests. They include
  interrupted recovery and restart after every mutation in the C v1.7.2
  conversion fixture. `tools/check_migration.py` also migrates the same image
  using upstream `LFS_MIGRATE` at matching geometry and verifies both
  converted trees with the pinned C v2 reader. Rust read 74,640 bytes,
  programmed 1184 bytes, erased 8 blocks and needed 7 syncs. C read 124,368
  bytes, programmed 3968 bytes, erased 23 blocks and needed 51 syncs.
  The converted trees used 18 and 28 blocks respectively.
  The all-feature suite also passes on the minimum Rust version, 1.87.0.
  Clippy passes with `-D warnings`. All features build for thumbv6m and
  thumbv7em on Rust 1.87.0 and 1.99.0.
- Upgrading the two-block C v2.0 image programs 80 bytes with one erase
  and one sync. C v2.11.3 programs 112 bytes with one erase and two syncs.
  Rust checks the global-state bits that would be written before issuing
  a second commit. On decode, the ten on-disk padding bits are excluded
  from the in-memory orphan count and upgrade flag. Across all six
  interrupted-recovery fixtures, another mount and recovery after a
  successful repair requires zero programs and erases.
- On a live mount, orphan repair reconnects directory links and leaves a
  newly allocated directory available to its creator until publication.
  Skipping the subsequent removal pass reduced device reads from 40 to 20
  in the unpublished-directory fixture. After a simulated power cut, Rust
  and C both reclaimed its two blocks and produced byte-identical images.
- In the paired host mixed workload, Rust took 483.4 µs and C took 627.8 µs.
  Each binary ran 18 samples of 300 iterations.
  Rust made 14013 reads totaling 435536 bytes. C made 18138 reads totaling 441488 bytes.
  Both made 677 programs, 92 erases and 108 syncs and used 82 blocks.
- The thirteen I/O cases took 0.080–0.960× C's median time in seven samples
  of 18 iterations. Rust read fewer bytes in 12 of the 13 cases.
  The file-attribute workload read 4,640 more bytes per iteration than C.
  A full allocation window can evict the cached parent, which sync then reads
  again. The immutable mount's random-read trace read 848 fewer bytes.
  Both engines
  used the same number of blocks and issued the same number of syncs in each case.
  Ten single-file cases used 67 blocks. Reopening for each 64-byte append
  to a 32 KiB file required 162544 program bytes and 516 erases in Rust,
  compared with 185520 bytes and 606 erases in C. Rust read 737328 bytes
  and C read 767712 bytes. At 256 bytes per durable append, the two engines
  required 177 and 199 erases respectively. Four concurrent writers took
  0.554× C's time and 170 versus 198 erases, using 70 blocks each. Nine
  cases matched C's program and erase counts. Writing 32 KiB after
  deleting alternate files took 0.845× C's time and occupied 209 blocks.
  Each reader verified the new file and all 96 survivors in images produced
  by both writers.
  A longer run of the two buffered write cases with the preceding build
  used 21 samples of 120 iterations per case. Sequential
  64-byte writes took 31.70 µs in Rust and 51.07 µs in C (0.621×). After
  fragmentation they took 121.88 µs and 153.96 µs respectively (0.792×).
  Two read workloads on a 32 KiB file verify every returned byte.
  In paired runs of 18 samples with 96 iterations each, eight-byte
  sequential reads took 42.45 µs in Rust and 45.03 µs in C. Paired random
  32-byte reads took 56.39 µs and 74.81 µs respectively.
  Rust issued 1127 and 4581 device reads. C issued
  1470 and 5019. Both retained 67 allocated blocks and issued zero programs,
  erases and syncs. With the immutable mount, the longer sequential read
  run had a median paired ratio of 0.829× C's time, and random reads had
  a ratio of 0.709×. On the general mount,
  small reads fill the file's private
  cache. When the whole request fits in a cached block window, the hosted
  build copies the slice and returns immediately. Failed refills invalidate
  the cache and preserve the cursor at the last completed block boundary,
  or its initial position within the current block.
  Updating a one-byte sequence attribute alongside 96-byte and 40-byte
  constants on each 256-byte write took 0.375× C's time in paired runs. Rust programmed 69,328
  bytes and erased 186 blocks. C programmed 93,216 bytes and erased 253
  blocks. Both used 67 blocks and issued 257 syncs. Both readers
  verified all three attributes in both images.
  A hosted scan of 16–256 consecutive attribute types uses the key's
  wrapping distance from the first type to index the descriptor slice.
  The pending-key bitmap also counts distinct types. When that count
  covers the whole descriptor list, replay can advance directly through
  selected descriptors in their original order. The bare-metal build
  uses the bounded linear lookup.
  In paired host runs on a 4 KiB RAM image, Rust took 27.94 µs before the
  change and 10.64 µs after it to open the file with 256 consecutive keys,
  read seven data bytes and verify the buffers. C took 260.73 µs on the
  same image. A writable handle rechecking 256 unchanged values after
  exposing the descriptor slice took 12.49 µs before and 3.79 µs after
  for consecutive types. Shuffled types took 12.40 µs and 11.47 µs.
  A longer paired workload updating 768 descriptors with repeated
  types took 398.0 µs before and 406.3 µs after. The device operation
  counts matched for each before-and-after workload, and all 18 output
  images matched byte for byte. The Windows probe added 528 B of `.text`
  and 24 B of `.rdata`. The measured Cortex probes had identical linked
  Flash, virtual time and peak RAM before and after the change.
  The inline case overwrote a 64-byte file with 64 overlapping eight-byte
  writes before close. Rust read 2160 bytes and C read 2336. Both programmed
  96 bytes, issued one sync, erased zero blocks and occupied two blocks.
  Both readers verified the contents after remount. An 18-sample repeat of
  500 iterations rotated all six orders of the three binaries. Median time
  was 4.40 µs before caching the parent at open, 4.01 µs after and 5.14 µs in C.
- `tools/check_wear.py` replaces a 32-byte file 100,000 times per workload
  with `block_cycles = 500`. Both implementations used four live blocks,
  programmed 7,086,720 bytes and issued 14,287 block erases per workload. Their
  erase histograms matched, and each reader verified the other writer's
  final file. The bench-wear command accepts `--remount-every N` to unmount
  and mount again between batches of `N` replacements.

  | Blocks | Remounts during writes | Most erases in one block |
  |---:|---:|---:|
  | 64 | 0 | 501 |
  | 32 | 5,882 | 1,132 |
  | 197 | 5,882 | 1,002 |

  Both remount workloads restart allocation every 17 writes. A trial
  that rotated the allocation seed by 11 bits and added each verified
  checksum raised the peak to 1,503 erases in both workloads.
- The M4 static call graph for the ordinary 64-block trace estimates 3384 B
  for Rust. C's deepest stack is 3288 B. Adding its maximum live heap of
  224 B gives an estimate of 3512 B. With write-only file-open attributes,
  the estimates are 3424 B for Rust and 3520 B for C. The graph includes file
  synchronization callbacks, attribute replay, block visitors and the device callbacks
  reachable from each C function. For straight-line wrappers whose Thumb
  instructions restore all saved registers before a tail branch, the tool
  counts the larger of the wrapper and callee depths. For other edges it
  retains the caller's frame.
  A Rust allocator scan can walk the directory thread before selecting a
  block. Its stack unwinds before programming the block and reserving the
  temporary buffer used to copy file data or CTZ links. The scan visits open
  file roots in a separate stack frame after walking the directory thread.

The ARM API trace now consumes the directory type returned by `stat("/")`.
C specifies the size field for regular files only. Both traces produce
checksum 39 with the current input. `tools/size.py --qemu` executes both
ELFs against a 16-block RAM image with QEMU instruction counting enabled.
From device reset to the result, the guest SysTick counted 10810 ticks for
Rust and 16341 for C on the emulated M0, and 12598 and 18932 on the M4.
These measure guest virtual time.
Physical flash latency and processor cycles require separate measurements.
The link-only size comparison retains its 64-block geometry.

`python tools/size.py --migrate` links the v1 conversion and a v2 readback
with four handle slots. Adding `--qemu` restores the C v1 fixture in
48 RAM-backed 256-byte blocks. The trace reads `/nested/data` in 32-byte
chunks through EOF. Both engines return checksum 3834707212. The fixture
bytes and the common device shim are excluded from linked Flash. The SysTick
counter starts after restoring the fixture. `python tools/qemu_ram.py --migrate`
measures the same guest binaries.

Pass `--check-parity` to each command below to make a regression against C
fail the measurement after writing the report for both targets.

```sh
python tools/size.py --migrate --check-parity
python tools/size.py --qemu --migrate --check-parity
python tools/qemu_ram.py --migrate --check-parity
```

| Migration and readback | Rust M0 | C M0 | Rust M4 | C M4 |
|---|---:|---:|---:|---:|
| Linked Flash (B) | 11254 | 15740 | 10986 | 14892 |
| Guest virtual SysTick ticks | 56709 | 129861 | 62786 | 129881 |
| Peak simultaneous stack and live heap (B) | 1544 | 1960 | 1448 | 1840 |

The v2 file-read trace uses the upstream host oracle to prepare a 4096-byte
file on 16 RAM-backed 512-byte blocks. Each guest reads it in eight-byte
chunks, then seeks to 128 deterministic offsets and reads 32 bytes at each
one. The four Rust guests and their C controls match the independently
computed checksum 4245814405. C uses `LFS_READONLY`. Both Rust API paths
run the same trace. Flash excludes the fixture and the common device shim.
Guest time starts after fixture restoration. Peak RAM includes the caller
and the live heap.

| Firmware and metric | Rust M0 | C M0 | Rust M4 | C M4 |
|---|---:|---:|---:|---:|
| Immutable mount, linked Flash (B) | 5040 | 5690 | 4474 | 4904 |
| Immutable mount, virtual ticks | 9028 | 11493 | 9620 | 10005 |
| Immutable mount, peak RAM (B) | 808 | 896 | 736 | 784 |
| General mount, linked Flash (B) | 5924 | 5690 | 5334 | 4904 |
| General mount, virtual ticks | 9158 | 11493 | 9896 | 10005 |
| General mount, peak RAM (B) | 1008 | 896 | 920 | 784 |

The immutable mount borrows its device exclusively. A file handle stores
the logical position and a physical cursor into either an inline extent or
a CTZ chain. Multiple readers share the mount's cache. A lookup can evict
that cache while the other readers keep their positions. An in-block seek
reuses the physical cursor. A backward seek checks the CTZ mapping before
reusing it, including near a block's pointer table. The mount checks
commit CRCs and reconstructs pending move state. Only a writable mount
checks erased space for its next commit and collects an allocation seed.
The first allocation scan reduces that seed by the mounted block count.
Growth resolves the seed using the original count before updating the
in-memory geometry. Shrinkage starts the allocation scan at block zero.
Both mount types use the same directory iterator logic. The immutable
iterator owns its cursor and a writable iterator registers its cursor in
the mount so namespace changes can fix it up.

With the measured 64-byte cache, the M4 immutable mount occupies 160 B,
each file 28 B and each directory 36 B. The M4 peak stack estimate is
752 B, including the caller. C has a 624 B stack estimate and
224 B maximum live heap. Some C allocations occur after its stack peak.
The runtime RAM probe records both at the same instant.

```sh
python tools/size.py --read-only-mount --check-parity
python tools/size.py --qemu --read-only-mount --check-parity
python tools/qemu_ram.py --read-only-mount --check-parity
python tools/ram.py --read-only-mount
```

Use `--file-reads` for the four-slot general mount running the same reads
against `LFS_READONLY`. Use `--file-reads-writable` with the same tools to
build C with write support and run the same trace. With writes enabled in C,
Rust uses 5924 B of Flash against 13940 B on M0, and 5334 B against
13142 B on M4. The checksums match (4245814405). Rust uses 0.764× and
0.935× C's virtual SysTick ticks respectively. Peak RAM is 8 B below C
on M0 and 64 B below C on M4.

At 64 B, the previous by-value Rust trace copied the 284 B filesystem
state into its final location after the metadata scan. The caller held
stack space for both states during that scan. `Filesystem::mount` now
checks the volume with a short device borrow for destructor-free cache
buffers occupying 32 to 64 B. It carries forward the root, geometry,
limits, pending namespace state, recovery flags and allocation seed.
The `const` condition selects the construction path before inlining.
The final object starts with an empty read cache and handle table. A partial
mount still confirms the discovered geometry and metadata before writing.
The staged construction originally dropped the by-value pure-read peak
from 1176 to 992 B on M0 and from
1088 to 912 B on M4. The 64 B ordinary write trace adds 104 B and 120 B
of linked Flash respectively, with the same peak RAM. In ten of the 13
host I/O workloads at 64 B, starting with an empty cache adds two 16 B
reads per iteration, which includes two mounts. CI compares Flash, guest
time and simultaneous stack plus live heap against writable C.

```sh
python tools/size.py --file-reads-writable --check-parity
python tools/size.py --qemu --file-reads-writable --check-parity
python tools/qemu_ram.py --file-reads-writable --check-parity --trace-peak
```

`Filesystem::with_mount` borrows a locally constructed read/write mount
for a fallible callback. The callback's borrow bounds each handle's
lifetime. In the file-read trace this eliminates the transfer of the
mount object to the caller. Both cores return the same checksum as writable
C. The scoped trace uses 8 B less peak RAM than the by-value Rust trace
on each target.

| Scoped file-read trace | Rust M0 | C M0 | Rust M4 | C M4 |
|---|---:|---:|---:|---:|
| Linked Flash (B) | 5776 | 13940 | 5146 | 13142 |
| Guest virtual SysTick ticks | 9147 | 11988 | 9841 | 10581 |
| Peak simultaneous stack and live heap (B) | 992 | 1016 | 912 | 984 |

```sh
python tools/size.py --file-reads-scoped --check-parity
python tools/size.py --qemu --file-reads-scoped --check-parity
python tools/qemu_ram.py --file-reads-scoped --check-parity
```

Ten v2 images, including the pending-move and relocation fixtures, were
mounted through both public interfaces. They returned matching trees,
bytes, geometry and block references. The one-byte-cache test forces each
metadata word to span four windows. Injecting device errors during a CTZ
read also checks its restart position after another caller replaces the
shared cache.

An additional 96 model-generated images had their file and attribute bytes
verified by C. Each was mounted read-only with three cache sizes. Two readers
read the same file forward and backward in seven-byte chunks, interleaving
directory scans. All 288 mounts returned the expected bytes, preserved the
image and issued zero program, erase and sync calls.

Before sharing the mount's metadata code and compacting the v1 sort state,
the same Rust firmware used 27372 B on M0 and 26100 B on M4. The observed
peak RAM was 2056 B and 1920 B respectively. C needed 104 B of live heap
during the trace. The Rust build uses zero heap.

Opening a file selects its synchronization operations once. A read-only
handle only releases its read cursor when seeking or synchronizing. A writer
can also finish a pending copy and publish changes. A read-only open with
truncation still selects a writer so dropping the handle publishes the new
length. Each ARM handle stores a four-byte function pointer. Its
`FileAction` carries borrowed attributes only for sync. A plain writer
passes an empty slice to the sync routine, so the linker can discard the
file-open attribute writer in the ordinary firmware.
In the conversion and readback firmware the linker can discard the regular
v2 file writer and directory commit paths. The previous firmware that
retained them occupied 18,112 B on M0 and 17,746 B on M4.

`tools/qemu_ram.py` executes the same guest ELFs and reads the stack pointer
before Thumb instructions that adjust it. It tracks each successful malloc
and free and records stack plus live heap at the same point in the trace.
The peak was 2816 B for Rust and 2920 B for C on M0, and 2712 B and 2808 B
on M4. These figures include trace-local objects and exclude board startup
and the simulator's static flash and arena buffers.

With the same 64-block workload, size optimization and LTO, Cortex-M0 uses
19502 B against 18906 B in C. Cortex-M4 uses 18792 B against 17756 B.
These totals include the calling trace and compiler runtime. The pair lookup
handles a corrupt log read before checking the saved source cursor for a
relink. A read-only lookup can keep its last verified commit. The reverse
lookup forms the entry-ID mask directly from its global flag. Together
these changes save 16 B on M0 and 20 B on M4 for each
512-byte-block write trace.

The forward scan extracts the tag type once after checking the valid bit.
Its high three bits identify the record family. The scanner uses the
remaining bits for checksum subtypes and tail flags. Reusing the decoded
type saves another 12 B of linked Flash on M0 and 18 B on M4 in the
standard write trace. On M0, the two general-mount file-read traces add
4 B of Flash and 8 B of measured peak RAM, and remain below the writable
C controls. The previous and current scanners produced identical bytes
and device operation counts at 572 power cuts involving relocations or
directory replacement. The upstream C reader opened every recovered image.

Bare-metal builds generate a 64-byte CRC table at compile time and use two
lookups per byte. The previous 16-byte table recomputed partial remainders
during each lookup. The full table adds 32 B of linked Flash on M0 and 38 B
on M4. Across 40 configurations, virtual ticks fall and measured peak RAM
matches the preceding Rust build on both cores. Host builds use 48 bytes
of compile-time constants to fold a whole byte. The upper two groups of
three bits index the same eight words. A polynomial reference checks both
folds for all input bytes at three starting CRC values. Forcing the
embedded fold on a RAM device reproduced 104 power-cut images byte for
byte. The C reader recovered each file and its attributes.

The checksum loop feeds the same byte fold through the slice iterator's
`fold` method. The earlier loop compiled to 207,660 calls to an outlined
table lookup in the 32 B Cortex-M4 attribute reopen trace. Using `fold`
reduced the trace from 192180 to 179592 virtual ticks, against 186496
for C. Rust 1.100.0 produced 179626 ticks in the same trace. The 40
standard configurations each use fewer ticks on both cores. Measured
peak RAM and static bounds match the preceding build. Linked Flash adds
6 B on M4 and stays at the previous size on M0 across that matrix.

Freestanding metadata reads fill cache units that intersect the checked
request. Aligned units can go straight to the caller's slice when the
program cache has no overlapping data. Hosted builds still use read-ahead
hints to amortize device calls. The change cuts 104 B of linked Flash on
M0 and 86 B on M4, plus 16 B of peak RAM on both cores in the ordinary trace.
The trace takes 139 and 150 more guest ticks than the previous Rust build.
The by-value mount trace uses 32 B and 24 B less peak RAM. Running the
freestanding read path on a RAM device passed 11,796,480 randomized
operations and 7,040 injected read failures. All 96 resulting images
matched the corresponding previous Rust images byte for byte. The C
reader also verified their file contents and attributes.

When the metadata cache covers more than two read units, a refill reads the
whole aligned span that fits. Previously it read one unit until the request
reached the last unit in the cache. The two-unit case still chooses directly
between one unit and the entire cache. Tests enumerate the start and end of
each request across geometries with regular and irregular read units.

A volume scan stages the name, file and attribute limits in superblock
field order. Each scan starts with the device configuration and applies
limits as it follows the metadata thread. The mounted limits, root and
pending namespace state take effect together after the scan succeeds.
A test rejects a later superblock after reading a valid reduced limit,
repairs the layout in RAM and retries a chain with older, wider limits.
Staging the limits adds 12 B and 20 B of ordinary linked Flash on M0 and
M4 relative to the previous Rust build. The by-value mount trace saves
8 B of peak RAM on M0.

Checksums and byte comparisons share one validated block span. The comparison
uses the position within that span to select bytes from the caller's slice.
Bare-metal builds return the signed difference at the first unequal byte.
The scan reuses the checked end offset. The caller receives a checksum only
after the complete span has been read. This change saves 12 B of linked Flash
on Cortex-M0 and adds 4 B on Cortex-M4 in the ordinary 512-byte-block trace.
It reduces the guest timings by 48 and 90 ticks respectively.

Block-span validation uses checked addition for the end offset. In the
64 B cache write probes, this saves 4 B of linked Flash on each target.
The 32 B cache write probes add 12 B on M0 and save 4 B on M4. In the
ordinary 64 B trace the M0 build takes 14 more virtual ticks and the M4
build takes 28 fewer.

An edit batch checks for an empty pair after applying all its splices.
Compaction skips the old global-state lookup for a fresh pair that contains
only its revision. Together these changes save 8 B of linked Flash on M0
and 12 B on M4 in the ordinary and attribute traces.

Metadata scans reuse the offset after the tag word and compare entry IDs in
their packed bit positions. All three write traces save 12 B of linked
Flash on M0 and 16 B on M4.

Reverse lookups follow splices and return the stored tag and payload offset.
Directory entries obtain their size using the current ID supplied by the
caller. This saves 12 B on M0 and 4 B on M4 in the 512-byte write traces.
With 4 KiB erase blocks it saves 16 B in each M0 write trace.

Reverse lookups return a record by value. The payload follows the revision
and its tag, so `NonZeroU32` represents the offset and lets the compiler
encode the fallible result in two words. Inline reads check one slice range.
Attribute replay puts the descriptor slice first in the batch, allowing
a paired load on Cortex-M4. Together these changes save 28 B and 12 B of
ordinary linked Flash on M0 and M4. With read/write file-open attributes
they save 20 B and 8 B. The ordinary trace uses six and three fewer virtual
ticks, while the migration trace takes 17 and four more ticks.

`stat_into` and `read_into` write into a caller's `Info`. Dot entries and
the root reset the type and size as well as the name. The `--reuse-info`
probe gives each stat call a short-lived buffer and reuses one buffer for
the directory loop. It executes the same operations and checks the same
result as the value-returning trace. C uses its usual output parameters.

| Trace | Flash M0 / M4 (B) | Guest ticks M0 / M4 | Peak guest RAM M0 / M4 (B) |
|---|---:|---:|---:|
| Ordinary | 19494 / 18748 | 10655 / 12454 | 2824 / 2720 |
| Write-only file-open attributes | 20552 / 19800 | 12128 / 14218 | 2856 / 2736 |
| Read/write file-open attributes | 21044 / 20308 | 14414 / 16896 | 2872 / 2752 |

Apply `--reuse-info` to `tools/size.py`, `tools/size.py --qemu` and
`tools/qemu_ram.py` to reproduce the readings.

On host builds with erase blocks of at least 4 KiB, a backward metadata
read fills toward earlier aligned read units when the shared cache has
room. A word crossing a read-unit boundary still uses both units.
Forward CRC and comparison scans retain a positive hint on those geometries.
The earlier reads share the existing cache prefix.

Metadata and file reads share the code that fills a cache window and
invalidates it after a failed read. Each caller selects its own window size.
Bare-metal builds keep one callable implementation. Host builds inline it
at the call site.
The directory writer retains the terminal checksum in the commit for
read-back verification and resets it between intermediate padding records.
Plain and attribute-backed files share their sync and close code through
the same private open-file state. Together these changes save 12 B on M0
and 88 B on M4 in the ordinary linked trace. With read/write file-open
attributes they save 60 B and 148 B respectively. In the ordinary QEMU
trace the shared code adds 35 and 29 virtual ticks. Peak RAM increases
by 16 B on M0 and decreases by 8 B on M4.

Path traversal writes a child pair into the cursor's existing tail. Namespace
repair shares that decoder while keeping its directory-structure tags
distinct from the pathname's root marker. The cache handoff packs the parent
count and flags as one word and keeps the remaining occupancy bits in a
zero-padded window. A CTZ walk reuses one eight-byte buffer across all links.
Together with constructing the mount before returning its result, these
changes save 118 B on M0 and 86 B on M4 in the ordinary linked trace. The
trace uses the same peak RAM on each target.

Directory lookup orders the two revision reads in the existing metadata
cursor. The same cursor visits the standby log when the preferred member
has no verified commit. A relocation carries only the replacement block
between iterations. The previous active member supplies the other half
of the new pair. An enum selects measurement, append or compaction replay.
These changes save 12 B on M0 and 24 B on M4 in the ordinary linked trace,
with 8 B less peak RAM on each target. In the four-slot file-read trace
they save 24 B and 32 B of peak RAM respectively.

The forward checksum uses the same tag encoder and bounds check as other
metadata records. Migration can pass the physical block limit when restoring
an older log. The file read-to-write transition reuses the slot flags that it
already loaded to end the read. Together these changes save 16 B on M0 and
20 B on M4 in the ordinary trace. Peak RAM falls by 8 B on M0 and rises by
8 B on M4. The guest trace adds 31 and 42 ticks, respectively. Across 96
generated images, the optimized code produced identical media bytes. The C
reader also verified the files and attributes in each image.

An open file records the absence of stored attributes in a slot flag. A
successful attribute sync uses the sign bit of the file checkpoint to
record a matching buffer, so the checkpoint still fits in one word.
Rebinding the parent invalidates both proofs. This saves another 12 B on
M0 and 4 B on M4 in the ordinary linked trace, and 22 B on M4 in each
attribute trace. QEMU peak RAM and virtual ticks are unchanged across
these three traces.

Relocation constructs a deletion record when it consumes a pending move.
A no-op carries the reserved entry ID when there is no deletion.
Reference updates accept either value as a pending record. The writer consumes
exact payload slices, and migration trims its saved name prefix to the
recorded length. File open uses the fresh-entry flag to skip attribute
reads. Block traversal calls a single-method visitor, and the counter owns
its count. Together these changes shrink the ordinary trace by 46 B on
M0 and 28 B on M4, and the read/write attribute trace by 74 B and 28 B.
QEMU peak RAM across all three write traces stays the same.

File open selects the attribute sync barrier according to write permission.
Open and sync share one validator for nonempty attribute lists. The replay
bitmap starts at offset zero, and file open uses the decoded inline payload
offset to select the source block. A fresh mount starts with an empty
allocator window and only needs to set its checkpoint after the volume
scan. The migration path also starts with an empty window when it mounts
a surviving v2 member. These changes save 12 B on M0 and 20 B on M4 in
the ordinary linked trace, 66 B and 56 B in the write-attribute trace,
and 50 B and 32 B in the read/write attribute trace. Guest peak RAM is
the same across all three traces.

Block reads bound the destination once at the next pending program window.
Both cache copies and aligned direct reads use that bounded slice. A cache
flush checks its aligned program slice before filling the padding bytes.
The next CTZ header counts the bits toggled by incrementing the logical
block index. Together these changes save 20 B on M0 and 40 B on M4 in the
ordinary linked trace, and 20 B and 44 B with read/write file-open
attributes. Peak RAM falls by 8 B on M4 across the three write traces.
Their virtual execution time rises by 14 to 22 ticks on M0 and falls by
26 to 43 ticks on M4.

When the lookahead bitmap fits in the read-cache suffix, a refill keeps
the whole window and skips occupied blocks with the normal allocation
cursor. In a 96-block volume with two free runs separated by the anchor
pair, both runs now come from the first scan. The previous code made
four further reads. Smaller suffixes still retain the available run or
bitmap prefix. Across the three write probes this saves 56 B of Flash on
each Cortex target and reduces virtual time by two to three ticks with
the same peak RAM. Replacing a cached parent with the bitmap can require
another parent read during file sync.

After 11,796,480 randomized operations, C read the expected file and
attribute bytes from all 96 sampled images. It reported the same number
of occupied blocks as before the change on each image. The raw bytes changed
on 22 images.

When the cache suffix fits the whole window, the allocator now marks live
blocks directly in that suffix. It invalidates the cached parent before a
scan and publishes the bitmap after the walk succeeds. A failed walk
discards the window so a retry scans the live blocks again.

In the standard QEMU write trace, maximum stack depth measured below
`alloc_scan` fell from 608 B to 552 B on M0 and from 528 B to 472 B on M4.
With a 512-byte cache and a 256-byte bitmap, it fell from 840 B to 552 B
and from 752 B to 472 B respectively. All 96 sampled media images matched
the implementation before direct marking byte for byte after 11,796,480
randomized operations. The C reader verified the file and attribute contents.

When the suffix holds only part of the bitmap and the cursor fits in one
byte, the remaining three bytes of the cursor hold 24 occupancy bits. In
the 32 B fragmented write trace this extends the retained window from 128
to 152 blocks and avoids one scan of live blocks. Reads fell from 8,952 to
6,851 and the new median elapsed time was 128.08 µs against 154.53 µs for
C. Both implementations used 209 blocks. The ordinary, write-attribute
and read/write attribute firmware link 56 B more at 32 B on each core.
Measured peak RAM across all 40 paired configurations and the 15 static
estimates stayed at their previous values. The 256-block fragmented write
produced byte-identical images before and after the change at all 1,108
simulated power cuts. C verified the file contents in every image.

Both owned mount interfaces validate the volume before wrapping the state
in a borrow cell. A fresh state already has an empty metadata delta.
Recovery clears the delta after a successful rescan. The metadata thread's
cycle detector stores the next step, so one increment gives both operands
of its checkpoint test. The ordinary firmware shrinks by 8 B on M0 and
12 B on M4. The attributed builds shrink by 12 B on each core, and the
by-value read trace uses 8 B less peak RAM on each core. In the M4 scoped
read trace, LLVM outlines part of the caller's checksum loop, adding 406
virtual ticks compared with the preceding build. All 96 sampled images
from randomized workloads were byte-identical before and after the change.

An open inline file can keep its original contents after a peer unlinks it.
If the cache holds a whole erase block or the maximum 1022-byte inline tag,
the handle owns all of those bytes. Rust removes the snapshot allocation and
relocation paths at compile time for these geometries. With 512-byte blocks
and caches the ordinary linked trace fell from 19816 to 19496 B on M0 and
from 19008 to 18764 B on M4. With 4096-byte blocks and 1024-byte caches
it fell from 20428 to 20112 B and from 19592 to 19348 B respectively.
These paired measurements include the directory and allocator fixes below.

With configuration assertions disabled, C v2.11.3 can write a 93-byte
inline file on 512-byte blocks. The Rust reader with a 64-byte cache kept
the original snapshot across compaction and an overwrite that promoted
the file to a data block. C verified the promoted payload. A size-only
probe assuming that all inline payloads fit in `block_size / 8` linked
272 B less Flash on M0 and 292 B less on M4 in the ordinary trace.

In a two-block image with 511 files, a directory iterator stays open across
compaction and three successive attribute updates. Its eleven-bit entry
count has a separate encoding from the file snapshot flag. Rust and C both
read back the updated attribute and all 511 names. On three- and eight-block
volumes, an optional directory split can reserve the last free block and
then fail to obtain its partner. Returning that unpublished block to the
allocator lets compaction preserve an unlinked reader's old contents.
Across the two images, 401 program and erase calls yielded 1203 simulated
power-cut states before, midway through and after each call. Rust remounted
every state and checked the surviving files. Upstream C independently read
42 of these images.

Compaction and cross-directory rename both need the last entry-record offset
in a committed metadata log. Letting the compiler share that calculation saved
36 B on M0 and 32 B on M4 in both file traces. The simultaneous guest RAM
peak fell by 8 B on both targets.

With three handle slots, `python tools/size.py z --slots 3` measures a
64-block firmware of 19,566 bytes on M0 and 18,832 bytes on M4. In the
earlier paired experiment, bounding valid slot indices with a comparison
instead of a remainder saved 532 and 74 bytes respectively. With 384-byte
erase blocks, 48-byte caches and a 24-byte lookahead, both the handle
table and the allocator use this bound.
On that geometry the ordinary M0 firmware fell from 20,186 to 20,078 bytes.
The 16-block guest trace took 13,426 virtual ticks in Rust and 18,208 in C.
Three image comparisons interleaved writes to three or five files on
251-block volumes with 384-, 512- and 768-byte erase blocks. All device
operation counts and final images matched the previous indexing code.
The C reader verified the full contents of every file.

On ARMv6-M, CTZ indexing and alignment of irregular read and program units
share a division step based on powers of two. Each whole group accounts for
one divisor and leaves the difference in the remainder. CTZ indexing keeps
the quotient so it can apply the skip-list pointer correction. Removing
software division shrinks the ordinary write trace for 384 B and 768 B
erase blocks with 16-byte read and program units and a 64-byte cache.

| Erase block | M0 Flash before (B) | M0 Flash now (B) | C Flash (B) | Rust virtual ticks | C virtual ticks |
|---|---:|---:|---:|---:|---:|
| 384 B | 19550 | 19186 | 18906 | 12236 | 17527 |
| 768 B | 19538 | 19178 | 18906 | 19143 | 27457 |

Both ARMv6-M guests used 2824 B of peak RAM. The C guests used 2920 B.
The 768-byte trace runs the ARMv6-M binary on the Cortex-M3 emulator board
to fit the simulated device in RAM.

The irregular I/O probes use a 48-byte cache and 24-byte lookahead. The
common shim checks alignment using a fixed-point multiply over the bounded
offsets and lengths. The trace uses 64 blocks for linked size and 16 for
virtual time. The same write sequence runs in each pair.

| Erase/read/program sizes (B) | M0 Flash before / now / C (B) | M0 ticks before / now / C |
|---|---:|---:|
| 384 / 12 / 12 | 19808 / 19666 / 18910 | 18037 / 13986 / 17951 |
| 768 / 24 / 12 | 19544 / 19402 / 18910 | 25537 / 20716 / 28320 |

The ordinary ARMv6-M trace uses 2776 B of peak RAM at both irregular I/O
geometries. C uses 2880 B. Sharing the alignment arithmetic saved 140 B
of Flash in the read/write attribute trace at each geometry.
On these geometries, 3,932,160 randomized operations
produced 32 byte-identical images before and after the changes. A separate
replay of 11,796,480 operations on 128 B, 384 B and 768 B erase blocks with
8-byte units produced another 96 matching images. C verified the file data
and attributes on all 128 images. Arithmetic tests cover block and unit
sizes near the limits of a 32-bit word.

The optional `--file-attrs` trace exercises ordinary file opens and a
write-only open with two attributes of the same type. Both engines sync
and close the file. The trace reads back the attribute's length and bytes
and produces checksum 38. Ordinary and attribute-backed Rust handles share
slot selection under a single mutable borrow of the filesystem. Each file
state carries its slot into reads, writes, sync and close. Writable opens
check every attribute length before recovery, entry creation or filling any
read buffers. Sync checks again because callers can replace a buffer after
opening. Appends and compactions share the code that seals and publishes a
metadata commit. Mount, commit and directory removal use the same reader
to merge a pair's global state. Parent-entry searches and predecessor-tail
searches share a cycle-checked walk of the metadata thread. Each step reads
the pair named by the cursor's tail. A verified commit supplies the next tail.
The matcher borrows the caller's block pair or name slice descriptor for the
whole search. Read errors propagate to the caller, and a search that reaches
the end of a valid thread reports an absent reference.

On a new entry, readable opens leave the caller's attribute buffers intact.
The file handle can publish them on its first sync without looking up missing
keys. After a successful sync, it can also reuse the result while the
application retains the buffers inside the handle. Returning mutable access
to those buffers invalidates the equality check. Staging an edit to the
same parent invalidates both the new-entry and equality checks, including
when the edit fails and the handle has to recover its entry ID.

Otherwise, file sync compares the final value of each configured key with its
record in the latest committed parent. A 32-byte temporary bitmap selects the changed
keys for replay. This lets a split or relocation replay the same selection
after the source directory moves. Data and changed attributes share one
metadata commit. A pathname lookup can cache its observed parent in an
empty read-cache suffix when both revisions are readable and the preferred
log has a verified append frontier. A later write can reuse this parent.
For a clean file, sync can reuse the handle's last successful attribute sync
or a cached parent known to have crossed a device barrier. Reusing the
handle proof also works when the cache is too small to hold a parent. If
neither proof is available, sync compares the values and issues the barrier.
The same checkpoint records the mounted limit used to validate buffer lengths.
Repeated syncs reuse that check while the handle still owns the descriptors
and the current limit covers the recorded limit. Mutable access invalidates
the proof, and a lower limit triggers validation again.
Explicit sync and close share the mount borrow and the dispatch to the
selected synchronization routine. The close case also releases the slot
and retains the erased frontier from a successful writer. Explicit sync
can retry a prior write error. After publication succeeds, sync updates
the attribute and data flags in one store. The standard read/write
attribute firmware links 28 B less Flash on M0 and 44 B less on M4.
In the 40-configuration matrix, 28 M0 probes shrink, five have the same
size and seven grow by 4 to 24 B. M4 has 36 smaller probes and four at the
same size. The 32 B ordinary write traces use 8 B more peak RAM on M0.
All 40 probes meet the corresponding C peak RAM and time on both cores.
Across three geometries and both entry points, 104 simulated power cuts
produced the same images and mutation counts as the preceding build.
The pinned C reader verified the data and all three attribute values.

Block initialization reports whether a destination must be retried or an
error must propagate. A retry keeps the same borrowed source and starts
at a fresh destination. The allocator returns before the copy reserves
its scratch buffer. Raw images and device mutation counts also match at
191 power cuts across inline promotion, append, and recycling an open
inline snapshot. The C reader verified the file bytes on every image.
The file callback and typed retry reduce linked Flash in 39 of 40
configurations on both cores. The ordinary 64 B probe saves 24 B on M0
and 16 B on M4. All 40 standard probes match the preceding Rust peak RAM.

Hosted builds keep `FileHandle::read` out of line so small reads and the
full-file verification can call the same cached read routine. With a
256 B cache, the complete sequential workload took 1.019× C's time before
that change and 0.878× afterward. Each run used 21 paired samples of
1,500 iterations. Read counts, read bytes and allocated blocks matched
between the Rust builds.

`--attribute-reopens` opens a CTZ file 96 times to update a 24 B attribute.
It alternates between explicit sync followed by close and direct close.
`BLOCK_CYCLES = 1` triggered four relocation walks per run at the cache
widths below. Both engines run on the MPS2 with a 96 KiB probe arena for
the bump allocator. Peak RAM counts live allocations and stack usage.
The compile-time CRC table reduced the 512 B M0 trace from 276831
to 259364 virtual ticks. The file callback adds 8 B of peak RAM on M0 at
each cache width in this pressure trace. The measured peaks stay below C.

| Cache and metric | Rust M0 | C M0 | Rust M4 | C M4 |
|---|---:|---:|---:|---:|
| 32 B, virtual ticks | 259408 | 285334 | 179592 | 186496 |
| 32 B, peak RAM (B) | 3008 | 3088 | 2848 | 2952 |
| 64 B, virtual ticks | 217798 | 267614 | 151948 | 181752 |
| 64 B, peak RAM (B) | 3080 | 3168 | 2912 | 3016 |
| 128 B, virtual ticks | 223782 | 262670 | 155455 | 182626 |
| 128 B, peak RAM (B) | 3280 | 3360 | 3104 | 3208 |
| 512 B, virtual ticks | 254753 | 273764 | 173803 | 198666 |
| 512 B, peak RAM (B) | 4280 | 4472 | 4096 | 4360 |

```sh
python tools/size.py --qemu --attribute-reopens --cache-size 512 --check-parity
python tools/qemu_ram.py --attribute-reopens --cache-size 512 --check-parity
```

In a host loop syncing a clean file with 256 unchanged descriptors for one
key, median time per call fell from 56.46 ns to 2.46 ns. Each of eight
samples measured 200,000 calls after the first successful sync.
After a failed barrier the new bytes may already be readable. A RAM device
with distinct visible and durable images checks that a retry makes them
durable even when this handle had synced an earlier value successfully.
On a 16-byte cache, 24 additional syncs of unchanged buffers previously
issued 432 reads and 24 device syncs. They now issue zero device calls.
The 64-byte cache also issued zero calls in this test. Both cache sizes
preserve peer updates and produce identical images with or without the
extra syncs. Another regression compares a full batch
with just its two changed keys. It includes a superseded value and unchanged
700-byte and 96-byte values. Both paths produce identical images with and
without a data update. The power-cut test also checks the unchanged attribute
after every interrupted file update on 512 B and 4 KiB erase blocks.
Mount also checks that the superblock contains exactly its six 32-bit words.

On a 32-block RAM device with 4 KiB erase blocks and a 64-byte cache, an
application created a file with 256 distinct two-byte attributes, wrote one
byte, synced and closed it. The open, write-plus-sync and close took 7, 50
and 0 device reads respectively. The earlier Rust implementation needed
774, 818 and 12,830. Upstream C needed 4, 26 and 0. Rust read 1,744 bytes
in total and C read 1,824. Both programmed 1,616 bytes, issued two syncs
and used zero erases during these operations. For batches of 0, 1, 8, 32,
128 and 256 attributes, the Rust images matched their pre-change versions
byte for byte, and C verified each file and every configured attribute.

On large metadata logs, attribute comparison walks the committed log
backwards once. A 256-bit set tracks keys whose latest values are still
unknown. A deletion resolves its key, and a create splice ends the search
for that entry. The unresolved key count shares a word with the change
flag. During compaction, the final attribute batch can suppress an older
record by matching its entry and key.

A file opened with an empty attribute slice selects the ordinary writer
barrier. In the 4 KiB ordinary probe, using `open_with_attributes` with an
empty slice for the explicit opens reduced linked Flash from 20,590 B to
19,636 B on Cortex-M0 and from 19,818 B to 18,926 B on Cortex-M4. The same
trace using `open` occupied 19,628 B and 18,914 B. All variants returned the
same guest checksum. The regression truncates and rewrites a file through
an empty attribute slice, then remounts and checks its data and existing
attribute.

The hosted file-open path uses the same backward scan for four or more
requested attributes. It reads the latest value into each buffer for a key,
including repeated requests with different lengths. Missing and deleted keys
leave their buffers intact. The regression covers older entries whose IDs
shifted across a removal and an insertion. The request bitmap uses 32 bytes
of stack. A randomized check compared 51,200 output buffers with single-key
lookups on 512-byte and 4 KiB erase blocks.

The read benchmark uses a RAM device with 4 KiB erase blocks. It opens the
same C-created seven-byte file, loads the configured four-byte attributes,
reads the data and closes the file. Each median uses 18 samples per
implementation, with 700 opens for 32 keys and 96 opens for 256 keys. The
immutable C build uses `LFS_READONLY`.

| Mount | Attributes per open | Previous Rust (µs) | Rust (µs) | C (µs) |
|---|---:|---:|---:|---:|
| General | 32 | 5.98 | 2.39 | 7.33 |
| Immutable | 32 | 4.34 | 2.01 | 7.17 |
| General | 256 | 235.35 | 25.01 | 257.64 |
| Immutable | 256 | 153.64 | 23.23 | 269.95 |

Over 96 opens with 256 keys, including an initial mount, Rust issued 25,777
reads covering 817,072 bytes. The general Rust mount previously issued
830,545 reads covering 26,569,648 bytes. Both C builds issued 1,663,281 reads
covering 26,783,216 bytes. All readers returned the same bytes and made zero
device writes, erases or syncs.

On a RAM device with 24 erase blocks of 4 KiB, each sync changes every
configured four-byte attribute and rewrites the first byte of the file.
The medians below use 36 samples per binary and 700 and 128 updates per
sample respectively. Both engines remounted and read the other's files and
attributes. The Rust builds produced byte-identical images. Before
batching lookups and compaction, the 256-key trace took 2067 µs in Rust.

| Attributes per sync | Previous Rust (µs) | Rust (µs) | C (µs) |
|---:|---:|---:|---:|
| 32 | 22.53 | 22.58 | 25.36 |
| 256 | 328.61 | 327.77 | 388.16 |

The 256-key run took 1,159,924 reads in Rust, down from 1,176,828 before
reading earlier units. It read 37,088,272 bytes in Rust and 37,140,000 bytes in C.
Both programmed 524,448 bytes, erased 131 blocks and issued 133 syncs.
The probes accept `--block-size` for the v2 write traces. They use 64 blocks
for linked Flash and 16 for guest time and peak RAM. Pass `--cache-size` to
set the cache width in both implementations. It must be a positive multiple
of the 16-byte program and read units and divide the erase block size.
For wider images or caches above 64 bytes, QEMU executes the Cortex-M0
build on the Cortex-M3 MPS2 board and the Cortex-M4 build on the M4 MPS2
board. Each board runs both engines.

```sh
python tools/size.py --block-size 4096 --read-file-attrs
python tools/size.py --qemu --block-size 4096 --read-file-attrs --check-parity
python tools/qemu_ram.py --block-size 4096 --read-file-attrs --check-parity
```

```sh
python tools/size.py --cache-size 128 --read-file-attrs
python tools/size.py --qemu --cache-size 128 --read-file-attrs
python tools/qemu_ram.py --cache-size 128 --read-file-attrs
python tools/ram.py --cache-size 128 --read-file-attrs
```

A namespace edit returns the next action in one word. The source deletion
builds its commit record after the destination frame unwinds. With 4 KiB
and 16 KiB erase blocks, the read/write attribute trace reaches its RAM
peak during same-directory rename. The change reduced that peak by 24 B in
the Cortex-M0 build and 16 B in the M4 build. Choosing whether to infer
the replay bounds once per suffix scan saves another 8 B of peak RAM in
the Cortex-M0 build.

Rename checks the destination kind while resolving an existing entry. A
same-directory rename determines the source's shifted ID before building the
destination commit. A cross-directory rename saves the original source ID
in the pending move. This reduces linked Flash by 12 B and peak RAM by 8 B
on M4 in the ordinary and file-open attribute traces.

The parent cache borrows the suffix once to preserve the remaining
allocation bits and then store the verified parent cursor. On Cortex-M0
the 512-byte-block traces save 4 B of Flash for ordinary writes, 8 B with
write-only file-open attributes and 4 B with read/write attributes.

A custom attribute lookup builds its key from the entry ID and eight-bit
attribute type. Pathname reads, file-open reads and comparisons during sync
use this constructor. It saves another 8 B of linked Flash in all three
Cortex-M0 traces, 12 B in the ordinary M4 trace and 8 B in each M4 attribute
trace.

Handle fixup groups directory edits by their position relative to each open
entry. Earlier insertions and deletions shift the entry ID. Edits at the
entry itself can remove an open file or preserve its older CTZ snapshot.
This reduces the M4 `relocating_commit` frame from 224 B to 208 B. Across
the three 512-byte-block write traces, linked Flash falls by 20 B on M0
and 12 B on M4, and guest peak RAM falls by 16 B on each core.

Pair lookup selects the preferred and standby revisions together. Each log
starts with a fresh match, which becomes visible at its first verified commit.
The three 512-byte write traces save 12 B of linked Flash on M0 and 20 B on
M4. The general file-read trace adds 16 B on both cores.

Attribute sync compares payload bytes only when the latest record has the
requested length. File open borrows one descriptor at a time and skips
missing keys. On 512-byte erase blocks, the write-only attribute probe saves
4 B of linked Flash on M0 and 8 B on M4. The read/write probe saves 8 B and
16 B respectively.

An edit batch accumulates the entry count locally and stores it once.
Commit finalization writes any required global-state record before sealing
the log. An append that cancels the previous contribution writes a zero
record. This saves 12 B on M0 and 8 B on M4 across the 512-byte write traces.

Pending edits put the tag at offset zero for filters that read just the
key. Path resolution computes suffix ascents from the deepest position
encountered so far. Together the changes save 24 B on M0 and 16 B on M4 in
the ordinary linked trace. The immutable read trace adds 8 B and 4 B.

The private file state places the physical offset, logical position
and cache in that order. Across 32-, 64- and 128-byte caches, the ordinary
and read/write attribute probes save 8 B on M0 and 4 B on M4.

| Erase block and metric | Rust M0 | C M0 | Rust M4 | C M4 |
|---|---:|---:|---:|---:|
| 4 KiB, linked Flash (B) | 21724 | 19402 | 21066 | 18270 |
| 4 KiB, virtual ticks | 26759 | 43204 | 20483 | 32889 |
| 4 KiB, peak RAM (B) | 2888 | 2936 | 2760 | 2808 |
| 16 KiB, linked Flash (B) | 21712 | 19402 | 21070 | 18270 |
| 16 KiB, virtual ticks | 34438 | 50928 | 29700 | 42105 |
| 16 KiB, peak RAM (B) | 2888 | 2936 | 2760 | 2808 |
| 4 KiB with 256 B cache, linked Flash (B) | 21844 | 19406 | 21164 | 18274 |
| 4 KiB with 256 B cache, virtual ticks | 27260 | 42468 | 20679 | 33551 |
| 4 KiB with 256 B cache, peak RAM (B) | 3456 | 3464 | 3344 | 3352 |

The following traces use 512-byte erase blocks.

| File-open attributes | Rust M0 | C M0 | Rust M4 | C M4 |
|---|---:|---:|---:|---:|
| Linked Flash, 64 blocks (B) | 20432 | 19138 | 19682 | 17986 |
| Guest virtual SysTick ticks, 16 blocks | 12460 | 18374 | 14286 | 21128 |
| Peak simultaneous stack and live heap, 16 blocks (B) | 2816 | 2936 | 2720 | 2816 |

`--read-file-attrs` also reopens the file for reading and writing. Two
descriptors read the same two-byte attribute into one- and three-byte
buffers. A third descriptor retains its initial byte for a missing key.
After sync and close, both implementations hash the three buffers and
reread both keys by pathname, including their stored lengths. All four
guests return checksum 4117827821.

| Read/write file-open attributes | Rust M0 | C M0 | Rust M4 | C M4 |
|---|---:|---:|---:|---:|
| Linked Flash, 64 blocks (B) | 20936 | 19402 | 20228 | 18270 |
| Guest virtual SysTick ticks, 16 blocks | 14784 | 21516 | 16906 | 24492 |
| Peak simultaneous stack and live heap, 16 blocks (B) | 2840 | 2936 | 2736 | 2808 |
| Static stack plus peak heap estimate, 64 blocks (B) | — | — | 3448 | 3512 |

Keeping the same erase block size and changing the cache width exposes
the following limits in the read/write attribute trace.

| Cache and metric | Rust M0 | C M0 | Rust M4 | C M4 |
|---|---:|---:|---:|---:|
| 32 B, guest peak RAM (B) | 2740 | 2936 | 2640 | 2792 |
| 32 B, static estimate (B) | — | — | 3416 | 3416 |
| 128 B, linked Flash (B) | 20932 | 19406 | 20144 | 18274 |
| 128 B, virtual ticks | 23271 | 33559 | 16964 | 24828 |
| 128 B, guest peak RAM (B) | 3080 | 3080 | 2960 | 2968 |
| 128 B, static estimate (B) | — | — | 3704 | 3704 |
| 256 B, linked Flash (B) | 21064 | 19406 | 20326 | 18274 |
| 256 B, virtual ticks | 23734 | 33203 | 17197 | 25213 |
| 256 B, guest peak RAM (B) | 3440 | 3464 | 3344 | 3352 |
| 256 B, static estimate (B) | — | — | 4064 | 4088 |
| 512 B, linked Flash (B) | 20880 | 19406 | 20212 | 18274 |
| 512 B, virtual ticks | 24838 | 34961 | 17855 | 27063 |
| 512 B, guest peak RAM (B) | 4048 | 4232 | 3944 | 4120 |
| 512 B, static estimate (B) | — | — | 4608 | 4856 |

With caches up to 32 B, synchronization enters a separate function to
publish the file. Its metadata cursor and attribute batch have their own
stack frame after recovery completes. The static estimator follows the
drain action at known read and seek sites and preserves the full frame
bound for inlined callbacks. At 32 B on M4, the resulting static
estimate is 3400 B against 3424 B for write-only attributes and 3416 B
for both engines with read/write attributes. Linked Flash falls by 92 B
and 88 B in these two M4 traces. The ordinary 32 B trace links 32 B and
30 B more on M0 and M4. Measured peak RAM matches the preceding build
across all 40 standard configurations.

Reading the aligned span removed 671 and 410 virtual ticks at 128 B on
M0 and M4 respectively, and removed 627 and 388 ticks at 256 B before
the program window was shortened.

The shorter program window originally saved 192 B and 160 B of guest peak
RAM at 256 B and 440 B and 416 B at 512 B compared with a program window
the width of the device cache. All three 256 B write traces continue to
measure below C on both targets.

File open resolves the pathname and completes any creation before
constructing a file cache of 512 B or more when the buffer has no
destructor. The verified parent and entry ID pass to the initialization
step, which reads the data and requested attributes before publishing the
handle slot. A truncated file starts empty and still reads its stored
attributes. Staging file open saved another 112 B on M0 and 152 B on M4
in the 512 B read/write attribute trace. That change added 156 B and
188 B to linked Flash in its first measurement.

For destructor-free cache buffers wider than 64 B, the by-value
`Filesystem::mount` inlines a single construction and validation step.
The caller can reuse stack space during validation. With a 512 B cache,
the read/write attribute trace drops from 4352 B to 4048 B
on M0 and from 4208 B to 3944 B on M4. The peaks now occur during
attribute loading on M0 and rename on M4. Linked Flash drops by 56 B and
38 B respectively. All three
by-value write traces on 512 B erase blocks use at most C's peak guest
RAM at cache widths of 32, 64, 128, 256 and 512 B. The migration trace
uses less Flash, peak RAM and guest time than C on both targets.

The `--scoped-mount` write traces use `Filesystem::with_mount` for both
mounts. The first callback verifies the initial mount. The second callback
runs the same operations and returns the same checksum as the by-value
trace. The C probe uses the same source and configuration in both runs.
With a 512 B cache, both Rust mounts reach the following simultaneous peaks.

| Trace | Rust M0 (B) | C M0 (B) | Rust M4 (B) | C M4 (B) |
|---|---:|---:|---:|---:|
| Ordinary | 3976 | 4216 | 3896 | 4120 |
| Write-only file-open attributes | 4024 | 4232 | 3952 | 4128 |
| Read/write file-open attributes | 4048 | 4232 | 3944 | 4120 |

With 32, 64, 128, 256 and 512 B caches, all three scoped write traces
use at most C's peak guest RAM and finish in fewer virtual ticks on both
targets. CI checks guest time and peak RAM for the 512 B read/write
attribute trace with both mount interfaces.

```sh
python tools/size.py --qemu --cache-size 512 --read-file-attrs --check-parity
python tools/qemu_ram.py --cache-size 512 --read-file-attrs --check-parity
python tools/size.py --scoped-mount --cache-size 512 --read-file-attrs
python tools/size.py --qemu --scoped-mount --cache-size 512 --read-file-attrs --check-parity
python tools/qemu_ram.py --scoped-mount --cache-size 512 --read-file-attrs --check-parity
```

A mount prototype borrows a 64 B read window for verification before
constructing the device-width cache and handle table. The 512 B
read/write attribute trace reached 4152 B on M0 and 4008 B on M4, against
4232 B and 4120 B in C. The shared read-window implementation linked
22388 B and 21550 B of Flash, and the M4 trace took 20223 ticks.
The peak moved from mount verification to later file operations. This
measures the code cost of sharing the reader through a borrowed slice.

The 256 B and 512 B host runs each verified 13 workloads in both image
directions. Every workload matched C's allocated block count. At 512 B
the durable file attribute workload programmed 69,328 bytes in Rust
and 93,216 bytes in C. The shorter window used 375 program calls in
Rust, while C used 319. Staging file open preserves the contents and
device I/O counters of all 26 wide-cache workloads.

The append and replacement logs share one program cache. Only replaying
payloads from disk needs the separate 12-byte buffer. In the read/write
attribute trace the M4 static estimate falls by 40 B at a 32-byte cache
and 136 B at a 128-byte cache compared with the previous Rust build.
In the ordinary 64-byte-cache trace, the guest peak increases by 8 B on
each target and stays below C. Sharing the buffer originally added 84 B of linked
Flash on M0 and 110–120 B on M4 across the three 64-byte-cache write traces.

In an earlier comparison, reducing the disk replay buffer from 16 to 12
bytes saved 4 B of linked Flash on each core and changed timings by at most
one virtual tick in the three 512-byte-block write traces. In a RAM test with 4 KiB blocks,
256 updates of a 192-byte attribute retained a separate 1,022-byte
attribute and a 255-byte filename. Both buffer sizes used two blocks,
read 1,134,256 bytes, programmed 85,568 bytes and erased 21 blocks.

The handle slot places its CTZ head and length beside its flags. Each
slot occupies 32 B on ARMv6-M and ARMv7E-M. With 64 B caches, this layout
saves 12 B of linked Flash on M0 and 4 B on M4 in the ordinary write trace.
The read/write attribute trace saves 16 B on M0. Both traces have the same
executed time and peak RAM as the preceding layout. Across 34 configurations
the M0 build saves up to 20 B and some M4 builds grow by 4 to 8 B. Peak
RAM is identical and virtual timings differ by at most one tick. With
this slot layout, additionally placing the cache before the per-file
cursor increased the 512 B read/write attribute probe by 152 B of Flash
on M0 and 24 B on M4.

The allocator and public block visitor share a traversal. The allocator
already holds an exclusive borrow. The public traversal borrows the mount
for each read and releases it before invoking caller code, so a visitor
can close a dirty file and release its slot. Callers needing a stable
inventory must keep the filesystem and open handles stable during the walk.
Like C's `lfs_fs_traverse`, the public walk reports parent directory references
as well as metadata-thread links. In the C image interrupted during directory
relocation, both implementations report ten references, including the replacement
block 122. The space estimate counts six references on that image.

Resident totals from the ARM object sizes (`tools/ram.py`, four slots):

| Open files | Open directories | Rust | C |
|---:|---:|---:|---:|
| 0 | 0 | 288 B | 288 B |
| 1 | 0 | 388 B | 436 B |
| 4 | 0 | 688 B | 880 B |
| 2 | 2 | 504 B | 688 B |
| 0 | 4 | 320 B | 496 B |

A writer that allocated its current CTZ block knows the remaining suffix is
erased. It can append at a program-unit boundary while preserving every
byte covered by the previous commit. A successful close can transfer that
knowledge to the next open in the same slot when its CTZ head and length
match. Reads and truncations release the handle's claim. Reallocating the
head block revokes its closed claim. A window refill on a full volume
preserves the current owner's ability to append at that frontier. Mount
starts with empty slots. Programs that reach the end of an erase block drain
the cache even when the first program started between cache boundaries.

Shrinking a dirty CTZ file may flush a suffix into a new block before
selecting the shorter chain. The shortened file discards the erased-tail
claim from that flush. A regression shrinks a 392-byte file to 93 bytes,
writes again at offset 230 and checks the prefix, zero-filled gap and new
contents after remount. It also exercises a close and reopen before the
write. A second test cuts power at each of 44 programs and erases across
the truncate, sync and sparse write and checks against the last successful
sync. In a separate model comparison, 11,796,480 operations mixed reads,
writes, seeks, length changes, attribute edits and syncs on 128-, 384-
and 512-byte blocks. Half started from C images with a larger cache.
The C reader verified the file and attribute bytes on 96 sampled images.

An open inline file larger than its handle cache retains a physical source
extent. Readers keep their view after another handle replaces or removes the
file. Compaction uses a single spare block for any open extents in the same
metadata member. It advances the start of the copy to a program boundary when
that removes a full cache window. The copy stays inside the original
cache-aligned span and drains its last window before rebinding the handles.
In the regression with an 8 KiB block and a 32-byte cache, preserving a
57-byte payload takes two programs and 64 bytes of programming, down from
three programs and 96 bytes. The two-block regression exercises full-volume
failure, and the three-block case keeps two old files readable across compactions.
The power-cut test interrupts each program and erase, reads the old handle,
then remounts and checks the committed file and attributes.

On a 64-block RAM device with 4 KiB erase blocks, 24 files were open in
one directory when a metadata program failed. The next edit, in a different
directory, took 342 reads totaling 8,208 bytes. Looking up the parent for
each pending handle took 2,849 reads totaling 74,080 bytes. After a failed
sync the same edit took 346 reads, down from 2,876. Each edit programmed
32 bytes with one sync and zero erases. The final images matched byte for
byte for both faults with 1, 4, 12 and 24 handles on 512-byte and 4 KiB
blocks. Upstream C read all 24 files and the surviving attribute in each
of the 16 images.

A separate removal test exercised the pending binding with 1, 4, 12 and 24
open files and injected program and sync failures. Its 20 images covered
512-byte, 4 KiB, 2 MiB and 4 MiB blocks. All matched the prior encoding byte
for byte, with identical device operation counts. Upstream C read all 470
surviving files and all 20 attributes.

While checking whether later `..` components cancel a name, the resolver
tracks the climb from the deepest component seen during the scan.
A parent increments that distance and a new entry reduces it toward zero.
The maximum distance bounds the largest climb in the suffix. Once the scan
has examined the whole suffix, that bound applies to every remaining
lookup. On an ordinary path the bound is zero. With alternating names and
parent components it is one. A canceled name resumes the scan just after
its matching `..`. The counters need no path buffer. A differential run
checked 262,144 six-component paths containing separators, missing names,
raw bytes and dot components. Interleaved writes produced identical images.

`tools/compare_paths.py --samples 11 --iterations 4096` timed `stat` calls on
the same mounted RAM image. The table gives median microseconds per call.
Both readers returned the expected file sizes and preserved the image.

| Path to the file | Rust (µs) | C (µs) |
|---|---:|---:|
| Three directories | 1.54 | 1.85 |
| 64 directories | 17.38 | 33.99 |
| 64 directories, one `skip/..` before the file | 17.55 | 35.07 |
| `missing/..` before each of 64 directories | 18.64 | 67.57 |
| `.` before each of 64 directories | 17.33 | 47.91 |
| 64 directories, then 512 `.` components before the file | 18.48 | 266.06 |

Internal block inventories reuse the backward directory cursor while enumerating
entries in descending order on large metadata blocks. The table counts device
reads to mount and run `used_blocks` on a 32-block volume with 16 KiB blocks.
All three readers found six occupied blocks on each image. The public Rust
visitor scans groups of 16 entries in ascending order. On the ordered image
it took 5,654 reads, down from 7,490 before reading earlier units. C took 82,306 reads and reported
the same ten references in the same order. The public walk also matched C
reference for reference on all 20 images below.

| Directory history | Previous Rust | Rust | C |
|---|---:|---:|---:|
| 192 files created in name order, one attribute per file | 82,452 | 1,268 | 82,306 |
| Same files created in permuted order | 82,452 | 17,688 | 82,306 |
| Ordered creation followed by removals, insertions and attribute changes | 49,194 | 25,943 | 48,710 |

Before reading earlier units, the ordered and permuted inventories used
1,596 and 18,036 read calls. The ordered inventory now reads 38,272 bytes,
up from 36,592. The permuted inventory reads 476,544 bytes, up from 403,968.

Across 20 starting images with block sizes from 512 B to 16 KiB, counting
blocks, garbage collection and a write followed by rename and readback produced
60 byte-identical comparisons with the previous Rust implementation. C verified
the written file on all 20 images. On a separate 4 KiB volume, retries after
3,781 individual read failures during inventory, garbage collection or writing
preserved the files and attribute after remount, including with direct bitmap
marking. In the 16 KiB geometry the
standard linked Rust trace grew from 19,780 to 19,924 B on M0 and from 18,972
to 19,104 B on M4. After packing pending file bindings the same 16 KiB trace used 19,818 B
on M0 and 19,032 B on M4. With per-open file barriers it uses 19,862 B
and 19,160 B respectively, with a 3,440 B estimated M4 stack. The compact
512-byte geometry compiles without the descending scan.

File synchronization records physical copy progress separately from the
caller's position while preserving an overwritten file's suffix. The fault
test interrupts each device read and program in this operation, retries
through explicit sync or a subsequent write, then checks every byte after
remount. The retry cursor adds four bytes to the ARM file handle.

CTZ seeks start from the largest link supported by the current block and
halve its distance until it fits the remaining span. The block initializer writes
the pointer table, copies a partial block, or overlays dirty cache bytes during
relocation. It derives the new link count from trailing ones in the previous
index. An unreadable source pointer aborts the extension. A failed destination
program restarts the table on a fresh block, including already-written words. The virtual
device test synthesizes pointer words for over eight million blocks, checks
the first and last payload bytes around each power-of-two boundary and
bounds the number of device reads. No large RAM image is needed.

On Cortex-M0 the offset calculation folds groups of a power-of-two erase
block into a quotient and a residual. A residual in the last eight bytes of
the block already selects the correct CTZ index. Its pointer adjustment can
use that residual directly. Both index correction and skip-link lookup
measure each set bit as four pointer bytes. When the correction selects the
preceding index, it reuses the pointer count from the boundary check.
The original grouping and skip-link changes saved 32 B in the
standard Cortex-M0 firmware and 8 B on Cortex-M4.

A file read updates its cached block and offset together after a CTZ lookup
succeeds. A fault-injection test retries the same read after a failed pointer
fetch and checks the returned bytes. The reader reuses its slot index during
the call. Cortex-M4 keeps the block number local across payload transfers,
and Cortex-M0 reloads it from the slot. The M4 write traces link 20 B less
Flash. Its general-mount file-read trace links 12 B more and takes 53 more
virtual ticks. Truncation to an inline file reads the
retained prefix directly into the handle cache. Truncating a dirty file to zero
discards its pending writes. The power-loss test reopens the image after each
interrupted block operation and checks the committed contents.

Sparse writes and `set_len` now share the zero-fill loop. A buffered append
continues in its existing block when extended; the regression compares its
erase and program counts with explicitly writing the same zeros, then checks
the cursor and the remounted data. Together with the CTZ and handle changes,
the M0/M4 probes shrank by 364/108 B from 20202/18640 B.

Reverse lookup carries the wildcard type bits and entry scope in one
in-memory key. A create or delete adjusts the sought ID for entry-scoped
keys as the walk moves toward older records. A RAM test exercises both
scopes across a splice and a pending move.

When a metadata log can hold 255 minimum-size file entries, a complete scan
of its remaining records establishes two bounds. The first marks the start
of the ordered suffix on disk. The second sums the absolute sizes of later
entry insertions and deletions, including pending changes. As replay passes
each splice, it deducts that shift. A record outside the selected range
even after this maximum shift can be skipped. Entry IDs have ten bits, so
the range check accounts for wraparound. Each move starts fresh bounds for
its source and discards them before resuming the destination. Both bounds
compile away on smaller metadata blocks.

On a RAM device with sixteen 16 KiB erase blocks, mounting and inserting
the 255th empty file into a sorted directory took 8,321 reads covering
249,616 bytes. Before reading earlier units, the trace used 9,087 reads
covering 249,568 bytes. In the earlier split experiment, two replay bounds
reduced full suffix scans from 327,611 reads to 73,099. C v2.11.3 took
715,463 reads covering 11,478,992 bytes. Each
implementation programmed 3,136 bytes, erased twice and synced twice.
The C reader listed all 255 names on the Rust image. With 8 KiB blocks
the two bounds reduced reads from 235,503 to 50,323. On 96 shuffled files
with attributes and 4 KiB blocks, reads fell from 122,594 to 116,226.
The before and after images matched across ten split workloads on six
block sizes.

A second trace created 192 three-byte files, set a two-byte attribute on
each and moved one file into another directory. Mount and rename of the
middle file on a 16 KiB geometry took 1,976 reads (60,752 B). Before reading
earlier units, it took 2,304 reads (59,040 B). The earlier unspecialized scan
took 25,277 reads (794,176 B). Starting from the same image, C took 119,501
reads (1,930,272 B). Both engines programmed 112 B in two calls, issued
two syncs and made zero erases. With interleaved insertions, deletions and
attribute updates before the move, the sorted-input Rust trace fell from
23,505 to 2,971 reads. The pre-change and current Rust images matched in
all 100 comparisons across five block sizes, two insertion orders, two
histories and five move positions. C also read the moved data and
attribute on every 16 KiB result.

In the paired directory-split experiment, the 16 KiB link-only probes used
19,804 B on Cortex-M0 and 19,042 B on
Cortex-M4. The two replay bounds account for 236 B and 228 B respectively
in paired builds. C uses 18,906 B and 17,756 B. The standard 512-byte
probe compiles out both bounds.

The metadata reader shares the structure-tag decoder between directory and file
operations. Append and compaction share the pending global-state calculation.
Cycle detection checkpoints after 1, 3, 7, … links, so its cursor needs just
one counter and a metadata pair. Unit tests walk an acyclic chain and cycles
of different lengths, including pairs that appear in reverse block order.
The cached metadata scan compares bounded slices in place. Together with
previous cache and CTZ changes, the linked probes fell from 20682/19008 B to
20402/18772 B before the namespace refactor. Removing the temporary slots,
using the lookahead cursor for the mount-time seed, and storing validated
limits in narrower fields saved another 76 B of resident RAM. The M4 trace
estimate fell from 3488 B to 3424 B. The host timing uses release Rust and the pinned C oracle, both built with
optimization level 3 and LTO. The preceding revision was also measured with the
previous C build flags (`-O2` without LTO). The mixed medians were 578.5 µs
for Rust and 624.4 µs for C. The seven I/O ratios ranged from 0.076 to 0.874.

File extension now checks the mounted volume's limit before touching the file.
A fixture tests a volume formatted with a 64-byte file limit under a driver
that permits larger files: extending to 65 bytes must preserve the cursor,
length, contents and media. Device ranges and cache hints are bounded before
alignment, including on targets with 32-bit `usize`.

Earlier size reductions, each measured on both targets: `Tracked` split
out of `Slot` (smaller temporaries); in-place `stat`, `Dir::read`, `File`
construction; one borrow per API call (recovery runs inside it); deferred
orphan drop; `File` generic
over its attribute storage; `scan` consumes cached windows in place; field reads instead of whole-slot
copies; one `erred` for all of `flushed_write`; `pair_null` as one
compare; lookahead indices masked instead of bounds-checked.

Ideas tried and rejected (worse or mixed): forcing API wrappers out of
line; an out-of-line `core()` (its `Result<RefMut>` is returned through
memory); 12-byte `Attr` (an empty payload then costs two stores, so the
saving is a few bytes); `filter_rest` inlined (-16/-24 B, +48 B stack);
an aligned superblock buffer.

Size tooling: `tools/size.py`, `tools/pairs.py` (per-function vs C),
`tools/pdiff.py` (diff two `pairs.py` outputs), `tools/disasm.py`
(disassemble functions matching a regex over the raw symbol names),
`tools/lines.py` (bytes per source line), `tools/ram.py`, `tools/frames.py`,
`tools/sweep.py` (one inline attribute at a time), `tools/spill.py`
(instruction mix and stack traffic per function), `tools/paths.py` (worst
stack below each API call), `tools/benchsum.py` (min/median and I/O counts
of a bench report). `tools/dump.py` prints an image's metadata logs.

Restoring sources with `Copy-Item` keeps their old modification times, so
cargo may not rebuild; touch the files afterwards.

Measurement commands (from the repository root):

    python tools/compare.py --samples 21 --iterations 150
    python tools/compare_io.py --skip-build --samples 7 --iterations 18
    python tools/compare_paths.py --skip-build --samples 9 --iterations 512
    python tools/size.py z
    python tools/size.py --qemu
    python tools/qemu_ram.py
    python tools/ram.py
    python tools/ram.py --file-attrs
    python tools/size.py z --file-attrs
    python tools/size.py --qemu --file-attrs
    python tools/qemu_ram.py --file-attrs
    python tools/ram.py --read-file-attrs
    python tools/size.py z --read-file-attrs
    python tools/size.py --qemu --read-file-attrs
    python tools/qemu_ram.py --read-file-attrs
