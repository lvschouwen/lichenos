//! The typed settings: which keys exist, what values they take and how a step changes them. Values are ASCII decimal
//! numbers in the store (the same text the dev console's `setting set <key> <value>` writes), a flag is 0 or 1.
use crate::store::{Store, StoreError};

/// What a setting's value means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// 0 to 100 in `step`s.
    Percent {
        step: u16,
    },
    Toggle,
    /// A radio switch (#952): a toggle that is stored at once, and whose stored value that is neither 0 nor 1, or cannot be
    /// read, shows as `fail` (what the kernel does with it: that radio off).
    Switch {
        fail: u16,
    },
    /// One of these seconds, in order; 0 means never.
    Seconds(&'static [u16]),
    /// Shown, never changed here (Bluetooth: there is no stack yet, and the store refuses every writer).
    ReadOnlyFlag,
    /// One of these words, stored as text (`ui.theme`: dark or light); the value is the index. Up, Down and Enter
    /// all cycle: there is no ordering to clamp at.
    Choice(&'static [&'static str]),
    /// What the owner adds to the air sensor's temperature (#771), in steps of half a degree from -10.0 to +10.0 with
    /// `OFFSET_NONE` for nothing; stored as milli-degrees.
    Offset,
    /// Opens a page of its own (date and time, #863): Enter opens it, the arrows do nothing.
    Page,
    /// The Storage page (#836): a `Page` with no setting behind it, so nothing is read from or written to the store.
    Storage,
}

#[derive(Clone, Copy, Debug)]
pub struct Def {
    pub key: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    pub default: u16,
}

/// `lichen_ui::Mode::text()` of each mode, dark first: the default.
const THEMES: [&str; 2] = ["dark", "light"];
const TIMEOUTS: [u16; 6] = [15, 30, 60, 120, 300, 0];

/// The air sensor's correction: no key of the settings service but the sensor service's own (`CALIBRATE`).
pub const SENSOR_OFFSET: &str = "sensor.offset";
const OFFSET_STEP_MC: i32 = 500;
/// `Kind::Offset` without a correction, and its highest value.
pub const OFFSET_NONE: u16 = (lichen_sdk::sensor::OFFSET_MAX_MC / OFFSET_STEP_MC) as u16;
const OFFSET_TOP: u16 = 2 * OFFSET_NONE;

/// A `Kind::Offset` value in milli-degrees.
pub fn offset_mc(v: u16) -> i32 {
    (i32::from(v) - i32::from(OFFSET_NONE)) * OFFSET_STEP_MC
}

/// The settings the screen offers, in order: only keys that are public in the ABI (`PUBLIC_KEYS`), so what Settings
/// writes any app may read; and `SENSOR_OFFSET`, which every reading carries.
pub const DEFS: [Def; 18] = [
    Def { key: "display.brightness", label: "Screen brightness", kind: Kind::Percent { step: 10 }, default: 80 },
    Def { key: "display.timeout", label: "Screen off after", kind: Kind::Seconds(&TIMEOUTS), default: 60 },
    Def { key: "input.kbd_backlight", label: "Keyboard backlight", kind: Kind::Toggle, default: 0 },
    // the default is the audio service's (`lichen_audio::player::VOLUME_DEFAULT`)
    Def { key: "audio.volume", label: "Volume", kind: Kind::Percent { step: 10 }, default: 50 },
    Def { key: "radio.airplane", label: "Airplane mode", kind: Kind::Switch { fail: 1 }, default: 0 },
    Def { key: "radio.wifi", label: "Wi-Fi", kind: Kind::Switch { fail: 0 }, default: 1 },
    Def { key: "radio.lora", label: "LoRa", kind: Kind::Switch { fail: 0 }, default: 1 },
    Def { key: "radio.bt", label: "Bluetooth", kind: Kind::ReadOnlyFlag, default: 0 },
    Def { key: "time.zone", label: "Date and time", kind: Kind::Page, default: 0 },
    Def { key: "storage", label: "Storage", kind: Kind::Storage, default: 0 },
    Def { key: "ui.theme", label: "Theme", kind: Kind::Choice(&THEMES), default: 0 },
    Def { key: "input.pocket_lock", label: "Pocket lock", kind: Kind::Toggle, default: 0 },
    Def { key: "display.screensaver", label: "Clock when idle (30 s to 5 min)", kind: Kind::Toggle, default: 1 },
    Def { key: "display.status_led", label: "Status LED", kind: Kind::Toggle, default: 1 },
    Def { key: "ui.alerts", label: "Alerts", kind: Kind::Toggle, default: 1 },
    Def { key: "ui.alert_text", label: "Text in alerts", kind: Kind::Toggle, default: 1 },
    Def { key: "ui.alert_sound", label: "Notice sounds", kind: Kind::Toggle, default: 1 },
    Def { key: SENSOR_OFFSET, label: "Air temperature", kind: Kind::Offset, default: OFFSET_NONE },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Down,
    Up,
}

