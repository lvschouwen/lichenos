# App secrets (#772)

`kcore::secrets::Store` is the pure core of the system service that keeps an app's credentials; `abi::svc::secret` (service id 14)
is its wire, `kcore::secretsvc::handle` maps a request from the attested caller onto the store, and `lichen_sdk::secret::Secret` is the
client. The system process that runs them (an `apps/secret-svc` image in the table, its router entry and the kernel's attestation
of the caller's name and publisher) is not built yet; this fixes the rules it must keep.

- **Namespace = `AppId` (name + publisher id)**, taken from the kernel's attestation of the caller, never from a message.
  The same name under another publisher, or unsigned, is another namespace. An update by the same publisher keeps its secrets.
- **Capability `cap::APP_SECRETS`** (abi manifest, inside `SD_CEILING`: an SD app may hold it) for put, get and delete.
  There is no way to name another app's secret; the answer to a foreign key is `NotFound`.
- **Session only.** Secrets live in the service's memory until reboot or purge (app removal, clear data, a publisher change,
  factory reset). `Persist::Persistent` is refused (`NoSecurePersistence`): never plaintext on the card, never a key beside
  its ciphertext. Persistence needs a reviewed passphrase KDF and AEAD format and the owner's decision on its cost on this
  hardware; until then the UI says "session only". No claim of physical or tamper resistance is made: there is no secure
  boot or eFuse-backed key here, and none is provisioned.
- **No leaks:** values are wiped on overwrite, delete, purge and drop; `Debug` and any dump show a count only, never a name or
  a value; the settings dump, backups and crash logs take no secrets because the store offers no listing of them.
- Bounded: 8 secrets per app, 32 in all, keys up to 32 bytes, values up to 192 (one message).
- For crates that need random numbers (an SSH stack), `lichen_sdk::getrandom_custom_backend!` (docs/sdk.md).

Open: the system process and its attestation of the caller's `AppId` (the publisher id of an installed signed package is to be
recorded at install, #640); persistence (needs the owner's KDF-cost decision); known_hosts trust and a secure
input UI, which are separate from confidentiality.

## Saved Wi-Fi networks (#863)

The kernel keeps the networks the badge joins by itself (SSID and passphrase, at most four) in `kcore::wifistore`, outside
service 14: they must be there at link-up, before any app runs. A saved network is written after its first successful join
and joined again at the next boot; Settings sees names only and asks for a join, a forget or a disconnect by name
(system ops 19 to 21), so the passphrase never goes back to an app.

- **Storage.** A 32-byte device key from the hardware noise source (256 words, SHA-256), made on first use, in its own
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
