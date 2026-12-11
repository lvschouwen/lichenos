# App secrets (#772)

`kcore::secrets::Store` is the pure core of the system service that keeps an app's credentials. The service itself (its
protocol in `abi/src/svc`, the SDK client) is not built yet; this fixes the rules it must keep.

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
- Bounded: 8 secrets per app, 32 in all, keys up to 32 bytes, values up to 256.
- For crates that need random numbers (an SSH stack), `lichen_sdk::getrandom_custom_backend!` (docs/sdk.md).

Open: the service protocol and SDK client; persistence (needs the owner's KDF-cost decision); known_hosts trust and a secure
input UI, which are separate from confidentiality.
