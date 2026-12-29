//! The JavaScript rules that the wire formats of the Node build depend on.

use std::io;

use serde_json::ser::Formatter;
use serde_json::{Serializer, Value};

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// The string, or "" for any other value.
pub fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

/// The string when it holds something.
pub fn non_empty(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

/// The first value that is not null, as `a ?? b`.
pub fn first<'a>(node: &'a Value, keys: &[&str]) -> &'a Value {
    keys.iter().map(|k| &node[*k]).find(|v| !v.is_null()).unwrap_or(&Value::Null)
}

/// The first value that is truthy, as `a || b`.
pub fn first_truthy<'a>(node: &'a Value, keys: &[&str]) -> &'a Value {
    keys.iter().map(|k| &node[*k]).find(|v| truthy(v)).unwrap_or(&Value::Null)
}

/// `Number(v)`, with 0 in place of NaN.
pub fn number(v: &Value) -> f64 {
    let n = match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::String(s) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    };
    if n.is_finite() { n } else { 0.0 }
}

/// A whole number prints without a fraction, as in JSON.stringify.
pub fn num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9e15 { Value::from(n as i64) } else { Value::from(n) }
}

/// `String(v)`.
pub fn to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(|x| if x.is_null() { String::new() } else { to_string(x) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
        other => to_json(other),
    }
}

struct JsNumbers;

impl Formatter for JsNumbers {
    fn write_f64<W: ?Sized + io::Write>(&mut self, w: &mut W, n: f64) -> io::Result<()> {
        let size = n.abs();
        if n == 0.0 {
            w.write_all(b"0")
        } else if (1e-6..1e21).contains(&size) {
            write!(w, "{n}")
        } else {
            let text = format!("{n:e}");
            w.write_all(if size >= 1.0 { text.replace('e', "e+") } else { text }.as_bytes())
        }
    }
}

/// `JSON.stringify(v)`. A strict client refuses `10.0` where the schema says integer.
pub fn to_json(v: &Value) -> String {
    use serde::Serialize;
    let mut out = Vec::with_capacity(128);
    v.serialize(&mut Serializer::with_formatter(&mut out, JsNumbers)).expect("a JSON value always serializes");
    String::from_utf8(out).expect("serde_json writes UTF-8")
}

/// serde_json itself stops at 127 levels, and Node takes more. Every walk over a value recurses, so
/// the depth has a limit that `STACK` holds: a stack that overflows ends the whole gateway.
const MAX_DEPTH: usize = 2000;
/// For each thread that touches a JSON value. The system gives memory only for the part in use.
pub const STACK: usize = 64 * 1024 * 1024;

fn from_slice(data: &[u8]) -> serde_json::Result<Value> {
    serde_json::from_slice(data).or_else(|err| {
        if !(128..=MAX_DEPTH).contains(&depth(data)) {
            return Err(err);
        }
        let mut deep = serde_json::Deserializer::from_slice(data);
        deep.disable_recursion_limit();
        let value = serde::Deserialize::deserialize(&mut deep)?;
        deep.end().map(|()| value)
    })
}

/// The most arrays and objects that are open at once.
fn depth(data: &[u8]) -> usize {
    let (mut open, mut most, mut in_string, mut escaped) = (0usize, 0, false, false);
    for byte in data {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            b'[' | b'{' if !in_string => {
                open += 1;
                most = most.max(open);
            }
            b']' | b'}' if !in_string => open = open.saturating_sub(1),
            _ => {}
        }
    }
    most
}

/// `JSON.parse` of the text. A client can cut a string inside a character: Node reads a broken byte as
/// U+FFFD and accepts half of a surrogate pair. serde_json refuses both, so both become U+FFFD here.
pub fn parse(data: &[u8]) -> Result<Value, String> {
    from_slice(data).or_else(|err| {
        let text = String::from_utf8_lossy(data);
        let patched = replace_lone_surrogates(text.as_bytes());
        if patched.is_none() && matches!(text, std::borrow::Cow::Borrowed(_)) {
            return Err(err.to_string());
        }
        from_slice(patched.as_deref().unwrap_or(text.as_bytes())).map_err(|e| e.to_string())
    })
}

fn replace_lone_surrogates(data: &[u8]) -> Option<Vec<u8>> {
    let unit = |i: usize| -> Option<u16> {
        let hex = data.get(i..i + 6)?.strip_prefix(b"\\u")?;
        u16::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    };
    let mut out = Vec::with_capacity(data.len());
    let (mut i, mut changed) = (0, false);
    while i < data.len() {
        if data[i] != b'\\' {
            out.push(data[i]);
            i += 1;
            continue;
        }
        let len = match unit(i) {
            Some(0xd800..=0xdbff) if matches!(unit(i + 6), Some(0xdc00..=0xdfff)) => 12,
            Some(0xd800..=0xdfff) => {
                out.extend_from_slice(b"\\ufffd");
                changed = true;
                i += 6;
                continue;
            }
            Some(_) => 6,
            None => 2,
        };
        let end = (i + len).min(data.len());
        out.extend_from_slice(&data[i..end]);
        i = end;
    }
    changed.then_some(out)
}

/// The length in UTF-16 units, as `s.length`.
pub fn len16(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// The start of the text, at most `units` UTF-16 units and never half a character.
pub fn head16(s: &str, units: usize) -> &str {
    let mut used = 0;
    for (i, c) in s.char_indices() {
        used += c.len_utf16();
        if used > units {
            return &s[..i];
        }
    }
    s
}

pub fn is_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    aws_lc_rs::rand::fill(&mut bytes).expect("the system random source works");
    bytes
}

/// `n` letters and digits for an id.
pub fn random_id(n: usize) -> String {
    (0..n).map(|_| char::from_digit(u32::from(u16::from_le_bytes(random_bytes()) % 36), 36).unwrap()).collect()
}

pub fn random_hex(bytes: usize) -> String {
    (0..bytes).map(|_| format!("{:02x}", random_bytes::<1>()[0])).collect()
}

pub fn uuid() -> String {
    let mut b = random_bytes::<16>();
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_print_as_json_stringify_prints_them() {
        for (text, want) in [("1.0", "1"), ("-0.0", "0"), ("0.1", "0.1"), ("1e21", "1e+21"), ("1.5e-7", "1.5e-7"), ("120000.0", "120000"), ("9007199254740993", "9007199254740993")] {
            assert_eq!(to_json(&parse(text.as_bytes()).unwrap()), want, "{text}");
        }
    }

    #[test]
    fn half_an_emoji_does_not_refuse_the_body() {
        assert_eq!(parse(br#"{"a":"x\ud83d","b":"\ud83d\ude00","c":"\\ud83d"}"#).unwrap(), json!({"a": "x\u{fffd}", "b": "😀", "c": "\\ud83d"}));
        assert!(parse(b"{\"a\":").is_err());
    }

    #[test]
    fn a_value_may_be_deeper_than_serde_json_allows_but_not_without_limit() {
        let nested = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        assert_eq!(to_json(&parse(nested(500).as_bytes()).unwrap()), nested(500));
        assert!(parse(nested(MAX_DEPTH + 1).as_bytes()).is_err());
        assert!(parse(format!("{} x", nested(500)).as_bytes()).is_err());
        assert_eq!(depth(br#"{"a":"[[\"[","b":[1]}"#), 2);
    }

    #[test]
    fn text_is_cut_at_utf16_units() {
        assert_eq!(head16("a😀b", 2), "a");
        assert_eq!(head16("a😀b", 3), "a😀");
        assert_eq!(len16("a😀b"), 4);
    }
}
