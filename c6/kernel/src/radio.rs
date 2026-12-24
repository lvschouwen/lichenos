//! esp-radio on the Lichen C6 kernel (#735, owner decisions 2026-12-08: our trap entry and scheduler implement the
//! driver trait, XIP, esp-alloc). The adapter maps esp-radio-rtos-driver's scheduler and wait-queue traits onto
//! `threads` (the semaphores, queues and timers are the crate's Compat types on top of the wait queues), dispatches
//! the Wi-Fi interrupt from `k_trap`, and runs the radio thread: the station the P4 asks for (`station`, #770), or in
//! the `radio-scan` bench build a passive Wi-Fi scan with no transmission.
//!
//! Context rule: esp-radio calls the adapter from threads and, through the blob's interrupt handler, from the trap.
//! In the trap (`threads::in_isr`) nothing may `ecall`: notify and yield act on the scheduler directly, a blocking
//! call panics. The UART shows no SSID, BSSID or MAC: bench logs are quoted in a public issue.
use crate::threads;
use core::ffi::c_void;
use core::fmt::Write;
use core::ptr::NonNull;
use esp_radio::wifi::scan::{ScanConfig, ScanTypeConfig};
use esp_radio::wifi::{ControllerConfig, WifiController};
use esp_radio_rtos_driver::semaphore::{SemaphoreHandle, SemaphoreKind, SemaphorePtr};
use esp_radio_rtos_driver::wait_queue::{WaitQueueImplementation, WaitQueuePtr};
use esp_radio_rtos_driver::{SchedulerImplementation, ThreadPtr};
use lichen_c6_sched::{MAX_PRIO, Tid};

/// The CPU line esp-radio's `set_isr` maps the Wi-Fi MAC and PWR interrupts to: esp-hal's Priority1 line, the first
/// of the C6's vectored range (esp-metadata-generated esp32c6 `[vector 0] 16`). esp-hal programs only the matrix map
/// (`map_raw`); type, priority and enable are ours (`tick::line_on`).
pub const LINE: u32 = 16;
/// The radio heap (esp-alloc, owner decision 3): 72 KB held a scan-only image; a WPA2 station (#770) also holds the
/// supplicant and the dynamic RX/TX buffers, so it gets 40 KB more until a joined run's heap_min says what it needs.
#[cfg(not(feature = "ble"))]
pub const HEAP_BYTES: usize = 112 * 1024;
#[cfg(feature = "ble")]
pub const HEAP_BYTES: usize = crate::ble::HEAP_BYTES;
/// Passive dwell per channel: long enough to catch a beacon (102.4 ms interval), short of esp-radio's 1500 ms warning.
const PASSIVE_MS: u64 = 120;
const SCAN_EVERY_MS: u32 = 30_000;
/// At most this many APs in the scan line (channel and RSSI each, nothing that identifies a network).
const LINE_APS: usize = 16;

unsafe extern "C" {
    /// esp-radio's handler for both Wi-Fi interrupt sources (os_adapter/esp32c6.rs; WIFI_PWR dispatches the same).
    fn WIFI_MAC();
}

/// The Wi-Fi interrupt, from `k_trap` with `IN_ISR` set.
#[inline(always)]
pub fn isr() {
    // SAFETY: esp-radio's interrupt entry, made to be called from the CPU interrupt its set_isr mapped; it runs the
    // handler the blob registered (none yet: it returns).
    unsafe { WIFI_MAC() }
}

fn tid_ptr(t: Tid) -> ThreadPtr {
    // never null: tid + 1; never dereferenced (an opaque handle for esp-radio)
    NonNull::new(core::ptr::without_provenance_mut((t.0 as usize + 1) << 4)).unwrap_or(NonNull::dangling())
}

fn ptr_tid(p: ThreadPtr) -> Tid {
    Tid(((p.as_ptr() as usize >> 4) - 1) as u8)
}

const QUEUE_TAG: usize = 0x5100_0000;

fn queue_ptr(id: u16) -> WaitQueuePtr {
    NonNull::new(core::ptr::without_provenance_mut(QUEUE_TAG | (id as usize) << 4)).unwrap_or(NonNull::dangling())
}

