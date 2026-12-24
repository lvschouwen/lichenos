fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let plat = if std::env::var("CARGO_FEATURE_ESP32P4").is_ok() { "esp32p4" } else { "qemu-virt" };
    // KCOLD (#793): the base link script is used as it is, except that `cold_globs`' input-section globs are added to the
    // cold section's rule.
    let globs = cold_globs(plat);
    let script = if globs.is_empty() {
        // relative to the workspace root, where rustc links: a build directory that moves to another checkout stays good (#737)
        format!("kernel/link-{plat}.ld")
    } else {
        let base = std::fs::read_to_string(format!("{dir}/link-{plat}.ld")).expect("link script");
        let anchor = "KEEP(*(.kcold.entry .kcold.entry.*))";
        assert!(base.contains(anchor), "the link script's cold rule moved");
        let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("link-cold-blk.ld");
        std::fs::write(&out, base.replace(anchor, &format!("{anchor} *({})", globs.join(" ")))).unwrap();
        out.display().to_string()
    };
    println!("cargo:rustc-link-arg=-T{script}");
    // #792: SHM objects are palloc blocks asked of core 0 on the P4. The health-bench, gfx-bench and c6-dev images (test apps
    // without the check harness) sit at the loaded-image window's edge and run no SHM caller, so they carry none of it.
    println!("cargo:rustc-check-cfg=cfg(shm_palloc)");
    let (p4, test_apps, check) = (
        std::env::var("CARGO_FEATURE_ESP32P4").is_ok(),
        std::env::var("CARGO_FEATURE_TEST_APPS").is_ok(),
        std::env::var("CARGO_FEATURE_CHECK").is_ok(),
    );
    // check-b (the isolation and process stages, without check-c's heavy rows) loads by the ROM's RAM download, which
    // corrupts what it loads past `LOAD_RAM_INTACT_END` (tools/check_image.py, 0x4FF38FC0; root cause of the 2ec26bab regression: check-b grew to end at
    // 0x4FF392D0 and lost its fmt tables): it must stay small, and its SHM rows run on hart 0 (the pool), so it carries
    // no palloc-backed SHM either.
    let check_b_only =
        std::env::var("CARGO_FEATURE_CHECK_B").is_ok() && std::env::var("CARGO_FEATURE_CHECK_C").is_err();
    // c6-dev (prod plus the #720 C6 dev commands) is at the same window edge and runs no SHM caller
    let c6_dev = std::env::var("CARGO_FEATURE_C6_DEV").is_ok();
    if p4 && (!test_apps || check) && !check_b_only && !c6_dev {
        println!("cargo:rustc-cfg=shm_palloc");
    }
    println!("cargo:rerun-if-changed=link-{plat}.ld");
    // The P4 link script keeps the L2MEM app slots (the U data page) for the check images only (#662b): prod's apps
    // run in PSRAM, so without `check` the slots stay empty and free.
    if plat == "esp32p4" && std::env::var("CARGO_FEATURE_CHECK").is_ok() {
        println!("cargo:rustc-link-arg=--defsym=__lichen_check=1");
    }
    println!("cargo:rerun-if-changed=src/boot_esp32p4.S");
    // The banner's build id comes from the build script (v3/build.sh: git sha, "-dirty" when the tree is not clean).
    println!("cargo:rerun-if-env-changed=LICHEN_BUILD_ID");
    let id = std::env::var("LICHEN_BUILD_ID").unwrap_or_else(|_| "unknown".into());
    println!("cargo:rustc-env=LICHEN_BUILD_ID={id}");
    // The system image table (#782, kcore sysimg): the file tools/sysbundle.py wrote (build.sh sets the variable), or the
    // empty table (a header, no entries) for a plain cargo call: no images, no services.
    println!("cargo:rerun-if-env-changed=LICHEN_SYSIMG_TABLE");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("sysimg-table.bin");
    let table = match std::env::var("LICHEN_SYSIMG_TABLE") {
        Ok(p) => {
            println!("cargo:rerun-if-changed={p}");
            std::fs::read(&p).unwrap_or_else(|e| panic!("LICHEN_SYSIMG_TABLE {p}: {e}"))
        }
        Err(_) => b"LSIT\x01\x00\x00\x00\x54\x00\x00\x00".to_vec(),
    };
    std::fs::write(out, table).unwrap();
    // The C6 manifest of this kernel's slot (#734, boot-core `c6man`, 64 bytes): the file LICHEN_C6_MANIFEST names, or
    // nothing (the manager then has no C6 image to hold the C6 to). A named file that is not one stops the build.
    println!("cargo:rerun-if-env-changed=LICHEN_C6_MANIFEST");
    let manifest = match std::env::var("LICHEN_C6_MANIFEST") {
        Ok(p) if !p.is_empty() => {
            println!("cargo:rerun-if-changed={p}");
            let m = std::fs::read(&p).unwrap_or_else(|e| panic!("LICHEN_C6_MANIFEST {p}: {e}"));
            // the whole decode the kernel runs: a slot must never carry a manifest its own manager refuses
            assert!(m.len() == boot_core::c6man::LEN, "LICHEN_C6_MANIFEST {p}: not a 64-byte C6 manifest");
            if let Err(e) = boot_core::c6man::Manifest::decode(&m) {
                panic!("LICHEN_C6_MANIFEST {p}: {e:?}");
            }
            m
        }
        _ => Vec::new(),
    };
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    std::fs::write(out_dir.join("c6-manifest.bin"), manifest).unwrap();
    wifi_creds(&out_dir);
    // Check builds embed the two harness apps, each linked for its platform's slots (v3/build.sh builds them first).
    // Without the variables (a plain cargo call, e.g. the gate's esp32p4 clippy) the images build.sh wrote are used.
    // The #618 process-stage apps run on the P4 only, so only that build needs them.
    let mut apps = vec![("LICHEN_APP_HEARTBEAT", "heartbeat"), ("LICHEN_APP_ATTACKER", "attacker")];
    // prod (no `check`) embeds no harness app, and since #711 no test app either.
    let check = std::env::var("CARGO_FEATURE_CHECK").is_ok();
    if plat == "qemu-virt" {
        // #625: the two-party IPC case's peer, the attacker linked for qemu-virt's third slot
        apps.push(("LICHEN_APP_ATTACKER2", "attacker2"));
    }
    if plat == "esp32p4" && check {
        apps.extend([("LICHEN_APP_WORKER", "worker"), ("LICHEN_APP_ROGUE", "rogue"), ("LICHEN_APP_ROGUE0", "rogue0")]);
        // The #623 hostile suite's attacker, linked for PSRAM place 9 (build.sh `papp attacker 9`): check images only.
        apps.push(("LICHEN_PAPP_9", "place9"));
        // The #749 group row's app: the rogue linked for the group of 8 places at place 8 (build.sh `papp rogue 8 3`).
        apps.push(("LICHEN_PAPP_G8", "group8"));
    } else if plat == "esp32p4" {
        // prod (#711) embeds no app at all; health-bench and gfx-bench carry the PSRAM test apps (below).
        apps.clear();
    }
    // The PSRAM app links (#659 W2 A, build.sh `papp`): place n's image, in prod and the check images alike.
    let placed: Vec<(String, String)> = (0..9).map(|n| (format!("LICHEN_PAPP_{n}"), format!("place{n}"))).collect();
    if plat == "esp32p4" && std::env::var("CARGO_FEATURE_TEST_APPS").is_ok() {
        apps.extend(placed.iter().map(|(v, a)| (v.as_str(), a.as_str())));
    }
    for (v, app) in apps {
        println!("cargo:rerun-if-env-changed={v}");
        let p = std::env::var(v).unwrap_or_else(|_| format!("{dir}/../target/lichen/{plat}/{app}.bin"));
        if !std::path::Path::new(&p).is_file() {
            panic!("{v}: no app image at {p}; run ./build.sh {plat} first");
        }
        println!("cargo:rerun-if-changed={p}");
        println!("cargo:rustc-env={v}={p}");
    }
}

