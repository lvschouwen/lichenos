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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    UnknownCommand,
    MissingArg,
    ExtraArgs,
    BadSource,
}
impl ParseError {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::UnknownCommand => "unknown_command",
            Self::MissingArg => "missing_arg",
            Self::ExtraArgs => "extra_args",
            Self::BadSource => "bad_source",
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
