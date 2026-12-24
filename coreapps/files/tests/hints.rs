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

/// The line above the hints, read from the source: everything that the model says, and every answer to a refusal.
#[test]
fn every_notice_fits_the_screen() {
    let src = include_str!("../src/model.rs");
    let answers = src.split("fn failure(").nth(1).and_then(|f| f.split("\n}\n").next()).unwrap();
    let literal = |t: &'static str| t.split('"').next().unwrap();
    let said = src.split("self.say(\"").skip(1).chain(answers.split("=> \"").skip(1)).map(literal);
    let texts: Vec<&str> = said.collect();
    assert!(texts.len() >= 12, "only {} found: did the model change its form?", texts.len());
    for text in texts {
        let w = Surface::text_width(text, TextSize::Body);
        assert!(w <= AVAILABLE, "{w} px of {AVAILABLE}: {text:?}");
    }
}