fn ptr_queue(p: WaitQueuePtr) -> u16 {
    let a = p.as_ptr() as usize;
    assert!(a & !0xFFFF == QUEUE_TAG, "c6 radio: not a wait queue of ours");
    ((a & 0xFFFF) >> 4) as u16
}

/// The microsecond clock esp-radio sees: SYSTIMER, the clock the tick deadlines are computed against.
pub(crate) fn now_us() -> u64 {
    crate::hw::systimer() / 16
}

struct Adapter;

impl SchedulerImplementation for Adapter {
    fn initialized(&self) -> bool {
        threads::started()
    }

    fn yield_task(&self) {
        if threads::in_isr() { threads::isr_yield() } else { threads::yield_now() }
    }

    fn yield_task_from_isr(&self) {
        self.yield_task()
    }

    fn current_task(&self) -> ThreadPtr {
        tid_ptr(threads::current())
    }

    fn max_task_priority(&self) -> u32 {
        MAX_PRIO as u32
    }

    fn task_create(
        &self,
        name: &str,
        task: extern "C" fn(*mut c_void),
        param: *mut c_void,
        priority: u32,
        _core_id: Option<u32>,
        task_stack_size: usize,
    ) -> ThreadPtr {
        let prio = priority.clamp(1, MAX_PRIO as u32) as u8;
        let args = [task as usize, param as usize];
        match threads::spawn_pooled(
            name,
            pooled_entry as extern "C" fn(usize, usize) -> ! as usize,
            args,
            prio,
            task_stack_size,
        ) {
            Ok(t) => {
                #[cfg(feature = "ble")]
                crate::ble::task_made(t);
                say(format_args!(
                    "c6 radio: task {name} asked prio {priority} stack {task_stack_size}: tid {} prio {prio}",
                    t.0
                ));
                tid_ptr(t)
            }
            Err(e) => panic!("c6 radio: task {name} ({task_stack_size} B, prio {priority}) refused: {e:?}"),
        }
    }

    fn schedule_task_deletion(&self, task_handle: Option<ThreadPtr>) {
        match task_handle {
            None => threads::exit_current(),
            Some(p) => threads::delete(ptr_tid(p)),
        }
    }

    fn current_task_thread_semaphore(&self) -> SemaphorePtr {
        let s = threads::thread_semaphore(|| {
            SemaphoreHandle::new(SemaphoreKind::Counting { max: 1, initial: 0 }).leak().as_ptr() as usize
        });
        NonNull::new(s as *mut ()).unwrap_or(NonNull::dangling())
    }

    unsafe fn task_priority(&self, task: ThreadPtr) -> u32 {
        threads::priority(ptr_tid(task)).unwrap_or(0) as u32
    }

    unsafe fn set_task_priority(&self, task: ThreadPtr, priority: u32) {
        threads::set_priority(ptr_tid(task), priority.clamp(1, MAX_PRIO as u32) as u8)
    }

    fn usleep(&self, us: u32) {
        self.usleep_until(now_us() + us as u64)
    }

    fn usleep_until(&self, target: u64) {
        threads::sleep_until_tick(threads::tick_at_us(target))
    }

    fn now(&self) -> u64 {
        now_us()
    }
}

/// A pool thread's first frame starts here: a0 = esp-radio's task function, a1 = its parameter.
extern "C" fn pooled_entry(task: usize, param: usize) -> ! {
    // SAFETY: `task` is the `extern "C" fn(*mut c_void)` task_create was given (Adapter::task_create packs it).
    let f = unsafe { core::mem::transmute::<usize, extern "C" fn(*mut c_void)>(task) };
    f(param as *mut c_void);
    threads::exit_current()
}

struct Queues;

impl WaitQueueImplementation for Queues {
    fn create() -> WaitQueuePtr {
        match threads::queue_create() {
            Some(id) => queue_ptr(id),
            None => panic!(
                "c6 radio: wait queue ids used up ({} of {})",
                lichen_c6_sched::MAX_QUEUES,
                lichen_c6_sched::MAX_QUEUES
            ),
        }
    }

