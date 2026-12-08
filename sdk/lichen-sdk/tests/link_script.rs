//! The SDK's linker script and the one the in-tree apps use (v3/apps/app.ld.in) must lay an image out the same way: the
//! kernel loads both. A change to one that the other lacks fails here, so the SDK cannot drift from what the kernel's
//! loader expects. (Decision 1 of #624 moves the ABI word of apps/app.ld.in to a generated value; this test then wants
//! `@ABI@` there too, which it already accepts.)
use std::fs;

/// The layout statements only: comments, window ASSERTs (the in-tree builder's slot checks) and the manifest section
/// (the SDK's, non-alloc) removed, whitespace collapsed.
fn layout(src: &str) -> String {
    let mut out = String::new();
    let mut rest = src;
    while let Some(i) = rest.find("/*") {
        out.push_str(&rest[..i]);
        rest = &rest[i + rest[i..].find("*/").expect("closed comment") + 2..];
    }
    out.push_str(rest);
    let kept: Vec<&str> = out
        .lines()
        .filter(|l| !l.trim_start().starts_with("ASSERT(ORIGIN(") && !l.contains(".lichen.manifest"))
        .collect();
    kept.join(" ").split_whitespace().collect::<Vec<_>>().join(" ")
}

fn abi(s: &str) -> String {
    s.replace("@ABI@", &lichen_abi::ABI_VERSION.to_string())
}

#[test]
fn the_sdk_script_lays_out_an_image_like_the_in_tree_apps_script() {
    let root = env!("CARGO_MANIFEST_DIR");
    let ours = fs::read_to_string(format!("{root}/link/app.ld.in")).unwrap();
    let theirs = fs::read_to_string(format!("{root}/../../apps/app.ld.in")).unwrap();
    assert_eq!(layout(&abi(&ours)), layout(&abi(&theirs)));
}

#[test]
fn the_generated_script_has_the_abi_and_the_default_slot() {
    let ld = fs::read_to_string(format!("{}/lichen-app.ld", env!("OUT_DIR"))).unwrap();
    assert!(ld.contains(&format!("LONG({})", lichen_abi::ABI_VERSION)), "the header's ABI word");
    assert!(ld.contains("LONG(_image_end) LONG(0x"), "the header's place len word (#749)");
    assert!(!ld.contains('@'), "every placeholder is filled");
    // the environment may move the slot; the default is PSRAM place 4, an SD place (#634)
    if std::env::var("LICHEN_APP_TEXT").is_err() {
        assert!(ld.contains("ORIGIN = 0x48380000") && ld.contains("ORIGIN = 0x48680000"));
    }
}
