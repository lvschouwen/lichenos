# Update trust (#866, WP1 #861)

Integrity hashes are not authentication. An update (P4 slot image, C6 image, C6 stage) is accepted only when an
Ed25519 signature over a manifest verifies; the manifest names the SHA-256 of every image the update writes.
The check is `lichen_kcore::updsig` (pure, host-tested; `ed25519-compact` 2.6, MIT, no_std, with its `opt_size`
feature: without it the verify path inlines to about 800 KB). The transport (card, USB, later the network) never
decides trust.

## Manifest
Fixed 124 bytes, little-endian, no trailing bytes: magic `LSUM`, format 1, key id, link major (u16), version (u32),
min-version (u32), then length (u32) + SHA-256 for the P4 slot image, the C6 image (the bundle's kernel part) and the
C6 stage. The 64-byte signature covers `Domain::Firmware.tag() || manifest`, the manifest bytes exactly as received (`sigdomain`: the tag is why an app-package signature is never a firmware signature). `tools/sign_update.py` builds and signs one.
A release is signed on a machine without a network, in three steps (#886): `sign_update.py --prepare` writes the 124 bytes,
`release_key.py sign` shows what they say and signs them, `sign_update.py --attach` checks the signature and the images.
Both steps of `sign_update.py` refuse a release for an empty key slot, one that refuses its own signing key, and a P4 image
without the C6 manifest of exactly the signed C6 images.

## Keys and rotation
Two public release keys live in the P4 boot stage, in flash that no app and no update can write (#886): the kernel's flash
driver opens only bootstate, sysdata places and the armed kernel slot, and a host test pins that no armed slot opens a
byte below 0x9000. A key comes with a stage, and a stage comes over a cable.
- **The record**: 80 bytes at flash 0x2020, the first in the stage's first segment (boot-core `fwkeys`: magic, format, a
  filled bit per slot, two keys, CRC). The stage's build makes it from `boot/boot-esp32p4/release-keys.txt`, which the owner
  fills in. Both slots are **empty** today. The stage itself never uses it, and BootInfo does not carry it.
- **The kernel** (`take_verified` in `kernel/src/p4up/cold.rs`, `updsig::trusted`) reads the record from flash at every check
  of a manifest and keeps nothing. No record (an older stage), a bad CRC, a filled slot of zeros, one key twice, or a
  key that is no usable curve point: no key at all, `sig_unknown_key`. A failed read: `keys_read`. Nothing is erased either
  way. An older kernel on a new stage has no release key of its own and refuses too.
- **The manifest's key id** picks the slot that must verify it, so both keys are accepted at any time.
- **Refused keys**: `REFUSED_KEYS` in `kernel/src/p4up/cold.rs`, empty today, lists whole public keys. A stage key on it
  counts as an empty slot. So an update signed with the other key retires a leaked one without a cable. The list only takes
  trust away. A third key needs a new stage.
- **The development key** is compiled only into `sys-dev` images, where it takes slot 1 in place of the stage's second key,
  whatever the list says. Its seed is outside the repository; a production image does not have the key.
- **The gate** (`tools/check_update_images.py`, also from `boot/check.sh`) prints each slot as EMPTY or with its fingerprint. It
  fails on the development key, one key twice, zeros, a key of small order or no curve point in a slot, a fingerprint of
  another key, a packed stage that does not hold the keys of the file at that place, and a list that refuses every key of
  the stage. It prints the fingerprint of each refused key and its slot, or that it is in none (no error: an old key stays
  on the list after a new stage replaced it).

The private half never enters the repository or a build host. How the owner makes, copies, uses and replaces a key:
`docs/release-key.md` (`tools/release_key.py`).

## Versions (anti-rollback)
`INSTALLED_VERSION` (same file) is `updsig::IMAGE_VERSION`, the running image's version, raised by hand with each release (no
monotonic version existed: the build id `fw-<sha>` is not ordered). The image carries it as a version record (tag, the
version, its complement; `kernel/src/p4up.rs`), `sign_update.py` reads the version to sign out of the `--p4` image
(`--version` only checks it), `p4up` compares the signed version with the record of the written image
(`sig_version`, header erased), and `tools/check_update_images.py` (in `check.sh`) checks each updater image carries exactly
one record equal to the constant. Without this, an image compiled as 1 and signed as 5 would accept any older manifest. An update is refused when `version < installed`
(`sig_rollback`) or `installed < min_version` (`sig_too_old`: the release demands an intermediate step). The owner-held
dev override for a deliberate downgrade is not implemented; a sys-dev image built with a lower constant does it on the bench.

## Order of checks (console words `p4up put|verify|clear`, then `p4up sd|usb`)
1. `put` gathers the manifest and signature in lines of at most 40 bytes (`tools/sign_update.py --hex` writes them);
   `verify` checks the signature, then the version rules. Nothing is trusted before the signature.
2. `p4up sd|usb` refuses without a verified manifest (`no_manifest`) before the writer and before the flash driver's
   arm: no erase. The old unauthenticated `p4up expect` is gone.
3. The slot's read-back must hash to the signed length and SHA-256 before sector 0 (the header) is programmed; the
   image's own C6 manifest link major must equal the signed one (`sig_link_major`).
4. The C6 stage's signed hash is checked from the bundle's first window before the install's first erase (`sig_hash`);
   the C6 image's from a read of the whole kernel part before the first erase too (#938, `cold::check`): a mismatch
   ends the install with nothing erased, so TRIAL is never set.

## Known limits (for the reviewer)
- A refused key counts from the moment the image with the list runs. The other slot still holds the older image, and a
  fallback to it trusts the leaked key again until the next update.
- Whoever controls the build machine while the stage is made or written can put their own keys in it, and `boot/check.sh` on
  that machine cannot show it. Only a comparison of `stage-slice.bin` with a build of the same commit on a second machine
  does (same folder and user name: the images contain paths).
- A signed C6 install reads its kernel part twice (the check before the erase, then the stream); bytes that change on
  the card between the two fail the stream's CRC or the ROM's MD5 after the erase, and never become the pair's TRIAL.
  The signed SHA-256 covers the first read only; the second is held by CRC-32 and the ROM's MD5 against the C6 manifest
  inside the signed P4 image. Getting other bytes past both needs an MD5 second preimage: accepted (review-938b L2).
- The sys-dev `c6up sd|usb` words start a C6 install without a manifest (bench recovery); they exist only in the sys-dev-net image (#909; the p4up update words are in sys-dev-prod).
- App packages (#516) need an app-scoped key policy: a separate issue.

## App packages (#875): a separate authority
`app.pkg` = package manifest (format 3: publisher id, the publisher's 32-byte key (its hash is the id), min ABI, ELF length and SHA-256, name, version, title, icon) ||
64-byte signature || ELF; `kcore::apppkg`, built by `lichen-pack package <app.elf> <app.bin> --seed-file F --title T -o app.pkg`
(`lichen-pack publisher-id --seed-file F` prints the id and public key for a trust store).
- Format 3 (#864) replaces format 2; no image accepts both. The signature is checked under the key the package carries
  (`apppkg::signed`), before any trust question; trust follows the full key (`Signed::trusted_by`), never the id alone.
- Signature domain `lichen/app-pkg/v1`; firmware is `lichen/fw-update/v1`. Key types differ too (`PublisherKey`,
  `FirmwareKey`), and no function takes both. Tests: a publisher key's signature is no firmware manifest, a firmware-domain
  signature is no package, a firmware-only key publishes nothing.
- Publishers are the owner's, confirmed at the badge (option A, #864, below): `TrustStore` (up to 8 keys). The firmware
  keys come from the boot stage, and nothing on the badge can add one.
- A package grants nothing: capabilities come from the ELF's own manifest (format 1) cut to the SD ceiling, and the
  signed package name must equal the ELF manifest's (`Verified::check_elf_name`).
- The package manifest is a separate format from the ELF's (the kernel's manifest decoder and its users are
  unchanged: ABI append-only). The install (`kcore::instjob`, #864) checks the signature with `apppkg::signed`, plans with
  `kcore::appinstall` and asks the trust store itself; `apppkg::verify`, the same in one call, serves the tests.

## Review notes (security review of 1e490e1d..7dc6611e)
- The signature check refuses a non-canonical S and low-order keys (KATs in `updsig/tests.rs`).
- A retried or reordered block of the C6 image poisons its hash (`StreamCheck`): the install fails and TRIAL is not set.
- `check_update_images.py` fails the gate when a non-sys-dev image holds the development key bytes. What it checks of the
  release keys is under "Keys and rotation".
- `apppkg::verify` also loads the ELF as the installer would (`elf::load_installed`) and compares its manifest name with
  the signed one; `verify_signature` is the signature-and-hash part alone (the packer's self-check).
- (Superseded 2026-12-18.) The store used to live on the card, so the card holder chose the publishers. It does not:
  the store is in the kernel's own settings keys (below) and nothing read from the card can add to it. A package still
  grants no capability: an SD app stays under the SD ceiling whoever signed it. The store never decides firmware trust.
- Settled since: the release keys are in the P4 stage's read-only flash (#886, above), and the C6 image is hashed before the
  first erase (#938, "Order of checks").

## Publisher trust, option A (#864, owner decisions 2026-12-17 and 2026-12-18)
A publisher is trusted only by an explicit confirmation on the badge. Never automatically: not at install, not by a
package's own claim, not from the card. No publisher key is built into any image, the owner's included.
- **Package format 3** carries the publisher's 32-byte key (its SHA-256 prefix is the id; a package whose id is not its
  key's hash does not decode). The signature is checked under that key first, so an invalid package is refused with a
  reason and never offered for confirmation. Format 2 is refused.
- **Order** (`kcore::instjob`): signature, then every refusal that needs no trust (name, ABI, ELF admission, version
  floor, publisher rule), then the question, then the writes. The owner is never asked about an install that would be
  refused anyway. The question names the publisher id, the title (the publisher's own claim, not verified), the version
  and the capabilities the app is granted.
- **Rights (#968, owner decision 2026-12-23)**: trusting a publisher is not allowing whatever their packages ask for.
  A package from a trusted publisher asks before the first write when the app is not installed (all its rights and
  memory, "nothing extra" when it has neither) and when an update gets a right, a service, or more heap or graphics memory
  than the installed record has (only what is new). The services told are those that give something without a
  capability: LoRa frames, the sensors, the network's addresses (that one not beside the network right). The same or
  less installs without a question. What is compared is what would be granted (after the SD ceiling; the heap as the
  block it gets, 1 MiB for any grant that stays in place) with what the record says was granted; a removed app is a new
  one, and a damaged record refuses the install as before (`pkg_rec_bad`). The question is answered as the trust
  question is and changes nothing in the store; a publisher revoked while it is open, or before the card has been read
  again, installs nothing (`publisher_revoked`). An unknown publisher gets one question, which shows all rights and
  memory. The title is shown as one line without control or invisible characters, and for an unknown publisher as
  what the app calls itself. The number of handles and the CPU share are not shown and ask nothing: fixed limits hold
  for them. An app copied to the card by hand has no install and is never asked about.
- **The answer** is a fresh Enter press (down and up, both after the question was posted) from the keyboard matrix,
  while the process that started the install holds the input focus, within 30 s. Any other key or silence cancels
  (`not_confirmed`). Only the kernel's own key scan (`prod::pkginstall::on_key`) can answer, and the press
  that says no reaches no app; no system op, console word,
  app or network path exists that confirms or adds a publisher (`tools/test_publisher_trust_paths.py` and the system
  service's test pin it). A key press from a dev image's injected keys (`sys-dev`) stands in for the finger on the bench;
  a production image ignores injected keys here.
- **Where the package is** (#985): `/packages/<id>.pkg` on the FAT part of the card, which a computer can write, and only
  when there is no such file `/apps/<id>/app.pkg` on the system volume (the dev console's place, and what its upload
  installs). A file that is there and does not read ends the install; the other place is not tried for it. The name of the
  file has to be the name in the package (`pkg_name`). The file is never changed or deleted.
- **Same bytes**: the package's SHA-256 and the installed record are taken at the question. At the confirm the held
  bytes must still match (`staging_changed` otherwise, and a just-added key is taken back out; `staging_lost` when the
  hold is gone, `staging_unstable` when two reads of the held bytes differ). Before the first write the kernel reads the
  record and the package from the card again and both must be what was asked about (`record_changed`,
  `package_changed`: a swapped card, a rewritten file). That second read is of the same path as the first.
- **Persistence**: the store is saved in the settings log under the kernel-only keys `kernel.pub.0`..`kernel.pub.7` (one
  key each). `SETTING_GET` answers ENOENT for them and `SETTING_SET` EROFS, whatever the caller holds. A save that fails
  at the confirm means no install and no trust (`save_failed`).
- **Revoke** (Settings or the apps page, `PUBLISHER_REVOKE`, needs `cap::SETTINGS_WRITE`): removes the key and saves; a
  failed save leaves the publisher trusted and says so (EIO). Installed apps keep launching (the launch gate checks the
  record and the ELF's hash, as before). Updates of an app from that publisher are refused until the publisher is
  confirmed again: the next package from it is unknown, so the question is asked again.
- **The dev console** (`sys-dev` images only; check.sh keeps its symbols and texts out of every other image): `pkg add
  <64 hex>` trusts a key without a press, in memory, until reboot. It is an explicit console command on a development
  badge and is not the production path; production has no such word.

## Installing a signed app package from the dev console (#640, #875)
On a `sys-dev` image the publisher trust store is the console's: `pkg list`, `pkg add <64 hex>` (an Ed25519 public key),
`pkg remove <16 hex>` (the publisher id `lichen-pack publisher-id` prints) and `pkg clear`. The store is in memory (until
reboot). `fs put /apps/<id>/app.pkg` (an upload of `lichen-pack package`'s output) is then checked at `fs commit`: the signature
of a trusted publisher, the ELF hash, the ABI, and the signed name equal to `<id>` (`apppkg::install_span`); a refusal is named
(`pkg_unknown_publisher`, `pkg_sig_bad`, `pkg_name`, `pkg_hash`, `pkg_too_new`, `pkg_format`; and for the ELF inside: `pkg_unknown_cap` (its manifest asks for a capability this kernel does not define, a package newer than the OS), `pkg_elf_manifest` (its manifest is refused for another reason), `pkg_elf` (no manifest to read)) and nothing reaches the card. What
is written is the ELF, as `/apps/<id>/app.elf`, after the launch's own admission (place, window, manifest, name). An unsigned
`fs put /apps/<id>/app.elf` still works on a sys-dev image (the development badge); the released OS has no `fs` words, and installs
through the production job above.
