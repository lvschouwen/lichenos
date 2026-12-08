# The legacy C6 image (esp_hosted), for recovery

The ESP32-C6 runs Lichen's own Rust firmware (`c6/`, installed by the P4 through `lichen-bench c6img` and the boot stage, `docs/c6-boot.md`). The older C6 image was the ESP-IDF `esp_hosted` slave of the v2 line. It is no longer in the tree; it is only needed to bring a C6 back to the v2 firmware (never a routine step, owner 12-07: no restore of legacy ESP-IDF firmware).

To build it:
1. Check out the `legacy/v2` branch (or its `v2-final` tag) with submodules: `git clone --branch legacy/v2 --recurse-submodules <repo> lichen-v2` (the C6 sources are `c6/` and `shared/lora/`, the slave is the `esp_hosted/` fork).
2. Use the ESP-IDF version that branch documents (6.1-head at the time, `~/esp/esp-idf-v6.1-head`) and its `CLAUDE.md` build line: `BADGE_IDF_PATH=<idf> ./firmware/build.sh build` builds the C6 image first, into `c6/build`.
3. Pack and install it as that branch's bench notes say (`tools/badge.sh` C6 verbs); the Rust `lichen-bench c6img pack` packs only the Lichen layout.

Nothing in the active tree depends on this image.
