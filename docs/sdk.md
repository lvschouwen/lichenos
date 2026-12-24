# Lichen v3 app SDK (#627)

Rust-first, `no_std`. Everything lives in `sdk/`, its own Cargo workspace with its own gate (`sdk/check.sh`, run by `check.sh`). The contract it builds on is `abi/` and `docs/abi.md`; the SDK only reads it.

| crate | what |
|-------|------|
| `lichen-sdk` | runtime (`entry!`, panic, exit), heap, typed handles, events, time, service clients (fs, gfx, input, system), console and log, the manifest macro, the linker script |
| `lichen-pack` | host tool: `lichen-pack app` makes the badge's ELF and the signed package (docs/update-trust.md) from what `cargo build` left, with the table that lets the app run at any free place; it refuses what the badge's loader would refuse |
| `examples/` | the template: three apps (hello, graphical, filesystem) in a workspace of their own, built exactly as an app outside the repo |

## Writing an app

From a fresh directory, outside any repository (#627):

```sh
sdk/new-app.sh ~/work/myapp myapp          # [--sdk <path to sdk/lichen-sdk>] when the SDK lives elsewhere
cd ~/work/myapp && cargo build --release   # target and linker script come from .cargo/config.toml and the SDK
```

The script writes `Cargo.toml` (its own workspace, `lichen-sdk` by path), `rust-toolchain.toml` (the repo's pin), `.cargo/config.toml` and a `src/main.rs` with the manifest below; the image is `target/riscv32imac-unknown-none-elf/release/myapp`. Check it with `lichen-pack` (see "Building and loading addresses"). `sdk/check.sh` runs exactly this into a temp directory, builds it, packs it and loads it with the kernel's ELF loader, so these instructions cannot rot. By hand: copy `sdk/examples`, point the `lichen-sdk` path at the SDK, keep `.cargo/config.toml` and `rust-toolchain.toml`.

```rust
#![no_std]
#![no_main]
use lichen_sdk::manifest::Spec;
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, println};

const SPEC: Spec = Spec { name: "hello", version: "0.1.0", caps: 0, services: 0,
                          heap_max: 16 * 1024, shm_max: 0, handles: 4, cpu_permille: 50 };
manifest!(SPEC);

fn main(_: Args) { println!("hello"); }
entry!(main);
```

`main` may return `()`, an exit code, or `Result<_, lichen_sdk::Error>` (the error is printed and its code is the exit code). A panic prints its message to the console and ends the app with -99.

## Layers

- `os::Os`: the seam to the kernel, four required methods (integer syscalls, WRITE, copy-out structs, IPC), the rest provided. `Sys` is the real `ecall`; `mock::MockOs` is a scripted kernel (handle table with kinds and rights, notifications, timers, shared memory, SBRK, clock, SVC_CONNECT rules, service servers as closures) for host tests. An app enables the `mock` feature in its dev-dependencies to test its own logic on the host.
- `handle`: `Notify`, `Timer`, `Shm` (+ `Mapping`; `map` takes `&mut self`, one view at a time; `from_handle` is `unsafe` because the length is trusted), `Endpoint`, all owned and closed on drop. `Endpoint::send_handle` gives up ownership only when the kernel accepted the move; on failure the handle comes back with the error. Rights are checked locally first where the ABI names them (`rights::derive`, `calls::shm_map_needs`), so a refusal is an error and not a round trip.
- `events::Hub`: one notification and its 24 bits. A service connection or a timer takes a bit from the hub, so no two share one (EBUSY otherwise). Service events are signal then pull: after a signal, drain until none is left (`Input::drain`). A held key comes again as `KeyAction::Repeat`: take `k.acts(&[])` for presses alone, `k.acts(&usage::ARROWS)` where a held arrow may move on.
- **What was typed** is `Key::text`, one Unicode character or 0, and not only ASCII: the keyboard makes `é`, `ł` and `€`
  too (#881). Keep a text as UTF-8, remove one character at a time and not one byte, and count bytes where a limit is
  in bytes. A field that takes less (a passphrase, a number) says so itself.
- Waiting on several sources (#766) is `Hub::wait(timeout_us)` over those bits; there is no second wait primitive and no per-source task. Bits are sticky until taken, so a signal that arrives between an app's check and its wait is not lost; any number of signals of one source is one bit, so nothing in the notification can overflow (a service's own queue is bounded and says what it dropped: input releases the keys still down after an overflow). The timeout is the deadline; a timer is a source like any other. A service that ends signals the bit of every connection to it, so a waiting app wakes: its next pull answers EPIPE, the call after that connects again on the same bit, and state the old connection held (input focus) is asked for again. Killing an app closes all its handles; there is no separate shutdown event.
- `client::Client`: connect (manifest must name the service), protocol version negotiation from ABI_QUERY(SERVICE_VERSION), one `call` per request with transaction and op checks. **Lost connections are found again, and every call is bounded (#630, #824):** no service call waits forever. `Client::connect` sets the service's deadline (`client::default_timeout_us`: input 1 s, system and gfx 2 s, proc 5 s, fs 10 s, anything else 5 s) and every typed layer's `call` uses it; a deadline that passes is `Error::TIMEDOUT`. `Client::call_timeout(req, buf, us)`, `call_plain_timeout` and `set_timeout_us` choose another bound (`calls::TIMEOUT_FOREVER` is none); `proc::Proc::wait` is the one default-unbounded call (a child's run time is the child's; `wait_timeout` bounds it). A call that ends with EPIPE (the service ended), ETIMEDOUT, EBADF or EREVOKED drops the connection (the handle is closed, the service sees the client go) so the next call connects again, bounded like any call (ENOENT while the service is down or restarting). The kernel withdraws a timed-out call and drops the server's late reply, and the transaction check refuses one that got through anyway, so a late answer is never read as the next call's. The failed call is not retried by the library: a WRITE or RENAME that may have happened (a timed-out request may still have been carried out) must not happen twice. The new connection starts empty: ids of the old one (open files) answer EBADF. `fs::Fs`, `gfx::Gfx`, `input::Input`, `proc::Proc`, `system::System` are typed layers over it. `proc::Proc` (spawn, state, wait, kill, stop) is what a launcher such as Home needs from the process manager; its `Status` folds `Running`, `Exited(code)` and `Killed(reason)`. `input::usage` names the key codes (USB HID usage ids, and the badge's own keys at 0xF000 and up; a test pins the badge keys to the kernel's keymap).
- **The 10 s rule (#708):** an SD app that uses 10 s of its own CPU without waiting is ended (`Budget`). A wait is blocking in a service call, a WRITE or SLEEP, or an `Hub::wait` with a timeout that returns an event; `yield_now` and a zero-timeout wait are not. A long computation (a search, a simulation) calls `sleep_us(1)` or a service every second or so, or it loses its state.
- `time`: `Clock` over TIME_MONO and SLEEP (long sleeps are several calls), `Instant`.
- `log`: `print!`/`println!` over WRITE (chunked at 256 bytes, no service needed) and `Logger` over the system service (`log!(logger, Level::Info, ...)`).
- `heap`: `linked_list_allocator` (Apache-2.0 OR MIT, no default features, so no lock crate) on SBRK, grown 4 KB at a time, registered as the global allocator on the target. A refused SBRK is a null allocation, never a crash. Up to 1 MiB (`heap_max`) it lives in the data place beside the stack and the static data; `lichen-pack` refuses an app that asks for more there than is left and names the numbers (#978). Above 1 MiB it gets a block of its own, all of it the app's. The `heap` feature is on by default; an app that never allocates turns it off.
- **The stack** is 16 KiB, or what the app asks for: `entry!(main, stack = 24 * 1024);` (a multiple of 16). It is the lowest block of the app's data place (64 KiB), below the static data and the heap (#978), so an app that needs more than it has ends with a fault and does not damage its own data; the kernel's line for it says "probably stack overflow". `python3 tools/image_stack.py app <elf>` computes the deepest stack of a built app, compares it with the size the app was built with and says how much is left for a heap in the same place: the place less stack, static data and the last 4 KiB, which the kernel keeps. With `--strict` it also fails when it cannot compute the need, instead of warning: use that in an app's build script, so that an app with too small a stack is not packed. An app that needs more heap than that asks for a smaller stack, or for more than 1 MiB (`heap_max`): that heap gets a block of its own. Keep large buffers in the heap or in a `static`, not in a local variable. `sdk/examples/src/bin/memtool.rs` is the bench tool: it fills its heap, then its stack. An app built with an SDK from before this keeps its stack at the top of the place and still runs; build it again for the fault.

## Building and loading addresses

The SDK's `build.rs` writes `lichen-app.ld` (the layout of `apps/app.ld.in`, with the ABI word from `lichen-abi`) to its OUT_DIR and adds that directory to the link search path; the app's `.cargo/config.toml` passes `-Tlichen-app.ld`. An app is linked at fixed addresses, so the environment can move it: `LICHEN_APP_TEXT`, `LICHEN_APP_DATA`, `LICHEN_APP_LEN` (the length of each region, also written into the image header as the place len: 64 KiB for one PSRAM place, up to 512 KiB for a group, #749). The default is PSRAM link place 8 (text 0x48400000, data 0x48700000, 64 KiB), the first place an SD app may run at: places 0-7 are the core apps' and the services' (kcore `procman::SYSTEM_PLACES`, #634) and the kernel refuses an SD app there. Which place it is does not matter to an author: the kernel puts the app at any free one (next paragraph). The gate checks the default build with the kernel's ELF loader, builds `hello` at another place through the environment and checks `lichen-pack` reports it. A test keeps the script's layout identical to `apps/app.ld.in`.

**Any free place (#756).** Two card apps may run at once (#880: one parked behind the other), and they need two places. The template's
`.cargo/config.toml` has the linker leave its relocations in the ELF (`-C link-arg=--emit-relocs`), and `lichen-pack app` makes of them a
table of the words that hold an address (section `.lichen.move`, `docs/abi.md`; 2.5 KB for an app of 256 KiB, 40 bytes for `hello`). The
kernel starts the app where it is linked when that place is free, and else moves it to the first free one of its size, so two apps
from two authors run beside each other without knowing of each other. What a move cannot do is refused by lichen-pack by its name: code or
data that needs a GOT, or that reaches an address outside the app by its distance.

An app without the table still runs, at its one place: one packed before this, one built without the flag, or one stripped before
lichen-pack saw it. When another app has that place, its Spawn answers EADDRINUSE and Home names the app in the way. Packing it again with this
SDK is all it takes. A Lichen from before this runs an app with a table where it is linked.

When a moved app faults, its program counter is that of its place: the console says `sd: <app>: linked for place 8, runs at 11`, so take
(11 - 8) * 0x20000 off before you look it up in the ELF.

**An app over 64 KiB (#749).** The default place is 64 KiB for text and for data. A bigger app sets `LICHEN_APP_LEN` for its build
(a power of two, `0x20000`, `0x40000` or `0x80000`, at least the larger of its text and its data; MeshCore, about 140 KB, builds
with `0x40000`). The length goes into the image header as the place len and the kernel takes a group of that many 64 KiB places;
the default addresses are place 8's, where a group of every size fits, so nothing else changes in the build or in the package.
The package install does not look at the size: the launch does (`LoadError::PlaceLen` if the header's place len is not the slot's,
and the group must be free). This path has run in the host loader tests; the first run on a badge is MeshCore's.

After the build, `lichen-pack app <the ELF cargo built> --elf <name>.elf` writes the ELF for the badge (see "Packaging an app" for the
signed package). The steps from before it keep working, without the table: `llvm-objcopy -O binary app app.bin` gives the flat image and `lichen-pack app app.bin -o app.manifest` checks it: the manifest decodes with the kernel's decoder, its ABI equals the header's, the header's image end is the text start plus the file length, and the header's place len is a power of two the image fits in. The badge's own loader has the last word (`kcore::elf`), here as in `lichen-pack app`.

## Installing on the badge (#634, #640)

An app is installed as `/apps/<name>/app.elf` on the card, `<name>` being its manifest's name, and linked for an SD place (the default). `lichen-pack app <built elf> --elf <name>.elf` makes it.

On a development image (`sys-dev-prod`) the file goes over the USB console as an upload to that path (the bench tool's upload option, or the console's `fs put`, `fs data`, `fs commit` lines). It is checked as a launch would check it before it replaces an installed one, and the app then appears on Home. `fs rm` of `app.elf` and then of its directory uninstalls it; `/data/<name>` stays. The app sees its private directory as `/sd/data` and nothing else of the card (`sdk/examples/src/bin/counter.rs`).

## The manifest

`manifest!` encodes the blob at compile time (a bad spec is a compile error) into the ELF section `.lichen.manifest`, which the linker script keeps out of the loaded image. A host test pins the encoder to `abi::manifest::Manifest::encode` and `decode`.

## Soft float versus imafc

Apps build for `riscv32imac-unknown-none-elf` (soft float, ilp32), like the kernel. `riscv32imafc-unknown-none-elf` is a rustup target for the pinned toolchain (`rustup target list` shows it, so `rustup target add` suffices; not verified by a build here). In this tree the kernel has no floating-point save or restore: a grep of the tree finds no FP register or mstatus.FS handling, and the attacker test app notes mstatus.FS is off. So an imafc app would take an illegal-instruction trap on its first FP instruction. Moving to imafc needs, before the SDK freeze: FP context save and restore with mstatus.FS handling in the kernel, an ilp32f ABI for the SDK and every app (ilp32 and ilp32f objects do not link together), and a check of the target's tier and library support. The SDK itself uses no floating point.

## What only has compile coverage

`os::Sys::ipc` (the descriptor crossing, riscv32 only) and the `ecall` glue are not run on the host; the descriptor building (`os::build_desc`) and everything above the `Os` seam are. The runtime's `_start`, the panic handler and the heap's real SBRK need the badge or QEMU, which is a later step.

## Gaps in the ABI contract found while writing this

1. Timer deadline: `timer_set(h, deadline_lo, deadline_hi, period_us)` does not say whether the deadline is absolute TIME_MONO or relative. The SDK assumes absolute.
2. An expired `event_wait`: the table says "bits taken", not whether a timeout is 0 or ETIMEDOUT. The SDK reads both as "no bits".
3. (closed, #627) The entry arguments (a0..a3 at `_start`) are reserved and zero for an app (docs/abi.md, "Entry arguments"); `rt::Args` is opaque and a debug build panics on a non-zero word.
4. Where the manifest blob travels with an image is open (#634); the SDK keeps it in a non-loaded ELF section.
5. (closed, #756) App load addresses: lichen-pack writes a table of the words that move, and the kernel starts the app at any free place ("Any free place" above).
6. `apps/app.ld.in` still hard-codes `LONG(1)` (decision 1 of #624); the SDK's script generates it.
7. `abi::manifest`'s `SERVICES_ALL` is private and `Manifest::encode` is not `const`, so the SDK repeats the services mask and the layout (`manifest::Spec::encode`), pinned to the abi by a host test.
8. (for #626, superseded by 10 below) The size of a shared-memory object is not observable by its holder: SHM_MAP returns an address only and HANDLE_INFO only kind and rights. The SDK therefore computes a gfx surface's size itself (`surface_bytes`), requires the reply to agree, and checks kind and rights, but cannot confirm the object is that large. A `SHM_MAP` that returns the mapped length (or a size in `HANDLE_INFO`) would close this; `Shm::from_handle` stays `unsafe` until then.
9. (#632) A gfx surface's pixels are in panel order, not upright (abi.md, gfx: "Surface pixel order = panel order"): logical column c of a `w x h` surface is the run of `h` pixels at `(w - 1 - c) * h`. `gfx::Surface::map` hands out that memory raw today; the drawing layer (lichen-ui, and any SDK pixel helper) must write through the panel order so apps keep drawing in upright coordinates. `surface_bytes`' `stride` (`w * bpp`) becomes the run length (`h * bpp`) when the gfx service is wired; the byte count is unchanged. `gfx::PanelPixels` (over `Mapping::as_u16_mut`, the safe u16 view of a mapping) is that drawing layer's SDK half: upright `set`, `fill_rect` (one slice fill per column) and `blit_upright` (rotates a rectangle of an upright picture, such as a lichen-ui `Surface`, into the surface), using `gfx::panel_index`, which a test pins to lichen-gfx `Layout::Panel`. The service still hands out upright surfaces today (`surface_bytes`), so an app switches to it when the service's stride change lands.
10. (#626, closed) SHM_MAP returns the object's mapped length in a1 on success (the address stays in a0). `Shm::map` refuses a `Shm` whose `len` is larger and undoes the mapping; `Shm::from_handle` stays `unsafe` for the callers written before that.
11. (#764) `system::System::time()` returns a `WallTime` whose `utc_us()` is `None` while the clock is unknown (every boot until set); `set_time(utc_us, source, uncertainty_us)` needs the `TIME_SET` capability and answers the clock as it reads afterwards. The monotonic `time::Clock` is unaffected by corrections.

## Keys: Esc comes when it is let go (#880)

An app gets every key at its press and at its release, with one exception. Esc held for two seconds takes the person back to Home,
and the app sees nothing of that hold: no press, only `FocusLost`. So a short Esc reaches the app when the key is let go, press and
release together. Do not use Esc as a key to hold (in a game, for example); every other key can be held.

## Waiting on sockets, keys and timers (#766)

One `Hub` wait serves keys (`Input::connect`), graphics (`Gfx::connect_with`, #876), sockets (`Net::connect_with`), other service
connections, timers and an app endpoint (`EP_BIND`). One signal stands for any number of events, so `drain` after it. A call that did not get through (EAGAIN, EPIPE,
ETIMEDOUT) raises the connection's bit by itself, so the next wait ends and the app calls again; after EPIPE or ETIMEDOUT the surfaces and
their subscriptions are gone, so create and subscribe again before waiting for a frame.

**When connecting again fails, set a timer (1 s) and try again; never wait on the bit alone.** An ended service is started again after
1 s at the earliest, so the call after EPIPE is usually refused (ENOENT; ENOSPC when there are too many connections), and the new service
does not know the app, so nothing else would end the wait. `Gfx::connect_with` and `Net::connect_with` bring that timer along: it raises their bit
`client::RETRY_US` after each refusal, at the cost of one timer handle. What is left for the app is one rule: a graphics call failed and
`Gfx::is_connected()` is false, then drop the surface, wait, and create and subscribe again whenever the wait ends (`framerate` does
this). A `Client` made directly has no such timer until `retry_with` gives it one, and an app written without the SDK does all of it itself.

**A socket ends the same wait.** `Net::connect_with` binds a bit of the hub to the connection, and the network service raises it when a
connect or a lookup ended, data or a connection came in, a peer finished, a socket failed, a send that found no room can go on, or the
network came or went:

```rust
let mut net = Net::connect_with(Sys, &mut hub)?;
loop {
    let bits = hub.wait_forever()?;                    // with nothing to do the app is not woken, whatever is open
    if input.ready(bits) { /* keys */ }
    if net.ready(bits) { /* every open socket and lookup: status / recv / recv_from / dns_poll, reads until AGAIN */ }
}
```

- **The rule: after a wake ask every open socket (and lookup) until `AGAIN`, then wait.** The bit does not say which socket it was, and
  what was left unread is not told again; `Ok(0)` is the end of a stream. An app holds four sockets and two lookups at most. News that
  comes while the app asks raises the bit again, so a wake can find nothing: then it just waits again.
- **Sending:** send until `AGAIN`. The bit comes when there is room for a whole message again; a send that fitted is not reported.
- **One thing at a time:** `net.wait_on(&hub, timeout, |n| n.recv(s, &mut buf).map(Some))` waits for one socket (`AGAIN` is "nothing
  yet"), `net.lookup_on(&hub, host, family, timeout)` for a name. Keys and timers do not end such a wait; their bits are kept for the
  next `Hub::wait`. `Net::cancel` ends a pending connect.
- **A lost service** is as above: a call answers EPIPE or ETIMEDOUT, `Net::is_connected()` is false, every socket and lookup is gone, and
  the wait ends by itself until a call connects again.
- **How soon:** a frame from the network wakes the service (#986), so the bit comes within a few milliseconds of it.

**The fallback is the SDK's, not the app's.** On a kernel without `EP_SIGNAL` (`Net::signals()` is false) the connection has a timer on
the same bit, which runs every 20 ms while a socket or a lookup is open, or a call
(`NETDOWN`, `NETUNREACH`) or the last `info` or `addrs` found no network. The loop above stays as it is. The feature bit is the kernel's; the network service comes in the same image. After a plain `Net::connect` nothing is told, and
`Net::wait_for` and `Net::lookup` ask the app to wait between their polls.

`Pace` is that timer for any other source that cannot signal: start it while there is something to watch, ask when `fired`, and stop it
when there is not, so an idle app does not wake.

## nettool (#770): the network bench app

`sdk/examples/src/bin/nettool.rs`, an SD app (it needs `cap::NET`, which an SD app may hold). Build the bench network image (`LICHEN_WIFI_FILE=<file> LICHEN_WIFI_OUT=<scratchpad dir> ./build.sh esp32p4 sys-dev-net`, #909: the credentials of `wifi-bench` plus the dev console's fs, pkg, key, wifi and screen words; no `wifi join` argument, nothing printed) and flash its slot image. Both dev images (`sys-dev-prod`, `sys-dev-net`) build more crates for size than prod does (#959): timings from them are not release figures. Install nettool on the card with the console's fs words like any app, write one line `<host> <port> [cases]` to `/data/nettool/target` (the app's `/sd/data/target`), and launch it by name. An echo server without a name is given by both its addresses, `<v4 address>+<v6 address>`; the family of a row then chooses. `cases` is a comma list of `any`, `v4`, `v6`, `udp4`, `udp6` (default `any`) and three network-shape rows: `dual` (the interface has a v4 lease and a global v6 address; the echo works over v4, v6, `any` and UDP on both), `only6` (no v4 lease at all, a global v6 address; the echo works over v6, UDP v6 and `any`) `bulk` (256 KiB out and back over one TCP connection, interleaved, every byte checked where it lands; prints the rate each way; the C6 prints `c6 net: tx rx drop_down drop_full drop_grp notup lost` (counted since the C6 booted: judge a delta; `drop_full` is unicast tail drops and must not rise, `drop_grp` is dropped broadcast/multicast chatter and may, `lost` is frames that the access point never acknowledged) and `wifi net` on the P4's dev console prints its side, so a lost frame has a place to show) and `reconnect` (it asks the bench owner to switch the access point off, sees the link go down within 90 s, waits up to 180 s for the link and an address, then runs an echo). `rate` (#986) sends 512 KiB out and back at once over one TCP connection, moved by the service's signals, and prints one line: bytes, ms, KB/s each way, the longest time in which nothing moved and how many of those were over a second. It fails only on a wrong byte, an error or a minute without progress. `names` only looks up: the network's own name server must give the host an address of each family, asked one by one and then together; nothing is connected, so any public name with both will do. `wait` (#766) has a TCP and a UDP socket, the keys and a 1 s timer in one `Hub` wait, never polls, and prints how often a wait ended, per second and by source: ten seconds with nothing to do (about one a second, the timer), then 128 KiB out and back with a datagram every second. A signal that is lost shows as a stall and fails the row, and so do idle sockets that wake the app. It prints the link, the v4 lease and router, the v6 link-local and global addresses, the DNS servers and the duplicate address detection state; then each case on its own: the name must resolve to an address of that family and a TCP (or UDP) echo runs against that very address. **A case passes only on the complete payload**: every byte sent (partial sends continued), every byte echoed back and equal; an early end of stream, a datagram from another peer or of another length, a DNS failure or a missing family is a failure. The run ends with `nettool: RESULT PASS` or `RESULT FAIL` and exits with an error unless every case passed. The target is never in the binary or the repository: a lab echo server (TCP and UDP) the bench owner runs. Its output carries the lab network's addresses: read it on the bench, do not paste it into a public issue. It is not part of any kernel image (the console cannot call a user-mode service, so the words became an app).

## Random for third-party crates (#772, #762)
`lichen_sdk::random::Random` is the rng service client (`fill` is all-or-nothing: a failed call zeroes the buffer). A crate
that asks `getrandom` (an SSH stack, `rand_core`'s `OsRng`) gets it through `lichen_sdk::getrandom_custom_backend!()`, invoked once
in the app's root crate, with `getrandom` 0.3 in the app's own dependencies and `RUSTFLAGS='--cfg getrandom_backend="custom"'`.
It uses one process-wide connection (`random::GLOBAL`) and has no fallback source: when the service is not ready the call
fails (`AGAIN`) instead of producing a key from anything weaker. The SDK defines no symbol itself.

## Saving files (#877)
`Fs::save_atomic(path, data)` keeps a file whole across a power cut or a full card: it checks the room first (`Fs::space`,
the free bytes of the volume the path is on; too little is `NOSPC` before anything is written; EAGAIN, no certain number yet, lets the save go on), writes `<path>.tmp`, syncs, then renames it over
`path` (on a volume that refuses to replace, it removes the old file and renames; `Fs::recover_atomic(path)` at the app's start
finishes a cut in that gap). A failed write removes its temp. This is the way to keep a file: the owner can have the card checked in Files at any moment (#960). Every request is `BUSY` for as long as that takes, an estimated half a minute on a large card, and every open file is closed when it starts, so one that was being written stays as far as it got and its id is `BADF` afterwards. Open the file again then.

**At most two files and two folders open per app** (#968), over all its connections, `/sd/data` and `/sd/assets` together; one more is `EMFILE`. Close what you have read, and open a file for as long as you use it. A file does not grow by a seek: a write that starts more than 64 KiB past the end is `TOO_BIG` and writes nothing.

**A write in the middle of a large file is slow** (#968). In `/sd/data` nothing is changed in place: everything behind the
write is copied before the next `sync`, `seek`, `read` or `close` returns. The SDK does that in parts of 64 KiB, so other apps
go on, but yours waits: a header rewritten after every record of a 4 MiB log costs 4 MiB each time. Append, or keep what
changes in a small file of its own. `sync` or `close` before the app ends: one that just stops with more than 64 KiB still to
copy leaves the file as its last `sync` did.

Not yet: SHM-backed bulk reads (`IO_MAX` is 224 bytes a call).

**Read-only assets.** An installed app sees `/sd/assets` as the volume's `/apps/<id>/assets` (put there by the installer or the dev console's `fs put`), read-only, beside its read-write `/sd/data`. The id is the kernel's attestation of the caller (`Medium::app_of`), never a path component; nothing else under `/apps` (another app's assets, its own `app.elf` or record) is reachable, `..` is refused, and every write, create, mkdir, remove and rename on it is EACCES. A handle opened there is the assets capability's, so it never works against the data directory. System peers keep their whole-card view.

## Graphics for fast apps (#876)
`PanelPixels::blit_l8_scaled` draws an 8-bit indexed picture through a `Palette` (RGB565 words; `Palette::from_rgb888`) at an integer
scale, with an optional transparent index, clipped on every side (a 320x200 game at scale 2 is 640x400 on the 720x720 panel);
`blit_keyed_scaled` does the same for an RGB565 sprite with a colour key. Without a key a source column is drawn once and copied to the
rest of its block, so an opaque picture is much cheaper than one with a key. `gfx::Event::PresentDone { surface, frame }` (wire kind 3)
is the frame-done event: the number PRESENT answered with is composed and queued to the panel (it shows one refresh later). A client asks
per surface with `Gfx::subscribe_present_done(&surface, true)` (gfx op 8 SUBSCRIBE, no capability: an app only gets events of its own
surfaces); with `Gfx::connect_with(os, &mut hub)` the event ends the hub's wait (`ready`, then `drain`), and where `Gfx::signals()` is false
the app polls on a timer. The compositor keeps at most one pending PresentDone per surface (a late poll sees the newest frame, and
never pushes another client's event out of the queue), and reports a present that needed no compose too. While another surface covers
the app's completely (it waits behind Home), its pictures are not composed and the event comes once a second (#987): a game that draws its
next picture on it slows down by itself, and goes on at full speed when it is seen again. Off by default, so older clients never meet it.

After its PresentDone the compositor is finished with that frame, so the app can draw the next one into the same surface. It reads
the surface again only when something else on the screen changes (a banner, another surface): what is drawn but not presented yet can
then show early, until its own present.

`sdk/examples/src/bin/framerate.rs` is the measuring app (no capability): a moving 320x200 palette picture at scale 2, the next one drawn
when the last one's PresentDone ends the wait. Every 5 s it prints `PERF gfx.game_fps fps=.. draw_us=.. wait_us=.. frames=..` (`perf/targets.toml`:
milestone 30, target 60): what one picture cost the app, and how long the app then waited for its PresentDone. Before that, once, `PERF gfx.next_change whole_us=.. first_us=.. second_us=..`: from the
present to its PresentDone for the first whole picture and for two small changes after a pause each; the first small one also paints what
the compositor's other buffer missed. Any key quits. `fps=0.00`: in those 5 s no frame was reported as done.

`sdk/examples/src/bin/cardspeed.rs` measures the SD card as an app sees it (#830, no capability): a 4 MB file in the app's own directory,
written, read back and compared three times, `PERF fs.app_file round=.. write_kbs=.. write_max_us=.. read_kbs=.. read_max_us=..` for each.
The longest call is that of a 4 KB piece, or of the close.

## Sound (#874)

Name `id::AUDIO` in the manifest's services; no capability is needed. The production image carries the audio service, but the kernel does not
switch the amplifier on yet, so for now every sound is played in silence. Sound is optional for an app: without the service or without an
output it goes on in silence. Only the app in front is heard, so it needs a surface on the screen. The service has room for four
connections with streams, two at most from one app; past that `open` answers `Error::NOSPC`.

`lichen_sdk::audio::Sounds` is for effects and loops, and never fails:

```rust
const COIN: Sound = Sound::Tones(&[Tone::new(Wave::Pulse, 988, 60), Tone::new(Wave::Pulse, 1319, 180).decay()]);
let mut sounds = Sounds::new(Sys);
sounds.play(&COIN, 60);                       // volume 0..=100; and forget it
let engine = sounds.play_loop(&ENGINE, 30);   // until sounds.stop(engine); set_volume while it plays
let bits = hub.wait(sounds.tick().unwrap_or(TIMEOUT_FOREVER))?;
```

- A `Sound` is a few `Tone`s (square, pulse, triangle, saw, sine or noise, with a slide and a decay), made while they play, or the app's own
  samples (`Sound::Pcm`). No sound files are needed.
- `tick` queues more and says how soon it wants to be called again (`None`: nothing needs it). An effect of up to a quarter of a second
  plays without it. An effect that is not fed in time ends early, and a loop has a gap.
- Up to seven at once; the oldest effect makes room for a new one, a loop never does. `last_error` says why it is silent.

`lichen_sdk::audio::Audio` is the layer below, for an app that makes its own samples: `open(rate, volume)`, `write` as much as `room` allows
(no call to the service while the stream plays), `finish` or `stop`. With `connect_with(os, &mut hub)` the hub's wait ends when half the
ring is free, when it ran dry and when the stream ended (`ready`, then `events`). The ring holds 4096 samples, 85 ms at 48 kHz.
After a restart of the service the old streams answer `Error::BADF`: open new ones.

An app's own host tests use `audio::mock::FakeAudio` (feature `mock`): `FakeAudio::serve(&os)`, then `advance(&os, ms)` lets time go by,
`heard(n)` is what stream `n` played and `set_front` takes the app out of front. The SDK's tests run the same script against this fake and
the real service's core. `sdk/examples/src/bin/tone.rs` plays effects, a loop and a streamed sine, and prints what the service answers.
`sdk/examples/src/bin/soundload.rs` is the measuring app: ten seconds of a stream while it draws the whole screen without a pause. It prints
its own `gaps`; the audio service's line after it (`audio-svc: played .. ms, late ..`) says how many 10 ms blocks came late (target 0).

## utc (#764): the wall clock in userspace

`lichen_sdk::utc` is what a program does with `System::time()` (TIME_GET), which gives UTC, a state (`Unknown`, `Estimated`, `Trusted`) and an uncertainty; uptime is never offered as UTC.

- `WallTime::suitable(Need)`: `Display` takes any known time, `Tls` an estimate within an hour, `Totp` only a `Trusted` reading within 10 s; an unknown clock is never suitable, so security checks fail closed. The limits mirror `kcore::clock::Need`.
- `Cached<O>`: one TIME_GET serves many reads. The reading advances by the monotonic clock and its uncertainty grows by 1/2048 of the elapsed time (the slew rate), so a cached value never claims more than the kernel's; a known clock is read again after 30 s, an unknown one after 1 s, and `invalidate` after the program set the clock itself (cap `TIME_SET`).
- `utc::civil`: UTC to a calendar date (`DateTime`, weekday, ISO 8601 text) and back, by day arithmetic with no tables.
- `utc::zone`: POSIX `TZ` strings, the value of the `time.zone` setting, such as `CET-1CEST,M3.5.0,M10.5.0/3`: standard and daylight offset, `Mm.w.d` rules, northern and southern years. Anything outside that subset is a parse error, never a guess; there is no zone database.

`sntp::query_sources` asks the servers the network offered (`Net::ntp_servers`, DHCP option 42) first and the name the program carries second, and returns the server it asked with the reply: give that to `apply`, and `Policy::waiting_on` to the next query, so that a second opinion comes from another server; trust is unchanged (`Network`, never `NetworkAuth`), a DHCP-offered server is as unauthenticated as any other. These calls do not pace themselves, so an app has to pause between attempts: at least an hour after an answer that set or kept the clock, 30 minutes after a Kiss-o'-Death, and after a failure 10 s doubling to 15 minutes (`sntp::schedule::Schedule` does this); while `waiting_on` is set, one more query within the minute, and if that does not settle it, pause as after a failure.

## lora (#637): the radio

`lichen_sdk::lora::Lora` sends and hears MeshCore frames (`send(frame, prio)`, `recv(after, buf)`, `tx_status(id)`, `info()`); frames cross in parts, which the client hides. Sending needs the `LORA` capability, which is inside the SD ceiling (the user approves it at install); listening and reading the airtime need none. Choosing the radio preset (`set_params`) needs its own `LORA_CONFIG`, also inside the ceiling. Measuring the signal level across the band (`sweep`, then `sweep_result`) needs `LORA_SWEEP`, inside the ceiling too: receive only, but the mesh is not heard for about a sixth of a second, so the C6 takes one per 10 s for all apps together; `known` false while `info()` says `Ready` means the C6 firmware is too old for it. The raw-radio `RADIO_TX` stays outside the ceiling. The C6 enforces the airtime policy and answers refusals (`TxState::Refused`).

## Running behind another app (#880): keep one surface

An app with `cap::BACKGROUND` can stay open behind another one. Create only one gfx surface in such an app. The badge has four surface slots,
at most two per process, and the last free one is the shell's or a core app's: Home, the app behind and the app in front use three. If the app behind
holds two, `create_surface` answers `ENOSPC` to the next app from the card, which then cannot start. The core apps always find a slot (#968).

## Notices (#953): telling the person something from behind another app

`lichen_sdk::notices::Notices` posts a short title and a line of text: `Notices::connect(Sys)?.post("Town square", "Ada: tea?")`. It shows
as a banner over the app in front for a few seconds and stays in the Notices app until it is removed or the badge restarts, also after
the app that posted it ended. It needs `cap::BACKGROUND` and `id::GFX` in the manifest. The system adds the app's name, takes out control
characters and cuts what is too long (32 bytes of title, 80 of text). `Error::AGAIN` means too many in a short time (five in 10 s), or that the app has only just
started and the system has not booked it yet: drop it, or try again a little later.
`Error::INVAL` means an empty title, or a Lichen from before notices: carry on without. The count on Home's strip is `System::notify`, on its own.
Enter on a notice in the Notices app opens the app that posted it (#956): it is raised when it runs behind Home, else started as from Home, with no word of which notice it was.
Post only while the app is not in front (`Event::FocusLost`): what is on the screen needs no banner.

A notice comes with one short tone (#874), also when the screen is dark or locked, unless the person switched it off or turned the volume to
0. For one that can wait, `post_with(title, text, tag, Level::QUIET)` leaves the tone out (tag 0: none). A Lichen from before levels answers
such a post with `Error::INVAL`; post it with `post_tagged` then.

When the person sees the thing in the app itself, take its notice back (#957): post with `post_tagged(title, text, tag)`, one number per
conversation, and call `take_back(tag)` when that conversation is on the screen, or `take_back_all()`. The notice, a banner that is still up
and the LED go at once. It reaches only what this run of the app posted; an app that was restarted leaves its older ones to the person.

`sdk/examples/src/bin/noticetool.rs` is the bench tool: launch it, open another app within 20 s, and it posts one notice, a series of three
(one with hostile text), one it takes back after 3 s and a flood, and ends `noticetool: RESULT PASS` when it was refused the list and held to the limit.

## Packaging an app for install (#875)
The badge installs a signed package, one file named after its app (`myapp.pkg`): a package manifest (title, icon, publisher id, minimum ABI, the ELF's length and SHA-256; the name and version are the ELF manifest's own), the publisher's Ed25519 signature, then the ELF. From an app's own directory:

```sh
cargo build --release
od -An -tx1 -N32 /dev/urandom | tr -d ' \n' > ~/myapp.seed      # once: your publisher seed; keep it out of the repository
lichen-pack publisher-id --seed-file ~/myapp.seed               # prints the key the badge's owner trusts (`pkg add <key>`)
lichen-pack app target/riscv32imac-unknown-none-elf/release/myapp \
    --seed-file ~/myapp.seed --title "My app" [--icon icon.bin] [--min-abi 2] -o myapp.pkg
```

**Getting it on a badge (#985).** Name the file `<name>.pkg`, with the name in the app's manifest, and publish it so: the badge
refuses a package under another name. The owner puts it in a folder named `packages` on the SD card, with any computer, and
installs it in Apps, Install from the card. The file stays there. The card has to be one that the badge prepared (Settings,
Storage; that erases it): only then it has a place for apps, on a volume of its own that a computer does not show. The badge
says so for a card that has none.

**The publisher seed.** It is a file of 64 hex digits (32 random bytes). `od -An -tx1 -N32 /dev/urandom | tr -d ' \n' > seed` makes
one; keep it out of every repository and out of backups you share, since whoever holds it can publish as you, and `chmod 600` it. The
reference apps' `build.sh` (`lichen-tetris`, `lichen-supaplex`, `lichen-meshcore`) read `$LICHEN_PUBLISHER_SEED`, else
`~/.config/lichen-apps/publisher.seed`, make it on first use and end in `target/<name>.pkg`: the pattern for an outside app. The
firmware's own development key is a different authority (`docs/update-trust.md`) and is never an app publisher's.

Give `lichen-pack app` the ELF as cargo built it, not a stripped one: it reads the relocations and leaves them and the symbols out
of the package. `lichen-pack package <app.elf> <app.bin> ...` still signs an ELF as it is. While you develop, a `sys-dev` badge takes the package over USB: the owner trusts the publisher once (`pkg add <key>`, kept until reboot) and sends the package with `fs put <len> /apps/<name>/app.pkg`. A package grants nothing by itself: the capabilities are those of the ELF's manifest, cut to what an SD app may have.

## Installed apps (`lichen_sdk::apps`, #640, #864)
`apps::list`, `info`, `launch` and `terminate` read `/sd/apps/<id>/app.rec` (the install's record, `lichen_abi::apprec`; the volume's `/apps`, which the kernel and the console's `fs` words name without the `/sd` mount, #891) and the ELF beside it. A record holds the publisher id, the version and the version floor (the highest ever committed; a first install that is cut carries none, `"0"`), the ELF's signed length and SHA-256, the title, and the grants shown at install (caps cut to the SD ceiling, services, quotas, heap block). Launch and terminate are the proc service's SPAWN and KILL. Removing is `System::app_remove`, a job of the kernel (#892, `docs/abi.md` APP_REMOVE). Listing is fs calls, on paths under the `/sd` mount (`/sd/apps/...`). The fs service gives a system-origin process only what its role needs (`CoreRoles`, #838): the launcher (`SHELL` or `SPAWN`: Home) reads `/apps`; a holder of `UPDATE` that has the fs service (the Apps core app; the Updater has no fs service) reads it too, and the owner's packages in `/packages`, and changes nothing in either; every other core app and service has no path at all, and nobody formats or checks the card over IPC (installs, removals and the console's format and check are kernel jobs). An SD app gets only `/sd/data/<id>` and its read-only `/sd/assets`, and can neither list `/apps` nor write a record or an ELF.

**Install (kernel).** The production install job reads `/packages/<id>.pkg` from the card's FAT part, and only when there is no such file `/apps/<id>/app.pkg` from its system volume (`kcore::appinstall::Place`, #985). A file that is there and does not read ends the install. The Apps core app starts the job; the dev console starts it when an `fs put <len> /apps/<id>/app.pkg`, data and commit finish: the package is an ordinary file write, and the job takes that one from the card. On a `sys-dev` image `pkg add <key>` trusts a key for this boot only (never saved, not listed by the Publishers page) and the injected keys answer the question like the matrix; without it the install asks, and only a key press answers. The job then: publisher trusted and signature good (`apppkg`), the ELF's manifest names `<id>`, the version against the floor (an update must be higher, by the same publisher; a lower one, the same one or another publisher's is refused; an interrupted install is repaired by installing again at a version not below the floor), the ELF admitted as a launch admits it. It prints `pkg grants ...` (caps, services, quotas, heap block) and writes three files in a fixed order, each one atomic (`Put`): the record `Installing`, the ELF, the record `Installed`. A cut leaves a `Torn` app that the launch refuses; a failed write says so (`pkg install err reason=write_...`). A raw `fs put /apps/<id>/app.elf` is refused for an app that has a record (`reason=registered`); `pkg app remove <id>` (refused while the app runs) writes the record again as a tombstone (`Removed`, floor and publisher kept) and then deletes the ELF, so removing an app does not shed its version floor (no image has the room for the `pkg app` words now, #944: they answer `not_in_image`; the Apps page removes an app the same way, and `fs rm /apps/<id>/app.rec` clears a tombstone or a record nothing can read): an install over a tombstone obeys the floor and the publisher like an update (the same or a newer version installs, an older signed package and another publisher's are refused). Only the dev console clears a tombstone, with `fs rm /apps/<id>/app.rec`: that takes the floor and nothing else, so it is for an app that was removed. An app whose record is corrupt or oversize is listed as `BadRecord` and never offered to launch, as the kernel refuses it; removing it (the Apps page) takes the image, the record, the secrets and the pin, while `fs rm` of the record would leave the last two behind. (`pkg app info|remove|forget` exist in a build with the feature `dev-pkgapp`, which no image has the room for.) The kernel's own steps (an install's puts, a removal's puts and removes) are not abortable from the console (`fs abort` answers busy) and each finished job's path is checked against the step that was started.

**Launch.** The kernel reads the record before the image. A registered app starts only when its record says `Installed`, the ELF has the signed length and its SHA-256 is the signed one (`appinstall::launch_gate`); an unreadable record refuses, no record is an app placed by hand (the dev console) and starts as before. A record file that is corrupt refuses too.

**Why the floor cannot be bypassed by a forged record.** The record is a cache of what the install verified; the signature is checked only at install. Who can write `/apps`: the kernel's install (after the signature), the kernel's removal (the floor stays) and the dev console of a `sys-dev` image (the owner's USB console); over the fs service no process does (#838, #892), so no core app can lower a floor or name another publisher. SD apps are confined to `/data/<id>` by the fs policy and cannot touch a record or an ELF. So the record is exactly as trustworthy as the writers of `/apps`, and anyone who can write it can equally replace the ELF, which no record would stop; the floor protects the install path (a signed older package is refused), and the launch check keeps a torn, truncated or swapped file from running. Persisting the trust store and USB upload are not part of this (a trust-root decision).

## Reading the sensors (#771)

`lichen_sdk::sensor::Sensors` gives the air's temperature, pressure and humidity. An app needs no capability for it, only `id::SENSOR` in its manifest's services (the owner is told at the install). `read_env` returns the latest sample and never waits; the kernel measures every 5 s, so read about that often and compare `seq` to see whether it is a new one. Ask each value through its `_valid` function: a value that could not be measured is `None`, and gas always is today. `history(after)` gives the samples after a `seq`, six at a time: one every 5 minutes for the last three hours (so with gaps in `seq`), for where the pressure is going. The temperature is that of the sensor inside the badge, which is warmer than the room, and the humidity belongs to that temperature.

`sdk/examples/src/bin/sensors.rs` is the bench tool: a line a second for 40 s, 200 reads in a row that must not make the sensor measure, the history, and `sensors: RESULT PASS`.

## Bench tools for the clock and the wait (#764, #766)

`sdk/examples/src/bin/timetool.rs` (no capability) prints the wall clock's state, source, UTC seconds and uncertainty and the net service's last time-sync outcome once a second, and, once the clock is known, tries to set it to the time it reads: an app without `TIME_SET` must be refused (`timetool: set without TIME_SET refused`; a success is a `RESULT FAIL`). It ends `timetool: RESULT PASS` when the clock is known and the sync reports `Set` or `Kept` within 120 s (`RESULT FAIL` otherwise, or when the monotonic clock goes backwards). `waittool.rs` (needs `cap::NET`; target file as nettool, `<host> <port>`) waits on a 1 s timer, a 2 s timer and the socket `Pace` in one `EVENT_WAIT` for 10 s, sends one UDP datagram per second to the echo server and prints `waittool: wakes= a= b= pace= sent= echoed= idle_wakes=` and `RESULT PASS` when each source fired as expected, every datagram echoed, no wake without a bit and the wake count stays at the pace rate plus 10%.

An IPv6-only image for the bench (#770): `LICHEN_NET_V6_ONLY=1 LICHEN_WIFI_FILE=<file> LICHEN_WIFI_OUT=<dir> ./build.sh esp32p4 sys-dev-net` builds the net service with IPv4 off (no DHCPv4, no v4 address), so name lookups must use the DNS servers of the router advertisements (RDNSS, RFC 8106; the stack takes them). `build.sh` refuses the variable for any other image. The C6 takes a frame from the air only while its queue toward the P4 has room, so a burst waits in the driver instead of being tail-dropped; `drop_full` (unicast tail drops) is expected to stay put under `bulk`.

Network acceptance tools without an echo over IPv6 (#770): `netcap` (no capability: asks for a socket and must be refused, `RESULT PASS`; the kernel may also refuse its launch), `netlink` (a TCP echo every 500 ms for 150 s from the target file; while it runs the bench breaks the link (`wifi leave`, then `wifi join`; `c6 reset` is a c6-dev word), and it must see a clean failure within 10 s, reconnect, and exchange again: `RESULT PASS`), and the leak check `netcount` (opens sockets until the service refuses, prints `opened N tcp and M udp sockets`, releases) around `nethold` (opens the same, holds them 20 s and exits without releasing; a kill earlier works too): the counts of `netcount` before and after must be equal.