    unsafe fn delete(queue: WaitQueuePtr) {
        let id = ptr_queue(queue);
        assert!(threads::queue_delete(id), "c6 radio: wait queue {id} deleted twice");
    }

    unsafe fn wait_until(queue: WaitQueuePtr, deadline_instant: Option<u64>) {
        if threads::in_isr() {
            // a take with a timeout from the interrupt (0 in practice): nothing can block here; the caller's loop
            // re-checks and gives up at its deadline. Without one it would wait forever: a bug to name.
            assert!(deadline_instant.is_some(), "c6 radio: wait without a deadline in an interrupt");
            return;
        }
        threads::wait_until_tick(ptr_queue(queue), deadline_instant.map(threads::tick_at_us))
    }

    unsafe fn notify(queue: WaitQueuePtr) {
        let id = ptr_queue(queue);
        if threads::in_isr() {
            threads::isr_notify(id);
        } else {
            threads::notify(id)
        }
    }

    unsafe fn notify_from_isr(queue: WaitQueuePtr, higher_prio_task_waken: Option<&mut bool>) {
        let id = ptr_queue(queue);
        if threads::in_isr() {
            let woke = threads::isr_notify(id);
            if let Some(w) = higher_prio_task_waken {
                *w |= woke;
            }
        } else {
            threads::notify(id)
        }
    }
}

esp_radio_rtos_driver::register_scheduler_implementation!(static SCHEDULER: Adapter = Adapter);
esp_radio_rtos_driver::register_wait_queue_implementation!(Queues);
esp_radio_rtos_driver::register_semaphore_implementation!(esp_radio_rtos_driver::semaphore::CompatSemaphore);
// the timer task between the SDIO thread (4) and the Wi-Fi task (clamped to MAX_PRIO)
esp_radio_rtos_driver::register_timer_implementation!(esp_radio_rtos_driver::timer::CompatTimer<5>);
esp_radio_rtos_driver::register_queue_implementation!(esp_radio_rtos_driver::queue::CompatQueue);

/// A line of at most 200 bytes, formatted then printed whole (`threads::print`).
struct Out {
    buf: [u8; 200],
    n: usize,
}

impl Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let room = self.buf.len() - self.n;
        let take = s.len().min(room);
        self.buf[self.n..self.n + take].copy_from_slice(&s.as_bytes()[..take]);
        self.n += take;
        Ok(())
    }
}

pub(crate) fn say(args: core::fmt::Arguments) {
    let mut o = Out { buf: [0; 200], n: 0 };
    let _ = o.write_fmt(args);
    let _ = o.write_str("\n");
    threads::print(&o.buf[..o.n]);
}

/// Poll a future to completion from a thread: the scan's only await is esp-radio's event channel, so polling every
/// 10 ms (asleep in between, never spinning above idle) costs nothing a waker would save.
pub(crate) fn block_on<F: core::future::Future>(f: F) -> F::Output {
    let mut f = core::pin::pin!(f);
    let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
    loop {
        if let core::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        threads::sleep_ms(10);
    }
}

/// In the radio-scan bench build only (review-735 M1): black_box makes the production and bench images run the same
/// code, so c6/check.sh tells them apart by this text: present in kernel-c6-radio-scan.bin, absent from kernel-c6.bin.
#[cfg(feature = "radio-scan")]
#[used]
static RADIO_SCAN_MARKER: &str = "LICHEN-C6-RADIO-SCAN-BUILD";

