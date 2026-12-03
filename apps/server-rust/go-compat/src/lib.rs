//! Pure compatibility primitives shared by Rust consumers of frozen Go formats.

pub mod json;

/// Count UTF-16 units, treating each invalid UTF-8 byte as one replacement character.
pub fn utf16_len(bytes: &[u8]) -> usize {
    bytes
        .utf8_chunks()
        .map(|chunk| chunk.valid().encode_utf16().count() + chunk.invalid().len())
        .sum()
}

pub fn is_integer(number: f64) -> bool {
    number.is_finite() && number.trunc() == number
}

/// Apply encoding/json's default escapes to already-encoded JSON.
pub fn escape_json_for_go(encoded: &str) -> String {
    encoded
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Go decodes each invalid UTF-8 byte as a replacement character.
pub fn repair_utf8(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        text.push_str(chunk.valid());
        for _ in chunk.invalid() {
            text.push('\u{fffd}');
        }
    }
    text
}

/// encoding/json replaces isolated UTF-16 surrogates and individual invalid UTF-8 bytes.
pub fn repair_json(body: &[u8]) -> Vec<u8> {
    let valid = repair_utf8(body).into_bytes();
    let unit = |index| {
        let text = std::str::from_utf8(valid.get(index..index + 4)?).ok()?;
        u16::from_str_radix(text, 16).ok()
    };
    let mut output = Vec::with_capacity(valid.len());
    let mut quoted = false;
    let mut index = 0;
    while index < valid.len() {
        let ch = valid[index];
        if ch == b'"' {
            quoted = !quoted;
        }
        if quoted && ch == b'\\' {
            if valid.get(index + 1) == Some(&b'u')
                && let Some(code) = unit(index + 2)
            {
                if (0xd800..=0xdbff).contains(&code)
                    && valid.get(index + 6..index + 8) == Some(b"\\u")
                    && unit(index + 8).is_some_and(|low| (0xdc00..=0xdfff).contains(&low))
                {
                    output.extend_from_slice(&valid[index..index + 12]);
                    index += 12;
                    continue;
                }
                if (0xd800..=0xdfff).contains(&code) {
                    output.extend_from_slice(b"\\ufffd");
                    index += 6;
                    continue;
                }
            }
            let end = (index + 2).min(valid.len());
            output.extend_from_slice(&valid[index..end]);
            index = end;
        } else {
            output.push(ch);
            index += 1;
        }
    }
    output
}

/// Compact validated JSON without decoding raw numbers, keys or escaped strings.
pub fn compact_json_for_go(raw: &str) -> String {
    escape_json_for_go(&compact_json(raw))
}

/// Remove JSON whitespace without changing number spelling, escaping, or key order.
pub fn compact_json(raw: &str) -> String {
    let mut compact = String::with_capacity(raw.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in raw.chars() {
        if in_string {
            compact.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if !matches!(ch, ' ' | '\t' | '\r' | '\n') {
            compact.push(ch);
            in_string = ch == '"';
        }
    }
    compact
}
