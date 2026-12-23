//! The list as read, which of it is new in this visit, and removing one or all. No drawing.
use lichen_sdk::notices::{Notice, KEEP};
use lichen_ui::Key;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeError {
    /// This app may not read them (no capability).
    Denied,
    /// The service does not answer.
    Unavailable,
}

pub trait NoticePort {
    /// The newest notice older than `before` (0: the newest), None past the last. `seen`: it counts as read.
    fn read(&mut self, before: u32, seen: bool) -> Result<Option<Notice>, NoticeError>;
    /// Take one away, or all with 0.
    fn remove(&mut self, id: u32) -> Result<(), NoticeError>;
    /// Have the app that posted it opened once this one has ended. False: the notice is gone, or its sender is not known.
    fn open(&mut self, id: u32) -> Result<bool, NoticeError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Press {
    Key(Key),
    Delete,
}

/// A key code as a press: Backspace and Delete remove, the rest as the UI maps it.
pub fn press_of(code: u16) -> Option<Press> {
    match code {
        0x2A | 0x4C => Some(Press::Delete),
        c => lichen_home::keys::ui_key(c).map(Press::Key),
    }
}

pub struct Notices<P: NoticePort> {
    port: P,
    items: [Option<Notice>; KEEP],
    /// The lowest id that was unread in this visit: what is new stays marked until the app closes.
    first_new: u32,
    error: Option<NoticeError>,
}

impl<P: NoticePort> Notices<P> {
    pub fn new(port: P) -> Self {
        let mut n = Notices { port, items: [None; KEEP], first_new: u32::MAX, error: None };
        n.reload(true);
        n
    }

    /// Read the list again. `seen`: the person is looking (a key, or the app just came to the front).
    pub fn reload(&mut self, seen: bool) {
        self.items = [None; KEEP];
        self.error = None;
        let mut before = 0;
        for slot in &mut self.items {
            match self.port.read(before, seen) {
                // a service that does not go down in ids would have the same one shown again and again
                Ok(Some(n)) if before == 0 || n.id < before => {
                    before = n.id;
                    if n.new {
                        self.first_new = self.first_new.min(n.id);
                    }
                    *slot = Some(n);
                }
                Ok(_) => break,
                Err(e) => {
                    self.error = Some(e);
                    break;
                }
            }
        }
    }

    pub fn items(&self) -> impl Iterator<Item = &Notice> {
        self.items.iter().flatten()
    }
    pub fn len(&self) -> usize {
        self.items().count()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn get(&self, i: usize) -> Option<&Notice> {
        self.items.get(i)?.as_ref()
    }
    pub fn position(&self, id: u32) -> Option<usize> {
        self.items().position(|n| n.id == id)
    }
    pub fn is_new(&self, n: &Notice) -> bool {
        n.id >= self.first_new
    }
    pub fn new_count(&self) -> usize {
        self.items().filter(|n| self.is_new(n)).count()
    }
    pub fn error(&self) -> Option<NoticeError> {
        self.error
    }
    pub fn port(&mut self) -> &mut P {
        &mut self.port
    }

    /// Take away the one at `i`, or all of them; what is left is what the service says.
    pub fn remove(&mut self, i: Option<usize>) -> Result<(), NoticeError> {
        let id = match i {
            Some(i) => match self.get(i) {
                Some(n) => n.id,
                None => return Ok(()),
            },
            None => 0,
        };
        let r = self.port.remove(id);
        self.reload(true);
        r
    }
}
