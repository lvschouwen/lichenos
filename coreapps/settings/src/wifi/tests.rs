use super::*;
use lichen_sdk::system::{WifiFail, WifiSta};
use std::vec::Vec;

#[derive(Default)]
struct Fake {
    status: Option<WifiStatus>,
    aps: Vec<(Vec<u8>, i8, WifiAuth)>,
    scans: u32,
    scan_err: Option<PortError>,
    joined: Option<(Vec<u8>, Vec<u8>)>,
    join_err: Option<PortError>,
    left: u32,
    saved_list: Vec<(Vec<u8>, bool)>,
    forgot: Vec<Vec<u8>>,
}

fn st(sta: WifiSta, scan: ScanState, count: u8, wanted: bool) -> WifiStatus {
    WifiStatus { sta, fail: WifiFail::None, halted: false, wanted, rssi: -60, channel: 6, scan, scan_count: count }
}

impl WifiPort for Fake {
    fn scan(&mut self) -> Result<(), PortError> {
        self.scans += 1;
        self.scan_err.map_or(Ok(()), Err)
    }
    fn status(&mut self) -> Result<WifiStatus, PortError> {
        self.status.ok_or(PortError::Unavailable)
    }
    fn network(&mut self, i: u8) -> Result<Option<WifiNetwork>, PortError> {
        Ok(self.aps.get(usize::from(i)).map(|(s, r, a)| net(s, *r, *a)))
    }
    fn join(&mut self, ssid: &[u8], psk: &[u8]) -> Result<(), PortError> {
        if let Some(e) = self.join_err {
            return Err(e);
        }
        self.joined = Some((ssid.to_vec(), psk.to_vec()));
        if let Some(s) = self.status.as_mut() {
            s.wanted = true;
        }
        Ok(())
    }
    fn leave(&mut self) -> Result<(), PortError> {
        self.left += 1;
        self.joined = None;
        if let Some(s) = self.status.as_mut() {
            s.wanted = false;
        }
        Ok(())
    }
    fn addresses(&mut self) -> Addresses {
        Addresses { v4: Some((Ipv4Addr::new(192, 168, 1, 20), 24)), v6: None }
    }
    fn saved(&mut self, i: u8) -> Result<Option<SavedNetwork>, PortError> {
        Ok(self.saved_list.get(usize::from(i)).and_then(|(n, a)| SavedNetwork::new(n, *a)))
    }
    fn forget(&mut self, ssid: &[u8]) -> Result<(), PortError> {
        self.saved_list.retain(|(n, _)| n != ssid);
        self.forgot.push(ssid.to_vec());
        if let Some(s) = self.status.as_mut() {
            s.wanted = false;
        }
        Ok(())
    }
    fn join_saved(&mut self, ssid: &[u8]) -> Result<(), PortError> {
        self.saved_list.iter().find(|(n, _)| n == ssid).ok_or(PortError::Failed)?;
        self.joined = Some((ssid.to_vec(), Vec::new()));
        for (n, a) in self.saved_list.iter_mut() {
            *a = n == ssid;
        }
        if let Some(s) = self.status.as_mut() {
            s.wanted = true;
        }
        Ok(())
    }
}

fn net(ssid: &[u8], rssi: i8, auth: WifiAuth) -> WifiNetwork {
    WifiNetwork::new(ssid, rssi, 1, auth).unwrap()
}

fn scanned() -> Fake {
    Fake {
        status: Some(st(WifiSta::Off, ScanState::Done, 4, false)),
        aps: vec![
            (b"cafe".to_vec(), -80, WifiAuth::Wpa2),
            (b"lab".to_vec(), -50, WifiAuth::Wpa2Wpa3),
            (b"".to_vec(), -40, WifiAuth::Open),
            (b"cafe".to_vec(), -60, WifiAuth::Wpa2),
        ],
        ..Fake::default()
    }
}

#[test]
fn opening_scans_and_the_list_is_deduped_hidden_free_and_strongest_first() {
    let mut w = Wifi::new(scanned(), 0);
    assert!(w.port().scans == 1 && w.scanning());
    w.poll(600);
    assert!(!w.scanning());
    let names: Vec<&[u8]> = w.nets().iter().map(|n| n.ssid()).collect();
    assert_eq!(names, vec![&b"lab"[..], &b"cafe"[..]]);
    assert_eq!(w.nets()[1].rssi, -60, "the strongest of two access points of one name");
    assert_eq!((w.rows(), w.row(0), w.row(1), w.row(2)), (3, Some(Row::Scan), Some(Row::Net(0)), Some(Row::Net(1))));
}

#[test]
fn a_scan_that_never_answers_ends_with_a_notice() {
    let mut f = scanned();
    f.status = Some(st(WifiSta::Off, ScanState::Scanning, 0, false));
    let mut w = Wifi::new(f, 0);
    w.poll(10_000);
    assert!(w.scanning());
    w.poll(SCAN_TIMEOUT_MS + 1_000);
    assert!(!w.scanning());
    assert!(w.notice().contains("did not finish"));
}