/// The input-section globs the link script's cold rule takes, one group per tenant (#852: a table, so a lane adding
/// a tenant edits its own lines). Empty: the base script is used as it is. A glob only places code; resident code
/// reaches a cold function solely through a `kcold_fn!` entry (tools/check_image.py refuses a direct call into KCOLD),
/// so a glob that catches a function some resident path calls fails the gate instead of the boot.
fn cold_globs(plat: &str) -> Vec<&'static str> {
    let has = |f: &str| std::env::var(format!("CARGO_FEATURE_{f}")).is_ok();
    // Images whose own dev or bench code calls into what the groups below make cold (the C6 dev words, the link bench,
    // the compositor bench, the test apps' harness): they keep it resident.
    let direct = ["TEST_APPS", "C6_DEV", "C6_LINK_BENCH", "COMPOSITOR_BENCH"].iter().any(|f| has(f));
    let mut g = Vec::new();
    if plat != "esp32p4" || !has("KCOLD") {
        return g;
    }
    // #852, the default home of new non-hot kernel code: every module named `cold`, at any depth (v0 mangling:
    // `13lichen_kernel...4cold<len>...`), with what the kernel instantiates there. Its functions are called only from
    // its file's `kcold_fn!` entry, so no image has a direct caller: the status screen's drawing (prod/status.rs,
    // entry 14) and the display bring-up (prod/display.rs, entry 15, after the install).
    g.push(".text.*13lichen_kernel*4cold[1-9]*");
    // What those draw with, and the splash's drawing (entry 8): lichen-gfx `status`, `splash`, `patterns` (the
    // first-light frame), `frame`, `text`, embedded-graphics, and the platform's DSI bring-up. The graphics benches
    // draw with these from resident code. Inherent functions where a module also has trait impls (`NvNtCs<hash>_..`,
    // v0): an impl's vtable sits in resident .rodata (`Field`'s `fmt::Write`), which check_image refuses (#829).
    if !has("GFX_BENCH") && !has("COMPOSITOR_BENCH") {
        g.extend([".text.*NvNtCs*_10lichen_gfx6status*", ".text.*NvNtCs*_10lichen_gfx6splash*"]);
        g.extend([".text.*NvNtCs*_10lichen_gfx8patterns*", ".text.*10lichen_gfx5frame*", ".text.*10lichen_gfx4text*"]);
        // By module path, never a bare crate name: a shared generic (`<&str as Display>::fmt`) carries the crate that
        // instantiated it as a suffix, and resident formatting uses it (check_image refuses that, #852).
        // `mono_font::mapping` stays: the fonts' statics hold its `GlyphMapping` vtable.
        g.extend([".text.*17embedded_graphics10primitives*", ".text.*17embedded_graphics5image*"]);
        g.extend([".text.*NvMNtCs*_17embedded_graphics9mono_font*", ".text.*NtCs*_22embedded_graphics_core*"]);
        g.push(".text.*23lichen_platform_esp32p43dsi2up*");
    }
    if has("BLK") && !direct {
        // #630: the SD host (`sdmmc`, `sdhost`), the card (`sdcard`), the service (`blksvc`, `svc::blk`) and the glue
        // (`prod::blkdrv`), whoever instantiates them; entries in prod/blk.rs. #773: the entropy service and its driver.
        g.extend([".text.*sdmmc*", ".text.*sdcard*", ".text.*blksvc*", ".text.*4prod6blkdrv*", ".text.*3svc3blk*"]);
        g.extend([".text.*entropysvc*", ".text.*4prod10entropydrv*", ".text.*3svc7entropy*", ".text.*esp32p43rng*"]);
        g.extend([".text.*lichen_abi4wipe*", ".text.*6sdhost*"]);
        // #770: the Ethernet frame link service (`kcore::netlinksvc`, `svc::netlink`); its glue is `c6::cold::netlink` (the `cold` rule).
        g.extend([".text.*10netlinksvc*", ".text.*3svc7netlink*"]);
        // #874: the sound output (`kcore::sndout`, `svc::sndout`), its glue, its machine and its registers; entries in prod/blk.rs
        g.extend([".text.*12lichen_kcore6sndout*", ".text.*3svc6sndout*", ".text.*4prod6snddrv*"]);
        g.extend([".text.*13lichen_kernel7sndhost*", ".text.*esp32p43i2s*"]);
        // #637: the radio service (`kcore::lorasvc`, `svc::lora`); its glue is `c6::cold::lora` (the `cold` rule).
        g.extend([".text.*7lorasvc*", ".text.*3svc4lora*"]);
        // #771: the sensor service (`kcore::sensorsvc`, `svc::sensor`); its glue is `prod::sensors`, cold by attribute.
        g.extend([".text.*12lichen_kcore9sensorsvc*", ".text.*3svc6sensor*"]);
        // #952: the owner's radio switches and the Wi-Fi policy they block, reached from the cold C6 and system code only
        g.extend([".text.*12lichen_kcore6radios*", ".text.*12lichen_kcore10wifipolicy*"]);
        // #841: the proc service (`kcore::procsvc`), the launch and ELF load paths, the jobs; entry in prod/plaunch.rs.
        g.extend([".text.*7procsvc*", ".text.*12lichen_kcore6launch*", ".text.*10lichen_abi3svc4proc*"]);
        g.extend([".text.*4prod4jobs*", ".text.*4prod6jobcmd*", ".text.*12lichen_kcore3elf4load*"]);
        g.extend([
            ".text.*12lichen_kcore3elf5loads*",
            ".text.*12lichen_kcore3elf12own_sections*",
            // #756: where an app from the card goes, and the words that move with it; reached from `prod::sdapps` and `elf::load`
            ".text.*12lichen_kcore5moves*",
            ".text.*12lichen_kcore7ingress*",
            ".text.*12lichen_kcore5fscmd*",
        ]);
        // #794: the C6 link, and its 1 KiB CRC table, which only that cold code reads; entry in c6/prodlink.rs. The digit after
        // a crate's name keeps to the crate's own items, as with the Ed25519 code below: built for size, `lichen_link` held the
        // one copy of `copy_from_slice` that resident code shares (#873).
        g.extend([
            ".text.*2c64wire*",
            ".text.*2c68prodlink*",
            ".text.*16lichen_link_host[1-9]*",
            ".text.*11lichen_link[1-9]*",
        ]);
        g.extend([".text.*esp32p44sdio*", ".rodata.*11lichen_link*9CRC_TABLE*"]);
        // #734: the C6 manager (`c6::mgr`), its ROM session (`c6::link`, kcore `c6rom`, `c6mgr`) and the boot-core parts
        // only it uses (`c6img`, `md5`, `c6man`, `c6sel`, `bootstate::slot_good`), and its UART.
        g.extend([".text.*2c63mgr*", ".text.*2c64link*", ".text.*c6rom*", ".text.*c6mgr*", ".text.*9boot_core5c6img*"]);
        g.extend([".text.*9boot_core3md5*", ".text.*9boot_core5c6man*", ".text.*9boot_core5c6sel*"]);
        g.extend([".text.*9boot_core9bootstate9slot_good*", ".text.*esp32p44uart2u1*"]);
        // #734: the verify of the other slot's image before a full C6 install trusts its manifest
        g.push(".text.*9boot_core5image*");
        // #770: the C6 log lines it copies to the console (kcore `c6log`)
        g.push(".text.*12lichen_kcore5c6log*");
        // #734: the C6 install's console words (kcore `c6upcmd`), called from the cold console dispatch only
        g.push(".text.*12lichen_kcore7c6upcmd*");
        // #873: Bluetooth's host side (`dev-bt`), called from the cold `c6::cold::bt` only
        if has("DEV_BT") {
            g.extend([".text.*9lichen_bt[1-9]*", ".text.*6bt_hci[1-9]*", ".text.*12embassy_sync[1-9]*"]);
            g.extend([".text.*17futures_intrusive[1-9]*", ".text.*12lichen_kcore5btcmd*"]);
        }
        // #916: the screen capture's codec (kcore `fbcap`), reached from the cold `prod::shot::cold` only
        g.push(".text.*12lichen_kcore5fbcap*");
        // #640: the P4 slot writer and its words (kcore `p4up`, `p4upcmd`) and boot-core's rule for the other slot,
        // reached from the cold `p4up::cold` only
        g.extend([".text.*12lichen_kcore4p4up*", ".text.*12lichen_kcore7p4upcmd*", ".text.*9boot_core9slotwrite*"]);
        // #866: the update's signature check (kcore `updsig`) and the Ed25519 code and tables it runs (the crate's verify
        // path is large even built for size), reached from the cold update code only
        // The crate's own items carry a path after its name (`15ed25519_compact9edwards...`); a shared core generic that this crate happened
        // to instantiate first ends in the bare suffix (`<&u8 as Debug>::fmt`), and resident formatting uses it: it must stay resident.
        g.extend([
            ".text.*12lichen_kcore6updsig*",
            // #875: the signature domain and the app package check call the same Ed25519 and are reached from cold code only
            ".text.*12lichen_kcore9sigdomain*",
            ".text.*12lichen_kcore6apppkg*",
            // #864: the install plan and the launch gate over the app record (abi `apprec`), cold code only
            ".text.*12lichen_kcore10appinstall*",
            // #864: the install job and the trust gate around it, reached from the cold install glue only
            ".text.*12lichen_kcore7instjob*",
            ".text.*12lichen_kcore8pubtrust*",
            // #892: the removal job, reached from its cold glue only
            ".text.*12lichen_kcore5rmjob*",
            ".text.*10lichen_abi6apprec*",
            ".text.*15ed25519_compact[1-9]*",
            ".rodata.*15ed25519_compact[1-9]*",
        ]);
        // #863: the saved Wi-Fi networks (kcore `wifistore`) and the ChaCha20-Poly1305 they are sealed with, reached from the
        // cold Wi-Fi code only. The crates' own items carry a path after the name (as `ed25519_compact` above).
        g.extend([
            ".text.*12lichen_kcore9wifistore*",
            ".text.*18chacha20poly1305*",
            ".text.*8chacha20[1-9]*",
            ".text.*9poly1305[1-9]*",
            ".text.*6cipher6stream7wrapper*",
            ".text.*13universal_hash*",
            ".text.*10UhfBackend*",
            ".text.*13UniversalHash*",
        ]);
        // #772: the app secrets (kcore `secrets`, `secretsvc`, `secretstore`, `secretvault`) and their wire, reached from the
        // cold secret service only (kernel `prod::appsecrets::cold`).
        g.extend([
            ".text.*12lichen_kcore7secrets*",
            ".text.*12lichen_kcore9secretsvc*",
            ".text.*12lichen_kcore11secretstore*",
            ".text.*12lichen_kcore11secretvault*",
            ".text.*3svc6secret*",
        ]);
        // The dev words' side of the system protocol (#757: the console encodes a request and decodes the reply) has no
        // other caller: cold in the dev image, or its codecs would fill what is left of LOAD (#634).
        if has("SYS_DEV") {
            g.extend([".text.*3msg6decode*3svc6system5Reply*", ".text.*3msg6encode*3svc6system7Request*"]);
            g.push(".text.*3svc6system8get_time*");
        }
    }
    g
}

