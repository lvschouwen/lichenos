//! The sound output in the prod images (#874), as cold code (#793): core 0's serve loop only, reached through `blk`'s KCOLD
//! entry like the entropy service. The rules are `lichen_kcore::sndout`'s, the machine is `crate::sndhost`'s; this file ties
//! them to the audio process that runs now and to the display service's focus.
//!
//! - **Off until there is an audio process:** the first one to run brings I2S0 up; an image without one touches no pin of it.
//! - **No interrupt.** Core 0 passes here at least once a millisecond (its own tick) and the DMA holds 30 ms, so the end of a
//!   block is seen by polling, and nothing is routed or handled while nothing plays. A pass without sound
//!   is a few loads from memory: no register is touched, the DMA is parked and the I2S clocks are off.
//! - **Late by design:** the longest known passes are longer than those 30 ms (a flash sector erase, 45 ms typical and
//!   400 ms at most; a card that does not answer, about 0.8 s). Then the DMA's list ends, there is silence, and `late`
//!   counts one.
//!
//! Linker: the glob `prod::snddrv` puts every function here into KCOLD (kernel/build.rs).
use super::blk::{AUDIO_INDEX, AUDIO_PID};
use crate::global::Global;
use crate::sndhost::Board;
use core::sync::atomic::Ordering::*;
use lichen_kcore::ipc::{ConnInfo, SvcOut, MSG_MAX};
use lichen_kcore::sndout::SndOut;

static SND: Global<SndOut<Board>> = Global::new(SndOut::new(Board::new()));

/// The service, which knows the audio process that runs now (`blk::audio_started`) and the one in front.
fn snd() -> &'static mut SndOut<Board> {
    // SAFETY: core 0's router and serve loop only, outside any trap; each entry takes the reference once and ends it.
    let s = unsafe { SND.get() };
    s.host().front = super::dispsvc::focus().unwrap_or(0);
    let pid = AUDIO_PID.load(Acquire);
    if pid != 0 && s.owner() != Some(pid) {
        s.host().bring_up();
        s.started(AUDIO_INDEX.load(Relaxed) as usize, pid);
    }
    s
}

fn now_ms() -> u32 {
    (crate::timebase::now_us() / 1000) as u32
}

pub(super) fn call(c: &ConnInfo, buf: &mut [u8; MSG_MAX], len: usize) -> SvcOut {
    snd().call_at(c, buf, len, now_ms())
}

pub(super) fn closed(c: &ConnInfo) {
    snd().conn_closed(c.conn);
}

/// Process `i`, which was the audio process, ended.
pub(super) fn ended(i: usize) {
    snd().ended(i);
}

/// One serve pass. The connection to signal, if any.
pub(super) fn poll() -> Option<u8> {
    let s = snd();
    // without sound no register is read, the clock's included
    let now = if s.busy() { now_ms() } else { 0 };
    s.poll(now)
}
