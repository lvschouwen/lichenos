//! The `bt` words of the dev console (#873, `dev-bt`): `lichen_bt`'s start-up over the C6 link, on demand. No service and no process
//! yet: it shows that the controller answers and what it costs. Nothing is advertised or scanned.
//!
//! The start-up is a future. It lies in one PSRAM block with the channel's slots and is polled once per link pass, so nothing
//! waits for the C6. `lichen_kcore::btcmd::Life` keeps the order; this file carries it out.
use crate::c6::cold::radios;
use crate::global::Global;
use crate::kprintln;
use crate::timebase::now_us;
use core::cell::Cell;
use core::future::{poll_fn, Future};
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use lichen_bt::{Error, Info, Pipe, PipeError};
use lichen_kcore::btcmd::{self, Act, Bt, Life, Phase, Said};
use lichen_kcore::palloc::{Kind, Life as Keep, Purpose, CACHED_BASE};
use lichen_link::msg::bt_refusal;
use lichen_link::BtState;
use lichen_link_host::{BtSlots, ReqError, Session};

/// Reset, version and buffer sizes together.
const TALK_MS: u32 = 3000;

/// What the future and the kernel share.
struct Shared {
    slots: BtSlots,
    info: Cell<Option<Info>>,
}

/// A future whose type has no name, in the block behind `Shared`.
#[derive(Clone, Copy)]
struct Talk {
    at: *mut u8,
    poll: unsafe fn(*mut u8) -> Option<Error>,
    end: unsafe fn(*mut u8),
}

struct State {
    life: Life,
    shared: Option<&'static Shared>,
    /// Where the future goes, and the one that is there.
    room: *mut u8,
    talk: Option<Talk>,
}

static STATE: Global<State> =
    Global::new(State { life: Life::new(), shared: None, room: core::ptr::null_mut(), talk: None });

fn state() -> &'static mut State {
    // SAFETY: core 0's serve loop only (prodlink's cold step and the console's cold command, one at a time), and no caller
    // holds the borrow across another call into this module.
    unsafe { STATE.get() }
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn ms() -> u32 {
    (now_us() / 1000) as u32
}

/// The HCI channel's slots as `lichen_bt`'s pipe.
struct Channel(&'static BtSlots);

impl Pipe for Channel {
    fn poll_recv(&self, _: &mut Context<'_>, out: &mut [u8]) -> Poll<Result<usize, PipeError>> {
        if !self.0.is_live() {
            return Poll::Ready(Err(PipeError::Down));
        }
        self.0.recv(out).map_or(Poll::Pending, |r| Poll::Ready(r.map_err(|_| PipeError::Oversize)))
    }

    fn poll_send(&self, _: &mut Context<'_>, packet: &[u8]) -> Poll<Result<(), PipeError>> {
        if !self.0.is_live() {
            return Poll::Ready(Err(PipeError::Down));
        }
        match self.0.send(packet) {
            Ok(()) => Poll::Ready(Ok(())),
            Err(ReqError::Busy) => Poll::Pending,
            Err(ReqError::TooLong) => Poll::Ready(Err(PipeError::Oversize)),
        }
    }
}

/// The whole talk with one controller: the start-up, then whatever it says, until an error.
async fn talk(s: &'static Shared) -> Error {
    let from = ms();
    let limit = poll_fn(move |_| if ms().wrapping_sub(from) >= TALK_MS { Poll::Ready(()) } else { Poll::Pending });
    match lichen_bt::Session::start(Channel(&s.slots), limit).await {
        Ok(mut hci) => {
            s.info.set(Some(*hci.info()));
            hci.watch().await
        }
        Err(e) => e,
    }
}

/// # Safety
/// `at` holds a live `F` that is not moved until `end_it`.
#[inline(never)]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
unsafe fn poll_it<F: Future<Output = Error>>(at: *mut u8) -> Option<Error> {
    // SAFETY: the caller's contract; polled every link pass, so nobody needs waking.
    let f = unsafe { Pin::new_unchecked(&mut *at.cast::<F>()) };
    match f.poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(e) => Some(e),
        Poll::Pending => None,
    }
}

/// # Safety
/// `at` holds a live `F`, never used again after this.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
unsafe fn end_it<F>(at: *mut u8) {
    // SAFETY: the caller's contract.
    unsafe { at.cast::<F>().drop_in_place() }
}

const fn layout_of<F>(_: &fn(&'static Shared) -> F) -> (usize, usize) {
    (size_of::<F>(), align_of::<F>())
}

/// Builds the future in `at`, which has room for it.
#[inline(never)]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn begin<F: Future<Output = Error> + 'static>(make: fn(&'static Shared) -> F, s: &'static Shared, at: *mut u8) -> Talk {
    // SAFETY: `at` is `State::room`: aligned for `F`, with its size, in a kernel block of our own, and empty (`drop_talk` ran).
    unsafe { at.cast::<F>().write(make(s)) };
    Talk { at, poll: poll_it::<F>, end: end_it::<F> }
}

