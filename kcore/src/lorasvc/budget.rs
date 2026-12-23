//! Airtime per app (#974). The C6 keeps one hour's account for the whole badge and stays the judge of what goes on air;
//! this one only decides which app may ask it, so that no app can use up what another needs.
//!
//! - **An account is a name's**, the one the launch booked, over the same sliding hour: a restart, or a second start of the
//!   same app, finds it as it left it. Senders the launch has no name for share one account.
//! - **The share** is a quarter of the budget (9 s of 36 s), and of what has become available while that is less: the C6
//!   starts with nothing after a reset and earns 0.6 s a minute. It is time, whatever the preset.
//! - **A frame may go** when it fits in what the C6 has left, and either
//!   - its app stays within its share, and the unused shares of the running apps that were there **before** it stay: so
//!     the one that has been connected longest always gets its part, whoever came and went meanwhile; or
//!   - what remains still holds the unused share of every other running app that may send, and never less than one share
//!     (for an app that starts later). So an app alone has three quarters.
//!
//! What a normal hour takes (MeshCore at the default preset; the frame sizes are estimates): 30 messages and 30
//! acknowledgements are 8.1 s with up to 27 characters a message and 9.3 s with up to 43, and it sends at most one
//! advert an hour (0.4 s) by itself.
use lichen_abi::svc::lora::Params;
use lichen_abi::svc::proc::NAME_MAX;
use lichen_link::airtime::{frame_airtime_us, Ledger};
use lichen_link::lora::RadioParams;

/// Names whose use is remembered. One more takes the place of the one that used the least in the hour.
pub const ACCOUNTS: usize = 8;
/// Connections to the service (`ipc::CONN_MAX` and room).
const SENDERS: usize = 64;
/// An app's share is the budget divided by this.
const SHARE_OF: u64 = 4;
/// A minute is what the ledgers move by.
const MINUTE_MS: u64 = 60_000;

/// An app's whole name, zero padded. All zero is every sender the launch has no name for: they share one account.
type Name = [u8; NAME_MAX];
const UNNAMED: Name = [0; NAME_MAX];

fn name_of(name: &str) -> Name {
    let mut n = UNNAMED;
    for (to, from) in n.iter_mut().zip(name.bytes()) {
        *to = from;
    }
    n
}

/// The time on air of a frame of `len` bytes, by the C6's own formula.
pub fn cost_us(len: u8, p: &Params) -> u32 {
    let p = RadioParams { freq_khz: p.freq_khz, bw_hz: p.bw_hz, sf: p.sf, cr: p.cr, tx_dbm: p.tx_dbm };
    frame_airtime_us(usize::from(len), &p.airtime())
}

#[derive(Clone, Copy)]
struct Account {
    used: bool,
    name: Name,
    /// Which taking of this place it is: a charge of an earlier one is nobody's.
    born: u32,
    ledger: Ledger,
}

const NO_ACCOUNT: Account = Account { used: false, name: UNNAMED, born: 0, ledger: Ledger::new() };

/// A connection whose app holds the right to send.
#[derive(Clone, Copy)]
struct Sender {
    /// 0 is none (a pid is never 0).
    pid: u32,
    name: Name,
    /// The order the connections came in.
    since: u32,
}

const NO_SENDER: Sender = Sender { pid: 0, name: UNNAMED, since: 0 };

/// Airtime a frame was charged, for the answer that may correct it.
#[derive(Clone, Copy)]
pub struct Charge {
    pub us: u32,
    account: u8,
    born: u32,
    minute: u64,
}

impl Charge {
    pub const NONE: Charge = Charge { us: 0, account: 0, born: 0, minute: 0 };
}

/// The other running apps as a decision about one needs them: each one's account (`ACCOUNTS`: none yet) and whether it
/// was there first.
struct Others {
    apps: [(u8, bool); SENDERS],
    n: usize,
}

