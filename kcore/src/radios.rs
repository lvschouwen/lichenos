//! The owner's radio switches (#952): airplane mode, Wi-Fi and LoRa, as saved in the settings store. This is the one
//! place that says whether the badge may use a radio; the Wi-Fi policy and the LoRa service are told what it says.
//!
//! **Fails towards off:** a state nobody has read yet allows nothing, a key that cannot be read or holds neither `0`
//! nor `1` turns its radio off (a damaged `radio.airplane` is airplane mode), and only a key that was never set takes
//! the fresh badge's default: airplane mode off, Wi-Fi and LoRa allowed. Airplane mode wins over the single switches.
use lichen_abi::svc::system::{RADIO_AIRPLANE, RADIO_LORA, RADIO_SWITCHES, RADIO_WIFI};

const LOADED: u8 = 0x80;
const AIRPLANE: u8 = 1;
const WIFI: u8 = 2;
const LORA: u8 = 4;

/// The three switches in one byte (the kernel keeps it in an atomic); zero is "not read yet".
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Switches(u8);

/// Whether `key` is one of the three a caller may write.
/// Inlined: resident `read_only` asks it, and the rest of this module is cold code.
#[inline(always)]
pub fn is_switch(key: &str) -> bool {
    RADIO_SWITCHES.contains(&key)
}

/// The values a switch may be written with: nothing else, and not the empty value that would delete it.
pub fn valid(value: &[u8]) -> bool {
    matches!(value, b"0" | b"1")
}

impl Switches {
    /// Not read yet: everything is off.
    pub const UNKNOWN: Switches = Switches(0);
    /// The saved state could not be read: airplane mode.
    pub const UNREADABLE: Switches = Switches(LOADED | AIRPLANE);
    /// A badge on which no switch was ever set.
    pub const FRESH: Switches = Switches(LOADED | WIFI | LORA);

    pub const fn from_bits(bits: u8) -> Switches {
        Switches(bits)
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    /// These switches with `key` as the store has it: `Ok(None)` never set, `Err` unreadable. Another key changes nothing,
    /// and switches not read yet stay unread.
    pub fn saved(self, key: &str, saved: Result<Option<&[u8]>, ()>) -> Switches {
        let (bit, fresh) = match key {
            RADIO_AIRPLANE => (AIRPLANE, false),
            RADIO_WIFI => (WIFI, true),
            RADIO_LORA => (LORA, true),
            _ => return self,
        };
        let on = match saved {
            Ok(None) => fresh,
            Ok(Some(b"0")) => false,
            Ok(Some(b"1")) => true,
            // damaged or unreadable: airplane mode on, a single switch off
            _ => bit == AIRPLANE,
        };
        match (self.0 & LOADED, on) {
            (0, _) => self,
            (_, true) => Switches(self.0 | bit),
            (_, false) => Switches(self.0 & !bit),
        }
    }

    pub const fn airplane(self) -> bool {
        self.0 & LOADED == 0 || self.0 & AIRPLANE != 0
    }

    /// Whether Wi-Fi may join and scan.
    pub const fn wifi(self) -> bool {
        !self.airplane() && self.0 & WIFI != 0
    }

    /// Whether LoRa may receive and send.
    pub const fn lora(self) -> bool {
        !self.airplane() && self.0 & LORA != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(airplane: Option<&str>, wifi: Option<&str>, lora: Option<&str>) -> Switches {
        [airplane, wifi, lora]
            .iter()
            .zip(RADIO_SWITCHES)
            .fold(Switches::FRESH, |s, (v, key)| s.saved(key, Ok(v.map(str::as_bytes))))
    }

    fn state(s: Switches) -> (bool, bool, bool) {
        (s.airplane(), s.wifi(), s.lora())
    }

    #[test]
    fn a_fresh_badge_is_as_before_and_an_unread_state_allows_nothing() {
        assert_eq!(state(read(None, None, None)), (false, true, true));
        assert_eq!(state(Switches::UNKNOWN), (true, false, false));
        assert_eq!(Switches::from_bits(0), Switches::UNKNOWN);
        assert_eq!(Switches::UNKNOWN.saved(RADIO_WIFI, Ok(Some(b"1"))), Switches::UNKNOWN);
    }

    #[test]
    fn saved_switches_apply_and_airplane_wins_and_gives_back() {
        assert_eq!(state(read(None, Some("0"), None)), (false, false, true));
        assert_eq!(state(read(None, None, Some("0"))), (false, true, false));
        for wifi in ["0", "1"] {
            for lora in ["0", "1"] {
                let air = read(Some("1"), Some(wifi), Some(lora));
                assert_eq!(state(air), (true, false, false));
                let off = air.saved(RADIO_AIRPLANE, Ok(Some(b"0")));
                assert_eq!(state(off), (false, wifi == "1", lora == "1"), "each goes back to its own switch");
            }
        }
    }

    #[test]
    fn a_damaged_or_unreadable_value_switches_off_never_on() {
        for bad in ["", "2", "on", "00", " 1"] {
            assert_eq!(state(read(Some(bad), None, None)), (true, false, false), "{bad:?}");
            assert_eq!(state(read(None, Some(bad), None)), (false, false, true), "{bad:?}");
            assert_eq!(state(read(None, None, Some(bad))), (false, true, false), "{bad:?}");
        }
        let unreadable = RADIO_SWITCHES.iter().fold(Switches::FRESH, |s, k| s.saved(k, Err(())));
        assert_eq!(state(unreadable), (true, false, false));
    }

    #[test]
    fn only_the_three_keys_and_the_two_values() {
        assert!(RADIO_SWITCHES.iter().all(|k| is_switch(k)));
        assert!(!is_switch("radio.bt") && !is_switch("radio.lora.key") && !is_switch("radio.wifi.psk"));
        assert!(valid(b"0") && valid(b"1"));
        assert!(!valid(b"") && !valid(b"2") && !valid(b"10"));
        assert_eq!(Switches::FRESH.saved("radio.bt", Ok(Some(b"0"))), Switches::FRESH);
    }
}
