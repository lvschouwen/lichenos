//! Who may take the open-file and open-folder slots (#968). They are few and shared by everybody, so an installed app gets
//! `APP_OPEN` of each however many connections it opens, and all installed apps together leave `SYSTEM_KEEPS` of each to
//! the kernel's jobs (an app launch reads its image through one) and the system apps, which open one at a time.
use super::{open, Fail, Medium, Policy, Server, DIRS};
use crate::{Backend, Capability};
use lichen_abi::err;

/// Files, and folders apart from them, that one installed app may have open.
pub const APP_OPEN: usize = 2;
/// Files, and folders, that the installed apps together never take.
pub const SYSTEM_KEEPS: usize = 1;

/// The two tables an OPEN takes a slot of.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Table {
    Files,
    Folders,
}
impl Table {
    pub(super) fn of(flags: u32) -> Self {
        if flags & open::DIR != 0 {
            Self::Folders
        } else {
            Self::Files
        }
    }
}

impl<'m, M: Medium<'m>, P: Policy, const FILES: usize, B: Backend<'m, FILES, Dev = M::Dev, Token = M::Token>>
    Server<'m, M, P, FILES, B>
{
    /// The slots of `t` that connection `i` holds, through either of its capabilities.
    fn holds(&self, i: usize, t: Table) -> usize {
        if t == Table::Folders {
            return self.dirs.iter().flatten().filter(|d| d.conn as usize == i).count();
        }
        let files = |c: &Option<Capability>| match (&self.vol, c) {
            (Some(v), Some(c)) => v.open_files(c),
            _ => 0,
        };
        files(&self.conns[i].cap) + files(&self.conns[i].assets)
    }

    /// Whether connection `i` may take one more slot of `t`: EMFILE for an installed app that has its share, or when the
    /// apps have all of theirs. The system's own connections are bounded by the table alone.
    pub(super) fn room(&self, i: usize, t: Table) -> Result<(), Fail> {
        let app = self.conns[i].app;
        if !app.is_some() {
            return Ok(());
        }
        let (mut own, mut apps) = (0, 0);
        for (n, c) in self.conns.iter().enumerate().filter(|(_, c)| c.used && c.app.is_some()) {
            let held = self.holds(n, t);
            apps += held;
            own += if c.app == app { held } else { 0 };
        }
        let slots = if t == Table::Folders { DIRS } else { FILES };
        if own >= APP_OPEN || apps + SYSTEM_KEEPS >= slots {
            return Err(Fail::Errno(err::EMFILE));
        }
        Ok(())
    }

    /// Whether a connection of the system itself has a file or folder open.
    pub(super) fn system_holds(&self) -> bool {
        let system = |i: &usize| self.conns[*i].used && !self.conns[*i].app.is_some();
        (0..self.conns.len()).filter(system).any(|i| self.holds(i, Table::Files) + self.holds(i, Table::Folders) > 0)
    }
}

#[cfg(test)]
mod tests;
