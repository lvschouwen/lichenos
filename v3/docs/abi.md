# Lichen v3 application ABI (#624)

The contract between apps and the kernel. `v3/abi` (crate `lichen-abi`) is the one authoritative definition; this page explains it and must agree with it. Rust-first, language-independent: registers, numbers and byte layouts only, never Rust layouts, so a C or C++ app uses it unchanged.

## State of the kernel (#624 wave 2: the dispatch skeleton)

- **Dispatch:** `kernel/src/syscall.rs::dispatch` reads a7 and a0..a5 and passes them through `kcore::syscall::gate`, driven by `calls::TABLE`: a number at or above `sys::COUNT`, or in a feature group the kernel does not wire (`kcore::syscall::FEATURES`), answers ENOSYS; then the handle argument the table names is checked (below); only then does the handler run. The gate is host-fuzzed over any number and six arguments.
- **Wired today:** BASE (numbers 0..7, unchanged), INFO (ABI_QUERY, PROC_INFO, MEMINFO), and since #625 TIME, HANDLE, NOTIFY, TIMER, IPC and SVC (below, "Kernel objects" and "IPC and services"). SHM follows in #626; until then it answers ENOSYS and ABI_QUERY(FEATURES) does not report it. TIME_MONO is the one wired pair: the kernel writes a1 for it and a0 only for every other call.
- **Copy direction:** `kcore::forward::user_range(slot, ptr, len, Dir)`: copy-in (WRITE) from the caller's text or data, copy-out (PROC_INFO, MEMINFO) only into its data region, never text (decision 3, host-tested).
- **Handles:** `kcore/src/handles.rs`, one table of 32 entries per process (kind, rights, object, generation; value generation << 8 | index). A process's quota is its grant's `handles` (16 for an image without a manifest).
- **Process identity:** each place has a generation that moves on at every load and is kept across check stages (`kcore::grant::Pids`); the PCB holds the pid (`kobj::pid`), the header's ABI word and a `Grant` (origin, effective caps, limits) made only by `effective_caps`/`effective_limits` and their spawn twins. Every image today is built into the kernel image without a manifest: the flash origin, no capability, the SD quotas (`Grant::builtin`, fail closed until #634 gives images a manifest). The console's `procdiag::pid_of` (place + 1) is a diagnostic number, not this pid.
- **ABI version:** `kcore::image::validate` accepts `ABI_VERSION_MIN..=ABI_VERSION` (`version::accepts`); build.sh takes the header word from `ABI_VERSION` in `abi/src/lib.rs` (apps/app.ld.in `@ABI@`).
- **Forwarding:** core 1's WRITE goes to core 0's console over the mailbox (`forward.rs`, `services.rs`, one 256-byte bounce buffer per process). Core 0 already defers replies: a held WRITE is answered after later calls of other processes, matched by process and sequence number (`kcore::forward::Calls`, host-tested), so a slow service op parks its caller and never blocks core 0 (decision 7). #625 lifts the #624 limits for IPC: its answers carry out-words and reply bytes (copied out on core 1, through the copy-direction check made at the call), and calls have timeouts.
- **Fuzzing:** the abi crate's message fuzz tests and the gate's, under proptest.

## Kernel objects: handles, notifications, timers (#625)

TIME, HANDLE, NOTIFY and TIMER, and the client-side records of IPC endpoints and service connections. Pure logic in `kcore/src/objects.rs` (refcounted pools, wait records, timers; host-tested with proptest), glued to the scheduler in `kernel/src/objects.rs`. Each hart's `Kernel` has its own pools and wait records; these objects are local to the hart of the process that made them.

