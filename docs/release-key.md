# The release keys, step by step (#886)

A badge accepts only updates that a release key signed. Such a key is 32 secret bytes, the **seed**. Whoever has the seed
can sign for every badge that trusts it. How the check works: `docs/update-trust.md`.

Three rules. Make the keys on a machine without a network. Never bring a seed to the build machine. Never put it in a
repository, a cloud folder, a photo or a chat.

**You make two keys, both at the start.** Every badge knows both. You sign with the first; the second waits.
- One key lost: sign with the other. Nothing else changes.
- One key leaked: an update signed with the other makes the badges refuse it (step 7).
- Both keys lost: no badge takes an update again until it gets a new boot stage over a cable.

So keep them in **two different places**, where no fire and no thief gets both.

## What you need
- An **offline machine**: a laptop started from a live USB stick, with Wi-Fi off and no cable. It needs Python 3 with the
  `cryptography` package. Test that with `python3 -c "import cryptography"`.
- `tools/release_key.py` from this repository. It is one file and needs nothing else from the tree.
- Three USB sticks: a **key stick** for each key, which never goes into another machine, and a **carry stick**, which takes
  files back and forth.
- Paper and a pen.

## 1. Make the keys (offline)
    mkdir -m 700 ~/key
    python3 release_key.py new ~/key/first.key
    python3 release_key.py new ~/key/second.key

Each time you see the public key and its fingerprint. Both may be known to everyone. Write the fingerprints down. The files
are readable by you only, and they have no password: keep a stick as you keep the paper.

## 2. Make two copies of each key (offline)
Do steps 2 and 3 for `first.key`, then again for `second.key`.

**On paper.** `python3 release_key.py paper ~/key/first.key` shows eight lines and a line `all`. Write down every line with
its number and its last group (the check), the fingerprint below them, and which key it is. Do not print it.

**On its key stick.** Copy the file: `cp ~/key/first.key /media/KEYSTICK/`. To use it later, bring it back with the right
mode: `install -m 600 /media/KEYSTICK/first.key ~/key/first.key`.

The paper and the stick of the first key go to one place, those of the second key to another.

## 3. Prove that the paper works (offline)
    python3 release_key.py restore --check ~/key/first.key

Type the lines from the paper. A wrong line is named and asked again. If the paper was wrong, correct the paper too. The
end must be `the paper copy gives the key in ...`. Then close the terminal. A paper that you did not test is no copy.

To make the file again from the paper: `python3 release_key.py restore ~/key/first.key`.

## 4. Fill in the public keys
**Offline**, save what `public` prints on the carry stick:

    python3 release_key.py public ~/key/first.key > /media/CARRY/first.txt
    python3 release_key.py public ~/key/second.key > /media/CARRY/second.txt

**On the build machine**, open `boot/boot-esp32p4/release-keys.txt`. Under `slot 0`, replace `empty` by the two lines of
`first.txt`. Under `slot 1`, replace `empty` by the two lines of `second.txt`. Then:

    ./boot/check.sh

It must show both slots with a fingerprint. Compare them with the ones you wrote down. A wrong paste, one key twice or the
development key stops it. Commit the file: it holds nothing secret.

The keys reach a badge with the **boot stage**, over the USB cable. Without them a badge refuses every update and says that
it has no release key. Write the stage to every badge before it leaves your hands:

    lichen-bench write-region PORT 0x2000 boot/target/stage/stage-slice.bin --boot-region

## 5. Sign a release
**On the build machine**, in the repository, with the finished images. `--key-id 0` is the first key, `--key-id 1` the
second. The number after `--link-major` is `VERSION_MAJOR` in `link/src/frame.rs`. The version comes out of the image
(`IMAGE_VERSION` in `kcore/src/updsig.rs`).

    python3 tools/sign_update.py --prepare --key-id 0 --link-major 1 \
      --p4 target/lichen/esp32p4/kernel.slot.bin --c6 c6/target/kernel-c6.bin \
      --stage boot/target/c6stage/stage-c6.bin --out release.req

Leave the summary on the screen. Copy `release.req` and `release.req.txt` to the carry stick.

**On the offline machine:**

    python3 release_key.py sign ~/key/first.key release.req release.sig

It shows the summary again, made from the bytes that it will sign. Compare it with the screen of the build machine: the
version, the three hashes, the request code. Is anything different, or is this not the release you want? Press Enter,
and nothing is signed. Otherwise type the version number. Copy `release.sig` to the carry stick.

The comparison shows that nothing changed on the way. It does not show that the build machine built the right thing. For
that, build the same commit on a second machine and compare the hashes.

**On the build machine again**, with the public key that signed and the same image files:

    python3 tools/sign_update.py --attach --request release.req --signature release.sig --public PUBLICKEY \
      --p4 target/lichen/esp32p4/kernel.slot.bin --c6 c6/target/kernel-c6.bin \
      --stage boot/target/c6stage/stage-c6.bin --out manifest.sig

It refuses a signature of another key or another request, and an image that changed. `manifest.sig` goes to `/update/` on
the card, beside `p4.bin` (the `--p4` file) and `c6.bundle`.

## 6. One key is lost
Use its other copy, make a new one (step 2) and test it (step 3). Are both copies of the key gone, and can nobody else have
them? Then sign with the other key from now on. The badges need no change. But there is no reserve any more, so plan a new
key (step 8).

## 7. One key is leaked
A key is leaked when someone else may have seen the seed, also when you are not sure. Until a badge has the update below,
that person can sign an update for it. So do this at once, and with the **other** key:

1. In `kernel/src/p4up/cold.rs`, add the leaked public key to `REFUSED_KEYS`: `FirmwareKey::hex("PUBLICKEY")`.
2. Raise `IMAGE_VERSION` in `kcore/src/updsig.rs` and build the images.
3. Sign them with the other key (step 5, with its `--key-id`).
4. Say publicly that the key is no longer good, with its fingerprint, and that everyone should update.

A badge with this update refuses the leaked key. It needs no cable. The entry stays in the list in every later release.
The gate stops a list that refuses both keys, because then nobody could update the badge again. Plan a new key (step 8).

## 8. A new key, or both keys lost or leaked
A badge takes a new key only with a new boot stage, over a cable. No update can bring one. That is on purpose: what an
update could bring, a thief with a leaked key could bring too.

Make the new key with steps 1 to 3, in a new file. Put its public half in the slot of the old one (step 4), and write the
stage to every badge that you can reach. A badge that you cannot reach keeps the old two. So go on signing with the good old
key, which both kinds of badges know.

With both keys lost or leaked, only the cable helps: two new keys and a new stage, for every badge.
