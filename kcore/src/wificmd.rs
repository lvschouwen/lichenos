//! The Wi-Fi bench words (#871; a `sys-dev` image with the C6 manager): a person or the bench at the USB console.
//!
//! - `wifi scan`: ask the C6 for a scan; the result is a `c6 wifi: scan ...` line;
//! - `wifi list`: the networks of the last scan, one `wifi ap` line each (SSIDs and BSSIDs of the neighbours: read them on the
//!   bench, never paste them into a public issue);
//! - `wifi status`: the station's state, the last failure's kind (never a secret) and whether the P4 gave up;
//! - `wifi join`: send the wanted network again (the credentials are the image's own, from the bench's host file; there is no
//!   word that takes a passphrase) and clear a give-up;
//! - `wifi leave`: send LEAVE and drop the wish.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wifi {
    Scan,
    List,
    Status,
    Join,
    Leave,
}

pub fn is_wifi(line: &str) -> bool {
    matches!(line.split(' ').next(), Some("wifi"))
}

/// One line that `is_wifi`; the error is the reply's `reason=`.
pub fn parse(line: &str) -> Result<Wifi, &'static str> {
    const BAD: &str = "bad_wifi_cmd";
    let mut w = line.split(' ');
    if w.next() != Some("wifi") {
        return Err(BAD);
    }
    let verb = w.next().ok_or(BAD)?;
    if w.next().is_some() {
        return Err(BAD);
    }
    match verb {
        "scan" => Ok(Wifi::Scan),
        "list" => Ok(Wifi::List),
        "status" => Ok(Wifi::Status),
        "join" => Ok(Wifi::Join),
        "leave" => Ok(Wifi::Leave),
        _ => Err(BAD),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_and_nothing_that_carries_a_secret() {
        assert_eq!(parse("wifi scan"), Ok(Wifi::Scan));
        assert_eq!(parse("wifi list"), Ok(Wifi::List));
        assert_eq!(parse("wifi status"), Ok(Wifi::Status));
        assert_eq!(parse("wifi join"), Ok(Wifi::Join));
        assert_eq!(parse("wifi leave"), Ok(Wifi::Leave));
        for bad in ["wifi", "wifi join lab secret", "wifi join lab", "wifi scan now", "wifi connect", "wifi  scan"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(is_wifi("wifi nonsense") && !is_wifi("wifix scan") && !is_wifi("c6up status"));
    }
}