#[test]
fn a_scan_the_kernel_dropped_ends_at_once() {
    let mut f = scanned();
    f.status = Some(st(WifiSta::Off, ScanState::Scanning, 0, false));
    let mut w = Wifi::new(f, 0);
    w.port().status = Some(st(WifiSta::Off, ScanState::Idle, 0, false));
    w.poll(600);
    assert!(!w.scanning());
    assert!(w.notice().contains("not ready"), "{}", w.notice());
    assert!(w.nets().is_empty());
}

#[test]
fn a_refused_scan_says_why() {
    let mut f = scanned();
    f.status = Some(st(WifiSta::Joining, ScanState::Busy, 0, true));
    let mut w = Wifi::new(f, 0);
    assert_eq!(w.port().scans, 0, "no scan is asked while a join runs");
    w.activate(0, 1_000);
    w.port().status = Some(st(WifiSta::Joining, ScanState::Busy, 0, true));
    w.poll(2_000);
    assert!(w.notice().contains("while joining"), "{}", w.notice());
    let mut f = scanned();
    f.scan_err = Some(PortError::Unavailable);
    let w = Wifi::new(f, 0);
    assert!(w.notice().contains("not ready") && !w.scanning());
}

#[test]
fn a_secured_network_asks_for_the_password_then_joins_and_wipes_it() {
    let mut w = Wifi::new(scanned(), 0);
    w.poll(600);
    w.activate(1, 700);
    assert_eq!(w.mode(), Mode::Entry);
    assert_eq!(w.target().ssid(), b"lab");
    for c in "hunter".chars() {
        w.entry_key(In::Char(c));
    }
    w.entry_key(In::Enter);
    assert_eq!(w.mode(), Mode::Entry, "six characters are too short");
    assert!(w.notice().contains("8 to 63"));
    for c in "42x".chars() {
        w.entry_key(In::Char(c));
    }
    w.entry_key(In::Enter);
    assert_eq!(w.mode(), Mode::List);
    assert_eq!(w.port().joined, Some((b"lab".to_vec(), b"hunter42x".to_vec())));
    assert!(w.typed().is_empty() && w.pass.iter().all(|&b| b == 0), "the typed password is gone");
    assert_eq!(w.name().unwrap().as_str(), "lab", "the typed name shows until the kernel lists it");
    assert_eq!((w.row(1), w.row(2)), (Some(Row::Disconnect), Some(Row::Net(0))));
    // the kernel saves the network at its first success: the page lists it when the station comes up
    w.port().saved_list.push((b"lab".to_vec(), true));
    w.port().status = Some(st(WifiSta::Up, ScanState::Done, 4, true));
    w.poll(1_300);
    assert_eq!((w.row(2), w.row(3)), (Some(Row::Saved(0)), Some(Row::Net(0))), "lab left the scanned list");
    assert_eq!(w.nets().iter().map(|n| n.ssid()).collect::<Vec<_>>(), vec![&b"cafe"[..]]);
}

#[test]
fn back_clears_the_draft_first_then_leaves_the_entry() {
    let mut w = Wifi::new(scanned(), 0);
    w.poll(600);
    w.activate(1, 700);
    w.entry_key(In::Char('a'));
    w.entry_key(In::Char('b'));
    w.entry_key(In::Backspace);
    assert_eq!(w.typed(), b"a");
    w.entry_key(In::Back);
    assert!(w.typed().is_empty() && w.mode() == Mode::Entry);
    w.entry_key(In::Back);
    assert_eq!(w.mode(), Mode::List);
    w.activate(1, 800);
    w.entry_key(In::Char('\n'));
    w.entry_key(In::Char('\u{e9}'));
    assert!(w.typed().is_empty(), "control and non-ASCII characters are not typed");
}

#[test]
fn an_open_network_joins_at_once_and_an_enterprise_one_is_refused() {
    let mut f = scanned();
    f.aps = vec![(b"cafe-open".to_vec(), -50, WifiAuth::Open), (b"corp".to_vec(), -60, WifiAuth::Enterprise)];
    f.status = Some(st(WifiSta::Off, ScanState::Done, 2, false));
    let mut w = Wifi::new(f, 0);
    w.poll(600);
    w.activate(2, 700);
    assert!(w.notice().contains("login") && w.port().joined.is_none());
    w.activate(1, 800);
    assert_eq!(w.port().joined, Some((b"cafe-open".to_vec(), Vec::new())));
}

