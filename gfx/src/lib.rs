//! First Light renderer (#684): pure drawing into a caller-owned 720x720 RGB565 framebuffer: the bring-up patterns
//! and the status screen (stage 6).
//!
//! No allocation, no hardware, no global state beyond the one-byte palette mode (`palette`). The kernel owns the PSRAM framebuffer and passes it in as a
//! slice plus a stride in pixels; every write is clipped to the panel and to the slice, so a short or oddly
//! strided buffer loses pixels but never panics and never writes elsewhere.
#![cfg_attr(not(test), no_std)]

mod banner;
mod bench;
mod commit;
mod compose;
mod font;
mod frame;
mod glyphs;
pub mod notices;
mod palette;
mod patterns;
pub mod service;
mod splash;
mod status;
mod text;
mod upright;
mod words;

pub use banner::{draw as draw_banner, rect as banner_rect};
pub use bench::{bench_fill, bench_status, fill_rect, frame_crc, Crc32, Fill, BAND_PX, BENCH_CRC};
pub use commit::{span, FrameMut, WriteBack, LINE};
pub use compose::{Canvas, Caps, Compositor, Damage, Error, Flip, Layout, Rect, BACKGROUND, DAMAGE_RECTS, SURFACES};
pub use font::{font_picture, font_source};
pub use frame::{to_phys, Frame, HEIGHT, WIDTH};
pub use glyphs::{cells, fit_cells, set_glyphs, text_cells, Source};
pub use palette::{mode, palette, set_from_setting, set_mode, Mode, Palette, DARK, LIGHT, SETTING_KEY};
pub use patterns::{render_bars, render_first_light, render_orientation, BAND, FIRST_LIGHT_PROBES};
pub use splash::{
    console_line, label_rect, render as render_splash, render_bar, render_failed, render_frame, render_label,
    render_segment, segment_rect, Draw, Outcome, Prog, Seg, Splash, Verdict, LABEL_MAX, LIMIT_MS, NAME_MAX, STEPS_MAX,
};
pub use status::{
    field_rect, fields, render_field, render_screen, Boot, Crash, Field, Refresh, Status, FIELDS, FIELD_MAX, PERIOD_MS,
    ROWS,
};
pub use text::{draw_text, text_width, Target};
pub use upright::{blit_text_panel, blit_text_upright, Clip};
pub use words::{split_line, two_lines, Words};