/// The block, taken with the first start and kept.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn shared(st: &mut State) -> Option<&'static Shared> {
    if st.shared.is_none() {
        let (size, align) = layout_of(&(talk as fn(_) -> _));
        let at = size_of::<Shared>().next_multiple_of(align);
        let (_, b) = crate::psram::alloc_kernel(Kind::Data, at + size, Purpose::KernelData, Keep::Service).ok()?;
        let p = (CACHED_BASE + b.off) as *mut u8;
        kprintln!("c6 bt: {} bytes of PSRAM, {size} of them the start-up", at + size);
        // SAFETY: a kernel block of that size, page aligned and held by nothing else. `Shared` goes to its start and is only
        // shared from here on; the future's room begins behind it, aligned.
        unsafe {
            p.cast::<Shared>().write(Shared { slots: BtSlots::new(), info: Cell::new(None) });
            st.shared = Some(&*p.cast::<Shared>());
            st.room = p.add(at);
        }
    }
    st.shared
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn drop_talk(st: &mut State) {
    if let Some(t) = st.talk.take() {
        // SAFETY: `begin` made it, and `take` forgets it.
        unsafe { (t.end)(t.at) };
    }
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn apply(st: &mut State, s: &mut Session, act: Act) {
    match act {
        Act::None => {}
        Act::Begin => {
            drop_talk(st);
            if let Some(sh) = st.shared {
                sh.info.set(None);
                st.talk = Some(begin(talk, sh, st.room));
            }
        }
        Act::SwitchOn => _ = s.bt_switch(true),
        Act::SwitchOff => {
            drop_talk(st);
            let _ = s.bt_switch(false);
        }
        Act::End => drop_talk(st),
    }
}

/// The C6 said what its controller does.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn said(s: &mut Session, b: BtState) {
    let said = match b {
        BtState::On => Said::On,
        BtState::Off => Said::Off,
        BtState::Refused(why) => {
            kprintln!("c6 bt: refused: {}", refusal(why));
            Said::Refused
        }
    };
    if said == Said::Off {
        kprintln!("c6 bt: off");
    }
    let st = state();
    let act = st.life.said(said, ms());
    apply(st, s, act);
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn refusal(why: u8) -> &'static str {
    match why {
        bt_refusal::NO_MEMORY => "no memory",
        bt_refusal::NOT_IN_IMAGE => "no controller in this C6 image",
        bt_refusal::NO_LIVE_HOST => "no live host",
        bt_refusal::FAULT => "controller fault",
        _ => "unknown reason",
    }
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn link_down() {
    let st = state();
    if st.life.link_down(ms()) == Act::End {
        kprintln!("c6 bt: off, the link is down");
        drop_talk(st);
    }
}

/// One link pass, after the session's poll.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn pump(s: &mut Session) {
    let st = state();
    if st.life.phase() == Phase::Off {
        return;
    }
    let mut act = st.life.tick(ms());
    if act != Act::None {
        kprintln!("c6 bt: the c6 does not answer the switch");
    } else if radios::get().airplane() {
        act = st.life.failed(ms());
    }
    apply(st, s, act);
    let Some(t) = st.talk else { return };
    // SAFETY: `begin` made it in `room`, and nothing moves or drops it but `drop_talk`.
    if let Some(e) = unsafe { (t.poll)(t.at) } {
        let (what, code) = e.reason();
        kprintln!("c6 bt: failed: {what} {code:#x}");
        let act = st.life.failed(ms());
        // a future that has ended is not polled again, whatever the order says
        drop_talk(st);
        apply(st, s, act);
    } else if st.life.phase() == Phase::Starting
        && let Some(i) = st.shared.and_then(|sh| sh.info.get())
    {
        st.life.started(ms());
        kprintln!("c6 bt: on {}", Shown(&i));
    }
}

struct Shown<'a>(&'a Info);

impl core::fmt::Display for Shown<'_> {
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let (i, v) = (self.0, &self.0.version);
        write!(
            f,
            "hci={} rev={:#x} lmp={} sub={:#x} maker={:#x} acl={}x{}",
            v.hci_version, v.hci_revision, v.lmp_version, v.lmp_subversion, v.manufacturer, i.acl_len, i.acl_count
        )
    }
}

/// One line that `btcmd::is_bt`. Every reply ends with `ok` or `err reason=`, as `cold::wifi::word`'s.
#[inline(never)]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn word(line: &str) {
    use crate::kreplyln;
    let done = btcmd::parse(line)
        .and_then(|cmd| super::super::prodlink::with_session(|s| run(s, cmd)).unwrap_or(Err("no_link")));
    match done {
        Ok(()) => kreplyln!("ok"),
        Err(reason) => kreplyln!("err reason={reason}"),
    }
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn run(s: &mut Session, cmd: Bt) -> Result<(), &'static str> {
    use crate::kreplyln;
    let st = state();
    match cmd {
        Bt::Start => {
            if radios::get().airplane() {
                return Err("radio_off");
            }
            if !s.is_up() {
                return Err("no_link");
            }
            if !s.bt_known() {
                return Err("old_c6");
            }
            s.bt_attach(&shared(st).ok_or("no_memory")?.slots);
            let act = st.life.start(ms())?;
            apply(st, s, act);
            kreplyln!("bt start asked");
        }
        Bt::Info => {
            let c = st.shared.map(|sh| sh.slots.counts()).unwrap_or_default();
            kreplyln!("bt info phase={} tx={} rx={} bad={}", phase(st.life.phase()), c.tx, c.rx, c.bad);
            if st.life.phase() == Phase::On
                && let Some(i) = st.shared.and_then(|sh| sh.info.get())
            {
                kreplyln!("bt info {}", Shown(&i));
            }
        }
        Bt::Stop => {
            let act = st.life.stop(ms())?;
            apply(st, s, act);
            kreplyln!("bt stop asked");
        }
    }
    Ok(())
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn phase(p: Phase) -> &'static str {
    match p {
        Phase::Off => "off",
        Phase::Asked => "asked",
        Phase::Starting => "starting",
        Phase::On => "on",
        Phase::Stopping => "stopping",
    }
}
