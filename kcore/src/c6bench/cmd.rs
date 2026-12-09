//! The `c6 ...` command parser. Words split on single spaces, case-sensitive, no arguments but the write's source.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum C6Cmd {
    /// The chip and its security, and the first proof of the ROM read path (read only).
    Info,
    /// Write the bundle in the P4's `c6img` partition to the C6, part by part.
    WriteC6img,
    Status,
    /// The #722 S7a SDIO bring-up against the C6's own firmware.
    Sdio,
    /// Copy the C6's UART to the console as `c6log` lines for this many seconds (1..=LOG_MAX_S) without touching the
    /// C6: its boot after a write is longer than the 3 s window a ROM job copies (#735 bench: a crash loop of
    /// watchdog resets takes about 20 s to show).
    Log(u16),
    /// Hold the C6 in its ROM download mode and leave it there (#818 bench: the state a prod boot must recover from).
    Rom,
    /// Reset the P4 (ROM software system reset; reason 3, not power-on) without touching the C6 (#818 bench).
    Reset,
}

/// The longest `c6 log` window.
pub const LOG_MAX_S: u16 = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    UnknownCommand,
    MissingArg,
    ExtraArgs,
    BadSource,
    /// A number out of range or not a number.
    BadArg,
}
impl ParseError {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::UnknownCommand => "unknown_command",
            Self::MissingArg => "missing_arg",
            Self::ExtraArgs => "extra_args",
            Self::BadSource => "bad_source",
            Self::BadArg => "bad_arg",
        }
    }
}

/// Is `line` a c6 command (and so this parser's, not the #660 console's)?
pub fn is_c6(line: &str) -> bool {
    line == "c6" || line.starts_with("c6 ")
}

/// Parse a c6 line (`is_c6`).
pub fn parse(line: &str) -> Result<C6Cmd, ParseError> {
    let mut w = line.split(' ');
    if w.next() != Some("c6") {
        return Err(ParseError::UnknownCommand);
    }
    let cmd = match w.next().ok_or(ParseError::MissingArg)? {
        "info" => C6Cmd::Info,
        "status" => C6Cmd::Status,
        "sdio" => C6Cmd::Sdio,
        "rom" => C6Cmd::Rom,
        "reset" => C6Cmd::Reset,
        "log" => {
            let s: u16 = w.next().ok_or(ParseError::MissingArg)?.parse().map_err(|_| ParseError::BadArg)?;
            if s == 0 || s > LOG_MAX_S {
                return Err(ParseError::BadArg);
            }
            C6Cmd::Log(s)
        }
        "write" => match w.next() {
            Some("c6img") => C6Cmd::WriteC6img,
            Some(_) => return Err(ParseError::BadSource),
            None => return Err(ParseError::MissingArg),
        },
        _ => return Err(ParseError::UnknownCommand),
    };
    if w.next().is_some() {
        return Err(ParseError::ExtraArgs);
    }
    Ok(cmd)
}
