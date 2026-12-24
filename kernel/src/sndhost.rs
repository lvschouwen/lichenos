//! The sound output's machine (#874): `lichen_kcore::sndout`'s rules on `hw::i2s`'s registers, the allocator's book and the
//! audio process's block. Core 0 outside any trap only. Two users: the prod images (`prod::snddrv`) and check-c's rows
//! (`bringup_sound`), so the rows run the code that ships.
//!
//! Linker: the glob `sndhost` puts every function here into KCOLD in the images that have it (kernel/build.rs).
use crate::global::Global;
use crate::kprintln;
use crate::platform::hw::i2s::{self, Mem, Out};
use core::sync::atomic::{AtomicU32, Ordering::Acquire};
use lichen_abi::svc::sndout::{RATE, SAMPLES, SAMPLES_AT};
use lichen_kcore::sndout::Host;

const _: () = assert!(i2s::SAMPLES == SAMPLES && RATE == 48_000);

/// What the DMA reads: internal memory, the kernel's own. In a check image it is part of the loaded image: that image's bss
/// must end below the app slots, and has no room for it.
#[cfg_attr(feature = "check", unsafe(link_section = ".data.sound_mem"))]
static MEM: Global<Mem> = Global::new(Mem::new());

pub struct Board {
    pub out: Option<Out>,
    tried: bool,
    /// The process whose window is in front, 0 for none. Its user sets it before each call: a function pointer here would be
    /// resident data that names cold code, which tools/check_image.py refuses.
    pub front: u32,
}

impl Board {
    pub const fn new() -> Board {
        Board { out: None, tried: false, front: 0 }
    }

    /// Bring I2S0 up, once per boot. A failure leaves the output absent.
    pub fn bring_up(&mut self) {
        if core::mem::replace(&mut self.tried, true) {
            return;
        }
        let Ok(buf) = crate::dma::map().buf(MEM.as_ptr() as usize as u32, i2s::MEM_BYTES, i2s::MEM_ALIGN) else {
            kprintln!("sound: off dma");
            return;
        };
        // SAFETY: core 0 outside any trap, once per boot: each image has one `Board` (`tried`); `buf` is `MEM`, a `Mem` in
        // the kernel's internal memory (the DMA map checked it) that nothing else names.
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
        self.front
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