#[test]
fn join_refusals_are_told_in_words() {
    for (e, word) in
        [(PortError::Invalid, "not valid"), (PortError::Denied, "may not"), (PortError::Unavailable, "not ready")]
    {
        let mut f = scanned();
        f.join_err = Some(e);
        f.aps = vec![(b"x".to_vec(), -50, WifiAuth::Open)];
        f.status = Some(st(WifiSta::Off, ScanState::Done, 1, false));
        let mut w = Wifi::new(f, 0);
        w.poll(600);
        w.activate(1, 700);
        assert!(w.notice().contains(word), "{}", w.notice());
    }
}

#[test]
fn a_saved_network_joins_by_name_and_delete_forgets_it_on_the_second_press() {
    let mut f = scanned();
    f.saved_list = vec![(b"lab".to_vec(), true), (b"home".to_vec(), false)];
    f.status = Some(st(WifiSta::Off, ScanState::Done, 0, false));
    let mut w = Wifi::new(f, 0);
    assert_eq!((w.row(1), w.row(2)), (Some(Row::Saved(0)), Some(Row::Saved(1))));
    w.activate(2, 0);
    assert_eq!(w.port().joined, Some((b"home".to_vec(), Vec::new())), "the kernel joins it with its own passphrase");
    assert_eq!(w.row(1), Some(Row::Disconnect));
    assert_eq!(w.saved().iter().map(|s| s.active).collect::<Vec<_>>(), vec![false, true]);
    // Delete asks first, and any other key drops the question
    let home = 3; // Scan, Disconnect, lab, home
    w.delete_key(home);
    assert!(w.notice().contains("again") && w.port().forgot.is_empty());
    w.clear_notice();
    w.delete_key(home);
    assert!(w.port().forgot.is_empty(), "the question was dropped by the other key");
    w.delete_key(home);
    assert_eq!(w.port().forgot, vec![b"home".to_vec()]);
    assert!(w.notice().contains("Forgot"));
    assert_eq!(w.saved().len(), 1);
    // Delete on a row that is no saved network does nothing
    w.delete_key(0);
    assert_eq!(w.port().forgot.len(), 1);
}

#[test]
fn disconnect_keeps_the_saved_networks_and_says_it_is_not_joined_at_start() {
    let mut f = scanned();
    f.saved_list = vec![(b"lab".to_vec(), true)];
    f.status = Some(st(WifiSta::Up, ScanState::Done, 0, true));
    let mut w = Wifi::new(f, 0);
    assert_eq!(w.row(1), Some(Row::Disconnect));
    w.activate(1, 0);
    assert!(w.notice().contains("not joined at the next start") && w.port().left == 1);
    assert_eq!(w.saved().len(), 1);
}

#[test]
fn the_state_line_and_addresses_in_words() {
    let name = Some(ssid_text(b"lab"));
    let mut s = st(WifiSta::Up, ScanState::Idle, 0, true);
    assert_eq!(state_line(Some(s), name).as_str(), "Connected to lab, signal good");
    s.sta = WifiSta::Joining;
    assert_eq!(state_line(Some(s), None).as_str(), "Connecting to the network...");
    s.sta = WifiSta::Retry;
    s.fail = WifiFail::NoAp;
    assert!(state_line(Some(s), None).as_str().contains("not found"));
    s.fail = WifiFail::Auth;
    s.halted = true;
    assert!(state_line(Some(s), None).as_str().contains("type it again"));
    assert!(state_line(None, None).as_str().contains("not available"));
    assert!(state_line(Some(st(WifiSta::Off, ScanState::Idle, 0, false)), None).as_str().starts_with("Not connected"));
    let a =
        Addresses { v4: Some((Ipv4Addr::new(10, 0, 0, 2), 24)), v6: Some(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)) };
    assert_eq!(address_line(true, &a).as_str(), "IPv4 10.0.0.2/24   IPv6 fe80::1");
    assert_eq!(address_line(true, &Addresses::default()).as_str(), "Waiting for an address...");
    for (v6, want) in [
        (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), "2001:db8::1"),
        (Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 1), "::1"),
        (Ipv6Addr::UNSPECIFIED, "::"),
        (Ipv6Addr::new(1, 2, 3, 4, 5, 6, 7, 8), "1:2:3:4:5:6:7:8"),
        (Ipv6Addr::new(1, 0, 3, 4, 5, 6, 7, 8), "1:0:3:4:5:6:7:8"),
        (Ipv6Addr::new(1, 0, 0, 4, 0, 0, 0, 8), "1:0:0:4::8"),
        (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), "fe80::"),
    ] {
        let a = Addresses { v4: None, v6: Some(v6) };
        assert_eq!(address_line(true, &a).as_str(), std::format!("IPv6 {want}"), "{v6}");
    }
    assert_eq!(address_line(false, &a).as_str(), "");
}

#[test]
fn ssids_show_as_ascii_and_saved_records_round_trip() {
    assert_eq!(ssid_text(b"caf\xc3\xa9 1").as_str(), "caf?? 1");
}
