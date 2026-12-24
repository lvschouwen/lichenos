# Lichen OS

An operating system for the WHY2025 badge, written from scratch in Rust. The badge has two processors, and Lichen runs on
both: the ESP32-P4 has the kernel, the system services and the apps, the ESP32-C6 is the radio (Wi-Fi and LoRa). MeshCore, the
messenger for LoRa, is an app on top.

**Status: before the first release.** What this page describes runs on the badge today; the checklist of the first release,
[#724](https://github.com/lvschouwen/lichenos/issues/724), says what is still open. There are no files to download yet; what you
will do with them, and how the badge is used, is in the guide for its owner, [`docs/guide.md`](docs/guide.md).

<p>
  <img src="docs/img/home.png" width="360" alt="Home: six large coloured cards named Apps, Status, Settings, Updater, Wi-Fi and Files">
  <img src="docs/img/settings.png" width="360" alt="Settings: a list of rows with their values, from Screen brightness to Date and time">
</p>

## What it does

- **Home and eight core apps**: Apps, Status, Settings, Updater, Wi-Fi, Files, Logs and Notices. Everything works with the
  keyboard, in a dark and a light look. They live in the badge's own flash.
- **Apps from the SD card**, each in a process of its own that sees its own memory and its own folder and nothing else. A
  package is signed by its maker; the badge asks before it trusts a new one, shows what an app may use, and asks again when a
  newer version wants more. An app that crashes or never lets go ends alone. One app can go on in the background and send a
  notice.
- **Network**: Wi-Fi with a list of known networks, IPv4 and IPv6 side by side, TCP, UDP and DNS for apps, and the time.
- **LoRa**: one radio for all apps, and every app has its own share of the airtime.
- **Storage**: one part of the card is the system's and survives a power cut in the middle of a write (LittleFS), the other is
  an ordinary FAT volume for exchanging files with a computer.
- **Updates** for both processors together, signed, into the half of the flash that is not in use. A new version that does not
  come up well is left again without anybody's help.
- **Sensors**: temperature, air pressure and humidity.

Not there yet: Bluetooth (its radio side runs in a test image only), sound (the service runs, but the amplifier stays off as
long as nobody has tried it on a badge with a loudspeaker) and the vibration motor.

## How it is built

- The kernel is small and runs in RISC-V machine mode. Apps **and** services run in user mode, each behind the processor's
  memory protection, in the external RAM. Files, graphics, network, sound and random numbers are such services: one that fails
  is started again while the rest goes on ([`docs/adr-001-system-services.md`](docs/adr-001-system-services.md)).
- What runs on the badge is Rust without the standard library and without ESP-IDF, with a few lines of assembly. One part comes
  in binary form: Espressif's radio libraries for Wi-Fi, which the C6's firmware links through `esp-radio`.
- It is written for this badge. There is no layer for other hardware that nobody has.
- Logic that needs no hardware lives in crates of its own and is tested on the computer, much of it with random input and with
  power cuts at every step. What only the hardware can show is measured on the badge, and the issues say so.

## Try it, change it

You need `rustup` (the toolchain is pinned in `rust-toolchain.toml`), Python 3 and, for the emulator, `qemu-system-riscv32`.

```sh
./build.sh qemu-virt run       # the kernel, its isolation tests and the test apps in the emulator
./build.sh esp32p4 prod        # the image for the badge, in target/lichen/esp32p4/
./check.sh --affected          # the checks for what you changed
./check.sh                     # all of them; main only moves to a commit that has passed this
```

**Write an app** in a directory of your own, outside this repository:

```sh
sdk/new-app.sh ~/work/myapp myapp
cd ~/work/myapp && cargo build --release
```

[`docs/sdk.md`](docs/sdk.md) goes on from there: windows, keys, files, network, LoRa, notices, sound, packaging and signing.

## Where is what

| Directory | What |
|---|---|
| `kernel/`, `kcore/` | the kernel, and its logic without hardware |
| `abi/` | the contract between apps and system: calls, services, manifest ([`docs/abi.md`](docs/abi.md)) |
| `apps/` | the system services (`*-svc`) and the test apps |
| `coreapps/` | Home and the core apps |
| `sdk/` | the kit for apps, its examples, and the tool that packs and signs them |
| `fs/`, `net/`, `gfx/`, `ui/`, `audio/`, `rng/`, `bt/`, `meshcore-proto/` | the libraries behind the services and the apps |
| `link/`, `linkhost/` | the protocol between the two processors, and the P4's end of it |
| `platform/esp32p4/` | the badge's hardware, register by register |
| `boot/`, `c6/` | the boot stages of both processors, and the C6's firmware |
| `bench/`, `tools/`, `perf/` | the bench tool for a badge on a cable, the checks, and the speed targets |
| `probe-*`, `perflab/` | small images that answered a question about the hardware |
| `third_party/littlefs/` | LittleFS (BSD-3-Clause), used by the file service |

`boot/`, `c6/`, `sdk/`, `coreapps/` and `bench/` are Cargo workspaces of their own, each with a `check.sh`.

**Images.** `prod` is the only one that is released. The others carry test code or a console for the bench: `check` (test rows
that the badge runs by itself), `sys-dev-prod` (production plus console words), and more for a single question; `build.sh`
describes each. The build id is the commit, with `-dirty` for uncommitted changes. To compare two builds byte by byte, give both
the same id: `LICHEN_PIN_BUILD_ID=pinned00 ./build.sh esp32p4 prod`.

## More to read

- [`docs/guide.md`](docs/guide.md): install Lichen, set it up, add apps, update it, get a badge back that does not start
- [`docs/first-installation.md`](docs/first-installation.md): what the files of a release do to a badge; `tools/release.py`
  makes them
- [`docs/v3-engineering-policy.md`](docs/v3-engineering-policy.md): what counts here, and in which order
- [`docs/v3-memory-map.md`](docs/v3-memory-map.md), [`docs/psram-architecture.md`](docs/psram-architecture.md),
  [`docs/c6-memory.md`](docs/c6-memory.md): the memory of both processors
- [`docs/c6-boot.md`](docs/c6-boot.md): how the P4 installs and repairs the C6's firmware
- [`docs/update-trust.md`](docs/update-trust.md), [`docs/release-key.md`](docs/release-key.md): who may sign what
- [`docs/sysdata.md`](docs/sysdata.md): settings and what survives a restart
- [`docs/acceptance.md`](docs/acceptance.md): the run that a release has to pass
- [`docs/ui-standard.md`](docs/ui-standard.md): the rules for every screen

There is no CI service: the checks run on the developer's computer, and a push hook refuses a commit that has not passed them.

## The name

A lichen is two different organisms that live together as one. That fits a badge with two processors that work as a single
system, and it stays a good picture for small, separate parts that depend on each other.

## Earlier versions and licence

The firmware before this one (v1, BadgeVMS, and v2, both in C on ESP-IDF) is kept on the branches `legacy/v1` and `legacy/v2`
and is no longer developed. None of its code is in here; two tables of facts about the hardware are, `NOTICE` names them.

Apache-2.0 (`LICENSE`, `NOTICE`). `THIRD_PARTY_NOTICES.txt` has the licences of everything that is linked into the images; it is
generated (`tools/gen_notices.py`), checked with every commit, and `tools/release.py` puts it into every release.
