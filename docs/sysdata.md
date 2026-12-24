# sysdata and the system service (#757)

## The sysdata sector map

`sysdata` is the 256 KB partition at 0xC10000 (boot-core `layout::SYSDATA`), sixty-four 4 KB sectors. One map owns it
(`kcore/src/sysdata.rs`): each owner gets a place, every place is a redundant sector pair, and the flash driver's write
guard (`platform/esp32p4/src/flash.rs`, `write_allowed`) opens exactly the writable places and nothing else of the
partition. A range across two places is refused even when both are writable.

| sectors | offset in sysdata | place        | writable | owner                                                        |
|---------|-------------------|--------------|----------|--------------------------------------------------------------|
| 0, 1    | 0x0000..0x2000    | `C6_INSTALL` | yes      | the C6 install record (#734, `kcore/src/c6mgr/record.rs`)    |
| 2, 3    | 0x2000..0x4000    | `SETTINGS`   | yes      | the settings log (#757, `kcore/src/settings.rs`)             |
| 4, 5    | 0x4000..0x6000    | `CRASH_LOG`  | no       | reserved for the crash record should it ever move to flash   |
| 6, 7    | 0x6000..0x8000    | `WIFI_KEY`   | yes      | the device key of the saved Wi-Fi networks (#863, `kcore/src/wifistore.rs`) |
| 8, 9    | 0x8000..0xA000    | `WIFI_NETS`  | yes      | the saved Wi-Fi networks, ChaCha20-Poly1305 sealed (#863)    |
| 10, 11  | 0xA000..0xC000    | free         | no       | closed until an issue gives them an owner (#886 asks)        |
| 12, 13  | 0xC000..0xE000    | `SECRETS`    | yes      | the persisted app secrets, sealed (#772, `kcore/src/secretstore.rs`) |
| 14, 15  | 0xE000..0x10000   | `SECRETS_KEY` | yes     | the device key for them and the pins (#772)                  |
| 16, 17  | 0x10000..0x12000  | `SECRET_PINS` | yes     | the card app images the kernel vouches for, sealed (#772, `kcore/src/secretvault.rs`) |
| 18..63  | 0x12000..0x40000  | free         | no       | closed until an issue gives them an owner                    |

The crash record itself is unchanged: two LP_STORE words (`kcore/src/crash.rs`). The separate `crash` partition
(0xC50000) stays write-disabled. A kernel user's base is `layout::SYSDATA.offset + <place>.offset()`.

## The settings log

`SETTINGS` holds a CRC'd A/B log. The active sector is the one whose header (magic `LSET`, seq, version, CRC) is
valid with the higher seq. A SET appends a record (klen, vlen, key, value, CRC32) to it. When the record doesn't fit
or the tail isn't clean, the SET compacts instead: it erases the other sector, copies the live records and the new
one (each read back), and writes the new header last. A power cut therefore leaves either the old sector in force or
the new one complete. A torn append fails its CRC, which ends the scan, and the next SET compacts past it. The host
tests cut the power at every erase and every 16-byte program step, in both byte orders, and check that every key
reads its last committed value or the one in flight, and that later SETs survive a reopen. When no header is valid any
more, the new log goes into the sector whose header is not the damaged one, so that a cut during that repair still reads
as damage and not as a fresh badge.

Keys are 1..=32 bytes of `[a-z0-9._-]`, values 0..=160 bytes. An empty value deletes the key. The store holds at most
32 live keys (`settings::KEYS`), and a live set larger than one sector is ENOSPC. RAM: a 256-byte index.

### Setting values (#825)

Values are ASCII decimal text, the same bytes the dev console's `setting set <key> <value>` writes; a flag is `0` or
`1`. A consumer takes anything else (not a number, out of range, empty or unset) as the default, so a bad write never
leaves a dark screen. The store is flash (sysdata), so every value survives a reboot without an SD card.

| key                   | value                     | default | consumer                                                      |
|-----------------------|---------------------------|---------|---------------------------------------------------------------|
| `display.brightness`  | percent, `0`..`100`       | `80`    | screen backlight; mapped onto the C6's 10..80 %, never off    |
| `display.timeout`     | seconds, `0` = never      | `60`    | screen dims for the last 10 s (at most half), then both lights off |
| `input.pocket_lock`   | `0` or `1`                | `0`     | the key that wakes a dark screen locks the badge; hold Esc and Backspace to unlock |
| `display.screensaver` | `0` or `1`                | `1`     | a clock covers an idle screen at the dim level (rule below); the next key ends it and does nothing else |
| `display.status_led`  | `0` or `1`                | `1`     | the blue LED (GPIO51): a short pulse every 3 s for unread notices, a fast blink while an update is written; dark in power-off and sleep |
| `ui.alerts`           | `0` or `1`                | `1`     | a new notice shows as a banner over the running app; it is in the Notices list either way (#953) |
| `ui.alert_text`       | `0` or `1`                | `1`     | the banner shows the title and text, or only the app's name   |
| `ui.alert_sound`      | `0` or `1`                | `1`     | a new notice comes with one short tone (#874), unless its app called it quiet, `ui.alerts` is off or the volume is 0; also with a dark or locked screen |
| `input.kbd_backlight` | `0` or `1`                | `0`     | keyboard light, 40 % when on                                  |
| `audio.volume`        | percent, `0`..`100`       | `50`    | the audio service (#874), when a sound starts and once a second while one plays. The level is the square: 50 is -12 dB, 10 is -40 dB; at 0 the output stays off |
| `radio.airplane`      | `0` or `1`                | `0`     | the radio switches (below): on, both radios are off           |
| `radio.wifi`          | `0` or `1`                | `1`     | the radio switches: off, Wi-Fi neither joins nor scans        |
| `radio.lora`          | `0` or `1`                | `1`     | the radio switches: off, LoRa neither receives nor sends      |
| other `radio.*`       | read-only                 |         | none yet                                                      |

The consumer is `kernel/src/prod/light.rs` over `kcore::backlight` (the images with the card driver): it reads its keys once at boot, hears every
accepted SET from the system service and logs each change of the wanted levels as
`kernel: backlight: screen=<n> keyboard=<n>`. The levels reach the PWM over the C6 link (the C6 drives both lights).

**The radio switches (#952).** Settings writes them (SETTINGS_WRITE, `0` or `1` only, anything else is EINVAL, so a
key cannot be deleted); every app may read them. Airplane mode wins over the single switches; switching it off gives
each radio back to its own switch, and Wi-Fi rejoins the saved network. LoRa off: the radio is not asked to receive,
queued frames are refused `Off`, and `TX` is ENODEV. Wi-Fi off: the station is told to leave, and join, scan and join
by name are ENODEV; the saved networks stay. The kernel reads the keys before the link session is first polled, so
neither radio is started first, and logs `radio: airplane=<on|off> wifi=<on|off> lora=<on|off>` (what each may do is
`wifi` and `lora`) at boot and at every change. **These keys fail towards off**, unlike the ones above: a stored value
that is neither `0` nor `1` turns its radio off (airplane mode on), and a settings store that cannot be read turns
both off; nothing is written then, the kernel logs `radio: settings unreadable, off until they read` and reads again
about once a second. **A damaged store is airplane mode** (#952): a record that no longer checks (the log ends there,
so an older value, or none, would count), or a sector header that is neither valid nor erased (two sectors that both
lack the magic were never this store's, that is a fresh badge, unless a record of the store stands right behind such a
header: then the magic itself was damaged, #955). The kernel reads the store afresh until two reads in a
row agree, then saves `radio.airplane=1` itself and logs `radio: settings damaged, airplane mode saved`. If it cannot
save, the radios stay off (`radio: settings damaged, airplane mode not saved`), it tries again after 1 s, 2 s and so on
up to once a minute, and every other SET saves airplane mode first or fails. The price: a power cut inside a write of
any setting can start the badge in airplane mode, one toggle undoes it. A key that was never set is the fresh
default, and a settings area wiped whole reads as that. A frame or JOIN already handed to the link leaves ahead of the
Off or LEAVE, and a frame the C6 already holds when LoRa is switched off is the C6's to drop.
Enforcement against a hostile P4 or across a lost link is #638.

**The clock screensaver (#948).** On unless `display.screensaver` is `0`. The clock comes on after half of
`display.timeout` without a key, but never before 30 s, at the dim level, and the screen goes off at the timeout as
before. When less than 10 s of clock would be left before that (timeouts under 40 s), there is no clock, only the dim
tail. With a timeout of never it comes on after 5 min and stays. A screen that changes 5 or more times in 2 s (a
game, a video) counts as in use, and the clock never comes on under the pocket lock. The kernel raises Home, which
draws it (`SCREEN_STATE`), and logs `kernel: screensaver on` / `off`. The key press that ends it is dropped with its
release. Home then raises the app that was in front.

## The system service (service 1)

`kcore/src/systemsvc.rs` serves the `svc::system` protocol on the router, glued in `kernel/src/prod/system.rs`
(`SystemHub`, one static instance). Every request passes `manifest::permits` against the caller's kernel-attested
caps first. Core apps and SD apps use the same ABI and SDK (`lichen-sdk` `system::System`) and differ only in what
their origin grants:

- **SETTING_GET:** public keys (`svc::system::PUBLIC_KEYS`) are readable by anyone. Every other key is secret and
  needs SETTINGS_READ_SECRET. ENOENT for a key that is not set.
- **SETTING_SET:** needs SETTINGS_WRITE, which is outside the SD ceiling. `radio.*` keys are read-only for every
  caller (EROFS), except the three radio switches, which take `0` or `1` (EINVAL).
- **SYSINFO, HEALTH, C6_STATUS, LOG:** need no cap. SYSINFO names the booted slot; HEALTH counts the running processes and reports 0 where v3 has no reader yet (internal free,
  battery), and the C6 reports Off until the manager (#734) is wired into prod.
- **POWER:** needs POWER. Reboot is booked and carried out 300 ms after the reply. Power-off and sleep are ENOTSUP
  until #631 adds the hardware path.
- **RADIO_STATUS:** the LoRa radio (`Off` switched off or no link, `Idle` allowed with no listener, `Rx`, `Fault`), its
  frequency (0 unknown) and whether airplane mode is on; ENOTSUP in a kernel without the C6 manager.
- **UPDATE_STATUS, UPDATE:** ENOTSUP (after the cap check: UPDATE without the cap is EPERM).

## Bench: the `sys-dev` image

`./build.sh esp32p4 sys-dev` builds `kernel-sys-dev.bin`, which is prod plus two console commands. It's a dev image
and never the prod image; check.sh keeps its symbols and texts out of every other image:

    setting get <key> [caps=<hex>]          -> setting get key=<k> caps=<hex> value=<v>   | ... err=<errno>
    setting set <key> <value> [caps=<hex>]  -> setting set key=<k> caps=<hex> ok          | ... err=<errno>
    power off | power reboot                 -> power ok | power err
    key <key> [down|up|tap]                 -> key ok n=<edges>  | key err reason=<r>   (#844)
    keys <key> [<key> ...]  (up to 8 taps)  -> key ok n=<edges>  | key err reason=<r>

`key` injects key events into the input service as if from the keyboard, with origin Injected: they reach the focused
app and never a hand-only consumer. A key is a name (esc enter space left right up down tab backspace fn shift square
triangle cross circle cloud diamond), one `[a-z0-9]` character, or the chip's number as `k<1..80>`. The console prints
`sysdev: dev console follows` before `kernel ready` and `sysdev: console ready` once it reads the UART; lichen-bench's
`--send` and scenario sends wait for the second line (20 s at most) instead of a fixed delay. `sysdev: focus ready` follows
when Home first holds the keyboard focus (#848); a send list with `key`/`keys` waits for it too, and without it the run
writes nothing and flags a `pace until sysdev: focus ready timeout`.

Each command goes to the same service entry the router uses, from a synthetic connection holding `caps` (0 by default;
SETTINGS_WRITE is 0x4, SETTINGS_READ_SECRET 0x80). Prod proves the gate with a real app manifest (#634).
