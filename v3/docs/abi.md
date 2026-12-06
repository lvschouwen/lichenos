# Lichen v3 application ABI (#624)

The contract between apps and the kernel. `v3/abi` (crate `lichen-abi`) is the one authoritative definition; this page explains it and must agree with it. Rust-first, language-independent: registers, numbers and byte layouts only, never Rust layouts, so a C or C++ app uses it unchanged.

## Today vs #624 (wave 1: the contract only)

What exists at origin/v3 b8cb44c6:

- **Syscalls:** eight, in `abi/src/lib.rs`: EXIT WRITE YIELD TICKS SBRK HANDLE_OPEN/USE/CLOSE. `ecall`, number in a7, arguments a0..a2, result in a0, an error is in [-4095, -1] (errno style).
- **Dispatch:** `kernel/src/syscall.rs::dispatch` (from `sched.rs::on_trap`) reads a7, a0, a1 and handles each number inline.
- **Copy-in:** only WRITE has it. `user_range_ok` accepts the caller's text or data region, without distinguishing permission. The bytes go into a kernel buffer, and on core 1 they are forwarded to core 0's console (`forward.rs`, `services.rs`, one bounce buffer of `WRITE_MAX` = 256 bytes per process). There is no copy-out.
- **Handles:** `kcore/src/handles.rs` stores generation << 8 | index, per owner, 4 per app. There are no kinds, no rights and no transfer.
- **ABI version:** the image header word 1 must equal `ABI_VERSION` (`kcore/src/image.rs::validate`, `LoadError::Abi`; `kernel/src/tests.rs` loads version 99 and expects a refusal). This is an equality test, not a range. `apps/app.ld.in` writes the literal `LONG(1)`.
- **Services:** the console only (a forwarded WRITE). The core 0 <-> core 1 mailbox (`kcore/src/mailbox.rs`, `smp::Msg` = op, seq, six u32) is kernel-internal. There is no IPC between apps, no shared memory, no timers and no feature discovery.
- **Fuzzing:** none. kcore has proptest for its own logic.

What #624 wave 1 adds (this crate and this page; the kernel is unchanged):

- the full syscall table (numbers 0..7 keep their v1 meaning; 8..30 are new), a six-argument calling convention, error codes, ABI version acceptance as a range, and feature discovery;
- handle kinds and rights with reduce-only derivation;
- byte layouts for the copy-in and copy-out structs;
- a versioned service-message header and the fs, gfx, input, system and proc protocols with strict encode and decode;
- deterministic fuzz tests: round-trip, every truncation, a trailing byte, every bit flip, random overwrites and random bodies. Any message that decodes must re-encode to the same bytes.

Wave 2 (kernel dispatch) wires all of this in. Its open questions are at the end of this page.

## Calling convention

