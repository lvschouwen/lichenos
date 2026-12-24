//! Every reason that the kernel can end an update with has words on the page, or is named here as one that only a fault in
//! the software gives (the page shows its name then). The lists are read from the kernel's source, so a new reason without
//! words fails here, and so do words for a reason that no longer exists.
use lichen_ui::{Surface, TextSize};
use lichen_updater::text::{reason, REASONS};
use std::collections::BTreeSet;

const AVAILABLE: i32 = 720 - 2 * 36;

/// The files that hold the reasons, and from which line on (the text before it says other words in quotes).
const SOURCES: &[(&str, &str)] = &[
    (include_str!("../../../kernel/src/p4up/cold.rs"), "fn alloc("),
    (include_str!("../../../kernel/src/p4up/cold/copy.rs"), "fn begin("),
    (include_str!("../../../kcore/src/p4up.rs"), "impl Error {"),
    (include_str!("../../../kcore/src/updsig.rs"), "impl Error {"),
    (include_str!("../../../kcore/src/ingress.rs"), "pub const fn name("),
    (include_str!("../../../kcore/src/jobpath.rs"), "pub fn path_ok("),
    (include_str!("../../../kcore/src/c6upcmd.rs"), "pub fn refusal("),
    (include_str!("../../../boot/boot-core/src/slotwrite.rs"), "pub const fn name("),
    (include_str!("../../../kernel/src/c6/mgr/cold.rs"), "fn start("),
    (include_str!("../../../kernel/src/c6/mgr/ops.rs"), ""),
    (include_str!("../../../kcore/src/c6mgr/plan.rs"), "pub const fn name("),
    (include_str!("../../../kcore/src/c6mgr/machine/install.rs"), ""),
];

/// Only a fault in the software gives these, or only a console word gets them: the page shows such a reason by its name.
#[rustfmt::skip]
const UNTOLD: &[&str] = &[
    "active_slot", "bad_job", "bad_path", "check", "check_window", "idle", "install", "length", "no_install",
    "no_manager", "no_manifest", "no_plan", "no_rescue", "no_target", "no_writer", "not_paired", "not_written",
    "order", "part_changed", "part_crc", "part_length", "path", "plan_slot", "record_clear", "rescue_crc",
    "rom_bad_arg", "rom_busy", "rom_idle", "rom_not_verified", "sink", "size", "source", "stage_len",
    "upload_timeout",
];

/// Quoted words of the same files that are no reasons: the names of phases and steps, a list of digits, a field, a
/// console word, and why the slot got no copy (`no_room`, for the log: the update goes on).
#[rustfmt::skip]
const OTHER: &[&str] = &[
    "0123456789abcdef", "c6up", "copying", "header", "manifest", "no_room", "p4up", "pairing", "ready", "scan", "stream",
    "verify", "writing", "written",
];

/// The quoted short names in `src` from `from` up to its tests: `Err("x")`, `ok_or("x")`, `=> "x"`, `Some("x")`, ...
fn names(src: &str, from: &str) -> BTreeSet<String> {
    let src = &src[src.find(from).unwrap_or_else(|| panic!("no {from:?} in the source"))..];
    let src = &src[..src.find("mod tests").unwrap_or(src.len())];
    let mut out = BTreeSet::new();
    for l in src.lines().filter(|l| !l.trim_start().starts_with("//") && !l.contains("cfg") && !l.contains("ln!(")) {
        for (i, word) in l.split('"').enumerate() {
            let short =
                word.len() > 2 && word.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_');
            if i % 2 == 1 && short {
                out.insert(word.into());
            }
        }
    }
    out
}

#[test]
fn every_reason_of_the_kernel_has_words_or_is_known_to_have_none() {
    let all: BTreeSet<String> = SOURCES.iter().flat_map(|(s, from)| names(s, from)).collect();
    let told: BTreeSet<&str> = REASONS.iter().flat_map(|r| r.0.iter().copied()).collect();
    let known: BTreeSet<&str> = told.iter().chain(UNTOLD).chain(OTHER).copied().collect();
    assert_eq!(known.len(), told.len() + UNTOLD.len() + OTHER.len(), "a word in two lists");
    let silent: Vec<&String> = all.iter().filter(|r| !known.contains(r.as_str())).collect();
    assert!(silent.is_empty(), "no words for {silent:?}: add them to text::REASONS, or to UNTOLD");
    let gone: Vec<&&str> = known.iter().filter(|r| !all.contains(**r)).collect();
    assert!(gone.is_empty(), "words for {gone:?}, which nothing says any more");
}

#[test]
fn the_words_fit_the_page_and_every_reason_is_told_once() {
    let mut seen = BTreeSet::new();
    for (names, what, next) in REASONS {
        for n in *names {
            assert!(seen.insert(*n), "{n} twice");
            assert_eq!((reason(n)[0].as_str(), reason(n)[1].as_str()), (*what, *next));
        }
        for text in [what, next] {
            let w = Surface::text_width(text, TextSize::Body);
            assert!(w <= AVAILABLE, "{w} px of {AVAILABLE}: {text:?}");
        }
    }
    // the longest name the protocol carries (`REASON_MAX`), as the page shows an unknown one
    let long = reason(&"w".repeat(32));
    assert!(long[1].as_str().ends_with("ww"), "{}", long[1].as_str());
}
