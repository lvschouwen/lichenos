//! The TOML subset `v3/perf/targets.toml` and `best.toml` use: `[header]` with bare or quoted dotted keys, `key =
//! value` with a basic string, a number or a boolean, `#` comments. Anything else is an error, never a guess. (The
//! `toml` crate would bring serde, whose derive is pulled even unused and is Unicode-3.0, see json.rs.)
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Str(String),
    Num(f64),
    Bool(bool),
    Table(Table),
}

pub type Table = BTreeMap<String, Value>;

impl Value {
    pub fn as_num(&self) -> Option<f64> {
        match self {
            Value::Num(n) => Some(*n),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_table(&self) -> Option<&Table> {
        match self {
            Value::Table(t) => Some(t),
            _ => None,
        }
    }
}

/// `a."b.c".d` into its segments.
fn key_path(s: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut rest = s.trim();
    loop {
        let (seg, after) = if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').ok_or_else(|| format!("unclosed quote in key {s:?}"))?;
            (r[..end].to_string(), r[end + 1..].trim_start())
        } else {
            let end = rest.find(['.', ' ', '\t']).unwrap_or(rest.len());
            let seg = &rest[..end];
            if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                return Err(format!("bad key {s:?}"));
            }
            (seg.to_string(), rest[end..].trim_start())
        };
        out.push(seg);
        if after.is_empty() {
            return Ok(out);
        }
        rest = after.strip_prefix('.').ok_or_else(|| format!("bad key {s:?}"))?.trim_start();
    }
}

/// A basic string at the start of `s`; returns it and the rest.
fn string(s: &str) -> Result<(String, &str), String> {
    let mut out = String::new();
    let mut it = s[1..].char_indices();
    while let Some((i, c)) = it.next() {
        match c {
            '"' => return Ok((out, &s[i + 2..])),
            '\\' => match it.next().map(|(_, c)| c) {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                other => return Err(format!("unsupported escape \\{other:?}")),
            },
            c => out.push(c),
        }
    }
    Err("unclosed string".into())
}

fn value(s: &str) -> Result<Value, String> {
    let s = s.trim_start();
    let (v, rest) = if s.starts_with('"') {
        let (v, rest) = string(s)?;
        (Value::Str(v), rest)
    } else {
        let end = s.find([' ', '\t', '#']).unwrap_or(s.len());
        let word = &s[..end];
        let v = match word {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            w => Value::Num(w.replace('_', "").parse::<f64>().map_err(|_| format!("unsupported value {w:?}"))?),
        };
        (v, &s[end..])
    };
    let rest = rest.trim_start();
    if !rest.is_empty() && !rest.starts_with('#') {
        return Err(format!("trailing text {rest:?}"));
    }
    Ok(v)
}

fn table_at<'a>(root: &'a mut Table, path: &[String]) -> Result<&'a mut Table, String> {
    let mut t = root;
    for seg in path {
        let e = t.entry(seg.clone()).or_insert_with(|| Value::Table(Table::new()));
        t = match e {
            Value::Table(t) => t,
            _ => return Err(format!("{seg} is a value and a table")),
        };
    }
    Ok(t)
}

pub fn parse(text: &str) -> Result<Table, String> {
    let mut root = Table::new();
    let mut current: Vec<String> = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        let at = |e: String| format!("line {}: {e}", n + 1);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(h) = line.strip_prefix('[') {
            if h.starts_with('[') {
                return Err(at("arrays of tables are not supported".into()));
            }
            let close = h.rfind(']').ok_or_else(|| at("unclosed header".into()))?;
            let tail = h[close + 1..].trim();
            if !tail.is_empty() && !tail.starts_with('#') {
                return Err(at(format!("trailing text {tail:?}")));
            }
            current = key_path(&h[..close]).map_err(at)?;
            table_at(&mut root, &current).map_err(at)?;
            continue;
        }
        let eq = line.find('=').ok_or_else(|| at("expected key = value".into()))?;
        let key = key_path(&line[..eq]).map_err(at)?;
        let v = value(&line[eq + 1..]).map_err(at)?;
        let (last, parents) = key.split_last().ok_or_else(|| at("empty key".into()))?;
        let mut path = current.clone();
        path.extend_from_slice(parents);
        let t = table_at(&mut root, &path).map_err(at)?;
        if t.insert(last.clone(), v).is_some() {
            return Err(at(format!("duplicate key {last}")));
        }
    }
    Ok(root)
}

/// A TOML basic string literal.
pub fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\t', "\\t"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_perf_subset() {
        let t = parse(
            "# c\n[\"kernel.syscall.local\"]\nkey = \"p95_us\"  # unit\nv2 = 1087\ntarget_pct = -50\nratchet = true\n\
             v2_conditions = \"`fw ui perf` # not a comment\"\n\n[best.\"a.b\"]\nvalue = 3.1\nbuild = \"x\"\n",
        )
        .unwrap();
        let m = t["kernel.syscall.local"].as_table().unwrap();
        assert_eq!(m["key"], Value::Str("p95_us".into()));
        assert_eq!(m["v2"], Value::Num(1087.0));
        assert_eq!(m["target_pct"], Value::Num(-50.0));
        assert_eq!(m["ratchet"], Value::Bool(true));
        assert_eq!(m["v2_conditions"].as_str(), Some("`fw ui perf` # not a comment"));
        let b = t["best"].as_table().unwrap()["a.b"].as_table().unwrap();
        assert_eq!(b["value"].as_num(), Some(3.1));
    }

    #[test]
    fn unsupported_syntax_is_an_error() {
        for bad in ["[[x]]\n", "a = [1, 2]\n", "a = 'lit'\n", "a = 1 b\n", "[x\n", "a = 1\na = 2\n", "x\n"] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn quoting_round_trips() {
        let s = "a\"b\\c";
        let t = parse(&format!("k = {}\n", quote(s))).unwrap();
        assert_eq!(t["k"].as_str(), Some(s));
    }

    #[test]
    fn the_real_perf_files_parse() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../perf/");
        for f in ["targets.toml", "best.toml"] {
            let text = std::fs::read_to_string(format!("{dir}{f}")).unwrap();
            parse(&text).unwrap_or_else(|e| panic!("{f}: {e}"));
        }
    }
}
