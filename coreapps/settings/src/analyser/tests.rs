use super::*;
use crate::wifi::Addresses;
use lichen_sdk::system::{SavedNetwork, WifiAuth, WifiFail, WifiSta};
use std::vec::Vec;

fn ap(ssid: &[u8], rssi: i8, channel: u8) -> WifiNetwork {
    WifiNetwork::new(ssid, rssi, channel, WifiAuth::Wpa2).unwrap()
}

#[derive(Default)]
struct Radio {
    scan: Option<ScanState>,
    aps: Vec<WifiNetwork>,
    scans: u32,
    scan_err: Option<PortError>,
    reads: u32,
}

impl WifiPort for Radio {
    fn scan(&mut self) -> Result<(), PortError> {
        self.scans += 1;
        if let Some(e) = self.scan_err {
            return Err(e);
        }
        self.scan = Some(ScanState::Scanning);
        Ok(())
    }
    fn status(&mut self) -> Result<WifiStatus, PortError> {
        let scan = self.scan.ok_or(PortError::Unavailable)?;
        let n = self.aps.len() as u8;
        Ok(WifiStatus {
            sta: WifiSta::Off,
            fail: WifiFail::None,
            halted: false,
            wanted: false,
            rssi: 0,
            channel: 0,
            scan,
            scan_count: n,
        })
    }
    fn network(&mut self, i: u8) -> Result<Option<WifiNetwork>, PortError> {
        self.reads += 1;
        Ok(self.aps.get(usize::from(i)).copied())
    }
    fn join(&mut self, _: &[u8], _: &[u8]) -> Result<(), PortError> {
        unreachable!("the analyser never joins")
    }
    fn leave(&mut self) -> Result<(), PortError> {
        unreachable!("the analyser never leaves")
    }
    fn addresses(&mut self) -> Addresses {
        Addresses::default()
    }
    fn saved(&mut self, _: u8) -> Result<Option<SavedNetwork>, PortError> {
        Ok(None)
    }
    fn forget(&mut self, _: &[u8]) -> Result<(), PortError> {
        unreachable!("the analyser never forgets")
    }
    fn join_saved(&mut self, _: &[u8]) -> Result<(), PortError> {
        unreachable!("the analyser never joins")
    }
}

#[test]
fn channels_overlap_within_22_mhz() {
    assert_eq!(centre_mhz(1), Some(2412));
    assert_eq!(centre_mhz(13), Some(2472));
    assert_eq!(centre_mhz(14), Some(2484));
    assert_eq!((centre_mhz(0), centre_mhz(15), centre_mhz(36)), (None, None, None));
    assert!(overlaps(6, 6) && overlaps(6, 2) && overlaps(6, 10));
    assert!(!overlaps(6, 1) && !overlaps(6, 11) && !overlaps(1, 11), "1, 6 and 11 never overlap");
    assert!(overlaps(14, 13) && overlaps(14, 12) && !overlaps(14, 11), "14 sits 12 MHz above 13, 22 above 11");
    assert!(!overlaps(36, 36), "another band is not counted as 2.4 GHz air");
}

#[test]
fn every_ap_counts_where_it_is_and_near_it() {
    // two access points with one name (a mesh) and a hidden one: each takes air
    let aps = [ap(b"home", -45, 6), ap(b"home", -70, 6), ap(b"", -80, 1), ap(b"cafe", -60, 11), ap(b"5g", -50, 36)];
    let a = Analysis::of(&aps);
    assert_eq!((a.total, a.elsewhere), (5, 1));
    assert_eq!(a.channel(6), Some(&Channel { aps: 2, strongest: Some(-45), near: 2 }));
    assert_eq!(a.channel(1), Some(&Channel { aps: 1, strongest: Some(-80), near: 1 }));
    // channel 3 hears 1's (10 MHz apart) and 6's two (15 MHz): three access points share its air, none is on it
    assert_eq!(a.channel(3), Some(&Channel { aps: 0, strongest: None, near: 3 }));
    assert_eq!(a.channel(8).map(|c| c.near), Some(3), "6's two and 11's one");
    assert_eq!(a.channel(14).map(|c| c.near), Some(0), "11 is 22 MHz below 14: no shared air");
    assert_eq!(a.channel(0), None);
    assert_eq!(a.channel(15), None);
}

#[test]
fn the_quietest_of_1_6_11_is_by_shared_air_then_signal_then_number() {
    assert_eq!(Analysis::default().quietest(), None, "nothing heard: no advice");
    let a = Analysis::of(&[ap(b"a", -40, 1), ap(b"b", -40, 6), ap(b"c", -50, 6)]);
    assert_eq!(a.quietest(), Some(11), "nothing near 11");
    let a = Analysis::of(&[ap(b"a", -40, 1), ap(b"b", -80, 6), ap(b"c", -50, 11)]);
    assert_eq!(a.quietest(), Some(6), "one each: the weakest neighbour wins");
    let a = Analysis::of(&[ap(b"a", -60, 3)]);
    assert_eq!(a.quietest(), Some(11), "3 shares 1's and 6's air");
    let a = Analysis::of(&[ap(b"a", -60, 6)]);
    assert_eq!(a.quietest(), Some(1), "1 and 11 tie: the lower one");
}

#[test]
fn channel_14_shows_only_when_used() {
    assert_eq!(Analysis::of(&[ap(b"a", -60, 13)]).shown(), 13);
    assert_eq!(Analysis::of(&[ap(b"a", -60, 14)]).shown(), 14);
}

