//! Bench only (feature `benchfmt`, never in a prod image: check.sh keeps its marker out of the prod bundle). On the
//! `sd-image` kernel the card is a blank RAM disk; this formats the hybrid layout on it (the explicit provisioning act,
//! here on a disk that is not a card), then times what the bench row asks: a 256-sector read through the block service
//! (per-sector latency of BLK) and the first idle step (the allocator scan). One line each:
//! `fs-svc: benchfmt read256_us=A format_us=B` and `fs-svc: benchfmt scan_us=C stack_spare=D stack_used=E`.
use super::{abi, stack, Dev, Srv, FILES};
use lichen_fs::server::Medium;
use lichen_fs::{format_hybrid_in, BlockDevice};

/// The system partition of the 4 MiB RAM disk: 1 MiB (the first partition starts at sector 2048).
const SYS_SECTORS: u64 = 2048;
/// 256 sectors in 8-sector reads (4 KiB on the stack at a time).
const READ_CHUNKS: u64 = 32;

pub fn now() -> u64 {
    abi::time_mono().unwrap_or(0)
}

fn say(args: core::fmt::Arguments<'_>) {
    let mut l = abi::Line::new();
    let _ = core::fmt::Write::write_fmt(&mut l, args);
    abi::write(l.as_str());
}

/// Once, while the card is blank: time the reads, format, mount. `token` is the process's one mount token.
pub fn provision(srv: &mut Srv, token: &mut super::Tok) -> bool {
    let Some((mut dev, _)) = srv.medium().attach() else { return false };
    let mut buf = [0u8; 8 * lichen_fs::SECTOR];
    let t0 = now();
    for i in 0..READ_CHUNKS {
        if dev.read_sectors(i * 8, &mut buf).is_err() {
            say(format_args!("fs-svc: benchfmt read failed at {i}\n"));
            return false;
        }
    }
    let read_us = now().saturating_sub(t0);
    let t1 = now();
    let r = format_hybrid_in::<Dev, FILES>(dev, SYS_SECTORS, token);
    say(format_args!(
        "fs-svc: benchfmt read256_us={read_us} format_us={} format={}\n",
        now().saturating_sub(t1),
        r.is_ok() as u8
    ));
    srv.forget_refusal();
    r.is_ok()
}

/// After the idle step: its time and the stack's mark.
pub fn idle_done(us: u64) {
    let (spare, used) = stack::spare();
    say(format_args!("fs-svc: benchfmt scan_us={us} stack_spare={spare} stack_used={used}\n"));
}
