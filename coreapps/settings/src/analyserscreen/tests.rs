use super::*;
use crate::analyser::{Scan, SCAN_GAP_MS};
use crate::wifi::{Addresses, PortError};
use lichen_sdk::system::{SavedNetwork, ScanState, WifiAuth, WifiFail, WifiNetwork, WifiSta, WifiStatus};
use std::vec;
use std::vec::Vec;

const N: u32 = 720;

#[derive(Default)]
struct Radio {
    done: bool,
    aps: Vec<WifiNetwork>,
    scans: u32,
}

impl WifiPort for Radio {
    fn scan(&mut self) -> Result<(), PortError> {
        self.scans += 1;
        Ok(())
    }
    fn status(&mut self) -> Result<WifiStatus, PortError> {
        Ok(WifiStatus {
            sta: WifiSta::Off,
            fail: WifiFail::None,
            halted: false,
            wanted: false,
            rssi: 0,
            channel: 0,
            scan: if self.done { ScanState::Done } else { ScanState::Scanning },
            scan_count: self.aps.len() as u8,
        })
    }
    fn network(&mut self, i: u8) -> Result<Option<WifiNetwork>, PortError> {
        Ok(self.aps.get(usize::from(i)).copied())
    }
    fn join(&mut self, _: &[u8], _: &[u8]) -> Result<(), PortError> {
        unreachable!()
    }
    fn leave(&mut self) -> Result<(), PortError> {
        unreachable!()
    }
    fn addresses(&mut self) -> Addresses {
        Addresses::default()
    }
    fn saved(&mut self, _: u8) -> Result<Option<SavedNetwork>, PortError> {
        Ok(None)
    }
    fn forget(&mut self, _: &[u8]) -> Result<(), PortError> {
        unreachable!()
    }
    fn join_saved(&mut self, _: &[u8]) -> Result<(), PortError> {
        unreachable!()
    }
}

fn ap(rssi: i8, channel: u8) -> WifiNetwork {
    WifiNetwork::new(b"net", rssi, channel, WifiAuth::Wpa2).unwrap()
}

fn draw(page: &mut AnalyserScreen, buf: &mut [u16], press: Option<Press>, r: &mut Radio, now: u32) -> Frame {
    let mut s = Surface::new(buf, N, N, N as usize).unwrap();
    page.frame(&mut s, press, r, now)
}

#[test]
fn c_opens_the_page_from_the_list_and_nothing_else_does() {
    assert!(opens(Press::Char('c')) && opens(Press::Char('C')));
    assert!(!opens(Press::Char('x')) && !opens(Press::Key(Key::Enter)) && !opens(Press::Backspace));
}

#[test]
fn rows_say_in_words_what_the_bars_show() {
    let c = |aps, strongest, near| Channel { aps, strongest, near };
    assert_eq!(channel_value(&c(0, None, 0)).as_str(), "free");
    assert_eq!(channel_value(&c(0, None, 3)).as_str(), "none here, 3 near");
    assert_eq!(channel_value(&c(2, Some(-48), 5)).as_str(), "2 here, 3 near, -48 dBm", "the two are not counted twice");
    assert_eq!(channel_value(&c(1, Some(-74), 1)).as_str(), "1 here, -74 dBm", "alone on the air");
    assert_eq!(channel_label(11).as_str(), "Channel 11");
}

/// R2/R12: the longest label and value fit their columns on the 720 px panel.
#[test]
fn the_longest_row_fits_the_panel() {
    let label = channel_label(14);
    assert!(Surface::text_width(label.as_str(), TextSize::Body) <= COLS.0 - 8, "label");
    let worst = channel_value(&Channel { aps: 18, strongest: Some(-100), near: 36 });
    let room = N as i32 - 2 * MARGIN - COLS.0 - COLS.1 - 12;
    assert!(Surface::text_width(worst.as_str(), TextSize::Body) <= room, "{}", worst.as_str());
    let summary = "36 access points. Quietest of 1, 6 and 11: channel 11.";
    assert!(Surface::text_width(summary, TextSize::Body) <= N as i32 - 2 * MARGIN);
    assert!(Surface::text_width(HINT, TextSize::Body) <= N as i32 - 2 * MARGIN);
    // the list page's hint names the key and still fits
    let list = crate::wifiscreen::LIST_HINT;
    assert!(list.contains("C: channels") && Surface::text_width(list, TextSize::Body) <= N as i32 - 2 * MARGIN);
    // fourteen rows end above the notice line
    assert!(TOP + 14 * ROW_H <= N as i32 - 90);
}

#[test]
fn the_page_shows_the_held_scan_rescans_on_enter_and_leaves_on_back() {
    let mut r = Radio { done: true, aps: vec![ap(-40, 6), ap(-70, 1)], ..Radio::default() };
    let mut page = AnalyserScreen::new();
    let mut buf = vec![0u16; (N * N) as usize];
    page.open(&mut r, 0);
    let f = draw(&mut page, &mut buf, None, &mut r, 0);
    assert!(f.damage.is_some() && !f.exit);
    assert_eq!(page.analyser().analysis().total, 2);
    assert_eq!(r.scans, 0, "the held scan, none asked");
    // channel 6's bar (row 6) has sky in it, channel 13's (free) none
    let sky = sky_word();
    let row_mid = |c: i32| (TOP + (c - 1) * ROW_H + ROW_H / 2) as usize;
    let bar_x = (MARGIN + COLS.0 + 4) as usize;
    assert_eq!(buf[row_mid(6) * N as usize + bar_x], sky);
    assert_ne!(buf[row_mid(13) * N as usize + bar_x], sky);
    // an unchanged frame repaints nothing
    assert_eq!(draw(&mut page, &mut buf, None, &mut r, 100).damage, None);
    // Enter scans again once SCAN_GAP_MS passed
    r.done = false;
    draw(&mut page, &mut buf, Some(Press::Key(Key::Enter)), &mut r, SCAN_GAP_MS);
    assert_eq!(r.scans, 1);
    assert!(matches!(page.analyser().scan(), Scan::Asked(_)));
    let f = draw(&mut page, &mut buf, Some(Press::Key(Key::Back)), &mut r, SCAN_GAP_MS + 10);
    assert!(f.exit, "Back returns to the network list");
}

#[test]
fn an_empty_scan_says_what_to_do() {
    let mut r = Radio { done: true, ..Radio::default() };
    let mut page = AnalyserScreen::new();
    page.open(&mut r, 0);
    assert_eq!(summary_text(page.analyser()).as_str(), "No access points yet: press Enter to scan.");
}

#[test]
fn one_access_point_is_one() {
    for (n, line) in [
        (1, "1 access point. Quietest of 1, 6 and 11: channel 1."),
        (2, "2 access points. Quietest of 1, 6 and 11: channel 1."),
    ] {
        let mut r = Radio { done: true, aps: vec![ap(-74, 10); n], ..Radio::default() };
        let mut page = AnalyserScreen::new();
        page.open(&mut r, 0);
        page.poll(&mut r, SCAN_GAP_MS);
        assert_eq!(summary_text(page.analyser()).as_str(), line);
    }
}

/// The panel word of the bars' hue, read back from a one-pixel surface.
fn sky_word() -> u16 {
    let mut px = [0u16; 1];
    let mut s = Surface::new(&mut px, 1, 1, 1).unwrap();
    s.fill_rect(Rect::new(0, 0, 1, 1), Hue::Sky.colour());
    px[0]
}
