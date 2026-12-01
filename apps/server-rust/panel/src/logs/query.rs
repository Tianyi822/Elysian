use super::Kind;
use elysian_go_compat::is_integer;
use std::collections::HashMap;
use time::{
    Date, OffsetDateTime, PrimitiveDateTime, Time,
    format_description::well_known::{Rfc2822, Rfc3339},
    macros::format_description,
};

pub(super) const CATEGORIES: &[&str] = &[
    "security",
    "files",
    "database",
    "terminals",
    "logs",
    "containers",
    "websites",
    "auth",
];
pub(super) const OUTCOMES: &[&str] = &["success", "failure"];

pub(super) struct Query {
    pub(super) pattern: Option<String>,
    pub(super) limit: i64,
    pub(super) cursor: Option<(String, i64)>,
    pub(super) filters: Vec<(&'static str, String)>,
}

impl Query {
    pub(super) fn parse(kind: Kind, query: &str) -> Result<Self, String> {
        let mut params = HashMap::new();
        for pair in query
            .split('&')
            .filter(|part| !part.contains(';') && valid_url_escape(part))
        {
            for (key, value) in form_urlencoded::parse(pair.as_bytes()) {
                params.entry(key).or_insert(value);
            }
        }
        let limit = match params.get("limit") {
            Some(value) => parse_limit(value).ok_or("limit 无效：应为 1 到 1000 的整数")?,
            None => 1000,
        };
        let cursor = match (params.get("before"), params.get("beforeId")) {
            (None, None) => None,
            (Some(before), Some(id)) => {
                if !valid_time(before) {
                    return Err("before 无效：应为可解析的时间".into());
                }
                if !id.starts_with(|ch| matches!(ch, '1'..='9'))
                    || !id.bytes().all(|b| b.is_ascii_digit())
                {
                    return Err("beforeId 无效：应为正整数".into());
                }
                Some((before.to_string(), id.parse().unwrap_or(i64::MAX)))
            }
            _ => return Err("before 与 beforeId 必须成对提供".into()),
        };
        let allowed: &[(&str, &[&str], &str)] = match kind {
            Kind::Runtime => &[],
            Kind::Operation => &[
                ("category", CATEGORIES, "操作日志分类无效"),
                ("result", OUTCOMES, "操作结果无效"),
            ],
            Kind::Login => &[("status", OUTCOMES, "登录状态无效")],
        };
        let mut filters = Vec::new();
        for &(field, allowed, error) in allowed {
            if let Some(value) = params.get(field) {
                if !allowed.contains(&value.as_ref()) {
                    return Err(format!("{error}：{value}"));
                }
                filters.push((field, value.to_string()));
            }
        }
        let pattern = params
            .get("q")
            .map(|q| q.trim_matches(js_space))
            .filter(|q| !q.is_empty())
            .map(like_pattern);
        Ok(Self {
            pattern,
            limit,
            cursor,
            filters,
        })
    }
}

fn valid_url_escape(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.iter().enumerate().all(|(i, &ch)| {
        ch != b'%'
            || bytes
                .get(i + 1..i + 3)
                .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
    })
}

fn parse_limit(value: &str) -> Option<i64> {
    let value = value.trim_matches(js_space);
    let signless = value.strip_prefix(['+', '-']).unwrap_or(value);
    let radix = match signless.as_bytes().get(..2) {
        Some(b"0x" | b"0X") => Some(16),
        Some(b"0b" | b"0B") => Some(2),
        Some(b"0o" | b"0O") => Some(8),
        _ => None,
    };
    let number = if let Some(radix) = radix {
        let digits = &signless[2..];
        if value.starts_with('-') || !digits.chars().all(|ch| ch.is_digit(radix)) {
            return None;
        }
        u64::from_str_radix(digits, radix).ok()? as f64
    } else {
        let bytes = value.as_bytes();
        if bytes.iter().enumerate().any(|(i, &ch)| {
            ch == b'_'
                && (i == 0
                    || !bytes[i - 1].is_ascii_digit()
                    || !bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
        }) {
            return None;
        }
        value.replace('_', "").parse::<f64>().ok()?
    };
    (is_integer(number) && (1.0..=1000.0).contains(&number)).then_some(number as i64)
}

pub(super) fn valid_time(value: &str) -> bool {
    if OffsetDateTime::parse(value, &Rfc3339).is_ok()
        || OffsetDateTime::parse(value, &Rfc2822).is_ok()
    {
        return true;
    }
    let (date, wall) = match value.split_once(['T', ' ']) {
        Some((date, time)) => (date, Some(time)),
        None => (value, None),
    };
    if Date::parse(date, format_description!("[year]-[month]-[day]")).is_ok()
        || Date::parse(date, format_description!("[year]/[month]/[day]")).is_ok()
    {
        return wall.is_none_or(|wall| {
            Time::parse(wall, format_description!("[hour]:[minute]:[second]")).is_ok()
                || (value.contains('T')
                    && Time::parse(wall, format_description!("[hour]:[minute]")).is_ok())
                || Time::parse(
                    wall,
                    format_description!("[hour]:[minute]:[second].[subsecond]"),
                )
                .is_ok()
                || Time::parse(
                    wall,
                    format_description!("[hour]:[minute]:[second],[subsecond]"),
                )
                .is_ok()
        });
    }
    // Go's RFC1123 accepts named zones and uses the date as a string in comparisons.
    // Parse the calendar date and clock without normalizing that source text.
    if let Some((day_name, rest)) = value.split_once(", ") {
        if !weekday(day_name) {
            return false;
        }
        if let Some((stamp, zone)) = rest.rsplit_once(' ') {
            let upper =
                (3..=5).contains(&zone.len()) && zone.bytes().all(|c| c.is_ascii_uppercase());
            return upper && PrimitiveDateTime::parse(stamp,
                format_description!("[day] [month repr:short case_sensitive:false] [year] [hour]:[minute]:[second]")).is_ok();
        }
    }
    let fields = value.split_ascii_whitespace().collect::<Vec<_>>();
    if let [day_name, month, day, clock, year] = fields.as_slice() {
        return weekday(day_name) && PrimitiveDateTime::parse(
            &format!("{month} {day} {year} {clock}"),
            format_description!("[month repr:short case_sensitive:false] [day padding:none] [year] [hour]:[minute]:[second]"),
        ).is_ok();
    }
    false
}

fn weekday(value: &str) -> bool {
    ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
        .iter()
        .any(|day| day.eq_ignore_ascii_case(value))
}

fn like_pattern(keyword: &str) -> String {
    let mut value = String::with_capacity(keyword.len() + 2);
    value.push('%');
    for ch in keyword.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            value.push('\\');
        }
        value.push(ch);
    }
    value.push('%');
    value
}

