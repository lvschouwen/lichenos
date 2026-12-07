# C6 Rust kernel: design

Status: **approved by the owner, 2026-12-06** (#642). It overrides the #606 recommendation (keep IDF on the C6), now that v2 is retired. Roadmap home: M7 (#636, #637, #638) under the v3 roadmap epic #642. The first C6 flash is combined with the queued P4 work in one badge session after C1 (#642).

> **Superseded in part by the owner directive of 2026-12-07 (full text and the restructured plan on #642).**
> - The C6 has **one firmware slot**. Decision 3 below (C6 A/B over the link) is cancelled.
> - The P4 owns C6 install, compatibility check and recovery, in the prod OS, through the ROM loader only (#734).
> - Each P4 kernel slot carries its own paired C6 bundle.
> - Install order: boot sector erased first and written last, and the C6 is never released onto an unverified image.
> - Boot check: link HELLO, then the UART ID line, then ROM MD5s. Recovery attempts are bounded.
> - **No temporary C/IDF firmware:** step C1's reference slave (#723) is cancelled. The P4 link is proven against host fakes, golden vectors and an esp_hosted transport interop check, then end to end against our Rust slave (#736).
> - Targets: C6 160 MHz, flash QIO 80 MHz (never a silent fallback), SDIO 50 MHz 4-bit. Memory layout and diagnostics are designed from the start (#735).
> - Decision 7's 8 MB backup was dropped on 12-07 (no backups).

## Intent

The owner wants the whole badge on Lichen's own Rust codebase: the P4 already runs the v3 kernel from flash (#616), and the ESP32-C6 is next. Today the C6 runs the v2-era IDF image from `c6/`: FreeRTOS, esp_hosted (SDIO slave), RadioLib for the SX1262, and the backlight PWM. That image stays the working reference until the Rust C6 replaces it.

Why it matters: one language, one toolchain and one set of review rules for the whole badge, and a C6 that we understand line by line, so it can be the radio's last line of defence even against a compromised P4 (#638).

## Goals

1. A Rust C6 image: our own small kernel (no IDF, no FreeRTOS), with Wi-Fi, Bluetooth LE and LoRa working.
2. Our own P4 <-> C6 link protocol over the existing SDIO wiring, with a version and capability handshake. Both ends are ours, so esp_hosted compatibility is dropped (this rewrites #636's "esp_hosted-compatible framing").
3. The C6 enforces radio policy by itself (#638, #606 §5.5): a region table (the P4 sends only a region id), an airtime budget per sub-band, a host-loss policy (stop TX, refuse SEND until a fresh handshake), a sequence or nonce on config and send, caps on Wi-Fi country and TX power, Bluetooth off unless the handshake enables it.
4. The C6 boots from our boot stage (the boot-core crate behind a C6 chip implementation, as #638 asks), with A/B images and a fallback.
5. The P4 can always recover the C6: flash, verify and restore, including a known-good image, using only the P4 (owner 2026-12-06: no separate USB path to the C6).
6. The backlight works from the C6's first instruction we control, as it does today.

## Non-goals

- A TCP/IP stack or a Bluetooth host stack on the C6 (approach 2, rejected below).
- 802.15.4 (Thread/Zigbee): later, if wanted (#172 idea).
- C6 secure boot or flash encryption: a later owner decision. Never an eFuse write without the owner's explicit permission.
- One kernel binary for both chips (approach 3, rejected).

## Anti-goals (a failure even if it works)

- A badge that can end up dark and unrecoverable: every C6 write path needs a tested way back.
- Any transmission outside the policy, or outside the on-air rules (#badgetest only; the Netherlands preset; fixed radio values pinned by tests).
- Both ends of the link new at the same time (no way to tell which side is wrong).
- A C6 that trusts whatever the P4 sends.

## Constraints and facts

- **Access:** the flash host sees only the P4 (CH340 on the left USB-C). The C6's own USB-C is not connected and stays that way (owner). The P4 controls the C6: GPIO12 -> C6 EN (also resets the TCA8418 keyboard chip), GPIO13 -> C6 GPIO9 (strap), GPIO14 -> C6 GPIO0, plus a UART to the C6 ROM loader. v2 flashed the C6 this way.
- **Backlight:** the C6 drives both backlights (display GPIO15, keyboard GPIO10). R16 is not fitted, so the screen is dark whenever the C6 is in reset or in its ROM loader (about 40 s per reflash in v2). Both pins must default to off until set. Today the IDF image lights the display at 30 % as its first action (`prod/display.rs:255`).
- **Link wiring:** SDIO on C6 GPIO18-23; interrupt line on GPIO14 -> C6 GPIO0 as above.
- **LoRa:** Ra-01SH (SX1262), no TCXO, on C6 GPIO1 RESET, 2 MISO, 3 TXEN, 4 NSS, 6 SCK, 7 MOSI, 11 BUSY, 5 DIO1. External antenna. Fixed MeshCore values: 869.618 MHz, 62.5 kHz, SF7, CR5, sync 0x12, preamble 16, 22 dBm max. RadioLib 8 moved 15 of 24 presets by +19 frf steps: pin every preset by test. A config arriving mid-transmit cut the transmit short (#414): config is refused or queued while TX runs.
- **Wi-Fi lessons (v2):** setting TX power on the C6 made one in three scans come back empty while reporting success (#512); the Wi-Fi driver must be driven from one context only.
- **C6:** one RISC-V HP core (160 MHz, `riscv32imac`), 512 KB HP SRAM, 16 KB LP SRAM, LP core. The Wi-Fi/BLE blobs need a scheduler with priorities and a sizeable part of the RAM.
- **Licences:** `c6/` and `shared/lora/` are Apache-2.0; no GPL or BadgeVMS code there. esp-hal and esp-radio are MIT/Apache-2.0; the radio blobs are Espressif binaries, as in today's image.
- **Upstream state (re-checked 2026-12-06):**
  - esp-hal 1.2.3 (MIT OR Apache-2.0).
  - esp-radio is still beta: 1.0.0-beta.1 is the latest unyanked release, because beta.2 was yanked. It needs `esp-hal/unstable`. There is an MSRV discrepancy: crates.io lists 1.95, while main's Cargo.toml says 1.100.
  - C6 Wi-Fi, BT and 802.15.4 are marked partial, tracked in esp-hal #6788, #6750 and #6763.
  - BLE is exposed as HCI through `bt-hci`. trouble-host 0.8 (MIT/Apache) is a host option for the P4.
  - esp-radio drives the blobs without FreeRTOS through `esp-radio-rtos-driver` 0.4.2. We implement `SchedulerImplementation`: task create with a priority and a stack, yield (also from an ISR), sleep, and `now` in microseconds on the timer's clock. With its `ipc-implementations` feature we get the queue, semaphore and timer traits ready-made.
  - The blobs create their own tasks with FreeRTOS-style priorities; how many is unverified (needs a `task_create` trace on a running build). Plan for priority preemption.
  - SX1262: lora-phy (MIT OR Apache-2.0, embedded-hal-async; last crates.io release 3.0.1 from 2024, main active) or our own driver; RadioLib's preset shifts are a warning to pin every register value by test either way.
  - The blob licence terms (esp-rs/esp-wireless-drivers-3rdparty, Espressif prebuilt libs) must be read and recorded per `.claude/rules/licences.md` before the first Wi-Fi/BLE image; today's IDF image already ships the same class of blobs.
  - SDIO slave: absent on esp-hal main. Draft PR esp-hal #6859 (C6 SDIO slave DMA, one descriptor per direction, tested only P4 host to C6 at up to 40 MHz, partly AI-written, unreviewed) is a reference for the registers, not a dependency.

## Approaches

1. **Thin C6, radio front end (chosen by the owner, 2026-12-06).** The C6 runs our kernel, the Wi-Fi/BLE blobs through esp-radio, our SX1262 driver, the radio policy and the backlight. It passes raw Ethernet frames, Bluetooth HCI and LoRa packets over our link. The IP stack, the Bluetooth host and MeshCore run on the P4 as isolated processes. All the policy #638 wants sits at the radio level, where the C6 sees it; parsing of anything that comes off the internet happens where v3 can isolate it; the C6's RAM stays free for the blobs. Cost: the P4 handles every packet (power: a later offload, #631).
2. **Thick C6, network appliance.** The C6 also runs TCP/IP and the BLE host; the P4 gets sockets. Less P4 work, but tight C6 RAM, internet-facing parsing on the chip with the weakest isolation, and a second platform to maintain.
3. **One kernel on both chips.** Rejected: the blobs need a priority-thread scheduler, the P4 kernel is a process model with PMP isolation. Shared crates instead (below).

## Design (decided parts)

**Shared crates** (no_std, host-tested, used by both chips):
- `boot-core`: the existing stage core, with a C6 chip implementation (`FlashRead`, `Console`, watchdog tick).
- a link protocol crate: framing, channels (control, Wi-Fi frames, HCI, LoRa, backlight, diag), version and capability handshake, credit-based flow control, sequence numbers.
- a radio policy crate: region table, airtime budget, host-loss state machine, preset table with the pinned values. This replaces the C `shared/lora` policy; it is ported, not reinvented, and its tests carry over.

**C6 image:** our kernel (threads with priorities, preemption from a timer, implements esp-radio's scheduler traits), the SDIO slave driver, the SX1262 driver, the backlight PWM, a watchdog, and a small diag path (over the link, and a fallback line on the UART the P4 reads).

**P4 side:** the SDIO host driver and link service (#636), a C6 flasher and recovery service, the network service (IP stack) and a BLE host service as isolated processes (#637), MeshCore on top later (#639).

**Order** (each step proven on the badge before the next):
1. **C0, recovery first.** P4 kernel: C6 flasher over the ROM loader (strap + EN + UART), read-back verify, a full backup of the C6 flash, and a restore drill of today's IDF image. Nothing else starts before this round trip passes.
2. ~~(superseded 12-07, see banner)~~ **C1, link from the P4 side.** The link protocol crate plus the P4 SDIO host, proven against a small temporary C reference slave in the IDF C6 image that speaks our protocol over IDF's SDIO slave driver. It is deleted after C3.
3. **C2, C6 kernel skeleton.** The C6 boots through our stage, lights the backlight, feeds its watchdog, answers diag, and handles host loss. No radio yet.
4. ~~(superseded 12-07: no reference slave to replace)~~ **C3, our SDIO slave.** The Rust slave replaces the reference slave; the link passes the same tests.
5. **C4, LoRa.** RX-only first (pinned presets, rx counts against #badgetest traffic). Then the policy port with its tests, then TX, to #badgetest only.
6. **C5, Wi-Fi.** Frames over the link to the P4 network service; the C6 caps country and TX power.
7. **C6, Bluetooth.** HCI over the link to the P4 host; off by default, enabled only through the handshake.
8. **C7, soak and retire.** A soak of the full Rust badge, then the IDF `c6/` image retires (owner decision at that point).

## Left to the builder

- Crate layout and names; where the C6 kernel lives in the v3 tree.
- The kernel's scheduler internals, within esp-radio's traits.
- SX1262 driver: our own or an existing crate (licence and quality decide; Apache-2.0 compatible only).
- IP stack choice on the P4 (smoltcp or embassy-net) and BLE host choice.
- Link frame sizes, credit counts and channel numbering.
- Bench tooling details for C0, under the same lock and recovery rules as the P4 tools.

## Owner decisions after the builder check (2026-12-06)

1. **Threat model: P4 apps and services.** The C6 checks every request (limits, sequence numbers, a minimum interval on config changes) and refuses anything out of policy, so no app or service on the P4 can misuse the radios. The P4 kernel is trusted; the C6 flasher is kernel-only, behind a capability. A compromised P4 kernel is out of scope until C6 secure boot, which would need an eFuse burn and the owner's explicit permission. #638's acceptance test proves refusal against a hostile P4 *process*.
2. **Regions: every region behind the MeshCore presets**, not only EU868. This is new work, not a port: v2 never built a region table (shared/lora has only the config limits, the 8 s SEND ceiling and `lora_tx_admit`). Each region's power, duty cycle and airtime limits need an authoritative source (ETSI EN 300 220 for EU, FCC part 15.247 for US 915, and so on), cited in the table and pinned by tests. The research is its own step before C4's TX.
3. ~~(cancelled 12-07: single C6 slot, P4-owned ROM-loader install, #734)~~ **C6 updates over the link, A/B.** The running C6 writes its inactive slot with an image the P4 sends, verifies it and switches; the boot stage falls back on failure (the same bootstate and crash-loop rules as the P4, boot-core `writer` on the C6 kernel). There is no dark screen. The P4's ROM-loader flasher stays as the recovery path only. This adds an image channel to the link protocol and a flash writer to the C6 kernel.

## Builder's calls (settled in main, open to the owner's correction)

4. **P4 services in this plan are minimal proofs.** For Wi-Fi, a P4 process gets DHCP and answers a ping over the link. For BLE, an HCI reset and a scan. The full network and BLE services stay in #637 and #639.
5. **Wi-Fi control:**
   - The Wi-Fi supplicant runs in the blob on the C6. The control channel carries scan, connect and disconnect.
   - Credentials live on the P4 only and go to the C6 at each connect; the C6 never persists them.
   - Station mode only. The policy refuses AP mode, promiscuous mode and raw 802.11.
6. **Risk spike before C2 is built out:** our scheduler behind esp-radio's traits joins Wi-Fi on the badge C6, with the SDIO slave active, at 160 MHz.
   - If the spike fails, pin an esp-radio git revision and patch it (upstreaming the fix).
   - If our scheduler is the problem, run upstream esp-rtos as an interim scheduler.
   - The IDF image stays in service until the spike passes.
   - Wi-Fi + BLE coexistence is required for C6, but one radio at a time is acceptable up to then.
7. ~~(backup dropped 12-07; c6img role replaced by the paired bundle per kernel slot, #734)~~ **Backup location:** the full 8 MB C6 flash backup is a one-time archive kept on the bench host, made through the P4. The P4's `c6img` partition (2 MB) holds a known-good C6 image for recovery, so goal 5 means "restore a working C6 image using only the P4". C6 images must fit 2 MB; the C6 layout is sized to match.

Correction to the design above: the radio policy crate is new work (decision 2). Only the config limits, the SEND ceiling and `lora_tx_admit` are ported from `shared/lora`.
