use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{cmp::Ordering, collections::HashSet, sync::LazyLock};
use time::{Date, macros::format_description};

pub(super) const INVALID: &str = "正式运行时版本目录响应无效";
static JAVA_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]+(?:\.[0-9]+){0,3})\+([0-9]+)$").unwrap());
static JAVA_8: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^8u[0-9]+-b[0-9]+$").unwrap());
static TRIPLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]+\.[0-9]+\.[0-9]+$").unwrap());
static DATE_SHAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}$").unwrap());

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Java,
    Node,
    Go,
    Python,
}

impl Kind {
    pub(super) const ALL: [Self; 4] = [Self::Java, Self::Node, Self::Go, Self::Python];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Java => "java",
            Self::Node => "node",
            Self::Go => "go",
            Self::Python => "python",
        }
    }

    pub(super) fn repository(self) -> &'static str {
        match self {
            Self::Java => "eclipse-temurin",
            Self::Go => "golang",
            other => other.name(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Catalog {
    pub java: Vec<Entry>,
    pub node: Vec<Entry>,
    pub go: Vec<Entry>,
    pub python: Vec<Entry>,
}

impl Catalog {
    pub(super) fn validate(&self) -> Result<(), String> {
        for (kind, entries) in
            Kind::ALL
                .into_iter()
                .zip([&self.java, &self.node, &self.go, &self.python])
        {
            let mut seen = HashSet::new();
            if entries.is_empty()
                || entries.len() > 5000
                || entries.iter().any(|entry| {
                    !valid_image(kind, entry)
                        || !DATE_SHAPE.is_match(&entry.checked_at)
                        || !seen.insert(entry.version.as_str())
                })
            {
                return Err(INVALID.into());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub version: String,
    pub image: String,
    pub maintenance: Maintenance,
    pub checked_at: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Maintenance {
    Maintained,
    Legacy,
}

pub(super) fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

pub(super) fn triple(text: &str) -> bool {
    TRIPLE.is_match(text)
}

pub(super) fn java_normalized(version: &str) -> Option<String> {
    if JAVA_8.is_match(version) {
        return Some(version.into());
    }
    let parts = JAVA_VERSION.captures(version)?;
    let base = &parts[1];
    let tail = ".0".repeat(3usize.saturating_sub(base.split('.').count()));
    Some(format!("{base}{tail}+{}", &parts[2]))
}

fn valid_image(kind: Kind, entry: &Entry) -> bool {
    let prefix = format!("{}:", kind.repository());
    let Some(tag) = entry.image.strip_prefix(&prefix) else {
        return false;
    };
    match kind {
        Kind::Java => tag
            .strip_suffix("-jre")
            .or_else(|| tag.strip_suffix("-jdk"))
            .filter(|value| !value.contains('+'))
            .and_then(|value| java_normalized(&value.replacen('_', "+", 1)))
            .is_some_and(|version| version == entry.version),
        Kind::Python => triple(&entry.version) && tag.strip_suffix("-slim") == Some(&entry.version),
        _ => triple(&entry.version) && tag == entry.version,
    }
}

fn parts(version: &str) -> [u64; 5] {
    let mut numbers = [0; 5];
    let (base, build) = version.split_once('+').unwrap_or((version, ""));
    for (part, slot) in base
        .split(|ch: char| !ch.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .zip(&mut numbers)
    {
        *slot = part.parse().unwrap_or_default();
    }
    if !build.is_empty() {
        numbers[4] = build.parse().unwrap_or_default();
    }
    numbers
}

pub(super) fn descending(a: &str, b: &str) -> Ordering {
    parts(b).cmp(&parts(a))
}

pub(super) fn line(kind: Kind, version: &str) -> String {
    let [major, minor, ..] = parts(version);
    match kind {
        Kind::Java | Kind::Node => major.to_string(),
        _ => format!("{major}.{minor}"),
    }
}

pub(super) fn mark(entries: &mut [Entry], kind: Kind, supported: impl Fn(&str) -> bool) {
    entries.sort_by(|a, b| descending(&a.version, &b.version));
    let mut seen = HashSet::new();
    for entry in entries.iter_mut() {
        let line = line(kind, &entry.version);
        if supported(&line) && seen.insert(line) {
            entry.maintenance = Maintenance::Maintained;
        }
    }
    entries.sort_by_key(|entry| entry.maintenance != Maintenance::Maintained);
}

pub(super) fn python_end(first: &str) -> Option<Date> {
    let date = Date::parse(first, format_description!("[year]-[month]-[day]")).ok()?;
    let year = date.year() + 5;
    Date::from_calendar_date(year, date.month(), date.month().length(year)).ok()
}
