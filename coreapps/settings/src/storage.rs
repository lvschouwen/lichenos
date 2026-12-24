//! What the Storage page knows of the card (#836): read through [`CardPort`], shown by `storagescreen`. A card that is
//! write-protected, too small, or that failed one of the reads made here is never offered for erasing; one that fails
//! only in places nothing here reads still is.
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::fs::{Card, Fs, Volume, CARD_MIN_BYTES};
use lichen_sdk::Error;
use lichen_sdk::Os;

/// What the page needs of the file service.
pub trait CardPort {
    fn card(&mut self) -> Result<Card, Error>;
    /// Which card is in: it changes each time a card comes up.
    fn generation(&mut self) -> Result<u32, Error>;
    /// What is on a card that is not mounted.
    fn volume(&mut self) -> Result<Volume, Error>;
    /// (free, total) bytes for files; None while the service is still counting.
    fn space(&mut self) -> Result<Option<(u64, u64)>, Error>;
    /// Whether a mounted card has a place for apps (its system volume, #985).
    fn apps(&mut self) -> Result<bool, Error>;
    /// Erases the card of `generation` that holds `expect`, and returns when it is ready.
    fn prepare(&mut self, expect: Volume, generation: u32) -> Result<(), Error>;
}

/// The card in the slot as it was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
    pub bytes: u64,
    pub generation: u32,
    pub read_only: bool,
    /// `Failed` also for a mounted card that does not answer a read.
    pub volume: Volume,
    pub space: Option<(u64, u64)>,
    /// A mounted card with files only: apps have no place on it until it is prepared.
    pub plain: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown {
    NoAnswer,
    NoCard,
    Card(Seen),
}

impl Shown {
    pub fn read<P: CardPort>(port: &mut P) -> Shown {
        let Ok(c) = port.card() else { return Shown::NoAnswer };
        if !c.present {
            return Shown::NoCard;
        }
        // a service that does not answer in time (it is formatting) says nothing about the card
        let generation = match port.generation() {
            Ok(g) => g,
            // pulled since it was asked for
            Err(Error::NODEV) => return Shown::NoCard,
            Err(_) => return Shown::NoAnswer,
        };
        let found = if c.mounted { Ok(Volume::Ok) } else { port.volume() };
        let mut volume = match found {
            Err(Error::TIMEDOUT) => return Shown::NoAnswer,
            v => v.unwrap_or(Volume::Failed),
        };
        let (mut space, mut plain) = (None, false);
        if volume == Volume::Ok {
            match port.space() {
                Ok(s) => space = s,
                Err(Error::TIMEDOUT) => return Shown::NoAnswer,
                Err(_) => volume = Volume::Failed,
            }
            plain = match port.apps() {
                Err(Error::TIMEDOUT) => return Shown::NoAnswer,
                // nothing is claimed that was not answered
                there => there == Ok(false),
            };
        }
        Shown::Card(Seen { bytes: c.capacity, generation, read_only: c.read_only, volume, space, plain })
    }

    /// What may be erased, as the service is to find it: None for a card that is never offered.
    pub fn erasable(self) -> Option<Volume> {
        match self {
            Shown::Card(s) if !s.read_only && s.bytes >= CARD_MIN_BYTES && s.volume != Volume::Failed => Some(s.volume),
            _ => None,
        }
    }

    /// The card works as it is, apps included: erasing it is a loss, not what it needs.
    pub fn whole(self) -> bool {
        matches!(self, Shown::Card(Seen { volume: Volume::Ok, plain: false, .. }))
    }

    /// Whether the person who saw `self` would still be erasing the same card (free space may move).
    pub fn same_card(self, other: Shown) -> bool {
        match (self, other) {
            (Shown::Card(a), Shown::Card(b)) => {
                let of = |s: Seen| (s.generation, s.bytes, s.read_only, s.volume, s.plain);
                of(a) == of(b)
            }
            _ => self == other,
        }
    }
}

/// A size as cards are labelled (1 GB is 10^9 bytes). In sectors and `u32`: no 64-bit divider in a 64 KiB image.
pub fn size_text(bytes: u64) -> Line {
    let sectors = u32::try_from(bytes >> 9).unwrap_or(u32::MAX);
    // tenths of a GB, rounded: a "32 GB" card holds 31.9
    let tenths = sectors.saturating_add(97_656) / 195_312;
    let mut l = Line::new();
    let _ = match tenths {
        0..=9 => write!(l, "{} MB", sectors / 1_953),
        10..=99 => write!(l, "{}.{} GB", tenths / 10, tenths % 10),
        _ => write!(l, "{} GB", (tenths + 5) / 10),
    };
    l
}

/// The real port: the fs service, connected when the page opens.
pub struct SystemCard<O: Os> {
    fs: Option<Fs<O>>,
}

impl<O: Os> SystemCard<O> {
    pub fn connect(os: O) -> Self {
        SystemCard { fs: Fs::connect(os).ok() }
    }

    fn fs(&mut self) -> Result<&mut Fs<O>, Error> {
        self.fs.as_mut().ok_or(Error::NOENT)
    }
}

impl<O: Os> CardPort for SystemCard<O> {
    fn card(&mut self) -> Result<Card, Error> {
        self.fs()?.card()
    }
    fn generation(&mut self) -> Result<u32, Error> {
        self.fs()?.card_generation()
    }
    fn volume(&mut self) -> Result<Volume, Error> {
        self.fs()?.volume()
    }
    fn space(&mut self) -> Result<Option<(u64, u64)>, Error> {
        match self.fs()?.space("/sd") {
            Ok(s) => Ok(Some((s.free_bytes, s.total_bytes))),
            Err(Error::AGAIN) => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn apps(&mut self) -> Result<bool, Error> {
        // this app may ask for the room and nothing else; a volume the card does not have has none
        match self.fs()?.space("/sd/apps") {
            Ok(_) | Err(Error::AGAIN) => Ok(true),
            Err(Error::NOENT) => Ok(false),
            Err(e) => Err(e),
        }
    }
    fn prepare(&mut self, expect: Volume, generation: u32) -> Result<(), Error> {
        self.fs()?.provision(expect, generation)
    }
}
