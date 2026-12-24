//! The machine behind the sound output (#874), as cold code (#793): core 0's serve loop only, reached through `blk`'s KCOLD
//! entry like the entropy service. The rules are `lichen_kcore::sndout`'s, the registers `hw::i2s`'s; this file joins them
//! to the allocator's book, to the display service's focus and to the audio process's block.
//!
//! - **Off until there is an audio process:** the first one to run brings I2S0 up; an image without one touches no pin of it.
//! - **No interrupt.** Core 0 passes here at least once a millisecond (its own tick) and the DMA holds 30 ms, so the end of a
//!   block is seen by polling, and nothing is routed or handled while nothing plays. A pass without sound is a few loads.
//! - **Late by design:** while core 0 is busy for longer than the queue (a flash sector erase, 45 ms typical and 400 ms at
//!   most; a card that does not answer, about 0.8 s) the DMA's list ends, there is silence, and `late` counts one.
//!
//! Linker: the glob `prod::snddrv` puts every function here into KCOLD (kernel/build.rs).
use super::blk::{AUDIO_INDEX, AUDIO_PID};
use crate::global::Global;
use crate::kprintln;
use crate::platform::hw::i2s::{self, Mem, Out};
use core::sync::atomic::{AtomicU32, Ordering::*};
use lichen_abi::svc::sndout::{RATE, SAMPLES, SAMPLES_AT};
use lichen_kcore::ipc::{ConnInfo, SvcOut, MSG_MAX};
use lichen_kcore::sndout::{Host, SndOut};

const _: () = assert!(i2s::SAMPLES == SAMPLES && RATE == 48_000);

/// What the DMA reads: internal memory, the kernel's own.
static MEM: Global<Mem> = Global::new(Mem::new());

struct Board {
    out: Option<Out>,
    tried: bool,
}

impl Board {
    fn bring_up(&mut self) {
        if core::mem::replace(&mut self.tried, true) {
            return;
        }
        let Ok(buf) = crate::dma::map().buf(MEM.as_ptr() as usize as u32, i2s::MEM_BYTES, i2s::MEM_ALIGN) else {
            kprintln!("sound: off dma");
            return;
        };
        // SAFETY: core 0's serve loop, outside any trap, once per boot (`tried`); `buf` is `MEM`, a `Mem` in the kernel's
        // internal memory (the DMA map checked it) that nothing else names.
        match unsafe { Out::new(buf) } {
            Ok(o) => {
                self.out = Some(o);
                kprintln!("sound: up, amplifier off");
            }
            // short texts: a cold function's format strings still sit in the loaded image's read-only data
            Err(e) => kprintln!("sound: off {}", e as u8),
        }
    }
}

impl Host for Board {
    fn present(&self) -> bool {
        self.out.as_ref().is_some_and(Out::ok)
    }
    fn focus(&self) -> u32 {
        super::dispsvc::focus().unwrap_or(0)
    }
    fn owns(&self, index: usize, addr: u32, len: u32) -> bool {
        // a process's index is its owner number in the allocator's book
        crate::psram::owns_data(index, addr as usize, len as usize)
    }
    fn seq(&self, addr: u32) -> u32 {
        // SAFETY: `SndOut` passes only the address that `owns` and the alignment check accepted, and forgets it in the step
        // that ends the process, so this is a word of a live process's data block, mapped and readable by M.
        unsafe { &*(addr as usize as *const AtomicU32) }.load(Acquire)
    }
    fn copy(&mut self, addr: u32, buf: usize) {
        let Some(out) = self.out.as_mut() else { return };
        let from = (addr + SAMPLES_AT) as usize as *const u32;
        // SAFETY: as in `seq`, for the block's samples behind its number (`SAMPLES_AT + 2 * SAMPLES` bytes were checked).
        // Volatile: the process may write at the same time, and then the copy is thrown away (`SndOut::take`).
        out.fill(buf, |n| unsafe { core::ptr::read_volatile(from.add(n)) });
    }
    fn queue(&mut self, desc: usize, buf: usize, after: Option<usize>, running: bool) {
        if let Some(out) = self.out.as_mut() {
            out.queue(desc, buf, after, running);
        }
    }
    fn start(&mut self, desc: usize) {
        if let Some(out) = self.out.as_mut() {
            out.start(desc);
        }
    }
    fn finished(&self) -> Option<usize> {
        self.out.as_ref().and_then(Out::finished)
    }
    fn stop(&mut self) {
        if let Some(out) = self.out.as_mut() {
            out.stop();
        }
    }
}

static SND: Global<SndOut<Board>> = Global::new(SndOut::new(Board { out: None, tried: false }));

/// The service, which knows the audio process that runs now (`blk::audio_started`).
fn snd() -> &'static mut SndOut<Board> {
    // SAFETY: core 0's router and serve loop only, outside any trap; each entry takes the reference once and ends it.
    let s = unsafe { SND.get() };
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
    snd().poll(now_ms())
}
