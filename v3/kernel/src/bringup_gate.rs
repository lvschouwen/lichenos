//! The degraded-boot gate's rows (#682, check-a, after the PSRAM rows): prod's gate (kcore `gate`) over the facts this
//! boot measured (what a1 held, core 0's and core 1's PMA, the PSRAM size init found), then once per reason with that
//! one fact injected. `gate.found` PASSes when the measured boot would start its apps; each injected row PASSes when
//! the gate names its reason and the health watch would then expect core 0's heartbeat only. A real fault the gate
//! ranks earlier shows as `gate.found` FAIL and makes the later injected rows name that reason instead.
use crate::bringup::{begin, record};
use lichen_kcore::check::Tally;
use lichen_kcore::gate::{self, Degraded, Facts, Handoff};
use lichen_kcore::palloc::PSRAM_BYTES;

pub fn run(t: &mut Tally, boot: Handoff, pma: [bool; 2], psram: Option<usize>) {
    begin("gate");
    let found = Facts { boot, pma, psram_bytes: psram };
    let d = gate::gate(&found);
    record(
        t,
        "gate.found",
        Some(d.is_none()),
        format_args!("boot {boot:?}, PMA cores {pma:?}, PSRAM {psram:?} B: apps {}", d.map_or("all", |d| d.token())),
    );
    let safe = Handoff::Stage { safe: true, trial: false, reset_reason: 0 };
    let injected: [(&str, Degraded, Facts); 5] = [
        ("gate.safe", Degraded::Safe, Facts { boot: safe, ..found }),
        ("gate.bootinfo", Degraded::BootInfo, Facts { boot: Handoff::Invalid, ..found }),
        ("gate.pma0", Degraded::Pma(0), Facts { pma: [false, pma[1]], ..found }),
        ("gate.pma1", Degraded::Pma(1), Facts { pma: [pma[0], false], ..found }),
        // a chip half the size the arenas assume (MR2 density)
        ("gate.psram", Degraded::Psram, Facts { psram_bytes: Some(PSRAM_BYTES / 2), ..found }),
    ];
    for (id, want, f) in injected {
        let got = gate::gate(&f);
        let beating = gate::beating(got);
        record(
            t,
            id,
            Some(got == Some(want) && beating == [true, false]),
            format_args!(
                "injected {}: apps {} ({}), heartbeats watched {beating:?}",
                want.token(),
                got.map_or("all", |d| d.token()),
                got.map_or("-", |d| d.reason())
            ),
        );
    }
}
