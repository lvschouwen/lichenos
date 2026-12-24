# The release key, step by step (#886)

A badge with a release key accepts only updates that this key signed. The key is 32 secret bytes, the **seed**. Whoever
has the seed can sign for every badge that trusts it. How the check works: `docs/update-trust.md`.

Three rules. Make the key on a machine without a network. Never bring the seed to the build machine. Never put it in a
repository, a cloud folder, a photo or a chat.

## What you need
- An **offline machine**: a laptop started from a live USB stick, with Wi-Fi off and no cable. It needs Python 3 with the
  `cryptography` package. Test that with `python3 -c "import cryptography"`.
- `tools/release_key.py` from this repository. It is one file and needs nothing else from the tree.
- Two USB sticks. The **key stick** never goes into another machine. The **carry stick** takes files back and forth.
- Paper and a pen.

## 1. Make the key (offline)
    mkdir -m 700 ~/key
    python3 release_key.py new ~/key/release.key

You see the public key and its fingerprint. Both may be known to everyone. Write the fingerprint down. The file is
readable by you only, and it has no password: keep the stick as you keep the paper.

## 2. Make two copies (offline)
**On paper.** `python3 release_key.py paper ~/key/release.key` shows eight lines and a line `all`. Write down every line
with its number and its last group (the check), and the fingerprint below them. Do not print it.

**On the key stick.** Copy the file: `cp ~/key/release.key /media/KEYSTICK/`. To use it later, bring it back with the right
mode: `install -m 600 /media/KEYSTICK/release.key ~/key/release.key`.

Keep the paper and the stick in two different places.

## 3. Prove that the paper works (offline)
    python3 release_key.py restore --check ~/key/release.key

Type the lines from the paper. A wrong line is named and asked again. If the paper was wrong, correct the paper too. The
end must be `the paper copy gives the key in ...`. Then close the terminal. A paper that you did not test is no copy.

To make the file again from the paper: `python3 release_key.py restore ~/key/release.key`.

## 4. Fill in the public key
Not possible yet. The public key gets a fixed place in the P4 stage (#886), and until that is built, slot 0 is empty: a
production badge refuses every update with `sig_unknown_key`. Keep the public key and the fingerprint ready. The seed
is not needed for this step. `python3 release_key.py public ~/key/release.key` shows both again.

## 5. Sign a release
**On the build machine**, in the repository, with the finished images. The number after `--link-major` is
`VERSION_MAJOR` in `link/src/frame.rs`. The version comes out of the image (`IMAGE_VERSION` in `kcore/src/updsig.rs`).

    python3 tools/sign_update.py --prepare --key-id 0 --link-major 1 \
      --p4 target/lichen/esp32p4/kernel.slot.bin --c6 c6/target/kernel-c6.bin \
      --stage boot/target/c6stage/stage-c6.bin --out release.req

Leave the summary on the screen. Copy `release.req` and `release.req.txt` to the carry stick.

**On the offline machine:**

    python3 release_key.py sign ~/key/release.key release.req release.sig

It shows the summary again, made from the bytes that it will sign. Compare it with the screen of the build machine: the
version, the three hashes, the request code. Is anything different, or is this not the release you want? Press Enter,
and nothing is signed. Otherwise type the version number. Copy `release.sig` to the carry stick.

The comparison shows that nothing changed on the way. It does not show that the build machine built the right thing. For
that, build the same commit on a second machine and compare the hashes.

**On the build machine again**, with your public key and the same image files:

    python3 tools/sign_update.py --attach --request release.req --signature release.sig --public PUBLICKEY \
      --p4 target/lichen/esp32p4/kernel.slot.bin --c6 c6/target/kernel-c6.bin \
      --stage boot/target/c6stage/stage-c6.bin --out manifest.sig

It refuses a signature of another key or another request, and an image that changed. `manifest.sig` goes to `/update/` on
the card, beside `p4.bin` (the `--p4` file) and `c6.bundle`.

## 6. Replace the key (rotation)
A badge can hold two keys, in slots 0 and 1. So a new key can come in while the old one still works. `--key-id` says which
slot must check the update. The rule is: first bring the new public key to the badges, then sign with the new key, and
only then take the old one out. How a new public key reaches a badge depends on step 4 and is written here with it.

Make the new key with steps 1 to 3, in a new file. `new` and `restore` never overwrite a key.

## 7. Lost or leaked
**One copy is lost, and nobody else can have it.** Make a new copy from the other one (step 2) and test it (step 3).

**Both copies are lost.** Nobody can sign with this key any more. The badges keep working, but they take no update
signed with it. Make a new key and replace the old one (step 6).

**Someone else may have seen the seed.** Then it is leaked, also when you are not sure. They can sign an update that every
badge with this key accepts. Stop signing with it. Say publicly that the key is no longer good, with its fingerprint.
Make a new key and take the old one out of the badges. Destroy the old copies only when no badge needs the key any more.
