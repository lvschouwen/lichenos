//! Every pinned hint of files fits the 720 px screen between its margins (docs/ui-standard.md R6): a hint cut at the edge hides a key.
use lichen_ui::{Surface, TextSize};

const AVAILABLE: i32 = 720 - 2 * 36;

#[test]
fn every_hint_fits_the_screen() {
    let hints: &[(&str, &str)] = &[
        ("lichen_files::screen::BROWSE_HINT", lichen_files::screen::BROWSE_HINT),
        ("lichen_files::screen::LONG_HINT", lichen_files::screen::LONG_HINT),
        ("lichen_files::screen::READING_HINT", lichen_files::screen::READING_HINT),
        ("lichen_files::screen::TOP_HINT", lichen_files::screen::TOP_HINT),
        ("lichen_files::screen::CHECK_HINT", lichen_files::screen::CHECK_HINT),
        ("lichen_files::screen::RUNNING_HINT", lichen_files::screen::RUNNING_HINT),
        ("lichen_files::screen::OVER_HINT", lichen_files::screen::OVER_HINT),
        ("lichen_files::screen::VIEW_HINT", lichen_files::screen::VIEW_HINT),
    ];
    for (name, text) in hints {
        let w = Surface::text_width(text, TextSize::Body);
        assert!(w <= AVAILABLE, "{name} is {w} px of {AVAILABLE}: {text:?}");
    }
}
