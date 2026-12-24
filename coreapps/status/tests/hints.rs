//! Every pinned hint of status fits the 720 px screen between its margins (docs/ui-standard.md R6): a hint cut at the edge hides a key.
use lichen_ui::{Surface, TextSize};

const AVAILABLE: i32 = 720 - 2 * 36;

#[test]
fn every_hint_fits_the_screen() {
    let hints: &[(&str, &str)] = &[
        ("lichen_status::screen::HINT", lichen_status::screen::HINT),
        ("lichen_status::screen::RECOVERY", lichen_status::screen::RECOVERY),
        ("lichen_status::screen::RECOVERY_HELD", lichen_status::screen::RECOVERY_HELD),
        ("lichen_status::screen::RECOVERY_SPENT", lichen_status::screen::RECOVERY_SPENT),
        ("lichen_status::power::HINT", lichen_status::power::HINT),
        ("lichen_status::info::HINT", lichen_status::info::HINT),
    ];
    for (name, text) in hints {
        let w = Surface::text_width(text, TextSize::Body);
        assert!(w <= AVAILABLE, "{name} is {w} px of {AVAILABLE}: {text:?}");
    }
}
