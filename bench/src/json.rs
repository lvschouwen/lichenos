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