impl Others {
    fn owed(&self, used: &Used, share: u64, only_older: bool) -> u64 {
        let apps = self.apps.iter().take(self.n).filter(|a| a.1 || !only_older);
        apps.map(|a| share.saturating_sub(used.get(usize::from(a.0)).copied().unwrap_or(0))).sum()
    }
}

/// What each account counts, and nothing for an app that has none.
type Used = [u64; ACCOUNTS + 1];

/// What the C6 last said, less what is on its way to it.
#[derive(Clone, Copy)]
pub struct Meter {
    pub left_us: u64,
    /// The window's budget: what the C6 counts as used and left together.
    pub budget_us: u64,
    /// What the C6 counts as used.
    pub used_us: u64,
}

/// What an app has of the air.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Allowance {
    pub share_us: u64,
    pub used_us: u64,
    /// The longest frame time that goes now.
    pub free_us: u64,
}

/// All zero is a fresh one (the service lives in a zeroed block).
pub struct Accounts {
    accounts: [Account; ACCOUNTS],
    senders: [Sender; SENDERS],
    births: u32,
    arrivals: u32,
    /// The kernel's clock in 64 bits, which the ledgers' minutes are counted on.
    clock_ms: u64,
    last_ms: u32,
}

impl Accounts {
    pub const fn new() -> Self {
        Accounts {
            accounts: [NO_ACCOUNT; ACCOUNTS],
            senders: [NO_SENDER; SENDERS],
            births: 0,
            arrivals: 0,
            clock_ms: 0,
            last_ms: 0,
        }
    }

    pub fn tick(&mut self, now_ms: u32) {
        self.clock_ms += u64::from(now_ms.wrapping_sub(self.last_ms));
        self.last_ms = now_ms;
        for a in &mut self.accounts {
            a.ledger.advance(self.clock_ms);
        }
    }

    /// Connection `conn` of process `pid` may send; `name` is its app's when the launch booked one.
    pub fn sender(&mut self, conn: u8, pid: u32, name: Option<&str>) {
        let Some(s) = self.senders.get_mut(usize::from(conn)) else { return };
        if s.pid != pid {
            self.arrivals = self.arrivals.wrapping_add(1);
            *s = Sender { pid, name: UNNAMED, since: self.arrivals };
        }
        if let Some(n) = name {
            s.name = name_of(n);
        }
    }

    pub fn forget(&mut self, conn: u8) {
        if let Some(s) = self.senders.get_mut(usize::from(conn)) {
            *s = NO_SENDER;
        }
    }

    fn name_of_pid(&self, pid: u32) -> Name {
        self.senders.iter().find(|s| s.pid == pid && s.pid != 0).map_or(UNNAMED, |s| s.name)
    }

    fn account_of(&self, name: &Name) -> Option<usize> {
        self.accounts.iter().position(|a| a.used && a.name == *name)
    }

    /// Books `us` on the account of `pid`'s app.
    pub fn charge(&mut self, pid: u32, us: u32) -> Charge {
        let name = self.name_of_pid(pid);
        let i = self.account_of(&name).unwrap_or_else(|| {
            // a free one has used nothing, so it goes first
            let rank = |i: &usize| (self.accounts[*i].ledger.used_us(), self.accounts[*i].used);
            let i = (0..ACCOUNTS).min_by_key(rank).unwrap_or(0);
            let mut ledger = Ledger::new();
            ledger.advance(self.clock_ms);
            self.births = self.births.wrapping_add(1);
            self.accounts[i] = Account { used: true, name, born: self.births, ledger };
            i
        });
        let a = &mut self.accounts[i];
        a.ledger.add(us);
        Charge { us, account: i as u8, born: a.born, minute: a.ledger.minute() }
    }