/// The radio thread: the station the P4 asks for (`station::run`); in the radio-scan bench build instead Wi-Fi up as a
/// station that never joins, then a passive scan every 30 s (no probe request, no transmission), each summarised in one
/// `c6 wifi: scan` line.
pub fn thread() -> ! {
    // after the boot lines and the SDIO slave's start
    threads::sleep_ms(500);
    // Off unless the bench build asks for it (feature `radio-scan`). black_box keeps the decision a run-time one, so the
    // radio code stays linked (and its libraries checked against radio-blobs.toml) in the production image too.
    #[cfg(feature = "radio-scan")]
    say(format_args!("c6 wifi: {}", RADIO_SCAN_MARKER));
    if !core::hint::black_box(cfg!(feature = "radio-scan")) {
        crate::station::run();
    }
    crate::tick::line_on(LINE);
    // SAFETY: the WIFI peripheral's only user; kmain dropped esp_hal::init's Peripherals unused.
    let wifi = unsafe { esp_hal::peripherals::WIFI::steal() };
    let t0 = now_us();
    let mut ctl = match WifiController::new(wifi, ControllerConfig::default()) {
        Ok(c) => c,
        Err(e) => {
            say(format_args!("c6 wifi: init FAIL {e:?}"));
            loop {
                threads::sleep_ms(60_000);
            }
        }
    };
    say(format_args!("c6 wifi: up in {} ms, station mode, never joins; {}", (now_us() - t0) / 1000, map_line()));
    let scan = ScanConfig::default()
        .with_scan_type(ScanTypeConfig::Passive(esp_hal::time::Duration::from_millis(PASSIVE_MS)))
        .with_show_hidden(true);
    loop {
        let t0 = now_us();
        match block_on(ctl.scan_async(&scan)) {
            Ok(aps) => {
                let mut o = Out { buf: [0; 200], n: 0 };
                let best = aps.iter().map(|a| a.signal_strength).max().unwrap_or(0);
                let _ = write!(
                    o,
                    "c6 wifi: scan passive {PASSIVE_MS} ms/ch n={} best={best} ms={} aps=",
                    aps.len(),
                    (now_us() - t0) / 1000
                );
                for (i, a) in aps.iter().take(LINE_APS).enumerate() {
                    let _ = write!(o, "{}{}/{}", if i > 0 { "," } else { "" }, a.channel, a.signal_strength);
                }
                let _ = o.write_str("\n");
                threads::print(&o.buf[..o.n]);
            }
            Err(e) => say(format_args!("c6 wifi: scan FAIL {e:?}")),
        }
        status();
        threads::sleep_ms(SCAN_EVERY_MS);
    }
}

/// The interrupt matrix's map of the two Wi-Fi sources, read back (both must name `LINE`).
fn map_line() -> Out {
    use esp_hal::peripherals::Interrupt;
    const INTMTX: usize = 0x6001_0000;
    // SAFETY: reads of two interrupt-matrix map registers.
    let rd = |s: Interrupt| unsafe { core::ptr::read_volatile((INTMTX + 4 * s as usize) as *const u32) };
    let mut o = Out { buf: [0; 200], n: 0 };
    let _ = write!(o, "irq map mac->{} pwr->{} (line {LINE})", rd(Interrupt::WIFI_MAC), rd(Interrupt::WIFI_PWR));
    o
}

impl core::fmt::Display for Out {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(core::str::from_utf8(&self.buf[..self.n]).unwrap_or("?"))
    }
}

/// The radio's resources after a scan or a station change: pool stacks, wait-queue ids and the heap.
pub(crate) fn status() {
    let (used, peak, largest, q, qpeak) = threads::radio_counts();
    let h = heap();
    say(format_args!(
        "c6 radio: pool {used}/{} peak {peak} largest_req {largest} (slot {}), queues {q} peak {qpeak} of {}, heap free {} min {} of {HEAP_BYTES}, deferred {}",
        lichen_c6_sched::pool::RADIO_SLOTS,
        threads::POOL_BYTES,
        lichen_c6_sched::MAX_QUEUES - lichen_c6_sched::pool::FIRST_DYNAMIC_QUEUE,
        h.free,
        h.min_free,
        threads::DEFERRED.load(core::sync::atomic::Ordering::Relaxed)
    ));
}

/// The heap's numbers for the diag line: free now and the low-water mark (esp-alloc's peak use); no largest block.
pub fn heap() -> lichen_c6_diag::Heap {
    let s = esp_alloc::HEAP.stats();
    lichen_c6_diag::Heap {
        free: (s.size - s.current_usage) as u32,
        min_free: (s.size - s.max_usage) as u32,
        largest: None,
    }
}
