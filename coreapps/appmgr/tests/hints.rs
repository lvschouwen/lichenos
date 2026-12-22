//! Every pinned hint of appmgr fits the 720 px screen between its margins (docs/ui-standard.md R6): a hint cut at the edge hides a key.
use lichen_ui::{Surface, TextSize};

const AVAILABLE: i32 = 720 - 2 * 36;

#[test]
fn every_hint_fits_the_screen() {
    let hints: &[(&str, &str)] = &[
        ("lichen_appmgr::screen::HINT", lichen_appmgr::screen::HINT),
        ("lichen_appmgr::screen::DETAIL_HINT", lichen_appmgr::screen::DETAIL_HINT),
        ("lichen_appmgr::publishers::HINT", lichen_appmgr::publishers::HINT),
        ("lichen_appmgr::publishers::DETAIL_HINT", lichen_appmgr::publishers::DETAIL_HINT),
        ("lichen_appmgr::install::HINT", lichen_appmgr::install::HINT),
        ("lichen_appmgr::root::HINT", lichen_appmgr::root::HINT),
    ];
    for (name, text) in hints {
        let w = Surface::text_width(text, TextSize::Body);
        assert!(w <= AVAILABLE, "{name} is {w} px of {AVAILABLE}: {text:?}");
    }
}