    /// The charge turned out to be `is`: a refused frame is 0, given back in the minute it was booked.
    pub fn adjust(&mut self, c: &Charge, is: u32) {
        let account = self.accounts.get_mut(usize::from(c.account)).filter(|a| a.used && a.born == c.born);
        let Some(a) = account else { return };
        a.ledger.sub_in(c.minute, c.us.saturating_sub(is));
        a.ledger.add(is.saturating_sub(c.us));
    }

    /// An app is as old as its oldest connection; one with none is the newest.
    fn since(&self, name: &Name) -> u32 {
        let its = self.senders.iter().filter(|s| s.pid != 0 && s.name == *name);
        its.map(|s| s.since).min().unwrap_or(u32::MAX)
    }

    /// The other running apps, once each.
    fn others(&self, me: &Name) -> Others {
        let mine = self.since(me);
        let mut o = Others { apps: [(0, false); SENDERS], n: 0 };
        for (i, s) in self.senders.iter().enumerate() {
            let seen = || self.senders.iter().take(i).any(|e| e.pid != 0 && e.name == s.name);
            if s.pid == 0 || s.name == *me || seen() {
                continue;
            }
            let account = self.account_of(&s.name).unwrap_or(ACCOUNTS) as u8;
            if let Some(to) = o.apps.get_mut(o.n) {
                *to = (account, self.since(&s.name) < mine);
                o.n += 1;
            }
        }
        o
    }

    fn used_now(&self) -> Used {
        let mut used = [0; ACCOUNTS + 1];
        for (u, a) in used.iter_mut().zip(&self.accounts) {
            *u = a.ledger.used_us();
        }
        used
    }

    /// The rule, for the app at account `me` when the accounts count `used`, `minutes` from now. The C6 gets back what
    /// ages out, its own seed after a reset included (what it counts and no app here used), one sixtieth of that a
    /// minute.
    fn decide(&self, o: &Others, used: &Used, me: usize, meter: Meter, minutes: u64) -> Allowance {
        let before: u64 = self.accounts.iter().map(|a| a.ledger.used_us()).sum();
        let apps: u64 = used.iter().sum();
        let seed = meter.used_us.saturating_sub(before).saturating_mul(minutes.min(60)) / 60;
        let left = (meter.left_us + (before - apps) + seed).min(meter.budget_us);
        let share = meter.budget_us.min(left + apps) / SHARE_OF;
        let mine = used.get(me).copied().unwrap_or(0);
        let within = share.saturating_sub(mine).min(left.saturating_sub(o.owed(used, share, true)));
        let kept = share.max(o.owed(used, share, false));
        Allowance { share_us: share, used_us: mine, free_us: within.max(left.saturating_sub(kept)) }
    }

    /// What `pid`'s app has now.
    pub fn allowance(&self, pid: u32, meter: Meter) -> Allowance {
        let name = self.name_of_pid(pid);
        let me = self.account_of(&name).unwrap_or(ACCOUNTS);
        self.decide(&self.others(&name), &self.used_now(), me, meter, 0)
    }

    /// Seconds until a frame of `cost` goes for `pid`'s app if nobody sends meanwhile (0: now); None when it does not
    /// within the window.
    pub fn wait_s(&self, pid: u32, meter: Meter, cost: u64) -> Option<u16> {
        let name = self.name_of_pid(pid);
        let me = self.account_of(&name).unwrap_or(ACCOUNTS);
        // at most 62 rounds, each over the apps and the accounts once
        let (others, mut used) = (self.others(&name), self.used_now());
        let m = (0..=61u64).find(|&m| {
            for (u, a) in used.iter_mut().zip(&self.accounts).filter(|_| m > 0) {
                *u = u.saturating_sub(a.ledger.leaving_us(m));
            }
            self.decide(&others, &used, me, meter, m).free_us >= cost
        })?;
        let into = self.clock_ms % MINUTE_MS;
        let ms = (m * MINUTE_MS).saturating_sub(if m == 0 { 0 } else { into });
        u16::try_from(ms.div_ceil(1000)).ok()
    }
}
