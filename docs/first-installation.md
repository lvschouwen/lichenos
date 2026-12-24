# The first installation (#984)

What `install/` of a release (`tools/release.py`) does to a badge, and why. The owner's steps are in `docs/guide.md`; this is
for whoever changes them. Read from the code; the rows marked *bench* still have to be seen on a badge.

## What is written

| Flash | File | Why |
|---|---|---|
| all 16 MiB | erased first | see below |
| 0x2000 | `stage.bin` | the boot stage, with the release keys in it (`docs/update-trust.md`) |
| 0x8000 | `partition-table.bin` | written completely, like the stage |
| 0x10000 | `kernel.bin` | the kernel, in slot a |
| 0x410000 | `c6.bundle` | the full C6 image, 4 MiB into slot a (`layout::SLOT_C6_OFFSET`) |
| 0xCD0000 | `c6rec.bin` | the small C6 recovery image |

There is no bootstate record after this: the stage finds one valid kernel, in slot a, and starts it.

## Why the whole flash is erased

Bytes of other firmware, or of an older Lichen, are not harmless everywhere:

- **bootstate** (0x9000): a valid record of an older Lichen can start the old kernel that still lies in slot b.
- **sysdata** (0xC10000): foreign bytes can make the store for secrets answer `Full` for good. A settings area that was wiped
  whole reads as a fresh badge; one that is half foreign reads as damaged, and that means airplane mode (`docs/sysdata.md`).
- For rsvboot, crash and the flash from 0xD50000 up no reader was found that trusts foreign bytes.

## The first start with a foreign C6

1. The C6 does not answer as the kernel's own pair, so the kernel writes `c6rec` over the C6's ROM loader (`docs/c6-boot.md`).
   The C6 drives the backlight, so the screen can be dark until its new software runs. *Bench: how long.*
2. On `c6rec` there is no Wi-Fi and no LoRa. The kernel then looks for the full image, in this order: the tail of its own slot,
   `/sys/c6/<fw_id>.c6img`, `/update/c6.bundle`. A source that is missing or does not belong to this kernel is passed over.
3. After a first installation the first source is there, so this needs no card.

If no source fits, Status says so in plain words, and Settings does not offer Wi-Fi or LoRa.

An update writes the tail of the slot it fills too (#989, `docs/c6-boot.md`), so after it the first source is there as well.
If that copy could not be made the update goes on without it; the second and third source remain.

## The card as people have it

| Card | Home | Settings, Storage |
|---|---|---|
| none | "No SD card: insert one to add apps" | "No card" |
| FAT, from a shop | "SD card ready" | "Ready"; nothing says that apps need a prepared card (#985) |
| exFAT | "SD card not readable: Settings, Storage" | "Other layout" |

Nothing is ever formatted without being asked. Preparing a card is a choice in Settings, Storage, and a card with something on it
needs the word ERASE.

## The way back

A copy of all 16 MiB, made before the installation, written back at 0. The original firmware compares the files for its C6
with what the C6 runs and puts its own back at its start. *Bench: once.* The copy can hold Wi-Fi passwords.

## A badge that already runs Lichen

| It has | Do |
|---|---|
| an older flash layout | the first installation, as for other firmware |
| this layout, and a stage without the release keys | write only the new stage, then update from the card; settings stay |
| the same, and a kernel from before #886 | the stage, then the new kernel over the cable into the running slot, once |

The new stage also starts older kernels. Only `lichen-bench` writes a stage alone (`write-region 0x2000 <stage slice>
--boot-region`); the guide does not offer it.

## Before a release

The release keys in `boot/boot-esp32p4/release-keys.txt` are the owner's and empty today. A stage built without them installs and
runs, and takes no update; `RELEASE.md` in the folder says so. That is enough to test the guide up to its update, not for a release.