pub(super) fn js_space(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_go_limit_and_cursor_rules() {
        for (input, expected) in [
            ("1e2", 100),
            ("0x10", 16),
            ("0b10", 2),
            ("0o10", 8),
            ("1_0", 10),
            ("%2B10", 10),
            ("10.0", 10),
        ] {
            let parsed = Query::parse(Kind::Runtime, &format!("limit={input}")).unwrap();
            assert_eq!(parsed.limit, expected, "{input}");
        }
        for input in [
            "+", "0", "-2", "0x+10", "1000.5", "1__0", "1_.0", "1e_2", "Inf", "%C2%8510",
        ] {
            assert!(
                Query::parse(Kind::Runtime, &format!("limit={input}")).is_err(),
                "{input}"
            );
        }
        for date in [
            "2026-09-23",
            "2026-09-23T00:00:02.000Z",
            "2026/09/23",
            "2026-09-23 00:00:01",
            "Wed, 23 Sep 2026 00:00:00 GMT",
            "Wed Sep 23 00:00:00 2026",
        ] {
            assert!(valid_time(date), "{date}");
        }
        assert!(!valid_time("2026-02-31"));
        let cursor = Query::parse(
            Kind::Runtime,
            "before=2026-09-23&beforeId=999999999999999999999",
        )
        .unwrap();
        assert_eq!(cursor.cursor.unwrap().1, i64::MAX);
        assert_eq!(
            Query::parse(Kind::Runtime, "q=x%25_%5C&limit=4&limit=5")
                .unwrap()
                .pattern
                .as_deref(),
            Some("%x\\%\\_\\\\%")
        );
    }
}
