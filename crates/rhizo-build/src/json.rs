//! Just enough JSON for structured attributes: parse a derivation's
//! `__json`, and write it back the way Nix (nlohmann::json's `dump()`) does:
//! compact, object keys sorted, non-ASCII left as UTF-8.
//!
//! Numbers keep their source text. Nix re-prints them, which matters only
//! for non-integers, and those are skipped when writing `.attrs.sh` anyway.

use std::collections::BTreeMap;
use std::fmt::Write;

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(BTreeMap<String, Json>),
}

pub fn parse(s: &str) -> Result<Json, String> {
    let mut p = Parser { s: s.as_bytes(), pos: 0 };
    let v = p.value()?;
    p.ws();
    if p.pos != p.s.len() {
        return Err(p.err("end of input"));
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn err(&self, expected: &str) -> String {
        format!("invalid JSON at byte {}: expected {expected}", self.pos)
    }

    fn ws(&mut self) {
        while matches!(self.s.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        let hit = self.s.get(self.pos) == Some(&c);
        if hit {
            self.pos += 1;
        }
        hit
    }

    fn lit(&mut self, word: &str, v: Json) -> Result<Json, String> {
        if self.s[self.pos..].starts_with(word.as_bytes()) {
            self.pos += word.len();
            Ok(v)
        } else {
            Err(self.err(word))
        }
    }

    fn value(&mut self) -> Result<Json, String> {
        self.ws();
        match self.s.get(self.pos) {
            Some(b'n') => self.lit("null", Json::Null),
            Some(b't') => self.lit("true", Json::Bool(true)),
            Some(b'f') => self.lit("false", Json::Bool(false)),
            Some(b'"') => Ok(Json::String(self.string()?)),
            Some(b'[') => {
                self.pos += 1;
                let mut v = Vec::new();
                if self.eat(b']') {
                    return Ok(Json::Array(v));
                }
                loop {
                    v.push(self.value()?);
                    if self.eat(b']') {
                        return Ok(Json::Array(v));
                    }
                    if !self.eat(b',') {
                        return Err(self.err("',' or ']'"));
                    }
                }
            }
            Some(b'{') => {
                self.pos += 1;
                let mut m = BTreeMap::new();
                if self.eat(b'}') {
                    return Ok(Json::Object(m));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    if !self.eat(b':') {
                        return Err(self.err("':'"));
                    }
                    m.insert(k, self.value()?);
                    if self.eat(b'}') {
                        return Ok(Json::Object(m));
                    }
                    if !self.eat(b',') {
                        return Err(self.err("',' or '}'"));
                    }
                }
            }
            Some(b'-' | b'0'..=b'9') => {
                let start = self.pos;
                while matches!(self.s.get(self.pos), Some(b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')) {
                    self.pos += 1;
                }
                let text = std::str::from_utf8(&self.s[start..self.pos]).expect("ASCII");
                text.parse::<f64>().map_err(|_| self.err("a number"))?;
                Ok(Json::Number(text.to_owned()))
            }
            _ => Err(self.err("a value")),
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let h = self.s.get(self.pos..self.pos + 4).ok_or_else(|| self.err("4 hex digits"))?;
        let v = u32::from_str_radix(std::str::from_utf8(h).map_err(|_| self.err("hex"))?, 16)
            .map_err(|_| self.err("hex"))?;
        self.pos += 4;
        Ok(v)
    }

    fn string(&mut self) -> Result<String, String> {
        if self.s.get(self.pos) != Some(&b'"') {
            return Err(self.err("'\"'"));
        }
        self.pos += 1;
        let mut out = Vec::new();
        loop {
            let c = *self.s.get(self.pos).ok_or_else(|| self.err("closing '\"'"))?;
            self.pos += 1;
            match c {
                b'"' => break,
                b'\\' => {
                    let e = *self.s.get(self.pos).ok_or_else(|| self.err("escape"))?;
                    self.pos += 1;
                    let ch = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = self.hex4()?;
                            let code =
                                if (0xd800..0xdc00).contains(&hi) && self.s[self.pos..].starts_with(b"\\u") {
                                    self.pos += 2;
                                    let lo = self.hex4()?;
                                    0x10000 + ((hi - 0xd800) << 10) + (lo.wrapping_sub(0xdc00) & 0x3ff)
                                } else {
                                    hi
                                };
                            char::from_u32(code).ok_or_else(|| self.err("a valid code point"))?
                        }
                        _ => return Err(self.err("a valid escape")),
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                c => out.push(c),
            }
        }
        String::from_utf8(out).map_err(|_| self.err("UTF-8"))
    }
}

fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

impl Json {
    /// Compact JSON with sorted keys, as `nlohmann::json::dump()` writes it.
    pub fn dump(&self) -> String {
        let mut out = String::new();
        self.dump_into(&mut out);
        out
    }

    fn dump_into(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Number(n) => out.push_str(n),
            Json::String(s) => write_string(out, s),
            Json::Array(v) => {
                out.push('[');
                for (i, x) in v.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    x.dump_into(out);
                }
                out.push(']');
            }
            Json::Object(m) => {
                out.push('{');
                for (i, (k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_string(out, k);
                    out.push(':');
                    v.dump_into(out);
                }
                out.push('}');
            }
        }
    }
}

fn shell_escape(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A value Nix's `.attrs.sh` writer can express as a single shell word.
fn simple(v: &Json) -> Option<String> {
    match v {
        Json::String(s) => Some(shell_escape(s)),
        Json::Number(n) => {
            let f: f64 = n.parse().ok()?;
            (f.fract() == 0.0).then(|| format!("{}", f as i64))
        }
        Json::Null => Some("''".into()),
        Json::Bool(b) => Some(if *b { "1".into() } else { String::new() }),
        _ => None,
    }
}

fn is_shell_name(k: &str) -> bool {
    let mut cs = k.chars();
    cs.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && cs.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The `.attrs.sh` file Nix writes for structured attributes: one `declare`
/// per top-level attribute that is simple, a list of simple values, or an
/// object of simple values. Anything else is left to `.attrs.json`.
pub fn attrs_sh(attrs: &BTreeMap<String, Json>) -> String {
    let mut sh = String::new();
    for (k, v) in attrs {
        if !is_shell_name(k) {
            continue;
        }
        if let Some(s) = simple(v) {
            let _ = writeln!(sh, "declare {k}={s}");
        } else if let Json::Array(xs) = v {
            if let Some(words) = xs.iter().map(simple).collect::<Option<Vec<_>>>() {
                let body: String = words.iter().map(|w| format!("{w} ")).collect();
                let _ = writeln!(sh, "declare -a {k}=({body})");
            }
        } else if let Json::Object(m) = v {
            if let Some(pairs) = m.iter().map(|(k2, v2)| Some((k2, simple(v2)?))).collect::<Option<Vec<_>>>()
            {
                let body: String =
                    pairs.iter().map(|(k2, w)| format!("[{}]={w} ", shell_escape(k2))).collect();
                let _ = writeln!(sh, "declare -A {k}=({body})");
            }
        }
    }
    sh
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_compactly_with_sorted_keys() {
        let v = parse(r#" { "b": [1, -2.5e3, true, null], "a": "x\"\\\né😀/" } "#).unwrap();
        assert_eq!(v.dump(), "{\"a\":\"x\\\"\\\\\\né😀/\",\"b\":[1,-2.5e3,true,null]}");
        assert!(parse("{\"a\":1,}").is_err());
        assert!(parse("[1] x").is_err());
    }

    #[test]
    fn attrs_sh_matches_nix_rules() {
        let Json::Object(m) = parse(
            r#"{"name":"it's","n":3,"f":1.5,"t":true,"no":false,"z":null,
                "list":["a",2],"nested":[["x"]],"obj":{"k":"v","k'2":7},"deep":{"x":{}},
                "bad-name":"x","outputs":{"out":"/nix/store/x"}}"#,
        )
        .unwrap() else {
            panic!()
        };
        // Skipped: bad-name (not a shell name), deep and nested (not
        // simple inside), f (not an integer).
        let want = "\
declare -a list=('a' 2 )
declare n=3
declare name='it'\\''s'
declare no=
declare -A obj=(['k']='v' ['k'\\''2']=7 )
declare -A outputs=(['out']='/nix/store/x' )
declare t=1
declare z=''
";
        assert_eq!(attrs_sh(&m), want);
    }
}
