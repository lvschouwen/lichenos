# The release keys, step by step (#886)

A badge accepts only updates that a release key signed. Such a key is 32 secret bytes, the **seed**. Whoever has the seed
can sign for every badge that trusts it. How the check works: `docs/update-trust.md`.

Four rules. Make the keys on a machine without a network. Never bring a seed to the build machine. Never put it in a
repository, a cloud folder, a photo or a chat. Never start a program from the carry stick.

**You make two keys, both at the start.** Every badge knows both. You sign with the first; the second waits.
- One key lost: sign with the other. Nothing else changes.
- One key leaked: an update signed with the other makes the badges refuse it (step 7).
- Both keys lost: no badge takes an update again until it gets a new boot stage over a cable.

So keep them in **two different places**, where no fire and no thief gets both.

## What you need
- An **offline machine**: a laptop started from a live USB stick, with Wi-Fi off and no cable. It needs Python 3 with the
  `cryptography` package. Test that with `python3 -I -c "import cryptography"`. It forgets everything when it is off.
- The **build machine**, with this repository, and any **second computer** with internet, for one comparison.
- Three USB sticks: a **key stick** for each key, which never goes into another machine, and a **carry stick**, which takes
  files back and forth.
- Paper and a pen.

## 1. Bring the tool over and make the keys
**On the build machine**, with the newest `main`, copy `tools/release_key.py` to the carry stick.

**On the second computer**, take the checksum of the same file from GitHub and write it down:

    curl -sL https://raw.githubusercontent.com/lvschouwen/lichenos/main/tools/release_key.py | sha256sum

Then open the history of that file, https://github.com/lvschouwen/lichenos/commits/main/tools/release_key.py, and look at
the last change. Do you not know it? Stop: do not use the file until you know who made that change, and why.

**On the offline machine:**

    mkdir -m 700 ~/key
    cp /media/CARRY/release_key.py ~/key/
    sha256sum ~/key/release_key.py

Compare all of it with what you wrote down. Is it different? Stop: do not start the file. Is it the same? Then:

    python3 -I ~/key/release_key.py new ~/key/first.key
    python3 -I ~/key/release_key.py new ~/key/second.key

Always start it like this, with `-I` and from `~/key`. Each time you see the public key and its fingerprint. Both may be
known to everyone. Write the fingerprints down. The key files have no password: guard a stick as you guard the paper.

## 2. Make two copies of each key (offline)
Do steps 2 and 3 for `first.key`, then again for `second.key`.

**On paper.** `python3 -I ~/key/release_key.py paper ~/key/first.key` shows eight lines and a line `all`. Write down every
line with its number and its last group (the check), the fingerprint below them, and which key it is. Do not print it.

**On its key stick**, with the tool that you checked:

    cp ~/key/first.key ~/key/release_key.py /media/KEYSTICK/

Eject the stick, put it in again, and test the copy. It must show the fingerprint that you wrote down:

    install -m 600 /media/KEYSTICK/first.key ~/key/test1.key
    python3 -I ~/key/release_key.py public ~/key/test1.key

(For the second key: `test2.key`.) The paper and the stick of the first key go to one place, those of the second key to
another.

## 3. Prove that the paper works (offline)
    python3 -I ~/key/release_key.py restore --check ~/key/first.key

Type the lines from the paper. A wrong line is named and asked again. If the paper was wrong, correct the paper too. The
end must be `the paper copy gives the key in ...`. Then close the terminal. A paper that you did not test is no copy.

To make the file again from the paper: `python3 -I ~/key/release_key.py restore ~/key/first.key`.

## 4. Fill in the public keys
**On the offline machine**, save what `public` prints on the carry stick, then shut the machine down:

    python3 -I ~/key/release_key.py public ~/key/first.key > /media/CARRY/first.txt
    python3 -I ~/key/release_key.py public ~/key/second.key > /media/CARRY/second.txt

**On the build machine**, open `boot/boot-esp32p4/release-keys.txt`. Under `slot 0`, replace `empty` by the two lines of
`first.txt`. Under `slot 1`, replace `empty` by the two lines of `second.txt`. Then:

    ./boot/check.sh

Look for the lines `release key slot 0` and `release key slot 1`. Compare their fingerprints with the ones you wrote down.
A wrong paste, one key twice or the development key stops it. Commit the file: it holds nothing secret.

The keys reach a badge with the **boot stage**, over the USB cable. Write it to every badge before it leaves your hands:

    lichen-bench write-region PORT 0x2000 boot/target/stage/stage-slice.bin --boot-region

