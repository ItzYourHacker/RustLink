use std::io;
use std::time::Duration;

use lazy_regex::regex_find;
use serde::Serialize;
use serde_json::Value;
use serde_json::ser::{CompactFormatter, Formatter, Serializer};

struct JsFormatter(CompactFormatter);

impl Formatter for JsFormatter {
    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(number_to_string(value).as_bytes())
    }
}

pub fn stringify<T: Serialize + ?Sized>(value: &T) -> String {
    let mut out = Vec::with_capacity(256);
    let mut serializer = Serializer::with_formatter(&mut out, JsFormatter(CompactFormatter));
    match value.serialize(&mut serializer) {
        Ok(()) => String::from_utf8(out).unwrap_or_default(),
        Err(_) => String::from("null"),
    }
}

pub fn number_to_string(value: f64) -> String {
    if value == 0.0 {
        return String::from("0");
    }
    ryu_js::Buffer::new().format(value).to_owned()
}

pub fn base36(value: f64) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let digit = |index: u32| char::from(DIGITS[index as usize % 36]);
    let mut integer = value.floor();
    let mut fraction = value - integer;
    let mut delta = (0.5 * (value.next_up() - value)).max(f64::from_bits(1));
    let mut tail = Vec::new();
    if fraction >= delta {
        loop {
            fraction *= 36.0;
            delta *= 36.0;
            let next = fraction as u32;
            tail.push(next);
            fraction -= f64::from(next);
            if (fraction > 0.5 || (fraction == 0.5 && next % 2 == 1)) && fraction + delta > 1.0 {
                loop {
                    match tail.pop() {
                        Some(last) if last + 1 < 36 => {
                            tail.push(last + 1);
                            break;
                        }
                        Some(_) => {}
                        None => {
                            integer += 1.0;
                            break;
                        }
                    }
                }
                break;
            }
            if fraction < delta {
                break;
            }
        }
    }
    let mut head = Vec::new();
    let mut left = integer as u128;
    loop {
        head.push(digit((left % 36) as u32));
        left /= 36;
        if left == 0 {
            break;
        }
    }
    let mut out: String = head.into_iter().rev().collect();
    if !tail.is_empty() {
        out.push('.');
        out.extend(tail.into_iter().map(digit));
    }
    out
}

fn is_identifier(name: &str) -> bool {
    !name.starts_with(|letter: char| letter.is_ascii_digit())
        && !name.is_empty()
        && name.chars().all(|letter| letter.is_ascii_alphanumeric() || letter == '_')
}

fn quoted(text: &str) -> String {
    let quote = ['\'', '"', '`'].into_iter().find(|quote| !text.contains(*quote)).unwrap_or('\'');
    let mut out = String::from(quote);
    for letter in text.chars() {
        match letter {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\\' => out.push_str("\\\\"),
            _ if letter == quote => out.extend(['\\', letter]),
            _ => out.push(letter),
        }
    }
    out.push(quote);
    out
}

pub fn inspect(value: &Value) -> String {
    inspect_at(value, 0)
}

fn inspect_at(value: &Value, indentation: usize) -> String {
    const LONGEST_LINE: usize = 80;
    let (brackets, entries) = match value {
        Value::String(text) => return quoted(text),
        Value::Array(items) => {
            (["[", "]"], items.iter().map(|item| inspect_at(item, indentation + 2)).collect::<Vec<_>>())
        }
        Value::Object(fields) => {
            let entry = |(name, field): (&String, &Value)| {
                let name = if is_identifier(name) { name.clone() } else { quoted(name) };
                format!("{name}: {}", inspect_at(field, indentation + 2))
            };
            (["{", "}"], fields.iter().map(entry).collect())
        }
        _ => return to_text(value),
    };
    let [open, close] = brackets;
    if entries.is_empty() {
        return format!("{open}{close}");
    }
    let length: usize = entries.iter().map(|entry| entry.chars().count()).sum();
    let fits = length + 2 * entries.len() + indentation + 11 <= LONGEST_LINE;
    if fits && !entries.iter().any(|entry| entry.contains('\n')) {
        return format!("{open} {} {close}", entries.join(", "));
    }
    let margin = " ".repeat(indentation);
    format!("{open}\n{margin}  {}\n{margin}{close}", entries.join(&format!(",\n{margin}  ")))
}

pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

pub fn to_text(value: &Value) -> String {
    match value {
        Value::Null => String::from("null"),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number
            .as_i64()
            .map(|n| n.to_string())
            .or_else(|| number.as_u64().map(|n| n.to_string()))
            .or_else(|| number.as_f64().map(number_to_string))
            .unwrap_or_default(),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| if item.is_null() { String::new() } else { to_text(item) })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => String::from("[object Object]"),
    }
}

pub fn to_number(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Bool(value) => f64::from(u8::from(*value)),
        Value::Number(value) => value.as_f64().unwrap_or(f64::NAN),
        Value::String(text) => parse_number(text),
        Value::Array(_) | Value::Object(_) => parse_number(&to_text(value)),
    }
}