- **Objects:** fixed per-hart pools (`NOTIFY_MAX` 32, `TIMER_MAX` 16, `EP_MAX` 16) of refcounted objects. A handle entry names (kind, rights, object index); each live handle is one reference, and the last close frees the object. Pool full: ENOSPC. Each object is charged to the process that created it (`Objects::usage`, the counter hook #626's quotas read; no quota here).
- **Rights per kind (pinned, rev-627-abi M1):** a created handle holds exactly `Kind::create()` (= `Kind::valid()`): Notify SIGNAL WAIT DUP TRANSFER, Timer CONTROL DUP TRANSFER, Endpoint SEND RECV DUP TRANSFER; an SVC_CONNECT endpoint holds `rights::CONNECT` (SEND DUP). Host-tested against `Kind::create`. Rights only narrow: HANDLE_DUP and a move go through `rights::derive`. A move is atomic: the receiver's entry is made first and the sender's is retired only after; on EMFILE nothing moves.
- **Handle entries** carry a badge (u32): a kernel counter, never reused during a boot, given to every new endpoint handle (the connection id of `out_badge`).
- **Waiting:** a blocked process has one wait record (`Wait`), with an optional deadline in TIME_MONO µs. Deadlines are checked at every tick and in core 1's idle wait, so their resolution is the tick (1 ms). A process that ends is unlinked from everything in its trap (bounded: P processes x 32 handles): its wait goes and its handles are released.
- **NOTIFY:** a 24-bit word (`NOTIFY_BITS`). SIGNAL ORs bits in (bits outside the mask: EINVAL) and wakes the oldest waiter, which takes all bits. EVENT_WAIT takes the bits now, or blocks up to the timeout. An expired wait answers **ETIMEDOUT**, and so does a poll (timeout 0) with no bit set; the SDK reads both as "no bits" (rev-627-abi M2).
- **TIMER:** TIMER_CREATE(notify, bits) needs SIGNAL; bits non-zero within the mask, else EINVAL. TIMER_SET's deadline is **absolute TIME_MONO µs**; a deadline already past fires at once. `period_us` 0 is one-shot; a periodic timer re-arms at deadline + n x period, the first such instant after now, so missed periods **coalesce** into one signal. TIMER_CANCEL disarms (idempotent). A timer holds a reference on its notification: closing every handle to the notification leaves the timer harmless (it signals a word nobody can read) until the timer itself is closed.
- **TIME:** TIME_MONO is µs from the boot epoch (the #655 epoch is written before core 1 starts, so both harts read the same clock); SLEEP(us) blocks until now + us (0 returns at once).
- **Empty buffers (rev-627-abi H1):** a buffer of length 0 (send, receive, copy-out) is never touched, so its pointer is ignored and never checked (`forward::user_buf`); the SDK passes pointer 0 for an empty slice.
- **Features:** this kernel reports BASE, INFO, TIME, HANDLE, NOTIFY, TIMER, IPC and SVC. SHM is #626.

## IPC and services (#625 group b)

All IPC goes through the router on core 0 (#624 decision 7): `kcore/src/ipc.rs` (pure: endpoints, connections, the echo test service in `ipc/echo.rs`; host-tested, including a property over two simulated mailbox FIFOs), its client side `kcore/src/ipc/client.rs`, glued in `kernel/src/ipc.rs`.

- **Two ways to the router, one contract.** Core 1's processes (prod and the core 1 stages) reach it over the mailbox: the request rides in the caller's 256-byte bounce buffer and an OP_SYS message, core 0 answers into the same buffer, and core 1 applies the answer when the reply comes (`forward::drain`). Processes that run on core 0 itself (the P4 isolation harness, qemu-virt) call it directly in the trap. Either way every request gets exactly one answer, the caller is blocked until it comes, and core 0 never blocks (a service may hold a call and answer it later).
- **The bounce buffer** holds the message (at most MSG_MAX = 256 bytes), the request (7 words), the caller (5 words: pid, caps, badge, call tag, services mask) and the answer (11 words) apart from each other, so MSG_MAX bytes and the out-words always fit together; it moves with the call (the client hart while the place has no call in flight, core 0 from the request to its answer), as for #619's WRITE.
- **Rendezvous, FIFO per endpoint.** RECV takes the oldest queued sender; SEND and CALL wake the oldest receiver. SEND blocks until a receiver takes the message (no timeout). CALL then waits for the reply. A timeout counts from the call; a timeout of 0 polls: a call that finds no peer at once answers ETIMEDOUT (a CALL that was taken then waits for its reply without a deadline). A deadline does not end the call on the client hart: it asks the router to withdraw it (a cancel naming the call's tag, so it never hits a later call), and the router's answer (ETIMEDOUT, or the result if it came first) is the one the caller gets.
- **Reply tokens** are generation << 8 | caller place, bound to the receiving process, single use (EBADF otherwise, including after the caller timed out).
- **Too-small buffers (#752, option A), the two cases side by side:**
  - **IPC_RECV** with `recv_cap` below the oldest queued message's length answers **E2BIG** and writes the out-words with **`out_len` = the length it needs** (every other out-word 0). The message is **not** taken: it stays at the head of the queue, in FIFO order, with its sender still parked and still the owner of any handle it carries; nothing moves. The receiver retries with a buffer of at least `out_len` bytes and gets that same message. Senders behind it are never reordered past it.
  - **A reply** (IPC_REPLY, or a service's reply) longer than the caller's `recv_cap` is the **caller's** error: the caller's IPC_CALL answers E2BIG with `out_len` = the reply's length, the token is spent, a handle in that reply goes back into the replier's table (the same value it sent), and the replier's IPC_REPLY answers 0 (rev-627-abi M2). A reply is never queued, so it cannot be retried.
- **PEER_CLOSED for U-mode servers (owner decision (A), #724):** an endpoint tracks up to `PEER_RING` = 8 peers whose messages it delivered (a peer is a process and the badge it sent with). When a peer's process ends, its entry becomes a notice that the endpoint's next IPC_RECV gets before any message: a0 0, `out_flags` = `recv::PEER_CLOSED`, `out_badge` and `out_pid` naming it, out_len 0, no reply token. A peer the full ring cannot track is dropped (the newest); if it ends, notices were lost: the next notice carries the sticky `recv::PEER_LOST` as well (or comes with PEER_LOST alone, badge and pid 0, when none is pending), and it is cleared once read. The server then resyncs its client state (HANDLE_INFO, a fresh round of requests). In-kernel services hear of a closed connection through `Services::closed` instead. A peer that ends in the middle of a CALL: its call is withdrawn, the server's REPLY with its token answers EBADF, and the notice follows.
- **A handle move has one owner at every moment.** At the call the moved handle leaves the sender's table (its slot stays held, under the same value, which is no handle meanwhile), its reference travels in the message. A receiver reserves one table slot when it RECVs or CALLs; without a free slot it may still receive messages without handles, and one with a handle answers it EMFILE and stays queued. Delivered, the handle is committed into the reserved slot (badge new for an endpoint handle), the receiver's answer before the sender's, so the object never sees 0 references in between; refused, timed out or EPIPE, it goes back into the sender's held slot under the value the app still holds. Rights only narrow (`rights::derive`, TRANSFER needed, REVOKE never moves). The exits and their tests: consumed, refused, EMFILE at the receiver, a timeout with a late answer, the caller killed while parked (`ipc::tests`).
- **A process that ends**: the router hears it (an Ended notice, for every process end) and the place stays busy, nothing is loaded there, until it has and until any call in flight was answered. The router withdraws that call (EPIPE; its answer's handle is released on the client hart, never delivered to a reused pid) and answers EPIPE to every caller whose call this process had received and not answered (its tokens die with it). The last RECV holder of an endpoint gone: its queued senders get EPIPE (their handles back), and so does every later SEND or CALL on it.
- **Services (SVC_CONNECT).** The grant's `services` mask decides (bit n = `svc::id` n; deny by default). It is checked twice: on the client hart before anything leaves (fast), and by the router, which gets the mask with the call (authoritative). The order is fixed: no bit for the service is **EPERM**, whether or not the service exists, so a process never learns which services exist beyond the ones it may use; then an absent service is ENOENT; then a full connection table ENOSPC. Builtin images carry an empty mask; a kernel stage grants a service explicitly. The connection handle holds `rights::CONNECT` (SEND, DUP): it calls and sends, never receives. A service sees the connection's badge, the client's pid and its effective caps (kernel-attested); it may hold a call and answer it later, and signals the bound notification bit when it has something to pull (decision 9; at most one signal until the client's next call on the connection). When a connection's last handle goes, its service hears of it (`Services::closed`, the in-kernel PEER_CLOSED), after any call of the dead process was withdrawn.
- **The echo test service** (`svc::id::ECHO` = 6, raw bytes, op in byte 0, `svc::echo::op`): ECHO, HOLD (a deferred reply), RELEASE, SIGNAL, REFUSE, STATS. It exists so real apps drive every router path. The id is reserved in every build, the service is built only into the check images and qemu-virt: prod answers SVC_CONNECT(ECHO) as for any absent service (ENOENT after the mask check), so it carries no test service.

## Calling convention

- `ecall`; syscall number in **a7**; arguments in **a0..a5**; result in **a0**. For a `Ret::Pair` syscall, **a1** holds the high word. The kernel writes no other register. A `Ret::Pair` call goes through `syscall6`; the three-argument `syscall` does not read a1 back.
- A result in **[-4095, -1]** is an error code (`err::*`, with Linux numbers). Anything else is a value. Every value the ABI defines is kept out of that range: handles and bitmaps are non-negative, notification bits are limited to 24 (`NOTIFY_BITS`), and user addresses on the P4 are far below 0xFFFF_F001. v1's TICKS returns a raw counter in a0, so after about 2^31 ticks it reads as negative. That is a known wart, kept for v1 compatibility; new code uses TIME_MONO.
- **Pair results (TIME_MONO):** the caller passes a1 = `PAIR_ERR_HI` (u32::MAX). Success is a0 = low word, a1 = high word; microseconds never reach a high word of u32::MAX. An error is a1 == u32::MAX with a0 in the error range. A kernel without the call answers ENOSYS in a0 and leaves a1 alone, so the old kernel's answer reads as an error too (`calls::pair_result`, `time_mono() -> Result<u64, Errno>`).
- Numbers at or above `sys::COUNT` answer ENOSYS. A number is never reused.
- Pointers are u32 (the ABI is RV32's). The kernel checks every (pointer, length) against the caller's own regions with overflow-safe arithmetic, copies the bytes into a kernel buffer, and only then decodes them (copy-in). It never dereferences a U pointer as a Rust reference. **Copy direction:** a copy-in source must be readable app memory; a copy-out target must be writable app data, never text. No copy-out syscall (PROC_INFO, MEMINFO, IPC_RECV, anything that writes to the app) is wired before that check lands, with a test that a text-range target is refused (#624 decision 3).
- Copy-out with (ptr, len): the kernel writes min(len, SIZE) bytes and returns SIZE (`kobj::copy_out_len`). An older app with a shorter struct keeps working. Reserved copy-out fields are written as zero and **ignored on read**, so a later kernel may define them in place. Copy-in stays strict.

## Version and features

- `ABI_VERSION` = 2 (#749: the image header's place-len word; v1 images still run, as one place). The kernel runs an image whose header version is in `ABI_VERSION_MIN..=ABI_VERSION` (`version::accepts`) and refuses anything else before a byte is copied.
- **Image header (#749):** little-endian u32 words: magic "LAPP", ABI version, entry, heap start, image end, and from `PLACE_LEN_ABI` on the place len, the length of the image's text and data regions (`image_header_len`). The entry follows the header (text + 24; text + 20 for an older image, which has no place len and is one place). In PSRAM the place len picks the group (`life::link_group`): 64 KiB << k for k = 0..3 (at most 512 KiB, #741 O3), at a place divisible by 2^k, and k > 0 only at places 8-15 (O4). `validate` refuses a place len that is not the slot's (`LoadError::PlaceLen`); the reaper refuses a start at any place of a live group (`LifeError::Busy`).
- Within a version the ABI only grows. An app asks `ABI_QUERY(FEATURES)` for the groups of syscalls the running kernel has (`version::feat`). A kernel without ABI_QUERY answers ENOSYS, and `version::features_from` turns that into `BASE`. Only an incompatible change bumps `ABI_VERSION`.
- Other ABI_QUERY selectors: VERSION, MSG_MAX, SERVICE_VERSION(service) = min << 8 | cur (`msg::service_versions`).

## Syscall table (`calls::TABLE`)

"needs" is the right the handle argument must hold (`calls::HandleArg`), checked before anything else: a value that is not a live handle of the caller, or not of the kind the call takes, answers EBADF; a handle without every right needed answers EPERM. A test keeps every handle argument (h, ep, notify) named with its right.

| nr | call | ret | feature | handle needs |
|----|------|-----|---------|--------------|
| 0 | exit(code) | no return | BASE | |
| 1 | write(ptr, len) | len | BASE | |
| 2 | yield() | 0 | BASE | |
| 3 | ticks() | value | BASE | |
| 4 | sbrk(incr) | old break | BASE | |
| 5 | handle_open(kind) | handle | BASE (v1 test handle) | |
| 6 | handle_use(h) | 0 | BASE | none (v1 test handle) |
| 7 | handle_close(h) | 0 | BASE | none (a holder may always drop its handle) |
| 8 | abi_query(sel, arg) | value | INFO | |
| 9 | proc_info(ptr, len) | SIZE | INFO | |
| 10 | meminfo(ptr, len) | SIZE | INFO | |
| 11 | time_mono() | u64 µs in a0/a1 | TIME | |
| 12 | sleep(us) | 0 | TIME | |
| 13 | handle_dup(h, rights) | handle | HANDLE | DUP |
| 14 | handle_info(h) | kind << 16 \| rights | HANDLE | none (reveals nothing new) |
| 15 | notify_create() | handle | NOTIFY | |
| 16 | notify_signal(h, bits) | 0 | NOTIFY | Notify: SIGNAL |
| 17 | event_wait(h, timeout_us) | bits taken | NOTIFY | Notify: WAIT |
| 18 | timer_create(notify, bits) | handle | TIMER | Notify: SIGNAL |
| 19 | timer_set(h, deadline_lo, deadline_hi, period_us) | 0 | TIMER | Timer: CONTROL |
| 20 | timer_cancel(h) | 0 | TIMER | Timer: CONTROL |
| 21 | shm_create(len) | handle | SHM | |
| 22 | shm_map(h, prot) | address | SHM | Shm: MAP + READ, + WRITE for prot WRITE |
| 23 | shm_unmap(h) | 0 | SHM | Shm: MAP |
| 24 | shm_revoke(h) | 0 | SHM | Shm: REVOKE |
| 25 | ep_create() | handle | IPC | |
| 26 | ipc_send(ep, desc) | 0 | IPC | Endpoint: SEND |
| 27 | ipc_recv(ep, desc, timeout_us) | 0 | IPC | Endpoint: RECV |
| 28 | ipc_call(ep, desc, timeout_us) | 0 | IPC | Endpoint: SEND |
| 29 | ipc_reply(desc) | 0 | IPC | (a reply token, not a handle) |
| 30 | svc_connect(service, notify, bit) | endpoint handle | SVC | Notify: SIGNAL (notify 0 = no events) |

`IpcDesc::send_handle` needs TRANSFER on top (`calls::DESC_HANDLE_NEEDS`). Timeouts are u32 µs: 0 polls and `u32::MAX` waits for ever. Wait and notify are notification objects. A timer signals bits on a notification. Spawning a process, and waiting for or killing it, goes through the proc service, not a syscall.

The rules each row implies, which wave 2 implements and tests:

- **TIMER_CREATE** needs SIGNAL on the notification: a WAIT-only holder must not gain a way to signal.
- **SHM_MAP** always needs READ; prot WRITE without READ is refused with EINVAL (`calls::shm_map_needs`), because a write-only PMP region is a reserved encoding on RISC-V.
- **IPC_REPLY's token** is bound to the process that received the call, and it is single-use. The kernel checks both, so a token guessed or copied into another process answers nothing (EBADF).
- **A handle move is atomic.** On any failure (E2BIG because the message stays queued, the receiver's table is full, a missing right), the handle stays with the sender and nothing moves. A RECV that answers E2BIG leaves the queued message and its handle exactly as they were (#752).
- **SVC_CONNECT:** notify 0 means "no events": the app only calls, and then `bit` must be 0. Otherwise `bit` must be below 24 (EINVAL), and no other connection of the caller may already use that bit of that notification (EBUSY), so one bit always names one connection (`calls::svc_connect_args` checks the arguments; the kernel checks the rest).
- **SHM_REVOKE unmaps everywhere before it returns.** The kernel removes every copy's mapping, reprograms the other hart's PMP by IPI, and waits for that hart's acknowledgement. A holder's next access faults, and its handle answers EREVOKED until closed.

## Handles and rights (`rights`)

- A handle is a non-zero number, meaningful only in the process that holds it; 0 means "none" in every layout. Its kind (`rights::Kind`: Legacy, Notify, Timer, Shm, Endpoint) and its rights live in the kernel's table, never in the number. The table holds kind, rights and object per entry, 32 per app (decision 4).
- Rights: READ WRITE MAP SIGNAL WAIT SEND RECV DUP TRANSFER REVOKE CONTROL (`rights::ALL`, 11 bits). Each kind holds only the rights in `Kind::valid`.
- Rights can only be reduced: `rights::derive(have, want, need)` returns `want` only when it is a subset of `have` and `have` holds `need` (DUP for HANDLE_DUP, TRANSFER for an IPC transfer). REVOKE is always dropped.
- **The SHM creator's handle (the one holding REVOKE) never moves:** `derive` refuses it a TRANSFER. The creator hands out reduced dups, so an object never loses its revoker, and only the creator revokes.
- Grant = HANDLE_DUP with fewer rights, then a transfer in an IPC message. A transfer moves the handle: the sender loses it (atomically, see above).
- An SVC_CONNECT endpoint carries `rights::CONNECT` (SEND | DUP).

## Copy-in and copy-out structs (`kobj`)

- `IpcDesc`, 56 bytes, all u32. The in-words are send_ptr, send_len (≤ MSG_MAX), recv_ptr, recv_cap, send_handle, send_rights and reply. The out-words are out_len, out_handle, out_badge, out_pid, out_reply, out_flags and out_caps. The kernel decodes only the in-words and writes back only the out-words. A non-zero send_rights without a handle is refused, and so is an undefined right bit.
- **Out-words:** the kernel always writes all seven out-words (`kcore::grant::Received`), so nothing stale survives in an app's descriptor. `out_caps` is 0 on PEER_CLOSED and on a reply.
- **Sender caps:** IPC_RECV fills `out_caps` with the sender's effective caps for every request. It is kernel-attested and never taken from the sender. A server checks `manifest::setting_get_needs(key)`, POWER and UPDATE (and every `op_needs`) against `out_caps`, never against anything in the message; `manifest::permits(out_caps, service, op, key)` is that check in one call.
- **IPC identity (decision 6):** `out_badge` is the sending connection's id. The kernel assigns it from a monotonic counter and never reuses it during a boot. `out_pid` is generation-qualified, `generation << 8 | place` (`kobj::pid`), so a reused place is a different pid. Generations run from 1 to 2^24 - 1, so no pid is 0: pid 0 (`PID_NONE`) means "none" or "the kernel". `next_generation` wraps back to 1, which means a pid can repeat only after 2^24 - 1 reuses of one place within a boot.
- **PEER_CLOSED:** (in-kernel services: the router's `closed` callback; U-mode servers: the notice with its ring of 8 and PEER_LOST, "IPC and services"; both #625) when a connection's process ends, the server's IPC_RECV returns a kernel event instead of a message: `out_flags` = `recv::PEER_CLOSED`, `out_badge` and `out_pid` name the closed connection, and out_len = 0. The server drops that client's state (files, surfaces, focus) and never confuses a new app with a dead one.
- `ProcInfo`, 48 bytes: pid (generation-qualified), parent, abi, core u8, 3 reserved bytes, name[32] (UTF-8, NUL-padded; as long as `proc::NAME_MAX`, so every spawnable name fits).
- `MemInfo`, 32 bytes: heap_start, brk, heap_limit, stack_reserve, shm_mapped, shm_quota, psram_free, and a reserved word.

## App manifest (`manifest`, decision 8)

- The packager writes a fixed little-endian blob, and the kernel parses only that (no TOML in the kernel). Its container (an ELF section or the image header) is #634's call. The fields are magic "LMAN", format, abi, caps, services (bit n = may SVC_CONNECT service n; deny by default), heap_max, shm_max, handles (1..=32), cpu_permille (1..=1000, #708), name (1..=32 bytes) and version (≤ 24 bytes). Decoding is strict.
- **ABI check at load:** the manifest's `abi` must equal the image header's ABI word, and that version must be one the kernel runs (`Manifest::check_abi`, EINVAL otherwise). An image whose two words disagree is refused.
- **System-app identity comes from the load origin**, never from the blob: an image from the flash image on its core-app allow list (the same list as #711's gate) is `Origin::System`; anything else is `Origin::Sd`.
- **SD rights ceiling:** an SD app gets at most `cap::SD_CEILING` (SPAWN, NET), whatever its manifest asks for (`manifest::effective_caps`). It never gets UPDATE, POWER, SETTINGS_WRITE, RADIO_TX or RAW_DEVICE. `manifest::op_needs` names the capability a privileged service op needs: system POWER, UPDATE, SETTING_SET, and the proc service. Whether a user may raise the ceiling per app is an open owner question.
- **Settings read gate:** `op_needs(SYSTEM, SETTING_GET)` is 0 because the key decides. A settings key is public or secret (`system::key_class`): only the exact keys in `system::PUBLIC_KEYS` are public (radio.airplane, radio.wifi, radio.lora, radio.bt, display.brightness, display.timeout, audio.volume, ui.theme, input.kbd_backlight, time.zone); every other key, including credentials, tokens and `radio.wifi.psk`, is secret, so a new key fails closed. Read secrecy is not write protection. A secret read needs `cap::SETTINGS_READ_SECRET`, which is outside `SD_CEILING`, so only system apps from flash can hold it. The system server MUST call `manifest::setting_get_needs(key)` on every SETTING_GET after decoding the key and answer EPERM when the caller's effective caps lack the result.
- **Resource limits:** `manifest::effective_limits(manifest, origin)` is the manifest's `Limits { heap_max, shm_max, handles, cpu_permille }` cut fieldwise to `SD_LIMITS` for an SD app (heap 1 MiB, shm 256 KiB, 16 handles, 500 permille; conservative defaults the owner may adjust). A system app gets its manifest's numbers. A spawned child gets `manifest::spawn_limits(parent_limits, child_manifest, child_origin)`: its effective limits cut fieldwise to the parent's, so no descendant of an SD app exceeds that app or `SD_LIMITS` in any field. Quotas MUST come only from these two functions, never from raw manifest fields; heap_max and shm_max of 0 mean none. Limits are per process: wave 2 adds a per-tree budget.
- **Places are reserved by number (#634):** apps are linked for fixed places, so system places are places, not a count. Places 0-3 are the core apps' (`kcore::procman::CORE_APPS`: home, settings, status, updater) and form `procman::SYSTEM_PLACES`; an SD app is linked for and started at places 4-9 only (`procman::sd_place`, `elf::sd_place_of`, the SDK's default place 4), refused at a system place by the process manager (`Procs::begin`) and by the kernel's install (`procman::may_install`). SD apps may fill all six: a system app can never be locked out of its own place, so no count of reserved places is kept on top.
- **Spawn (proc SPAWN):** the parent needs `cap::SPAWN`. A parent loaded from SD may not spawn a system (flash, allow-listed) image: `manifest::may_spawn` answers EPERM, because the child would otherwise run under the system ceiling. A child gets `manifest::spawn_caps(parent_effective, child_asked, child_origin)`: what its manifest asks for, cut to its own origin's ceiling and to what the parent holds. No process hands out a capability it does not have, so every process in a tree started by an SD app, grandchildren included, stays within that app's own capabilities and the SD ceiling.

## Service messages (`wire`, `msg`, `svc`)

- Wire rules: little endian, no padding, fixed widths. A string is a u16 length followed by UTF-8 without NUL. A bool is exactly 0 or 1. Enums and flag words refuse undefined values, and trailing bytes are refused. This means exactly one encoding per value.
- Header (16 bytes): service u16, version u8, kind u8 (request 1, reply 2, event 3), op u16, len u16, txn u32, status i32. A message is exactly header + len bytes, and at most `MSG_MAX` = 256 bytes, which is the per-process bounce buffer (const-asserted against `WRITE_MAX`). An error reply answers only a request, has status in [-4095, -1] and an empty payload. Kind 3 is reserved: service-to-app events use signal then pull (below), so no service sends one today.
- **Versioning (review M2):**
  - A service speaks a range of protocol versions `VERSION_MIN..=VERSION`, and SERVICE_VERSION reports both.
  - The version in the client's request header selects the layout both ways: the server decodes the request at that version and encodes the reply at it (`msg::encode_at`).
  - A server never sends a field or an enum value that the client's version does not define. Encoding one at an older version fails with BadValue, and the server maps it to a value that version has or answers with an error.
  - Decoders stay strict at every version. A version outside the range is answered with ENOTSUP (`WireError::Version`); a malformed message is answered with EPROTO.
  - Ops are numbered from 1 per service, a reply carries its request's op, and numbers are never reused.
  - The test `msg::server_answers_in_the_clients_version` shows a v2 server answering a v1 client in the v1 layout.
- **Service-to-app events: signal then pull (decision 9).** SVC_CONNECT(service, notify, bit) binds bit `bit` of the app's notification to the connection. When events wait, the service signals that bit, and the app pulls them with IPC_CALL until the reply says none is left (input NEXT_EVENT is the pattern). The service never needs a handle to the app or a message the app did not ask for. This holds for input, focus, lifecycle, damage and card-status events alike.
- Services (`svc::id`):
  - **system** 1: log, sysinfo, health, setting get/set, power, update status and ops, C6, net and radio status.
  - **proc** 2: spawn, wait and kill. WAIT answers `Exited{code}` for an app's own EXIT (whatever its sign) or `Killed{reason}` (fault, budget, kill, violation) when the kernel ended it.
  - **fs** 3: open, close, read, write, seek, stat, readdir, mkdir, rename, remove, statfs and card status. READDIR cuts a name longer than `NAME_MAX` = 100 bytes at a character boundary, marks it `truncated` and still advances.
  - **gfx** 4: display info, surface create and release, damage and present. Sides and rectangles lie within `DIM_MAX` = 4096, so `x + w` and `surface_bytes` cannot overflow.
    - **Surface pixel order = panel order (#632, team-lead decision 2026-12-07 after bench 8f687849).** The panel is mounted on its side, so a surface's pixels are stored in the panel's scan order, not upright: logical column c of a `w x h` surface is the contiguous run of `h` pixels at index `(w - 1 - c) * h`, top to bottom (lichen-gfx `Layout::Panel`). The compositor then copies one run per column; an upright surface would need a rotation per pixel, which measured 1.9x slower on the badge (bench 8f687849: 400x400 in 9.6 ms rotated against 5.1 ms) and put a two-surface frame over one panel frame. Damage rectangles, positions and `pixel_at` stay logical (upright) coordinates; only the memory order is the panel's. DISPLAY_INFO's `rotation` names it. Requirement for the SDK: its drawing layer (lichen-ui) must rotate at draw time, so apps keep drawing upright. Still open with the gfx service glue: SURFACE_CREATE's `stride` becomes the run length (`h * bpp`) and the SDK's `surface_bytes` check follows (an ABI change, left to the lane that wires the service).
  - **input** 5: focus, unfocus and NEXT_EVENT (a key, focus gained, focus lost, or none).
- Bulk data goes through shared memory, not messages: a gfx surface's pixels come as an SHM handle with SURFACE_CREATE's reply. fs moves at most `IO_MAX` = 224 bytes inline per call. Paths are at most `PATH_MAX` = 116 bytes, so that RENAME's two paths fit in one message; this stays for the Core Release (decision 2).
- Status messages carry state and numbers only: no address, MAC, SSID or key.

## Decided, for the kernel-dispatch wave (#624 decisions; the brief for wave 2 holds the details)

1. `kcore::image::validate` uses `version::accepts`. `apps/app.ld.in` stops hard-coding `LONG(1)`: the version is generated from `abi` at build time, or checked against it.
2. `user_range_ok` takes a copy direction (above), and has a test that a text-range target is refused.
3. Each handle-table entry holds kind, rights and object; PER_APP grows from 4 to 32.
4. All IPC goes through core 0's forwarding with one call in flight per process. Core 0 never blocks on an app or inside a slow service op: a slow call parks the caller and is answered after the serve iteration.
5. Two checks, by two parties. **Handle rights (kernel-checked):** the `needs` column of the syscall table, against the handle's rights in the kernel's table, before the call runs. **op_needs (caps, server-checked):** a service op's capability (`op_needs`, and `setting_get_needs` for a SETTING_GET), checked by the server against `out_caps`, which the kernel fills on IPC_RECV (`manifest::permits`). Quotas come only from `effective_limits` and `spawn_limits`. The kernel enforces the handle rights, the atomic move, single-use reply tokens, the cross-hart revoke, PEER_CLOSED, the manifest's services and quotas, and the SD ceiling.
