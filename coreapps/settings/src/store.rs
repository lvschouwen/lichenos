//! Where settings live. `Store` is the seam the model writes through. `SystemStore` is the real one: the system
//! service's SETTING_GET and SETTING_SET, which the kernel keeps in the flash-backed settings log (docs/sysdata.md),
//! scoped by capability. The app never sees flash.
use crate::model::SENSOR_OFFSET;
use core::fmt::Write;
use lichen_sdk::abi::err;
use lichen_sdk::sensor::Sensors;
use lichen_sdk::system::System;
use lichen_sdk::{Error, Os};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// The key has no value (yet): the default applies.
    NotSet,
    /// The caller may not read or write this key (capability).
    Denied,
    /// A key nobody may write (the radio keys).
    ReadOnly,
    /// The store is full.
    Full,
    /// Too many changes in a short time: the same one works in a moment.
    Busy,
    /// No service, no answer, or an answer that makes no sense.
    Unavailable,
}

impl From<Error> for StoreError {
    fn from(e: Error) -> Self {
        match e.0 {
            err::ENOENT => StoreError::NotSet,
            err::EPERM => StoreError::Denied,
            err::EROFS => StoreError::ReadOnly,
            err::ENOSPC => StoreError::Full,
            err::EAGAIN => StoreError::Busy,
            _ => StoreError::Unavailable,
        }
    }
}

pub trait Store {
    /// The value of `key` into `out`; its length.
    fn get(&mut self, key: &str, out: &mut [u8]) -> Result<usize, StoreError>;
    /// Replaces the value of `key`. An empty value deletes it (the system service's rule).
    fn set(&mut self, key: &str, value: &[u8]) -> Result<(), StoreError>;
    /// False while the radio chip stays on its recovery image (#984): its switches then switch nothing.
    fn radio(&mut self) -> bool {
        true
    }
}

/// The system service's store, and the sensor service's for the one value that is its own (`SENSOR_OFFSET`). `connect`
/// never fails: without the system service every call answers `Unavailable`; without the sensor's, only a change of its
/// value does, and the other rows go on.
pub struct SystemStore<O: Os> {
    system: Option<System<O>>,
    sensors: Option<Sensors<O>>,
}

impl<O: Os> SystemStore<O> {
    pub fn connect(os: O) -> Self {
        SystemStore { system: System::connect(os).ok(), sensors: Sensors::connect(os).ok() }
    }

    fn offset(&mut self, out: &mut [u8]) -> Option<usize> {
        let mc = self.sensors.as_mut()?.info().ok()?.offset_mc;
        let mut text = Text { out, n: 0 };
        write!(text, "{mc}").ok()?;
        Some(text.n)
    }

    /// A failure here is this row's own: the settings themselves are still there.
    fn calibrate(&mut self, value: &[u8]) -> Result<(), StoreError> {
        let text = core::str::from_utf8(value).ok().filter(|t| !t.is_empty()).unwrap_or("0");
        let (Ok(mc), Some(s)) = (text.parse(), self.sensors.as_mut()) else { return Err(StoreError::NotSet) };
        s.calibrate(mc).map_err(|e| match e.into() {
            StoreError::Unavailable => StoreError::NotSet,
            e => e,
        })
    }
}

/// Text into a slice; what does not fit is an error.
struct Text<'a> {
    out: &'a mut [u8],
    n: usize,
}

impl Write for Text<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let to = self.out.get_mut(self.n..self.n + s.len()).ok_or(core::fmt::Error)?;
        to.copy_from_slice(s.as_bytes());
        self.n += s.len();
        Ok(())
    }
}

impl<O: Os> Store for SystemStore<O> {
    fn get(&mut self, key: &str, out: &mut [u8]) -> Result<usize, StoreError> {
        if key == SENSOR_OFFSET {
            return self.offset(out).ok_or(StoreError::NotSet);
        }
        self.system.as_mut().ok_or(StoreError::Unavailable)?.setting_get(key, out).map_err(Into::into)
    }
    fn set(&mut self, key: &str, value: &[u8]) -> Result<(), StoreError> {
        if key == SENSOR_OFFSET {
            return self.calibrate(value);
        }
        self.system.as_mut().ok_or(StoreError::Unavailable)?.setting_set(key, value).map_err(Into::into)
    }
    fn radio(&mut self) -> bool {
        !self.system.as_mut().and_then(|s| s.c6_status().ok()).is_some_and(|c| c.recovery())
    }
}

const MEM_KEYS: usize = 16;

/// A store in RAM, for host tests and as the model of the contract (values up to `VALUE_MAX`, `radio.*` read-only but for the switches).
/// `fail` makes every call answer that error, to test a store that went away.
#[derive(Default)]
pub struct MemStore {
    items: [Option<(heapless_key::Key, heapless_key::Value)>; MEM_KEYS],
    pub fail: Option<StoreError>,
    pub sets: usize,
    pub no_radio: bool,
}

mod heapless_key {
    use lichen_sdk::abi::svc::system::{KEY_MAX, VALUE_MAX};
    pub type Key = ([u8; KEY_MAX], u8);
    pub type Value = ([u8; VALUE_MAX], u8);
}

impl MemStore {
    pub fn new() -> Self {
        Self::default()
    }
    fn find(&self, key: &str) -> Option<usize> {
        self.items.iter().position(|i| i.as_ref().is_some_and(|(k, _)| &k.0[..k.1 as usize] == key.as_bytes()))
    }
}

impl Store for MemStore {
    fn get(&mut self, key: &str, out: &mut [u8]) -> Result<usize, StoreError> {
        if let Some(e) = self.fail {
            return Err(e);
        }
        let i = self.find(key).ok_or(StoreError::NotSet)?;
        let (_, v) = self.items[i].as_ref().ok_or(StoreError::NotSet)?;
        let n = v.1 as usize;
        out.get_mut(..n).ok_or(StoreError::Unavailable)?.copy_from_slice(&v.0[..n]);
        Ok(n)
    }
    fn set(&mut self, key: &str, value: &[u8]) -> Result<(), StoreError> {
        use lichen_sdk::abi::svc::system::{KEY_MAX, VALUE_MAX};
        if let Some(e) = self.fail {
            return Err(e);
        }
        if key.starts_with("radio.") && !lichen_sdk::abi::svc::system::RADIO_SWITCHES.contains(&key) {
            return Err(StoreError::ReadOnly);
        }
        if key.is_empty() || key.len() > KEY_MAX || value.len() > VALUE_MAX {
            return Err(StoreError::Unavailable);
        }
        let at = match (self.find(key), value.is_empty()) {
            (Some(i), true) => {
                self.items[i] = None;
                return Ok(());
            }
            (None, true) => return Ok(()),
            (Some(i), false) => i,
            (None, false) => self.items.iter().position(Option::is_none).ok_or(StoreError::Full)?,
        };
        let (mut k, mut v) = (([0; KEY_MAX], key.len() as u8), ([0; VALUE_MAX], value.len() as u8));
        k.0[..key.len()].copy_from_slice(key.as_bytes());
        v.0[..value.len()].copy_from_slice(value);
        self.items[at] = Some((k, v));
        self.sets += 1;
        Ok(())
    }
    fn radio(&mut self) -> bool {
        !self.no_radio
    }
}
