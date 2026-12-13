//! Minimal dependency-free JSON encoder and parser for `--json` CLI output
//! and `rules.json` / `.hogrules.json` persistence.

use std::fmt::Write as _;

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    Bool(bool),
    Num(f64),
    Int(i64),
    UInt(u64),
    Str(String),
    Arr(Vec<Val>),
    Obj(Vec<(String, Val)>),
}

impl Val {
    pub fn obj(fields: Vec<(&str, Val)>) -> Val {
        Val::Obj(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }
    pub fn as_str(&self) -> Option<&str> {
        match self { Val::Str(s) => Some(s), _ => None }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Val::UInt(n) => Some(*n),
            Val::Int(n) if *n >= 0 => Some(*n as u64),
            Val::Num(n) if *n >= 0.0 => Some(*n as u64),
            _ => None,
        }
    }
    pub fn as_arr(&self) -> Option<&[Val]> {
        match self { Val::Arr(v) => Some(v), _ => None }
    }
    pub fn get(&self, key: &str) -> Option<&Val> {
        match self {
            Val::Obj(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    #[allow(dead_code)]
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.write_to(&mut out, None);
        out
    }
    pub fn to_json_pretty(&self) -> String {
        let mut out = String::new();
        self.write_to(&mut out, Some(0));
        out.push('\n');
        out
    }

    fn write_to(&self, out: &mut String, indent: Option<usize>) {
        match self {
            Val::Null => out.push_str("null"),
            Val::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Val::Int(n) => { let _ = write!(out, "{n}"); }
            Val::UInt(n) => { let _ = write!(out, "{n}"); }
            Val::Num(n) => {
                if n.is_finite() { let _ = write!(out, "{n}"); } else { out.push_str("null"); }
            }
            Val::Str(s) => write_str(out, s),
            Val::Arr(items) => {
                if items.is_empty() { out.push_str("[]"); return; }
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 { out.push(','); }
                    if let Some(d) = indent {
                        out.push('\n');
                        for _ in 0..d + 2 { out.push(' '); }
                        item.write_to(out, Some(d + 2));
                    } else {
                        item.write_to(out, None);
                    }
                }
                if let Some(d) = indent {
                    out.push('\n');
                    for _ in 0..d { out.push(' '); }
                }
                out.push(']');
            }
            Val::Obj(fields) => {
                if fields.is_empty() { out.push_str("{}"); return; }
                out.push('{');
                for (i, (k, v)) in fields.iter().enumerate() {
                    if i > 0 { out.push(','); }
                    if let Some(d) = indent {
                        out.push('\n');
                        for _ in 0..d + 2 { out.push(' '); }
                        write_str(out, k);
                        out.push_str(": ");
                        v.write_to(out, Some(d + 2));
                    } else {
                        write_str(out, k);
                        out.push(':');
                        v.write_to(out, None);
                    }
                }
                if let Some(d) = indent {
                    out.push('\n');
                    for _ in 0..d { out.push(' '); }
                }
                out.push('}');
            }
        }
    }
}

fn write_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => { let _ = write!(out, "\\u{:04x}", c as u32); }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.b.get(self.i).copied()
    }
    fn eat(&mut self, ch: u8) -> Result<(), String> {
        self.skip_ws();
        if self.b.get(self.i) == Some(&ch) {
            self.i += 1;
            Ok(())
        } else {
            Err(format!("expected '{}' at byte {}", ch as char, self.i))
        }
    }
    fn parse_val(&mut self) -> Result<Val, String> {
        match self.peek().ok_or("unexpected end of JSON")? {
            b'{' => self.parse_obj(),
            b'[' => self.parse_arr(),
            b'"' => self.parse_str().map(Val::Str),
            b't' => self.parse_lit(b"true", Val::Bool(true)),
            b'f' => self.parse_lit(b"false", Val::Bool(false)),
            b'n' => self.parse_lit(b"null", Val::Null),
            b'-' | b'0'..=b'9' => self.parse_num(),
            c => Err(format!("unexpected '{}' at byte {}", c as char, self.i)),
        }
    }
    fn parse_lit(&mut self, lit: &[u8], val: Val) -> Result<Val, String> {
        if self.b[self.i..].starts_with(lit) {
            self.i += lit.len();
            Ok(val)
        } else {
            Err(format!("invalid literal at byte {}", self.i))
        }
    }
    fn parse_str(&mut self) -> Result<String, String> {
        self.eat(b'"')?;
        let mut out = String::new();
        while self.i < self.b.len() {
            let c = self.b[self.i];
            if c == b'"' {
                self.i += 1;
                return Ok(out);
            }
            if c == b'\\' {
                self.i += 1;
                if self.i >= self.b.len() { return Err("unterminated escape".into()); }
                let esc = self.b[self.i];
                self.i += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if self.i + 4 > self.b.len() { return Err("short \\u escape".into()); }
                        let hex = std::str::from_utf8(&self.b[self.i..self.i + 4]).map_err(|e| e.to_string())?;
                        let code = u32::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
                        self.i += 4;
                        if let Some(ch) = char::from_u32(code) { out.push(ch); }
                    }
                    _ => return Err(format!("bad escape '\\{}'", esc as char)),
                }
            } else {
                let start = self.i;
                while self.i < self.b.len() && self.b[self.i] != b'"' && self.b[self.i] != b'\\' {
                    self.i += 1;
                }
                let s = std::str::from_utf8(&self.b[start..self.i]).map_err(|e| e.to_string())?;
                out.push_str(s);
            }
        }
        Err("unterminated string".into())
    }
    fn parse_num(&mut self) -> Result<Val, String> {
        let start = self.i;
        if self.b[self.i] == b'-' { self.i += 1; }
        let mut is_float = false;
        while self.i < self.b.len() {
            match self.b[self.i] {
                b'0'..=b'9' => self.i += 1,
                b'.' | b'e' | b'E' | b'+' | b'-' => { is_float = true; self.i += 1; }
                _ => break,
            }
        }
        let s = std::str::from_utf8(&self.b[start..self.i]).map_err(|e| e.to_string())?;
        if !is_float {
            if let Ok(u) = s.parse::<u64>() { return Ok(Val::UInt(u)); }
            if let Ok(n) = s.parse::<i64>() { return Ok(Val::Int(n)); }
        }
        s.parse::<f64>().map(Val::Num).map_err(|e| e.to_string())
    }
    fn parse_arr(&mut self) -> Result<Val, String> {
        self.eat(b'[')?;
        let mut items = Vec::new();
        if self.peek() == Some(b']') { self.i += 1; return Ok(Val::Arr(items)); }
        loop {
            items.push(self.parse_val()?);
            match self.peek() {
                Some(b',') => { self.i += 1; }
                Some(b']') => { self.i += 1; return Ok(Val::Arr(items)); }
                _ => return Err(format!("expected ',' or ']' at byte {}", self.i)),
            }
        }
    }
    fn parse_obj(&mut self) -> Result<Val, String> {
        self.eat(b'{')?;
        let mut fields = Vec::new();
        if self.peek() == Some(b'}') { self.i += 1; return Ok(Val::Obj(fields)); }
        loop {
            let key = self.parse_str()?;
            self.eat(b':')?;
            let val = self.parse_val()?;
            fields.push((key, val));
            match self.peek() {
                Some(b',') => { self.i += 1; }
                Some(b'}') => { self.i += 1; return Ok(Val::Obj(fields)); }
                _ => return Err(format!("expected ',' or '}}' at byte {}", self.i)),
            }
        }
    }
}

pub fn parse(input: &str) -> Result<Val, String> {
    let mut p = Parser { b: input.as_bytes(), i: 0 };
    let v = p.parse_val()?;
    p.skip_ws();
    if p.i != p.b.len() {
        return Err(format!("trailing bytes at {}", p.i));
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let v = Val::obj(vec![
            ("id", Val::Str("rule-1".into())),
            ("size", Val::UInt(12345)),
            ("neg", Val::Int(-42)),
            ("ok", Val::Bool(true)),
            ("note", Val::Str("line1\n\"quoted\"\\path".into())),
            ("list", Val::Arr(vec![Val::UInt(1), Val::Null])),
        ]);
        let s = v.to_json_pretty();
        let parsed = parse(&s).unwrap();
        assert_eq!(parsed, v);
    }
}
