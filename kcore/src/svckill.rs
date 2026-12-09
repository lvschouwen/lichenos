//! The service-kill dev command's grammar (#797, the `svc-kill` image only; prod's console has no such verb): the line
//! `svckill <service id>` ends the process behind that service id, so the bench can run the restart and EPIPE rows
//! (ADR-001 section 6). The id is decimal; a process that is not a service is not reachable (the apps keep `kill`).
//!
//! Nothing in prod calls this module, so the linker drops it; check.sh proves it (a prod image has no `svckill`
//! symbol and no reply text).

/// Whether `line` is a service-kill dev command (well formed or not): the dev console answers it, nothing else does.
pub fn is_svckill(line: &str) -> bool {
    line == "svckill" || line.starts_with("svckill ")
}

/// The service id, or the reason a dev console reply names (`err reason=...`).
pub fn parse(line: &str) -> Result<u16, &'static str> {
    let mut t = line.split_ascii_whitespace();
    if t.next() != Some("svckill") {
        return Err("unknown");
    }
    let id = t.next().ok_or("missing_arg")?;
    if t.next().is_some() {
        return Err("bad_arg");
    }
    if id.len() > 1 && id.starts_with('0') {
        return Err("bad_id");
    }
    id.parse::<u16>().map_err(|_| "bad_id")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_verb_is_recognised_whole_words_only() {
        assert!(is_svckill("svckill"));
        assert!(is_svckill("svckill 6"));
        assert!(!is_svckill("svckills 6"));
        assert!(!is_svckill("kill 6"));
        assert!(!is_svckill("setting get x"));
    }

    #[test]
    fn a_decimal_id_parses_and_everything_else_names_its_reason() {
        assert_eq!(parse("svckill 6"), Ok(6));
        assert_eq!(parse("svckill   31"), Ok(31));
        assert_eq!(parse("svckill 0"), Ok(0));
        assert_eq!(parse("svckill 65535"), Ok(65535));
        assert_eq!(parse("svckill"), Err("missing_arg"));
        assert_eq!(parse("svckill 06"), Err("bad_id"));
        assert_eq!(parse("svckill 65536"), Err("bad_id"));
        assert_eq!(parse("svckill -1"), Err("bad_id"));
        assert_eq!(parse("svckill 0x6"), Err("bad_id"));
        assert_eq!(parse("svckill 6 7"), Err("bad_arg"));
        assert_eq!(parse("kill 6"), Err("unknown"));
    }
}
