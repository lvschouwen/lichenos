//! Every pinned hint of settings fits the 720 px screen between its margins (docs/ui-standard.md R6): a hint cut at the edge hides a key.
use lichen_ui::{Surface, TextSize};

const AVAILABLE: i32 = 720 - 2 * 36;

#[test]
fn every_hint_fits_the_screen() {
    let hints: &[(&str, &str)] = &[
        ("lichen_settings::screen::HINT", lichen_settings::screen::HINT),
        ("lichen_settings::screen::NO_RADIO", lichen_settings::screen::NO_RADIO),
        ("lichen_settings::timepage::HINT", lichen_settings::timepage::HINT),
        ("lichen_settings::wifiscreen::LIST_HINT", lichen_settings::wifiscreen::LIST_HINT),
        ("lichen_settings::wifiscreen::SAVED_HINT", lichen_settings::wifiscreen::SAVED_HINT),
        ("lichen_settings::wifiscreen::ENTRY_HINT", lichen_settings::wifiscreen::ENTRY_HINT),
        ("lichen_settings::analyserscreen::HINT", lichen_settings::analyserscreen::HINT),
    ];
    for (name, text) in hints {
        let w = Surface::text_width(text, TextSize::Body);
        assert!(w <= AVAILABLE, "{name} is {w} px of {AVAILABLE}: {text:?}");
    }
}
