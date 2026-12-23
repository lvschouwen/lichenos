//! Every pinned line of notices fits the 720 px screen between its margins (docs/ui-standard.md R6).
use lichen_notices::screen::{CONFIRM, FAILED, HINT, HINT2, HINT_EMPTY, NOT_OPENED, NO_APP};
use lichen_ui::{Surface, TextSize};

#[test]
fn every_hint_fits_the_screen() {
    for text in [HINT, HINT2, HINT_EMPTY, CONFIRM, FAILED, NO_APP, NOT_OPENED] {
        let w = Surface::text_width(text, TextSize::Body);
        assert!(w <= 720 - 2 * 36, "{w} px: {text:?}");
    }
}
