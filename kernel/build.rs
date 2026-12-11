fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let plat = if std::env::var("CARGO_FEATURE_ESP32P4").is_ok() { "esp32p4" } else { "qemu-virt" };
    // #630: prod (the `blk` feature) links the SD card driver and the service as cold code. The base link
    // script is used as it is, except that these input-section globs are added to the cold section's rule: every function
    // whose path names the SD host (`sdmmc`), the card (`sdcard`), the service (`blksvc`) or the kernel's glue module
    // (`prod::blkdrv`) goes to KCOLD, whoever instantiates it. Resident code reaches it only through the `kcold_fn!` entries
    // in prod/blk.rs (tools/check_image.py refuses any other call into KCOLD). #794: the C6 link the same way, and its 1 KiB
    // CRC table, which only that cold code reads. #734: the C6 manager (`c6::mgr`), its ROM session (`c6::link`,
    // kcore `c6rom`, `c6mgr`) and the boot-core parts only it uses (`c6img`, `md5`, `c6man`, `c6sel`). #841: the proc service (`kcore::procsvc`) is
    // cold the same way, through prod/plaunch.rs.
    let cold_blk = plat == "esp32p4"
        && std::env::var("CARGO_FEATURE_BLK").is_ok()
        && ["TEST_APPS", "C6_DEV", "C6_LINK_BENCH", "COMPOSITOR_BENCH"]
            .iter()
            .all(|f| std::env::var(format!("CARGO_FEATURE_{f}")).is_err());
    let script = if cold_blk {
        let base = std::fs::read_to_string(format!("{dir}/link-{plat}.ld")).expect("link script");
        let anchor = "KEEP(*(.kcold.entry .kcold.entry.*))";
        assert!(base.contains(anchor), "the link script's cold rule moved");
        let mut globs = String::from("*(.text.*sdmmc* .text.*sdcard* .text.*blksvc* .text.*4prod6blkdrv* .text.*3svc3blk* .text.*entropysvc* .text.*4prod10entropydrv* .text.*3svc7entropy* .text.*esp32p43rng* .text.*lichen_abi4wipe* .text.*7procsvc* .text.*12lichen_kcore6launch* .text.*10lichen_abi3svc4proc* .text.*4prod4jobs* .text.*4prod6jobcmd* .text.*12lichen_kcore3elf4load* .text.*12lichen_kcore3elf5loads* .text.*12lichen_kcore7ingress* .text.*12lichen_kcore5fscmd* .text.*6sdhost* .text.*2c64wire* .text.*2c68prodlink* .text.*2c63mgr* .text.*2c64link* .text.*c6rom* .text.*c6mgr* .text.*9boot_core5c6img* .text.*9boot_core3md5* .text.*9boot_core5c6man* .text.*9boot_core5c6sel* .text.*9boot_core9bootstate9slot_good* .text.*esp32p44uart2u1* .text.*16lichen_link_host* .text.*11lichen_link* .text.*esp32p44sdio* .rodata.*11lichen_link*9CRC_TABLE*)");
        // The dev words' side of the system protocol (#757: the console encodes a request and decodes the reply) has no
        // other caller: cold in the dev image, or its codecs would fill what is left of LOAD (#634).
        if std::env::var("CARGO_FEATURE_SYS_DEV").is_ok() {
            globs.push_str(" *(.text.*3msg6decode*3svc6system5Reply* .text.*3msg6encode*3svc6system7Request* .text.*3svc6system8get_time*)");
        }
        let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("link-cold-blk.ld");
        std::fs::write(&out, base.replace(anchor, &format!("{anchor} {globs}"))).unwrap();
        out.display().to_string()
    } else {
        format!("{dir}/link-{plat}.ld")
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
        apps = vec![];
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
