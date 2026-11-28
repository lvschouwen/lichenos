//! The diag console line protocol for app lifecycle loops (#661 designs it, #660 builds the kernel side; until then
//! [`NotBuilt`] is the only [`DiagConsole`] and a lifecycle loop stops with a bench error).
//!
//! One request line, then reply lines until the one that closes it:
//!
//! ```text
//! > DIAG <seq> <verb> key=value ...
//! < DIAG <seq> <status> key=value ...     status: ok | err | busy
//! ```
//!
//! - `seq` is 1..=65535 and matches a reply to its request (other console output in between is ignored);
//! - verbs are a closed set ([`Verb`]): `ping`, `app.list`, `app.start name=<id>`, `app.stop name=<id>`,
//!   `app.status name=<id>`, `mem`; nothing on air, nothing that writes flash;
//! - keys are `[a-z0-9_.]{1,32}`; values are `[A-Za-z0-9._:/-]{0,64}` and anything else is percent-encoded
//!   (`%20`), so a line never carries a control character, a space inside a value or a second protocol line;
//! - a reply line is at most 256 bytes; `err` replies carry `why=<code>`.
use crate::error::{bench, Result};

pub const MAX_LINE: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Ping,
    AppList,
    AppStart,
    AppStop,
    AppStatus,
    Mem,
}

impl Verb {
    pub fn as_str(self) -> &'static str {
        match self {
            Verb::Ping => "ping",
            Verb::AppList => "app.list",
            Verb::AppStart => "app.start",
            Verb::AppStop => "app.stop",
            Verb::AppStatus => "app.status",
            Verb::Mem => "mem",
        }
    }
    fn needs_name(self) -> bool {
        matches!(self, Verb::AppStart | Verb::AppStop | Verb::AppStatus)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub seq: u16,
    pub verb: Verb,
    pub args: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub seq: u16,
    pub status: String,
    pub fields: Vec<(String, String)>,
}

impl Reply {
    pub fn get(&self, k: &str) -> Option<&str> {
        self.fields.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str())
    }
    pub fn ok(&self) -> bool {
        self.status == "ok"
    }
}

fn key_ok(k: &str) -> bool {
    (1..=32).contains(&k.len())
        && k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.')
}

fn plain(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"._:/-".contains(&b)
}

