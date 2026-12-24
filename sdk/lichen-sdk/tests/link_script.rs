//! The SDK's linker script and the one of the services and core apps (apps/sys.ld.in) must lay an image out the same way:
//! the kernel loads both. A change to one that the other lacks fails here, so the SDK cannot drift from what the kernel's
//! loader expects. The kernel's own check apps (apps/app.ld.in) differ in one thing, where their stack is (#978).
use std::fs;

/// The layout statements only: comments, ASSERTs and the manifest section (non-alloc) removed, whitespace collapsed.
fn layout(src: &str) -> String {
    let mut out = String::new();
    let mut rest = src;
    while let Some(i) = rest.find("/*") {
        out.push_str(&rest[..i]);
        rest = &rest[i + rest[i..].find("*/").expect("closed comment") + 2..];
    }
    out.push_str(rest);
    let kept: Vec<&str> =
        out.lines().filter(|l| !l.trim_start().starts_with("ASSERT(") && !l.contains(".lichen.manifest")).collect();
    kept.join(" ").split_whitespace().collect::<Vec<_>>().join(" ")
}

fn read(rel: &str) -> String {
    fs::read_to_string(format!("{}/{rel}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// `src` without its lines that contain `what`; there must be exactly one.
fn without(src: &str, what: &str) -> String {
    assert_eq!(src.lines().filter(|l| l.contains(what)).count(), 1, "{what}");
    src.lines().filter(|l| !l.contains(what)).collect::<Vec<_>>().join("\n")
}

#[test]
fn the_sdk_script_lays_out_an_image_like_a_system_image() {
    let (ours, theirs) = (read("link/app.ld.in"), read("../../apps/sys.ld.in"));
    assert_eq!(layout(&ours), layout(&theirs).replace("@DLEN@", "@LEN@"));
    let checks = read("../../apps/app.ld.in");
    assert_eq!(layout(&without(&checks, "_stack_top = ")), layout(&without(&ours, ".stack (NOLOAD)")));
}

#[test]
fn the_stack_is_first_in_the_data_place_and_takes_no_room_in_the_file() {
    for f in ["link/app.ld.in", "../../apps/sys.ld.in"] {
        let ld = read(f);
        let data: Vec<&str> = ld.lines().filter(|l| l.contains("> DATA")).collect();
        assert!(data[0].starts_with("  .stack (NOLOAD) : ALIGN(16) { _stack_bottom = .; KEEP(*(.stack))"), "{f}");
        assert!(ld.contains("ASSERT(SIZEOF(.stack) >= 1024"), "{f}: an image without a stack is refused");
        assert_eq!(lichen_abi::stack::STACK_MIN, 1024);
    }
}

#[test]
fn the_reserve_is_the_kernels() {
    let kernel = read("../../kcore/src/image.rs");
    assert!(kernel.contains("pub const STACK_RESERVE: usize = 4096;"));
    let ld = fs::read_to_string(format!("{}/lichen-app.ld", env!("OUT_DIR"))).unwrap();
    assert!(ld.contains("ASSERT(_heap_start <= ORIGIN(DATA) + LENGTH(DATA) - 4096,"));
}

#[test]
fn the_generated_script_has_the_abi_and_the_default_slot() {
    let ld = fs::read_to_string(format!("{}/lichen-app.ld", env!("OUT_DIR"))).unwrap();
    assert!(ld.contains(&format!("LONG({})", lichen_abi::ABI_VERSION)), "the header's ABI word");
    assert!(ld.contains("LONG(_image_end) LONG(0x"), "the header's place len word (#749)");
    assert!(!ld.contains('@'), "every placeholder is filled");
    // the environment may move the slot; the default is PSRAM place 8, an SD place (#634)
    if std::env::var("LICHEN_APP_TEXT").is_err() {
        assert!(ld.contains("ORIGIN = 0x48400000") && ld.contains("ORIGIN = 0x48700000"));
    }
}