/// Why a change did not happen, for the notice line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeError {
    ReadOnly,
    /// The radio chip stays on its recovery image: there is nothing to switch.
    NoRadio,
    Store(StoreError),
    /// The store accepted the write but answers with something else: the value shown stays the stored one.
    NotApplied,
}

/// The next value of `kind` from `v`: `Up` and `Down` clamp for a percentage and a toggle, `wrap` makes them cycle
/// (Enter; the temperature's correction goes back to none). A value outside the kind (a stale or foreign one) is first brought back to a legal one.
pub fn step(kind: Kind, v: u16, dir: Dir, wrap: bool) -> u16 {
    match kind {
        Kind::Percent { step } => {
            let v = v.min(100) / step * step;
            match (dir, wrap) {
                (Dir::Up, _) if v + step <= 100 => v + step,
                (Dir::Up, true) => 0,
                (Dir::Up, false) => v,
                (Dir::Down, _) if v >= step => v - step,
                (Dir::Down, true) => 100 / step * step,
                (Dir::Down, false) => v,
            }
        }
        Kind::Toggle | Kind::Switch { .. } => u16::from(v == 0),
        Kind::Offset => match (dir, wrap) {
            (_, true) => OFFSET_NONE,
            (Dir::Up, false) => (v + 1).min(OFFSET_TOP),
            (Dir::Down, false) => v.min(OFFSET_TOP + 1).saturating_sub(1),
        },
        Kind::Seconds(list) => {
            let at = list.iter().position(|&s| s == v).unwrap_or(0);
            let n = list.len();
            let to = match (dir, wrap) {
                (Dir::Up, true) => (at + 1) % n,
                (Dir::Up, false) => (at + 1).min(n - 1),
                (Dir::Down, true) => (at + n - 1) % n,
                (Dir::Down, false) => at.saturating_sub(1),
            };
            list[to]
        }
        Kind::Choice(list) => ((v as usize + 1) % list.len().max(1)) as u16,
        Kind::ReadOnlyFlag | Kind::Page | Kind::Storage => v,
    }
}

fn parse(kind: Kind, bytes: &[u8]) -> Option<u16> {
    let text = core::str::from_utf8(bytes.trim_ascii()).ok()?;
    match kind {
        Kind::Choice(list) => list.iter().position(|w| *w == text).map(|i| i as u16),
        Kind::Offset => {
            let steps = text.parse::<i32>().ok()?.checked_div(OFFSET_STEP_MC)?;
            u16::try_from(steps + i32::from(OFFSET_NONE)).ok()
        }
        _ => text.parse().ok(),
    }
}

/// Whether `v` is a value `kind` can hold (a stored value that is not falls back to the default).
fn legal(kind: Kind, v: u16) -> bool {
    match kind {
        Kind::Percent { .. } => v <= 100,
        Kind::Toggle | Kind::Switch { .. } | Kind::ReadOnlyFlag | Kind::Page | Kind::Storage => v <= 1,
        Kind::Seconds(list) => list.contains(&v),
        Kind::Choice(list) => (v as usize) < list.len(),
        Kind::Offset => v <= OFFSET_TOP,
    }
}

/// The model: the values as last read, over a store. A step changes the shown value only; `commit` stores it, so a
/// value walked across ten steps is one write (the system service allows few, each can cost a flash erase).
pub struct Settings<S: Store> {
    store: S,
    values: [u16; DEFS.len()],
    /// The row stepped and not yet stored, with the value the store holds for it.
    pending: Option<(usize, u16)>,
    /// False once a read found the store not answering; the values are then the defaults.
    available: bool,
    /// False when the radio chip stayed on its recovery image at the last reload.
    radio: bool,
}

impl<S: Store> Settings<S> {
    pub fn new(store: S) -> Self {
        let mut s = Settings { store, values: [0; DEFS.len()], pending: None, available: true, radio: true };
        s.reload();
        s
    }

