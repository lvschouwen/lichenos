# App secrets (#772)

The secret service (id 14, `abi::svc::secret`, client `lichen_sdk::secret::Secret`) keeps an app's credentials. It runs in
the kernel as cold code (`kernel/src/prod/appsecrets.rs`), because only the kernel can say who is calling. The rules are
pure and host-tested: `kcore::secretsvc` (the request), `secrets` (session), `secretstore` (sealed flash), `secretvault`
(persisted secrets and pins).

## Rules

- **Namespace = app name + publisher id**, from the kernel's attestation of the caller, never from a message. An app
  reaches its own secrets only; a foreign key is `ENOENT`.
- **Capability `cap::APP_SECRETS`** (inside `SD_CEILING`: a card app may hold it) for every operation.
- **Who may persist.** A system app (its image is the flash's). A card app only if its running image is the one the kernel
  pinned when it installed the signed package: name, publisher id and ELF SHA-256, in internal flash. The record on the card
  is never asked. Anything else (put on the card by hand, or changed there) has its own session-only namespace under a
  publisher made of its hash, and `Persist::Persistent` is `ENOTSUP`.
- **Lifecycle.** An update by the same publisher moves the pin and keeps the secrets. Removing the app
  (the Apps page; also one whose record is damaged) and a system app's `Purge` wipe what the app kept and its pin; an
  instance still running gets `EPERM` from then on. An install of an app of that name from another publisher does the
  same to what the old one kept and to a copy of it that still runs. The access always ends first, then the stores change, and it stays ended when the flash fails (#896).
- **A pin that cannot be written** is tried a second time. If that fails too the app is installed but not vouched for: the
  Apps page says so (`PKG_STATUS`: `Done` with the reason `secret_pin`), and the same version may be installed again, as
  for any installed app with `APP_SECRETS` whose ELF no pin names (a card from another badge).
- **"Never kept" is only said when it is true (#896).** A copy the kernel does not vouch for gets `ENOTVOUCHED` from `Get`
  and `Delete` for a secret it has not when something is kept under its name, by any publisher: a name on the card is no
  secret, and nothing else is told. When the pin could not be read at the launch, `Get`, `Delete`, `Info` and a persistent
  put answer `EIO` until the next launch. Session secrets work in both cases.
- **Session secrets** live in a kernel PSRAM block until reboot; 8 per app, 32 in all.
- **Persisted secrets:** 8 per app, 12 in all; 12 pinned apps. Keys up to 32 bytes, values up to 192. A write erases both
  sectors of the pair once, so all apps together get 8 writes and then one every 10 minutes (`EAGAIN`): at most 144
  erases a day under apps that never stop, about two years to 100,000 cycles (a reboot refills the burst). Putting the
  value already there is free; an install's pin is not counted. Of those writes one card app has at most 4 at once and
  one every 20 minutes, and the card apps together leave 2 of the 8 to the system (#968).
- **No leaks:** values are wiped on overwrite, delete and purge; the secret service wipes its own copies and the request
  in the message buffer; nothing prints a name, a key or a value. A `Get` reply stays in the kernel's per-process message
  buffer (kernel memory only) until later messages of that process overwrite it.

## Storage

Three sysdata sector pairs (`lichen_kcore::sysdata`): `SECRETS`, `SECRETS_KEY` (32 bytes from the hardware noise source,
made at the first persisted write or pin) and `SECRET_PINS`. Each entry is one ChaCha20-Poly1305 message (its counter and
the store's domain as nonce), rewritten to the other sector with the header last and read back; then the old sector is
erased, so a deleted secret leaves no copy. Losing the key starts both stores empty under a new one.

## Threat model

This protects a copied or swapped SD card (nothing secret is on it, and a swapped app gets nothing) and one app from
another. It does not protect against someone who dumps the internal flash (the key is beside the entries), and someone
with the dev console can install an app, as they can flash the badge. There is no secure boot or eFuse-backed key on this
board and no eFuse is read or written; no claim of physical or tamper resistance is made.

## A card swapped or rewritten

There is no window between the check and the use. The kernel reads the ELF once into a kernel PSRAM block that no process
has mapped, lays out the image from those bytes and hashes those same bytes in one call on core 0, where the only writer
of that block also runs. The process runs from that copy; the card is not read for its code again.

Whoever can write the card **cannot** get an installed app's persisted secrets, or persist under its identity, without
the pinned ELF byte for byte: a changed or older ELF, or a forged `app.rec`, gets a session-only namespace of its own hash.

They **can**:

- run their own unsigned code under the app's name, with the card app capability ceiling and none of its secrets;
- delete or damage the app (its pin and secrets then stay until it is removed or installed again);
- read and change everything the app keeps in files (`/data/<id>` and the rest of the card), so an app keeps credentials
  in the secret service only, and treats its own files as untrusted input: a genuine app that mishandles a crafted file
  can be made to give away what it holds;
- delete `app.rec`, which carries the version floor. An older signed package of the same publisher can then be installed
  from the dev console (it takes the console and a trusted publisher); it keeps the secrets.

## Limits

- Signed install exists only in `sys-dev` images (the console's `pkg` words), so new pins come from there; every slot image
  honours them.
- A removed app's secrets go with it (the Apps page and the console use the same kernel job, #892). When the flash refuses
  that, they stay until the next start or the next removal tries again (`pkg remove err reason=secrets_kept` in the log
  names the app), and no other app is removed before it worked; only the same publisher's app, installed again before
  that, finds them.
- `fs rm` on the dev console removes files and nothing else: the pin (one of 12 places) and the secrets of an app whose
  image or record went that way stay until the app is removed or installed again.
- For crates that need random numbers (an SSH stack), `lichen_sdk::getrandom_custom_backend!` (docs/sdk.md).

## Saved Wi-Fi networks (#863)

The kernel keeps the networks the badge joins by itself (SSID and passphrase, at most four) in `kcore::wifistore`, outside
service 14: they must be there at link-up, before any app runs. A saved network is written after its first successful join
and joined again at the next boot; Settings sees names only and asks for a join, a forget or a disconnect by name
(system ops 19 to 21), so the passphrase never goes back to an app.

- **Storage.** A 32-byte device key from the hardware noise source (1,024 ADC codes (credited 0.5 bit each, #773) plus 128 RNG_DATA words, SHA-256), made when none exists (or the sealed list is lost and started over), in its own
  sysdata sector pair (`WIFI_KEY`); the list is one ChaCha20-Poly1305 message in `WIFI_NETS` (record header as associated
  data, the record's seq as nonce, CRC and a read-back on every write). Writing a list erases the sector that held the
  earlier one, so a forgotten network leaves no copy. The key and the decrypted list live in RAM for one operation and are
  wiped on every path; nothing is logged. No eFuse is read or written.
- **Threat model.** This protects a copied SD card or a file taken from it (nothing of it is ever there) and an app that
  reads the system service (names only). It does not protect against someone who dumps the internal flash: the key sits in
  the same flash as the records, and there is no secure boot or eFuse-backed key on this board. It is obfuscation against
  that attacker, and the UI makes no stronger claim.
- **Failure.** A record that does not open (a flipped bit, a key from an earlier life) is reported and replaced by an empty
  list under a new key at the next save; the networks must then be typed again.
