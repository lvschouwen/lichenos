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

## Keys and rotation
The kernel holds two trusted public keys (`TRUSTED_KEYS` in `kernel/src/p4up/cold.rs`); the manifest's key id picks the
one that must verify it, so the old and the new key are both accepted during a rotation, and a kernel drops one by
emptying its slot. An empty slot (`None`) verifies nothing.
- Slot 0: the release key. A **placeholder** (None) until the owner generates the pair offline and replaces it. The
  private half never enters the repository or a build host.
- Slot 1: the development key, compiled only into `sys-dev` images. Its private seed lives outside the repository
  (the owner's and the bench's); a production image has no key in slot 1.

Keys are a kernel constant, not yet in the P4 stage's read-only flash as the decision intended; moving them is a follow-up.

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
   the C6 image's is computed as it streams and a mismatch fails the install's result, so TRIAL is never set.

## Known limits (for the reviewer)
- A validly signed manifest followed by wrong C6 image bytes still erases the inactive C6 slot before the stream hash can
  fail (the image is streamed, not staged); it never becomes the pair's TRIAL.
- The sys-dev `c6up sd|usb` words start a C6 install without a manifest (bench recovery); they exist only in sys-dev images.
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
- Publishers are the user's: `TrustStore` (up to 8 keys, add and remove, `LTRS` file for the system place or the card).
  The kernel's firmware keys are constants and the user cannot add one.
- A package grants nothing: capabilities come from the ELF's own manifest (format 1) cut to the SD ceiling, and the
  signed package name must equal the ELF manifest's (`Verified::check_elf_name`).
- The package manifest is a separate format from the ELF's (the kernel's manifest decoder and its users are
  unchanged: ABI append-only). Open: the install path (#640) calling `apppkg::verify`, the store's file and its console or UI words.

## Review notes (security review of 1e490e1d..7dc6611e)
- The signature check refuses a non-canonical S and low-order keys (KATs in `updsig/tests.rs`).
- A retried or reordered block of the C6 image poisons its hash (`StreamCheck`): the install fails and TRIAL is not set.
- `check_update_images.py` fails the gate when a non-sys-dev image holds the development key bytes.
- `apppkg::verify` also loads the ELF as the installer would (`elf::load_installed`) and compares its manifest name with
  the signed one; `verify_signature` is the signature-and-hash part alone (the packer's self-check).
- A trust store on the card lets whoever holds the card choose the publishers the badge trusts. That is the intent
  (the user manages publishers) and it is why a package grants no capability: an SD app stays under the SD ceiling
  whoever signed it. The store never decides firmware trust.
- Keys in the P4 stage's read-only flash instead of a kernel constant stay deferred until slot 0 is filled; so does revisiting
  the erase-before-hash behaviour of the C6 image before network ingress.

## Installing a signed app package (#640, #875): the dev console
On a `sys-dev` image the publisher trust store is the console's: `pkg list`, `pkg add <64 hex>` (an Ed25519 public key),
`pkg remove <16 hex>` (the publisher id `lichen-pack publisher-id` prints) and `pkg clear`. The store is in memory (until
reboot). `fs put /apps/<id>/app.pkg` (an upload of `lichen-pack package`'s output) is then checked at `fs commit`: the signature
of a trusted publisher, the ELF hash, the ABI, and the signed name equal to `<id>` (`apppkg::install_span`); a refusal is named
(`pkg_unknown_publisher`, `pkg_sig_bad`, `pkg_name`, `pkg_hash`, `pkg_too_new`, `pkg_format`) and nothing reaches the card. What
is written is the ELF, as `/apps/<id>/app.elf`, after the launch's own admission (place, window, manifest, name). An unsigned
`fs put /apps/<id>/app.elf` still works on a sys-dev image (the development badge); the released OS has no `fs` words, and its
updater installs through `apppkg::verify` only. Not done: the store on the card or in a system place (the user's choice), and a
UI to manage it.