    /// Reads every value again. A key not set, or holding something the kind cannot take, is its default.
    pub fn reload(&mut self) {
        self.available = true;
        self.pending = None;
        self.radio = self.store.radio();
        for (i, d) in DEFS.iter().enumerate() {
            if d.kind == Kind::Storage {
                continue;
            }
            let mut buf = [0u8; 16];
            let damaged = match d.kind {
                Kind::Switch { fail } => fail,
                _ => d.default,
            };
            self.values[i] = match self.store.get(d.key, &mut buf) {
                Ok(n) => parse(d.kind, &buf[..n]).filter(|&v| legal(d.kind, v)).unwrap_or(damaged),
                Err(StoreError::NotSet | StoreError::Denied) => d.default,
                Err(_) => {
                    self.available = false;
                    damaged
                }
            };
        }
    }

    /// False when the store did not answer at the last reload or change.
    pub fn available(&self) -> bool {
        self.available
    }
    /// Whether row `i` can do what it says: not a radio's own switch while its chip runs the recovery image.
    pub fn works(&self, i: usize) -> bool {
        self.radio || DEFS[i].kind != (Kind::Switch { fail: 0 })
    }
    pub fn value(&self, i: usize) -> u16 {
        self.values[i]
    }
    pub fn store(&mut self) -> &mut S {
        &mut self.store
    }

    /// Whether a stepped value still waits to be stored.
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Steps setting `i` for the screen only. A row stepped before and not stored yet is stored first; when that
    /// fails, `i` is not stepped.
    pub fn nudge(&mut self, i: usize, dir: Dir, wrap: bool) -> Result<u16, ChangeError> {
        let d = DEFS[i];
        if matches!(d.kind, Kind::ReadOnlyFlag | Kind::Page | Kind::Storage) {
            return Err(ChangeError::ReadOnly);
        }
        if !self.works(i) {
            return Err(ChangeError::NoRadio);
        }
        if self.pending.is_some_and(|(other, _)| other != i) {
            self.commit()?;
        }
        let stored = self.pending.map_or(self.values[i], |(_, was)| was);
        let to = step(d.kind, self.values[i], dir, wrap);
        self.values[i] = to;
        self.pending = (to != stored).then_some((i, stored));
        Ok(to)
    }

    /// Stores the waiting value and reads it back: the value kept is what the store says it holds. `Busy` keeps it
    /// waiting for the next try; any other failure puts the stored value back on the screen.
    pub fn commit(&mut self) -> Result<(), ChangeError> {
        let Some((i, was)) = self.pending else { return Ok(()) };
        let r = self.write(i);
        if r != Err(ChangeError::Store(StoreError::Busy)) {
            self.pending = None;
            if r.is_err() {
                self.values[i] = was;
            }
        }
        r
    }

    /// `nudge` and `commit` at once. A change that did not stick leaves the shown value as it was.
    pub fn change(&mut self, i: usize, dir: Dir, wrap: bool) -> Result<u16, ChangeError> {
        self.nudge(i, dir, wrap)?;
        self.commit()?;
        Ok(self.values[i])
    }

    fn write(&mut self, i: usize) -> Result<(), ChangeError> {
        let d = DEFS[i];
        let to = self.values[i];
        let mut text = [0u8; 8];
        let n = match d.kind {
            Kind::Offset => {
                let mc = offset_mc(to);
                let sign = usize::from(mc < 0);
                text[0] = b'-';
                sign + fmt_u16(mc.unsigned_abs() as u16, &mut text[sign..])
            }
            _ => fmt_u16(to, &mut text),
        };
        let value = match d.kind {
            Kind::Choice(list) => list.get(to as usize).map_or(&[][..], |w| w.as_bytes()),
            _ => &text[..n],
        };
        if let Err(e) = self.store.set(d.key, value) {
            self.available = e != StoreError::Unavailable;
            return Err(ChangeError::Store(e));
        }
        let mut buf = [0u8; 16];
        let n = self.store.get(d.key, &mut buf).map_err(ChangeError::Store)?;
        match parse(d.kind, &buf[..n]) {
            Some(v) if v == to => Ok(()),
            _ => Err(ChangeError::NotApplied),
        }
    }
}

fn fmt_u16(mut v: u16, out: &mut [u8]) -> usize {
    let mut tmp = [0u8; 5];
    let mut n = 0;
    loop {
        tmp[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
        if v == 0 {
            break;
        }
    }
    for (o, t) in out.iter_mut().zip(tmp[..n].iter().rev()) {
        *o = *t;
    }
    n
}
