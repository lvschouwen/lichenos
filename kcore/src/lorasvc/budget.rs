//! Airtime per app (#974). The C6 keeps one hour's account for the whole badge and stays the judge of what goes on air;
//! this one only decides which app may ask it, so that no app can use up what another needs.
//!
//! - **An account is a name's**, the one the launch booked, over the same sliding hour: a restart, or a second start of the
//!   same app, finds it as it left it. Senders the launch has no name for share one account.
//! - **The share** is a quarter of the budget (9 s of 36 s), and of what has become available while that is less: the C6
//!   starts with nothing after a reset and earns 0.6 s a minute. It is time, whatever the preset.
//! - **A frame may go** when it fits in what the C6 has left, and either its app stays within its share, or what remains
//!   still holds the unused share of every other running app that may send, and never less than one share (for an app
//!   that starts later). So an app alone has three quarters.
//!
//! What a normal hour takes (MeshCore at the default preset; the frame sizes are estimates): 30 messages and 30
//! acknowledgements are 8.1 s with up to 27 characters a message and 9.3 s with up to 43, and it sends at most one
//! advert an hour (0.4 s) by itself.
use lichen_abi::svc::lora::Params;
use lichen_link::airtime::{frame_airtime_us, Ledger};
use lichen_link::lora::RadioParams;

/// Names whose use is remembered. One more takes the place of the one that used the least in the hour.
pub const ACCOUNTS: usize = 8;
/// Connections to the service (`ipc::CONN_MAX` and room).
const SENDERS: usize = 64;
/// The account of every sender the launch has no name for (and of a slot that is free: its ledger is empty).
const UNNAMED: u32 = 1;
/// An app's share is the budget divided by this.
const SHARE_OF: u64 = 4;
/// A minute is what the ledgers move by.
const MINUTE_MS: u64 = 60_000;

/// The account of the app the launch calls `name`: never 0, never `UNNAMED`.
pub fn account_key(name: &str) -> u32 {
    let h = name.bytes().fold(0x811c_9dc5u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
    h.max(UNNAMED + 1)
}

/// The time on air of a frame of `len` bytes, by the C6's own formula.
pub fn cost_us(len: u8, p: &Params) -> u32 {
    let p = RadioParams { freq_khz: p.freq_khz, bw_hz: p.bw_hz, sf: p.sf, cr: p.cr, tx_dbm: p.tx_dbm };
    frame_airtime_us(usize::from(len), &p.airtime())
}

#[derive(Clone, Copy)]
struct Account {
    /// 0 is free.
    key: u32,
    ledger: Ledger,
}

/// A connection whose app holds the right to send.
#[derive(Clone, Copy)]
struct Sender {
    /// 0 is none (a pid is never 0).
    pid: u32,
    key: u32,
}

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
    /// The kernel's clock in 64 bits, which the ledgers' minutes are counted on.
    clock_ms: u64,
    last_ms: u32,
}

impl Accounts {
    pub const fn new() -> Self {
        Accounts {
            accounts: [Account { key: 0, ledger: Ledger::new() }; ACCOUNTS],
            senders: [Sender { pid: 0, key: 0 }; SENDERS],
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

    /// Connection `conn` of process `pid` may send; `key` is its app's account when the launch named it.
    pub fn sender(&mut self, conn: u8, pid: u32, key: Option<u32>) {
        let Some(s) = self.senders.get_mut(usize::from(conn)) else { return };
        if s.pid != pid {
            *s = Sender { pid, key: UNNAMED };
        }
        if let Some(k) = key {
            s.key = k;
        }
    }

    pub fn forget(&mut self, conn: u8) {
        if let Some(s) = self.senders.get_mut(usize::from(conn)) {
            *s = Sender { pid: 0, key: 0 };
        }
    }

    /// The account process `pid` sends on.
    pub fn key_of(&self, pid: u32) -> u32 {
        self.senders.iter().find(|s| s.pid == pid && s.pid != 0).map_or(UNNAMED, |s| s.key)
    }

    fn account(&self, key: u32) -> Option<&Account> {
        self.accounts.iter().find(|a| a.key == key)
    }

    /// What `key` will still count `minutes` from now.
    fn used_at(&self, key: u32, minutes: u64) -> u64 {
        self.account(key).map_or(0, |a| a.ledger.used_us().saturating_sub(a.ledger.aged_us(minutes)))
    }

    pub fn charge(&mut self, key: u32, us: u32) {
        let i = self.accounts.iter().position(|a| a.key == key).unwrap_or_else(|| {
            // a free one has used nothing, so it goes first
            let i = (0..ACCOUNTS).min_by_key(|&i| self.accounts[i].ledger.used_us()).unwrap_or(0);
            let mut ledger = Ledger::new();
            ledger.advance(self.clock_ms);
            self.accounts[i] = Account { key, ledger };
            i
        });
        self.accounts[i].ledger.add(us);
    }

    /// A charge of `was` turned out to be `is`: a refused frame is 0.
    pub fn adjust(&mut self, key: u32, was: u32, is: u32) {
        let Some(a) = self.accounts.iter_mut().find(|a| a.key == key) else { return };
        a.ledger.sub(was.saturating_sub(is));
        a.ledger.add(is.saturating_sub(was));
    }

    /// What the running apps other than `me` have not used of `share`, `minutes` from now.
    fn owed_to_others(&self, me: u32, share: u64, minutes: u64) -> u64 {
        let live = |s: &&Sender| s.pid != 0 && s.key != me;
        let first = |(i, s): &(usize, &Sender)| !self.senders[..*i].iter().filter(live).any(|e| e.key == s.key);
        let others = self.senders.iter().enumerate().filter(|(_, s)| live(s)).filter(first);
        others.map(|(_, s)| share.saturating_sub(self.used_at(s.key, minutes))).sum()
    }

    /// What `me` has `minutes` from now if nobody sends meanwhile. The C6 gets back what ages out, its own seed after a
    /// reset included (what it counts and no app here used), one sixtieth of that a minute.
    pub fn allowance(&self, me: u32, meter: Meter, minutes: u64) -> Allowance {
        let apps: u64 = self.accounts.iter().map(|a| a.ledger.used_us()).sum();
        let aged: u64 = self.accounts.iter().map(|a| a.ledger.aged_us(minutes)).sum();
        let seed = meter.used_us.saturating_sub(apps).saturating_mul(minutes.min(60)) / 60;
        let left = (meter.left_us + aged + seed).min(meter.budget_us);
        let available = left + apps - aged;
        let share = meter.budget_us.min(available) / SHARE_OF;
        let used = self.used_at(me, minutes);
        let kept = share.max(self.owed_to_others(me, share, minutes));
        let within = share.saturating_sub(used).min(left);
        Allowance { share_us: share, used_us: used, free_us: within.max(left.saturating_sub(kept)) }
    }

    /// Seconds until a frame of `cost` goes for `me` (0: now); None when it does not within the hour.
    pub fn wait_s(&self, me: u32, meter: Meter, cost: u64) -> Option<u16> {
        let m = (0..=60u64).find(|&m| self.allowance(me, meter, m).free_us >= cost)?;
        let into = self.clock_ms % MINUTE_MS;
        let ms = (m * MINUTE_MS).saturating_sub(if m == 0 { 0 } else { into });
        u16::try_from(ms.div_ceil(1000)).ok()
    }
}