A badge with a kernel from before the release keys (#886) needs a new kernel over the cable too: the old one does not look
for keys in the stage. Without a key, a badge refuses every update.

## 5. Sign a release
**On the build machine**, in the repository. Raise `IMAGE_VERSION` in `kcore/src/updsig.rs` and commit; `git status` must
show nothing left. Build the C6 images first, because the kernel image names them:

    ./boot/check.sh && ./c6/check.sh
    cargo build --locked --release --manifest-path bench/Cargo.toml
    ID=$(git rev-parse --short=8 HEAD)
    bench/target/release/lichen-bench c6img manifest boot/target/c6stage/stage-c6.bin c6/target/kernel-c6.bin \
      --label $ID --link-major 1 -o target/c6.manifest
    bench/target/release/lichen-bench c6img pack-lichen boot/target/c6stage/stage-c6.bin c6/target/kernel-c6.bin \
      --label $ID -o target/c6.bundle
    LICHEN_C6_MANIFEST=$PWD/target/c6.manifest ./build.sh esp32p4 prod

Then write the request. `--key-id 0` is the first key, `--key-id 1` the second. The number after `--link-major`, here and
above, is `VERSION_MAJOR` in `link/src/frame.rs`.

    python3 -I tools/sign_update.py --prepare --key-id 0 --link-major 1 \
      --p4 target/lichen/esp32p4/kernel.slot.bin --c6 c6/target/kernel-c6.bin \
      --stage boot/target/c6stage/stage-c6.bin --out target/release.req

It stops when no badge could install this. Leave the summary on the screen. Empty the carry stick, then
copy `target/release.req` and `target/release.req.txt` to it.

**On the offline machine.** It was off, so first bring back the key and the tool, both from the **key stick**:

    mkdir -m 700 ~/key
    install -m 600 /media/KEYSTICK/first.key ~/key/first.key
    cp /media/KEYSTICK/release_key.py ~/key/
    python3 -I ~/key/release_key.py sign ~/key/first.key /media/CARRY/release.req /media/CARRY/release.sig

It shows the summary again, made from the bytes that it will sign. Compare it with the screen of the build machine: the
version, the three hashes, the request code. Is anything different, or is this not the release you want? Press Enter,
and nothing is signed. Otherwise type the version number. Then shut the machine down.

The comparison shows that nothing changed on the way. It does not show that the build machine built the right thing. For
that, build the same commit on a second machine, in the same folder under the same user name (the images contain paths),
and compare the hashes.

**On the build machine again**, with the same image files, copy `release.sig` to `target/`. Then:

    python3 -I tools/sign_update.py --attach --request target/release.req --signature target/release.sig \
      --p4 target/lichen/esp32p4/kernel.slot.bin --c6 c6/target/kernel-c6.bin \
      --stage boot/target/c6stage/stage-c6.bin --out target/manifest.sig

It refuses a signature of another key or another request, and an image that changed. Three files go into `/update/` on the
card: `target/manifest.sig`, `target/c6.bundle`, and `kernel.slot.bin` under the name `p4.bin`.

## 6. One key is lost
Use its other copy, make a new one (step 2) and test it (step 3). With only the paper left, bring the tool over again as in
step 1. Are both copies of the key gone, and can nobody else have them? Then sign with the other key from now on. The badges
need no change. But there is no reserve any more, so plan a new key (step 8).

## 7. One key is leaked
A key is leaked when someone else may have seen the seed, also when you are not sure. Until a badge has the update below,
that person can sign an update for it. So do this at once, and with the **other** key:

1. In `kernel/src/p4up/cold.rs`, add the leaked public key to `REFUSED_KEYS`: `FirmwareKey::hex("PUBLICKEY")`. The public
   keys are in `release-keys.txt`. Then run `cargo fmt`.
2. Run `./boot/check.sh`. Look for the line `the kernel refuses`, with a fingerprint: is it the leaked key?
3. Build and sign as in step 5, with the `--key-id` of the other key. `--prepare` stops if you refused the key that must sign.
4. Say publicly that the key is no longer good, with its fingerprint, and that everyone should update.

A badge with this update refuses the leaked key. It needs no cable. The entry stays in the list in every later release.
The gate stops a list that refuses both keys, because then nobody could update the badge again. Plan a new key (step 8).

## 8. A new key, or both keys lost or leaked
A badge takes a new key only with a new boot stage, over a cable. No update can bring one. That is on purpose: what an
update could bring, a thief with a leaked key could bring too.

Make the new key with steps 1 to 3, in a new file. Put its public half in the slot of the old one (step 4), and write the
stage to every badge that you can reach. A badge that you cannot reach keeps the old two. So go on signing with the good old
key, which both kinds of badges know. If that key leaks too, those badges are out of reach: they do not take an update signed
with the new key, and a list that refuses both old keys leaves them without a key. Only the cable helps them then.

With both keys lost or leaked, only the cable helps: two new keys and a new stage, for every badge.