- `ecall`; syscall number in **a7**; arguments in **a0..a5**; result in **a0**. For a `Ret::Pair` syscall, **a1** holds the high word. The kernel writes no other register. A `Ret::Pair` call goes through `syscall6`; the three-argument `syscall` does not read a1 back.
- A result in **[-4095, -1]** is an error code (`err::*`, with Linux numbers). Anything else is a value. Every value the ABI defines is kept out of that range: handles and bitmaps are non-negative, notification bits are limited to 24 (`NOTIFY_BITS`), and user addresses on the P4 are far below 0xFFFF_F001. TIME_MONO is the exception: it cannot fail and returns a u64 in a0/a1, so a0 is never read as an error. v1's TICKS returns a raw counter in a0, so after about 2^31 ticks it reads as negative. That is a known wart, kept for v1 compatibility; new code uses TIME_MONO.
- Numbers at or above `sys::COUNT` answer ENOSYS. A number is never reused.
- Pointers are u32 (the ABI is RV32's). The kernel checks every (pointer, length) against the caller's own regions with overflow-safe arithmetic, copies the bytes into a kernel buffer, and only then decodes them (copy-in). It never dereferences a U pointer as a Rust reference. Copy-out works the same way in reverse.
- Copy-out with (ptr, len): the kernel writes min(len, SIZE) bytes and returns SIZE (`kobj::copy_out_len`). An older app with a shorter struct keeps working.

## Version and features

- `ABI_VERSION` = 1. The kernel runs an image whose header version is in `ABI_VERSION_MIN..=ABI_VERSION` (`version::accepts`) and refuses anything else before a byte is copied.
- Within a version the ABI only grows. An app asks `ABI_QUERY(FEATURES)` for the groups of syscalls the running kernel has (`version::feat`). A kernel without ABI_QUERY answers ENOSYS, and `version::features_from` turns that into `BASE`. Only an incompatible change bumps `ABI_VERSION`.
- Other ABI_QUERY selectors: VERSION, MSG_MAX, SERVICE_VERSION(service).

## Syscall table (`calls::TABLE`)

| nr | call | ret | feature |
|----|------|-----|---------|
| 0 | exit(code) | no return | BASE |
| 1 | write(ptr, len) | len | BASE |
| 2 | yield() | 0 | BASE |
| 3 | ticks() | value | BASE |
| 4 | sbrk(incr) | old break | BASE |
| 5 | handle_open(kind) | handle | BASE (v1 test handle) |
| 6 | handle_use(h) | 0 | BASE |
| 7 | handle_close(h) | 0 | BASE |
| 8 | abi_query(sel, arg) | value | INFO |
| 9 | proc_info(ptr, len) | SIZE | INFO |
| 10 | meminfo(ptr, len) | SIZE | INFO |
| 11 | time_mono() | u64 µs in a0/a1 | TIME |
| 12 | sleep(us) | 0 | TIME |
| 13 | handle_dup(h, rights) | handle | HANDLE |
| 14 | handle_info(h) | kind << 16 \| rights | HANDLE |
| 15 | notify_create() | handle | NOTIFY |
| 16 | notify_signal(h, bits) | 0 | NOTIFY |
| 17 | event_wait(h, timeout_us) | bits taken | NOTIFY |
| 18 | timer_create(notify, bits) | handle | TIMER |
| 19 | timer_set(h, deadline_lo, deadline_hi, period_us) | 0 | TIMER |
| 20 | timer_cancel(h) | 0 | TIMER |
| 21 | shm_create(len) | handle | SHM |
| 22 | shm_map(h, prot) | address | SHM |
| 23 | shm_unmap(h) | 0 | SHM |
| 24 | shm_revoke(h) | 0 | SHM |
| 25 | ep_create() | handle | IPC |
| 26 | ipc_send(ep, desc) | 0 | IPC |
| 27 | ipc_recv(ep, desc, timeout_us) | 0 | IPC |
| 28 | ipc_call(ep, desc, timeout_us) | 0 | IPC |
| 29 | ipc_reply(desc) | 0 | IPC |
| 30 | svc_connect(service) | endpoint handle | SVC |

Timeouts are u32 µs: 0 polls and `u32::MAX` waits for ever. Wait and notify are notification objects. A timer signals bits on a notification. Spawning a process, and waiting for or killing it, goes through the proc service, not a syscall.

## Handles and rights (`rights`)

- A handle is a non-zero number, meaningful only in the process that holds it; 0 means "none" in every layout. Its kind (`rights::Kind`: Legacy, Notify, Timer, Shm, Endpoint) and its rights live in the kernel's table, never in the number.
- Rights: READ WRITE MAP SIGNAL WAIT SEND RECV DUP TRANSFER REVOKE CONTROL (`rights::ALL`, 11 bits). Each kind holds only the rights in `Kind::valid`.
- Rights can only be reduced: `rights::derive(have, want, need)` returns `want` only when it is a subset of `have` and `have` holds `need` (DUP for HANDLE_DUP, TRANSFER for an IPC transfer). REVOKE is always dropped, so only the creator of an SHM object can revoke its copies. A revoked copy answers `EREVOKED` until it is closed.
- Grant = HANDLE_DUP with fewer rights, then a transfer in an IPC message. A transfer moves the handle: the sender loses it.
- An SVC_CONNECT endpoint carries `rights::CONNECT` (SEND | DUP). The kernel grants a service only where the app's manifest names it (deny by default).

## Copy-in and copy-out structs (`kobj`)

- `IpcDesc`, 44 bytes, all u32: send_ptr, send_len (≤ MSG_MAX), recv_ptr, recv_cap, send_handle, send_rights, reply (the in-words), then out_len, out_handle, out_badge, out_reply (the out-words). The kernel decodes only the in-words and writes back only the out-words. A non-zero send_rights without a handle is refused, and so is an undefined right bit.
- `ProcInfo`, 32 bytes: pid, parent, abi, core u8, 3 zero bytes, name[16] (UTF-8, NUL-padded).
- `MemInfo`, 32 bytes: heap_start, brk, heap_limit, stack_reserve, shm_mapped, shm_quota, psram_free, and a reserved 0.

## Service messages (`wire`, `msg`, `svc`)

- Wire rules: little endian, no padding, fixed widths. A string is a u16 length followed by UTF-8 without NUL. A bool is exactly 0 or 1. Enums and flag words refuse undefined values, and trailing bytes are refused. This means exactly one encoding per value.
- Header (16 bytes): service u16, version u8, kind u8 (request 1, reply 2, event 3), op u16, len u16, txn u32, status i32. A message is exactly header + len bytes, and at most `MSG_MAX` = 256 bytes, which is today's bounce buffer. An error reply has status in [-4095, -1] and an empty payload. Events carry txn 0.
- Each service has its own protocol `VERSION`. A server answers a version it does not speak with ENOTSUP (`WireError::Version`; a malformed message is EPROTO). Ops are numbered from 1 per service, a reply carries its request's op, and numbers are never reused.
- Services (`svc::id`): **system** 1 (log, sysinfo, health, setting get/set, power, update status/ops, C6, net and radio status), **proc** 2 (spawn, wait, kill), **fs** 3 (open, close, read, write, seek, stat, readdir, mkdir, rename, remove, statfs, card status), **gfx** 4 (display info, surface create/release, damage, present), **input** 5 (focus and unfocus requests; key, focus-gained and focus-lost events).
- Bulk data goes through shared memory, not messages: a gfx surface's pixels come as an SHM handle with SURFACE_CREATE's reply. fs moves at most `IO_MAX` = 224 bytes inline per call, and paths are at most `PATH_MAX` = 116 bytes so that RENAME's two paths fit in one message.
- Status messages carry state and numbers only: no address, MAC, SSID or key.

## Open questions for wave 2 (kernel dispatch)

1. **Version check:** `kcore::image::validate` should call `version::accepts` instead of testing equality. `apps/app.ld.in` hard-codes `LONG(1)`; it should be generated from `ABI_VERSION`, or a check should fail on drift.
2. **Message size:** 256 bytes fits the current bounce buffer. Is a 116-byte path limit enough for SD apps (#711)? If not, MSG_MAX and the bounce buffer must grow together.
3. **Copy-in permission:** `user_range_ok` accepts text for reads. Should a copy-out target be data-only (writable) and a copy-in source text-or-data?
4. **Handle table:** add kind and rights per entry. Raise PER_APP = 4 (an app with fs, gfx, input, a notification and a timer needs more), and decide whether SLOTS stays 40.
5. **Notification bit width:** 24 bits keep the result non-negative. Is that enough, or should EVENT_WAIT copy out instead?
6. **The badge:** `IpcDesc::out_badge` needs a kernel-assigned id per connection. Should it be the pid, or a per-endpoint counter (which survives pid reuse)?
7. **Service routing across cores:** services run on core 0 and apps on core 1, so IPC_CALL to a service becomes an OP_SYS-style forward. Does one call in flight per process (#619) still hold for IPC?
8. **The manifest format** behind SVC_CONNECT's deny-by-default, and which apps count as system apps for POWER, UPDATE and SETTING_SET.
9. **Input event delivery:** a connection carries SEND only (`rights::CONNECT`), so the input service cannot push events on it. The proposal is that FOCUS transfers an endpoint of the app's own (the app keeps RECV), and the service sends events there.