/// The bench network's credentials (#770), for the `wifi-bench` image only: `LICHEN_WIFI_FILE` names a file of
/// `ssid=...` and `psk=...` lines (the bench host's, never in the repository). Fails closed both ways: `wifi-bench` without
/// the file stops the build, and the file named for any other image stops it too, so no other image can carry them.
/// Nothing here prints a value (cargo shows build-script panics; the messages name the variable and the rule only).
///
/// The network is one block with a mark in front (16 bytes, the two lengths, 32 and 64 bytes): `tools/wifi_image.py` fills another
/// one into the finished image, so the build itself needs only the gate's dummy.
fn wifi_creds(out_dir: &std::path::Path) {
    println!("cargo:rerun-if-env-changed=LICHEN_WIFI_FILE");
    let bench = std::env::var("CARGO_FEATURE_WIFI_BENCH").is_ok();
    let file = std::env::var("LICHEN_WIFI_FILE").ok().filter(|p| !p.is_empty());
    let (ssid, psk) = match (bench, file) {
        (false, None) => (Vec::new(), Vec::new()),
        (false, Some(_)) => panic!(
            "LICHEN_WIFI_FILE is set for an image without `wifi-bench`: only the wifi-bench image may carry credentials"
        ),
        (true, None) => panic!("the wifi-bench image needs LICHEN_WIFI_FILE (ssid= and psk= lines)"),
        (true, Some(p)) => {
            println!("cargo:rerun-if-changed={p}");
            let text = std::fs::read_to_string(&p).unwrap_or_else(|_| panic!("LICHEN_WIFI_FILE: cannot read the file"));
            let field = |k: &str| {
                text.lines()
                    .find_map(|l| l.strip_prefix(k).and_then(|r| r.strip_prefix('=')))
                    .map(|v| v.as_bytes().to_vec())
            };
            let ssid = field("ssid").unwrap_or_else(|| panic!("LICHEN_WIFI_FILE: no ssid= line"));
            let psk = field("psk").unwrap_or_default();
            // the bounds lichen_link::wifi::Creds checks; a file it would refuse fails here, not on the badge
            let psk_ok = psk.is_empty()
                || (8..64).contains(&psk.len())
                || (psk.len() == 64 && psk.iter().all(u8::is_ascii_hexdigit));
            assert!(
                (1..=32).contains(&ssid.len()) && psk_ok,
                "LICHEN_WIFI_FILE: ssid 1..=32 bytes, psk empty, 8..=63 or 64 hex"
            );
            (ssid, psk)
        }
    };
    let mut block = b"LICHEN-WIFI-NET:".to_vec();
    block.extend([ssid.len() as u8, psk.len() as u8]);
    block.extend(ssid.iter().copied().chain(std::iter::repeat(0)).take(32));
    block.extend(psk.iter().copied().chain(std::iter::repeat(0)).take(64));
    let rs = format!("pub const NET: [u8; {}] = {block:?};\n", block.len());
    std::fs::write(out_dir.join("wifi-creds.rs"), rs).unwrap();
}
