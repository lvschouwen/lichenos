//! The installed-app list: fixed storage, no allocation (an app heap is small, and Home needs none).
use lichen_sdk::system::clip;

/// Longest app name, as in its manifest (`proc::NAME_MAX`).
pub const NAME_MAX: usize = lichen_sdk::abi::svc::proc::NAME_MAX;
/// Apps Home lists; more are counted (`AppList::over`), so the screen can say so.
pub const MAX_APPS: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AppName {
    buf: [u8; NAME_MAX],
    len: u8,
}

impl AppName {
    /// `s` cut at a character boundary to `NAME_MAX` bytes.
    pub fn new(s: &str) -> Self {
        let s = clip(s, NAME_MAX);
        let mut buf = [0; NAME_MAX];
        buf[..s.len()].copy_from_slice(s.as_bytes());
        AppName { buf, len: s.len() as u8 }
    }
    pub fn as_str(&self) -> &str {
        // copied whole from a `&str`, cut at a character boundary
        core::str::from_utf8(&self.buf[..self.len as usize]).unwrap_or("")
    }
}

/// The apps in launch order. Names are unique: a second entry with a name already listed is dropped, so an SD
/// card cannot shadow a core app.
pub struct AppList {
    items: [AppName; MAX_APPS],
    n: usize,
    /// Apps that did not fit.
    pub over: u16,
}

impl AppList {
    pub const fn new() -> Self {
        AppList { items: [AppName { buf: [0; NAME_MAX], len: 0 }; MAX_APPS], n: 0, over: 0 }
    }
    pub fn clear(&mut self) {
        self.n = 0;
        self.over = 0;
    }
    /// Adds `name`; false when it is empty, already listed, or the list is full (then counted).
    pub fn push(&mut self, name: &str) -> bool {
        let name = AppName::new(name);
        if name.as_str().is_empty() || self.position(name.as_str()).is_some() {
            return false;
        }
        if self.n == MAX_APPS {
            self.over = self.over.saturating_add(1);
            return false;
        }
        self.items[self.n] = name;
        self.n += 1;
        true
    }
    pub fn len(&self) -> usize {
        self.n
    }
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
    pub fn get(&self, i: usize) -> Option<&str> {
        self.items[..self.n].get(i).map(AppName::as_str)
    }
    pub fn position(&self, name: &str) -> Option<usize> {
        self.items[..self.n].iter().position(|a| a.as_str() == name)
    }
}

impl Default for AppList {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialEq for AppList {
    fn eq(&self, o: &Self) -> bool {
        self.n == o.n && self.over == o.over && (0..self.n).all(|i| self.items[i].as_str() == o.items[i].as_str())
    }
}
