# Lichen OS

> **Retired line (2026-12-08, #776).** This branch is the archived C/ESP-IDF/LVGL Lichen OS v2 (tag `v2-final`).
> Active development moved to the Rust Lichen OS on `main` of
> [lvschouwen/lichenos](https://github.com/lvschouwen/lichenos). This branch takes no new work.

Lichen OS is a new operating system for the WHY2025 camp badge, replacing the badge's original BadgeVMS. It turns
the badge into a standalone
[MeshCore](https://github.com/meshcore-dev/MeshCore) messenger, with Wi-Fi, a home screen and settings around it.

Like a lichen, which is a fungus and an alga living as one, the badge has two chips that work as one:

- **ESP32-P4 (Lichen):** screen, keyboard, storage, the apps and all the UI. One plain ESP-IDF 6.1 application.
- **ESP32-C6 (radio coprocessor):** Wi-Fi and BLE through [ESP-Hosted](https://github.com/espressif/esp-hosted-mcu),
  plus our LoRa service for the SX1262. It has no application logic. The P4 flashes it at boot when its image
  changes.

Apps are built in: **MeshCore** (the first app), Clock (a Swiss railway style station clock), Settings and About Lichen. You can't download apps. More on the design
in [docs/architecture.md](docs/architecture.md) and [docs/shell-design.md](docs/shell-design.md).

On the badge it's simply called Lichen. It started as a fork of
[BadgeVMS](https://codeberg.org/Peetz0r/why2025-badge-firmware-meshcore), the badge's original OS, and replaced it
completely. A few files still come from BadgeVMS, see [Acknowledgements](#acknowledgements).

## What you need

- A WHY2025 badge.
- **Two bodge wires to the LoRa module.** The schematic draws an Ra-01 (SX1276), but an Ai-Thinker RA-01SH (SX1262)
  is fitted, and its DIO1 and BUSY pads are not routed. Without the wires the radio answers over SPI, but MeshCore's
  radio init fails.

  | RA-01SH pad | Signal | ESP32-C6-WROOM-1 module pin | C6 GPIO |
  |---|---|---|---|
  | 6 | DIO1 | 5 | GPIO5 |
  | 10 | BUSY | 12 | GPIO11 |

  Count pads from the RA-01SH datasheet, not the KiCad symbol. Module pin 12 is GPIO11; GPIO12 is pin 13 (USB D-).
  Check the neighbours for bridges: module pins 4 and 6 (LoRa NSS, SCK) and 13. Background and a photo:
  <https://wiki.why2025.org/Project:Meshtastic_on_the_WHY2025_badge>.
- **An external 868 MHz antenna before any transmit.** The stock antenna is poorly matched at 868 MHz (SWR about 1.7
  even after tuning), and MeshCore transmits at up to 22 dBm.
- To build: Linux, [ESP-IDF 6.1](https://docs.espressif.com/projects/esp-idf/en/v6.1/esp32p4/get-started/index.html),
  CMake, Ninja and a host C/C++ compiler with the zlib headers (for the host tests; `zlib1g-dev` on Debian/Ubuntu).

## Build

Lichen needs ESP-IDF 6.1, pinned to the `release/v6.1` branch at `c112a7898c` (v6.1.1-673, #588: SDMMC and PSRAM fixes
after the v6.1.1 tag), with Lichen's PSRAM patches applied. Keep that checkout next to your usual one and point
`BADGE_IDF_PATH` at it:

```
git clone --recurse-submodules https://github.com/lvschouwen/lichenos-why2025-badge.git
git -C ~/esp/esp-idf fetch origin release/v6.1
git -C ~/esp/esp-idf worktree add --detach ~/esp/esp-idf-v6.1-head c112a7898c
(cd ~/esp/esp-idf-v6.1-head && git submodule update --init --recursive && ./install.sh esp32p4,esp32c6)
(. ~/esp/esp-idf-v6.1-head/export.sh && python -m pip install esptool==5.7.0)
for p in 0001-esp32p4-psram-120mhz 0003-esp32p4-psram-runtime-80-120 0004-esp32p4-psram-hex-refresh-4x; do
    git -C ~/esp/esp-idf-v6.1-head apply "$PWD/tools/idf-patches/$p.patch"
done
BADGE_IDF_PATH=~/esp/esp-idf-v6.1-head ./firmware/build.sh build
```

The patches add a 120 MHz PSRAM clock (the IDF's own choices are 80 and 200), the boot-time choice between 80 and 120
MHz, and the 4x PSRAM refresh; see `tools/idf-patches/` for why and the license note. Apply them in that order (0002
is an unused alternative to 0001). `build.sh` refuses to build without 0001, 0003 and 0004 while `sdkconfig.defaults` asks
for them.

`firmware/build.sh build` runs the host tests (`host_tests/`), builds the C6 image (`c6/`), puts it on Lichen's
storage drive together with `firmware/lora.toml`, and builds the P4 image into `firmware/build/`. Any other arguments go
to `idf.py`. A `sdkconfig` older than its `sdkconfig.defaults` is regenerated (the old one is kept as
`sdkconfig.old`). The version name comes from `git describe` at configure time, so run
`./firmware/build.sh reconfigure build` after a commit.

If you cloned without `--recurse-submodules`, run `git submodule update --init --recursive`.

## Install and update

The first install goes over USB. `tools/badge.sh` drives a badge that is plugged into another machine reachable over
SSH (see [Flashing through a remote USB host](#flashing-through-a-remote-usb-host)):

```
tools/badge.sh backup <port>                  # full flash dump into ~/badge-backups: do this first
tools/badge.sh flash-fw <port> --wipe-storage # first install: bootloader, partitions, Lichen, assets and storage
tools/badge.sh flash-fw <port>                # later USB updates: keeps /storage
```

Pass `--wipe-storage` only on the first install: it rewrites `/storage`, and with it MeshCore's identity, contacts
and channels. Without it `flash-fw` leaves `/storage` alone (`--no-storage` is still accepted as the old name).
A badge whose `/storage` is still FAT (firmware before #300) moves to LittleFS once by USB with
`flash-fw <port> --storage-image <img>`: see "Flash drive" in `docs/architecture.md`.

After that, update over Wi-Fi (the update server runs whenever Wi-Fi is up and Settings › Updates over Wi-Fi is on,
`fw ota on|off`; Settings › Close updates after, or `fw ota auto <minutes|off>`, closes it that long after boot or after
switching it on, for that boot only, default never; put the token from `fw token` in
`~/.config/why2025-badge/ota-token`; the token crosses the LAN in clear, so after a shared network `fw token new` at
the USB console makes a new one, in effect after the next reboot, #456):

```
tools/badge.sh ota-firmware <ip>                       # firmware/build/badge_fw.bin, then reboot
tools/badge.sh ota-file <ip> <file> FLASH0:<name>      # one file into /storage
tools/badge.sh ota-assets <ip>                         # firmware/build/assets.bin (fonts), then reboot
tools/badge.sh ota-c6 <ip> [dir]                       # C6 bundle (default firmware/storage_staging/c6), then reboot
tools/badge.sh ota-info <ip>                           # the version the badge runs
```

`ota-c6` checks that the six C6 files agree (each `.md5` against its `.bin`), sends every `.bin` right before its
`.md5` (the badge refuses a pair that disagrees), reboots only after all six arrived and waits for Wi-Fi. Use it when
`c6/` changed; the next boot reflashes the C6. If it stops half way the badge was not rebooted: run it again.

The tool first asks the badge to prepare (`POST /prepare`: MeshCore and the other apps stop and free their memory),
then pushes the image. The badge shows **Updating Lichen** with progress and reboots by itself. A new image runs on
trial and marks itself valid once the screen and the C6 link are up. If it crashes or never gets there, the next reset
goes back to the previous image, and home says "Update failed, back on <version>". Uploads are checked against a
SHA-256 before they replace anything. The token travels as plain HTTP, so only use this on a network you trust.

**Back to stock BadgeVMS:** `tools/badge.sh restore <port> <backup> --yes` writes your backup back (USB).

Partitions (16 MB flash, `firmware/partitions.csv`):

| Partition | Offset | Size | Holds |
|---|---|---|---|
| `ota_0`, `ota_1` | 0x20000, 0x420000 | 4 MB each | the two firmware slots |
| `coredump` | 0x820000 | 128 KB | the last crash |
| `assets` | 0x840000 | 3 MB | read-only files such as fonts, packed from `firmware/assets/` by `tools/pack_assets.py` and read into PSRAM at boot, never memory-mapped (#31) |
| `storage` | 0xB40000 | 4.75 MB | LittleFS (#300, power-loss safe), mounted at `/storage`: the C6 image, settings files, MeshCore's data |

Assets are separate from the firmware: `flash-fw` writes them, and over Wi-Fi `ota-assets` replaces them (checked before
anything is erased, then read back). If they are missing or damaged, Lichen logs it and falls back to its built-in
fonts; `fw assets` shows their state.

## Using the badge

- **Boot:** the Lichen logo, the start-up steps, version and uptime. A step that fails is named.
- **First run:** a welcome screen, then a Wi-Fi scan to join a network (skippable). It shows once (`fw setup reset`
  shows it again after a reboot).
- **Home:** one tile per app with a line or two of live text, e.g. MeshCore's unread count and node count. A switch in
  Settings turns the tiles into a grid of icons.
- **Status bar:** local time (`~14:05` in amber while it only comes from mesh contacts, `--:--` when the badge has no
  time: it has no backup battery, so a power-off loses it), Wi-Fi bars and the LoRa radio state: red only for a fault
  (a saved network not joined, the radio down, MeshCore wanted but not running), amber while joining or starting, dim
  when switched off (no network saved, MeshCore stopped by choice).
- **Settings:** Wi-Fi (scan, join; a new network is tried first and the badge goes back to the old one if it doesn't
  connect), Display (brightness, screen timeout: dim after 1 min, off after 5 min; a clock screensaver while dimmed, on by default: a Swiss railway style station clock or a seven-segment one; an optional pocket lock, unlocked by holding Esc + Backspace, no PIN; home layout), Time (set date & time by hand, time zone with the Netherlands as the
  default, where the time came from), About Lichen, and one page per app that has settings. SNTP still wins over a
  time set by hand; `fw clock set <ISO8601>` and `fw clock sync` do the same from the console.
- **Power:** a home tile (also Settings > Power) with Restart and Power off, each confirmed with Enter. Both save
  first (MeshCore contacts and history, notifications, SD card unmounted). Power off switches the screen, the C6 and the
  P4 off; on battery the charger then cuts the power after about 32 s (the IP5306 decides that, not Lichen), and the
  power button starts the badge again. On USB power the charger never cuts: unplug, then press the power button.
  `fw poweroff` does the same from the console.
- **Settings > MeshCore:** Start at boot (on by default; off leaves the LoRa radio unclaimed, the status bar's LoRa dim,
  and the MeshCore tile says "Not running / Enter to start": Enter starts it); Start/Stop MeshCore; name; Region &
  radio (presets such as Netherlands, the default, plus Custom: frequency,
  bandwidth, SF, CR and, under Advanced, TX power); Channels (add a name with a base64 key or `#hashtag`, remove one;
  Public stays); Send advert; node id, radio, TX power and MeshCore version. The first time the MeshCore app opens it
  asks for a name and a region.
- **MeshCore app:** opens on its own grid of tiles (Chat, Contacts, Repeaters, Heard, Advertise, Settings) with badges
  (unread, contacts, repeaters, last heard, last advert). Arrows move, Enter opens, Esc goes back to the grid and from
  there to Lichen home.
- **Keyboard:** arrows and Enter move and select, Esc goes back one screen (blocked while a firmware update runs),
  Tab moves between rows, Backspace edits text.

MeshCore keeps its files in `/storage/meshcore` (identity, made on first boot; contacts; channels), so they survive
reboots and firmware updates. Limits: 1000 contacts, 40 channels (Public included), 256 queued messages. The screen and
`fw msgs` show the last 200 messages, which are kept in memory only. The clock comes from SNTP once Wi-Fi is up;
adverts sent before that carry a wrong timestamp. Text uses Lichen's own fonts from the assets partition (Latin, Cyrillic, Greek, monochrome emoji; regenerate with
`tools/make_fonts.py`); a character none of them has shows as a box.

The LoRa settings Lichen starts with are in `/storage/lora.toml` (`frequency_mhz`, `bandwidth_khz`,
`spreading_factor`, `coding_rate`, `sync_word`, `preamble`); the default is the Dutch MeshCore preset, 869.618 MHz,
62.5 kHz, SF7, CR 4/5.

## Screenshots

```
tools/badge.sh screenshot <ip> [out.png]    # default: a private (mode 700) temp dir; prints the path
```

While the badge is on Wi-Fi it renders the active screen, the status bar and the update banner (LVGL's snapshot, upright,
720x720) and sends it as a BMP, which the tool turns into a PNG (needs python3-pil). It needs the update token like
every other Wi-Fi command and is never logged. The screen can show private messages and contacts: keep the files out
of the repo and out of issues. A busy UI answers 503 (try again); during a firmware update it answers 409.

## Log and console over Wi-Fi

```
tools/badge.sh log <ip> [--follow]     # the badge's log since boot; --follow polls every second
tools/badge.sh fw <ip> <command...>    # e.g. fw 192.0.2.7 mem, fw 192.0.2.7 ui, fw 192.0.2.7 keys send down enter
```

The badge keeps every log line and every console reply in a 96 KB ring in PSRAM (`GET /log?since=<seq>`: lines with a
sequence number and uptime; the answer's `X-Next-Seq` header is the number to ask for next, `X-Log-Missed` counts lines
that were dropped from the ring before you asked). `POST /console` runs one `fw` command line (at most 511
characters; the USB console takes 95) like the USB console would and returns its output; commands that restart the badge (`fw reboot`, `fw slot
other`, a C6 reflash) answer first. Both need the update token like every other Wi-Fi command, and the log and console
output can show node names and messages, so treat them like screenshots. Not in the log: lines printed by ROM code
(panics, the display underrun note, the bootloader), plain `printf` output (`fw crash dump`, the C6 flasher's progress)
and anything before `app_main`; `fw token` never enters it. Control characters and invalid UTF-8 in the log are shown as `?`, and `badge.sh` strips terminal control codes from what it prints. `fw keys on` writes every key the screen receives into the log (typed text included; it skips password fields, but treat the log as sensitive while it is on). When the ring is busy a line can be dropped; the next stored line then reads `(N log lines lost)`. The console answers 409 during a firmware update. To
switch the Wi-Fi console off, disable `OTA_WIFI_CONSOLE` (menuconfig, "Lichen Wi-Fi update server"; the log stays).

## Console and crashes

The serial console (115200 baud) takes `fw <command>` lines, e.g. `tools/badge.sh console <port> "fw help"`:

- Wi-Fi and device: `fw wifi [on | off | scan | reconnect | stats | ps [none | min] | tx <8-80> | bw 20|40 | proto n|ax | <ssid> <password> | --clear]` (`ps`: power save, off by default; `stats`, `tx` (0.25 dBm units), `bw` and `proto`: link tests, not saved, #146), `fw net`, `fw token [new]` (`new`: USB console only), `fw mem` (heaps,
  what each app holds, task stacks, per-task core and CPU %), `fw tasks` (every task with its owner app, #181), `fw slot [other]`, `fw assets`, `fw reboot`, `fw bl <display> <keyboard>`,
  `fw idle [test <s>]` (screen timeout; `test` fakes s seconds without a key), `fw screensaver [on|off|test [analog|digital]]`, `fw lock [on|off|now|unlock]` (#75; the station clock style #119).
- Sensors: `fw sensors` (BMI270 accel and gyro, BME690 temperature, humidity, pressure and gas, P4 die temperature),
  `fw sensors raw` (chip ids, status registers, counters), `fw sensors start|stop`, `fw i2c scan`. The BME690's gas
  heater (300 C for 100 ms each second) and the badge's own warmth make its temperature read somewhat above the room
  and humidity somewhat below; menuconfig "Lichen sensors" can shorten the heater or switch it off (no gas reading).
- Battery safety (#10): `fw thermal` (readings per source, state, thresholds, last events), `fw thermal test warn|clear`,
  `fw thermal test shutdown YES` (really powers the badge off), `fw thermal seen reset`. See "Battery safety" below.
- LoRa and the C6: `fw lora [raw on|off]`, `fw c6log [ms]` (the C6's own console, up to 60 s), `fw c6 reflash`, `fw c6` (link state, recoveries), `fw c6 reattach` (re-attach the C6 now), `fw c6 reset [rom]` (pulse C6 EN to test the recovery; `rom` only with someone at the badge).
- MeshCore: `fw mesh` (identity, clock, packet counters; or why it is not running), `fw mesh start`, `fw mesh stop`,
  `fw mesh name <name>`, `fw mesh radio <preset | freq bw sf cr>
  [txdbm]`, `fw mesh pathhash [1|2|3]`, `fw contacts`, `fw msgs [n]`, `fw channels`, `fw channel add <name> <base64 key>` or `fw channel add #name`
  (hashtag channel: key = first 16 bytes of SHA-256 of the lowercased name, `#` included; a `#name` takes no other key,
  a private channel's name has no `#`, and a stored `#name` with another key is listed as such and sends nothing), `fw channel rm <index|name>`
  (a hashtag channel with or without its `#`), `fw channel show <index|name>` (key as hex and base64 and the
  `meshcore://channel/add` link, on the serial console only), `fw channel rename <index|name> <new name>` (the key
  stays), `fw contacts export [<12 hex>]` (MeshCore's `meshcore://<hex>` export of a contact, or of this badge),
  `fw contacts import <part>` ... `fw contacts import end` (the Wi-Fi console takes a whole link in one line; over
  USB paste it in parts of up to 79 characters; `cancel` drops it; existing contacts are never changed), `fw advert` (send a zero-hop advert now).
  `fw mesh chat open <#channel>` and `fw mesh chat close` (developer mode, not in a release image): open a channel's chat
  screen as Enter on its row would, and leave it as Esc would. Channels only (a contact, a DM or an unknown name is
  refused), only while MeshCore runs, and a channel off the badge's on-air allow list (`fw onair`) is refused too. It
  never fills the compose line and never sends (the line takes the focus as in a hand-opened chat). The host guard (`tools/onair_guard.sh`) treats the open like a send:
  only `#badgetest` or an allow-listed target.
- Crashes: every crash keeps a core dump and a log line. `fw crash` shows them, `fw crash dump` prints the dump,
  `fw crash clear` drops it. `tools/badge.sh crash <port> [elf]` fetches the dump and decodes it against the crashed
  image's ELF; `flash-fw` and `ota-firmware` keep the ELF in `~/badge-backups/elf` under its SHA-256 and version (one hardlinked copy; the newest `BADGE_ELF_KEEP`, default 20, images stay).
- Bench: `fw boot [fail <step>]`, `fw home layout tiles|grid`, `fw setup reset [mesh]`, `fw keys on|off|send <keys>` and
  `fw ui` (press keys and read the screen without looking at it; `keys send` (alias `keys press`) feeds the keys
  through the keyboard's own path, so they wake the screen and reach the hooks as typed ones; it takes `hold:<ms>`
  after a key (held up to 10 s, holds overlap for combos), `phys` (through the key lock as physical keys); `text:`
  takes only characters a badge key types (no UTF-8: the sequence is refused with `no key types 0x..`),
  `focus:<text>|` / `row:<text>|` `notfocus:<a;b>|` guards that stop the sequence before a wrong Enter, and `needlock`
  which refuses the keys unless the lock is on), `fw ui lock on [s]|off` (the badge's own keys off, "Keys locked: hold
  Esc 3 s" in the status bar; ends s seconds (default 60, max 600) after the last command, on Esc held 3 s or a
  restart, #190), `fw ui open <app id|name|home>` (an app as from its home tile), `fw uicheck` (walk every LVGL object now, #89), `fw crash test panic|wdt`.
  Developer mode only (refused with the developer-mode note while it is off, #421): `fw crash test`, `fw boot fail`, `fw thermal test|seen reset`, `fw psram` with an argument, `fw noscreen`, `fw stress` (except `status` and `stop`), `fw idle test`, `fw notify test`, `fw vib test`, `fw setup reset|done`, `fw sensors start|stop|boot on|off`; their status prints stay open.

## Flashing through a remote USB host

`tools/badge.sh` works on a badge plugged into another machine reachable over SSH (set its SSH name in
`~/.config/why2025-badge/host` or `BADGE_HOST`). That host needs `esptool` 5.7.0 (exactly, the version the build pins, #498) and `pyserial` in `~/badge-venv`. The script only touches Espressif
USB devices (vendor ID `303a`); a badge behind a generic USB-serial bridge such as a CH340 must be named explicitly with
`BADGE_EXTRA_PORTS=/dev/ttyUSB1`. Over a CH340, keep the baud rate at the default 460800 (`BADGE_BAUD`): 921600
corrupts reads. A full 16 MB backup takes about 7 minutes. Run `tools/badge.sh` without arguments for all commands.

## Repository layout

| Path | What |
|---|---|
| `firmware/` | Lichen, the P4 firmware (ESP-IDF project; components under `firmware/components/`) |
| `c6/` | The C6 image: ESP-Hosted 3.0 plus the LoRa service and backlight control |
| `shared/` | Code both chips and the host tests use: the LoRa protocol, the Arduino shim MeshCore runs on |
| `host_tests/` | Host tests for the pure logic (run by every build) |
| `tools/badge.sh` | Backup, flash, console, crash decoding and Wi-Fi updates |
| `meshcore/` | MeshCore (submodule: our fork, upstream releases plus badge commits) |
| `esp_hosted/` | ESP-Hosted MCU for the P4 (submodule: our fork, 3.0.10 plus an SDIO receive fix) |
| `third_party/` | rweather's Crypto and base64 (submodules), used by MeshCore; Bosch's BMI270 and BME69x SensorAPIs (submodules) |
| `docs/` | Architecture and shell design |

## Acknowledgements

Lichen stands on a lot of other people's work. Thank you!

| Project | Used for | License |
|---|---|---|
| [BadgeVMS](https://codeberg.org/Peetz0r/why2025-badge-firmware-meshcore) by HP van Braam and contributors (see [AUTHORS](AUTHORS), [THANKS](THANKS)), with Peter Hazenberg's MeshCore work | Where Lichen started: the C6 flasher glue, the keyboard tables, the console command splitter, the Wi-Fi update protocol | GPL-3.0 |
| [MeshCore](https://github.com/meshcore-dev/MeshCore) | The mesh protocol and the companion radio code the MeshCore app runs | MIT |
| [ed25519](https://github.com/orlp/ed25519) by Orson Peters (in MeshCore) | MeshCore's identity keys | Zlib |
| [ESP-Hosted MCU](https://github.com/espressif/esp-hosted-mcu) | Wi-Fi and BLE through the C6 | Apache-2.0 |
| [ESP-IDF](https://github.com/espressif/esp-idf) and Espressif's components (esp_lvgl_port, esp-serial-flasher, esp_wifi_remote, i2c_bus, USB host drivers) | The base of both firmwares | Apache-2.0 |
| [LVGL](https://github.com/lvgl/lvgl) 9.6 | The user interface (with the Montserrat font, OFL-1.1) | MIT |
| [DejaVu Sans](https://dejavu-fonts.github.io), [Noto Emoji](https://github.com/googlefonts/noto-emoji) | Glyphs merged into Lichen's fonts (Bitstream Vera license, OFL-1.1) | free font licenses |
| [RadioLib](https://github.com/jgromes/RadioLib) 8.0 | The SX1262 driver on the C6 | MIT |
| [rweather/arduinolibs](https://github.com/rweather/arduinolibs) Crypto | Ed25519, AES and SHA for MeshCore | MIT |
| [base64_arduino](https://github.com/Densaugeo/base64_arduino) | Base64 for MeshCore | MIT |
| [tomlc17](https://github.com/cktan/tomlc17) | Reading `lora.toml` | MIT |
| [BMI270 SensorAPI](https://github.com/boschsensortec/BMI270_SensorAPI), [BME69x SensorAPI](https://github.com/boschsensortec/BME69x_SensorAPI) (Bosch Sensortec) | The IMU and environment sensor drivers | BSD-3-Clause |
| esp_lcd_st7703 (Espressif) | The display panel driver | Apache-2.0 |
| [esp_tca8418](https://github.com/atanisoft/esp_tca8418) by Mike Dunston | The keyboard controller driver | BSD-2-Clause |

The WHY2025 badge team made the hardware. The LoRa bodge comes from the WHY2025 wiki page linked above.

The table names the main projects. ESP-IDF also brings in code from others (FreeRTOS, lwIP, TLSF, FatFs, protobuf-c,
Picolibc, wpa_supplicant and more), and LVGL brings in Marco Paland's printf and the Font Awesome symbols.
[THIRD_PARTY_LICENSES.txt](THIRD_PARTY_LICENSES.txt) lists everything linked into each image, with its license text.

## License

GPL-3.0, see [COPYING](COPYING), because Lichen started from BadgeVMS. The third-party code keeps its own license; all
of it is GPL-3.0-compatible.

The C6 image is the exception: it is a separate program on its own chip and links Espressif's binary-only Wi-Fi,
Bluetooth and PHY libraries, so our code in it (`c6/main`, `shared/lora`) is Apache-2.0, as each file's SPDX header
says.

Every released image ships with [THIRD_PARTY_LICENSES.txt](THIRD_PARTY_LICENSES.txt), because the MIT, BSD, Zlib, ISC and
OFL licenses ask for their notice in binary copies too. `tools/third_party_licenses.py` builds that file from the real
license files, and `firmware/build.sh` stops with an error when it no longer matches the dependencies. When you add
or enable a library (an LVGL decoder, say), add it to the list in the script and run it again.

## Battery safety (#10)

The badge runs on two **unprotected** 18650 cells in parallel behind an IP5306 charger/boost chip. The IP5306 here has
no I2C and no signal reaches the P4 or the C6, so Lichen cannot see cell voltage, current or charge state, and cannot
stop a short circuit or an overcharge (that is hardware only). What it can do is watch the temperature
(`firmware/components/lichen_shell/thermal.c`, rules in `thermal_rules.c`, host-tested):

- Every 5 s the BME690 (next to the cells; raw, uncorrected: the gas heater makes it read a few K warm, so it warns early) and the P4 die sensor are
  read. Board: warn at 50 C (clears under 45), switch off at 60 C or after a rise of 10 K within 60 s (from 40 C up).
  Die: warn 75, off 90, rise 20 K. Every decision needs two polls in a row. The C6's temperature is not on the C6 link.
- Warn: "HOT" in the status bar, a notice, a full-screen warning once, backlight to the minimum, Wi-Fi and LoRa off (switched back on when the warning clears).
- Shutdown: a notice, then Power off (#65): the IP5306 cuts the cells about 32 s later.
- A missing or implausible sensor is ignored while another answers; with none for 60 s the badge reports that heat is
  not watched, but never switches itself off for that.
- Settings > Battery says all this on the badge; a one-time notice shows at first boot after this firmware.

Advice: power from USB or a power bank, never charge unattended, use protected cells or an inline protection board where
the holders allow, keep metal off the battery contacts.

Optional hardware path (not required, not built): a divider from +BATT (for example 100k/100k, so 4.2 V reads 2.1 V) to a
free P4 ADC pin, with a 100 nF capacitor, would give real voltage readings and a low-voltage cut-off later. Check
which P4 ADC pins the carrier leaves free before choosing one.
