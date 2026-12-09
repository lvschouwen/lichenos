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
    /// One of these seconds, in order; 0 means never.
    Seconds(&'static [u16]),
    /// Shown, never changed here (the radio keys: the store refuses every writer).
    ReadOnlyFlag,
}

#[derive(Clone, Copy, Debug)]
pub struct Def {
    pub key: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    pub default: u16,
}

const TIMEOUTS: [u16; 6] = [15, 30, 60, 120, 300, 0];

/// The settings the screen offers, in order: only keys that are public in the ABI (`PUBLIC_KEYS`), so what Settings
/// writes any app may read.
pub const DEFS: [Def; 8] = [
    Def { key: "display.brightness", label: "Screen brightness", kind: Kind::Percent { step: 10 }, default: 80 },
    Def { key: "display.timeout", label: "Screen off after", kind: Kind::Seconds(&TIMEOUTS), default: 60 },
    Def { key: "audio.volume", label: "Volume", kind: Kind::Percent { step: 10 }, default: 50 },
    Def { key: "input.kbd_backlight", label: "Keyboard backlight", kind: Kind::Toggle, default: 0 },
    Def { key: "radio.airplane", label: "Airplane mode", kind: Kind::ReadOnlyFlag, default: 0 },
    Def { key: "radio.wifi", label: "Wi-Fi", kind: Kind::ReadOnlyFlag, default: 0 },
    Def { key: "radio.lora", label: "LoRa", kind: Kind::ReadOnlyFlag, default: 0 },
    Def { key: "radio.bt", label: "Bluetooth", kind: Kind::ReadOnlyFlag, default: 0 },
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
    Store(StoreError),
    /// The store accepted the write but answers with something else: the value shown stays the stored one.
    NotApplied,
}

/// The next value of `kind` from `v`: `Up` and `Down` clamp for a percentage and a toggle, `wrap` makes them cycle
/// (Enter). A value outside the kind (a stale or foreign one) is first brought back to a legal one.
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
        Kind::Toggle => u16::from(v == 0),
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
        Kind::ReadOnlyFlag => v,
    }
}

fn parse(bytes: &[u8]) -> Option<u16> {
    core::str::from_utf8(bytes).ok()?.trim().parse().ok()
}

/// Whether `v` is a value `kind` can hold (a stored value that is not falls back to the default).
fn legal(kind: Kind, v: u16) -> bool {
    match kind {
        Kind::Percent { .. } => v <= 100,
        Kind::Toggle | Kind::ReadOnlyFlag => v <= 1,
        Kind::Seconds(list) => list.contains(&v),
    }
}

/// The model: the values as last read, over a store.
pub struct Settings<S: Store> {
    store: S,
    values: [u16; DEFS.len()],
    /// False once a read found the store not answering; the values are then the defaults.
    available: bool,
}

impl<S: Store> Settings<S> {
    pub fn new(store: S) -> Self {
        let mut s = Settings { store, values: [0; DEFS.len()], available: true };
        s.reload();
        s
    }

    /// Reads every value again. A key not set, or holding something the kind cannot take, is its default.
    pub fn reload(&mut self) {
        self.available = true;
        for (i, d) in DEFS.iter().enumerate() {
            let mut buf = [0u8; 16];
            self.values[i] = match self.store.get(d.key, &mut buf) {
                Ok(n) => parse(&buf[..n]).filter(|&v| legal(d.kind, v)).unwrap_or(d.default),
                Err(StoreError::NotSet | StoreError::Denied) => d.default,
                Err(_) => {
                    self.available = false;
                    d.default
                }
            };
        }
    }

    /// False when the store did not answer at the last reload or change.
    pub fn available(&self) -> bool {
        self.available
    }
    pub fn value(&self, i: usize) -> u16 {
        self.values[i]
    }
    pub fn store(&mut self) -> &mut S {
        &mut self.store
    }

    /// Steps setting `i` and stores it, then reads it back: the value kept is what the store says it holds. A change
    /// that did not stick leaves the shown value as it was.
    pub fn change(&mut self, i: usize, dir: Dir, wrap: bool) -> Result<u16, ChangeError> {
        let d = DEFS[i];
        if d.kind == Kind::ReadOnlyFlag {
            return Err(ChangeError::ReadOnly);
        }
        let to = step(d.kind, self.values[i], dir, wrap);
        if to == self.values[i] {
            return Ok(to);
        }
        let mut text = [0u8; 8];
        let n = fmt_u16(to, &mut text);
        if let Err(e) = self.store.set(d.key, &text[..n]) {
            self.available = e != StoreError::Unavailable;
            return Err(ChangeError::Store(e));
        }
        let mut buf = [0u8; 16];
        let n = self.store.get(d.key, &mut buf).map_err(ChangeError::Store)?;
        match parse(&buf[..n]) {
            Some(v) if v == to => {
                self.values[i] = to;
                Ok(to)
            }
            _ => Err(ChangeError::NotApplied),
        }
    }
}

fn fmt_u16(mut v: u16, out: &mut [u8; 8]) -> usize {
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
