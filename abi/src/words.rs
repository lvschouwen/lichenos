//! What a character of a stranger's text is, for whoever puts it on one line (`lichen_gfx::Words::clean` for what is
//! heard on the air, the kernel for a package's title): one set of rules for both.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Glyph {
    /// A break or a blank of any kind, the control characters included: one space, and none at the ends.
    Blank,
    /// Shows nothing but changes what is read (bidirectional controls, joiners, tags, variation selectors): dropped.
    Invisible,
    Shown,
}

pub fn glyph(c: char) -> Glyph {
    match c {
        '\0'..=' '
        | '\u{7F}'..='\u{A0}'
        | '\u{1680}'
        | '\u{2000}'..='\u{200A}'
        | '\u{2028}'
        | '\u{2029}'
        | '\u{202F}'
        | '\u{205F}'
        | '\u{2800}'
        | '\u{3000}' => Glyph::Blank,
        '\u{AD}'
        | '\u{34F}'
        | '\u{61C}'
        | '\u{115F}'
        | '\u{1160}'
        | '\u{17B4}'
        | '\u{17B5}'
        | '\u{180B}'..='\u{180F}'
        | '\u{200B}'..='\u{200F}'
        | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{206F}'
        | '\u{3164}'
        | '\u{FE00}'..='\u{FE0F}'
        | '\u{FEFF}'
        | '\u{FFA0}'
        | '\u{FFF0}'..='\u{FFFB}'
        | '\u{E0000}'..='\u{E0FFF}' => Glyph::Invisible,
        _ => Glyph::Shown,
    }
}
