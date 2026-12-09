//! The service-kill dev command (#797, the `svc-kill` image only; prod's console has no such verb): the line
//! `svckill <service id>` ends the process behind that service id, so the bench can run the restart and EPIPE rows
//! (ADR-001 section 6). The id is decimal; a process that is not a service is not reachable (the apps keep `kill`).
//!
//! The grammar, the one-request desk and every refusal's reason live here (host-tested); the kernel only looks the id up
//! in its supervisor (`Supervisor::index_of_service`) and sends the kill. Nothing in prod calls this module, so the
//! linker drops it; check.sh proves it (a prod image has no `svckill` symbol and no reply text).

/// Whether `line` is a service-kill dev command (well formed or not): the dev console answers it, nothing else does.
/// Words split on ASCII whitespace, exactly as `parse` does (a tab after the verb is still the verb).
pub fn is_svckill(line: &str) -> bool {
    line.split_ascii_whitespace().next() == Some("svckill")
}

/// Why a `svckill` was not carried out: the reason a dev console reply names (`err=...`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The line itself: `missing_arg`, `bad_arg`, `bad_id`.
    Line(&'static str),
    /// An earlier request has not been sent yet.
    Busy,
    /// This image has no services (a load-ram boot, an empty table).
    NoServices,
    /// No service has this id.
    NoService,
    /// The process is not running (already ended, or never started).
    NotRunning,
    /// The kill could not be sent.
    KillFailed,
}

impl Refusal {
    pub const fn reason(self) -> &'static str {
        match self {
            Refusal::Line(r) => r,
            Refusal::Busy => "busy",
            Refusal::NoServices => "no_services",
            Refusal::NoService => "no_service",
            Refusal::NotRunning => "not_running",
            Refusal::KillFailed => "kill_failed",
        }
    }
}

/// The service id, or the line's refusal.
pub fn parse(line: &str) -> Result<u16, Refusal> {
    let mut t = line.split_ascii_whitespace();
    // `is_svckill` came first in the console; a line that is not the verb is as malformed as a stray word
    if t.next() != Some("svckill") {
        return Err(Refusal::Line("bad_arg"));
    }
    let id = t.next().ok_or(Refusal::Line("missing_arg"))?;
    if t.next().is_some() {
        return Err(Refusal::Line("bad_arg"));
    }
    if id.len() > 1 && id.starts_with('0') {
        return Err(Refusal::Line("bad_id"));
    }
    // by hand: `str::parse` is several hundred bytes of the load-ram window this image sits at the edge of
    let mut v: u32 = 0;
    for b in id.bytes() {
        let d = u32::from(b.wrapping_sub(b'0'));
        v = v.wrapping_mul(10).wrapping_add(d);
        if d > 9 || v > u32::from(u16::MAX) {
            return Err(Refusal::Line("bad_id"));
        }
    }
    Ok(v as u16)
}

/// The one request waiting for the next process-manager round (the round holds the link to core 1).
#[derive(Debug, Default)]
pub struct Desk {
    pending: Option<u16>,
}

impl Desk {
    pub const fn new() -> Self {
        Desk { pending: None }
    }

    /// Take a line: the id when it was posted, or the refusal (with the id when the line had one).
    pub fn post(&mut self, line: &str) -> Result<u16, (Option<u16>, Refusal)> {
        let id = parse(line).map_err(|r| (None, r))?;
        if self.pending.is_some() {
            return Err((Some(id), Refusal::Busy));
        }
        self.pending = Some(id);
        Ok(id)
    }

    pub fn take(&mut self) -> Option<u16> {
        self.pending.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_verb_is_recognised_by_the_same_words_parse_uses() {
        assert!(is_svckill("svckill"));
        assert!(is_svckill("svckill 6"));
        assert!(is_svckill("svckill\t6"), "a tab separates words like a space");
        assert!(is_svckill("  svckill 6"));
        assert!(!is_svckill("svckills 6"));
        assert!(!is_svckill("kill 6"));
        for l in ["svckill\t6", "  svckill 6", "svckill\t \t6"] {
            assert_eq!(parse(l), Ok(6), "{l:?}: what is_svckill takes, parse reads");
        }
    }

    #[test]
    fn a_decimal_id_parses_and_everything_else_names_its_reason() {
        assert_eq!(parse("svckill 6"), Ok(6));
        assert_eq!(parse("svckill   31"), Ok(31));
        assert_eq!(parse("svckill 0"), Ok(0));
        assert_eq!(parse("svckill 65535"), Ok(65535));
        for (l, r) in [
            ("svckill", "missing_arg"),
            ("svckill 06", "bad_id"),
            ("svckill 65536", "bad_id"),
            ("svckill -1", "bad_id"),
            ("svckill 0x6", "bad_id"),
            ("svckill 6 7", "bad_arg"),
            ("kill 6", "bad_arg"),
        ] {
            assert_eq!(parse(l), Err(Refusal::Line(r)), "{l:?}");
        }
    }

    #[test]
    fn the_desk_holds_one_request_and_names_busy() {
        let mut d = Desk::new();
        assert_eq!(d.post("svckill 6"), Ok(6));
        assert_eq!(d.post("svckill 31"), Err((Some(31), Refusal::Busy)));
        assert_eq!(d.post("svckill x"), Err((None, Refusal::Line("bad_id"))));
        assert_eq!(d.take(), Some(6));
        assert_eq!(d.take(), None);
        assert_eq!(d.post("svckill 31"), Ok(31), "free again once the round took it");
    }

    #[test]
    fn every_refusal_has_its_reply_reason() {
        for (r, t) in [
            (Refusal::Busy, "busy"),
            (Refusal::NoServices, "no_services"),
            (Refusal::NoService, "no_service"),
            (Refusal::NotRunning, "not_running"),
            (Refusal::KillFailed, "kill_failed"),
            (Refusal::Line("bad_id"), "bad_id"),
        ] {
            assert_eq!(r.reason(), t);
        }
    }
}