pub fn encode_value(v: &str) -> String {
    v.bytes().map(|b| if plain(b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

pub fn decode_value(v: &str) -> Option<String> {
    let b = v.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else if plain(b[i]) {
            out.push(b[i]);
            i += 1;
        } else {
            return None;
        }
    }
    String::from_utf8(out).ok()
}

impl Request {
    pub fn new(seq: u16, verb: Verb, name: Option<&str>) -> std::result::Result<Request, String> {
        if seq == 0 {
            return Err("seq starts at 1".into());
        }
        let args = match (verb.needs_name(), name) {
            (true, Some(n))
                if !n.is_empty()
                    && n.len() <= 32
                    && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-') =>
            {
                vec![("name".to_string(), n.to_string())]
            }
            (true, _) => return Err(format!("{} needs name=<app id> ([a-z0-9_-], 1..32)", verb.as_str())),
            (false, None) => Vec::new(),
            (false, Some(_)) => return Err(format!("{} takes no name", verb.as_str())),
        };
        Ok(Request { seq, verb, args })
    }

    pub fn line(&self) -> String {
        let mut s = format!("DIAG {} {}", self.seq, self.verb.as_str());
        for (k, v) in &self.args {
            s.push_str(&format!(" {k}={}", encode_value(v)));
        }
        s
    }
}

/// The reply line for `seq`, or None for any other console line (also a malformed one).
pub fn parse_reply(line: &str, seq: u16) -> Option<Reply> {
    if line.len() > MAX_LINE {
        return None;
    }
    let mut w = line.trim_end_matches(['\r', '\n']).split(' ');
    (w.next()? == "DIAG").then_some(())?;
    let s: u16 = w.next()?.parse().ok()?;
    let status = w.next().filter(|s| matches!(*s, "ok" | "err" | "busy"))?;
    let fields = w
        .map(|kv| {
            let (k, v) = kv.split_once('=')?;
            key_ok(k).then_some(())?;
            Some((k.to_string(), decode_value(v)?))
        })
        .collect::<Option<Vec<_>>>()?;
    (s == seq).then(|| Reply { seq, status: status.into(), fields })
}

/// The transport for diag requests: the console through the serial logger's socket once #660 exists.
pub trait DiagConsole {
    fn request(&mut self, req: &Request) -> Result<Reply>;
}

/// The stub until #660: every request is a bench error, so no lifecycle loop can pass by accident.
pub struct NotBuilt;
impl DiagConsole for NotBuilt {
    fn request(&mut self, req: &Request) -> Result<Reply> {
        bench(format!("the diag console is #660, not built yet ({})", req.line()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleOutcome {
    pub cycle: u32,
    pub problems: Vec<String>,
}

/// One app lifecycle cycle: start, status must say running, stop, status must say stopped.
pub fn lifecycle_cycle(c: &mut dyn DiagConsole, app: &str, cycle: u32, seq: &mut u16) -> Result<CycleOutcome> {
    let mut problems = Vec::new();
    let steps = [
        (Verb::AppStart, None),
        (Verb::AppStatus, Some("running")),
        (Verb::AppStop, None),
        (Verb::AppStatus, Some("stopped")),
    ];
    for (verb, want) in steps {
        *seq = seq.checked_add(1).unwrap_or(1);
        let req = Request::new(*seq, verb, Some(app)).map_err(crate::error::BenchError::Usage)?;
        let r = c.request(&req)?;
        if !r.ok() {
            problems.push(format!("{} {}: {} {}", verb.as_str(), app, r.status, r.get("why").unwrap_or("")));
            break;
        }
        if let Some(w) = want {
            if r.get("state") != Some(w) {
                problems.push(format!("{} {app}: state {} (want {w})", verb.as_str(), r.get("state").unwrap_or("?")));
            }
        }
    }
    Ok(CycleOutcome { cycle, problems })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_render_with_a_closed_verb_set() {
        assert_eq!(
            Request::new(7, Verb::AppStart, Some("heartbeat")).unwrap().line(),
            "DIAG 7 app.start name=heartbeat"
        );
        assert_eq!(Request::new(1, Verb::Ping, None).unwrap().line(), "DIAG 1 ping");
        assert!(Request::new(1, Verb::AppStart, None).is_err());
        assert!(Request::new(1, Verb::AppStart, Some("a b")).is_err());
        assert!(Request::new(1, Verb::Ping, Some("x")).is_err());
        assert!(Request::new(0, Verb::Ping, None).is_err());
    }

    #[test]
    fn replies_parse_and_match_their_seq() {
        let r = parse_reply("DIAG 7 ok name=heartbeat state=running pid=3\r\n", 7).unwrap();
        assert!(r.ok());
        assert_eq!(r.get("state"), Some("running"));
        assert_eq!(parse_reply("DIAG 8 ok", 7), None, "another request's reply");
        assert_eq!(parse_reply("CHECK x PASS", 7), None);
        assert_eq!(parse_reply("DIAG 7 maybe", 7), None);
        assert_eq!(parse_reply("DIAG 7 ok BAD=1", 7), None);
        assert_eq!(parse_reply(&format!("DIAG 7 ok k={}", "a".repeat(300)), 7), None);
        assert_eq!(parse_reply("DIAG 7 err why=no%20such%20app", 7).unwrap().get("why"), Some("no such app"));
    }

    #[test]
    fn values_round_trip_and_never_carry_spaces_or_controls() {
        for v in ["plain", "a b", "x\ny", "100%", "ünï"] {
            let e = encode_value(v);
            assert!(e.bytes().all(|b| plain(b) || b == b'%'), "{e}");
            assert_eq!(decode_value(&e).as_deref(), Some(v));
        }
        assert_eq!(decode_value("a b"), None);
        assert_eq!(decode_value("%G1"), None);
    }

    struct Fake(Vec<&'static str>);
    impl DiagConsole for Fake {
        fn request(&mut self, req: &Request) -> Result<Reply> {
            let r = self.0.remove(0);
            parse_reply(&format!("DIAG {} {r}", req.seq), req.seq).ok_or(crate::error::BenchError::Bench("bad".into()))
        }
    }

    #[test]
    fn a_lifecycle_cycle_checks_each_state() {
        let mut seq = 0;
        let mut ok = Fake(vec!["ok", "ok state=running", "ok", "ok state=stopped"]);
        assert!(lifecycle_cycle(&mut ok, "heartbeat", 1, &mut seq).unwrap().problems.is_empty());
        assert_eq!(seq, 4);
        let mut stuck = Fake(vec!["ok", "ok state=running", "ok", "ok state=running"]);
        assert_eq!(lifecycle_cycle(&mut stuck, "heartbeat", 2, &mut seq).unwrap().problems.len(), 1);
        let mut err = Fake(vec!["err why=no_such_app"]);
        assert!(lifecycle_cycle(&mut err, "nope", 3, &mut seq).unwrap().problems[0].contains("no_such_app"));
        assert!(lifecycle_cycle(&mut NotBuilt, "heartbeat", 1, &mut seq).is_err(), "the stub never passes");
    }
}
