//! Home, the launcher core app (#635): an SDK app on `lichen-sdk` and `lichen-ui`, the poster-wall look of #652.
//! The screen logic is `no_std` and host-tested over a `Platform` seam (app list, status, launch); `SdkPlatform` is
//! that seam over the public SDK clients, tested on the SDK's `MockOs`.
#![cfg_attr(not(test), no_std)]

pub mod apps;
pub mod home;
pub mod keys;
pub mod platform;
pub mod present;

pub use home::Home;
pub use platform::{Platform, SdkPlatform};

#[cfg(test)]
mod tests {
    use super::keys::ui_key;
    use lichen_ui::Key;

    #[test]
    fn hid_codes_map_to_ui_keys() {
        assert_eq!(ui_key(0x51), Some(Key::Down));
        assert_eq!(ui_key(0x52), Some(Key::Up));
        assert_eq!(ui_key(0x4F), Some(Key::Right));
        assert_eq!(ui_key(0x50), Some(Key::Left));
        assert_eq!(ui_key(0x28), Some(Key::Enter));
        assert_eq!(ui_key(0x29), Some(Key::Back));
        assert_eq!(ui_key(0x04), None);
    }
}