#[test]
fn bars_span_minus_100_to_minus_30_dbm() {
    assert_eq!(bar_permille(None), 0);
    assert_eq!(bar_permille(Some(-100)), 0);
    assert_eq!(bar_permille(Some(-128)), 0);
    assert_eq!(bar_permille(Some(-65)), 500);
    assert_eq!(bar_permille(Some(-30)), 1000);
    assert_eq!(bar_permille(Some(-10)), 1000);
    assert!(bar_permille(Some(-50)) > bar_permille(Some(-51)));
}

#[test]
fn counts_saturate_instead_of_wrapping() {
    let aps: Vec<WifiNetwork> = (0..300).map(|_| ap(b"x", -50, 6)).collect();
    let a = Analysis::of(&aps);
    assert_eq!((a.total, a.channel(6).unwrap().aps, a.channel(6).unwrap().near), (255, 255, 255));
}

#[test]
fn opening_takes_the_scan_the_radio_holds_without_asking() {
    let mut r = Radio { scan: Some(ScanState::Done), aps: vec![ap(b"a", -50, 1), ap(b"", -70, 6)], ..Radio::default() };
    let mut p = Analyser::new();
    p.open(&mut r, 1000);
    assert_eq!(r.scans, 0, "no scan asked");
    assert_eq!(p.scan(), Scan::Read(1000));
    assert_eq!(p.analysis().total, 2, "the hidden one too");
    assert_eq!(p.notice(), "");
}

#[test]
fn opening_without_a_scan_asks_once_and_reads_it_when_done() {
    let mut r = Radio { scan: Some(ScanState::Idle), ..Radio::default() };
    let mut p = Analyser::new();
    p.open(&mut r, 0);
    assert_eq!((r.scans, p.scanning()), (1, true));
    p.poll(&mut r, 600);
    assert!(p.scanning(), "still scanning");
    r.aps = vec![ap(b"a", -50, 11)];
    r.scan = Some(ScanState::Done);
    p.poll(&mut r, 700);
    assert!(p.scanning(), "read at most every POLL_MS");
    p.poll(&mut r, 1100);
    assert_eq!(p.scan(), Scan::Read(1100));
    assert_eq!(p.analysis().channel(11).unwrap().aps, 1);
    // opening again takes the held scan, asks nothing
    p.open(&mut r, 2000);
    assert_eq!(r.scans, 1);
}

#[test]
fn rescans_are_rate_limited() {
    let mut r = Radio { scan: Some(ScanState::Idle), ..Radio::default() };
    let mut p = Analyser::new();
    p.rescan(&mut r, 0);
    r.scan = Some(ScanState::Done);
    p.poll(&mut r, 600);
    p.rescan(&mut r, 5_000);
    assert_eq!(r.scans, 1, "under SCAN_GAP_MS since the last ask");
    assert!(p.notice().contains("a moment ago"));
    p.rescan(&mut r, SCAN_GAP_MS);
    assert_eq!(r.scans, 2);
    // a rescan while one runs asks nothing
    p.rescan(&mut r, 3 * SCAN_GAP_MS);
    assert_eq!(r.scans, 2);
}

#[test]
fn a_scan_that_fails_or_never_ends_says_why_and_keeps_the_last_bars() {
    let mut r = Radio { scan: Some(ScanState::Done), aps: vec![ap(b"a", -50, 1)], ..Radio::default() };
    let mut p = Analyser::new();
    p.open(&mut r, 0);
    p.rescan(&mut r, SCAN_GAP_MS);
    r.scan = Some(ScanState::Fault);
    p.poll(&mut r, SCAN_GAP_MS + POLL_MS);
    assert!(!p.scanning() && p.notice().contains("could not scan"));
    assert_eq!(p.analysis().total, 1, "the earlier scan's bars stay");
    // a scan that never ends
    p.rescan(&mut r, 3 * SCAN_GAP_MS);
    r.scan = Some(ScanState::Scanning);
    p.poll(&mut r, 3 * SCAN_GAP_MS + SCAN_TIMEOUT_MS + 1);
    assert!(!p.scanning() && p.notice().contains("did not finish"));
    // busy, and refused outright
    p.rescan(&mut r, 6 * SCAN_GAP_MS);
    r.scan = Some(ScanState::Busy);
    p.poll(&mut r, 6 * SCAN_GAP_MS + POLL_MS);
    assert!(p.notice().contains("while joining"));
    r.scan_err = Some(PortError::Unavailable);
    p.rescan(&mut r, 8 * SCAN_GAP_MS);
    assert!(!p.scanning() && p.notice().contains("not ready"));
}

#[test]
fn a_scan_the_kernel_dropped_ends_at_once() {
    let mut r = Radio { scan: Some(ScanState::Done), ..Radio::default() };
    let mut p = Analyser::new();
    p.open(&mut r, 0);
    p.rescan(&mut r, SCAN_GAP_MS);
    r.scan = Some(ScanState::Idle);
    p.poll(&mut r, SCAN_GAP_MS + POLL_MS);
    assert!(!p.scanning() && p.notice().contains("not ready"), "{}", p.notice());
}

#[test]
fn an_empty_scan_says_what_to_do() {
    let mut r = Radio { scan: Some(ScanState::Done), ..Radio::default() };
    let mut p = Analyser::new();
    p.open(&mut r, 0);
    assert_eq!(p.analysis().total, 0);
    assert!(p.notice().contains("press Enter"));
}

#[test]
fn a_list_past_the_radios_bound_is_read_only_that_far() {
    let aps: Vec<WifiNetwork> = (0..50).map(|i| ap(b"x", -50, (i % 13) as u8 + 1)).collect();
    let mut r = Radio { scan: Some(ScanState::Done), aps, ..Radio::default() };
    let mut p = Analyser::new();
    p.open(&mut r, 0);
    assert_eq!(p.analysis().total, APS_MAX);
    assert_eq!(r.reads, u32::from(APS_MAX));
}