pub fn parse_number(text: &str) -> f64 {
    let trimmed = text.trim_matches(is_space);
    if trimmed.is_empty() {
        return 0.0;
    }
    let radix = |digits: &str, base: u32| {
        digits.chars().try_fold(0.0_f64, |total, digit| {
            digit.to_digit(base).map(|value| total * f64::from(base) + f64::from(value))
        })
    };
    if let Some((prefix, digits)) = trimmed.split_at_checked(2) {
        let base = match prefix {
            "0x" | "0X" => Some(16),
            "0o" | "0O" => Some(8),
            "0b" | "0B" => Some(2),
            _ => None,
        };
        if let Some(base) = base {
            if digits.is_empty() {
                return f64::NAN;
            }
            return radix(digits, base).unwrap_or(f64::NAN);
        }
    }
    match trimmed {
        "Infinity" | "+Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        _ if trimmed.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E')) => {
            trimmed.parse().unwrap_or(f64::NAN)
        }
        _ => f64::NAN,
    }
}

pub fn parse_int(text: &str) -> Option<i64> {
    let trimmed = text.trim_start_matches(is_space);
    let (negative, digits) = match trimmed.as_bytes().first() {
        Some(b'-') => (true, &trimmed[1..]),
        Some(b'+') => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let end = digits.bytes().take_while(u8::is_ascii_digit).count();
    let value: i64 = digits[..end].parse().ok()?;
    Some(if negative { -value } else { value })
}

pub fn parse_float(text: &str) -> Option<f64> {
    let found = regex_find!(r"^[+-]?(?:Infinity|(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?)", trim(text))?;
    Some(parse_number(found)).filter(|value| !value.is_nan())
}

pub fn round(value: f64) -> f64 {
    (value + 0.5).floor()
}

pub fn string_literal(literal: &str) -> Option<String> {
    let literal = trim(literal);
    let quote = literal.chars().next().filter(|quote| matches!(quote, '"' | '\''))?;
    let mut chars = literal.strip_prefix(quote)?.strip_suffix(quote)?.chars();
    let mut units: Vec<u16> = Vec::with_capacity(literal.len());
    let code = |chars: &mut std::str::Chars, digits: usize| {
        let text: String = chars.take(digits).collect();
        u16::from_str_radix(&text, 16).ok().filter(|_| text.len() == digits)
    };
    while let Some(c) = chars.next() {
        let plain = match c {
            '\\' => match chars.next()? {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'v' => '\u{b}',
                '0' => '\0',
                '\n' => continue,
                'x' => {
                    units.push(code(&mut chars, 2)?);
                    continue;
                }
                'u' => {
                    units.push(code(&mut chars, 4)?);
                    continue;
                }
                other => other,
            },
            _ if c == quote => return None,
            _ => c,
        };
        units.extend_from_slice(plain.encode_utf16(&mut [0; 2]));
    }
    Some(String::from_utf16_lossy(&units))
}

pub fn is_space(c: char) -> bool {
    matches!(
        c,
        '\u{9}'..='\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

pub fn trim(text: &str) -> &str {
    text.trim_matches(is_space)
}

pub fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push('%');
            for nibble in [byte >> 4, byte & 0xf] {
                out.push(char::from_digit(u32::from(nibble), 16).unwrap_or('0').to_ascii_uppercase());
            }
        }
    }
    out
}

pub fn at<'a>(value: &'a Value, path: &str) -> &'a Value {
    let mut current = value;
    for part in path.split('.') {
        current = match current {
            Value::Array(items) => match part.parse::<usize>().ok().and_then(|i| items.get(i)) {
                Some(item) => item,
                None => return &Value::Null,
            },
            Value::Object(map) => match map.get(part) {
                Some(item) => item,
                None => return &Value::Null,
            },
            _ => return &Value::Null,
        };
    }
    current
}

pub fn pause(milliseconds: f64) -> Duration {
    Duration::try_from_secs_f64(milliseconds.max(0.0) / 1000.0).unwrap_or(Duration::MAX)
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_endless_pause_is_no_error() {
        assert_eq!(pause(1500.0), Duration::from_millis(1500));
        assert_eq!(pause(-1.0), Duration::ZERO);
        assert_eq!(pause(f64::NAN), Duration::ZERO);
        assert_eq!(pause(f64::INFINITY), Duration::MAX);
    }

    #[test]
    fn numbers_print_like_javascript() {
        let value = json!([1.0, 0.1, -0.0, 1e21, 1e-7, 123456789012345680.0_f64, 5]);
        assert_eq!(stringify(&value), "[1,0.1,0,1e+21,1e-7,123456789012345680,5]");
    }

    #[test]
    fn number_conversion_follows_javascript() {
        assert_eq!(parse_number(" 12 "), 12.0);
        assert_eq!(parse_number(""), 0.0);
        assert_eq!(parse_number("0x1f"), 31.0);
        assert!(parse_number("12abc").is_nan());
        assert!(parse_number("inf").is_nan());
        assert_eq!(parse_int("42px"), Some(42));
        assert_eq!(parse_int("px"), None);
    }

    #[test]
    fn paths_reach_nested_values() {
        let value = json!({"a": [{"b": 1}]});
        assert_eq!(at(&value, "a.0.b"), &json!(1));
        assert!(at(&value, "a.1.b").is_null());
    }
}
