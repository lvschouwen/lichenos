//! The Wi-Fi regulatory domain (#637, #638): what the station must run under, and whether what the driver reads back is it.
//! The kernel's radio thread sets [`NL`] and transmits only when [`holds`] says so.

/// The fields of the driver's country record that decide where it may transmit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Country {
    pub code: [u8; 2],
    pub first: u8,
    pub channels: u8,
    /// The record is used as it is. Otherwise the driver takes over the country an access point announces.
    pub manual: bool,
}

/// The Netherlands: 2.4 GHz channels 1 to 13, whatever an access point says.
pub const NL: Country = Country { code: *b"NL", first: 1, channels: 13, manual: true };

/// `got`: what the driver reads back after it was set, `None` when setting or reading failed. Anything but the whole of
/// [`NL`] is a no.
pub fn holds(got: Option<Country>) -> bool {
    got == Some(NL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_whole_record_read_back_lets_the_station_transmit() {
        assert!(holds(Some(NL)));
        assert!(!holds(None), "a driver that refused or said nothing");
        for got in [
            // the driver's own default, and other countries' bands
            Country { code: *b"01", first: 1, channels: 11, manual: false },
            Country { code: *b"US", ..NL },
            Country { code: *b"JP", channels: 14, ..NL },
            Country { channels: 14, ..NL },
            Country { channels: 11, ..NL },
            Country { first: 0, ..NL },
            Country { manual: false, ..NL },
            Country { code: [0; 2], first: 0, channels: 0, manual: false },
        ] {
            assert!(!holds(Some(got)), "{got:?}");
        }
    }
}
