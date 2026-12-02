use num_bigint::BigInt;
use num_rational::Ratio;
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

static DECIMAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$").unwrap());

pub(crate) fn coerce(value: &Value) -> f64 {
    match value {
        Value::Number(value) => value.as_f64().unwrap_or(f64::NAN),
        Value::Bool(value) => u8::from(*value).into(),
        Value::Array(items) if items.is_empty() => 0.0,
        Value::Array(items) if items.len() == 1 => coerce(&items[0]),
        Value::String(text) => parse_text(
            text.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}'),
            false,
        ),
        _ => f64::NAN,
    }
}

pub(crate) fn coerce_ssh(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Array(items) => match items.as_slice() {
            [] | [Value::Null | Value::Array(_) | Value::Object(_)] => 0.0,
            [value @ (Value::String(_) | Value::Number(_))] => coerce_ssh(value),
            _ => f64::NAN,
        },
        Value::String(text) => parse_text(
            text.trim_matches([
                ' ', '\t', '\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{a0}', '\u{feff}',
            ]),
            true,
        ),
        _ => coerce(value),
    }
}

pub(crate) fn display(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    display(Some(item))
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(other) => other.to_string(),
    }
}

fn parse_text(text: &str, strict: bool) -> f64 {
    if text.is_empty() {
        return 0.0;
    }
    let body = text.strip_prefix(['-', '+']).unwrap_or(text);
    let sign = if text.starts_with('-') { -1.0 } else { 1.0 };
    if body == "Infinity" {
        return sign * f64::INFINITY;
    }
    for (tag, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if body
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(tag))
        {
            return u64::from_str_radix(&body[2..], radix)
                .map_or(f64::NAN, |number| sign * number as f64);
        }
    }
    if strict && !DECIMAL.is_match(body) {
        return f64::NAN;
    }
    text.parse::<f64>()
        .ok()
        .filter(|number| number.is_finite())
        .unwrap_or(f64::NAN)
}

// Match Go's bounded exact conversion of a JSON decimal, including its exponent.
pub(crate) fn exact_integer(raw: &str) -> Option<i64> {
    if let Ok(value) = raw.parse() {
        return Some(value);
    }
    let number = rational(raw)?;
    number.is_integer().then_some(())?;
    number.to_integer().try_into().ok()
}

pub(crate) fn rational(value: &str) -> Option<Ratio<BigInt>> {
    if value.len() > 1024 {
        return None;
    }
    let (mantissa, exponent) = if let Some((mantissa, exponent)) = value.split_once(['e', 'E']) {
        (
            mantissa,
            exponent
                .parse::<i32>()
                .ok()
                .filter(|e| (-1024..=1024).contains(e))?,
        )
    } else {
        (value, 0)
    };
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let numerator = format!("{integer}{fraction}").parse::<BigInt>().ok()?;
    let scale = exponent - fraction.len() as i32;
    let power = BigInt::from(10).pow(scale.unsigned_abs());
    if scale >= 0 {
        Some(Ratio::from_integer(numerator * power))
    } else {
        Some(Ratio::new(numerator, power))
    }
}
