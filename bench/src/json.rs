//! A small JSON writer (reports, perf results). serde_json is not used: its `serde_core` lists `serde_derive`, whose
//! `unicode-ident` is Unicode-3.0, which the v3 licence gate refuses.
use std::fmt::Write;

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    /// Keys in the given order.
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn str(s: impl Into<String>) -> Json {
        Json::Str(s.into())
    }
    pub fn obj(pairs: Vec<(&str, Json)>) -> Json {
        Json::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }
    /// The value under `k` of an object.
    pub fn get(&self, k: &str) -> Option<&Json> {
        match self {
            Json::Obj(pairs) => pairs.iter().find(|(key, _)| key == k).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Num(n) => Some(*n),
            _ => None,
        }
    }
    pub fn items(&self) -> &[Json] {
        match self {
            Json::Arr(v) => v,
            _ => &[],
        }
    }
    /// Read one value back (what this writer makes: a `soak` run's samples), None when `text` is not one.
    pub fn parse(text: &str) -> Option<Json> {
        let mut p = Parser(text.trim());
        let v = p.value(0)?;
        p.0.is_empty().then_some(v)
    }
    /// Pretty-printed with two-space indents and a final newline.
    pub fn render(&self) -> String {
        let mut s = String::new();
        self.write(&mut s, 0);
        s.push('\n');
        s
    }
    /// One line, no indentation, no final newline (a record a wrapper reads as the last line of stdout).
    pub fn render_line(&self) -> String {
        self.render().lines().map(str::trim_start).collect::<Vec<_>>().join(" ")
    }
    fn write(&self, s: &mut String, depth: usize) {
        let pad = |s: &mut String, d: usize| s.extend(std::iter::repeat_n("  ", d));
        match self {
            Json::Null => s.push_str("null"),
            Json::Bool(b) => s.push_str(if *b { "true" } else { "false" }),
            Json::Num(n) => num(s, *n),
            Json::Str(v) => quote(s, v),
            Json::Arr(items) if items.is_empty() => s.push_str("[]"),
            Json::Obj(items) if items.is_empty() => s.push_str("{}"),
            Json::Arr(items) => {
                s.push_str("[\n");
                for (i, v) in items.iter().enumerate() {
                    pad(s, depth + 1);
                    v.write(s, depth + 1);
                    s.push_str(if i + 1 < items.len() { ",\n" } else { "\n" });
                }
                pad(s, depth);
                s.push(']');
            }
            Json::Obj(items) => {
                s.push_str("{\n");
                for (i, (k, v)) in items.iter().enumerate() {
                    pad(s, depth + 1);
                    quote(s, k);
                    s.push_str(": ");
                    v.write(s, depth + 1);
                    s.push_str(if i + 1 < items.len() { ",\n" } else { "\n" });
                }
                pad(s, depth);
                s.push('}');
            }
        }
    }
}

/// The rest of the text being read.
struct Parser<'a>(&'a str);

impl Parser<'_> {
    fn eat(&mut self, token: &str) -> bool {
        let Some(rest) = self.0.strip_prefix(token) else { return false };
        self.0 = rest.trim_start();
        true
    }

    fn value(&mut self, depth: usize) -> Option<Json> {
        if depth > 16 {
            return None;
        }
        if self.0.starts_with('"') {
            return self.string().map(Json::Str);
        }
        if self.eat("[") {
            let mut items = Vec::new();
            while !self.eat("]") {
                if !items.is_empty() && !self.eat(",") {
                    return None;
                }
                items.push(self.value(depth + 1)?);
            }
            return Some(Json::Arr(items));
        }
        if self.eat("{") {
            let mut pairs = Vec::new();
            while !self.eat("}") {
                if !pairs.is_empty() && !self.eat(",") {
                    return None;
                }
                let k = self.string()?;
                if !self.eat(":") {
                    return None;
                }
                pairs.push((k, self.value(depth + 1)?));
            }
            return Some(Json::Obj(pairs));
        }
        for (word, v) in [("null", Json::Null), ("true", Json::Bool(true)), ("false", Json::Bool(false))] {
            if self.eat(word) {
                return Some(v);
            }
        }
        let end = self.0.find(|c: char| !"+-.eE0123456789".contains(c)).unwrap_or(self.0.len());
        let n = self.0[..end].parse().ok()?;
        self.0 = self.0[end..].trim_start();
        Some(Json::Num(n))
    }

    fn string(&mut self) -> Option<String> {
        let mut out = String::new();
        let mut it = self.0.strip_prefix('"')?.chars();
        loop {
            match it.next()? {
                '"' => break,
                '\\' => match it.next()? {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let hex: String = it.by_ref().take(4).collect();
                        out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                    }
                    c => out.push(c),
                },
                c => out.push(c),
            }
        }
        self.0 = it.as_str().trim_start();
        Some(out)
    }
}

fn num(s: &mut String, n: f64) {
    if !n.is_finite() {
        s.push_str("null"); // JSON has no NaN or infinity
    } else if n.fract() == 0.0 && n.abs() < 1e15 {
        let _ = write!(s, "{}", n as i64);
    } else {
        let _ = write!(s, "{n}");
    }
}

fn quote(s: &mut String, v: &str) {
    s.push('"');
    for c in v.chars() {
        match c {
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            '\n' => s.push_str("\\n"),
            '\r' => s.push_str("\\r"),
            '\t' => s.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                let _ = write!(s, "\\u{:04x}", c as u32);
            }
            c => s.push(c),
        }
    }
    s.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_reads_back_and_a_torn_line_does_not() {
        let j = Json::obj(vec![
            ("a", Json::Num(-2.5)),
            ("c", Json::str("q\"\\\n\u{1}é")),
            ("d", Json::Arr(vec![Json::Bool(false), Json::Null, Json::Obj(vec![])])),
        ]);
        let line = j.render_line();
        assert_eq!(Json::parse(&line), Some(j));
        for n in 1..line.len() - 1 {
            assert_eq!(line.get(..n).and_then(Json::parse), None, "{n}");
        }
    }

    #[test]
    fn renders_nested_values_and_escapes() {
        let j = Json::obj(vec![
            ("a", Json::Num(1.0)),
            ("b", Json::Num(2.5)),
            ("c", Json::str("q\"\n\u{1}")),
            ("d", Json::Arr(vec![Json::Bool(true), Json::Null])),
            ("e", Json::Obj(vec![])),
            ("f", Json::Num(f64::NAN)),
        ]);
        let want =
            "{\n  \"a\": 1,\n  \"b\": 2.5,\n  \"c\": \"q\\\"\\n\\u0001\",\n  \"d\": [\n    true,\n    null\n  ],\n  \
                    \"e\": {},\n  \"f\": null\n}\n";
        assert_eq!(j.render(), want);
    }
}
